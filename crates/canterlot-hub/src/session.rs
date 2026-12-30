use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    mem::DropGuard,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use canterlot_proto::{
    go_native_execution,
    limits::{
        MAX_CLAUDE_HISTORIES, MAX_MESSAGE_BYTES, MAX_SESSION_CATALOG_ENTRIES,
        MAX_SESSION_CATALOG_REPLY_BYTES, MAX_WORKDIR_SUGGESTIONS, valid_session_catalog_name,
    },
    release::ReleaseGates,
    worker::v1::{
        CancelOpenCodeLogin, ClaudeHistories, ClaudeHistory, ControlDown, GoNativeCatalog, Hello,
        ListClaudeHistories, McpConfigRequest, McpConfigResult, McpServersOverview,
        OpenCodeCatalogOverview, OpenCodeModelFilter, ProbePath, ReadOwnerInstructions,
        RequestMcpServers, RequestOpenCodeCatalog, RequestOpenCodeLogin, RequestSessionCatalog,
        SessionCatalogReply, SessionCatalogStatus, SuggestWorkdirs, WorkdirSuggestions, command,
        control_down,
    },
};
use chrono::{DateTime, Utc};
use prost::Message;
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config::HubTimers;

mod native_compact;
mod native_queue;
pub(crate) mod native_readiness;
mod native_start;
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
pub use native_readiness::{
    NativeGrantError, PendingPersistedInputProbe, PendingReadinessProbe, PersistedInputGrant,
    PersistedInputReadinessTicket, ProbeEnded, ReadinessTarget, ReadyReadinessTicket,
};

#[cfg(feature = "testkit")]
#[doc(hidden)]
pub use native_readiness::observation::{
    GrantFence, InputObservationCurrency, NativeInputObserver, PendingInputObservation,
    ProvisionalInputObservation, RecordedInputObservation,
};

pub const CAPABILITY_PILOT_V1: &str = "pilot_v1";
pub const CAPABILITY_LIMITS_FABLE_V1: &str = "limits_fable_v1";
pub const CAPABILITY_INSTRUCTIONS_V1: &str = "instructions_v1";
pub const CAPABILITY_TODO_V1: &str = "todo_v1";
pub const CAPABILITY_COMPACT_V1: &str = "compact_v1";
pub const CAPABILITY_BACKGROUND_V1: &str = "background_v1";
pub const CAPABILITY_SESSION_TOOLS_V1: &str = "session_tools_v1";
/// Воркер принимает `remote` в команде запуска и отказывает путям, не равным своему
/// каноническому виду (`workdir_not_canonical`). Без неё удалённый запуск на машину не идёт.
pub const CAPABILITY_REMOTE_SPAWN_V1: &str = "remote_spawn_v1";
/// Воркер выполняет команды оболочки на месте (`StartInPlaceJob`) и пишет факты задач.
pub const CAPABILITY_JOBS_INPLACE_V1: &str = "jobs_inplace_v1";
/// Управляющий барьер обслуживания: закрыть допуск, слить выданные попытки и
/// подтвердить тишину с привязкой поколений и границы журнала.
pub const CAPABILITY_JOB_QUIET_V1: &str = canterlot_proto::job_quiet::CAPABILITY_JOB_QUIET_V1;
pub const CAPABILITY_SEND_NOW_V1: &str = "send_now_v1";
/// Воркер проверяет ход и отметку прогресса охранного `interrupt` и отказывает при расхождении.
pub const CAPABILITY_GUARDED_INTERRUPT_V1: &str = "guarded_interrupt_v1";
pub const CAPABILITY_OWNER_EXIT_V1: &str = "owner_exit_v1";
pub const CAPABILITY_PROMPT_SUGGESTIONS_V1: &str = "prompt_suggestions_v1";
/// Воркер устанавливает статическую инструкцию подсказки в основном ответе Pi, Codex
/// и OpenCode и подтверждает фактически установленную ревизию согласия в блоке.
pub const CAPABILITY_INLINE_NEXT_V1: &str = "inline_next_v1";
/// Воркер регистрирует typed multiple-choice инструмент Codex на доказанном обычном
/// корневом треде владельца и проверяет прямой ввод для хода.
pub const CAPABILITY_CODEX_MULTIPLE_CHOICE_V1: &str = "codex_multiple_choice_v1";
pub const CAPABILITY_SIDE_CHAT_V1: &str = "side_chat_v1";
/// Воркер присылает конец хода в `RunFinished`; без неё отчёт рутины собрать нельзя.
pub const CAPABILITY_RUN_OUTCOME_V1: &str = "run_outcome_v1";
pub const CAPABILITY_CREDENTIAL_EXPIRY_V1: &str = "credential_expiry_v1";
/// Воркер присылает сбросы лимитов Codex; без неё старый воркер их не шлёт, а хаб не ждёт.
pub const CAPABILITY_PROVIDER_CREDITS_V1: &str = "provider_credits_v1";
/// Отчёт машины несёт версии CLI и команду обновления.
pub const CAPABILITY_CLI_VERSIONS_V1: &str = "cli_versions_v1";
/// Отчёт машины несёт каталог команд и навыков харнесса.
pub const CAPABILITY_SLASH_CATALOG_V1: &str = "slash_catalog_v1";
/// Отчёт машины несёт `missing_clis`: обещанные образом контейнера, но не установленные CLI.
pub const CAPABILITY_CLI_MISSING_V1: &str = "cli_missing_v1";
/// Воркер ведёт состояние цели и принимает команды управления ею.
pub const CAPABILITY_GOALS_V1: &str = canterlot_proto::goals::CAPABILITY_GOALS_V1;
/// Отчёт машины несёт объявления именованных профилей Go.
pub const CAPABILITY_GO_DECLARATIONS_V1: &str =
    canterlot_proto::go_declarations::CAPABILITY_GO_DECLARATIONS_V1;
/// Отчёт машины несёт нативный каталог подготовленных локальных профилей Go.
pub const CAPABILITY_GO_NATIVE_CATALOG_V1: &str =
    canterlot_proto::go_native_catalog::CAPABILITY_GO_NATIVE_CATALOG_V1;

pub const CAPABILITY_EXEC_V1: &str = "exec_v1";
pub const CAPABILITY_WORKDIR_SUGGEST_V1: &str = "workdir_suggest_v1";
pub const CAPABILITY_OWNER_INSTRUCTIONS_V1: &str = "owner_instructions_v1";
pub const CAPABILITY_INSTRUCTIONS_WRITE_V1: &str = "instructions_write_v1";
/// Воркер отдаёт настроенные MCP-серверы CLI и присылает подключённые серверы сессии.
pub const CAPABILITY_MCP_SERVERS_V1: &str = "mcp_servers_v1";
pub const CAPABILITY_MCP_CONFIG_V1: &str = "mcp_config_v1";
/// Воркер принимает настройку каталога моделей OpenCode и отвечает о провайдерах.
pub const CAPABILITY_OPENCODE_CATALOG_V1: &str = "opencode_catalog_v1";
/// Воркер умеет вход в OpenCode из приложения и держит прошлый список моделей.
pub const CAPABILITY_OPENCODE_LOGIN_V1: &str = "opencode_login_v1";
pub const CAPABILITY_CLAUDE_HISTORIES_V1: &str = "claude_histories_v1";
pub const CAPABILITY_PATH_PROBE_V1: &str = "path_probe_v1";
pub const CAPABILITY_WATCHDOG_V1: &str = "watchdog_v1";
pub const CAPABILITY_ALARMS_V1: &str = "alarms_v1";
pub const CAPABILITY_NUDGE_V1: &str = "nudge_v1";
pub const CAPABILITY_RESOURCE_LEASE_V1: &str = "resource_lease_v1";
pub const CAPABILITY_SECRET_REQUESTS_V2: &str = "secret_requests_v2";
pub const CAPABILITY_SCHEDULE_PRECHECK_V1: &str = "schedule_precheck_v1";
/// Воркер отвечает на `RequestSessionCatalog` каталогом активного исполнения.
/// Возможность пока нигде не объявляется и не согласовывается: канал строится
/// и проверяется здесь, активация — отдельная задача.
pub const CAPABILITY_SESSION_CATALOG_CODEX_V1: &str = "session_catalog_codex_v1";
/// Воркер отвечает на `RequestSessionCatalog` каталогом активного исполнения Pi,
/// согласованным отдельно от Codex на том же соединении.
pub const CAPABILITY_SESSION_CATALOG_PI_V1: &str = "session_catalog_pi_v1";
/// Воркер отвечает на `RequestSessionCatalog` проектной проекцией живого
/// сервера OpenCode 2.4.6, согласованной отдельно на том же соединении.
pub const CAPABILITY_SESSION_CATALOG_OPENCODE_V1: &str = "session_catalog_opencode_v1";
/// Воркер принимает адресный `GoUsagePoll` и отвечает `GoUsagePollResult` мимо
/// заменяемого слота `LimitsReport`. В производстве объявляется по выпускному
/// рубильнику прямого опроса вместе с объявлениями Go.
pub const CAPABILITY_GO_USAGE_POLL_V1: &str = "go_usage_poll_v1";
/// Воркер принимает адресный авторитетный статус своей локальной учётной записи
/// OpenCode Go и прекращает для неё старый опрос CodexBar.
pub const CAPABILITY_GO_LEGACY_SUPPRESSION_V1: &str = "go_legacy_suppression_v1";
/// Именованные команды Go (`GoStart`/`GoInput`/`GoSteer`) на соединении.
/// Старый воркер без неё никогда не получает именованный вид или его обычную подмену.
pub const CAPABILITY_GO_EXECUTION_V1: &str = "go_execution_v1";
/// Поддержка нативных команд Go согласуется отдельно от прежних возможностей Go.
pub const CAPABILITY_GO_NATIVE_EXECUTION_V1: &str =
    canterlot_proto::go_native_execution::CAPABILITY_GO_NATIVE_EXECUTION_V1;

/// Возможность каталога сессии ровно для этого харнесса; прочие не поддержаны.
pub fn session_catalog_capability(harness: &str) -> Option<&'static str> {
    match harness {
        "codex" => Some(CAPABILITY_SESSION_CATALOG_CODEX_V1),
        "pi" => Some(CAPABILITY_SESSION_CATALOG_PI_V1),
        "opencode" => Some(CAPABILITY_SESSION_CATALOG_OPENCODE_V1),
        _ => None,
    }
}
/// Воркер умеет быть несущей раннеров: получает `RunnersAssigned`, просит токены раннеров и
/// шлёт наблюдения. Хаб принимает эти сообщения только на соединении с этой возможностью и
/// только от машины `worker` с флагом `is_carrier`.
pub const CAPABILITY_RUNNERS_V1: &str = "runners_v1";
/// Хаб принимает `stopped(machine_shutdown)` и будит такую сессию вводом. Без неё воркер
/// не берёт задержку выключения у logind, и всё идёт как раньше: `machine_rebooted`
/// после загрузки.
pub const CAPABILITY_SHUTDOWN_STOP_V1: &str = "shutdown_stop_v1";
/// Воркер отвечает на `DeliverInput.merge_branches` пробой `git cherry` в `GitFacts.merges`.
pub const CAPABILITY_GIT_MERGE_PROBE_V1: &str = "git_merge_probe_v1";
/// Воркер умеет `ForgetConversation`: убрать записи тредов Codex окончательно удалённого
/// разговора. Хаб ставит команду только машине, которая это объявила; со старым воркером записи
/// остаются, как раньше.
pub const CAPABILITY_FORGET_CONVERSATION_V1: &str = "forget_conversation_v1";
/// Нативный форк родной сессии для «Ветки отсюда». Возможность объявляется отдельной
/// записью на каждый поддерживаемый харнесс: `fork_at_v1:claude_code`, `fork_at_v1:codex`.
/// Перечень харнессов в одном значении ломал бы разбор и старый хаб видел бы незнакомую
/// возможность целиком.
pub const CAPABILITY_FORK_AT_V1: &str = "fork_at_v1";

/// Строки нативного форка в том виде, в каком их объявляет воркер. Список возможностей хаба
/// хранит `&'static str`, поэтому строки выписаны рядом с префиксом, а тест сверяет их с
/// [`fork_at_capability`]: разойтись молча они не могут.
pub const CAPABILITY_FORK_AT_V1_CLAUDE_CODE: &str = "fork_at_v1:claude_code";
pub const CAPABILITY_FORK_AT_V1_CODEX: &str = "fork_at_v1:codex";

/// Возможность нативного форка для одного харнесса.
pub fn fork_at_capability(harness: &str) -> String {
    format!("{CAPABILITY_FORK_AT_V1}:{harness}")
}

/// Соединение объявило нативный форк этого харнесса.
pub fn supports_fork_at(capabilities: &[String], harness: &str) -> bool {
    let wanted = fork_at_capability(harness);
    capabilities.contains(&wanted)
}

/// Воркер присылает в `Hello` потерянные хвосты журналов и сверяет их точку обрезки
/// с закоммиченным номером. Хаб тогда показывает стоп с причиной `storage_lost_data`.
pub const CAPABILITY_JOURNAL_SEAL_V1: &str = "journal_seal_v1";

/// Параллельных предпроверок на машину: одна попытка на расписание.
pub const MAX_PRECHECKS_PER_MACHINE: usize = 4;
/// Форма спрашивает по одному запросу с паузой на ввод, остальным ждать незачем.
pub const MAX_SUGGESTS_PER_MACHINE: usize = 4;
/// Параллельных чтений инструкций владельца на машину.
pub const MAX_OWNER_READS_PER_MACHINE: usize = 4;
/// Списков историй на машину одновременно.
pub const MAX_HISTORY_REQUESTS_PER_MACHINE: usize = 4;
/// Проб пути на машину одновременно: взвод, опрос будильника, автопинок.
pub const MAX_PATH_PROBES_PER_MACHINE: usize = 4;
/// Ожиданий каталога исполнения на машину одновременно.
pub const MAX_SESSION_CATALOGS_PER_MACHINE: usize = 4;
/// Верхняя граница ожидания каталога исполнения: вызывающий задаёт срок
/// короче, длиннее ждать каталог нельзя.
pub const MAX_SESSION_CATALOG_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Available,
    Degraded,
    Unavailable,
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub machine_id: Uuid,
    pub connection_id: Uuid,
    pub data_attached: bool,
    pub last_heartbeat: Instant,
    /// Момент последнего фактического Control heartbeat; регистрация его не создаёт.
    pub observed_heartbeat: Option<Instant>,
    /// Эпоха хранилища секретов из `Hello`: `<boot_id>:<inode базового каталога>`.
    pub secrets_epoch: Option<String>,
}

/// Согласованный снимок живого соединения из одной записи реестра.
#[derive(Debug, Clone)]
pub struct DiagnosticsEvidence {
    pub connection_id: Uuid,
    pub capabilities: Vec<String>,
    pub heartbeat_age: Option<Duration>,
}

struct SessionEntry {
    queue: std::sync::Weak<Mutex<native_queue::Queue>>,
    readiness: HashMap<Uuid, native_readiness::ProbeSlot>,
    #[cfg(feature = "testkit")]
    proof_control: Option<native_readiness::ProofControl>,
    info: SessionInfo,
    key: Uuid,
    commands: mpsc::Sender<ControlDown>,
    cancel: CancellationToken,
    wake: Arc<Notify>,
    data: Option<(Uuid, CancellationToken)>,
    availability: Availability,
    revoked: Arc<AtomicBool>,
    credential: Vec<u8>,
    reconciled: bool,
    control_acceptance: Option<ControlAcceptance>,
    capabilities: Vec<String>,
    clock_samples: VecDeque<chrono::Duration>,
    /// Подтверждённые текущим отчётом этого соединения области провайдера.
    report_scopes: Option<Vec<(String, String)>>,
    /// Объявленный на этом соединении прежний адрес OpenCode Go.
    legacy_go_account: Option<String>,
    interrupted_account: Option<String>,
    invalid_shutdown_scope: bool,
    legacy_poll_route: Option<LegacyPollRoute>,
    /// Противоречивое повторное объявление закрывает спорный старый OpenCode
    /// на этом соединении.
    legacy_go_disputed: bool,
    /// Окончательное подавление прежнего опроса OpenCode на этом соединении
    /// необратимо до переподключения.
    legacy_go_suppressed: bool,
    /// Идёт применение отчёта: начальный снимок ещё не разослан.
    report_sync_pending: bool,
    /// Идёт транзакция отчёта: новая область ещё не опубликована.
    report_apply_pending: bool,
    /// Поток данных хотя бы раз подключался к этому соединению.
    first_data: Option<Uuid>,
    /// Тестовый сеанс без рукопожатия сверяет область с каталогом в базе.
    #[cfg(feature = "testkit")]
    testkit_legacy_db_fallback: bool,
    /// Будит ожидающих отчёта при смене поколения или окончании синхронизации.
    report_sync_watch: watch::Sender<u64>,
    /// Номер последнего зафиксированного отчёта машины на этом соединении.
    report_generation: u64,
    /// Поколение последнего переданного потоку снимка OpenCode.
    legacy_go_snapshot_synced_generation: Option<u64>,
    /// Поколение снимка OpenCode, стоящего в очереди.
    legacy_go_snapshot_queued_generation: Option<u64>,
    /// Разрешающий статус OpenCode уже передан этому соединению.
    legacy_go_status_allowed: bool,
    /// Порядковый номер поставленных в очередь старых снимков.
    snapshot_next_seq: u64,
    /// Последний поставленный номер снимка по паре.
    snapshot_latest_seq: HashMap<(String, String), u64>,
    /// Метаданные поколения и порядка для кадров лимитов, ждущих выдачи.
    snapshot_meta: HashMap<(String, String), VecDeque<QuotaFrameMeta>>,
    /// Пары, чей снимок потерян под давлением и должен быть перечитан.
    snapshot_retries: BTreeMap<(String, String), u64>,
    /// Порядковые номера поставленных в очередь старых запросов опроса.
    poll_next_seq: u64,
    /// Последний выданный номер запроса опроса по паре.
    poll_latest_seq: HashMap<(String, String), u64>,
    /// Метаданные поколения и порядка для кадров опроса, ждущих выдачи.
    poll_meta: HashMap<(String, String), VecDeque<QuotaFrameMeta>>,
    /// Счётчик изменений пар во время начальной синхронизации отчёта.
    report_dirty_next: u64,
    /// Пары, изменённые во время текущей синхронизации, с номером изменения.
    report_dirty_pairs: BTreeMap<(String, String), u64>,
    /// Очередная попытка применения отчёта в этом живом соединении.
    report_apply_next: u64,
    /// Применения отчёта, ещё не завершившиеся (включая отменённые и устаревшие).
    report_apply_active: BTreeSet<u64>,
    /// Токен последнего отчёта, опубликовавшего область лимитов.
    report_scope_apply_token: u64,
    /// Последний живой снимок нативного каталога Go ровно для этого соединения.
    native_catalog: Option<NativeCatalogSnapshot>,
    /// Живые доказательства `job_quiet_v1` этого соединения; в базу не пишутся.
    quiet: crate::maintenance_quiet::QuietSessionState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EffectiveNativeSource {
    pub account: String,
    pub profile_id: Uuid,
    pub binding_revision: Uuid,
    pub source_state: crate::go_declarations::SourceState,
    pub account_revision: i64,
}

/// Снимок и действующие источники v1 зафиксированы одним отчётом.
#[derive(Clone)]
struct NativeCatalogSnapshot {
    owner_id: Uuid,
    restore_generation: Uuid,
    report_generation: u64,
    catalog: GoNativeCatalog,
    sources: Vec<EffectiveNativeSource>,
}

/// Снимок живого нативного каталога с поколением зафиксированного отчёта.
#[derive(Clone)]
pub(crate) struct NativeCatalogRead {
    pub report_generation: u64,
    pub incarnation: Uuid,
    pub catalog: GoNativeCatalog,
    pub sources: Vec<EffectiveNativeSource>,
}

/// Область и версия живого отчёта, закреплённые при выдаче нативной команды.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeCommandScope {
    pub owner: Uuid,
    pub machine: Uuid,
    pub connection: Uuid,
    pub restore: Uuid,
    pub incarnation: Uuid,
    pub report_generation: u64,
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NativeCommandEnqueueError {
    #[error("native command release is disabled")]
    ReleaseDisabled,
    #[error("invalid native command frame")]
    InvalidFrame,
    #[error("native command scope is stale")]
    StaleScope,
    #[error("native command queue is full")]
    Full,
    #[error("native command queue is closed")]
    Closed,
    #[error("native command requires the persisted grant consumer")]
    Unauthorized,
}

/// Происхождение кадра очереди Control: обычная команда, низкоуровневый
/// транспортный тест или приватный кадр интегрированного потребителя.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CommandFrameKind {
    Ordinary,
    #[cfg(any(test, feature = "testkit"))]
    TestTransport,
    PersistedGrant,
    #[cfg(feature = "testkit")]
    GrantObservation,
    NativeStart(Box<crate::go_native_approval::start::Handoff>),
    NativeCompact(Box<crate::go_native_approval::compact::Handoff>),
}

