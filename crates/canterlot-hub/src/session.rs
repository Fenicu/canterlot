use std::{
    collections::{HashMap, VecDeque},
    mem::DropGuard,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use canterlot_proto::{
    limits::{MAX_CLAUDE_HISTORIES, MAX_WORKDIR_SUGGESTIONS},
    worker::v1::{
        CancelOpenCodeLogin, ClaudeHistories, ClaudeHistory, ControlDown, ListClaudeHistories,
        McpConfigRequest, McpConfigResult, McpServersOverview, OpenCodeCatalogOverview,
        OpenCodeModelFilter, ProbePath, ReadOwnerInstructions, RequestMcpServers,
        RequestOpenCodeCatalog, RequestOpenCodeLogin, SuggestWorkdirs, WorkdirSuggestions,
        control_down,
    },
};
use chrono::{DateTime, Utc};
use tokio::sync::{Notify, broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config::HubTimers;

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
pub const CAPABILITY_SEND_NOW_V1: &str = "send_now_v1";
/// Воркер проверяет ход и отметку прогресса охранного `interrupt` и отказывает при расхождении.
pub const CAPABILITY_GUARDED_INTERRUPT_V1: &str = "guarded_interrupt_v1";
pub const CAPABILITY_OWNER_EXIT_V1: &str = "owner_exit_v1";
pub const CAPABILITY_PROMPT_SUGGESTIONS_V1: &str = "prompt_suggestions_v1";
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
    /// Эпоха хранилища секретов из `Hello`: `<boot_id>:<inode базового каталога>`.
    pub secrets_epoch: Option<String>,
}

struct SessionEntry {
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
    capabilities: Vec<String>,
    clock_samples: VecDeque<chrono::Duration>,
}

type Waiters<V> = Arc<Mutex<HashMap<(Uuid, Uuid), V>>>;
type SuggestWaiters = Waiters<oneshot::Sender<Vec<String>>>;
type ClaudeHistoryWaiters = Waiters<oneshot::Sender<Vec<ClaudeHistory>>>;
type PathProbeWaiters = Waiters<oneshot::Sender<canterlot_proto::worker::v1::PathProbe>>;
type PrecheckWaiters = Waiters<(
    Uuid,
    oneshot::Sender<canterlot_proto::worker::v1::PrecheckResult>,
)>;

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

#[derive(Clone)]
pub struct Registry {
    entries: Arc<Mutex<HashMap<Uuid, SessionEntry>>>,
    timers: HubTimers,
    changes: broadcast::Sender<(Uuid, Availability)>,
    /// Моменты ухода машин, ещё не записанные проекцией. Обрыв короче одного прохода
    /// проекции иначе не оставил бы следа: запись снимается при удалении из реестра.
    disconnects: Arc<Mutex<HashMap<Uuid, DateTime<Utc>>>>,
    /// Хаб останавливается: потоки кончаются штатно, и это не обрыв машины.
    shutting_down: Arc<AtomicBool>,
    suggests: SuggestWaiters,
    histories: ClaudeHistoryWaiters,
    probes: PathProbeWaiters,
    prechecks: PrecheckWaiters,
    app_probes: Arc<Mutex<HashMap<Uuid, AppProbeState>>>,
    owner_overview: OwnerOverviewWaiters,
    owner_files: OwnerFileWaiters,
    owner_writes: OwnerWriteWaiters,
    projects: ProjectWaiters,
    mcp_servers: McpServersWaiters,
    mcp_config: McpConfigWaiters,
    opencode_catalog: OpenCodeWaiters,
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
            entries: Arc::new(Mutex::new(HashMap::new())),
            timers,
            changes: broadcast::channel(256).0,
            disconnects: Arc::default(),
            shutting_down: Arc::new(AtomicBool::new(false)),
            suggests: Arc::default(),
            histories: Arc::default(),
            probes: Arc::default(),
            prechecks: Arc::default(),
            app_probes: Arc::default(),
            owner_overview: Arc::default(),
            owner_files: Arc::default(),
            owner_writes: Arc::default(),
            projects: Arc::default(),
            mcp_servers: Arc::default(),
            mcp_config: Arc::default(),
            opencode_catalog: Arc::default(),
        }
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

    /// Живое управляющее соединение машины.
    pub fn connection_id(&self, machine_id: Uuid) -> Option<Uuid> {
        self.entries
            .lock()
            .expect("session registry lock")
            .get(&machine_id)
            .filter(|entry| !entry.revoked.load(std::sync::atomic::Ordering::SeqCst))
            .map(|entry| entry.info.connection_id)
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

    pub fn observe_clock(
        &self,
        machine_id: Uuid,
        machine_ms: u64,
        received_at: chrono::DateTime<chrono::Utc>,
    ) {
        if machine_ms == 0 {
            return;
        }
        let Some(at) = i64::try_from(machine_ms)
            .ok()
            .and_then(chrono::DateTime::from_timestamp_millis)
        else {
            return;
        };
        let mut entries = self.entries.lock().expect("session registry lock");
        if let Some(entry) = entries.get_mut(&machine_id) {
            let received_at =
                chrono::DateTime::from_timestamp_micros(received_at.timestamp_micros())
                    .expect("valid clock sample");
            entry.clock_samples.push_back(received_at - at);
            if entry.clock_samples.len() > 8 {
                entry.clock_samples.pop_front();
            }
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
        self.mark_accepted(machine_id, connection, capabilities);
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

    pub(crate) fn mark_reconciled(&self, machine_id: Uuid, connection_id: Uuid) {
        let mut entries = self.entries.lock().expect("session registry lock");
        if let Some(entry) = entries
            .get_mut(&machine_id)
            .filter(|entry| entry.info.connection_id == connection_id)
        {
            entry.reconciled = true;
            let availability = self.refresh(entry);
            if availability == Availability::Available {
                let _ = self.changes.send((machine_id, availability));
            }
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
            return false;
        };
        entry.cancel.cancel();
        drop(entries);
        // Оборванное соединение не оставляет ожидание до таймера:
        // отправитель бросается, `ask_precheck` сразу получает `NoAnswer`.
        // Зачистка строго по соединению: ожидание замены переживает отбой старого.
        self.cancel_prechecks_for_connection(machine_id, connection_id);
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

    pub(crate) fn credentials(&self) -> Vec<(Uuid, Uuid, Vec<u8>)> {
        self.entries
            .lock()
            .expect("session registry lock")
            .values()
            .map(|entry| {
                (
                    entry.info.machine_id,
                    entry.info.connection_id,
                    entry.credential.clone(),
                )
            })
            .collect()
    }

    pub(crate) fn revoke(&self, machine_id: Uuid, connection_id: Uuid) {
        let mut entries = self.entries.lock().expect("session registry lock");
        if !entries
            .get(&machine_id)
            .is_some_and(|entry| entry.info.connection_id == connection_id)
        {
            drop(entries);
            // Замена уже зарегистрировалась: чужое ожидание не трогаем,
            // своё будим, чтобы не висеть до таймера.
            self.cancel_prechecks_for_connection(machine_id, connection_id);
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
        if entry.availability != availability {
            entry.availability = availability;
            let _ = self.changes.send((entry.info.machine_id, availability));
        }
        availability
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
            info: SessionInfo {
                machine_id,
                connection_id,
                data_attached: false,
                last_heartbeat: Instant::now(),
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
            capabilities: Vec::new(),
            clock_samples: VecDeque::new(),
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
        let key = Uuid::now_v7();
        let cancel = CancellationToken::new();
        if let Some((_, previous)) = entry.data.replace((key, cancel.clone())) {
            previous.cancel();
        }
        entry.info.data_attached = true;
        self.refresh(entry);
        Some(DataLease {
            registry: self.clone(),
            machine_id,
            revoked: entry.revoked.clone(),
            session_key: entry.key,
            key,
            cancel,
        })
    }

    pub(crate) fn heartbeat(&self, machine_id: Uuid, key: Uuid) -> bool {
        let mut entries = self.entries.lock().expect("session registry lock");
        let Some(entry) = entries
            .get_mut(&machine_id)
            .filter(|entry| entry.key == key)
        else {
            return false;
        };
        entry.info.last_heartbeat = Instant::now();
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

pub(crate) struct ControlLease {
    registry: Registry,
    pub machine_id: Uuid,
    pub key: Uuid,
    connection_id: Uuid,
    pub cancel: CancellationToken,
    revoked: Arc<AtomicBool>,
}

impl ControlLease {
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

#[cfg(test)]
mod tests {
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
}