/// Данные публикации области отчёта: владелец, поколение восстановления,
/// проверенный необязательный нативный каталог и действующие источники v1.
pub(crate) struct ReportScopePublication {
    pub owner_id: Uuid,
    pub restore_generation: Option<Uuid>,
    pub native_catalog: Option<GoNativeCatalog>,
    pub effective_sources: Vec<EffectiveNativeSource>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct QuotaFrameMeta {
    pub generation: u64,
    pub seq: u64,
    /// Момент резервирования опроса в `limit_polls`; снимки его не занимают.
    pub poll_claim: Option<DateTime<Utc>>,
    pub controlled_poll: Option<crate::go_usage::legacy_drain::ControlledPoll>,
}

impl QuotaFrameMeta {
    fn snapshot(generation: u64, seq: u64) -> Self {
        Self {
            generation,
            seq,
            poll_claim: None,
            controlled_poll: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SnapshotEnqueue {
    Sent,
    Full,
    Stale,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReportSyncWait {
    Ready,
    Gone,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SnapshotFinish {
    Sent(usize),
    Dirty(Vec<(String, String)>),
    Stale,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SnapshotLoad {
    Current,
    Dirty,
    Stale,
}

#[derive(Clone)]
pub(crate) enum LimitsSnapshotDecision {
    Publish(LegacyControlChannel),
    Deferred,
    Skip,
}

impl SessionEntry {
    fn legacy_scope_matches(&self, account: &str) -> bool {
        self.report_scopes.as_ref().is_some_and(|scopes| {
            scopes
                .iter()
                .any(|(provider, known)| provider == "opencode" && known == account)
        })
    }

    fn entry_scope_contains(&self, provider: &str, account: &str) -> bool {
        let explicit = self.report_scopes.as_ref().is_some_and(|scopes| {
            scopes.iter().any(|(known_provider, known_account)| {
                known_provider == provider && known_account == account
            })
        });
        #[cfg(feature = "testkit")]
        {
            explicit || (self.report_scopes.is_none() && self.testkit_legacy_db_fallback)
        }
        #[cfg(not(feature = "testkit"))]
        {
            explicit
        }
    }

    fn enqueue_snapshot_meta(
        &mut self,
        generation: u64,
        provider: &str,
        account: &str,
        meta: QuotaFrameMeta,
    ) {
        let pair = (provider.to_owned(), account.to_owned());
        self.snapshot_meta.entry(pair).or_default().push_back(meta);
        if provider == "opencode" && self.legacy_scope_matches(account) {
            self.legacy_go_snapshot_queued_generation = Some(generation);
        }
    }

    fn note_snapshot_retry(&mut self, generation: u64, provider: &str, account: &str) {
        if self.report_generation == generation && self.entry_scope_contains(provider, account) {
            if provider == "opencode"
                && self.legacy_scope_matches(account)
                && self.legacy_go_snapshot_queued_generation == Some(generation)
            {
                self.legacy_go_snapshot_queued_generation = None;
            }
            self.snapshot_retries
                .insert((provider.to_owned(), account.to_owned()), generation);
        }
    }
}

/// Начало непрерывной серии отчётов об одном точном адресе. Возврат
/// прежнего адреса после пропуска или спора начинает другую серию.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct LegacyPollRoute {
    pub owner: Uuid,
    pub restore: Uuid,
    pub connection: Uuid,
    pub incarnation: Uuid,
    pub account: String,
    first_generation: u64,
}

fn exact_legacy_account(scopes: &[(String, String)]) -> Option<&str> {
    let mut accounts = scopes.iter().filter(|(provider, _)| provider == "opencode");
    let account = &accounts.next()?.1;
    (accounts.next().is_none() && canterlot_proto::limits::valid_account(account))
        .then_some(account)
}

/// Согласованные возможности, объявленный прежний адрес и отправитель одного
/// живого управляющего канала: решение об адресате и отправка опираются на один
/// снимок соединения, а не на отдельные проверки реестра.
#[derive(Clone)]
pub(crate) struct LegacyControlChannel {
    pub sender: mpsc::Sender<ControlDown>,
    pub machine_id: Uuid,
    pub connection_id: Uuid,
    pub incarnation: Uuid,
    pub capabilities: Vec<String>,
    pub announced_account: Option<String>,
    pub invalid_shutdown_scope: bool,
    pub interrupted_account: Option<String>,
    pub suppressed: bool,
    pub disputed: bool,
    pub report_scopes: Option<Vec<(String, String)>>,
    pub report_generation: u64,
    pub report_sync_pending: bool,
    pub report_apply_pending: bool,
    pub data_was_attached: bool,
    #[cfg(feature = "testkit")]
    pub testkit_legacy_db_fallback: bool,
    pub snapshot_synced: bool,
    pub snapshot_queued: bool,
    pub status_allowed: bool,
    pub availability: Availability,
}

/// Снимок текущего соединения для проверки живого отчёта о лимитах.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveConnectionScope {
    pub report_scopes: Option<Vec<(String, String)>>,
    pub report_generation: u64,
    pub report_sync_pending: bool,
    #[cfg(feature = "testkit")]
    pub testkit_legacy_db_fallback: bool,
    pub announced_account: Option<String>,
    pub disputed: bool,
    pub suppressed: bool,
    pub capabilities: Vec<String>,
}

impl LiveConnectionScope {
    /// Заморозка точных привязок на входе отчёта: уже подтверждённая область
    /// видна сразу, даже если начальные снимки ещё не разосланы. Финальное
    /// решение всё равно перепроверяет живой флаг синхронизации.
    pub(crate) fn without_sync_pending(&self) -> Self {
        let mut scope = self.clone();
        scope.report_sync_pending = false;
        scope
    }

    /// Явная тестовая подмена без отчёта. В рабочем коде сохранённого каталога
    /// недостаточно: область лимитов подтверждает только текущее соединение.
    pub(crate) fn allows_legacy_db_fallback(&self) -> bool {
        #[cfg(feature = "testkit")]
        {
            self.report_scopes.is_none() && self.testkit_legacy_db_fallback
        }
        #[cfg(not(feature = "testkit"))]
        {
            false
        }
    }

    /// Адрес пары в живом отчёте: только подтверждённый текущим отчётом
    /// соединения и для OpenCode — действующим объявлением без спора.
    pub(crate) fn resolve_report_account(&self, provider: &str, account: &str) -> Option<String> {
        if self.report_sync_pending {
            return None;
        }
        let scopes = self.report_scopes.as_ref()?;
        let allowed: std::collections::BTreeSet<&str> = scopes
            .iter()
            .filter(|(p, _)| p == provider)
            .map(|(_, a)| a.as_str())
            .collect();
        if provider == "opencode" {
            let suppression = self
                .capabilities
                .iter()
                .any(|capability| capability == CAPABILITY_GO_LEGACY_SUPPRESSION_V1);
            if suppression {
                if self.disputed || self.suppressed {
                    return None;
                }
                let Some(announced) = &self.announced_account else {
                    return None;
                };
                if !allowed.contains(announced.as_str()) {
                    return None;
                }
                if account.is_empty() {
                    return (announced == canterlot_proto::limits::OWNER_ACCOUNT)
                        .then(|| announced.clone());
                }
                return (account == announced.as_str()).then(|| account.to_owned());
            }
        }
        if account.is_empty() {
            return allowed
                .contains(canterlot_proto::limits::OWNER_ACCOUNT)
                .then(|| canterlot_proto::limits::OWNER_ACCOUNT.to_owned());
        }
        allowed.contains(account).then(|| account.to_owned())
    }

    /// Подтверждённые текущим отчётом учётные записи провайдера для метаданных
    /// машины (срок входа, сбросы). Спорный или подавленный OpenCode сюда не входит.
    pub(crate) fn report_accounts(&self, provider: &str) -> Vec<String> {
        if self.report_sync_pending {
            return Vec::new();
        }
        let Some(scopes) = self.report_scopes.as_ref() else {
            return Vec::new();
        };
        let mut accounts = std::collections::BTreeSet::new();
        for (known_provider, account) in scopes {
            if known_provider != provider {
                continue;
            }
            if let Some(resolved) = self.resolve_report_account(provider, account) {
                accounts.insert(resolved);
            }
        }
        accounts.into_iter().collect()
    }
}

type Waiters<V> = Arc<Mutex<HashMap<(Uuid, Uuid), V>>>;
type SuggestWaiters = Waiters<oneshot::Sender<Vec<String>>>;
type ClaudeHistoryWaiters = Waiters<oneshot::Sender<Vec<ClaudeHistory>>>;
type PathProbeWaiters = Waiters<oneshot::Sender<canterlot_proto::worker::v1::PathProbe>>;
type PrecheckWaiters = Waiters<(
    Uuid,
    oneshot::Sender<canterlot_proto::worker::v1::PrecheckResult>,
)>;

/// Ожидание каталога исполнения: соединение, запрос как отправлен и отправитель.
/// Запрос хранится целиком, чтобы ответ сверялся с ним до освобождения слота.
struct SessionCatalogPending {
    connection_id: Uuid,
    request: RequestSessionCatalog,
    sender: oneshot::Sender<SessionCatalogReply>,
}
type SessionCatalogWaiters = Waiters<SessionCatalogPending>;

/// Отказ запроса каталога исполнения до ответа живого воркера.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionCatalogFailure {
    NoSession,
    CapabilityMissing,
    Busy,
    NoAnswer,
    Invalid,
    Unsupported,
}

/// Канонический непустой UUID: строка ровно та, что печатает `Uuid::to_string`.
fn canonical_uuid(text: &str) -> Option<Uuid> {
    let parsed = Uuid::parse_str(text).ok()?;
    (parsed != Uuid::nil() && parsed.to_string() == text).then_some(parsed)
}

/// Полная проверка ответа каталога до любого освобождения ожидания: статус,
/// снимок, строки и размер. Привязку здесь не проверяют — её сверяет
/// `finish_session_catalog` с сохранённым запросом.
fn valid_session_catalog_reply(reply: &SessionCatalogReply) -> bool {
    use prost::Message as _;
    if reply.encoded_len() > MAX_SESSION_CATALOG_REPLY_BYTES {
        return false;
    }
    match reply.status {
        x if x == SessionCatalogStatus::Ready as i32 => {
            if canonical_uuid(&reply.snapshot_id).is_none()
                || reply.entries.len() > MAX_SESSION_CATALOG_ENTRIES
            {
                return false;
            }
            let expected_kind = match reply
                .request
                .as_ref()
                .map(|request| request.harness.as_str())
            {
                Some("codex") => {
                    canterlot_proto::worker::v1::SessionCatalogEntryKind::CodexProjectSkill as i32
                }
                Some("pi") => {
                    canterlot_proto::worker::v1::SessionCatalogEntryKind::PiProjectSkill as i32
                }
                Some("opencode") => {
                    canterlot_proto::worker::v1::SessionCatalogEntryKind::OpencodeProjectSkill
                        as i32
                }
                _ => return false,
            };
            let mut selections = std::collections::HashSet::new();
            let mut names = std::collections::HashSet::new();
            reply.entries.iter().all(|entry| {
                canonical_uuid(&entry.selection_id).is_some()
                    && entry.kind == expected_kind
                    && valid_session_catalog_name(&entry.name)
                    && selections.insert(entry.selection_id.clone())
                    && names.insert(entry.name.to_lowercase())
            })
        }
        x if x == SessionCatalogStatus::Unavailable as i32
            || x == SessionCatalogStatus::Busy as i32 =>
        {
            reply.snapshot_id.is_empty() && reply.entries.is_empty()
        }
        _ => false,
    }
}

/// Прикладная проба живости после просроченной квитанции команды.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AppProbeReply {
    Answered,
    /// Ответа нет, хотя сеанс всё ещё считается живым: канал завис.
    Timeout,
    NoSession,
    CapabilityMissing,
    /// Не удалось поставить пробу в очередь: сеанс занят другими запросами.
    Busy,
}

#[derive(Default)]
struct AppProbeState {
    last_started: Option<Instant>,
    in_flight: bool,
}

/// Держит отметку «проба в полёте», пока задача пробы жива.
pub(crate) struct AppProbeReservation {
    registry: Registry,
    machine_id: Uuid,
}

impl Drop for AppProbeReservation {
    fn drop(&mut self) {
        if let Some(state) = self
            .registry
            .app_probes
            .lock()
            .expect("app probe lock")
            .get_mut(&self.machine_id)
        {
            state.in_flight = false;
        }
    }
}
type OwnerOverviewWaiters =
    Waiters<oneshot::Sender<canterlot_proto::worker::v1::OwnerInstructionsOverview>>;
type OwnerFileWaiters =
    Waiters<oneshot::Sender<canterlot_proto::worker::v1::OwnerInstructionsFile>>;
type OwnerWriteWaiters = Waiters<oneshot::Sender<canterlot_proto::worker::v1::OwnerWriteResult>>;
type ProjectWaiters =
    Waiters<oneshot::Sender<canterlot_proto::worker::v1::ProjectInstructionsReply>>;
type McpServersWaiters = Waiters<oneshot::Sender<McpServersOverview>>;
type McpConfigWaiters = Waiters<oneshot::Sender<McpConfigResult>>;
type OpenCodeWaiters = Waiters<oneshot::Sender<OpenCodeCatalogOverview>>;

pub(crate) enum CommandSendError {
    Closed,
    Full,
    Replaced,
}

#[derive(Clone)]
pub struct Registry {
    pub(crate) schedule_release: ReleaseGates,
    pub(crate) go_direct_poll: bool,
    entries: Arc<Mutex<HashMap<Uuid, SessionEntry>>>,
    // Живёт только в экземпляре хаба, чтобы восстановленная база не вернула допуск.
    legacy_retirement_instance: Uuid,
    timers: HubTimers,
    changes: broadcast::Sender<(Uuid, Availability)>,
    /// Моменты ухода машин, ещё не записанные проекцией. Обрыв короче одного прохода
    /// проекции иначе не оставил бы следа: запись снимается при удалении из реестра.
    disconnects: Arc<Mutex<HashMap<Uuid, DateTime<Utc>>>>,
    /// Хаб останавливается: потоки кончаются штатно, и это не обрыв машины.
    shutting_down: Arc<AtomicBool>,
    /// Настроенный порог устаревания метрик для общей проекции HTTP и MCP.
    metrics_stale_after: Arc<AtomicU64>,
    suggests: SuggestWaiters,
    histories: ClaudeHistoryWaiters,
    probes: PathProbeWaiters,
    prechecks: PrecheckWaiters,
    session_catalogs: SessionCatalogWaiters,
    app_probes: Arc<Mutex<HashMap<Uuid, AppProbeState>>>,
    owner_overview: OwnerOverviewWaiters,
    owner_files: OwnerFileWaiters,
    owner_writes: OwnerWriteWaiters,
    projects: ProjectWaiters,
    mcp_servers: McpServersWaiters,
    mcp_config: McpConfigWaiters,
    opencode_catalog: OpenCodeWaiters,
    /// Настроенный шов прав и цены именованных профилей Go; по умолчанию закрыт.
    named_authority: Arc<dyn crate::go_named::NamedAuthority>,
    /// Короткие замки финального решения и смены живой области по машине.
    /// Живут дольше одного соединения, чтобы замена не разминулась с отчётом.
    authority_gates: Arc<Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>>,
    /// Тестовые одноразовые паузы публикации снимков по паре провайдера и счёта.
    #[cfg(feature = "testkit")]
    pub(crate) limits_snapshot_pauses: crate::testkit::LimitsSnapshotPauses,
}

/// Снимает ожидание и на сроке, и при обрыве HTTP-запроса.
fn waiter_slot<V>(
    waiters: Waiters<V>,
    key: (Uuid, Uuid),
    lock: &'static str,
) -> DropGuard<Waiters<V>, impl FnOnce(Waiters<V>)> {
    DropGuard::new(waiters, move |waiters| {
        waiters.lock().expect(lock).remove(&key);
    })
}

/// Тестовое подключение к реестру: держит слот, пока живёт guard.
#[cfg(feature = "testkit")]
pub struct TestLease {
    _lease: ControlLease,
    commands: mpsc::Receiver<ControlDown>,
    _data: Option<DataLease>,
}

#[cfg(feature = "testkit")]
impl TestLease {
    /// Очередь команд тестового сеанса: тест отвечает как настоящий воркер.
    pub fn commands(&mut self) -> &mut mpsc::Receiver<ControlDown> {
        &mut self.commands
    }
}

/// Ошибка чтения инструкций владельца: нет сеанса, нет возможности или вышел срок.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerReadError {
    Unavailable,
    CapabilityMissing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrecheckFailure {
    NoSession,
    CapabilityMissing,
    Busy,
    NoAnswer,
    Invalid,
}

/// Итог пробы пути: ответ машины, отсутствие возможности или пропавший сеанс.
#[derive(Debug)]
pub enum ProbeReply {
    Answered(canterlot_proto::worker::v1::PathProbe),
    CapabilityMissing,
    Unavailable,
}

/// Причина, по которой проба пути не получила ответа.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeFailure {
    NoSession,
    CapabilityMissing,
    Busy,
    NoAnswer,
}

impl Registry {
    pub fn new(timers: HubTimers) -> Self {
        Self {
            schedule_release: ReleaseGates::RELEASE,
            go_direct_poll: ReleaseGates::RELEASE.go_direct_poll(),
            entries: Arc::new(Mutex::new(HashMap::new())),
            legacy_retirement_instance: Uuid::now_v7(),
            timers,
            changes: broadcast::channel(256).0,
            disconnects: Arc::default(),
            shutting_down: Arc::new(AtomicBool::new(false)),
            metrics_stale_after: Arc::new(AtomicU64::new(90_000)),
            suggests: Arc::default(),
            histories: Arc::default(),
            probes: Arc::default(),
            prechecks: Arc::default(),
            session_catalogs: Arc::default(),
            app_probes: Arc::default(),
            owner_overview: Arc::default(),
            owner_files: Arc::default(),
            owner_writes: Arc::default(),
            projects: Arc::default(),
            mcp_servers: Arc::default(),
            mcp_config: Arc::default(),
            opencode_catalog: Arc::default(),
            named_authority: Arc::new(crate::go_named::ClosedNamedAuthority),
            authority_gates: Arc::default(),
            #[cfg(feature = "testkit")]
            limits_snapshot_pauses: Default::default(),
        }
    }

    /// Передать хабу настроенный порог `metrics_stale_after` для диагностики.
    pub fn set_metrics_stale_after(&self, duration: Duration) {
        let millis = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        self.metrics_stale_after.store(millis, Ordering::Relaxed);
    }

    pub fn metrics_stale_after(&self) -> Duration {
        Duration::from_millis(self.metrics_stale_after.load(Ordering::Relaxed))
    }

    /// Живые возможности, соединение и фактический heartbeat из одной записи реестра.
    pub fn diagnostics_evidence(&self, machine_id: Uuid) -> Option<DiagnosticsEvidence> {
        let entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get(&machine_id)?;
        if entry.revoked.load(Ordering::Acquire)
            || entry.cancel.is_cancelled()
            || entry.info.last_heartbeat.elapsed() >= self.timers.unavailable_after
        {
            return None;
        }
        Some(DiagnosticsEvidence {
            connection_id: entry.info.connection_id,
            capabilities: entry.capabilities.clone(),
            heartbeat_age: entry.info.observed_heartbeat.map(|at| at.elapsed()),
        })
    }

    pub(crate) fn legacy_retirement_instance(&self) -> Uuid {
        self.legacy_retirement_instance
    }

    pub(crate) fn legacy_poll_route(&self, machine: Uuid) -> Option<LegacyPollRoute> {
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine)?;
        if entry.revoked.load(Ordering::SeqCst)
            || entry.cancel.is_cancelled()
            || self.refresh(entry) != Availability::Available
            || entry.report_apply_pending
            || entry.report_sync_pending
            || entry.legacy_go_disputed
            || entry.legacy_go_suppressed
            || !entry.legacy_go_status_allowed
            || ![
                CAPABILITY_PILOT_V1,
                CAPABILITY_GO_DECLARATIONS_V1,
                CAPABILITY_GO_USAGE_POLL_V1,
                CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
                canterlot_proto::limits::CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1,
            ]
            .iter()
            .all(|cap| entry.capabilities.iter().any(|known| known == *cap))
        {
            return None;
        }
        let route = entry.legacy_poll_route.as_ref()?;
        (entry.legacy_go_account.as_deref() == Some(route.account.as_str())).then(|| route.clone())
    }

    /// Проверяется только после независимого доказательства по всей машине.
    /// Потеря heartbeat не скрывает известный адрес живого воплощения.
    pub(crate) fn legacy_retirement_route_drained(
        &self,
        machine: Uuid,
        account: &str,
        drained_incarnation: Option<Uuid>,
    ) -> bool {
        let entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get(&machine) else {
            return true;
        };
        let Some(known) = entry
            .report_scopes
            .as_deref()
            .and_then(exact_legacy_account)
        else {
            return false;
        };
        !entry.legacy_go_disputed
            && !entry.report_apply_pending
            && !entry.report_sync_pending
            && entry.legacy_go_account.as_deref() == Some(known)
            && entry
                .capabilities
                .iter()
                .any(|c| c == CAPABILITY_GO_LEGACY_SUPPRESSION_V1)
            && (known != account || drained_incarnation == Some(entry.key))
    }

    /// Явная инъекция шва политики в общий реестр для инструментов и очереди.
    pub fn with_named_authority(
        mut self,
        authority: Arc<dyn crate::go_named::NamedAuthority>,
    ) -> Self {
        self.named_authority = authority;
        self
    }

    pub(crate) fn named_authority(&self) -> Arc<dyn crate::go_named::NamedAuthority> {
        self.named_authority.clone()
    }

    /// Срок ожидания квитанции о файле секрета; в тестах короче.
    pub fn secret_attempt_timeout(&self) -> std::time::Duration {
        self.timers.secret_attempt
    }

    /// Машины с живым сеансом и согласованной возможностью: обязательства
    /// секретов адресуются только им, поэтому офлайн-очередь не занимает предел.
    pub(crate) fn machines_with_capability(&self, capability: &str) -> Vec<Uuid> {
        self.entries
            .lock()
            .expect("session registry lock")
            .values()
            .filter(|entry| {
                !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                    && entry.info.last_heartbeat.elapsed() < self.timers.unavailable_after
                    && entry.capabilities.iter().any(|known| known == capability)
            })
            .map(|entry| entry.info.machine_id)
            .collect()
    }

    /// Текущая эпоха хранилища секретов машины; `None` — сеанса нет.
    pub fn current_secrets_epoch(&self, machine_id: Uuid) -> Option<String> {
        self.entries
            .lock()
            .expect("session registry lock")
            .get(&machine_id)
            .and_then(|entry| entry.info.secrets_epoch.clone())
    }

    /// Эпоха хранилища секретов соединения: по ней хаб узнаёт очищенный tmpfs.
    pub fn secrets_epoch_for_connection(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
    ) -> Option<String> {
        self.entries
            .lock()
            .expect("session registry lock")
            .get(&machine_id)
            .filter(|entry| entry.info.connection_id == connection_id)
            .and_then(|entry| entry.info.secrets_epoch.clone())
    }

    /// Запоминает эпоху из принятого `Hello`.
    pub(crate) fn set_secrets_epoch(&self, machine_id: Uuid, connection_id: Uuid, epoch: String) {
        if epoch.is_empty() {
            return;
        }
        if let Some(entry) = self
            .entries
            .lock()
            .expect("session registry lock")
            .get_mut(&machine_id)
            .filter(|entry| entry.info.connection_id == connection_id)
        {
            entry.info.secrets_epoch = Some(epoch);
        }
    }

    /// Прямой опрос Go открыт выпускным рубильником.
    pub(crate) fn go_direct_poll(&self) -> bool {
        self.go_direct_poll
    }

    /// Живое управляющее соединение машины.
    pub fn connection_id(&self, machine_id: Uuid) -> Option<Uuid> {
        self.entries
            .lock()
            .expect("session registry lock")
            .get(&machine_id)
            .filter(|entry| !entry.revoked.load(std::sync::atomic::Ordering::SeqCst))
            .map(|entry| entry.info.connection_id)
    }

    /// Снимок идентичности для синхронного входа диагностики по UUID Hello.
    pub fn report_link(&self, machine_id: Uuid, connection_id: Uuid) -> Option<ReportLink> {
        let entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get(&machine_id).filter(|entry| {
            entry.info.connection_id == connection_id
                && !entry.revoked.load(Ordering::Acquire)
                && !entry.cancel.is_cancelled()
        })?;
        Some(ReportLink {
            connection_id,
            key: entry.key,
        })
    }

    pub(crate) fn report_link_is_current(&self, machine_id: Uuid, link: ReportLink) -> bool {
        self.report_link(machine_id, link.connection_id) == Some(link)
    }

    pub(crate) fn capabilities_for_report(
        &self,
        machine_id: Uuid,
        link: ReportLink,
    ) -> Option<Vec<String>> {
        let entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get(&machine_id).filter(|entry| {
            ConnectionMatch::Report(link).matches(entry)
                && !entry.revoked.load(Ordering::Acquire)
                && !entry.cancel.is_cancelled()
        })?;
        Some(entry.capabilities.clone())
    }

    /// Короткий замок живой области: смена области и фиксация отчёта лимитов
    /// не пересекаются, но ожидание базы под ним не держится.
    fn authority_gate(&self, machine_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = self.authority_gates.lock().expect("authority gates lock");
        gates
            .entry(machine_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub(crate) async fn lock_authority(
        &self,
        machine_id: Uuid,
        connection: impl Into<ConnectionMatch>,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let connection = connection.into();
        let gate = self.authority_gate(machine_id);
        let guard = gate.lock_owned().await;
        let live = {
            let entries = self.entries.lock().expect("session registry lock");
            entries.get(&machine_id).is_some_and(|entry| {
                connection.matches(entry)
                    && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                    && !entry.cancel.is_cancelled()
            })
        };
        live.then_some(guard)
    }

    /// Отчёт начал транзакцию: область ещё не подтверждена фиксацией.
    pub(crate) fn begin_report_apply(
        &self,
        machine_id: Uuid,
        connection: impl Into<ConnectionMatch>,
    ) -> Option<u64> {
        let connection = connection.into();
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id).filter(|entry| {
            connection.matches(entry)
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        })?;
        entry.report_apply_next = entry.report_apply_next.saturating_add(1);
        let token = entry.report_apply_next;
        entry.report_apply_active.insert(token);
        entry.readiness.clear();
        entry.report_apply_pending = true;
        Some(token)
    }

    pub(crate) fn finish_report_apply(
        &self,
        machine_id: Uuid,
        connection: impl Into<ConnectionMatch>,
        token: u64,
    ) {
        let connection = connection.into();
        let mut entries = self.entries.lock().expect("session registry lock");
        if let Some(entry) = entries.get_mut(&machine_id).filter(|entry| {
            connection.matches(entry)
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        }) {
            entry.report_apply_active.remove(&token);
            entry.report_apply_pending = !entry.report_apply_active.is_empty();
        }
    }

    fn native_catalog_negotiated(entry: &SessionEntry) -> bool {
        entry
            .capabilities
            .iter()
            .any(|capability| capability == CAPABILITY_GO_NATIVE_CATALOG_V1)
            && entry
                .capabilities
                .iter()
                .any(|capability| capability == CAPABILITY_GO_DECLARATIONS_V1)
    }

    #[cfg(any(test, feature = "testkit"))]
    pub(crate) async fn set_report_scope(
        &self,
        machine_id: Uuid,
        connection: impl Into<ConnectionMatch>,
        apply_token: Option<u64>,
        scopes: Vec<(String, String)>,
        publication: ReportScopePublication,
    ) -> Option<u64> {
        self.publish_report_scope(
            machine_id,
            connection,
            apply_token,
            scopes,
            publication,
            false,
        )
        .await
    }

    /// Запоминает подтверждённую текущим отчётом область ровно на этом соединении.
    /// Смена отчёта заменяет набор целиком; чужое соединение его не переписывает.
    /// Публикация нативного каталога входит в то же обновление и не живёт отдельно.
    pub(crate) async fn publish_report_scope(
        &self,
        machine_id: Uuid,
        connection: impl Into<ConnectionMatch>,
        apply_token: Option<u64>,
        scopes: Vec<(String, String)>,
        publication: ReportScopePublication,
        invalid_shutdown_scope: bool,
    ) -> Option<u64> {
        let connection = connection.into();
        let _gate = self.lock_authority(machine_id, connection).await?;
        let token = apply_token?;
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id).filter(|entry| {
            connection.matches(entry)
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        })?;
        if !entry.report_apply_active.contains(&token)
            || token <= entry.report_scope_apply_token
            || entry
                .report_apply_active
                .iter()
                .next_back()
                .is_some_and(|latest| *latest > token)
        {
            return None;
        }
        entry.report_apply_active.remove(&token);
        entry.report_scope_apply_token = token;
        entry.report_apply_pending = !entry.report_apply_active.is_empty();
        entry.readiness.clear();
        entry.report_generation = entry.report_generation.saturating_add(1);
        let generation = entry.report_generation;
        entry.legacy_poll_route = exact_legacy_account(&scopes)
            .zip(publication.restore_generation)
            .map(|(account, restore)| {
                let owner = publication.owner_id;
                entry
                    .legacy_poll_route
                    .take()
                    .filter(|r| r.owner == owner && r.restore == restore && r.account == account)
                    .unwrap_or_else(|| LegacyPollRoute {
                        owner,
                        restore,
                        account: account.into(),
                        connection: entry.info.connection_id,
                        incarnation: entry.key,
                        first_generation: generation,
                    })
            });
        entry.invalid_shutdown_scope = invalid_shutdown_scope;
        entry.report_scopes = Some(scopes);
        entry.report_sync_pending = true;
        entry.report_dirty_pairs.clear();
        entry.legacy_go_snapshot_synced_generation = None;
        entry.legacy_go_snapshot_queued_generation = None;
        entry.native_catalog = match (publication.restore_generation, publication.native_catalog) {
            (Some(restore_generation), Some(catalog))
                if Self::native_catalog_negotiated(entry)
                    && canterlot_proto::go_native_catalog::valid_native_catalog(&catalog) =>
            {
                Some(NativeCatalogSnapshot {
                    owner_id: publication.owner_id,
                    restore_generation,
                    report_generation: generation,
                    catalog,
                    sources: publication.effective_sources,
                })
            }
            _ => None,
        };
        entry
            .report_sync_watch
            .send_modify(|value| *value = value.wrapping_add(1));
        Some(generation)
    }

    /// Текущий проверенный снимок нативного каталога для точной живой области.
    /// Замок реестра удерживается только на время чтения и не пересекает ожидание базы.
    pub(crate) fn native_catalog_snapshot(
        &self,
        owner_id: Uuid,
        machine_id: Uuid,
        connection_id: Uuid,
        restore_generation: Uuid,
    ) -> Option<NativeCatalogRead> {
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id)?;
        let incarnation = entry.key;
        let snapshot =
            self.current_native_catalog(entry, owner_id, connection_id, restore_generation)?;
        Some(NativeCatalogRead {
            report_generation: snapshot.report_generation,
            incarnation,
            catalog: snapshot.catalog.clone(),
            sources: snapshot.sources.clone(),
        })
    }

    fn current_native_catalog<'a>(
        &self,
        entry: &'a mut SessionEntry,
        owner_id: Uuid,
        connection_id: Uuid,
        restore_generation: Uuid,
    ) -> Option<&'a NativeCatalogSnapshot> {
        if entry.info.connection_id != connection_id
            || entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
            || entry.cancel.is_cancelled()
            || entry.report_apply_pending
            || entry.report_sync_pending
            || entry.report_scopes.is_none()
            || !Self::native_catalog_negotiated(entry)
        {
            return None;
        }
        if self.refresh(entry) == Availability::Unavailable {
            return None;
        }
        let snapshot = entry.native_catalog.as_ref()?;
        if snapshot.owner_id != owner_id
            || snapshot.restore_generation != restore_generation
            || snapshot.report_generation != entry.report_generation
            || !canterlot_proto::go_native_catalog::valid_native_catalog(&snapshot.catalog)
        {
            return None;
        }
        Some(snapshot)
    }

    /// Ожидает окончания синхронизации текущего отчёта. Смена поколения будит
    /// ожидающего и переводит его на новую синхронизацию без преждевременного
    /// изменения области; отмена соединения завершает ожидание.
    pub(crate) async fn wait_report_sync(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
    ) -> ReportSyncWait {
        loop {
            let mut changed = {
                let entries = self.entries.lock().expect("session registry lock");
                let Some(entry) = entries.get(&machine_id).filter(|entry| {
                    entry.info.connection_id == connection_id
                        && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                        && !entry.cancel.is_cancelled()
                }) else {
                    return ReportSyncWait::Gone;
                };
                if !entry.report_sync_pending {
                    return ReportSyncWait::Ready;
                }
                entry.report_sync_watch.subscribe()
            };
            if changed.changed().await.is_err() {
                return ReportSyncWait::Gone;
            }
        }
    }

    /// Начальные снимки отчёта ставятся в очередь и снимают ожидание атомарно:
    /// только для своего поколения; старый отчёт не может открыть новую область
    /// или очистить её ожидание.
    pub(crate) async fn finish_report_scope_update_and_send(
        &self,
        machine_id: Uuid,
        connection: impl Into<ConnectionMatch>,
        generation: u64,
        scopes: &[(String, String)],
        messages: Vec<(QuotaFrameMeta, ControlDown)>,
    ) -> SnapshotFinish {
        let connection = connection.into();
        let Some(_gate) = self.lock_authority(machine_id, connection).await else {
            return SnapshotFinish::Stale;
        };
        let mut entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get_mut(&machine_id).filter(|entry| {
            connection.matches(entry)
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
                && entry.report_generation == generation
                && entry.report_scopes.as_deref() == Some(scopes)
        }) else {
            return SnapshotFinish::Stale;
        };
        let message_pairs: BTreeSet<(String, String)> = messages
            .iter()
            .filter_map(|(_, message)| {
                crate::limits_boundary::snapshot_provider_account(message)
                    .map(|(provider, account)| (provider.to_owned(), account.to_owned()))
            })
            .collect();
        let dirty: Vec<(String, String)> = entry
            .report_dirty_pairs
            .keys()
            .filter(|pair| message_pairs.contains(*pair))
            .cloned()
            .collect();
        if !dirty.is_empty() {
            return SnapshotFinish::Dirty(dirty);
        }
        let mut sent = 0;
        for (meta, message) in messages {
            let Some((provider, account)) =
                crate::limits_boundary::snapshot_provider_account(&message)
            else {
                continue;
            };
            let provider = provider.to_owned();
            let account = account.to_owned();
            if meta.generation != generation
                || entry
                    .snapshot_latest_seq
                    .get(&(provider.clone(), account.clone()))
                    != Some(&meta.seq)
            {
                continue;
            }
            match entry.commands.try_send(message) {
                Ok(()) => {
                    sent += 1;
                    entry.enqueue_snapshot_meta(generation, &provider, &account, meta);
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    entry.note_snapshot_retry(generation, &provider, &account);
                    tracing::debug!(
                        kind = "limits_snapshot_dropped",
                        provider = %provider,
                        machine_id = %machine_id,
                        "control queue full; replaceable limits snapshot dropped"
                    );
                }
                Err(_) => {}
            }
        }
        entry.report_sync_pending = false;
        entry.report_dirty_pairs.clear();
        entry
            .report_sync_watch
            .send_modify(|value| *value = value.wrapping_add(1));
        SnapshotFinish::Sent(sent)
    }

    /// Идёт ли ещё начальная или повторная синхронизация этого живого соединения.
    pub(crate) fn report_sync_pending(
        &self,
        machine_id: Uuid,
        connection: impl Into<ConnectionMatch>,
    ) -> bool {
        let connection = connection.into();
        let entries = self.entries.lock().expect("session registry lock");
        entries.get(&machine_id).is_some_and(|entry| {
            connection.matches(entry)
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
                && entry.report_sync_pending
        })
    }

    /// Единое решение о публикации старого снимка по паре для машины: под
    /// замком реестра обновляет доступность и смотрит текущую запись. Пока
    /// идёт синхронизация, пара получает новый номер изменения и отправка
    /// откладывается до перечитывания; после неё возвращается живой канал.
    pub(crate) fn decide_limits_snapshot(
        &self,
        machine_id: Uuid,
        provider: &str,
        account: &str,
    ) -> LimitsSnapshotDecision {
        let mut entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get_mut(&machine_id) else {
            return LimitsSnapshotDecision::Skip;
        };
        if entry.revoked.load(std::sync::atomic::Ordering::SeqCst) || entry.cancel.is_cancelled() {
            return LimitsSnapshotDecision::Skip;
        }
        let availability = self.refresh(entry);
        if availability == Availability::Unavailable
            || !entry.entry_scope_contains(provider, account)
        {
            return LimitsSnapshotDecision::Skip;
        }
        if entry.report_sync_pending {
            entry.report_dirty_next = entry.report_dirty_next.saturating_add(1);
            let revision = entry.report_dirty_next;
            entry
                .report_dirty_pairs
                .insert((provider.to_owned(), account.to_owned()), revision);
            return LimitsSnapshotDecision::Deferred;
        }
        LimitsSnapshotDecision::Publish(self.legacy_channel(entry, availability))
    }

    /// Текущий номер изменения пары до её чтения для синхронизации.
    pub(crate) fn report_pair_dirty_revision(
        &self,
        machine_id: Uuid,
        connection: impl Into<ConnectionMatch>,
        generation: u64,
        provider: &str,
        account: &str,
    ) -> Option<u64> {
        let connection = connection.into();
        let entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get(&machine_id).filter(|entry| {
            connection.matches(entry)
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        })?;
        if entry.report_generation != generation || !entry.entry_scope_contains(provider, account) {
            return None;
        }
        Some(
            entry
                .report_dirty_pairs
                .get(&(provider.to_owned(), account.to_owned()))
                .copied()
                .unwrap_or(0),
        )
    }

    /// Подтверждает, что прочитанная пара не была изменена во время чтения.
    pub(crate) fn commit_report_pair_load(
        &self,
        machine_id: Uuid,
        connection: impl Into<ConnectionMatch>,
        generation: u64,
        provider: &str,
        account: &str,
        revision: u64,
    ) -> SnapshotLoad {
        let connection = connection.into();
        let mut entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get_mut(&machine_id).filter(|entry| {
            connection.matches(entry)
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        }) else {
            return SnapshotLoad::Stale;
        };
        if entry.report_generation != generation || !entry.entry_scope_contains(provider, account) {
            return SnapshotLoad::Stale;
        }
        let pair = (provider.to_owned(), account.to_owned());
        let current = entry.report_dirty_pairs.get(&pair).copied().unwrap_or(0);
        if current != revision {
            return SnapshotLoad::Dirty;
        }
        if current != 0 {
            entry.report_dirty_pairs.remove(&pair);
        }
        SnapshotLoad::Current
    }

    /// Занимает порядковый номер снимка до чтения данных: старый загрузчик не
    /// получит более поздний номер, даже если вернётся после нового.
    pub(crate) fn reserve_snapshot_order(
        &self,
        machine_id: Uuid,
        connection: impl Into<ConnectionMatch>,
        expected_generation: u64,
        provider: &str,
        account: &str,
    ) -> Option<QuotaFrameMeta> {
        let connection = connection.into();
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id).filter(|entry| {
            connection.matches(entry)
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        })?;
        if entry.report_generation != expected_generation
            || !entry.entry_scope_contains(provider, account)
        {
            return None;
        }
        entry.snapshot_next_seq = entry.snapshot_next_seq.saturating_add(1);
        let seq = entry.snapshot_next_seq;
        entry
            .snapshot_latest_seq
            .insert((provider.to_owned(), account.to_owned()), seq);
        Some(QuotaFrameMeta::snapshot(expected_generation, seq))
    }

    /// Ставит снимок с заранее занятым номером. Полный канал не считается доставкой;
    /// более позднее резервирование по паре отменяет старую выдачу.
    pub(crate) fn try_enqueue_snapshot_ordered(
        &self,
        machine_id: Uuid,
        connection: impl Into<ConnectionMatch>,
        meta: QuotaFrameMeta,
        provider: &str,
        account: &str,
        message: ControlDown,
    ) -> SnapshotEnqueue {
        let connection = connection.into();
        let mut entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get_mut(&machine_id).filter(|entry| {
            connection.matches(entry)
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        }) else {
            return SnapshotEnqueue::Stale;
        };
        let pair = (provider.to_owned(), account.to_owned());
        if meta.generation != entry.report_generation
            || !entry.entry_scope_contains(provider, account)
            || entry.snapshot_latest_seq.get(&pair) != Some(&meta.seq)
        {
            return SnapshotEnqueue::Stale;
        }
        match entry.commands.try_send(message) {
            Ok(()) => {
                entry.enqueue_snapshot_meta(meta.generation, provider, account, meta);
                SnapshotEnqueue::Sent
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => SnapshotEnqueue::Full,
            Err(_) => SnapshotEnqueue::Stale,
        }
    }

    /// Занимает поколение и порядок опроса до резервирования интервала в базе.
    pub(crate) fn reserve_poll_order(
        &self,
        machine_id: Uuid,
        incarnation: Uuid,
        expected_generation: u64,
        provider: &str,
        account: &str,
        claimed_at: DateTime<Utc>,
    ) -> Option<QuotaFrameMeta> {
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id).filter(|entry| {
            entry.key == incarnation
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        })?;
        if entry.report_generation != expected_generation
            || !entry.entry_scope_contains(provider, account)
        {
            return None;
        }
        entry.poll_next_seq = entry.poll_next_seq.saturating_add(1);
        let seq = entry.poll_next_seq;
        Some(QuotaFrameMeta {
            generation: expected_generation,
            seq,
            poll_claim: Some(claimed_at),
            controlled_poll: None,
        })
    }

    /// Проверяет, что занятый номер опроса всё ещё последний в текущем поколении.
    pub(crate) fn poll_order_current(
        &self,
        machine_id: Uuid,
        incarnation: Uuid,
        meta: QuotaFrameMeta,
        provider: &str,
        account: &str,
    ) -> bool {
        let entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get(&machine_id).filter(|entry| {
            entry.key == incarnation
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        }) else {
            return false;
        };
        meta.generation == entry.report_generation
            && entry.entry_scope_contains(provider, account)
            && meta.seq
                > entry
                    .poll_latest_seq
                    .get(&(provider.to_owned(), account.to_owned()))
                    .copied()
                    .unwrap_or(0)
    }

    /// Передаёт заранее зарезервированный кадр опроса и его метаданные под одним
    /// замком, чтобы порядок очереди и очереди метаданных не разошёлся.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_reserved_poll(
        &self,
        machine_id: Uuid,
        incarnation: Uuid,
        meta: QuotaFrameMeta,
        provider: &str,
        account: &str,
        permit: mpsc::Permit<'_, ControlDown>,
        command: ControlDown,
    ) -> bool {
        let mut entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get_mut(&machine_id).filter(|entry| {
            entry.key == incarnation
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        }) else {
            return false;
        };
        let pair = (provider.to_owned(), account.to_owned());
        let latest = entry.poll_latest_seq.get(&pair).copied().unwrap_or(0);
        if meta.generation != entry.report_generation
            || !entry.entry_scope_contains(provider, account)
            || meta.seq <= latest
        {
            return false;
        }
        entry.poll_latest_seq.insert(pair.clone(), meta.seq);
        entry.poll_meta.entry(pair).or_default().push_back(meta);
        permit.send(command);
        true
    }

    /// Метаданные очередного кадра снимка по паре: поколение и порядок.
    pub(crate) fn take_snapshot_meta(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        provider: &str,
        account: &str,
    ) -> Option<QuotaFrameMeta> {
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id)?;
        if entry.info.connection_id != connection_id
            || entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
            || entry.cancel.is_cancelled()
        {
            return None;
        }
        let pair = (provider.to_owned(), account.to_owned());
        let front = entry.snapshot_meta.get_mut(&pair)?.pop_front()?;
        if entry
            .snapshot_meta
            .get(&pair)
            .is_some_and(VecDeque::is_empty)
        {
            entry.snapshot_meta.remove(&pair);
        }
        Some(front)
    }

    /// Метаданные очередного кадра опроса по паре: поколение, порядок и резерв.
    pub(crate) fn take_poll_meta(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        provider: &str,
        account: &str,
    ) -> Option<QuotaFrameMeta> {
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id)?;
        if entry.info.connection_id != connection_id
            || entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
            || entry.cancel.is_cancelled()
        {
            return None;
        }
        let pair = (provider.to_owned(), account.to_owned());
        let front = entry.poll_meta.get_mut(&pair)?.pop_front()?;
        if entry.poll_meta.get(&pair).is_some_and(VecDeque::is_empty) {
            entry.poll_meta.remove(&pair);
        }
        Some(front)
    }

    /// Кадр всё ещё относится к текущему поколению, паре и последнему кадру своего вида.
    pub(crate) fn frame_meta_current(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        provider: &str,
        account: &str,
        is_snapshot: bool,
        meta: QuotaFrameMeta,
    ) -> bool {
        let entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get(&machine_id).filter(|entry| {
            entry.info.connection_id == connection_id
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        }) else {
            return false;
        };
        if meta.generation != entry.report_generation
            || !entry.entry_scope_contains(provider, account)
        {
            return false;
        }
        let pair = (provider.to_owned(), account.to_owned());
        if is_snapshot {
            entry.snapshot_latest_seq.get(&pair) == Some(&meta.seq)
        } else {
            entry.poll_latest_seq.get(&pair) == Some(&meta.seq)
        }
    }

    /// Кадр передан потоку: только совпавшее поколение и пара меняют состояние.
    pub(crate) fn settle_frame_delivered(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        provider: &str,
        account: &str,
        is_snapshot: bool,
        meta: QuotaFrameMeta,
    ) {
        let mut entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get_mut(&machine_id).filter(|entry| {
            entry.info.connection_id == connection_id
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        }) else {
            return;
        };
        if meta.generation != entry.report_generation
            || !entry.entry_scope_contains(provider, account)
        {
            return;
        }
        let pair = (provider.to_owned(), account.to_owned());
        let latest = entry.snapshot_latest_seq.get(&pair) == Some(&meta.seq);
        if is_snapshot && latest {
            entry.snapshot_retries.remove(&pair);
        }
        if is_snapshot && provider == "opencode" && entry.legacy_scope_matches(account) {
            entry.legacy_go_snapshot_synced_generation = Some(meta.generation);
            if latest {
                entry.legacy_go_snapshot_queued_generation = None;
            }
        }
    }

    /// Кадр снят до выдачи: очищаем только своё поколение и при необходимости
    /// планируем перечитать последний снимок этой пары.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn settle_frame_dropped(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        provider: &str,
        account: &str,
        is_snapshot: bool,
        meta: QuotaFrameMeta,
        allow_retry: bool,
    ) {
        let mut entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get_mut(&machine_id).filter(|entry| {
            entry.info.connection_id == connection_id
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        }) else {
            return;
        };
        if meta.generation != entry.report_generation {
            return;
        }
        let pair = (provider.to_owned(), account.to_owned());
        let latest = entry.snapshot_latest_seq.get(&pair) == Some(&meta.seq);
        if is_snapshot && latest {
            if provider == "opencode"
                && entry.legacy_scope_matches(account)
                && entry.legacy_go_snapshot_queued_generation == Some(meta.generation)
            {
                entry.legacy_go_snapshot_queued_generation = None;
            }
            if allow_retry
                && entry.entry_scope_contains(provider, account)
                && !(provider == "opencode"
                    && (entry.legacy_go_disputed || entry.legacy_go_suppressed))
            {
                entry.snapshot_retries.insert(pair, meta.generation);
            }
        }
    }

    /// Потерянный под давлением снимок будет перечитан для той же пары.
    pub(crate) fn note_snapshot_retry(
        &self,
        machine_id: Uuid,
        connection: impl Into<ConnectionMatch>,
        generation: u64,
        provider: &str,
        account: &str,
    ) {
        let connection = connection.into();
        let mut entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get_mut(&machine_id).filter(|entry| {
            connection.matches(entry)
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        }) else {
            return;
        };
        entry.note_snapshot_retry(generation, provider, account);
    }

    /// Забрать пары для повторного чтения текущего поколения, без ожидания отчёта.
    pub(crate) fn take_snapshot_retry_targets(
        &self,
        machine_id: Uuid,
        connection: impl Into<ConnectionMatch>,
    ) -> Option<(u64, Vec<(String, String)>)> {
        let connection = connection.into();
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id).filter(|entry| {
            connection.matches(entry)
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        })?;
        let generation = entry.report_generation;
        entry
            .snapshot_retries
            .retain(|_, retry_generation| *retry_generation >= generation);
        if entry.report_apply_pending || entry.report_sync_pending {
            return None;
        }
        let mut pairs = Vec::new();
        for ((provider, account), retry_generation) in std::mem::take(&mut entry.snapshot_retries) {
            if retry_generation == generation && entry.entry_scope_contains(&provider, &account) {
                pairs.push((provider, account));
            }
        }
        (!pairs.is_empty()).then_some((generation, pairs))
    }

    pub(crate) fn has_snapshot_retries(
        &self,
        machine_id: Uuid,
        connection: impl Into<ConnectionMatch>,
    ) -> bool {
        let connection = connection.into();
        let entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get(&machine_id).filter(|entry| {
            connection.matches(entry)
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        }) else {
            return false;
        };
        !entry.report_apply_pending
            && !entry.report_sync_pending
            && entry
                .snapshot_retries
                .values()
                .any(|generation| *generation == entry.report_generation)
    }

    /// Разрешающий статус OpenCode передан этому соединению.
    pub(crate) fn mark_legacy_go_status_allowed(&self, lease: &ControlLease) {
        let mut entries = self.entries.lock().expect("session registry lock");
        if let Some(entry) = entries.get_mut(&lease.machine_id).filter(|entry| {
            entry.key == lease.key
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        }) {
            entry.legacy_go_status_allowed = true;
        }
    }

    fn connection_scope(entry: &SessionEntry, capabilities: Vec<String>) -> LiveConnectionScope {
        LiveConnectionScope {
            report_scopes: entry.report_scopes.clone(),
            report_generation: entry.report_generation,
            report_sync_pending: entry.report_sync_pending,
            #[cfg(feature = "testkit")]
            testkit_legacy_db_fallback: entry.testkit_legacy_db_fallback,
            announced_account: entry.legacy_go_account.clone(),
            disputed: entry.legacy_go_disputed,
            suppressed: entry.legacy_go_suppressed,
            capabilities,
        }
    }

    /// Снимок текущего соединения для проверки живого отчёта о лимитах.
    pub(crate) fn live_connection_scope(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
    ) -> Option<LiveConnectionScope> {
        let entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get(&machine_id)?;
        if entry.info.connection_id != connection_id
            || entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
            || entry.cancel.is_cancelled()
        {
            return None;
        }
        Some(Self::connection_scope(entry, entry.capabilities.clone()))
    }

    #[cfg(test)]
    pub(crate) async fn set_legacy_go_account(&self, lease: &ControlLease, account: &str) {
        self.announce_legacy_go(lease, account, None).await;
    }

    /// Обе метки принадлежат одному объявлению и не переживают смену Control.
    pub(crate) async fn announce_legacy_go(
        &self,
        lease: &ControlLease,
        account: &str,
        interrupted: Option<&str>,
    ) {
        let _gate = self.authority_gate(lease.machine_id).lock_owned().await;
        let mut entries = self.entries.lock().expect("session registry lock");
        if let Some(entry) = entries.get_mut(&lease.machine_id).filter(|entry| {
            entry.key == lease.key
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        }) {
            entry.legacy_go_account = Some(account.to_owned());
            entry.interrupted_account = interrupted.map(str::to_owned);
            if interrupted.is_some() {
                entry.legacy_go_suppressed = true;
            }
            entry.legacy_go_snapshot_synced_generation = None;
            entry.legacy_go_snapshot_queued_generation = None;
        }
    }

    /// Противоречивое объявление закрывает спорный старый OpenCode на этом
    /// соединении, не закрывая остальные провайдеры и контроль.
    pub(crate) async fn dispute_legacy_go_account(&self, lease: &ControlLease) {
        let _gate = self.authority_gate(lease.machine_id).lock_owned().await;
        let mut entries = self.entries.lock().expect("session registry lock");
        if let Some(entry) = entries.get_mut(&lease.machine_id).filter(|entry| {
            entry.key == lease.key
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        }) {
            entry.legacy_go_disputed = true;
            entry.legacy_go_account = None;
            entry.legacy_go_snapshot_synced_generation = None;
            entry.legacy_go_snapshot_queued_generation = None;
        }
    }

    /// Отмечает окончательное подавление на этом соединении; новое соединение
    /// начинает без него.
    pub(crate) async fn mark_legacy_go_suppressed(&self, lease: &ControlLease) {
        let _gate = self.authority_gate(lease.machine_id).lock_owned().await;
        let mut entries = self.entries.lock().expect("session registry lock");
        if let Some(entry) = entries.get_mut(&lease.machine_id).filter(|entry| {
            entry.key == lease.key
                && !entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
                && !entry.cancel.is_cancelled()
        }) {
            entry.legacy_go_suppressed = true;
        }
    }

    fn legacy_channel(
        &self,
        entry: &mut SessionEntry,
        availability: Availability,
    ) -> LegacyControlChannel {
        LegacyControlChannel {
            sender: entry.commands.clone(),
            machine_id: entry.info.machine_id,
            connection_id: entry.info.connection_id,
            incarnation: entry.key,
            capabilities: entry.capabilities.clone(),
            invalid_shutdown_scope: entry.invalid_shutdown_scope,
            interrupted_account: entry.interrupted_account.clone(),
            announced_account: entry.legacy_go_account.clone(),
            suppressed: entry.legacy_go_suppressed,
            disputed: entry.legacy_go_disputed,
            report_scopes: entry.report_scopes.clone(),
            report_generation: entry.report_generation,
            report_sync_pending: entry.report_sync_pending,
            report_apply_pending: entry.report_apply_pending,
            data_was_attached: entry.first_data.is_some(),
            #[cfg(feature = "testkit")]
            testkit_legacy_db_fallback: entry.testkit_legacy_db_fallback,
            snapshot_synced: entry.legacy_go_snapshot_synced_generation
                == Some(entry.report_generation),
            snapshot_queued: entry.legacy_go_snapshot_queued_generation
                == Some(entry.report_generation),
            status_allowed: entry.legacy_go_status_allowed,
            availability,
        }
    }

    /// Живой управляющий канал машины для решения о старом адресе лимитов.
    pub(crate) fn legacy_control_channel(&self, machine_id: Uuid) -> Option<LegacyControlChannel> {
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id)?;
        if entry.revoked.load(std::sync::atomic::Ordering::SeqCst) || entry.cancel.is_cancelled() {
            return None;
        }
        let availability = self.refresh(entry);
        if availability == Availability::Unavailable {
            return None;
        }
        Some(self.legacy_channel(entry, availability))
    }

    /// Тот же канал, но только если идентичность соединения не сменилась.
    pub(crate) fn legacy_control_channel_for_connection(
        &self,
        machine_id: Uuid,
        connection: impl Into<ConnectionMatch>,
    ) -> Option<LegacyControlChannel> {
        let connection = connection.into();
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id)?;
        if !connection.matches(entry)
            || entry.revoked.load(std::sync::atomic::Ordering::SeqCst)
            || entry.cancel.is_cancelled()
        {
            return None;
        }
        let availability = self.refresh(entry);
        if availability == Availability::Unavailable {
            return None;
        }
        Some(self.legacy_channel(entry, availability))
    }

    pub fn has_capability(&self, machine_id: Uuid, capability: &str) -> bool {
        self.entries
            .lock()
            .expect("session registry lock")
            .get(&machine_id)
            .is_some_and(|e| e.capabilities.iter().any(|c| c == capability))
    }

    pub fn capabilities(&self, machine_id: Uuid) -> Vec<String> {
        self.entries
            .lock()
            .expect("session registry lock")
            .get(&machine_id)
            .map(|entry| entry.capabilities.clone())
            .unwrap_or_default()
    }

    pub(crate) fn capabilities_for_connection(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
    ) -> Option<Vec<String>> {
        self.entries
            .lock()
            .expect("session registry lock")
            .get(&machine_id)
            .filter(|entry| entry.info.connection_id == connection_id)
            .map(|entry| entry.capabilities.clone())
    }

    pub(crate) fn set_quiet_session(
        &self,
        lease: &ControlLease,
        hello: &Hello,
        capabilities: &[String],
    ) {
        use crate::maintenance_quiet::CAPABILITY;
        let negotiated = capabilities.iter().any(|cap| cap == CAPABILITY);
        let announcement = if negotiated {
            hello.job_quiet.clone()
        } else {
            None
        };
        let journal_id = if negotiated {
            Uuid::parse_str(&hello.cj_journal_id).ok()
        } else {
            None
        };
        let mut entries = self.entries.lock().expect("session registry lock");
        if let Some(entry) = entries.get_mut(&lease.machine_id).filter(|entry| {
            entry.key == lease.key
                && !entry.revoked.load(Ordering::Acquire)
                && !entry.cancel.is_cancelled()
        }) {
            let connection_id = entry.info.connection_id;
            entry.quiet.install(announcement, journal_id, connection_id);
        }
    }

    pub(crate) fn quiet_peer(
        &self,
        machine_id: Uuid,
    ) -> Result<crate::maintenance_quiet::QuietPeer, crate::maintenance_quiet::QuietPeerError> {
        use crate::maintenance_quiet::{CAPABILITY, QuietPeerError};
        let entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get(&machine_id) else {
            return Err(QuietPeerError::NoSession);
        };
        if entry.revoked.load(Ordering::Acquire)
            || entry.cancel.is_cancelled()
            || entry.info.last_heartbeat.elapsed() >= self.timers.unavailable_after
        {
            return Err(QuietPeerError::NoSession);
        }
        if !entry.capabilities.iter().any(|cap| cap == CAPABILITY) {
            return Err(QuietPeerError::CapabilityMissing);
        }
        entry.quiet.peer(entry.info.connection_id)
    }

    pub(crate) fn send_quiet_request(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        request: canterlot_proto::worker::v1::JobQuietRequest,
    ) -> Result<
        crate::maintenance_quiet::QuietReplyReceiver,
        crate::maintenance_quiet::QuietSendError,
    > {
        use crate::maintenance_quiet::{CAPABILITY, QuietSendError};
        let (waiter, receiver) = oneshot::channel();
        let request_id = request.request_id.clone();
        let mut entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get_mut(&machine_id) else {
            return Err(QuietSendError::NoSession);
        };
        if entry.info.connection_id != connection_id
            || entry.revoked.load(Ordering::Acquire)
            || entry.cancel.is_cancelled()
            || entry.info.last_heartbeat.elapsed() >= self.timers.unavailable_after
        {
            return Err(QuietSendError::NoSession);
        }
        if !entry.capabilities.iter().any(|cap| cap == CAPABILITY) {
            return Err(QuietSendError::CapabilityMissing);
        }
        entry.quiet.begin_request(request.clone(), waiter)?;
        let frame = ControlDown {
            msg: Some(canterlot_proto::worker::v1::control_down::Msg::JobQuietRequest(request)),
        };
        match entry.commands.try_send(frame) {
            Ok(()) => Ok(receiver),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                entry.quiet.cancel_request(&request_id);
                Err(QuietSendError::Closed)
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                entry.quiet.cancel_request(&request_id);
                Err(QuietSendError::Full)
            }
        }
    }

    pub(crate) fn receive_quiet_reply(
        &self,
        lease: &ControlLease,
        reply: &canterlot_proto::worker::v1::JobQuietReply,
    ) -> bool {
        let mut entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get_mut(&lease.machine_id).filter(|entry| {
            entry.key == lease.key
                && !entry.revoked.load(Ordering::Acquire)
                && !entry.cancel.is_cancelled()
        }) else {
            return false;
        };
        entry.quiet.receive_reply(reply)
    }

    pub(crate) fn cancel_quiet_request(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        request_id: &str,
    ) {
        let mut entries = self.entries.lock().expect("session registry lock");
        if let Some(entry) = entries.get_mut(&machine_id)
            && entry.info.connection_id == connection_id
            && !entry.revoked.load(Ordering::Acquire)
            && !entry.cancel.is_cancelled()
        {
            entry.quiet.cancel_request(request_id);
        }
    }

    /// Одна синхронная проверка всех участников под общим замком реестра:
    /// текущее соединение, возможность, поколения и (для тишины) сохранённое
    /// доказательство ещё живы. Возвращает первую машину, не прошедшую проверку.
    pub(crate) fn quiet_members_current(
        &self,
        checks: &[crate::maintenance_quiet::QuietMemberCheck],
        require_proof: bool,
    ) -> Option<Uuid> {
        use crate::maintenance_quiet::CAPABILITY;
        let entries = self.entries.lock().expect("session registry lock");
        for check in checks {
            let Some(entry) = entries.get(&check.machine_id) else {
                return Some(check.machine_id);
            };
            if entry.revoked.load(Ordering::Acquire)
                || entry.cancel.is_cancelled()
                || entry.info.last_heartbeat.elapsed() >= self.timers.unavailable_after
                || entry.info.connection_id != check.connection_id
                || !entry.capabilities.iter().any(|cap| cap == CAPABILITY)
            {
                return Some(check.machine_id);
            }
            let Ok(peer) = entry.quiet.peer(entry.info.connection_id) else {
                return Some(check.machine_id);
            };
            if peer.connection_id != check.connection_id
                || peer.journal_id != check.journal_id
                || peer.process_generation != check.process_generation
                || peer.lease_generation != check.lease_generation
            {
                return Some(check.machine_id);
            }
            if require_proof
                && !check
                    .reply
                    .as_ref()
                    .is_some_and(|reply| entry.quiet.proof_matches(reply))
            {
                return Some(check.machine_id);
            }
        }
        None
    }

    pub fn observe_clock(
        &self,
        machine_id: Uuid,
        machine_ms: u64,
        received_at: chrono::DateTime<chrono::Utc>,
    ) {
        let mut entries = self.entries.lock().expect("session registry lock");
        if let Some(entry) = entries.get_mut(&machine_id) {
            Self::record_clock(entry, machine_ms, received_at);
        }
    }

    fn record_clock(entry: &mut SessionEntry, machine_ms: u64, received_at: DateTime<Utc>) {
        if machine_ms == 0 {
            return;
        }
        let Some(at) = i64::try_from(machine_ms)
            .ok()
            .and_then(chrono::DateTime::from_timestamp_millis)
        else {
            return;
        };
        let received_at = DateTime::from_timestamp_micros(received_at.timestamp_micros())
            .expect("valid clock sample");
        entry.clock_samples.push_back(received_at - at);
        if entry.clock_samples.len() > 8 {
            entry.clock_samples.pop_front();
        }
    }

    pub fn clock_offset(&self, machine_id: Uuid) -> Option<chrono::Duration> {
        self.entries
            .lock()
            .expect("session registry lock")
            .get(&machine_id)?
            .clock_samples
            .iter()
            .min()
            .copied()
    }

    pub fn to_hub_time(
        &self,
        machine_id: Uuid,
        machine_ms: u64,
    ) -> Option<chrono::DateTime<chrono::Utc>> {
        if machine_ms == 0 {
            return None;
        }
        chrono::DateTime::from_timestamp_millis(i64::try_from(machine_ms).ok()?)?
            .checked_add_signed(self.clock_offset(machine_id)?)
    }

    pub fn availability(&self, machine_id: Uuid) -> Availability {
        let mut entries = self.entries.lock().expect("session registry lock");
        entries
            .get_mut(&machine_id)
            .map_or(Availability::Unavailable, |entry| self.refresh(entry))
    }

    pub fn is_reconciled(&self, machine_id: Uuid) -> bool {
        self.entries
            .lock()
            .expect("session registry lock")
            .get(&machine_id)
            .is_some_and(|entry| entry.reconciled)
    }

    /// Возможности и неявное согласование публикуются одной записью реестра.
    pub(crate) fn accept_control(
        &self,
        lease: &ControlLease,
        capabilities: &[String],
    ) -> Option<ControlAcceptance> {
        self.with_current_control(lease, |entry| {
            let acceptance = ControlAcceptance {
                data_incarnation: go_native_execution::offers_data_incarnation(capabilities)
                    .then(Uuid::now_v7),
            };
            entry.control_acceptance = Some(acceptance);
            entry.capabilities = capabilities.to_vec();
            if !capabilities
                .iter()
                .any(|capability| capability == CAPABILITY_EXEC_V1)
            {
                self.reconcile_entry(entry);
            }
            acceptance
        })
    }

    pub(crate) fn reconcile_control(&self, lease: &ControlLease) -> bool {
        self.with_current_control(lease, |entry| self.reconcile_entry(entry))
            .is_some()
    }

    fn with_current_control<T>(
        &self,
        lease: &ControlLease,
        update: impl FnOnce(&mut SessionEntry) -> T,
    ) -> Option<T> {
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&lease.machine_id).filter(|entry| {
            entry.key == lease.key
                && !entry.revoked.load(Ordering::Acquire)
                && !entry.cancel.is_cancelled()
        })?;
        Some(update(entry))
    }

    fn reconcile_entry(&self, entry: &mut SessionEntry) {
        entry.reconciled = true;
        let availability = self.refresh(entry);
        if availability == Availability::Available {
            let _ = self.changes.send((entry.info.machine_id, availability));
        }
    }

    #[cfg(test)]
    pub(crate) fn mark_accepted(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        capabilities: &[String],
    ) {
        {
            let mut entries = self.entries.lock().expect("session registry lock");
            if let Some(entry) = entries
                .get_mut(&machine_id)
                .filter(|entry| entry.info.connection_id == connection_id)
            {
                entry.capabilities = capabilities.to_vec();
            }
        }
        if !capabilities
            .iter()
            .any(|capability| capability == CAPABILITY_EXEC_V1)
        {
            self.mark_reconciled(machine_id, connection_id);
        }
    }

    #[cfg(feature = "testkit")]
    pub(crate) fn mark_testkit_legacy_db_fallback(&self, machine_id: Uuid, connection_id: Uuid) {
        let mut entries = self.entries.lock().expect("session registry lock");
        if let Some(entry) = entries
            .get_mut(&machine_id)
            .filter(|entry| entry.info.connection_id == connection_id)
        {
            entry.testkit_legacy_db_fallback = true;
        }
    }

    #[cfg(feature = "testkit")]
    pub fn expire_control_for_tests(&self, machine_id: Uuid) {
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries
            .get_mut(&machine_id)
            .expect("test control connection");
        entry.info.last_heartbeat -= self.timers.unavailable_after;
    }

    /// Тестовый шов: зарегистрировать машину с capabilities без полного handshake.
    #[cfg(feature = "testkit")]
    pub fn connect_for_tests(&self, machine_id: Uuid, capabilities: &[String]) -> TestLease {
        self.connect_for_tests_with_credential(machine_id, capabilities, Vec::new())
    }

    /// То же с дайджестом действующего токена машины: поток данных подключён (машина
    /// `available`), проверка отзыва учётных данных
    /// (раз в секунду) такое соединение не снимает, и оно живёт, пока жив guard.
    #[cfg(feature = "testkit")]
    pub fn connect_for_tests_with_credential(
        &self,
        machine_id: Uuid,
        capabilities: &[String],
        credential: Vec<u8>,
    ) -> TestLease {
        let connection = Uuid::now_v7();
        let (lease, commands) = self
            .register(machine_id, connection, credential.clone())
            .expect("test slot free");
        self.mark_testkit_legacy_db_fallback(machine_id, connection);
        assert!(
            self.accept_control(&lease, capabilities).is_some(),
            "test control is current"
        );
        // Поток данных подключён только при настоящем токене: без него машина `degraded`.
        let data = if credential.is_empty() {
            None
        } else {
            self.attach_data(machine_id, connection, &credential)
        };
        TestLease {
            _lease: lease,
            commands,
            _data: data,
        }
    }

    #[cfg(test)]
    pub(crate) fn mark_reconciled(&self, machine_id: Uuid, connection_id: Uuid) {
        let mut entries = self.entries.lock().expect("session registry lock");
        if let Some(entry) = entries
            .get_mut(&machine_id)
            .filter(|entry| entry.info.connection_id == connection_id)
        {
            self.reconcile_entry(entry);
        }
    }

    /// Производитель проверяет encoded_len() перед постановкой команды в очередь.
    pub fn command_sender(&self, machine_id: Uuid) -> Option<mpsc::Sender<ControlDown>> {
        self.command_session(machine_id)
            .map(|(sender, _, _)| sender)
    }

    pub(crate) fn command_session(
        &self,
        machine_id: Uuid,
    ) -> Option<(mpsc::Sender<ControlDown>, Uuid, Vec<u8>)> {
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id)?;
        (self.refresh(entry) != Availability::Unavailable).then(|| {
            (
                entry.commands.clone(),
                entry.info.connection_id,
                entry.credential.clone(),
            )
        })
    }

    pub(crate) fn try_send_current_command(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        sender: &mpsc::Sender<ControlDown>,
        command: canterlot_proto::worker::v1::Command,
    ) -> Result<(), CommandSendError> {
        let entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get(&machine_id).ok_or(CommandSendError::Replaced)?;
        if entry.info.connection_id != connection_id
            || !entry.commands.same_channel(sender)
            || entry.revoked.load(Ordering::Acquire)
            || entry.cancel.is_cancelled()
        {
            return Err(CommandSendError::Replaced);
        }
        entry
            .commands
            .try_send(ControlDown {
                msg: Some(control_down::Msg::Command(command)),
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Closed(_) => CommandSendError::Closed,
                mpsc::error::TrySendError::Full(_) => CommandSendError::Full,
            })
    }

    /// Перед вызовом проверяют право выдачи именно этой команды и реквизит
    /// текущего воплощения в БД. Вызывающий удерживает замки этой транзакции
    /// до выдачи. Поколение отчёта берут из того же снимка реестра, по которому
    /// получено доказательство. Успех означает только постановку в очередь.
    #[doc(hidden)]
    pub fn try_enqueue_native_command(
        &self,
        scope: NativeCommandScope,
        credential: &[u8],
        frame: ControlDown,
    ) -> Result<(), NativeCommandEnqueueError> {
        self.try_enqueue_native_command_with_gates(ReleaseGates::RELEASE, scope, credential, frame)
    }

    fn try_enqueue_native_command_with_gates(
        &self,
        release: ReleaseGates,
        scope: NativeCommandScope,
        credential: &[u8],
        frame: ControlDown,
    ) -> Result<(), NativeCommandEnqueueError> {
        use NativeCommandEnqueueError::{Closed, Full, InvalidFrame, ReleaseDisabled, StaleScope};

        if !release.go_native_execution() {
            return Err(ReleaseDisabled);
        }
        let Some(control_down::Msg::Command(command)) = &frame.msg else {
            return Err(InvalidFrame);
        };
        let binding = match &command.kind {
            Some(command::Kind::GoNativeStart(value)) => value.binding.as_ref(),
            // Для ввода требуется отдельный конверт с одноразовым предложением.
            Some(command::Kind::GoNativeInput(_)) => return Err(InvalidFrame),
            Some(command::Kind::GoNativeSteer(value)) => value.binding.as_ref(),
            Some(command::Kind::GoNativeCompact(value)) => value.binding.as_ref(),
            _ => None,
        };
        if !binding.is_some_and(|binding| {
            binding.target_machine_id == scope.machine.to_string()
                && binding.restore_generation == scope.restore.to_string()
        }) || frame.encoded_len() > MAX_MESSAGE_BYTES
            || !go_native_execution::valid_command(command)
        {
            return Err(InvalidFrame);
        }

        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&scope.machine).ok_or(StaleScope)?;
        if entry.key != scope.incarnation
            || credential.is_empty()
            || entry.credential != credential
            || !entry.reconciled
            || !entry
                .capabilities
                .iter()
                .any(|capability| capability == CAPABILITY_GO_NATIVE_EXECUTION_V1)
            || !self
                .current_native_catalog(entry, scope.owner, scope.connection, scope.restore)
                .is_some_and(|catalog| catalog.report_generation == scope.report_generation)
            || entry.availability != Availability::Available
        {
            return Err(StaleScope);
        }
        entry.commands.try_send(frame).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => Full,
            mpsc::error::TrySendError::Closed(_) => Closed,
        })
    }

    /// Проверка токена по базе должна относиться к тому же воплощению,
    /// даже если клиент повторно назвал UUID управляющего соединения.
    pub(crate) fn control_credential_for_incarnation(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        incarnation: Uuid,
    ) -> Option<Vec<u8>> {
        let entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get(&machine_id)?;
        (entry.key == incarnation
            && entry.info.connection_id == connection_id
            && !entry.revoked.load(Ordering::Acquire)
            && !entry.cancel.is_cancelled())
        .then(|| entry.credential.clone())
    }

    /// Управляющий канал именованного опроса Go вместе с соединением: отправитель
    /// и текущий идентификатор берутся под одним замком реестра.
    pub(crate) fn go_usage_poll_channel(
        &self,
        machine_id: Uuid,
        capability: &str,
    ) -> Option<(mpsc::Sender<ControlDown>, Uuid)> {
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id)?;
        if entry.revoked.load(Ordering::SeqCst)
            || entry.cancel.is_cancelled()
            || self.refresh(entry) == Availability::Unavailable
            || !entry.capabilities.iter().any(|known| known == capability)
        {
            return None;
        }
        Some((entry.commands.clone(), entry.info.connection_id))
    }

    /// Положительная проверка текущей согласованной и неотозванной личности
    /// соединения: ответ принимается только после ожидания замков, пока она жива.
    pub(crate) fn go_usage_poll_current(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        capability: &str,
    ) -> bool {
        let mut entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get_mut(&machine_id) else {
            return false;
        };
        if entry.info.connection_id != connection_id
            || entry.revoked.load(Ordering::SeqCst)
            || entry.cancel.is_cancelled()
        {
            return false;
        }
        if self.refresh(entry) == Availability::Unavailable {
            return false;
        }
        entry.capabilities.iter().any(|known| known == capability)
    }

    /// Управляющий канал и аренда предпроверки одним снимком: отправитель,
    /// соединение и наличие возможности берутся под одним замком, замена
    /// потока между отдельными снимками невозможна.
    fn precheck_channel(
        &self,
        machine_id: Uuid,
    ) -> Option<(mpsc::Sender<ControlDown>, Uuid, bool, CancellationToken)> {
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id)?;
        if self.refresh(entry) == Availability::Unavailable {
            return None;
        }
        let has_capability = entry
            .capabilities
            .iter()
            .any(|capability| capability == CAPABILITY_SCHEDULE_PRECHECK_V1);
        Some((
            entry.commands.clone(),
            entry.info.connection_id,
            has_capability,
            entry.cancel.clone(),
        ))
    }

    /// Будит ожидания ровно той аренды, что закончилась: отправители
    /// бросаются, `ask_precheck` сразу получает `NoAnswer`. Чужое соединение
    /// не трогается даже при гонке замены между проверкой записи и зачисткой.
    fn cancel_prechecks_for_connection(&self, machine_id: Uuid, connection_id: Uuid) {
        self.prechecks
            .lock()
            .expect("precheck waiters lock")
            .retain(|(id, _), (stored, _)| *id != machine_id || *stored != connection_id);
    }

    /// Снимает ожидания каталога ровно того соединения, что закончилось:
    /// ожидание замены не трогается даже при гонке замены.
    fn cancel_session_catalogs_for_connection(&self, machine_id: Uuid, connection_id: Uuid) {
        self.session_catalogs
            .lock()
            .expect("session catalog waiters lock")
            .retain(|(id, _), pending| *id != machine_id || pending.connection_id != connection_id);
    }

    /// Управляющий канал, аренда и сверка каталога исполнения одним снимком,
    /// как у предпроверки: замена потока между снимками невозможна.
    fn session_catalog_channel(
        &self,
        machine_id: Uuid,
        capability: &str,
    ) -> Option<(
        mpsc::Sender<ControlDown>,
        Uuid,
        bool,
        bool,
        CancellationToken,
    )> {
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id)?;
        if self.refresh(entry) == Availability::Unavailable {
            return None;
        }
        let has_capability = entry
            .capabilities
            .iter()
            .any(|candidate| candidate == capability);
        Some((
            entry.commands.clone(),
            entry.info.connection_id,
            has_capability,
            entry.reconciled,
            entry.cancel.clone(),
        ))
    }

    /// Точная живая проверка одним замком для каталога исполнения: то же
    /// соединение, его аренда не отменена, сверка пройдена, возможность
    /// согласована, а свежесть пульса ещё не вышла за срок недоступности.
    /// Отдельные снимки здесь недопустимы: замена между ними пропустила бы
    /// уже доставленный, но устаревший ответ.
    fn session_catalog_live(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        capability: &str,
    ) -> bool {
        let mut entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get_mut(&machine_id) else {
            return false;
        };
        entry.info.connection_id == connection_id
            && !entry.cancel.is_cancelled()
            && entry.reconciled
            && entry
                .capabilities
                .iter()
                .any(|candidate| candidate == capability)
            && self.refresh(entry) != Availability::Unavailable
    }

    /// Соединение согласовало каталог сессии именно для этого харнесса.
    pub fn has_session_catalog_capability(&self, machine_id: Uuid, harness: &str) -> bool {
        session_catalog_capability(harness)
            .is_some_and(|capability| self.has_capability(machine_id, capability))
    }

    /// Подсказка рабочей папки от живого воркера. Нет сеанса с возможностью, занято или
    /// вышел срок: пустой список, форма остаётся со свободным вводом.
    pub async fn suggest_workdirs(
        &self,
        machine_id: Uuid,
        path: &str,
        wait: std::time::Duration,
    ) -> Vec<String> {
        if !self.has_capability(machine_id, CAPABILITY_WORKDIR_SUGGEST_V1) {
            return Vec::new();
        }
        let Some(sender) = self.command_sender(machine_id) else {
            return Vec::new();
        };
        let request_id = Uuid::now_v7();
        let key = (machine_id, request_id);
        let (answer, answered) = oneshot::channel();
        {
            let mut waiters = self.suggests.lock().expect("suggest waiters lock");
            let busy = waiters.keys().filter(|(id, _)| *id == machine_id).count();
            if busy >= MAX_SUGGESTS_PER_MACHINE {
                return Vec::new();
            }
            waiters.insert(key, answer);
        }
        let _slot = waiter_slot(self.suggests.clone(), key, "suggest waiters lock");
        let message = ControlDown {
            msg: Some(control_down::Msg::SuggestWorkdirs(SuggestWorkdirs {
                request_id: request_id.to_string(),
                path: path.to_owned(),
            })),
        };
        if sender.try_send(message).is_err() {
            return Vec::new();
        }
        tokio::time::timeout(wait, answered)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
    }

    /// Ответ принимается только от машины, которую спросили.
    pub fn finish_suggest(&self, machine_id: Uuid, reply: WorkdirSuggestions) {
        let Ok(request_id) = Uuid::parse_str(&reply.request_id) else {
            return;
        };
        let waiter = self
            .suggests
            .lock()
            .expect("suggest waiters lock")
            .remove(&(machine_id, request_id));
        if let Some(waiter) = waiter {
            let mut directories = reply.directories;
            directories.truncate(MAX_WORKDIR_SUGGESTIONS);
            let _ = waiter.send(directories);
        }
    }

    /// История Claude Code выбранного рабочего каталога. Нет сеанса с возможностью,
    /// занято или вышел срок: пустой список, форма не показывает продолжение.
    pub async fn claude_histories(
        &self,
        machine_id: Uuid,
        workdir: &str,
        wait: std::time::Duration,
    ) -> Vec<ClaudeHistory> {
        if !self.has_capability(machine_id, CAPABILITY_CLAUDE_HISTORIES_V1) {
            return Vec::new();
        }
        let Some(sender) = self.command_sender(machine_id) else {
            return Vec::new();
        };
        let request_id = Uuid::now_v7();
        let key = (machine_id, request_id);
        let (answer, answered) = oneshot::channel();
        {
            let mut waiters = self.histories.lock().expect("history waiters lock");
            let busy = waiters.keys().filter(|(id, _)| *id == machine_id).count();
            if busy >= MAX_HISTORY_REQUESTS_PER_MACHINE {
                return Vec::new();
            }
            waiters.insert(key, answer);
        }
        let _slot = waiter_slot(self.histories.clone(), key, "history waiters lock");
        let message = ControlDown {
            msg: Some(control_down::Msg::ListClaudeHistories(
                ListClaudeHistories {
                    request_id: request_id.to_string(),
                    workdir: workdir.to_owned(),
                },
            )),
        };
        if sender.try_send(message).is_err() {
            return Vec::new();
        }
        tokio::time::timeout(wait, answered)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
    }

    /// Ответ принимается только от машины, которую спросили.
    pub fn finish_histories(&self, machine_id: Uuid, reply: ClaudeHistories) {
        let Ok(request_id) = Uuid::parse_str(&reply.request_id) else {
            return;
        };
        let waiter = self
            .histories
            .lock()
            .expect("history waiters lock")
            .remove(&(machine_id, request_id));
        if let Some(waiter) = waiter {
            let mut items = reply.items;
            items.truncate(MAX_CLAUDE_HISTORIES);
            items.retain(|item| {
                Uuid::parse_str(&item.id).is_ok() && item.preview.chars().count() <= 120
            });
            let _ = waiter.send(items);
        }
    }

    /// Проба пути на машине: тот же срок и корреляция по `request_id`, что у подсказок.
    /// Возможность не согласована — `CapabilityMissing`, нет живого сеанса или срок
    /// вышел — `Unavailable`; и то и другое вызывающий решает сам.
    pub async fn probe_path(
        &self,
        machine_id: Uuid,
        path: &str,
        read_head_bytes: u32,
        wait: std::time::Duration,
    ) -> ProbeReply {
        match self
            .ask_path_probe(machine_id, path, read_head_bytes, wait)
            .await
        {
            Ok(reply) => ProbeReply::Answered(reply),
            Err(ProbeFailure::CapabilityMissing) => ProbeReply::CapabilityMissing,
            Err(ProbeFailure::NoSession | ProbeFailure::Busy | ProbeFailure::NoAnswer) => {
                ProbeReply::Unavailable
            }
        }
    }

    /// Одна прикладная проба живости на машину за `interval`. Отметка живёт в реестре,
    /// поэтому ограничение не сбрасывается переподключением или перезапуском задачи outbox.
    pub(crate) fn reserve_app_probe(
        &self,
        machine_id: Uuid,
        interval: std::time::Duration,
    ) -> Option<AppProbeReservation> {
        if self.session_info(machine_id).is_none()
            || !self.has_capability(machine_id, CAPABILITY_PATH_PROBE_V1)
        {
            return None;
        }
        let mut probes = self.app_probes.lock().expect("app probe lock");
        let state = probes.entry(machine_id).or_default();
        if state.in_flight {
            return None;
        }
        if state
            .last_started
            .is_some_and(|last| last.elapsed() < interval)
        {
            return None;
        }
        state.in_flight = true;
        state.last_started = Some(Instant::now());
        drop(probes);
        Some(AppProbeReservation {
            registry: self.clone(),
            machine_id,
        })
    }

    pub(crate) fn app_probe_in_flight(&self, machine_id: Uuid) -> bool {
        self.app_probes
            .lock()
            .expect("app probe lock")
            .get(&machine_id)
            .is_some_and(|state| state.in_flight)
    }

    /// Дешёвая проба на том же управляющем канале: ответ значит «канал жив,
    /// команда просто медленная», тишина — повод разорвать сеанс.
    pub(crate) async fn app_probe(
        &self,
        machine_id: Uuid,
        wait: std::time::Duration,
    ) -> AppProbeReply {
        // Путь не читается: воркер отвечает «нет доступа» так же быстро, как «нет файла».
        match self.ask_path_probe(machine_id, "/", 0, wait).await {
            Ok(_) => AppProbeReply::Answered,
            Err(ProbeFailure::NoSession) => AppProbeReply::NoSession,
            Err(ProbeFailure::CapabilityMissing) => AppProbeReply::CapabilityMissing,
            Err(ProbeFailure::Busy) => AppProbeReply::Busy,
            Err(ProbeFailure::NoAnswer) => AppProbeReply::Timeout,
        }
    }

    async fn ask_path_probe(
        &self,
        machine_id: Uuid,
        path: &str,
        read_head_bytes: u32,
        wait: std::time::Duration,
    ) -> Result<canterlot_proto::worker::v1::PathProbe, ProbeFailure> {
        if self.session_info(machine_id).is_none() {
            return Err(ProbeFailure::NoSession);
        }
        if !self.has_capability(machine_id, CAPABILITY_PATH_PROBE_V1) {
            return Err(ProbeFailure::CapabilityMissing);
        }
        let Some(sender) = self.command_sender(machine_id) else {
            return Err(ProbeFailure::NoSession);
        };
        let request_id = Uuid::now_v7();
        let key = (machine_id, request_id);
        let (answer, answered) = oneshot::channel();
        {
            let mut waiters = self.probes.lock().expect("probe waiters lock");
            let busy = waiters.keys().filter(|(id, _)| *id == machine_id).count();
            if busy >= MAX_PATH_PROBES_PER_MACHINE {
                return Err(ProbeFailure::Busy);
            }
            waiters.insert(key, answer);
        }
        let _slot = waiter_slot(self.probes.clone(), key, "probe waiters lock");
        let message = ControlDown {
            msg: Some(control_down::Msg::ProbePath(ProbePath {
                request_id: request_id.to_string(),
                path: path.to_owned(),
                read_head_bytes,
            })),
        };
        if sender.try_send(message).is_err() {
            return Err(ProbeFailure::Busy);
        }
        tokio::time::timeout(wait, answered)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(ProbeFailure::NoAnswer)
    }

    /// Разрывает управляющий сеанс, не отзывая учётные данные: воркер сам
    /// переподключится. Чужой или уже сменившийся сеанс не трогается.
    pub(crate) fn disconnect_control(&self, machine_id: Uuid, connection_id: Uuid) -> bool {
        let entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries
            .get(&machine_id)
            .filter(|entry| entry.info.connection_id == connection_id)
        else {
            drop(entries);
            // Замена уже зарегистрировалась: чужое ожидание не трогаем,
            // своё будим, чтобы не висеть до таймера.
            self.cancel_prechecks_for_connection(machine_id, connection_id);
            self.cancel_session_catalogs_for_connection(machine_id, connection_id);
            return false;
        };
        entry.cancel.cancel();
        drop(entries);
        // Оборванное соединение не оставляет ожидание до таймера:
        // отправитель бросается, `ask_precheck` сразу получает `NoAnswer`.
        // Зачистка строго по соединению: ожидание замены переживает отбой старого.
        self.cancel_prechecks_for_connection(machine_id, connection_id);
        self.cancel_session_catalogs_for_connection(machine_id, connection_id);
        true
    }

    /// Ответ принимается только от машины, которую спросили.
    pub fn finish_probe(&self, machine_id: Uuid, reply: canterlot_proto::worker::v1::PathProbe) {
        let Ok(request_id) = Uuid::parse_str(&reply.request_id) else {
            return;
        };
        let waiter = self
            .probes
            .lock()
            .expect("probe waiters lock")
            .remove(&(machine_id, request_id));
        if let Some(waiter) = waiter {
            let _ = waiter.send(reply);
        }
    }

    /// Предпроверка расписания: запрос и ответ связываются номером попытки и машиной.
    /// Аренда и отправитель берутся одним снимком: замена потока между ними
    /// не подменяет чужой ответ.
    pub async fn ask_precheck(
        &self,
        machine_id: Uuid,
        request: canterlot_proto::worker::v1::SchedulePrecheck,
        wait: std::time::Duration,
    ) -> Result<canterlot_proto::worker::v1::PrecheckResult, PrecheckFailure> {
        let Some((sender, connection_id, has_capability, lease)) =
            self.precheck_channel(machine_id)
        else {
            return Err(PrecheckFailure::NoSession);
        };
        if !has_capability {
            return Err(PrecheckFailure::CapabilityMissing);
        }
        let attempt_id =
            Uuid::parse_str(&request.attempt_id).map_err(|_| PrecheckFailure::Invalid)?;
        let key = (machine_id, attempt_id);
        // Аренда уже закончилась между снимком и регистрацией: ждать некого.
        if lease.is_cancelled() {
            return Err(PrecheckFailure::NoAnswer);
        }
        let (answer, answered) = oneshot::channel();
        {
            let mut waiters = self.prechecks.lock().expect("precheck waiters lock");
            if waiters.keys().filter(|(id, _)| *id == machine_id).count()
                >= MAX_PRECHECKS_PER_MACHINE
            {
                return Err(PrecheckFailure::Busy);
            }
            waiters.insert(key, (connection_id, answer));
        }
        let _slot = waiter_slot(self.prechecks.clone(), key, "precheck waiters lock");
        let message = ControlDown {
            msg: Some(control_down::Msg::SchedulePrecheck(request)),
        };
        if sender.try_send(message).is_err() {
            return Err(PrecheckFailure::Busy);
        }
        // Ожидание привязано к токену захваченной аренды: обрыв, замена потока
        // или отзыв до или после регистрации будят его сразу, а не по таймеру.
        tokio::select! {
            reply = tokio::time::timeout(wait, answered) => {
                reply.ok().and_then(Result::ok).ok_or(PrecheckFailure::NoAnswer)
            }
            () = lease.cancelled() => Err(PrecheckFailure::NoAnswer),
        }
    }

    /// Ответ принимается только от машины, которую спросили, и только для живой попытки.
    pub fn finish_precheck(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        reply: canterlot_proto::worker::v1::PrecheckResult,
    ) {
        let Ok(attempt_id) = Uuid::parse_str(&reply.attempt_id) else {
            return;
        };
        // Попытка привязана к аренде управляющего соединения, захваченной
        // при отправке: замена потока не может завершить чужое ожидание.
        let live = self.session_info(machine_id).map(|info| info.connection_id);
        let waiter = {
            let mut waiters = self.prechecks.lock().expect("precheck waiters lock");
            let key = (machine_id, attempt_id);
            let matches = waiters
                .get(&key)
                .is_some_and(|(stored, _)| *stored == connection_id && live == Some(connection_id));
            if matches {
                waiters.remove(&key).map(|(_, waiter)| waiter)
            } else {
                None
            }
        };
        if let Some(waiter) = waiter {
            let _ = waiter.send(reply);
        }
    }

    /// Запрос каталога активного исполнения у живого воркера. Идентификатор
    /// запроса чеканит хаб; привязка (разговор, исполнение, поколение, харнесс)
    /// приходит от будущего вызывающего с хаба и сверяется с ответом целиком.
    /// Путь и имя навыка с клиента не принимаются никогда. Поддержаны Codex,
    /// Pi и OpenCode, каждый со своей согласованной возможностью; прочие
    /// харнессы — `Unsupported` без запроса воркеру.
    pub async fn request_session_catalog(
        &self,
        machine_id: Uuid,
        conversation_id: Uuid,
        execution_id: Uuid,
        execution_generation: u64,
        harness: &str,
        wait: std::time::Duration,
    ) -> Result<SessionCatalogReply, SessionCatalogFailure> {
        if machine_id == Uuid::nil()
            || conversation_id == Uuid::nil()
            || execution_id == Uuid::nil()
            || execution_generation == 0
            || execution_generation > i64::MAX as u64
            || harness.is_empty()
            || wait.is_zero()
        {
            return Err(SessionCatalogFailure::Invalid);
        }
        let Some(capability) = session_catalog_capability(harness) else {
            return Err(SessionCatalogFailure::Unsupported);
        };
        let Some((sender, connection_id, has_capability, reconciled, lease)) =
            self.session_catalog_channel(machine_id, capability)
        else {
            return Err(SessionCatalogFailure::NoSession);
        };
        if !has_capability {
            return Err(SessionCatalogFailure::CapabilityMissing);
        }
        if !reconciled {
            return Err(SessionCatalogFailure::NoSession);
        }
        if lease.is_cancelled() {
            return Err(SessionCatalogFailure::NoAnswer);
        }
        let request = RequestSessionCatalog {
            request_id: Uuid::now_v7().to_string(),
            conversation_id: conversation_id.to_string(),
            execution_id: execution_id.to_string(),
            execution_generation,
            harness: harness.to_owned(),
        };
        let request_id =
            canonical_uuid(&request.request_id).expect("server-minted request id is canonical");
        let key = (machine_id, request_id);
        let (answer, answered) = oneshot::channel();
        {
            let mut waiters = self
                .session_catalogs
                .lock()
                .expect("session catalog waiters lock");
            let mut busy = 0usize;
            let mut duplicate = false;
            for ((id, _), pending) in waiters.iter() {
                if *id == machine_id {
                    busy += 1;
                    duplicate = duplicate || pending.request.execution_id == request.execution_id;
                }
            }
            if busy >= MAX_SESSION_CATALOGS_PER_MACHINE || duplicate {
                return Err(SessionCatalogFailure::Busy);
            }
            waiters.insert(
                key,
                SessionCatalogPending {
                    connection_id,
                    request: request.clone(),
                    sender: answer,
                },
            );
        }
        let _slot = waiter_slot(
            self.session_catalogs.clone(),
            key,
            "session catalog waiters lock",
        );
        let message = ControlDown {
            msg: Some(control_down::Msg::RequestSessionCatalog(request)),
        };
        if sender.try_send(message).is_err() {
            return Err(SessionCatalogFailure::Busy);
        }
        // Ожидание привязано к захваченной аренде: обрыв или замена будят его
        // сразу, а срок вызывающего ограничен сверху. Ветка ответа идёт первой
        // и потому детерминированна при одновременной готовности: доставленный
        // ответ перепроверяется по живой аренде уже после ожидания, поэтому
        // замена, произошедшая пока ответ лежал в канале, его не пропускает.
        tokio::select! {
            biased;
            reply = tokio::time::timeout(wait.min(MAX_SESSION_CATALOG_WAIT), answered) => {
                let reply = reply.ok().and_then(Result::ok).ok_or(SessionCatalogFailure::NoAnswer)?;
                if lease.is_cancelled()
                    || !self.session_catalog_live(machine_id, connection_id, capability)
                {
                    return Err(SessionCatalogFailure::NoAnswer);
                }
                Ok(reply)
            }
            () = lease.cancelled() => Err(SessionCatalogFailure::NoAnswer),
        }
    }

    /// Ответ каталога принимается только от спрошенной машины, только с живого
    /// соединения, которому ушёл запрос, и только при полном совпадении
    /// повторённой привязки с сохранённым запросом. Чужая или битая копия
    /// ожидание не освобождает и не завершает: верный ответ ещё может прийти.
    pub fn finish_session_catalog(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        reply: SessionCatalogReply,
    ) {
        let Some(request) = reply.request.as_ref() else {
            return;
        };
        let Some(request_id) = canonical_uuid(&request.request_id) else {
            return;
        };
        if !valid_session_catalog_reply(&reply) {
            return;
        }
        let Some(capability) = session_catalog_capability(&request.harness) else {
            return;
        };
        if !self.session_catalog_live(machine_id, connection_id, capability) {
            return;
        }
        let waiter = {
            let mut waiters = self
                .session_catalogs
                .lock()
                .expect("session catalog waiters lock");
            let key = (machine_id, request_id);
            let matches = waiters.get(&key).is_some_and(|pending| {
                pending.connection_id == connection_id && &pending.request == request
            });
            if matches {
                waiters.remove(&key).map(|pending| pending.sender)
            } else {
                None
            }
        };
        if let Some(waiter) = waiter {
            let _ = waiter.send(reply);
        }
    }

    fn mcp_sender(&self, machine_id: Uuid) -> Result<mpsc::Sender<ControlDown>, OwnerReadError> {
        if self.session_info(machine_id).is_none() {
            return Err(OwnerReadError::Unavailable);
        }
        if !self.has_capability(machine_id, CAPABILITY_MCP_SERVERS_V1) {
            return Err(OwnerReadError::CapabilityMissing);
        }
        self.command_sender(machine_id)
            .ok_or(OwnerReadError::Unavailable)
    }

    /// Список настроенных MCP-серверов машины: ответ живого воркера, не хранится.
    pub async fn machine_mcp_servers(
        &self,
        machine_id: Uuid,
        wait: std::time::Duration,
    ) -> Result<canterlot_proto::worker::v1::McpServersOverview, OwnerReadError> {
        let sender = self.mcp_sender(machine_id)?;
        let request_id = Uuid::now_v7();
        let key = (machine_id, request_id);
        let (answer, answered) = oneshot::channel();
        {
            let mut waiters = self.mcp_servers.lock().expect("mcp servers waiters lock");
            let busy = waiters.keys().filter(|(id, _)| *id == machine_id).count();
            if busy >= MAX_OWNER_READS_PER_MACHINE {
                return Err(OwnerReadError::Unavailable);
            }
            waiters.insert(key, answer);
        }
        let _slot = waiter_slot(self.mcp_servers.clone(), key, "mcp servers waiters lock");
        let message = ControlDown {
            msg: Some(control_down::Msg::RequestMcpServers(RequestMcpServers {
                request_id: request_id.to_string(),
            })),
        };
        if sender.try_send(message).is_err() {
            return Err(OwnerReadError::Unavailable);
        }
        tokio::time::timeout(wait, answered)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(OwnerReadError::Unavailable)
    }

    /// Одна правка конфигурации: ждёт живой воркер и его подтверждение.
    pub async fn apply_mcp_config(
        &self,
        machine_id: Uuid,
        request: McpConfigRequest,
        wait: std::time::Duration,
    ) -> Result<McpConfigResult, OwnerReadError> {
        if self.session_info(machine_id).is_none() {
            return Err(OwnerReadError::Unavailable);
        }
        if !self.has_capability(machine_id, CAPABILITY_MCP_CONFIG_V1) {
            return Err(OwnerReadError::CapabilityMissing);
        }
        let sender = self
            .command_sender(machine_id)
            .ok_or(OwnerReadError::Unavailable)?;
        let Ok(request_id) = Uuid::parse_str(&request.request_id) else {
            return Err(OwnerReadError::Unavailable);
        };
        let key = (machine_id, request_id);
        let (answer, answered) = oneshot::channel();
        {
            let mut waiters = self.mcp_config.lock().expect("mcp config waiters lock");
            let busy = waiters.keys().filter(|(id, _)| *id == machine_id).count();
            if busy >= MAX_OWNER_READS_PER_MACHINE {
                return Err(OwnerReadError::Unavailable);
            }
            waiters.insert(key, answer);
        }
        let _slot = waiter_slot(self.mcp_config.clone(), key, "mcp config waiters lock");
        if sender
            .try_send(ControlDown {
                msg: Some(control_down::Msg::McpConfig(request)),
            })
            .is_err()
        {
            return Err(OwnerReadError::Unavailable);
        }
        tokio::time::timeout(wait, answered)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(OwnerReadError::Unavailable)
    }

    pub fn finish_mcp_config(&self, machine_id: Uuid, reply: McpConfigResult) {
        let Ok(request_id) = Uuid::parse_str(&reply.request_id) else {
            return;
        };
        let waiter = self
            .mcp_config
            .lock()
            .expect("mcp config waiters lock")
            .remove(&(machine_id, request_id));
        if let Some(waiter) = waiter {
            let _ = waiter.send(reply);
        }
    }

    pub fn finish_mcp_servers(
        &self,
        machine_id: Uuid,
        reply: canterlot_proto::worker::v1::McpServersOverview,
    ) {
        let Ok(request_id) = Uuid::parse_str(&reply.request_id) else {
            return;
        };
        let waiter = self
            .mcp_servers
            .lock()
            .expect("mcp servers waiters lock")
            .remove(&(machine_id, request_id));
        if let Some(waiter) = waiter {
            let _ = waiter.send(reply);
        }
    }

    /// Провайдеры и каталог OpenCode машины при фильтре предпросмотра; без фильтра —
    /// действующий, а с `preview_local` — значения worker.toml. Ответ не хранится.
    pub async fn machine_opencode_catalog(
        &self,
        machine_id: Uuid,
        preview: Option<OpenCodeModelFilter>,
        preview_local: bool,
        wait: std::time::Duration,
    ) -> Result<OpenCodeCatalogOverview, OwnerReadError> {
        if self.session_info(machine_id).is_none() {
            return Err(OwnerReadError::Unavailable);
        }
        if !self.has_capability(machine_id, CAPABILITY_OPENCODE_CATALOG_V1) {
            return Err(OwnerReadError::CapabilityMissing);
        }
        let sender = self
            .command_sender(machine_id)
            .ok_or(OwnerReadError::Unavailable)?;
        let request_id = Uuid::now_v7();
        let key = (machine_id, request_id);
        let (answer, answered) = oneshot::channel();
        {
            let mut waiters = self.opencode_catalog.lock().expect("opencode waiters lock");
            let busy = waiters.keys().filter(|(id, _)| *id == machine_id).count();
            if busy >= MAX_OWNER_READS_PER_MACHINE {
                return Err(OwnerReadError::Unavailable);
            }
            waiters.insert(key, answer);
        }
        let _slot = waiter_slot(self.opencode_catalog.clone(), key, "opencode waiters lock");
        let message = ControlDown {
            msg: Some(control_down::Msg::RequestOpencodeCatalog(
                RequestOpenCodeCatalog {
                    request_id: request_id.to_string(),
                    preview,
                    preview_local,
                },
            )),
        };
        if sender.try_send(message).is_err() {
            return Err(OwnerReadError::Unavailable);
        }
        tokio::time::timeout(wait, answered)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(OwnerReadError::Unavailable)
    }

    pub fn finish_opencode_catalog(&self, machine_id: Uuid, reply: OpenCodeCatalogOverview) {
        let Ok(request_id) = Uuid::parse_str(&reply.request_id) else {
            return;
        };
        let waiter = self
            .opencode_catalog
            .lock()
            .expect("opencode waiters lock")
            .remove(&(machine_id, request_id));
        if let Some(waiter) = waiter {
            let _ = waiter.send(reply);
        }
    }

    /// Начать вход OpenCode или вернуть идущую попытку. Ответ приходит отдельным
    /// сообщением потока управления, поэтому ожидания здесь нет.
    pub fn request_opencode_login(
        &self,
        machine_id: Uuid,
        request_id: Uuid,
    ) -> Result<(), OwnerReadError> {
        let sender = self.opencode_login_sender(machine_id)?;
        let message = ControlDown {
            msg: Some(control_down::Msg::RequestOpencodeLogin(
                RequestOpenCodeLogin {
                    request_id: request_id.to_string(),
                },
            )),
        };
        sender
            .try_send(message)
            .map_err(|_| OwnerReadError::Unavailable)
    }

    /// Отменить идущую попытку входа; исход воркер сообщит сам.
    pub fn cancel_opencode_login(
        &self,
        machine_id: Uuid,
        request_id: Uuid,
    ) -> Result<(), OwnerReadError> {
        let sender = self.opencode_login_sender(machine_id)?;
        let message = ControlDown {
            msg: Some(control_down::Msg::CancelOpencodeLogin(
                CancelOpenCodeLogin {
                    request_id: request_id.to_string(),
                },
            )),
        };
        sender
            .try_send(message)
            .map_err(|_| OwnerReadError::Unavailable)
    }

    fn opencode_login_sender(
        &self,
        machine_id: Uuid,
    ) -> Result<mpsc::Sender<ControlDown>, OwnerReadError> {
        if self.session_info(machine_id).is_none() {
            return Err(OwnerReadError::Unavailable);
        }
        if !self.has_capability(machine_id, CAPABILITY_OPENCODE_LOGIN_V1) {
            return Err(OwnerReadError::CapabilityMissing);
        }
        self.command_sender(machine_id)
            .ok_or(OwnerReadError::Unavailable)
    }

    fn owner_sender(&self, machine_id: Uuid) -> Result<mpsc::Sender<ControlDown>, OwnerReadError> {
        if self.session_info(machine_id).is_none() {
            return Err(OwnerReadError::Unavailable);
        }
        if !self.has_capability(machine_id, CAPABILITY_OWNER_INSTRUCTIONS_V1) {
            return Err(OwnerReadError::CapabilityMissing);
        }
        self.command_sender(machine_id)
            .ok_or(OwnerReadError::Unavailable)
    }

    /// Обзор без содержимого: метаданные файлов и список проектов памяти.
    pub async fn owner_overview(
        &self,
        machine_id: Uuid,
        wait: std::time::Duration,
    ) -> Result<canterlot_proto::worker::v1::OwnerInstructionsOverview, OwnerReadError> {
        let sender = self.owner_sender(machine_id)?;
        let request_id = Uuid::now_v7();
        let key = (machine_id, request_id);
        let (answer, answered) = oneshot::channel();
        {
            let mut waiters = self
                .owner_overview
                .lock()
                .expect("owner overview waiters lock");
            let busy = waiters.keys().filter(|(id, _)| *id == machine_id).count();
            if busy >= MAX_OWNER_READS_PER_MACHINE {
                return Err(OwnerReadError::Unavailable);
            }
            waiters.insert(key, answer);
        }
        let _slot = waiter_slot(
            self.owner_overview.clone(),
            key,
            "owner overview waiters lock",
        );
        let message = ControlDown {
            msg: Some(control_down::Msg::ReadOwner(ReadOwnerInstructions {
                request_id: request_id.to_string(),
                kind: "overview".into(),
                project: String::new(),
                name: String::new(),
            })),
        };
        if sender.try_send(message).is_err() {
            return Err(OwnerReadError::Unavailable);
        }
        tokio::time::timeout(wait, answered)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(OwnerReadError::Unavailable)
    }

    /// Один файл по виду; проверяются вид и длины, путь воркер строит сам.
    pub async fn owner_file(
        &self,
        machine_id: Uuid,
        kind: &str,
        project: &str,
        name: &str,
        wait: std::time::Duration,
    ) -> Result<canterlot_proto::worker::v1::OwnerInstructionsFile, OwnerReadError> {
        let sender = self.owner_sender(machine_id)?;
        let request_id = Uuid::now_v7();
        let key = (machine_id, request_id);
        let (answer, answered) = oneshot::channel();
        {
            let mut waiters = self.owner_files.lock().expect("owner file waiters lock");
            let busy = waiters.keys().filter(|(id, _)| *id == machine_id).count();
            if busy >= MAX_OWNER_READS_PER_MACHINE {
                return Err(OwnerReadError::Unavailable);
            }
            waiters.insert(key, answer);
        }
        let _slot = waiter_slot(self.owner_files.clone(), key, "owner file waiters lock");
        let message = ControlDown {
            msg: Some(control_down::Msg::ReadOwner(ReadOwnerInstructions {
                request_id: request_id.to_string(),
                kind: kind.to_owned(),
                project: project.to_owned(),
                name: name.to_owned(),
            })),
        };
        if sender.try_send(message).is_err() {
            return Err(OwnerReadError::Unavailable);
        }
        tokio::time::timeout(wait, answered)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(OwnerReadError::Unavailable)
    }

    pub fn finish_owner_overview(
        &self,
        machine_id: Uuid,
        reply: canterlot_proto::worker::v1::OwnerInstructionsOverview,
    ) {
        let Ok(request_id) = Uuid::parse_str(&reply.request_id) else {
            return;
        };
        let waiter = self
            .owner_overview
            .lock()
            .expect("owner overview waiters lock")
            .remove(&(machine_id, request_id));
        if let Some(waiter) = waiter {
            let _ = waiter.send(reply);
        }
    }

    pub fn finish_owner_file(
        &self,
        machine_id: Uuid,
        reply: canterlot_proto::worker::v1::OwnerInstructionsFile,
    ) {
        let Ok(request_id) = Uuid::parse_str(&reply.request_id) else {
            return;
        };
        let waiter = self
            .owner_files
            .lock()
            .expect("owner file waiters lock")
            .remove(&(machine_id, request_id));
        if let Some(waiter) = waiter {
            let _ = waiter.send(reply);
        }
    }

    /// Возможность и отправитель — из одной живой записи под одним замком:
    /// переподключение между отдельными проверками не должно пропустить запись
    /// в старый поток.
    fn write_sender(&self, machine_id: Uuid) -> Result<mpsc::Sender<ControlDown>, OwnerReadError> {
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries
            .get_mut(&machine_id)
            .ok_or(OwnerReadError::Unavailable)?;
        if self.refresh(entry) == Availability::Unavailable {
            return Err(OwnerReadError::Unavailable);
        }
        if !entry
            .capabilities
            .iter()
            .any(|capability| capability == CAPABILITY_INSTRUCTIONS_WRITE_V1)
        {
            return Err(OwnerReadError::CapabilityMissing);
        }
        Ok(entry.commands.clone())
    }

    /// Запись глобального файла инструкций владельца; содержимое хаб не хранит.
    #[allow(clippy::too_many_arguments)]
    pub async fn owner_write(
        &self,
        machine_id: Uuid,
        kind: &str,
        base_digest: &str,
        content: &str,
        wait: std::time::Duration,
    ) -> Result<canterlot_proto::worker::v1::OwnerWriteResult, OwnerReadError> {
        let sender = self.write_sender(machine_id)?;
        let request_id = Uuid::now_v7();
        let key = (machine_id, request_id);
        let (answer, answered) = oneshot::channel();
        {
            let mut waiters = self.owner_writes.lock().expect("owner write waiters lock");
            let busy = waiters.keys().filter(|(id, _)| *id == machine_id).count();
            if busy >= MAX_OWNER_READS_PER_MACHINE {
                return Err(OwnerReadError::Unavailable);
            }
            waiters.insert(key, answer);
        }
        let _slot = waiter_slot(self.owner_writes.clone(), key, "owner write waiters lock");
        let message = ControlDown {
            msg: Some(control_down::Msg::WriteOwner(
                canterlot_proto::worker::v1::WriteOwnerInstructions {
                    request_id: request_id.to_string(),
                    kind: kind.to_owned(),
                    base_digest: base_digest.to_owned(),
                    content: content.to_owned(),
                },
            )),
        };
        if sender.try_send(message).is_err() {
            return Err(OwnerReadError::Unavailable);
        }
        tokio::time::timeout(wait, answered)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(OwnerReadError::Unavailable)
    }

    /// Список, чтение или запись файла инструкций проекта сессии.
    #[allow(clippy::too_many_arguments)]
    pub async fn project_instructions(
        &self,
        machine_id: Uuid,
        op: canterlot_proto::worker::v1::ProjectInstructionsOp,
        workdir: &str,
        file_id: &str,
        base_digest: &str,
        content: &str,
        wait: std::time::Duration,
    ) -> Result<canterlot_proto::worker::v1::ProjectInstructionsReply, OwnerReadError> {
        let sender = self.write_sender(machine_id)?;
        let request_id = Uuid::now_v7();
        let key = (machine_id, request_id);
        let (answer, answered) = oneshot::channel();
        {
            let mut waiters = self.projects.lock().expect("project waiters lock");
            let busy = waiters.keys().filter(|(id, _)| *id == machine_id).count();
            if busy >= MAX_OWNER_READS_PER_MACHINE {
                return Err(OwnerReadError::Unavailable);
            }
            waiters.insert(key, answer);
        }
        let _slot = waiter_slot(self.projects.clone(), key, "project waiters lock");
        let message = ControlDown {
            msg: Some(control_down::Msg::ProjectInstructions(
                canterlot_proto::worker::v1::ProjectInstructionsRequest {
                    request_id: request_id.to_string(),
                    op: op as i32,
                    workdir: workdir.to_owned(),
                    file_id: file_id.to_owned(),
                    base_digest: base_digest.to_owned(),
                    content: content.to_owned(),
                },
            )),
        };
        if sender.try_send(message).is_err() {
            return Err(OwnerReadError::Unavailable);
        }
        tokio::time::timeout(wait, answered)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(OwnerReadError::Unavailable)
    }

    pub fn finish_owner_write(
        &self,
        machine_id: Uuid,
        reply: canterlot_proto::worker::v1::OwnerWriteResult,
    ) {
        let Ok(request_id) = Uuid::parse_str(&reply.request_id) else {
            return;
        };
        let waiter = self
            .owner_writes
            .lock()
            .expect("owner write waiters lock")
            .remove(&(machine_id, request_id));
        if let Some(waiter) = waiter {
            let _ = waiter.send(reply);
        }
    }

    pub fn finish_project_instructions(
        &self,
        machine_id: Uuid,
        reply: canterlot_proto::worker::v1::ProjectInstructionsReply,
    ) {
        let Ok(request_id) = Uuid::parse_str(&reply.request_id) else {
            return;
        };
        let waiter = self
            .projects
            .lock()
            .expect("project waiters lock")
            .remove(&(machine_id, request_id));
        if let Some(waiter) = waiter {
            let _ = waiter.send(reply);
        }
    }

    pub fn subscribe_changes(&self) -> broadcast::Receiver<(Uuid, Availability)> {
        self.changes.subscribe()
    }

    /// Хаб останавливается: закрытие сеансов при остановке не считается обрывом.
    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    /// Сеанс машины оборвался; проекция запишет это время, даже если машина уже
    /// успела вернуться. Во время остановки хаба обрыва нет.
    fn note_disconnect(&self, machine_id: Uuid) {
        if self.is_shutting_down() {
            return;
        }
        self.disconnects
            .lock()
            .expect("disconnect lock")
            .insert(machine_id, Utc::now());
    }

    /// Ещё не записанные проекцией моменты обрыва.
    pub fn disconnects(&self) -> Vec<(Uuid, DateTime<Utc>)> {
        self.disconnects
            .lock()
            .expect("disconnect lock")
            .iter()
            .map(|(machine, at)| (*machine, *at))
            .collect()
    }

    /// Запись прошла: снимаем ровно те отметки, которые видели. Более поздний обрыв
    /// остаётся для следующего прохода.
    pub fn clear_disconnects(&self, seen: &[(Uuid, DateTime<Utc>)]) {
        let mut disconnects = self.disconnects.lock().expect("disconnect lock");
        for (machine, at) in seen {
            if disconnects.get(machine) == Some(at) {
                disconnects.remove(machine);
            }
        }
    }

    pub fn session_info(&self, machine_id: Uuid) -> Option<SessionInfo> {
        self.entries
            .lock()
            .expect("session registry lock")
            .get(&machine_id)
            .map(|entry| entry.info.clone())
    }

    pub(crate) fn credentials(&self) -> Vec<(Uuid, Uuid, Uuid, Vec<u8>)> {
        self.entries
            .lock()
            .expect("session registry lock")
            .values()
            .map(|entry| {
                (
                    entry.info.machine_id,
                    entry.info.connection_id,
                    entry.key,
                    entry.credential.clone(),
                )
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn revoke(&self, machine_id: Uuid, connection_id: Uuid) {
        self.revoke_inner(machine_id, connection_id, None);
    }

    pub(crate) async fn revoke_serialized(&self, machine_id: Uuid, connection_id: Uuid) {
        let gate = self.authority_gate(machine_id);
        let _guard = gate.lock().await;
        self.revoke_inner(machine_id, connection_id, None);
    }

    pub(crate) async fn revoke_control_serialized(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        key: Uuid,
    ) {
        let gate = self.authority_gate(machine_id);
        let _guard = gate.lock().await;
        self.revoke_inner(machine_id, connection_id, Some(key));
    }

    fn revoke_inner(&self, machine_id: Uuid, connection_id: Uuid, key: Option<Uuid>) {
        let mut entries = self.entries.lock().expect("session registry lock");
        let current = entries.get(&machine_id);
        if key.is_some_and(|key| current.is_none_or(|entry| entry.key != key)) {
            return;
        }
        if !current.is_some_and(|entry| entry.info.connection_id == connection_id) {
            drop(entries);
            // Замена уже зарегистрировалась: чужое ожидание не трогаем,
            // своё будим, чтобы не висеть до таймера.
            self.cancel_prechecks_for_connection(machine_id, connection_id);
            self.cancel_session_catalogs_for_connection(machine_id, connection_id);
            return;
        }
        let entry = entries.remove(&machine_id).expect("current session");
        self.note_disconnect(machine_id);
        entry.revoked.store(true, Ordering::Release);
        entry.cancel.cancel();
        if let Some((_, data)) = entry.data {
            data.cancel();
        }
        let _ = self.changes.send((machine_id, Availability::Unavailable));
        drop(entries);
        self.cancel_prechecks_for_connection(machine_id, connection_id);
        self.cancel_session_catalogs_for_connection(machine_id, connection_id);
    }

    fn refresh(&self, entry: &mut SessionEntry) -> Availability {
        let age = entry.info.last_heartbeat.elapsed();
        let availability = if age >= self.timers.unavailable_after {
            Availability::Unavailable
        } else if !entry.info.data_attached || age >= self.timers.degraded_after {
            Availability::Degraded
        } else {
            Availability::Available
        };
        if availability != Availability::Available {
            entry.readiness.clear();
        }
        if entry.availability != availability {
            entry.availability = availability;
            let _ = self.changes.send((entry.info.machine_id, availability));
        }
        availability
    }

    pub(crate) async fn register_serialized(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        credential: Vec<u8>,
    ) -> Option<(ControlLease, mpsc::Receiver<ControlDown>)> {
        let gate = self.authority_gate(machine_id);
        let _guard = gate.lock().await;
        self.register(machine_id, connection_id, credential)
    }

    pub(crate) fn register(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        credential: Vec<u8>,
    ) -> Option<(ControlLease, mpsc::Receiver<ControlDown>)> {
        let cancel = CancellationToken::new();
        let wake = Arc::new(Notify::new());
        let key = Uuid::now_v7();
        let revoked = Arc::new(AtomicBool::new(false));
        let (commands, receiver) = mpsc::channel(64);
        let mut entries = self.entries.lock().expect("session registry lock");
        if entries.get(&machine_id).is_some_and(|entry| {
            entry.info.last_heartbeat.elapsed() < self.timers.unavailable_after
        }) {
            return None;
        }
        if let Some(old) = entries.remove(&machine_id) {
            self.note_disconnect(machine_id);
            old.cancel.cancel();
            if let Some((_, data)) = old.data {
                data.cancel();
            }
        }
        let mut entry = SessionEntry {
            queue: Default::default(),
            readiness: HashMap::new(),
            #[cfg(feature = "testkit")]
            proof_control: None,
            info: SessionInfo {
                machine_id,
                connection_id,
                data_attached: false,
                last_heartbeat: Instant::now(),
                observed_heartbeat: None,
                secrets_epoch: None,
            },
            key,
            commands,
            cancel: cancel.clone(),
            wake: wake.clone(),
            data: None,
            availability: Availability::Unavailable,
            revoked: revoked.clone(),
            credential,
            reconciled: false,
            control_acceptance: None,
            capabilities: Vec::new(),
            clock_samples: VecDeque::new(),
            report_scopes: None,
            legacy_go_account: None,
            interrupted_account: None,
            invalid_shutdown_scope: false,
            legacy_poll_route: None,
            legacy_go_disputed: false,
            legacy_go_suppressed: false,
            report_sync_pending: false,
            report_apply_pending: false,
            first_data: None,
            #[cfg(feature = "testkit")]
            testkit_legacy_db_fallback: false,
            report_sync_watch: watch::channel(0).0,
            report_generation: 0,
            legacy_go_snapshot_synced_generation: None,
            legacy_go_snapshot_queued_generation: None,
            legacy_go_status_allowed: false,
            snapshot_next_seq: 0,
            snapshot_latest_seq: HashMap::new(),
            snapshot_meta: HashMap::new(),
            snapshot_retries: BTreeMap::new(),
            poll_next_seq: 0,
            poll_latest_seq: HashMap::new(),
            poll_meta: HashMap::new(),
            report_dirty_next: 0,
            report_dirty_pairs: BTreeMap::new(),
            report_apply_next: 0,
            report_apply_active: BTreeSet::new(),
            report_scope_apply_token: 0,
            native_catalog: None,
            quiet: Default::default(),
        };
        self.refresh(&mut entry);
        entries.insert(machine_id, entry);
        drop(entries);
        let registry = self.clone();
        let monitor_cancel = cancel.clone();
        tokio::spawn(async move {
            registry
                .monitor(machine_id, key, monitor_cancel, wake)
                .await;
        });
        Some((
            ControlLease {
                registry: self.clone(),
                machine_id,
                key,
                connection_id,
                cancel,
                revoked,
            },
            receiver,
        ))
    }

    pub(crate) fn data_control(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        credential: &[u8],
        hello: &Hello,
    ) -> Option<DataControl> {
        let entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get(&machine_id)?;
        if entry.info.connection_id != connection_id
            || entry.credential != credential
            || !self.can_attach_data(entry)
        {
            return None;
        }
        let acceptance = entry.control_acceptance?;
        match (
            acceptance.data_incarnation,
            hello.data_incarnation.as_deref(),
        ) {
            (None, None) => {}
            (Some(expected), Some(proof))
                if go_native_execution::offers_data_incarnation(&hello.optional_capabilities)
                    && Uuid::parse_str(proof).ok() == Some(expected) => {}
            _ => return None,
        }
        Some(DataControl {
            key: entry.key,
            capabilities: entry.capabilities.clone(),
        })
    }

    #[cfg(test)]
    pub(crate) fn attach_data_to_control(
        &self,
        machine_id: Uuid,
        control_key: Uuid,
        machine_time_ms: u64,
    ) -> Option<DataLease> {
        self.attach_data_stream(
            machine_id,
            control_key,
            machine_time_ms,
            #[cfg(feature = "testkit")]
            None,
        )
    }

    pub(crate) fn attach_data_stream(
        &self,
        machine_id: Uuid,
        control_key: Uuid,
        machine_time_ms: u64,
        #[cfg(feature = "testkit")] proof: Option<native_readiness::ProofHello>,
    ) -> Option<DataLease> {
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id)?;
        if entry.key != control_key || !self.can_attach_data(entry) {
            return None;
        }
        Self::record_clock(entry, machine_time_ms, Utc::now());
        #[cfg(feature = "testkit")]
        let first = entry.first_data.is_none();
        let lease = self.install_data(entry);
        #[cfg(feature = "testkit")]
        if first && let Some(control) = entry.proof_control.as_mut() {
            control.pair_data(lease.key, proof);
        }
        Some(lease)
    }

    fn can_attach_data(&self, entry: &SessionEntry) -> bool {
        !entry.cancel.is_cancelled()
            && !entry.revoked.load(Ordering::Acquire)
            && entry.info.last_heartbeat.elapsed() < self.timers.unavailable_after
    }

    #[cfg(any(test, feature = "testkit"))]
    pub(crate) fn attach_data(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        credential: &[u8],
    ) -> Option<DataLease> {
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&machine_id)?;
        if entry.info.connection_id != connection_id
            || entry.credential != credential
            || entry.info.last_heartbeat.elapsed() >= self.timers.unavailable_after
        {
            return None;
        }
        Some(self.install_data(entry))
    }

    fn install_data(&self, entry: &mut SessionEntry) -> DataLease {
        entry.readiness.clear();
        let key = Uuid::now_v7();
        let cancel = CancellationToken::new();
        if let Some((_, previous)) = entry.data.replace((key, cancel.clone())) {
            previous.cancel();
        }
        entry.info.data_attached = true;
        entry.first_data.get_or_insert(key);
        self.refresh(entry);
        DataLease {
            registry: self.clone(),
            machine_id: entry.info.machine_id,
            revoked: entry.revoked.clone(),
            session_key: entry.key,
            key,
            cancel,
        }
    }

    pub(crate) fn heartbeat(&self, machine_id: Uuid, key: Uuid) -> bool {
        let mut entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries
            .get_mut(&machine_id)
            .filter(|entry| entry.key == key)
        else {
            return false;
        };
        if !entry.readiness.is_empty() {
            self.refresh(entry);
        }
        let now = Instant::now();
        entry.info.last_heartbeat = now;
        entry.info.observed_heartbeat = Some(now);
        self.refresh(entry);
        entry.wake.notify_one();
        true
    }

    async fn monitor(
        &self,
        machine_id: Uuid,
        key: Uuid,
        cancel: CancellationToken,
        wake: Arc<Notify>,
    ) {
        loop {
            let notified = wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let deadline = {
                let mut entries = self.entries.lock().expect("session registry lock");
                let Some(entry) = entries
                    .get_mut(&machine_id)
                    .filter(|entry| entry.key == key)
                else {
                    return;
                };
                self.refresh(entry);
                let age = entry.info.last_heartbeat.elapsed();
                [self.timers.degraded_after, self.timers.unavailable_after]
                    .into_iter()
                    .filter(|threshold| age < *threshold)
                    .min()
                    .map(|threshold| entry.info.last_heartbeat + threshold)
            };
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = &mut notified => {},
                _ = async {
                    if let Some(deadline) = deadline { tokio::time::sleep_until(deadline.into()).await; }
                    else { std::future::pending::<()>().await; }
                } => {},
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ControlAcceptance {
    pub data_incarnation: Option<Uuid>,
}

pub(crate) struct DataControl {
    pub key: Uuid,
    pub capabilities: Vec<String>,
}

/// Идентичность потока отчётов. UUID Hello может повториться после отключения.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReportLink {
    pub(crate) connection_id: Uuid,
    pub(crate) key: Uuid,
}

#[derive(Clone, Copy)]
pub(crate) enum ConnectionMatch {
    Hello(Uuid),
    Report(ReportLink),
}

impl From<Uuid> for ConnectionMatch {
    fn from(id: Uuid) -> Self {
        Self::Hello(id)
    }
}

impl From<ReportLink> for ConnectionMatch {
    fn from(link: ReportLink) -> Self {
        Self::Report(link)
    }
}

impl ConnectionMatch {
    fn matches(self, entry: &SessionEntry) -> bool {
        match self {
            Self::Hello(id) => entry.info.connection_id == id,
            Self::Report(link) => {
                entry.key == link.key && entry.info.connection_id == link.connection_id
            }
        }
    }
}

pub(crate) struct ControlLease {
    registry: Registry,
    pub machine_id: Uuid,
    pub key: Uuid,
    connection_id: Uuid,
    pub cancel: CancellationToken,
    revoked: Arc<AtomicBool>,
}

impl ControlLease {
    pub(crate) fn report_link(&self) -> ReportLink {
        ReportLink {
            connection_id: self.connection_id,
            key: self.key,
        }
    }

    pub(crate) fn is_current(&self) -> bool {
        !self.cancel.is_cancelled()
            && !self.is_revoked()
            && self
                .registry
                .entries
                .lock()
                .expect("session registry lock")
                .get(&self.machine_id)
                .is_some_and(|entry| entry.key == self.key)
    }

    pub fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }
}

impl Drop for ControlLease {
    fn drop(&mut self) {
        let mut entries = self.registry.entries.lock().expect("session registry lock");
        if entries
            .get(&self.machine_id)
            .is_some_and(|entry| entry.key == self.key)
        {
            let entry = entries.remove(&self.machine_id).expect("current session");
            self.registry.note_disconnect(self.machine_id);
            entry.cancel.cancel();
            if let Some((_, data)) = entry.data {
                data.cancel();
            }
            let _ = self
                .registry
                .changes
                .send((self.machine_id, Availability::Unavailable));
        }
        drop(entries);
        // Обрыв потока будит ровно своё ожидание: чужое соединение не трогаем.
        self.registry
            .cancel_prechecks_for_connection(self.machine_id, self.connection_id);
        self.registry
            .cancel_session_catalogs_for_connection(self.machine_id, self.connection_id);
    }
}

pub(crate) struct DataLease {
    registry: Registry,
    machine_id: Uuid,
    session_key: Uuid,
    key: Uuid,
    pub cancel: CancellationToken,
    revoked: Arc<AtomicBool>,
}

impl DataLease {
    pub fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }
}

impl Drop for DataLease {
    fn drop(&mut self) {
        let mut entries = self.registry.entries.lock().expect("session registry lock");
        if let Some(entry) = entries.get_mut(&self.machine_id).filter(|entry| {
            entry.key == self.session_key
                && entry.data.as_ref().is_some_and(|(key, _)| *key == self.key)
        }) {
            entry.data = None;
            entry.info.data_attached = false;
            self.registry.refresh(entry);
        }
    }
}

#[cfg(all(test, feature = "testkit"))]
#[path = "grpc/data/lifecycle_tests.rs"]
mod data_lifecycle_tests;

#[cfg(test)]
mod tests {
    mod report_replacement;

    use super::*;

    #[tokio::test]
    async fn session_capabilities_follow_the_current_connection() {
        let registry = Registry::new(HubTimers::default());
        let machine = Uuid::now_v7();
        let connection = Uuid::now_v7();
        let (lease, _commands) = registry.register(machine, connection, vec![]).unwrap();
        let caps = vec!["exec_v1".to_owned(), "pilot_v1".to_owned()];
        registry.mark_accepted(machine, connection, &caps);
        assert_eq!(registry.capabilities(machine), caps);
        assert_eq!(
            registry.capabilities_for_connection(machine, connection),
            Some(caps)
        );
        assert!(
            registry
                .capabilities_for_connection(machine, Uuid::now_v7())
                .is_none()
        );
        drop(lease);
        assert!(registry.capabilities(machine).is_empty());
    }

    #[tokio::test]
    async fn application_probes_are_rate_limited_per_machine() {
        let registry = Registry::new(HubTimers::default());
        let machine = Uuid::now_v7();
        let connection = Uuid::now_v7();
        let (_lease, _commands) = registry.register(machine, connection, vec![]).unwrap();
        registry.mark_accepted(machine, connection, &[CAPABILITY_PATH_PROBE_V1.to_owned()]);
        let interval = std::time::Duration::from_millis(20);
        let first = registry
            .reserve_app_probe(machine, interval)
            .expect("first probe");
        assert!(registry.app_probe_in_flight(machine));
        assert!(
            registry.reserve_app_probe(machine, interval).is_none(),
            "a probe already in flight is not duplicated"
        );
        drop(first);
        assert!(!registry.app_probe_in_flight(machine));
        assert!(
            registry.reserve_app_probe(machine, interval).is_none(),
            "a second probe waits out the interval"
        );
        tokio::time::sleep(interval + std::time::Duration::from_millis(10)).await;
        assert!(
            registry.reserve_app_probe(machine, interval).is_some(),
            "the interval has passed"
        );
        assert!(
            registry
                .reserve_app_probe(Uuid::now_v7(), interval)
                .is_none(),
            "an unknown machine has no capability"
        );
    }

    #[tokio::test]
    async fn a_probe_reply_is_correlated_by_machine_and_request_id() {
        let registry = Registry::new(HubTimers::default());
        let machine = Uuid::now_v7();
        let other = Uuid::now_v7();
        let request = Uuid::now_v7();
        let (answer, mut waiter) = oneshot::channel();
        registry
            .probes
            .lock()
            .unwrap()
            .insert((machine, request), answer);
        let reply = |request_id: Uuid| canterlot_proto::worker::v1::PathProbe {
            request_id: request_id.to_string(),
            outcome: Some(canterlot_proto::worker::v1::path_probe::Outcome::Missing(
                Default::default(),
            )),
            now_ms: 0,
        };
        registry.finish_probe(other, reply(request));
        assert!(waiter.try_recv().is_err(), "another machine cannot answer");
        registry.finish_probe(machine, reply(Uuid::now_v7()));
        assert!(waiter.try_recv().is_err(), "an unknown request is ignored");
        registry.finish_probe(machine, reply(request));
        assert!(waiter.try_recv().is_ok(), "the asked machine answers");
        // Поздний повтор уже снятого ожидания ничего не ломает.
        registry.finish_probe(machine, reply(request));
    }

    #[tokio::test]
    async fn accepted_requires_reconciliation_only_with_exec_v1() {
        for capabilities in [vec![], vec![CAPABILITY_EXEC_V1.to_string()]] {
            let registry = Registry::new(HubTimers::default());
            let machine = Uuid::now_v7();
            let connection = Uuid::now_v7();
            let (_lease, _commands) = registry.register(machine, connection, vec![]).unwrap();
            let mut changes = registry.subscribe_changes();
            assert!(!registry.is_reconciled(machine));
            registry.mark_accepted(machine, Uuid::now_v7(), &capabilities);
            assert!(!registry.is_reconciled(machine));
            registry.mark_accepted(machine, connection, &capabilities);
            assert_eq!(registry.is_reconciled(machine), capabilities.is_empty());
            assert!(matches!(
                changes.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
            registry.mark_reconciled(machine, connection);
            assert!(registry.is_reconciled(machine));
        }
    }

    #[tokio::test]
    async fn reconciliation_is_bound_to_the_current_connection() {
        let registry = Registry::new(HubTimers::default());
        let machine = Uuid::now_v7();
        let connection = Uuid::now_v7();
        assert!(!registry.is_reconciled(machine));
        let (lease, _commands) = registry.register(machine, connection, vec![]).unwrap();
        let data = registry.attach_data(machine, connection, &[]).unwrap();
        assert_eq!(registry.availability(machine), Availability::Available);
        assert!(!registry.is_reconciled(machine));
        registry.mark_reconciled(machine, Uuid::now_v7());
        assert!(!registry.is_reconciled(machine));
        registry.mark_reconciled(machine, connection);
        assert!(registry.is_reconciled(machine));
        drop(data);
        drop(lease);
        assert!(!registry.is_reconciled(machine));
        let replacement = Uuid::now_v7();
        let (_lease, _commands) = registry.register(machine, replacement, vec![]).unwrap();
        registry.mark_reconciled(machine, connection);
        assert!(!registry.is_reconciled(machine));
        registry.mark_reconciled(machine, replacement);
        assert!(registry.is_reconciled(machine));
    }

    #[tokio::test]
    async fn waiter_slots_are_released_when_the_request_ends() {
        let registry = Registry::new(HubTimers::default());
        let machine = Uuid::now_v7();
        let connection = Uuid::now_v7();
        let (_lease, _commands) = registry.register(machine, connection, vec![]).unwrap();
        registry.mark_accepted(
            machine,
            connection,
            &[
                CAPABILITY_WORKDIR_SUGGEST_V1.to_owned(),
                CAPABILITY_CLAUDE_HISTORIES_V1.to_owned(),
                CAPABILITY_PATH_PROBE_V1.to_owned(),
                CAPABILITY_SCHEDULE_PRECHECK_V1.to_owned(),
                CAPABILITY_OWNER_INSTRUCTIONS_V1.to_owned(),
            ],
        );
        let wait = std::time::Duration::from_millis(20);
        assert!(
            registry
                .suggest_workdirs(machine, "/tmp", wait)
                .await
                .is_empty(),
            "a silent worker leaves the form empty"
        );
        assert!(
            registry
                .claude_histories(machine, "/tmp", wait)
                .await
                .is_empty()
        );
        assert!(matches!(
            registry.ask_path_probe(machine, "/", 0, wait).await,
            Err(ProbeFailure::NoAnswer)
        ));
        assert!(matches!(
            registry
                .ask_precheck(machine, precheck_request(), wait)
                .await,
            Err(PrecheckFailure::NoAnswer)
        ));
        assert_eq!(
            registry.owner_overview(machine, wait).await.unwrap_err(),
            OwnerReadError::Unavailable
        );
        assert_eq!(
            registry
                .owner_file(machine, "user", "", "AGENTS.md", wait)
                .await
                .unwrap_err(),
            OwnerReadError::Unavailable
        );
        assert!(registry.suggests.lock().unwrap().is_empty());
        assert!(registry.histories.lock().unwrap().is_empty());
        assert!(registry.probes.lock().unwrap().is_empty());
        assert!(registry.prechecks.lock().unwrap().is_empty());
        assert!(registry.owner_overview.lock().unwrap().is_empty());
        assert!(registry.owner_files.lock().unwrap().is_empty());

        // Оборванный HTTP-запрос бросает будущее: слот уходит вместе с ним.
        let asking = tokio::spawn({
            let registry = registry.clone();
            async move {
                registry
                    .suggest_workdirs(machine, "/tmp", std::time::Duration::from_secs(30))
                    .await
            }
        });
        for _ in 0..1000 {
            if !registry.suggests.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            !registry.suggests.lock().unwrap().is_empty(),
            "a request in flight holds a slot"
        );
        asking.abort();
        assert!(asking.await.unwrap_err().is_cancelled());
        assert!(
            registry.suggests.lock().unwrap().is_empty(),
            "an aborted request releases the slot"
        );

        // Слот с парой в значении (предпроверка) снимается так же.
        let asking_precheck = tokio::spawn({
            let registry = registry.clone();
            async move {
                registry
                    .ask_precheck(
                        machine,
                        precheck_request(),
                        std::time::Duration::from_secs(30),
                    )
                    .await
            }
        });
        for _ in 0..1000 {
            if !registry.prechecks.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            !registry.prechecks.lock().unwrap().is_empty(),
            "a precheck in flight holds a slot"
        );
        asking_precheck.abort();
        assert!(asking_precheck.await.unwrap_err().is_cancelled());
        assert!(
            registry.prechecks.lock().unwrap().is_empty(),
            "an aborted precheck releases the slot"
        );
    }

    fn precheck_request() -> canterlot_proto::worker::v1::SchedulePrecheck {
        canterlot_proto::worker::v1::SchedulePrecheck {
            attempt_id: Uuid::now_v7().to_string(),
            workdir: "/tmp".into(),
            command: "true".into(),
            timeout_seconds: 60,
        }
    }

    fn precheck_reply(attempt: &str) -> canterlot_proto::worker::v1::PrecheckResult {
        canterlot_proto::worker::v1::PrecheckResult {
            attempt_id: attempt.to_owned(),
            outcome: Some(
                canterlot_proto::worker::v1::precheck_result::Outcome::Finished(
                    canterlot_proto::worker::v1::PrecheckFinished {
                        exit_code: 0,
                        output_tail: String::new(),
                        timed_out: false,
                    },
                ),
            ),
        }
    }

    #[tokio::test]
    async fn precheck_reply_is_bound_to_the_asking_connection() {
        let registry = Registry::new(HubTimers::default());
        let machine = Uuid::now_v7();
        let connection = Uuid::now_v7();
        let (_lease, mut commands) = registry.register(machine, connection, vec![]).unwrap();
        registry.mark_accepted(
            machine,
            connection,
            &[CAPABILITY_SCHEDULE_PRECHECK_V1.to_owned()],
        );
        let request = precheck_request();
        let attempt = request.attempt_id.clone();
        let waiting = tokio::spawn({
            let registry = registry.clone();
            async move {
                registry
                    .ask_precheck(machine, request, std::time::Duration::from_secs(5))
                    .await
            }
        });
        // Замена потока забирает команду, но ответить за чужую попытку не может.
        let down = tokio::time::timeout(std::time::Duration::from_secs(5), commands.recv())
            .await
            .expect("precheck command sent")
            .expect("command channel open");
        assert!(matches!(
            down.msg,
            Some(canterlot_proto::worker::v1::control_down::Msg::SchedulePrecheck(_))
        ));
        registry.finish_precheck(machine, Uuid::now_v7(), precheck_reply(&attempt));
        assert!(!waiting.is_finished(), "foreign connection cannot complete");
        registry.finish_precheck(
            machine,
            connection,
            precheck_reply(&Uuid::now_v7().to_string()),
        );
        // Чужой номер попытки тоже не подходит.
        let completed = tokio::time::timeout(std::time::Duration::from_millis(100), waiting).await;
        assert!(completed.is_err(), "wrong attempt id leaves the waiter");
    }

    #[tokio::test]
    async fn precheck_waiter_dies_with_the_connection() {
        let registry = Registry::new(HubTimers::default());
        let machine = Uuid::now_v7();
        let connection = Uuid::now_v7();
        let (_lease, _commands) = registry.register(machine, connection, vec![]).unwrap();
        registry.mark_accepted(
            machine,
            connection,
            &[CAPABILITY_SCHEDULE_PRECHECK_V1.to_owned()],
        );
        let waiting = tokio::spawn({
            let registry = registry.clone();
            async move {
                registry
                    .ask_precheck(
                        machine,
                        precheck_request(),
                        std::time::Duration::from_secs(30),
                    )
                    .await
            }
        });
        tokio::task::yield_now().await;
        registry.revoke(machine, connection);
        // Обрыв соединения гасит ожидание сразу, а не через полный таймаут.
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("waiter resolves")
            .expect("ask task runs");
        assert_eq!(outcome, Err(PrecheckFailure::NoAnswer));
    }

    #[tokio::test]
    async fn precheck_lease_drop_wakes_old_waiter() {
        let registry = Registry::new(HubTimers::default());
        let machine = Uuid::now_v7();
        let connection = Uuid::now_v7();
        let (lease, mut commands) = registry.register(machine, connection, vec![]).unwrap();
        registry.mark_accepted(
            machine,
            connection,
            &[CAPABILITY_SCHEDULE_PRECHECK_V1.to_owned()],
        );
        let waiting = tokio::spawn({
            let registry = registry.clone();
            async move {
                registry
                    .ask_precheck(
                        machine,
                        precheck_request(),
                        std::time::Duration::from_secs(30),
                    )
                    .await
            }
        });
        // Команда ушла в старый поток: ждём её, чтобы вставка ожидания точно была.
        let down = tokio::time::timeout(std::time::Duration::from_secs(5), commands.recv())
            .await
            .expect("precheck command sent")
            .expect("command channel open");
        assert!(matches!(
            down.msg,
            Some(canterlot_proto::worker::v1::control_down::Msg::SchedulePrecheck(_))
        ));
        drop(lease);
        let replacement = Uuid::now_v7();
        let (_replacement_lease, _replacement_commands) =
            registry.register(machine, replacement, vec![]).unwrap();
        // Обрыв потока будит старое ожидание сразу, а не через полный таймаут.
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("old waiter wakes on stream drop")
            .expect("ask task runs");
        assert_eq!(outcome, Err(PrecheckFailure::NoAnswer));
    }

    /// Отбой пришёл между снимком аренды и регистрацией ожидания, а старый
    /// получатель ещё жив: команда уходит в буфер, ответа не будет. Ожидание
    /// привязано к токену захваченной аренды и просыпается сразу.
    #[tokio::test]
    async fn precheck_asked_on_a_cancelled_lease_does_not_wait_for_the_timer() {
        let registry = Registry::new(HubTimers::default());
        let machine = Uuid::now_v7();
        let connection = Uuid::now_v7();
        let (_lease, _commands) = registry.register(machine, connection, vec![]).unwrap();
        registry.mark_accepted(
            machine,
            connection,
            &[CAPABILITY_SCHEDULE_PRECHECK_V1.to_owned()],
        );
        assert!(registry.disconnect_control(machine, connection));
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            registry.ask_precheck(
                machine,
                precheck_request(),
                std::time::Duration::from_secs(300),
            ),
        )
        .await
        .expect("cancelled lease resolves at once");
        assert_eq!(outcome, Err(PrecheckFailure::NoAnswer));
    }

    #[tokio::test]
    async fn precheck_replacement_waiter_survives_old_disconnect() {
        use tokio::sync::oneshot;
        let registry = Registry::new(HubTimers::default());
        let machine = Uuid::now_v7();
        let old = Uuid::now_v7();
        let (_lease, _commands) = registry.register(machine, old, vec![]).unwrap();
        // Гонка замены: ожидание нового соединения вставлено между проверкой
        // записи и зачисткой ожиданий в `disconnect_control`.
        let replacement = Uuid::now_v7();
        let attempt = Uuid::now_v7();
        let (answer, mut answered) = oneshot::channel();
        registry
            .prechecks
            .lock()
            .expect("precheck waiters lock")
            .insert((machine, attempt), (replacement, answer));
        registry.disconnect_control(machine, old);
        // Зачистка по машине роняла и чужое ожидание; теперь живо только своё.
        assert!(
            matches!(
                answered.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ),
            "replacement waiter survives the old disconnect"
        );
    }

    #[tokio::test]
    async fn precheck_without_capability_or_answer_fails_fast() {
        let registry = Registry::new(HubTimers::default());
        let machine = Uuid::now_v7();
        let connection = Uuid::now_v7();
        let (_lease, _commands) = registry.register(machine, connection, vec![]).unwrap();
        registry.mark_accepted(machine, connection, &["pilot_v1".to_owned()]);
        assert_eq!(
            registry
                .ask_precheck(
                    machine,
                    precheck_request(),
                    std::time::Duration::from_secs(1)
                )
                .await,
            Err(PrecheckFailure::CapabilityMissing)
        );
        registry.mark_accepted(
            machine,
            connection,
            &[CAPABILITY_SCHEDULE_PRECHECK_V1.to_owned()],
        );
        assert_eq!(
            registry
                .ask_precheck(
                    machine,
                    precheck_request(),
                    std::time::Duration::from_millis(50)
                )
                .await,
            Err(PrecheckFailure::NoAnswer)
        );
        assert_eq!(
            registry
                .ask_precheck(
                    Uuid::now_v7(),
                    precheck_request(),
                    std::time::Duration::from_secs(1)
                )
                .await,
            Err(PrecheckFailure::NoSession)
        );
    }

    use canterlot_proto::worker::v1::{
        RequestSessionCatalog, SessionCatalogEntry, SessionCatalogEntryKind, SessionCatalogReply,
        SessionCatalogStatus,
    };

    fn catalog_entry(selection: &str, name: &str) -> SessionCatalogEntry {
        SessionCatalogEntry {
            selection_id: selection.to_owned(),
            kind: SessionCatalogEntryKind::CodexProjectSkill as i32,
            name: name.to_owned(),
        }
    }

    fn catalog_reply(
        request: RequestSessionCatalog,
        status: i32,
        snapshot_id: &str,
        entries: Vec<SessionCatalogEntry>,
    ) -> SessionCatalogReply {
        SessionCatalogReply {
            request: Some(request),
            status,
            snapshot_id: snapshot_id.to_owned(),
            entries,
        }
    }

    fn ready_reply(request: RequestSessionCatalog, names: &[&str]) -> SessionCatalogReply {
        let entries = names
            .iter()
            .map(|name| catalog_entry(&Uuid::now_v7().to_string(), name))
            .collect();
        catalog_reply(
            request,
            SessionCatalogStatus::Ready as i32,
            &Uuid::now_v7().to_string(),
            entries,
        )
    }

    /// Живое соединение с согласованной возможностью каталога и сверкой.
    fn catalog_registry() -> (
        Registry,
        Uuid,
        Uuid,
        ControlLease,
        mpsc::Receiver<ControlDown>,
    ) {
        let registry = Registry::new(HubTimers::default());
        let machine = Uuid::now_v7();
        let connection = Uuid::now_v7();
        let (lease, commands) = registry.register(machine, connection, vec![]).unwrap();
        registry.mark_accepted(
            machine,
            connection,
            &[CAPABILITY_SESSION_CATALOG_CODEX_V1.to_owned()],
        );
        registry.mark_reconciled(machine, connection);
        (registry, machine, connection, lease, commands)
    }

    async fn recv_catalog_request(
        commands: &mut mpsc::Receiver<ControlDown>,
    ) -> RequestSessionCatalog {
        let down = tokio::time::timeout(std::time::Duration::from_secs(5), commands.recv())
            .await
            .expect("catalog request sent")
            .expect("command channel open");
        match down.msg {
            Some(canterlot_proto::worker::v1::control_down::Msg::RequestSessionCatalog(
                request,
            )) => request,
            other => panic!("expected catalog request, got {other:?}"),
        }
    }

    fn spawn_catalog(
        registry: &Registry,
        machine: Uuid,
        conversation: Uuid,
        execution: Uuid,
        generation: u64,
        harness: &'static str,
        wait: std::time::Duration,
    ) -> tokio::task::JoinHandle<Result<SessionCatalogReply, SessionCatalogFailure>> {
        let registry = registry.clone();
        tokio::spawn(async move {
            registry
                .request_session_catalog(
                    machine,
                    conversation,
                    execution,
                    generation,
                    harness,
                    wait,
                )
                .await
        })
    }

    #[tokio::test]
    async fn session_catalog_ready_empty_and_unavailable_replies_reach_the_caller() {
        let (registry, machine, connection, _lease, mut commands) = catalog_registry();
        let conversation = Uuid::now_v7();
        let execution = Uuid::now_v7();
        let waiting = spawn_catalog(
            &registry,
            machine,
            conversation,
            execution,
            3,
            "codex",
            std::time::Duration::from_secs(5),
        );
        let request = recv_catalog_request(&mut commands).await;
        // Сервер чеканит запрос и повторяет привязку как есть.
        assert_eq!(
            Uuid::parse_str(&request.request_id).unwrap().to_string(),
            request.request_id
        );
        assert_ne!(Uuid::parse_str(&request.request_id).unwrap(), Uuid::nil());
        assert_eq!(request.conversation_id, conversation.to_string());
        assert_eq!(request.execution_id, execution.to_string());
        assert_eq!(request.execution_generation, 3);
        assert_eq!(request.harness, "codex");
        registry.finish_session_catalog(
            machine,
            connection,
            ready_reply(request.clone(), &["review", "проверка-1", "a_b.c-d"]),
        );
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("catalog answer arrives")
            .expect("catalog task runs")
            .expect("ready reply accepted");
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.entries.len(), 3);
        assert!(registry.session_catalogs.lock().unwrap().is_empty());

        // Готовый пустой каталог отличен от недоступности: снимок обязателен.
        let waiting = spawn_catalog(
            &registry,
            machine,
            conversation,
            Uuid::now_v7(),
            1,
            "codex",
            std::time::Duration::from_secs(5),
        );
        let request = recv_catalog_request(&mut commands).await;
        registry.finish_session_catalog(machine, connection, ready_reply(request, &[]));
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("empty answer arrives")
            .expect("catalog task runs")
            .expect("empty ready reply accepted");
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert!(!reply.snapshot_id.is_empty());
        assert!(reply.entries.is_empty());

        // Явная недоступность воркера — тоже ответ, а не отказ хаба.
        let waiting = spawn_catalog(
            &registry,
            machine,
            conversation,
            Uuid::now_v7(),
            1,
            "codex",
            std::time::Duration::from_secs(5),
        );
        let request = recv_catalog_request(&mut commands).await;
        registry.finish_session_catalog(
            machine,
            connection,
            catalog_reply(
                request,
                SessionCatalogStatus::Unavailable as i32,
                "",
                vec![],
            ),
        );
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("unavailable answer arrives")
            .expect("catalog task runs")
            .expect("unavailable reply accepted");
        assert_eq!(reply.status, SessionCatalogStatus::Unavailable as i32);
    }

    #[tokio::test]
    async fn session_catalog_malformed_binding_and_unsupported_harness_fail_fast() {
        let (registry, machine, _connection, _lease, mut commands) = catalog_registry();
        let conversation = Uuid::now_v7();
        let execution = Uuid::now_v7();
        let wait = std::time::Duration::from_secs(1);
        for (conversation_id, execution_id, generation, harness) in [
            (Uuid::nil(), execution, 1, "codex"),
            (conversation, Uuid::nil(), 1, "codex"),
            (conversation, execution, 0, "codex"),
            (conversation, execution, i64::MAX as u64 + 1, "codex"),
            (conversation, execution, 1, ""),
        ] {
            assert_eq!(
                registry
                    .request_session_catalog(
                        machine,
                        conversation_id,
                        execution_id,
                        generation,
                        harness,
                        wait
                    )
                    .await,
                Err(SessionCatalogFailure::Invalid),
                "binding {conversation_id} {execution_id} {generation} {harness:?}"
            );
        }
        assert_eq!(
            registry
                .request_session_catalog(
                    machine,
                    conversation,
                    execution,
                    1,
                    "codex",
                    std::time::Duration::ZERO
                )
                .await,
            Err(SessionCatalogFailure::Invalid)
        );
        for harness in ["claude_code", "unknown_harness"] {
            assert_eq!(
                registry
                    .request_session_catalog(machine, conversation, execution, 1, harness, wait)
                    .await,
                Err(SessionCatalogFailure::Unsupported),
                "harness {harness}"
            );
        }
        assert_eq!(
            registry
                .request_session_catalog(Uuid::nil(), conversation, execution, 1, "codex", wait)
                .await,
            Err(SessionCatalogFailure::Invalid)
        );
        assert_eq!(
            registry
                .request_session_catalog(Uuid::now_v7(), conversation, execution, 1, "codex", wait)
                .await,
            Err(SessionCatalogFailure::NoSession)
        );
        // Ничего из отклонённого не ушло воркеру.
        assert!(commands.try_recv().is_err());
        assert!(registry.session_catalogs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn session_catalog_requires_capability_and_reconciliation() {
        let registry = Registry::new(HubTimers::default());
        let machine = Uuid::now_v7();
        let connection = Uuid::now_v7();
        let (_lease, mut commands) = registry.register(machine, connection, vec![]).unwrap();
        let conversation = Uuid::now_v7();
        let execution = Uuid::now_v7();
        let wait = std::time::Duration::from_secs(1);
        registry.mark_accepted(machine, connection, &["exec_v1".to_owned()]);
        assert_eq!(
            registry
                .request_session_catalog(machine, conversation, execution, 1, "codex", wait)
                .await,
            Err(SessionCatalogFailure::CapabilityMissing)
        );
        // Возможность есть, сверки ещё нет: запрос не уходит.
        registry.mark_accepted(
            machine,
            connection,
            &[
                "exec_v1".to_owned(),
                CAPABILITY_SESSION_CATALOG_CODEX_V1.to_owned(),
            ],
        );
        assert!(!registry.is_reconciled(machine));
        assert_eq!(
            registry
                .request_session_catalog(machine, conversation, execution, 1, "codex", wait)
                .await,
            Err(SessionCatalogFailure::NoSession)
        );
        assert!(commands.try_recv().is_err());
        registry.mark_reconciled(machine, connection);
        let waiting = spawn_catalog(
            &registry,
            machine,
            conversation,
            execution,
            1,
            "codex",
            std::time::Duration::from_secs(5),
        );
        let request = recv_catalog_request(&mut commands).await;
        registry.finish_session_catalog(machine, connection, ready_reply(request, &[]));
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
                .await
                .expect("answer arrives")
                .expect("task runs")
                .is_ok()
        );
    }

    #[tokio::test]
    async fn session_catalog_pi_needs_its_own_capability_and_kind() {
        // Соединение только с возможностью Codex: запрос Pi не уходит.
        let (registry, machine, connection, _lease, mut commands) = catalog_registry();
        let conversation = Uuid::now_v7();
        let execution = Uuid::now_v7();
        assert_eq!(
            registry
                .request_session_catalog(
                    machine,
                    conversation,
                    execution,
                    1,
                    "pi",
                    std::time::Duration::from_secs(1)
                )
                .await,
            Err(SessionCatalogFailure::CapabilityMissing)
        );
        assert!(commands.try_recv().is_err());

        // С возможностью Pi запрос уходит, строка вида Codex ожидание не
        // освобождает, а строка вида Pi принимается.
        registry.mark_accepted(
            machine,
            connection,
            &[
                CAPABILITY_SESSION_CATALOG_CODEX_V1.to_owned(),
                CAPABILITY_SESSION_CATALOG_PI_V1.to_owned(),
            ],
        );
        let waiting = spawn_catalog(
            &registry,
            machine,
            conversation,
            execution,
            1,
            "pi",
            std::time::Duration::from_secs(5),
        );
        let request = recv_catalog_request(&mut commands).await;
        assert_eq!(request.harness, "pi");
        registry.finish_session_catalog(
            machine,
            connection,
            ready_reply(request.clone(), &["review"]),
        );
        let pi_ready = catalog_reply(
            request.clone(),
            SessionCatalogStatus::Ready as i32,
            &Uuid::now_v7().to_string(),
            vec![SessionCatalogEntry {
                selection_id: Uuid::now_v7().to_string(),
                kind: SessionCatalogEntryKind::PiProjectSkill as i32,
                name: "triage".to_owned(),
            }],
        );
        registry.finish_session_catalog(machine, connection, pi_ready);
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("pi answer arrives")
            .expect("pi catalog task runs")
            .expect("pi ready reply accepted");
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.entries.len(), 1);
        assert_eq!(reply.entries[0].name, "triage");
        assert_eq!(
            reply.entries[0].kind,
            SessionCatalogEntryKind::PiProjectSkill as i32
        );
        assert!(registry.has_session_catalog_capability(machine, "pi"));
        assert!(registry.has_session_catalog_capability(machine, "codex"));
        assert!(!registry.has_session_catalog_capability(machine, "opencode"));
    }

    #[tokio::test]
    async fn session_catalog_opencode_needs_its_own_capability_and_kind() {
        let (registry, machine, connection, _lease, mut commands) = catalog_registry();
        let conversation = Uuid::now_v7();
        let execution = Uuid::now_v7();
        assert_eq!(
            registry
                .request_session_catalog(
                    machine,
                    conversation,
                    execution,
                    1,
                    "opencode",
                    std::time::Duration::from_secs(1)
                )
                .await,
            Err(SessionCatalogFailure::CapabilityMissing)
        );
        assert!(commands.try_recv().is_err());

        registry.mark_accepted(
            machine,
            connection,
            &[
                CAPABILITY_SESSION_CATALOG_CODEX_V1.to_owned(),
                CAPABILITY_SESSION_CATALOG_PI_V1.to_owned(),
                CAPABILITY_SESSION_CATALOG_OPENCODE_V1.to_owned(),
            ],
        );
        let waiting = spawn_catalog(
            &registry,
            machine,
            conversation,
            execution,
            1,
            "opencode",
            std::time::Duration::from_secs(5),
        );
        let request = recv_catalog_request(&mut commands).await;
        assert_eq!(request.harness, "opencode");
        registry.finish_session_catalog(
            machine,
            connection,
            ready_reply(request.clone(), &["review"]),
        );
        let opencode_ready = catalog_reply(
            request.clone(),
            SessionCatalogStatus::Ready as i32,
            &Uuid::now_v7().to_string(),
            vec![SessionCatalogEntry {
                selection_id: Uuid::now_v7().to_string(),
                kind: SessionCatalogEntryKind::OpencodeProjectSkill as i32,
                name: "deploy".to_owned(),
            }],
        );
        registry.finish_session_catalog(machine, connection, opencode_ready);
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("opencode answer arrives")
            .expect("opencode catalog task runs")
            .expect("opencode ready reply accepted");
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.entries.len(), 1);
        assert_eq!(reply.entries[0].name, "deploy");
        assert_eq!(
            reply.entries[0].kind,
            SessionCatalogEntryKind::OpencodeProjectSkill as i32
        );
        assert!(registry.has_session_catalog_capability(machine, "opencode"));
    }

    #[tokio::test]
    async fn session_catalog_wrong_or_malformed_replies_cannot_consume_the_waiter() {
        let (registry, machine, connection, _lease, mut commands) = catalog_registry();
        let waiting = spawn_catalog(
            &registry,
            machine,
            Uuid::now_v7(),
            Uuid::now_v7(),
            2,
            "codex",
            std::time::Duration::from_secs(30),
        );
        let request = recv_catalog_request(&mut commands).await;
        let snapshot = Uuid::now_v7().to_string();
        let selection = Uuid::now_v7().to_string();
        let mut wrong_execution = request.clone();
        wrong_execution.execution_id = Uuid::now_v7().to_string();
        let mut wrong_generation = request.clone();
        wrong_generation.execution_generation = 99;
        let mut wrong_harness = request.clone();
        wrong_harness.harness = "claude_code".into();
        let mut wrong_conversation = request.clone();
        wrong_conversation.conversation_id = Uuid::now_v7().to_string();
        // 257 строк: больше предела — ответ не принимается целиком.
        let many: Vec<SessionCatalogEntry> = (0..257)
            .map(|index| catalog_entry(&Uuid::now_v7().to_string(), &format!("skill{index}")))
            .collect();
        let malformed: Vec<SessionCatalogReply> = vec![
            catalog_reply(request.clone(), 0, &snapshot, vec![]),
            catalog_reply(request.clone(), 99, &snapshot, vec![]),
            catalog_reply(request.clone(), -1, &snapshot, vec![]),
            catalog_reply(
                request.clone(),
                SessionCatalogStatus::Ready as i32,
                "",
                vec![],
            ),
            catalog_reply(
                request.clone(),
                SessionCatalogStatus::Ready as i32,
                &Uuid::nil().to_string(),
                vec![],
            ),
            catalog_reply(
                request.clone(),
                SessionCatalogStatus::Ready as i32,
                "not-a-uuid",
                vec![],
            ),
            catalog_reply(
                wrong_execution,
                SessionCatalogStatus::Ready as i32,
                &snapshot,
                vec![],
            ),
            catalog_reply(
                wrong_generation,
                SessionCatalogStatus::Ready as i32,
                &snapshot,
                vec![],
            ),
            catalog_reply(
                wrong_harness,
                SessionCatalogStatus::Ready as i32,
                &snapshot,
                vec![],
            ),
            catalog_reply(
                wrong_conversation,
                SessionCatalogStatus::Ready as i32,
                &snapshot,
                vec![],
            ),
            SessionCatalogReply {
                request: None,
                status: SessionCatalogStatus::Ready as i32,
                snapshot_id: snapshot.clone(),
                entries: vec![],
            },
            catalog_reply(
                request.clone(),
                SessionCatalogStatus::Ready as i32,
                &snapshot,
                vec![
                    catalog_entry(&selection, "review"),
                    catalog_entry(&selection, "other"),
                ],
            ),
            catalog_reply(
                request.clone(),
                SessionCatalogStatus::Ready as i32,
                &snapshot,
                vec![
                    catalog_entry(&Uuid::now_v7().to_string(), "Review"),
                    catalog_entry(&Uuid::now_v7().to_string(), "review"),
                ],
            ),
            catalog_reply(
                request.clone(),
                SessionCatalogStatus::Ready as i32,
                &snapshot,
                vec![catalog_entry(&Uuid::nil().to_string(), "review")],
            ),
            catalog_reply(
                request.clone(),
                SessionCatalogStatus::Ready as i32,
                &snapshot,
                vec![SessionCatalogEntry {
                    selection_id: selection.clone(),
                    kind: 0,
                    name: "review".into(),
                }],
            ),
            catalog_reply(
                request.clone(),
                SessionCatalogStatus::Ready as i32,
                &snapshot,
                vec![SessionCatalogEntry {
                    selection_id: selection.clone(),
                    kind: 42,
                    name: "review".into(),
                }],
            ),
            catalog_reply(
                request.clone(),
                SessionCatalogStatus::Unavailable as i32,
                &snapshot,
                vec![],
            ),
            catalog_reply(
                request.clone(),
                SessionCatalogStatus::Busy as i32,
                "",
                vec![catalog_entry(&selection, "review")],
            ),
            catalog_reply(
                request.clone(),
                SessionCatalogStatus::Ready as i32,
                &snapshot,
                many,
            ),
        ];
        for name in [
            "",
            "has space",
            "has/slash",
            "has\\backslash",
            "..",
            "double..dot",
            "-leading",
            "trailing-",
            "\u{202e}reversed",
            "invis\u{200b}ible",
            "a\u{00ad}soft",
            "a\u{3164}b",
            "a\u{115f}b",
            "a\u{1160}b",
            "a\u{ffa0}b",
            "a\u{17b4}b",
            "a\u{17b5}b",
            "\u{3164}",
        ] {
            let mut entries = vec![catalog_entry(&selection, "good")];
            entries.push(catalog_entry(&Uuid::now_v7().to_string(), name));
            let bad = catalog_reply(
                request.clone(),
                SessionCatalogStatus::Ready as i32,
                &snapshot,
                entries,
            );
            registry.finish_session_catalog(machine, connection, bad);
            assert_eq!(
                registry.session_catalogs.lock().unwrap().len(),
                1,
                "name {name:?}"
            );
            assert!(!waiting.is_finished(), "name {name:?}");
        }
        let long_name = "a".repeat(65);
        registry.finish_session_catalog(
            machine,
            connection,
            catalog_reply(
                request.clone(),
                SessionCatalogStatus::Ready as i32,
                &snapshot,
                vec![catalog_entry(&selection, &long_name)],
            ),
        );
        assert_eq!(registry.session_catalogs.lock().unwrap().len(), 1);
        for bad in malformed {
            registry.finish_session_catalog(machine, connection, bad);
            assert_eq!(registry.session_catalogs.lock().unwrap().len(), 1);
            assert!(!waiting.is_finished());
        }
        // Чужое соединение тоже не завершает ожидание.
        registry.finish_session_catalog(
            machine,
            Uuid::now_v7(),
            ready_reply(request.clone(), &["review"]),
        );
        assert!(!waiting.is_finished());
        assert_eq!(registry.session_catalogs.lock().unwrap().len(), 1);
        // Верный ответ после всех чужих попыток ожидания не потерял.
        registry.finish_session_catalog(machine, connection, ready_reply(request, &["review"]));
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("good answer arrives")
            .expect("task runs")
            .expect("good reply accepted");
        assert_eq!(reply.entries[0].name, "review");
        assert!(registry.session_catalogs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn session_catalog_capacity_duplicate_execution_and_full_channel_are_busy() {
        let (registry, machine, connection, _lease, mut commands) = catalog_registry();
        let conversation = Uuid::now_v7();
        let mut waiting = Vec::new();
        let mut executions = Vec::new();
        for _ in 0..MAX_SESSION_CATALOGS_PER_MACHINE {
            let execution = Uuid::now_v7();
            executions.push(execution);
            waiting.push(spawn_catalog(
                &registry,
                machine,
                conversation,
                execution,
                1,
                "codex",
                std::time::Duration::from_secs(30),
            ));
            let _request = recv_catalog_request(&mut commands).await;
        }
        // Пятое ожидание на машину не ставится.
        assert_eq!(
            registry
                .request_session_catalog(
                    machine,
                    conversation,
                    Uuid::now_v7(),
                    1,
                    "codex",
                    std::time::Duration::from_secs(1)
                )
                .await,
            Err(SessionCatalogFailure::Busy)
        );
        // Дубликат активного исполнения на той же машине — тоже занято.
        assert_eq!(
            registry
                .request_session_catalog(
                    machine,
                    conversation,
                    executions[0],
                    1,
                    "codex",
                    std::time::Duration::from_secs(1)
                )
                .await,
            Err(SessionCatalogFailure::Busy)
        );
        for task in &waiting {
            task.abort();
        }
        for task in waiting {
            let _ = task.await;
        }
        assert!(registry.session_catalogs.lock().unwrap().is_empty());

        // Полный канал команд воркера: запрос не ставится в ожидание.
        let (registry, machine, _connection, _lease, _commands) = catalog_registry();
        let sender = registry.command_sender(machine).expect("live sender");
        for _ in 0..64 {
            sender
                .try_send(ControlDown { msg: None })
                .expect("channel fills");
        }
        assert_eq!(
            registry
                .request_session_catalog(
                    machine,
                    conversation,
                    Uuid::now_v7(),
                    1,
                    "codex",
                    std::time::Duration::from_secs(1)
                )
                .await,
            Err(SessionCatalogFailure::Busy)
        );
        assert!(registry.session_catalogs.lock().unwrap().is_empty());
        let _ = connection;
    }

    #[tokio::test]
    async fn session_catalog_timeout_and_caller_drop_release_the_slot() {
        let (registry, machine, connection, _lease, mut commands) = catalog_registry();
        let conversation = Uuid::now_v7();
        let execution = Uuid::now_v7();
        // Молчащий воркер: срок вышел, слот ушёл, поздний ответ никого не будит.
        assert_eq!(
            registry
                .request_session_catalog(
                    machine,
                    conversation,
                    execution,
                    1,
                    "codex",
                    std::time::Duration::from_millis(20)
                )
                .await,
            Err(SessionCatalogFailure::NoAnswer)
        );
        assert!(registry.session_catalogs.lock().unwrap().is_empty());
        let late = recv_catalog_request(&mut commands).await;
        registry.finish_session_catalog(machine, connection, ready_reply(late, &["review"]));
        assert!(registry.session_catalogs.lock().unwrap().is_empty());

        // Брошенный вызывающий: будущее ожидания умерло вместе с задачей.
        let waiting = spawn_catalog(
            &registry,
            machine,
            conversation,
            Uuid::now_v7(),
            1,
            "codex",
            std::time::Duration::from_secs(30),
        );
        let _request = recv_catalog_request(&mut commands).await;
        assert_eq!(registry.session_catalogs.lock().unwrap().len(), 1);
        waiting.abort();
        let _ = waiting.await;
        assert!(registry.session_catalogs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn session_catalog_disconnect_and_replacement_do_not_leak_waiters() {
        let (registry, machine, connection, lease, mut commands) = catalog_registry();
        let conversation = Uuid::now_v7();
        let execution = Uuid::now_v7();
        // Обрыв соединения будит ожидание сразу.
        let waiting = spawn_catalog(
            &registry,
            machine,
            conversation,
            execution,
            1,
            "codex",
            std::time::Duration::from_secs(30),
        );
        let old_request = recv_catalog_request(&mut commands).await;
        assert!(registry.disconnect_control(machine, connection));
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("waiter wakes on disconnect")
            .expect("task runs");
        assert_eq!(outcome, Err(SessionCatalogFailure::NoAnswer));
        assert!(registry.session_catalogs.lock().unwrap().is_empty());
        drop(lease);

        // Замена соединения в том же реестре: поздний ответ старого запроса и
        // ответ со старого соединения не завершают новое ожидание.
        let replacement = Uuid::now_v7();
        let (_lease, mut commands) = registry.register(machine, replacement, vec![]).unwrap();
        registry.mark_accepted(
            machine,
            replacement,
            &[CAPABILITY_SESSION_CATALOG_CODEX_V1.to_owned()],
        );
        registry.mark_reconciled(machine, replacement);
        let waiting = spawn_catalog(
            &registry,
            machine,
            conversation,
            execution,
            1,
            "codex",
            std::time::Duration::from_secs(30),
        );
        let request = recv_catalog_request(&mut commands).await;
        registry.finish_session_catalog(machine, replacement, ready_reply(old_request, &["stale"]));
        assert!(!waiting.is_finished());
        registry.finish_session_catalog(
            machine,
            connection,
            ready_reply(request.clone(), &["stale"]),
        );
        assert!(!waiting.is_finished());
        registry.finish_session_catalog(
            machine,
            replacement,
            ready_reply(request.clone(), &["fresh"]),
        );
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("fresh answer arrives")
            .expect("task runs")
            .expect("fresh reply accepted");
        assert_eq!(reply.entries[0].name, "fresh");
    }

    #[tokio::test]
    async fn session_catalog_lease_drop_wakes_the_waiter() {
        let (registry, machine, _connection, lease, mut commands) = catalog_registry();
        let waiting = spawn_catalog(
            &registry,
            machine,
            Uuid::now_v7(),
            Uuid::now_v7(),
            1,
            "codex",
            std::time::Duration::from_secs(30),
        );
        let _request = recv_catalog_request(&mut commands).await;
        drop(lease);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("waiter wakes on lease drop")
            .expect("task runs");
        assert_eq!(outcome, Err(SessionCatalogFailure::NoAnswer));
        assert!(registry.session_catalogs.lock().unwrap().is_empty());
    }

    /// Верный ответ уже лежит в канале ожидания, замена или обрыв приходят до
    /// того, как ожидание опрошено: доставленное нельзя вернуть вызывающему.
    /// Однониточный рантайм делает порядок опроса детерминированным.
    #[tokio::test(flavor = "current_thread")]
    async fn session_catalog_reply_queued_before_replacement_or_disconnect_is_not_delivered() {
        // Замена соединения после доставки ответа в ожидание.
        let (registry, machine, connection, lease, mut commands) = catalog_registry();
        let waiting = spawn_catalog(
            &registry,
            machine,
            Uuid::now_v7(),
            Uuid::now_v7(),
            1,
            "codex",
            std::time::Duration::from_secs(30),
        );
        let request = recv_catalog_request(&mut commands).await;
        registry.finish_session_catalog(machine, connection, ready_reply(request, &["review"]));
        drop(lease);
        let replacement = Uuid::now_v7();
        let (_lease, _commands) = registry.register(machine, replacement, vec![]).unwrap();
        registry.mark_accepted(
            machine,
            replacement,
            &[CAPABILITY_SESSION_CATALOG_CODEX_V1.to_owned()],
        );
        registry.mark_reconciled(machine, replacement);
        let outcome = waiting.await.expect("catalog task runs");
        assert_eq!(outcome, Err(SessionCatalogFailure::NoAnswer));
        assert!(registry.session_catalogs.lock().unwrap().is_empty());

        // Обрыв соединения после доставки ответа в ожидание.
        let (registry, machine, connection, _lease, mut commands) = catalog_registry();
        let waiting = spawn_catalog(
            &registry,
            machine,
            Uuid::now_v7(),
            Uuid::now_v7(),
            1,
            "codex",
            std::time::Duration::from_secs(30),
        );
        let request = recv_catalog_request(&mut commands).await;
        registry.finish_session_catalog(machine, connection, ready_reply(request, &["review"]));
        assert!(registry.disconnect_control(machine, connection));
        let outcome = waiting.await.expect("catalog task runs");
        assert_eq!(outcome, Err(SessionCatalogFailure::NoAnswer));
        assert!(registry.session_catalogs.lock().unwrap().is_empty());
    }

    fn native_catalog(model: &str) -> canterlot_proto::worker::v1::GoNativeCatalog {
        canterlot_proto::worker::v1::GoNativeCatalog {
            pending_profiles: Vec::new(),
            schema_version: canterlot_proto::go_native_catalog::SCHEMA_VERSION,
            entries: vec![canterlot_proto::worker::v1::GoNativeCatalogEntry {
                profile_name: "native-main".into(),
                harness: "opencode".into(),
                native_profile_id: Uuid::from_u128(30).to_string(),
                native_revision: Uuid::from_u128(40).to_string(),
                usage_source: "usage-main".into(),
                catalog_state: canterlot_proto::worker::v1::GoCatalogState::Ready as i32,
                models: vec![canterlot_proto::worker::v1::GoLaunchModel {
                    model: model.into(),
                    efforts: vec!["medium".into(), "high".into()],
                    default_effort: "medium".into(),
                }],
            }],
        }
    }

    fn native_caps() -> Vec<String> {
        vec![
            CAPABILITY_GO_DECLARATIONS_V1.to_owned(),
            CAPABILITY_GO_NATIVE_CATALOG_V1.to_owned(),
        ]
    }

    async fn publish_native(
        registry: &Registry,
        machine: Uuid,
        connection: Uuid,
        owner: Uuid,
        restore: Uuid,
        catalog: Option<canterlot_proto::worker::v1::GoNativeCatalog>,
    ) -> Option<u64> {
        let token = registry.begin_report_apply(machine, connection)?;
        let generation = registry
            .set_report_scope(
                machine,
                connection,
                Some(token),
                Vec::new(),
                ReportScopePublication {
                    owner_id: owner,
                    restore_generation: Some(restore),
                    native_catalog: catalog,
                    effective_sources: Vec::new(),
                },
            )
            .await?;
        let finished = registry
            .finish_report_scope_update_and_send(machine, connection, generation, &[], Vec::new())
            .await;
        assert!(matches!(finished, SnapshotFinish::Sent(0)));
        Some(generation)
    }

    #[derive(Clone, Copy)]
    struct NativeDeliveryFixture {
        owner: Uuid,
        machine: Uuid,
        connection: Uuid,
        restore: Uuid,
    }

    impl NativeDeliveryFixture {
        fn new() -> Self {
            Self {
                owner: Uuid::from_u128(1),
                machine: Uuid::from_u128(2),
                connection: Uuid::from_u128(3),
                restore: Uuid::from_u128(4),
            }
        }

        async fn connect(
            self,
            registry: &Registry,
        ) -> (
            ControlLease,
            mpsc::Receiver<ControlDown>,
            NativeCommandScope,
        ) {
            self.connect_with_extra_capabilities(registry, &[]).await
        }

        async fn connect_with_extra_capabilities(
            self,
            registry: &Registry,
            extra: &[&str],
        ) -> (
            ControlLease,
            mpsc::Receiver<ControlDown>,
            NativeCommandScope,
        ) {
            let (lease, commands) = registry
                .register(self.machine, self.connection, b"fixture".to_vec())
                .unwrap();
            let mut capabilities = native_caps();
            capabilities.push(CAPABILITY_GO_NATIVE_EXECUTION_V1.to_owned());
            capabilities.push(CAPABILITY_EXEC_V1.to_owned());
            capabilities.extend(extra.iter().map(|capability| (*capability).to_owned()));
            assert!(registry.accept_control(&lease, &capabilities).is_some());
            assert!(registry.reconcile_control(&lease));
            let generation = publish_native(
                registry,
                self.machine,
                self.connection,
                self.owner,
                self.restore,
                Some(native_catalog("opencode-go/demo")),
            )
            .await
            .unwrap();
            let scope = NativeCommandScope {
                owner: self.owner,
                machine: self.machine,
                connection: self.connection,
                restore: self.restore,
                incarnation: lease.key,
                report_generation: generation,
            };
            (lease, commands, scope)
        }

        fn attach_data(self, registry: &Registry) -> DataLease {
            registry
                .attach_data(self.machine, self.connection, b"fixture")
                .unwrap()
        }

        fn frame(self) -> ControlDown {
            use canterlot_proto::worker::v1::{
                Command, GoNativeCompact, GoNativeExecutionBinding, GoPricing, command,
            };

            let command = Command {
                command_id: Uuid::from_u128(5).to_string(),
                dispatch_attempt: 1,
                execution_id: Uuid::from_u128(6).to_string(),
                execution_generation: 1,
                kind: Some(command::Kind::GoNativeCompact(GoNativeCompact {
                    binding: Some(GoNativeExecutionBinding {
                        profile_name: "native-main".into(),
                        harness: "opencode".into(),
                        native_profile_id: Uuid::from_u128(30).to_string(),
                        native_revision: Uuid::from_u128(40).to_string(),
                        usage_source: "usage-main".into(),
                        source_profile_id: Uuid::from_u128(9).to_string(),
                        source_binding_revision: Uuid::from_u128(10).to_string(),
                        account_revision: 1,
                        pair_generation: 1,
                        approval_request_id: Uuid::from_u128(11).to_string(),
                        restore_generation: self.restore.to_string(),
                        target_machine_id: self.machine.to_string(),
                        model: "opencode-go/demo".into(),
                        pricing: GoPricing::Paid as i32,
                    }),
                    compact: Some(Default::default()),
                })),
            };
            assert!(go_native_execution::valid_command(&command));
            ControlDown {
                msg: Some(control_down::Msg::Command(command)),
            }
        }
    }

    fn enqueue_native_for_test(
        registry: &Registry,
        scope: NativeCommandScope,
        frame: ControlDown,
    ) -> Result<(), NativeCommandEnqueueError> {
        registry.try_enqueue_native_command_with_gates(
            ReleaseGates::tests_with_go_native_execution(),
            scope,
            b"fixture",
            frame,
        )
    }

    #[tokio::test]
    async fn native_delivery_rejects_bare_input_with_or_without_readiness() {
        use canterlot_proto::go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1;
        use canterlot_proto::worker::v1::{
            ContentBlock, DeliverInput, GoNativeInput, TextBlock, content_block,
        };

        let fixture = NativeDeliveryFixture::new();
        let mut outcomes = Vec::new();
        for extra in [&[][..], &[CAPABILITY_GO_NATIVE_INPUT_READY_V1]] {
            let registry = Registry::new(HubTimers::default());
            let (_lease, mut commands, scope) = fixture
                .connect_with_extra_capabilities(&registry, extra)
                .await;
            let _data = fixture.attach_data(&registry);

            let mut frame = fixture.frame();
            let Some(control_down::Msg::Command(command)) = &mut frame.msg else {
                unreachable!()
            };
            let Some(command::Kind::GoNativeCompact(compact)) = command.kind.take() else {
                unreachable!()
            };
            command.kind = Some(command::Kind::GoNativeInput(GoNativeInput {
                binding: compact.binding,
                input: Some(DeliverInput {
                    input_id: Uuid::from_u128(7).to_string(),
                    conversation_id: Uuid::from_u128(8).to_string(),
                    content: vec![ContentBlock {
                        block: Some(content_block::Block::Text(TextBlock {
                            text: "fixture input".into(),
                        })),
                    }],
                    ..Default::default()
                }),
            }));
            assert!(go_native_execution::valid_command(command));
            assert_eq!(
                registry.try_enqueue_native_command_with_gates(
                    ReleaseGates::tests_without_go_native_execution(),
                    scope,
                    b"fixture",
                    frame.clone()
                ),
                Err(NativeCommandEnqueueError::ReleaseDisabled)
            );
            assert_eq!(commands.try_recv(), Err(mpsc::error::TryRecvError::Empty));

            assert_eq!(
                registry.try_enqueue_native_command(scope, b"fixture", frame.clone()),
                Err(NativeCommandEnqueueError::InvalidFrame)
            );
            let result = enqueue_native_for_test(&registry, scope, frame.clone());
            let queued = commands.try_recv();
            let unexpected_input = queued.as_ref().is_ok_and(|value| *value == frame);
            outcomes.push((result, unexpected_input, queued.err()));

            let compact = fixture.frame();
            assert_eq!(
                registry.try_enqueue_native_command(scope, b"fixture", compact.clone()),
                Ok(())
            );
            assert_eq!(commands.try_recv(), Ok(compact));
            assert_eq!(commands.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        }
        let refused = (
            Err(NativeCommandEnqueueError::InvalidFrame),
            false,
            Some(mpsc::error::TryRecvError::Empty),
        );
        assert_eq!(
            outcomes,
            [refused, refused],
            "bare Input reached the command channel"
        );
    }

    #[tokio::test]
    async fn native_delivery_preserves_non_input_operations_without_readiness() {
        use canterlot_proto::worker::v1::{
            GoNativeStart, GoNativeSteer, StartExecution, SteerInput,
        };

        let registry = Registry::new(HubTimers::default());
        let fixture = NativeDeliveryFixture::new();
        let (_lease, mut commands, scope) = fixture.connect(&registry).await;
        let _data = fixture.attach_data(&registry);
        let frame = fixture.frame();
        let Some(control_down::Msg::Command(compact)) = &frame.msg else {
            unreachable!()
        };
        let Some(command::Kind::GoNativeCompact(body)) = &compact.kind else {
            unreachable!()
        };
        let binding = body.binding.as_ref().unwrap();
        let conversation_id = Uuid::from_u128(8).to_string();
        let operations = [
            command::Kind::GoNativeStart(GoNativeStart {
                binding: Some(binding.clone()),
                start: Some(StartExecution {
                    conversation_id: conversation_id.clone(),
                    harness: binding.harness.clone(),
                    model: binding.model.clone(),
                    ..Default::default()
                }),
            }),
            command::Kind::GoNativeSteer(GoNativeSteer {
                binding: Some(binding.clone()),
                steer: Some(SteerInput {
                    input_id: Uuid::from_u128(7).to_string(),
                    conversation_id,
                    expected_running_command_id: Uuid::from_u128(9).to_string(),
                    ..Default::default()
                }),
            }),
            compact.kind.clone().unwrap(),
        ];
        for kind in operations {
            let frame = ControlDown {
                msg: Some(control_down::Msg::Command(
                    canterlot_proto::worker::v1::Command {
                        kind: Some(kind),
                        ..compact.clone()
                    },
                )),
            };
            assert_eq!(
                enqueue_native_for_test(&registry, scope, frame.clone()),
                Ok(())
            );
            assert_eq!(commands.try_recv(), Ok(frame));
        }
        assert_eq!(commands.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    }

    #[tokio::test]
    async fn native_delivery_rejects_replaced_incarnation_with_same_hello() {
        let registry = Registry::new(HubTimers::default());
        let scope = NativeDeliveryFixture::new();
        let (old, mut old_commands, stale) = scope.connect(&registry).await;
        let _old_data = scope.attach_data(&registry);
        registry.revoke(scope.machine, scope.connection);
        let (current, mut current_commands, fresh) = scope.connect(&registry).await;
        let _current_data = scope.attach_data(&registry);
        assert_ne!(old.key, current.key);
        assert_eq!(old.connection_id, current.connection_id);

        assert_eq!(
            enqueue_native_for_test(&registry, stale, scope.frame()),
            Err(NativeCommandEnqueueError::StaleScope),
            "stale scope reached replacement using the same Hello UUID"
        );
        assert_eq!(
            old_commands.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        );
        assert_eq!(
            current_commands.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        );

        let frame = scope.frame();
        assert_eq!(
            enqueue_native_for_test(&registry, fresh, frame.clone()),
            Ok(())
        );
        assert_eq!(current_commands.try_recv(), Ok(frame));
        assert_eq!(
            current_commands.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        );
    }

    #[tokio::test]
    async fn native_delivery_full_queue_preserves_ordinary_commands() {
        use canterlot_proto::worker::v1::{Command, command};

        let registry = Registry::new(HubTimers::default());
        let scope = NativeDeliveryFixture::new();
        let (_current, mut commands, fresh) = scope.connect(&registry).await;
        let _data = scope.attach_data(&registry);
        let ordinary = ControlDown {
            msg: Some(control_down::Msg::Command(Command {
                kind: Some(command::Kind::Interrupt(Default::default())),
                ..Default::default()
            })),
        };
        let sender = registry.command_sender(scope.machine).unwrap();
        for _ in 0..64 {
            sender.try_send(ordinary.clone()).unwrap();
        }
        let frame = scope.frame();
        assert_eq!(
            enqueue_native_for_test(&registry, fresh, frame.clone()),
            Err(NativeCommandEnqueueError::Full)
        );
        for _ in 0..64 {
            assert_eq!(commands.try_recv(), Ok(ordinary.clone()));
        }
        assert_eq!(commands.try_recv(), Err(mpsc::error::TryRecvError::Empty));

        sender.try_send(ordinary.clone()).unwrap();
        assert_eq!(
            enqueue_native_for_test(&registry, fresh, frame.clone()),
            Ok(())
        );
        assert_eq!(commands.try_recv(), Ok(ordinary));
        assert_eq!(commands.try_recv(), Ok(frame));
        assert_eq!(commands.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    }

    #[tokio::test]
    async fn native_delivery_rejects_pending_and_replaced_report_on_same_connection() {
        let registry = Registry::new(HubTimers::default());
        let fixture = NativeDeliveryFixture::new();
        let (_lease, mut commands, stale) = fixture.connect(&registry).await;
        let _data = fixture.attach_data(&registry);
        let frame = fixture.frame();
        let token = registry
            .begin_report_apply(stale.machine, stale.connection)
            .unwrap();
        assert_eq!(
            enqueue_native_for_test(&registry, stale, frame.clone()),
            Err(NativeCommandEnqueueError::StaleScope)
        );
        let generation = registry
            .set_report_scope(
                stale.machine,
                stale.connection,
                Some(token),
                Vec::new(),
                ReportScopePublication {
                    owner_id: stale.owner,
                    restore_generation: Some(stale.restore),
                    native_catalog: Some(native_catalog("opencode-go/demo")),
                    effective_sources: Vec::new(),
                },
            )
            .await
            .unwrap();
        let fresh = NativeCommandScope {
            report_generation: generation,
            ..stale
        };
        assert_ne!(fresh.report_generation, stale.report_generation);
        assert_eq!(
            enqueue_native_for_test(&registry, fresh, frame.clone()),
            Err(NativeCommandEnqueueError::StaleScope)
        );
        assert!(matches!(
            registry
                .finish_report_scope_update_and_send(
                    stale.machine,
                    stale.connection,
                    generation,
                    &[],
                    Vec::new()
                )
                .await,
            SnapshotFinish::Sent(0)
        ));
        assert_eq!(
            enqueue_native_for_test(&registry, stale, frame.clone()),
            Err(NativeCommandEnqueueError::StaleScope)
        );
        assert_eq!(commands.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        assert_eq!(
            enqueue_native_for_test(&registry, fresh, frame.clone()),
            Ok(())
        );
        assert_eq!(commands.try_recv(), Ok(frame));
        assert_eq!(commands.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    }

    #[tokio::test]
    async fn native_delivery_rejects_invalid_frames_scope_and_release_off() {
        use NativeCommandEnqueueError::{InvalidFrame, ReleaseDisabled, StaleScope};

        let registry = Registry::new(HubTimers::default());
        let fixture = NativeDeliveryFixture::new();
        let (lease, mut commands, scope) = fixture.connect(&registry).await;
        let _data = fixture.attach_data(&registry);
        let frame = fixture.frame();

        assert_eq!(
            registry.try_enqueue_native_command_with_gates(
                ReleaseGates::tests_without_go_native_execution(),
                scope,
                b"fixture",
                frame.clone()
            ),
            Err(ReleaseDisabled)
        );
        let other = Uuid::from_u128(100);
        for stale in [
            NativeCommandScope {
                owner: other,
                ..scope
            },
            NativeCommandScope {
                connection: other,
                ..scope
            },
        ] {
            assert_eq!(
                enqueue_native_for_test(&registry, stale, frame.clone()),
                Err(StaleScope)
            );
        }
        let other_target = NativeDeliveryFixture {
            machine: other,
            ..fixture
        };
        let other_restore = NativeDeliveryFixture {
            restore: other,
            ..fixture
        };
        for invalid in [other_target.frame(), other_restore.frame()] {
            assert_eq!(
                enqueue_native_for_test(&registry, scope, invalid),
                Err(InvalidFrame)
            );
        }
        assert_eq!(
            registry.try_enqueue_native_command_with_gates(
                ReleaseGates::tests_with_go_native_execution(),
                scope,
                b"different fixture",
                frame.clone(),
            ),
            Err(StaleScope)
        );

        let mut oversized = frame.clone();
        let Some(control_down::Msg::Command(native)) = &mut oversized.msg else {
            unreachable!()
        };
        native.command_id = "x".repeat(MAX_MESSAGE_BYTES);
        assert!(oversized.encoded_len() > MAX_MESSAGE_BYTES);
        for invalid in [
            ControlDown::default(),
            ControlDown {
                msg: Some(control_down::Msg::HeartbeatAck(Default::default())),
            },
            ControlDown {
                msg: Some(control_down::Msg::Command(
                    canterlot_proto::worker::v1::Command {
                        kind: Some(command::Kind::Interrupt(Default::default())),
                        ..Default::default()
                    },
                )),
            },
            oversized,
        ] {
            assert_eq!(
                enqueue_native_for_test(&registry, scope, invalid),
                Err(InvalidFrame)
            );
        }
        assert_eq!(commands.try_recv(), Err(mpsc::error::TryRecvError::Empty));

        commands.close();
        assert_eq!(
            enqueue_native_for_test(&registry, scope, frame.clone()),
            Err(NativeCommandEnqueueError::Closed)
        );
        assert!(registry.disconnect_control(lease.machine_id, scope.connection));
        assert_eq!(
            enqueue_native_for_test(&registry, scope, frame),
            Err(StaleScope)
        );
    }

    #[tokio::test]
    async fn native_delivery_requires_negotiated_capability_and_reconciliation() {
        use NativeCommandEnqueueError::StaleScope;

        let registry = Registry::new(HubTimers::default());
        let fixture = NativeDeliveryFixture::new();
        let (lease, mut commands, scope) = fixture.connect(&registry).await;
        let _data = fixture.attach_data(&registry);
        let frame = fixture.frame();

        let mut capabilities = native_caps();
        capabilities.push(CAPABILITY_EXEC_V1.to_owned());
        assert!(registry.accept_control(&lease, &capabilities).is_some());
        assert_eq!(
            enqueue_native_for_test(&registry, scope, frame.clone()),
            Err(StaleScope)
        );

        capabilities.push(CAPABILITY_GO_NATIVE_EXECUTION_V1.to_owned());
        assert!(registry.accept_control(&lease, &capabilities).is_some());
        registry
            .entries
            .lock()
            .unwrap()
            .get_mut(&scope.machine)
            .unwrap()
            .reconciled = false;
        assert_eq!(
            enqueue_native_for_test(&registry, scope, frame.clone()),
            Err(StaleScope)
        );
        assert_eq!(commands.try_recv(), Err(mpsc::error::TryRecvError::Empty));

        assert!(registry.reconcile_control(&lease));
        assert_eq!(
            enqueue_native_for_test(&registry, scope, frame.clone()),
            Ok(())
        );
        assert_eq!(commands.try_recv(), Ok(frame));
    }

    #[tokio::test]
    async fn native_delivery_requires_available_data_at_enqueue() {
        use NativeCommandEnqueueError::StaleScope;

        let registry = Registry::new(HubTimers::default());
        let fixture = NativeDeliveryFixture::new();
        let (_lease, mut commands, scope) = fixture.connect(&registry).await;
        let frame = fixture.frame();
        let catalog = || {
            registry
                .native_catalog_snapshot(
                    scope.owner,
                    scope.machine,
                    scope.connection,
                    scope.restore,
                )
                .unwrap()
        };

        assert_eq!(registry.availability(scope.machine), Availability::Degraded);
        assert_eq!(catalog().report_generation, scope.report_generation);
        assert_eq!(
            enqueue_native_for_test(&registry, scope, frame.clone()),
            Err(StaleScope),
            "live Control without Data admitted a fresh native command"
        );
        assert_eq!(commands.try_recv(), Err(mpsc::error::TryRecvError::Empty));

        let data = fixture.attach_data(&registry);
        assert_eq!(
            registry.availability(scope.machine),
            Availability::Available
        );
        let before = catalog();
        assert_eq!(before.incarnation, scope.incarnation);
        assert_eq!(before.report_generation, scope.report_generation);
        assert_eq!(
            enqueue_native_for_test(&registry, scope, frame.clone()),
            Ok(())
        );
        assert_eq!(commands.try_recv(), Ok(frame.clone()));

        drop(data);
        assert_eq!(registry.availability(scope.machine), Availability::Degraded);
        let detached = catalog();
        assert_eq!(detached.incarnation, before.incarnation);
        assert_eq!(detached.report_generation, before.report_generation);
        assert_eq!(
            enqueue_native_for_test(&registry, scope, frame),
            Err(StaleScope)
        );
        assert_eq!(commands.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    }

    #[tokio::test]
    async fn native_catalog_evidence_is_scoped_pending_and_replaced() {
        let registry = Registry::new(HubTimers::default());
        let machine = Uuid::now_v7();
        let connection = Uuid::now_v7();
        let owner = Uuid::now_v7();
        let restore = Uuid::now_v7();
        let (_lease, _commands) = registry.register(machine, connection, vec![]).unwrap();
        registry.mark_accepted(machine, connection, &native_caps());
        assert!(
            registry
                .native_catalog_snapshot(owner, machine, connection, restore)
                .is_none()
        );

        let first = native_catalog("opencode-go/deepseek-v4.1-flash");
        let token = registry.begin_report_apply(machine, connection).unwrap();
        let generation = registry
            .set_report_scope(
                machine,
                connection,
                Some(token),
                Vec::new(),
                ReportScopePublication {
                    owner_id: owner,
                    restore_generation: Some(restore),
                    native_catalog: Some(first.clone()),
                    effective_sources: Vec::new(),
                },
            )
            .await
            .expect("report scope");
        assert!(
            registry
                .native_catalog_snapshot(owner, machine, connection, restore)
                .is_none(),
            "evidence is hidden while report sync is pending"
        );
        let finished = registry
            .finish_report_scope_update_and_send(machine, connection, generation, &[], Vec::new())
            .await;
        assert!(matches!(finished, SnapshotFinish::Sent(0)));
        let read = registry
            .native_catalog_snapshot(owner, machine, connection, restore)
            .unwrap();
        assert_eq!(read.report_generation, generation);
        assert_eq!(read.catalog, first);

        for (other_owner, other_machine, other_connection, other_restore) in [
            (Uuid::now_v7(), machine, connection, restore),
            (owner, Uuid::now_v7(), connection, restore),
            (owner, machine, Uuid::now_v7(), restore),
            (owner, machine, connection, Uuid::now_v7()),
        ] {
            assert!(
                registry
                    .native_catalog_snapshot(
                        other_owner,
                        other_machine,
                        other_connection,
                        other_restore
                    )
                    .is_none()
            );
        }
        registry.mark_accepted(
            machine,
            connection,
            &[CAPABILITY_GO_DECLARATIONS_V1.to_owned()],
        );
        assert!(
            registry
                .native_catalog_snapshot(owner, machine, connection, restore)
                .is_none()
        );
        registry.mark_accepted(machine, connection, &native_caps());

        let empty = canterlot_proto::go_native_catalog::empty_native_catalog();
        let next = publish_native(
            &registry,
            machine,
            connection,
            owner,
            restore,
            Some(empty.clone()),
        )
        .await
        .expect("explicit empty replaces");
        assert_eq!(next, generation + 1);
        let read = registry
            .native_catalog_snapshot(owner, machine, connection, restore)
            .unwrap();
        assert_eq!(read.catalog, empty);

        assert!(
            publish_native(&registry, machine, connection, owner, restore, None)
                .await
                .is_some()
        );
        assert!(
            registry
                .native_catalog_snapshot(owner, machine, connection, restore)
                .is_none()
        );

        let invalid = {
            let mut invalid = first.clone();
            invalid.entries.push(invalid.entries[0].clone());
            assert!(!canterlot_proto::go_native_catalog::valid_native_catalog(
                &invalid
            ));
            invalid
        };
        assert!(
            publish_native(
                &registry,
                machine,
                connection,
                owner,
                restore,
                Some(invalid)
            )
            .await
            .is_some()
        );
        assert!(
            registry
                .native_catalog_snapshot(owner, machine, connection, restore)
                .is_none()
        );

        let token = registry.begin_report_apply(machine, connection).unwrap();
        assert!(
            registry
                .set_report_scope(
                    machine,
                    connection,
                    Some(token),
                    Vec::new(),
                    ReportScopePublication {
                        owner_id: owner,
                        restore_generation: None,
                        native_catalog: Some(first.clone()),
                        effective_sources: Vec::new(),
                    },
                )
                .await
                .is_some()
        );
        let scope = registry.live_connection_scope(machine, connection).unwrap();
        let finished = registry
            .finish_report_scope_update_and_send(
                machine,
                connection,
                scope.report_generation,
                &[],
                Vec::new(),
            )
            .await;
        assert!(matches!(finished, SnapshotFinish::Sent(0)));
        assert!(
            registry
                .native_catalog_snapshot(owner, machine, connection, restore)
                .is_none()
        );

        publish_native(
            &registry,
            machine,
            connection,
            owner,
            restore,
            Some(first.clone()),
        )
        .await
        .expect("restore evidence");
        let pending = registry.begin_report_apply(machine, connection).unwrap();
        assert!(
            registry
                .native_catalog_snapshot(owner, machine, connection, restore)
                .is_none(),
            "evidence is hidden while a report apply is pending"
        );
        registry.finish_report_apply(machine, connection, pending);
        assert_eq!(
            registry
                .native_catalog_snapshot(owner, machine, connection, restore)
                .map(|read| read.catalog),
            Some(first)
        );
    }

    #[tokio::test]
    async fn native_catalog_publication_rejects_stale_cancelled_and_returned_work() {
        let registry = Registry::new(HubTimers::default());
        let machine = Uuid::now_v7();
        let connection = Uuid::now_v7();
        let owner = Uuid::now_v7();
        let restore = Uuid::now_v7();
        let (lease, _commands) = registry.register(machine, connection, vec![]).unwrap();
        registry.mark_accepted(machine, connection, &native_caps());
        let first = native_catalog("opencode-go/deepseek-v4.1-flash");
        let second = native_catalog("opencode-go/subq-savant-1.4-free");

        let older = registry.begin_report_apply(machine, connection).unwrap();
        let newer = registry.begin_report_apply(machine, connection).unwrap();
        assert!(
            registry
                .set_report_scope(
                    machine,
                    connection,
                    Some(older),
                    Vec::new(),
                    ReportScopePublication {
                        owner_id: owner,
                        restore_generation: Some(restore),
                        native_catalog: Some(first.clone()),
                        effective_sources: Vec::new(),
                    },
                )
                .await
                .is_none(),
            "older completion cannot publish while a newer report is active"
        );
        let generation = registry
            .set_report_scope(
                machine,
                connection,
                Some(newer),
                Vec::new(),
                ReportScopePublication {
                    owner_id: owner,
                    restore_generation: Some(restore),
                    native_catalog: Some(second.clone()),
                    effective_sources: Vec::new(),
                },
            )
            .await
            .expect("newer completion publishes");
        let finished = registry
            .finish_report_scope_update_and_send(machine, connection, generation, &[], Vec::new())
            .await;
        assert!(matches!(finished, SnapshotFinish::Sent(0)));
        registry.finish_report_apply(machine, connection, older);
        let read = registry
            .native_catalog_snapshot(owner, machine, connection, restore)
            .unwrap();
        assert_eq!(read.catalog, second);
        assert!(
            registry
                .set_report_scope(
                    machine,
                    connection,
                    Some(older),
                    Vec::new(),
                    ReportScopePublication {
                        owner_id: owner,
                        restore_generation: Some(restore),
                        native_catalog: Some(first.clone()),
                        effective_sources: Vec::new(),
                    },
                )
                .await
                .is_none()
        );
        let read = registry
            .native_catalog_snapshot(owner, machine, connection, restore)
            .unwrap();
        assert_eq!(read.catalog, second);
        assert_eq!(read.report_generation, generation);

        let previous = registry.begin_report_apply(machine, connection).unwrap();
        let generation = registry
            .set_report_scope(
                machine,
                connection,
                Some(previous),
                Vec::new(),
                ReportScopePublication {
                    owner_id: owner,
                    restore_generation: Some(restore),
                    native_catalog: Some(first.clone()),
                    effective_sources: Vec::new(),
                },
            )
            .await
            .expect("replacement publishes");
        let finished = registry
            .finish_report_scope_update_and_send(machine, connection, generation, &[], Vec::new())
            .await;
        assert!(matches!(finished, SnapshotFinish::Sent(0)));
        let _ = publish_native(
            &registry,
            machine,
            connection,
            owner,
            restore,
            Some(second.clone()),
        )
        .await
        .expect("newer replacement");
        assert!(
            registry
                .set_report_scope(
                    machine,
                    connection,
                    Some(previous),
                    Vec::new(),
                    ReportScopePublication {
                        owner_id: owner,
                        restore_generation: Some(restore),
                        native_catalog: Some(first.clone()),
                        effective_sources: Vec::new(),
                    },
                )
                .await
                .is_none(),
            "an already completed older report cannot erase newer evidence"
        );
        assert_eq!(
            registry
                .native_catalog_snapshot(owner, machine, connection, restore)
                .map(|read| read.catalog),
            Some(second.clone())
        );

        let rolled_back = registry.begin_report_apply(machine, connection).unwrap();
        registry.finish_report_apply(machine, connection, rolled_back);
        assert!(
            registry
                .set_report_scope(
                    machine,
                    connection,
                    Some(rolled_back),
                    Vec::new(),
                    ReportScopePublication {
                        owner_id: owner,
                        restore_generation: Some(restore),
                        native_catalog: Some(first.clone()),
                        effective_sources: Vec::new(),
                    },
                )
                .await
                .is_none(),
            "a rolled-back apply cannot publish later"
        );
        assert_eq!(
            registry
                .native_catalog_snapshot(owner, machine, connection, restore)
                .map(|read| read.catalog),
            Some(second)
        );

        let cancelled = registry.begin_report_apply(machine, connection).unwrap();
        drop(lease);
        assert!(
            registry
                .set_report_scope(
                    machine,
                    connection,
                    Some(cancelled),
                    Vec::new(),
                    ReportScopePublication {
                        owner_id: owner,
                        restore_generation: Some(restore),
                        native_catalog: Some(first.clone()),
                        effective_sources: Vec::new(),
                    },
                )
                .await
                .is_none()
        );
        assert!(
            registry
                .native_catalog_snapshot(owner, machine, connection, restore)
                .is_none()
        );

        let replacement = Uuid::now_v7();
        let (_replacement_lease, _replacement_commands) =
            registry.register(machine, replacement, vec![]).unwrap();
        registry.mark_accepted(
            machine,
            replacement,
            &[CAPABILITY_GO_DECLARATIONS_V1.to_owned()],
        );
        assert!(
            registry
                .native_catalog_snapshot(owner, machine, replacement, restore)
                .is_none()
        );
        let token = registry.begin_report_apply(machine, replacement).unwrap();
        let generation = registry
            .set_report_scope(
                machine,
                replacement,
                Some(token),
                Vec::new(),
                ReportScopePublication {
                    owner_id: owner,
                    restore_generation: Some(restore),
                    native_catalog: Some(first.clone()),
                    effective_sources: Vec::new(),
                },
            )
            .await
            .expect("scope still updates without native negotiation");
        let finished = registry
            .finish_report_scope_update_and_send(machine, replacement, generation, &[], Vec::new())
            .await;
        assert!(matches!(finished, SnapshotFinish::Sent(0)));
        assert!(
            registry
                .native_catalog_snapshot(owner, machine, replacement, restore)
                .is_none(),
            "unnegotiated native snapshot is not evidence"
        );
    }
}
