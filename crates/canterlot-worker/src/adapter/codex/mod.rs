pub mod catalog;
pub mod events;
pub mod home;
pub mod input;
pub mod limits;
pub mod mcp;
pub mod multiple_choice;
pub mod probe;
pub mod process;
#[cfg(feature = "synthetic-adapter")]
pub mod replay;
pub mod requests;
pub mod rpc;
pub mod sandbox;
pub mod seen;
pub mod skills;
pub mod suggestion_auth;
pub mod thread;
pub mod version;

use self::{
    events::{Translated, Translator, TurnErrorInfo, TurnStatus},
    home::{CodexHome, HomeError},
    input::{AdoptedTurn, CurrentSettings, ModelEntry, Outbox, PendingInstructions, model_entries},
    limits::{CrunchContext, LimitTracker, ReachedDecision},
    multiple_choice::{MultipleChoiceQuestion, Registration, RegistrationStore},
    process::{AppServerProcess, LaunchSpec, StdoutLine},
    requests::{Intake, Requests, Resolved},
    rpc::{Incoming, RpcClient, RpcError, RpcId},
    seen::{Seen, SeenStore},
    thread::{Effective, OwnerDefaults, PermissionMode},
};
use crate::adapter::RunEnd;
use crate::{
    adapter::{
        Adapter, AdapterError, AdapterEvent, AgentCallResult, BlockKind, Capabilities, CloseMode,
        CompactOutcome, DecisionOutcome, DecisionProof, GoalCommandOutcome, InstructionMode,
        InstructionSpec, InterruptOutcome, ModelCatalog, Phase, Proof, SessionCatalogHandle,
        SettingsChange, StartSpec, Started, SteerOutcome, Support, Transmission, TransmitOutcome,
        canterlot_mcp::Broker, canterlot_mcp::BrokerEvent, held_tool::HeldTools, reaped,
        session_catalog_refusal,
    },
    config::CodexConfig,
    containment::Containment,
};
use canterlot_proto::goals::GoalAction;
use canterlot_proto::requests::{DecisionPayload, PermissionBehavior};
use canterlot_proto::worker::v1::{RequestSessionCatalog, SessionCatalogStatus};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    path::PathBuf,
    time::Duration,
};
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

// Каталог моделей из зонда worker start: версия CLI и записи model/list.
#[derive(Clone, PartialEq, Eq)]
pub struct CodexCatalog {
    pub version: version::CliVersion,
    pub models: Vec<ModelEntry>,
    /// Почему песочница не работает на этой машине (`sandbox`); пусто — работает.
    pub sandbox_unavailable: &'static str,
}

impl CodexCatalog {
    // Модели каталога, умолчательная первой.
    pub fn models(&self) -> Vec<ModelCatalog> {
        let mut models = self.models.clone();
        models.sort_by_key(|entry| !entry.default);
        models
            .into_iter()
            .map(|entry| ModelCatalog {
                id: entry.id,
                title: entry.title,
                efforts: entry.efforts,
                ..Default::default()
            })
            .collect()
    }
}

/// Файл с принятыми моделями Codex в каталоге данных воркера.
const MODELS_MEMORY: &str = ".codex-models.json";

/// Принятые модели прошлого запуска воркера: после перезагрузки машины первая проба
/// может вернуть чужой список, и сравнивать её не с чем, кроме этой записи.
pub fn recall_models(data_dir: &std::path::Path) -> Option<Vec<ModelEntry>> {
    crate::jobs::state::read_json(&data_dir.join(MODELS_MEMORY))
}

/// Записать принятые модели; сбой записи не мешает работе.
pub fn remember_models(data_dir: &std::path::Path, models: &[ModelEntry]) -> std::io::Result<()> {
    crate::jobs::state::write_json(&data_dir.join(MODELS_MEMORY), &models)
}

#[derive(Debug)]
pub enum DiscoverError {
    Version(version::VersionError),
    Probe(probe::ProbeError),
}

// `codex --version`, model/list без запроса к модели (три попытки за минуту) и проба песочницы.
pub async fn discover(
    cfg: &CodexConfig,
    data_dir: &std::path::Path,
) -> Result<CodexCatalog, DiscoverError> {
    discover_with_cache(cfg, None, &data_dir.join(sandbox::SCRATCH_DIR)).await
}

/// То же с общим на процессы файлом кэша версии; `sandbox_scratch` — каталог пробы песочницы
/// (у воркера — [`sandbox::SCRATCH_DIR`] в каталоге данных).
pub async fn discover_with_cache(
    cfg: &CodexConfig,
    cache: Option<&std::path::Path>,
    sandbox_scratch: &std::path::Path,
) -> Result<CodexCatalog, DiscoverError> {
    let version = version::check_with_cache(
        &cfg.executable,
        crate::adapter::cli_version::DEFAULT_PROBE_DEADLINE,
        cache,
    )
    .await
    .map_err(DiscoverError::Version)?;
    let mut failure = None;
    for attempt in 0..3 {
        match probe::probe_pages(
            &cfg.executable,
            "model/list",
            input::model_list_params(None),
            Duration::from_secs(15),
            input::MODEL_LIST_MAX_PAGES,
        )
        .await
        {
            Ok(pages) => {
                let sandbox_unavailable =
                    sandbox::probe(&cfg.executable, sandbox_scratch, sandbox::PROBE_TIMEOUT).await;
                return Ok(CodexCatalog {
                    version,
                    models: pages.iter().flat_map(model_entries).collect(),
                    sandbox_unavailable,
                });
            }
            Err(error) => {
                failure = Some(error);
                if attempt < 2 {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    }
    Err(DiscoverError::Probe(
        failure.unwrap_or(probe::ProbeError::Timeout),
    ))
}

/// 0.172.0 поднимает состояние на свежем доме больше десяти секунд и больше не
/// пишет «state db backfill is running», по которой старт ждал перенос отдельно.
/// Замер: свежий дом — 16,7 с на весь старт, второй на нём же — 1,3 с; прежних
/// 20 с не хватало. Общий срок старта всё равно ограничивает вызывающий.
const HANDSHAKE_STEP: Duration = Duration::from_secs(30);
/// Codex переносит состояние в sqlite при первом запуске на доме и не отвечает
/// на `initialize`, пока перенос идёт. Столько ждём, увидев об этом строку в stderr.
const BACKFILL_TIMEOUT: Duration = Duration::from_secs(600);
const BACKFILL_REPORT: &str = "state db backfill is running";
const BACKFILL_STUCK: &str = "timed out waiting for state db backfill";
const CRUNCH_PROBE: Duration = Duration::from_secs(15);
/// Сколько кнопочное сжатие ждёт пару `contextCompaction`, прежде чем признать отказ.
const COMPACT_TIMEOUT: Duration = Duration::from_secs(300);

type RpcResult = Result<Value, RpcError>;

pub struct CodexAdapter {
    cfg: CodexConfig,
    exec_dir: PathBuf,
    deadline: Duration,
    /// Первый срок пробы `--version`; повтор идёт с удвоенным сроком.
    cli_version_probe: Duration,
    /// Общий на процессы файл успешных проб: переживает смену сопровождения.
    cli_version_cache: Option<PathBuf>,
    /// Срок шага рукопожатия; в тестах короче, чтобы не ждать все 30 секунд.
    handshake_step: Duration,
    /// Сколько ждать `initialize`, пока app-server переносит состояние в sqlite.
    backfill_timeout: Duration,
    proc: Option<AppServerProcess>,
    rpc: RpcClient,
    translator: Option<Translator>,
    /// Наблюдаемые статусы MCP этого процесса: уведомления CLI, не конфигурация.
    mcp_statuses: mcp::McpStatuses,
    requests: Requests,
    limits_calls: HashMap<Uuid, String>,
    outbox: Outbox,
    limits: LimitTracker,
    broker: Option<Broker>,
    tool_set: mcp::ToolSet,
    events: VecDeque<AdapterEvent>,
    hold: HeldTools,
    pending_writes: VecDeque<Value>,
    effective: Option<Effective>,
    owner: OwnerDefaults,
    models: Vec<ModelEntry>,
    mode: PermissionMode,
    effort: Option<String>,
    workdir: PathBuf,
    instructions: InstructionSpec,
    /// Блок новых инструкций, ждущий следующего turn/start: на 0.172.0
    /// `thread/resume` поле `developerInstructions` не применяет.
    pending_instructions: Option<PendingInstructions>,
    /// Записи «что видел тред»: нет — дом canterlot не определить, адаптер без записей.
    seen: Option<SeenStore>,
    /// Хаб согласовал нативный форк: только тогда отдаём точки разреза.
    fork_at: bool,
    /// Эфемерный форк бокового чата: свой id на каждый запуск, записей не оставляет.
    ephemeral_thread: bool,
    codex_home: Option<CodexHome>,
    /// Делегированная сессия: дом без конфига MCP владельца, без приложений и плагинов.
    isolate_mcp: bool,
    /// Подсказка DIL положена этому разговору (обычный разговор владельца).
    dil_hint: bool,
    /// Ревизия согласия на подсказку следующего сообщения; ноль — инструкции нет.
    inline_revision: u64,
    /// Ревизия, которую тред действительно видел; ноль — подтверждения нет.
    inline_installed: u64,
    /// `[execution].delegate_mcp_servers`: серверы владельца, разрешённые делегату.
    delegate_mcp: Vec<String>,
    /// Разрешённые серверы, оставленные в копии `config.toml` последнего запуска.
    delegate_mcp_kept: Vec<String>,
    /// Пропущенные разрешённые серверы, о которых уже сообщено.
    delegate_mcp_reported: Vec<String>,
    last_noted: Option<u16>,
    turn_items: HashSet<String>,
    started_items: HashMap<String, Value>,
    completed_status: HashMap<String, Option<String>>,
    responses: HashMap<i64, RpcResult>,
    resolved: VecDeque<Resolved>,
    /// Решение владельца, чей `serverRequest/resolved` ждёт `deliver_decision`: только его
    /// подтверждение копится в `resolved`, прочие (отказы, опоздавшие) не нужны никому.
    decision_wait: Option<String>,
    /// Срок мягкой остановки: сколько close ждёт выхода app-server после закрытия stdin.
    stop_grace: Duration,
    proof_for: Option<Uuid>,
    proof_seen: bool,
    /// Вводы с `Undetermined` по сроку: позднее доказательство уходит `InputAccepted`.
    unconfirmed: HashSet<Uuid>,
    /// turn/start без разобранного ответа: в пути или опоздал к сроку.
    pending_turn: Option<PendingTurn>,
    /// Последняя команда владельца: ходы, начатые CLI сам (например, по цели),
    /// приписываются ей тем же путём, что и пробуждающие ходы других харнессов.
    last_command: Option<Uuid>,
    /// Кнопка «Сжать контекст» запустила `thread/compact/start`: ближайший эпизод ручной.
    compact_manual: bool,
    /// Команда сжатия ждёт итога парой `contextCompaction`: им она и закрывается.
    compact_pending: Option<(Uuid, Instant)>,
    /// Сжатие идёт своим ходом: команда закрывается его концом, а не элементом.
    compact_turn: bool,
    /// Итог элемента `contextCompaction`, ждущий конца хода сжатия.
    compact_done: Option<bool>,
    eof: bool,
    exited: bool,
    start_attempted: bool,
    relay_executable: Option<PathBuf>,
    crunch: Option<PendingCrunch>,
    /// Срок одного запроса каталога исполнения; в тестах короче боевого.
    catalog_timeout: Duration,
    /// Текущая привязка снимка каталога: только ключ выбора → имя, без путей.
    catalog_selections: HashMap<String, String>,
    /// Запрос каталога, ждущий ответа сервера.
    catalog_pending: Option<catalog::PendingCatalog>,
    /// Ответ каталога на фоновой проекции файлов.
    catalog_inflight: Option<catalog::InflightCatalog>,
    /// Эпоха событий: ход, настройки и `skills/changed` её двигают.
    catalog_epoch: u64,
    /// Счётчик процессов: замена сервера двигает его даже при тех же id.
    catalog_process_seq: u64,
    /// Версия бинарника, которой запущен текущий процесс (проба старта).
    catalog_probe_version: Option<String>,
    /// Сырой каталог из ответа сервера о треде: строка без единого
    /// файлового вызова по ней; доверенным становится только при точном
    /// совпадении с каноническим рабочим каталогом запуска.
    catalog_cwd: Option<String>,
    /// Канонический доверенный рабочий каталог, вычисленный по запросу.
    catalog_trusted_cwd: Option<PathBuf>,
    /// Исходящий запрос каталога отдельно от ответов на запросы сервера:
    /// чистка коллизий чужих ответов его не касается, а отмена снимает.
    catalog_outbound: Option<Value>,
    /// Стража текущего снимка: отзывается при обесценивании раньше, чем
    /// ручка успеет отдать готовый список.
    catalog_guard: Option<std::sync::Arc<crate::adapter::SessionCatalogGuard>>,
    /// Привязка исполнения из `StartSpec`: без неё запрос некому сверить.
    catalog_execution: Option<(Uuid, u64)>,
    /// Исполнение началось форком: первичным оно не является никогда.
    catalog_was_fork: bool,
    /// Хаб подтвердил обычный корневой разговор владельца для этого запуска.
    multiple_choice_root_allowed: bool,
    multiple_choice_conversation: Option<Uuid>,
    multiple_choice_store: Option<RegistrationStore>,
    /// Фактический каталог рулонов дома владельца (`<owner_home>/sessions`),
    /// заново выводимый для каждого запуска процесса.
    multiple_choice_store_root: Option<PathBuf>,
    /// Право открывать карточки этого процесса: только после проверенной
    /// регистрации на своём треде и точной версии CLI.
    multiple_choice_registration: Option<Registration>,
    /// Версия бинарника из пробы запуска (может быть кэшем обёртки).
    multiple_choice_version_verified: bool,
    /// Версия, которую объявил сам запущенный процесс в `initialize`.
    multiple_choice_live_version_verified: bool,
    /// Прямой ввод владельца, переданный сопровождением для этой команды.
    multiple_choice_direct_input: Option<Uuid>,
    /// Ход, подтверждённый ответом turn/start именно на прямой ввод владельца.
    multiple_choice_confirmed_turn: Option<DirectTurn>,
    /// Ответ turn/start получен, ждём эхо сообщения владельца того же хода.
    multiple_choice_pending_turn: Option<DirectTurn>,
    /// Свежий тред получил dynamicTools; маркер ещё не записан, пока CLI не
    /// создал рулон и его физический каталог можно проверить.
    multiple_choice_fresh_pending: bool,
    /// Последнее эхо userMessage основного треда: команда и ход сообщения.
    proof_echo: Option<(Uuid, String)>,
    /// Активный ход, опровергнутый новым main turn/started до ответа turn/start.
    contradicted_turn: Option<String>,
    /// Ввод, чей turn/started переиспользовал уже известный id до ответа turn/start.
    contradicted_pending_command: Option<Uuid>,
    multiple_choice_live: HashMap<DynamicCallKey, Value>,
    multiple_choice_consumed: HashSet<DynamicCallKey>,
    multiple_choice_proofs: HashMap<String, Option<bool>>,
    multiple_choice_diagnostic_noted: bool,
}

const MAX_DYNAMIC_LIVE: usize = 8;
/// Предел принятых идентичностей вызовов в пределах одного корневого хода;
/// на новом ходе множество сбрасывается, поэтому длинная сессия не упирается
/// в общий лимит процесса.
const MAX_DYNAMIC_CONSUMED: usize = 64;

struct DirectTurn {
    turn_id: String,
    command_id: Uuid,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct DynamicCallKey {
    thread_id: String,
    turn_id: String,
    call_id: String,
}

impl fmt::Debug for DynamicCallKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DynamicCallKey")
            .field("thread_id_len", &self.thread_id.len())
            .field("turn_id_len", &self.turn_id.len())
            .field("call_id_len", &self.call_id.len())
            .finish()
    }
}

/// Ход, кончившийся лимитом без исчерпанного окна в снимке: свежее чтение
/// лимитов идёт отдельной задачей, конец хода ждёт его в `self`, а не на стеке
/// `next_event`, который супервизор бросает.
struct PendingCrunch {
    ctx: CrunchContext,
    task: tokio::task::JoinHandle<Result<Value, probe::ProbeError>>,
    finish: Vec<AdapterEvent>,
}

type CrunchResult = Result<Result<Value, probe::ProbeError>, tokio::task::JoinError>;

async fn crunch_done(crunch: &mut Option<PendingCrunch>) -> CrunchResult {
    match crunch {
        Some(pending) => (&mut pending.task).await,
        None => std::future::pending().await,
    }
}

struct PendingTurn {
    rpc_id: i64,
    command_id: Uuid,
    settings: Option<SettingsChange>,
    direct_owner_input: bool,
}

/// Забрать строку каталога из слота и отдать писателю одним вызовом.
/// Слот пуст с момента забора: повторной отправки той же строки не будет
/// ни при ошибке записи, ни при отмене ожидающего будущего (писатель
/// буферизует строку до своего первого ожидания).
async fn take_and_write<W>(
    slot: &mut Option<Value>,
    writer: &mut W,
    mut write: impl AsyncFnMut(&mut W, Value) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    let Some(line) = slot.take() else {
        return Ok(false);
    };
    write(writer, line).await?;
    Ok(true)
}

/// Инструкции адаптера до перезапуска со сменой: к ним он возвращается, если ход
/// после перезапуска отклонён.
struct InstructionsSnapshot {
    instructions: InstructionSpec,
    mode: PermissionMode,
    effort: Option<String>,
    model: Option<String>,
    pending: Option<PendingInstructions>,
}

/// Параметры перезапуска app-server с возобновлением треда.
struct ResumeLaunch<'a> {
    mode: PermissionMode,
    launch_mode: InstructionMode,
    model: Option<&'a str>,
    dev: &'a str,
    home: Option<&'a CodexHome>,
}

impl CodexAdapter {
    pub fn new(cfg: CodexConfig, exec_dir: PathBuf, deadline: Duration) -> Self {
        Self {
            cfg,
            exec_dir,
            deadline,
            cli_version_probe: crate::adapter::cli_version::DEFAULT_PROBE_DEADLINE,
            cli_version_cache: None,
            handshake_step: HANDSHAKE_STEP,
            backfill_timeout: BACKFILL_TIMEOUT,
            proc: None,
            rpc: RpcClient::new(),
            translator: None,
            mcp_statuses: mcp::McpStatuses::new(),
            requests: Requests::new(),
            limits_calls: HashMap::new(),
            outbox: Outbox::new(),
            limits: LimitTracker::default(),
            broker: None,
            tool_set: mcp::ToolSet::LimitsOnly,
            events: VecDeque::new(),
            hold: HeldTools::default(),
            pending_writes: VecDeque::new(),
            effective: None,
            owner: thread::owner_defaults_from(&Value::Null),
            models: Vec::new(),
            mode: PermissionMode::Owner,
            effort: None,
            workdir: PathBuf::new(),
            instructions: InstructionSpec {
                mode: InstructionMode::Owner,
                text: String::new(),
                preset_id: None,
                revision: 0,
                title: String::new(),
            },
            codex_home: None,
            pending_instructions: None,
            seen: None,
            fork_at: false,
            ephemeral_thread: false,
            isolate_mcp: false,
            dil_hint: false,
            inline_revision: 0,
            inline_installed: 0,
            delegate_mcp: Vec::new(),
            delegate_mcp_kept: Vec::new(),
            delegate_mcp_reported: Vec::new(),
            last_noted: None,
            turn_items: HashSet::new(),
            started_items: HashMap::new(),
            completed_status: HashMap::new(),
            responses: HashMap::new(),
            resolved: VecDeque::new(),
            decision_wait: None,
            stop_grace: Duration::from_secs(5),
            proof_for: None,
            proof_seen: false,
            unconfirmed: HashSet::new(),
            pending_turn: None,
            last_command: None,
            compact_manual: false,
            compact_pending: None,
            compact_turn: false,
            compact_done: None,
            eof: false,
            exited: false,
            start_attempted: false,
            relay_executable: None,
            crunch: None,
            catalog_timeout: Duration::from_secs(10),
            catalog_selections: HashMap::new(),
            catalog_pending: None,
            catalog_inflight: None,
            catalog_epoch: 0,
            catalog_process_seq: 0,
            catalog_probe_version: None,
            catalog_cwd: None,
            catalog_trusted_cwd: None,
            catalog_outbound: None,
            catalog_guard: None,
            catalog_execution: None,
            catalog_was_fork: false,
            multiple_choice_root_allowed: false,
            multiple_choice_conversation: None,
            multiple_choice_store: None,
            multiple_choice_store_root: None,
            multiple_choice_registration: None,
            multiple_choice_version_verified: false,
            multiple_choice_live_version_verified: false,
            multiple_choice_direct_input: None,
            multiple_choice_confirmed_turn: None,
            multiple_choice_pending_turn: None,
            multiple_choice_fresh_pending: false,
            proof_echo: None,
            contradicted_turn: None,
            contradicted_pending_command: None,
            multiple_choice_live: HashMap::new(),
            multiple_choice_consumed: HashSet::new(),
            multiple_choice_proofs: HashMap::new(),
            multiple_choice_diagnostic_noted: false,
        }
    }

    /// Срок запроса каталога для тестов.
    pub fn with_catalog_timeout(mut self, timeout: Duration) -> Self {
        self.catalog_timeout = timeout;
        self
    }

    /// Имя по ключу выбора текущего снимка; снимок мёртв вместе с процессом.
    pub fn session_catalog_selection(&self, selection_id: &str) -> Option<String> {
        // Ключ сам по себе не власть: отсутствующая или отозванная стража
        // означает, что пригодного снимка нет, даже если карта ещё полна.
        match self.catalog_guard.as_ref() {
            Some(guard) if !guard.revoked() => {}
            _ => return None,
        }
        self.catalog_selections.get(selection_id).cloned()
    }

    // --- живой каталог исполнения -------------------------------------------
    // Один запрос за раз; ответ завершает ручку, а не событие адаптера.
    // Условия готовности: совпадение исполнения и поколения из запуска,
    // первичный (не форк, не делегированный, не боковой) тред, доказанная
    // версия пробы и ответа сервера, каталог из ответа сервера и простой.
    // Корень разговора и очередь супервизора адаптер не видит: их доказывает
    // вызывающий перед вызовом.

    fn current_catalog_token(&self) -> Option<catalog::CatalogToken> {
        let effective = self.effective.as_ref()?;
        if effective.thread_id.is_empty() {
            return None;
        }
        // Сырой ответ сервера сверяется строкой с доверенным каталогом;
        // файловый вызов по нему не делается ни здесь, ни раньше.
        let raw = self.catalog_cwd.as_deref()?;
        if !skills::clean_absolute(raw) {
            return None;
        }
        let trusted = self.catalog_trusted_cwd.as_ref()?;
        if trusted.to_str() != Some(raw) {
            return None;
        }
        Some(catalog::CatalogToken {
            process_seq: self.catalog_process_seq,
            epoch: self.catalog_epoch,
            thread_id: effective.thread_id.clone(),
            cwd: trusted.clone(),
            probe_version: self.catalog_probe_version.clone()?,
            thread_version: effective.cli_version.clone(),
        })
    }

    /// Снять старый снимок: карта выбора чистится, стража отзывается —
    /// готовый, но ещё не забранный ответ ручки права не сохранит.
    fn clear_catalog_snapshot(&mut self) {
        self.catalog_selections.clear();
        if let Some(guard) = self.catalog_guard.take() {
            guard.revoke();
        }
    }

    /// Граница записи: слот каталога уходит на провод только при живом
    /// отправителе, непросроченном сроке, совпадении токена и простое.
    /// Вызывается непосредственно перед записью на любом пути сброса.
    fn revalidate_catalog_outbound(&mut self) -> bool {
        let Some(pending) = self.catalog_pending.as_ref() else {
            self.catalog_outbound = None;
            return false;
        };
        if pending.sender.is_closed() {
            self.clear_catalog_snapshot();
            self.catalog_outbound = None;
            let pending = self.catalog_pending.take().expect("checked above");
            self.rpc.forget(pending.rpc_id);
            return false;
        }
        if Instant::now() >= pending.deadline || self.catalog_busy_now() {
            self.abort_catalog(SessionCatalogStatus::Busy);
            return false;
        }
        let matches = self
            .current_catalog_token()
            .is_some_and(|current| current == pending.token);
        if !matches {
            let replaced = self.current_catalog_token().is_none_or(|current| {
                current.process_seq
                    != self
                        .catalog_pending
                        .as_ref()
                        .expect("checked above")
                        .token
                        .process_seq
            });
            let status = if replaced {
                SessionCatalogStatus::Unavailable
            } else {
                SessionCatalogStatus::Busy
            };
            self.abort_catalog(status);
            return false;
        }
        true
    }

    /// Запись ушла в штатную очередь процесса, но не подтвердилась: строку
    /// не повторяем (дубль уже предзаписан), запрос забывается молча —
    /// ответ по нему не публикуется никому.
    fn fail_catalog_write(&mut self) {
        self.clear_catalog_snapshot();
        self.catalog_outbound = None;
        if let Some(pending) = self.catalog_pending.take() {
            self.rpc.forget(pending.rpc_id);
        }
    }

    /// Завершённая фоновая проекция без живой ручки больше место не держит.
    fn discard_finished_catalog(&mut self) {
        if self
            .catalog_inflight
            .as_ref()
            .is_some_and(|inflight| inflight.sender.is_none() && inflight.task.is_finished())
        {
            self.catalog_inflight = None;
        }
    }

    fn catalog_busy_now(&self) -> bool {
        self.turn_running()
            || self.compact_pending.is_some()
            || self.compact_manual
            || self.compact_turn
            || self.pending_instructions.is_some()
            || self.crunch.is_some()
            || self.decision_wait.is_some()
    }

    fn abort_catalog(&mut self, status: SessionCatalogStatus) {
        self.clear_catalog_snapshot();
        self.catalog_outbound = None;
        if let Some(pending) = self.catalog_pending.take() {
            self.rpc.forget(pending.rpc_id);
            let _ = pending
                .sender
                .send(session_catalog_refusal(pending.request, status));
        }
        if let Some(inflight) = self.catalog_inflight.as_mut() {
            // Задача остаётся отслеженной до конца: отменённая блокирующая
            // проекция не отцепляется вникуда, место снимка она уже не держит.
            inflight.task.abort();
            if let Some(sender) = inflight.sender.take() {
                let _ = sender.send(session_catalog_refusal(inflight.request.clone(), status));
            }
        }
    }

    /// Событие внутри того же процесса обесценило запрос: ответ больше не
    /// доказывает свежесть, ручка получает временный отказ.
    fn invalidate_catalog(&mut self, status: SessionCatalogStatus) {
        self.catalog_epoch += 1;
        self.catalog_selections.clear();
        self.abort_catalog(status);
    }

    /// Процесс заменён или умер: прежняя привязка не воскреснет даже при
    /// тех же id треда и каталога — счётчик процессов уже сдвинулся.
    fn reset_catalog_process(&mut self) {
        self.catalog_process_seq += 1;
        self.catalog_epoch += 1;
        self.catalog_selections.clear();
        self.catalog_cwd = None;
        self.catalog_trusted_cwd = None;
        self.catalog_probe_version = None;
        self.abort_catalog(SessionCatalogStatus::Unavailable);
    }

    /// Сырой каталог нового треда — только из его ответа и только при
    /// доказанном-id продолжении: чужой возобновлённый тред доверия не даёт.
    fn note_effective_cwd(&mut self, effective: &thread::Effective, expected: Option<&str>) {
        self.catalog_cwd = match expected {
            Some(thread_id) if thread_id != effective.thread_id => None,
            _ => effective.cwd.clone(),
        };
        self.catalog_trusted_cwd = None;
    }

    async fn settle_catalogs(&mut self) {
        let now = Instant::now();
        if let Some(pending) = &self.catalog_pending {
            if pending.sender.is_closed() {
                let pending = self.catalog_pending.take().expect("checked above");
                self.rpc.forget(pending.rpc_id);
                self.catalog_outbound = None;
            } else if now >= pending.deadline {
                let pending = self.catalog_pending.take().expect("checked above");
                self.rpc.forget(pending.rpc_id);
                self.catalog_outbound = None;
                let _ = pending.sender.send(session_catalog_refusal(
                    pending.request,
                    SessionCatalogStatus::Busy,
                ));
            }
        }
        let Some(inflight) = self.catalog_inflight.as_mut() else {
            return;
        };
        if let Some(sender) = &inflight.sender
            && sender.is_closed()
        {
            // Ручку бросили: задачу не отцепляем, а дожимаем до конца молча.
            inflight.task.abort();
            inflight.sender = None;
            return;
        }
        if !inflight.task.is_finished() {
            if now >= inflight.deadline
                && let Some(sender) = inflight.sender.take()
            {
                inflight.task.abort();
                let _ = sender.send(session_catalog_refusal(
                    inflight.request.clone(),
                    SessionCatalogStatus::Busy,
                ));
            }
            return;
        }
        let mut inflight = self.catalog_inflight.take().expect("checked above");
        // Задача уже завершена (`is_finished` выше): ожидание готово сразу.
        let projection = (&mut inflight.task).await.ok().flatten();
        let Some(sender) = inflight.sender.take() else {
            return;
        };
        // Срок и живость перепроверяются в момент завершения, а не запроса:
        // готовая проекция после срока или при живом ходе не уходит.
        let current = self.current_catalog_token();
        let token_matches = current
            .as_ref()
            .is_some_and(|current| current == &inflight.token);
        let stale = Instant::now() >= inflight.deadline || self.catalog_busy_now();
        if token_matches && !stale {
            let reply = catalog::reply_from_projection(
                inflight.request.clone(),
                &match &projection {
                    Some(projection) => projection.clone(),
                    None => skills::SkillsProjection::Unavailable,
                },
            );
            let selections: HashMap<String, String> = reply
                .entries
                .iter()
                .map(|entry| (entry.selection_id.clone(), entry.name.clone()))
                .collect();
            let ready = reply.status == SessionCatalogStatus::Ready as i32;
            // Карта снимка становится пригодной только после состоявшейся
            // доставки и только под живой стражей; провал отправки следов
            // не оставляет.
            match sender.send(reply) {
                Ok(()) if ready => {
                    if self
                        .catalog_guard
                        .as_ref()
                        .is_some_and(|guard| !guard.revoked())
                    {
                        self.catalog_selections = selections;
                    } else {
                        self.catalog_selections.clear();
                    }
                }
                Ok(()) => self.catalog_selections.clear(),
                Err(_) => self.clear_catalog_snapshot(),
            }
        } else {
            let replaced =
                current.is_none_or(|current| current.process_seq != inflight.token.process_seq);
            let status = if replaced {
                SessionCatalogStatus::Unavailable
            } else {
                SessionCatalogStatus::Busy
            };
            let _ = sender.send(session_catalog_refusal(inflight.request, status));
        }
    }

    fn start_catalog_projection(&mut self, result: RpcResult) {
        let Some(pending) = self.catalog_pending.take() else {
            return;
        };
        let cwd = pending.token.cwd.clone();
        let value = result.ok();
        let task = tokio::task::spawn_blocking(move || catalog::project_blocking(cwd, value));
        self.catalog_inflight = Some(catalog::InflightCatalog {
            request: pending.request,
            token: pending.token,
            deadline: pending.deadline,
            sender: Some(pending.sender),
            task,
        });
    }

    fn request_catalog_live(&mut self, request: RequestSessionCatalog) -> SessionCatalogHandle {
        self.discard_finished_catalog();
        let identity_ok = request.harness == "codex"
            && catalog::canonical_uuid(&request.request_id)
            && catalog::canonical_uuid(&request.conversation_id)
            && catalog::canonical_uuid(&request.execution_id)
            && self
                .catalog_execution
                .is_some_and(|(execution, generation)| {
                    request.execution_id == execution.to_string()
                        && request.execution_generation == generation
                        && generation != 0
                });
        if !identity_ok {
            // Неизвестный запрос не снимает стражу живого запроса: снимок
            // чистится только когда активного уточнения нет.
            if self.catalog_pending.is_none() && self.catalog_inflight.is_none() {
                self.clear_catalog_snapshot();
            }
            return SessionCatalogHandle::ready(session_catalog_refusal(
                request,
                SessionCatalogStatus::Unavailable,
            ));
        }
        if self.catalog_pending.is_some() || self.catalog_inflight.is_some() {
            return SessionCatalogHandle::ready(session_catalog_refusal(
                request,
                SessionCatalogStatus::Busy,
            ));
        }
        // Новый запрос и любой отказ после него снимают прежний снимок.
        self.clear_catalog_snapshot();
        if self.catalog_busy_now() {
            return SessionCatalogHandle::ready(session_catalog_refusal(
                request,
                SessionCatalogStatus::Busy,
            ));
        }
        let primary = !self.catalog_was_fork && !self.ephemeral_thread && !self.isolate_mcp;
        let version_ok = self
            .effective
            .as_ref()
            .is_some_and(|effective| self.session_version_matches(&effective.cli_version));
        let alive = self.proc.is_some()
            && !self.eof
            && !self.exited
            && self.translator.is_some()
            && self.effective.is_some();
        if self.catalog_trusted_cwd.is_none() {
            self.catalog_trusted_cwd = catalog::canonical_trusted(&self.workdir);
        }
        let Some(token) = self.current_catalog_token() else {
            return SessionCatalogHandle::ready(session_catalog_refusal(
                request,
                SessionCatalogStatus::Unavailable,
            ));
        };
        if !primary || !version_ok || !alive {
            return SessionCatalogHandle::ready(session_catalog_refusal(
                request,
                SessionCatalogStatus::Unavailable,
            ));
        }
        let deadline = crate::adapter::catalog_deadline_after(self.catalog_timeout);
        let (handle, sender, guard) = SessionCatalogHandle::pending(deadline);
        let (id, message) = self.rpc.request(
            "skills/list",
            json!({
                "cwds": [token.cwd.to_string_lossy()],
                "forceReload": true,
            }),
        );
        self.catalog_guard = Some(guard);
        self.catalog_pending = Some(catalog::PendingCatalog {
            rpc_id: id,
            token,
            deadline,
            request,
            sender,
        });
        self.catalog_outbound = Some(message);
        handle
    }

    /// Сроки рукопожатия для тестов: обычный шаг и ожидание переноса sqlite.
    pub fn with_handshake_timing(
        mut self,
        handshake_step: Duration,
        backfill_timeout: Duration,
    ) -> Self {
        self.handshake_step = handshake_step;
        self.backfill_timeout = backfill_timeout;
        self
    }

    pub fn with_relay_executable(mut self, executable: PathBuf) -> Self {
        self.relay_executable = Some(executable);
        self
    }

    pub fn with_delegate_mcp_servers(mut self, names: &[String]) -> Self {
        self.delegate_mcp = crate::adapter::delegate_mcp_names(names);
        self
    }

    fn diagnostic(&mut self, kind: &'static str, required: bool) {
        self.events.push_back(AdapterEvent::Diagnostic {
            kind,
            event_type: kind.into(),
            required,
            field_names: Vec::new(),
        });
    }

    fn server_instructions(&self) -> &'static str {
        crate::adapter::canterlot_mcp::mcp::server_instructions(self.tool_set, "codex")
    }

    /// Наблюдение статуса MCP: публикуется только после подтверждения треда и
    /// только для серверов, которые процесс этой сессии действительно держит.
    fn note_mcp_status(&mut self, method: &str, params: &Value) {
        if let Some(servers) = self.mcp_statuses.note(method, params) {
            self.events.push_back(AdapterEvent::McpServers { servers });
        }
    }

    fn confirm_mcp_statuses(&mut self, thread_id: &str) {
        if let Some(servers) = self.mcp_statuses.confirm(thread_id) {
            self.events.push_back(AdapterEvent::McpServers { servers });
        }
    }

    /// Изолированной сессии доступны только canterlot и оставленные владельцем
    /// серверы; фильтр применяется до накопления статусов и до занятия места.
    fn configure_mcp_statuses(&mut self) {
        let allowed = self.isolate_mcp.then(|| {
            let mut names = Vec::with_capacity(self.delegate_mcp_kept.len() + 1);
            names.push(mcp::SERVER_NAME.to_owned());
            names.extend(self.delegate_mcp_kept.iter().cloned());
            names
        });
        self.mcp_statuses.set_allowed(allowed);
    }

    /// Забыть наблюдения прежнего процесса; прежний снимок в хабе заменяется пустым.
    fn reset_mcp_statuses(&mut self) {
        if let Some(servers) = self.mcp_statuses.reset() {
            self.events.push_back(AdapterEvent::McpServers { servers });
        }
    }

    fn push_process_exited(&mut self, event: AdapterEvent) {
        self.reset_catalog_process();
        self.reset_mcp_statuses();
        self.events.push_back(event);
    }

    fn error_block(
        &mut self,
        diagnosis: canterlot_proto::codex_failure::Diagnosis,
        command_id: Option<Uuid>,
    ) {
        let block_id = Uuid::now_v7();
        let model = self
            .effective
            .as_ref()
            .map(|effective| effective.model.clone())
            .unwrap_or_default();
        self.events.push_back(AdapterEvent::BlockStarted {
            main_assistant_text: false,
            block_id,
            kind: BlockKind::Error,
            input_command_id: command_id,
            parent: None,
            agent: "orchestrator".into(),
            model,
            tool_name: None,
            summary: Some(diagnosis.summary()),
            approved_by: None,
        });
        self.events.push_back(AdapterEvent::BlockFinal {
            block_id,
            text: diagnosis.text(),
            summary: Some(diagnosis.summary()),
        });
    }

    // --- чтение потока ------------------------------------------------------

    // Одно чтение stdout, событие брокера, конец свежего чтения лимитов или
    // проверка выхода. Отмена безопасна: обработка синхронна, состояние в `self`.
    async fn pump_once(&mut self) {
        self.settle_catalogs().await;
        if self.exited || self.proc.is_none() {
            let result = crunch_done(&mut self.crunch).await;
            self.finish_crunch(result);
            return;
        }
        let proc = self.proc.as_mut().unwrap();
        let broker = self.broker.as_mut().unwrap();
        let crunch = &mut self.crunch;
        if self.eof {
            tokio::select! {
                result = crunch_done(crunch) => self.finish_crunch(result),
                status = proc.wait() => {
                    self.exited = true;
                    let event = status.map(exit_event).unwrap_or(AdapterEvent::ProcessExited {
                        code: None,
                        signal: None,
                    });
                    self.push_process_exited(event);
                }
                event = broker.next() => self.on_broker(event),
            }
        } else {
            tokio::select! {
                biased;
                result = crunch_done(crunch) => self.finish_crunch(result),
                line = proc.next_line() => self.dispatch_line(line),
                event = broker.next() => self.on_broker(event),
                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                    if let Some(status) = proc.try_wait().ok().flatten() {
                        self.exited = true;
                        self.push_process_exited(exit_event(status));
                    }
                }
            }
        }
    }

    fn dispatch_line(&mut self, line: StdoutLine) {
        match line {
            StdoutLine::Eof => {
                self.eof = true;
                // Конец потока обесценивает запрос сразу, не дожидаясь выхода.
                self.reset_catalog_process();
            }
            StdoutLine::Oversized(_) => self.diagnostic("oversized_frame", false),
            StdoutLine::Line(line) => match rpc::classify(&line) {
                Incoming::Response { id, result } => {
                    let method = self.rpc.resolve(&id);
                    let catalog_reply = method == Some("skills/list")
                        && matches!(&id, RpcId::Int(number) if self.catalog_pending.as_ref().is_some_and(|pending| pending.rpc_id == *number));
                    if catalog_reply {
                        // Ответ каталога не обычный `responses`: его проекция
                        // идёт фоном, а ручка завершится сама по себе.
                        self.start_catalog_projection(result);
                    } else if method.is_some()
                        && let RpcId::Int(number) = id
                    {
                        self.responses.insert(number, result);
                    }
                }
                Incoming::Notification { method, params } => {
                    if self.handle_multiple_choice_notification(&method, &params) {
                        return;
                    }
                    if self.ignore_stale_or_malformed_turn_started(&method, &params) {
                        return;
                    }
                    let translated = self.feed_notification(&method, &params);
                    let markable = (method == "item/started")
                        .then(|| params.get("item"))
                        .flatten()
                        .filter(|item| {
                            matches!(
                                item.get("type").and_then(Value::as_str),
                                Some("commandExecution" | "fileChange")
                            )
                        })
                        .and_then(|item| item.get("id").and_then(Value::as_str))
                        .map(str::to_owned);
                    for item in translated {
                        match (&markable, item) {
                            (
                                Some(item_id),
                                Translated::Event(
                                    event @ AdapterEvent::BlockStarted {
                                        kind: BlockKind::ToolCall,
                                        ..
                                    },
                                ),
                            ) => self.hold_tool(item_id.clone(), event),
                            (_, item) => self.on_translated(item),
                        }
                    }
                }
                Incoming::ServerRequest { id, method, params } => {
                    self.on_server_request(id, &method, &params)
                }
                Incoming::Invalid => self.diagnostic("unparsed_line", false),
            },
        }
    }

    // Поздний main turn/started уже завершённого/известного хода или кадр без id
    // не должен даже публиковать новую фазу поверх живого хода и его ожидания.
    fn ignore_stale_or_malformed_turn_started(&mut self, method: &str, params: &Value) -> bool {
        if method != "turn/started" {
            return false;
        }
        let Some(thread_id) = params.get("threadId").and_then(Value::as_str) else {
            return false;
        };
        if self
            .effective
            .as_ref()
            .is_none_or(|effective| effective.thread_id != thread_id)
        {
            return false;
        }
        let turn_id = params
            .get("turn")
            .and_then(|turn| turn.get("id"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if turn_id.trim().is_empty() {
            return true;
        }
        let stale = match self.outbox.active() {
            Some(active) if active.turn_id != turn_id => self.outbox.announced_or_known(turn_id),
            Some(_) => false,
            None => self.pending_turn.is_none() && self.outbox.announced_or_known(turn_id),
        };
        if stale {
            self.outbox.seal_announced(turn_id);
        }
        stale
    }

    // Уведомления без ожидания: перевод и очередь событий.
    fn feed_notification(&mut self, method: &str, params: &Value) -> Vec<Translated> {
        // Глобальный сброс каталога сервера: летящий снимок устарел.
        if method == "skills/changed" {
            self.invalidate_catalog(SessionCatalogStatus::Busy);
        }
        self.note_mcp_status(method, params);
        if let Some(event) = mcp::startup_status_event(method, params) {
            self.events.push_back(event);
        }
        // Статус MCP уже разобран выше; переводчику он не нужен и не должен
        // считаться кадром чужого треда.
        if method == "mcpServer/startupStatus/updated" {
            return Vec::new();
        }
        if method == "item/started"
            && let Some(item) = params.get("item")
            && let Some(id) = item.get("id").and_then(Value::as_str)
        {
            if self.outbox.active().is_some_and(|active| {
                params.get("turnId").and_then(Value::as_str) == Some(active.turn_id.as_str())
            }) {
                self.turn_items.insert(id.to_owned());
            }
            // Правка любого треда (и субагента): карточке разрешения нужен её diff.
            if item.get("type").and_then(Value::as_str) == Some("fileChange") {
                self.started_items.insert(id.to_owned(), item.clone());
            }
        }
        if method == "item/completed"
            && let Some(id) = params
                .get("item")
                .and_then(|item| item.get("id"))
                .and_then(Value::as_str)
        {
            self.started_items.remove(id);
            // У relay нет номера хода. Порядок относительно turn/plan/updated
            // задаёт только поток app-server, а право на запись даёт брокер.
            if mcp::is_todo(&params["item"])
                && params["item"]["environmentId"].is_null()
                && self
                    .effective
                    .as_ref()
                    .is_some_and(|e| params["threadId"] == e.thread_id)
                && self
                    .outbox
                    .active()
                    .is_some_and(|a| params["turnId"] == a.turn_id)
                && let Some(items) = self
                    .broker
                    .as_ref()
                    .and_then(|b| b.finish_todo(&params["item"]))
            {
                self.events
                    .push_back(AdapterEvent::TodoUpdated { lane: None, items });
            }
        }
        match self.translator.as_mut() {
            Some(translator) => translator.feed(method, params),
            None => Vec::new(),
        }
    }

    fn hold_tool(&mut self, item_id: String, event: AdapterEvent) {
        let AdapterEvent::BlockStarted { block_id, .. } = &event else {
            return;
        };
        let block_id = *block_id;
        // Без возможной пометки ждать нечего: тихая команда видна сразу.
        if self.cli_mark_for(&item_id).is_none() {
            self.events.push_back(event);
            return;
        }
        self.hold.hold(item_id, block_id, event);
    }

    /// Пометка по действующей политике, если по элементу не было запроса владельцу.
    fn cli_mark_for(&self, item_id: &str) -> Option<&'static str> {
        if self
            .translator
            .as_ref()
            .is_some_and(|translator| translator.approval_noted(item_id))
        {
            return None;
        }
        self.effective.as_ref().and_then(|effective| {
            requests::cli_policy_mark(&effective.approval_policy, &effective.sandbox)
        })
    }

    fn release_item(&mut self, item_id: &str, mark: Option<&'static str>) {
        self.hold.release(item_id, mark, &mut self.events);
    }

    fn apply_request_intake(&mut self, intake: Intake, id: &RpcId) {
        match intake {
            Intake::Open(event) => {
                let phase = match &event {
                    AdapterEvent::RequestOpened { kind, .. } if kind == "question" => {
                        Some(Phase::AwaitingAnswer)
                    }
                    AdapterEvent::RequestOpened { .. } => Some(Phase::AwaitingPermission),
                    _ => None,
                };
                self.events.push_back(event);
                if let Some(phase) = phase {
                    self.events.push_back(AdapterEvent::Phase {
                        phase,
                        tool_name: None,
                        summary: None,
                    });
                }
            }
            Intake::Reply(line) => self.pending_writes.push_back(line),
            Intake::Dropped { close, conflict } => {
                if conflict {
                    let wire_id = id.to_value();
                    self.pending_writes
                        .retain(|line| line.get("id") != Some(&wire_id));
                }
                if let Some(request_id) = close {
                    let dynamic = self.requests.retire_dynamic(&request_id);
                    if dynamic {
                        self.multiple_choice_proofs.remove(&request_id);
                    }
                    self.events.push_back(AdapterEvent::RequestClosed {
                        request_id,
                        reason: "rpc_id_collision".into(),
                    });
                    if dynamic {
                        self.publish_multiple_choice_exit_phase();
                    }
                }
            }
        }
        for diagnostic in self.requests.drain_diagnostics() {
            self.events.push_back(diagnostic);
        }
    }

    fn refuse_dynamic_call_intake(&mut self, id: &RpcId, params: &Value) {
        self.note_multiple_choice_refusal();
        let intake = self
            .requests
            .refuse_dynamic_call(id.clone(), "item/tool/call", params);
        self.apply_request_intake(intake, id);
    }

    fn multiple_choice_current_turn_key(&self, key: &DynamicCallKey) -> bool {
        self.effective
            .as_ref()
            .is_some_and(|effective| effective.thread_id == key.thread_id)
            && self
                .outbox
                .active()
                .is_some_and(|active| active.turn_id == key.turn_id)
    }

    fn consume_multiple_choice_call(&mut self, key: &DynamicCallKey) -> bool {
        if !self.multiple_choice_current_turn_key(key) {
            return false;
        }
        if self.multiple_choice_consumed.contains(key)
            || self.multiple_choice_consumed.len() >= MAX_DYNAMIC_CONSUMED
        {
            return false;
        }
        self.multiple_choice_consumed.insert(key.clone());
        true
    }

    fn dynamic_call_key_from_object(
        object: &serde_json::Map<String, Value>,
    ) -> Option<DynamicCallKey> {
        let thread_id = object.get("threadId").and_then(Value::as_str)?;
        let turn_id = object.get("turnId").and_then(Value::as_str)?;
        let call_id = object.get("callId").and_then(Value::as_str)?;
        if thread_id.is_empty()
            || turn_id.is_empty()
            || call_id.is_empty()
            || call_id.len() > 128
            || call_id.chars().any(char::is_control)
        {
            return None;
        }
        Some(DynamicCallKey {
            thread_id: thread_id.to_owned(),
            turn_id: turn_id.to_owned(),
            call_id: call_id.to_owned(),
        })
    }

    fn on_dynamic_tool_call(&mut self, id: RpcId, params: &Value) {
        let Some(object) = params.as_object() else {
            return self.refuse_dynamic_call_intake(&id, params);
        };
        const KEYS: [&str; 7] = [
            "arguments",
            "callId",
            "namespace",
            "supportedResultFormat",
            "threadId",
            "turnId",
            "tool",
        ];
        let key = Self::dynamic_call_key_from_object(object);
        let namespace_null = object.get("namespace").is_some_and(Value::is_null);
        let tool_ours =
            object.get("tool").and_then(Value::as_str) == Some(multiple_choice::TOOL_NAME);
        let arguments = object.get("arguments");
        let matched_live = key
            .as_ref()
            .is_some_and(|key| self.multiple_choice_live.contains_key(key));
        let shape_valid = object.len() == KEYS.len()
            && KEYS.iter().all(|name| object.contains_key(*name))
            && namespace_null
            && tool_ours
            && object.get("supportedResultFormat").and_then(Value::as_str)
                == Some("structuredContent")
            && key.is_some()
            && arguments.is_some_and(Value::is_object);
        if !shape_valid {
            // Малоформатный кадр с той же идентичностью уже начатого элемента
            // consumes его: исправленный повтор на другом RPC-id не воскресит пару.
            if matched_live && let Some(key) = key.as_ref() {
                self.multiple_choice_live.remove(key);
                self.consume_multiple_choice_call(key);
            }
            return self.refuse_dynamic_call_intake(&id, params);
        }
        let Some(key) = key else {
            return self.refuse_dynamic_call_intake(&id, params);
        };
        let Some(arguments) = arguments else {
            return self.refuse_dynamic_call_intake(&id, params);
        };
        if !self.multiple_choice_open_eligible(&key.thread_id, &key.turn_id) {
            self.multiple_choice_live.remove(&key);
            self.consume_multiple_choice_call(&key);
            return self.refuse_dynamic_call_intake(&id, params);
        }
        if self.multiple_choice_consumed.contains(&key)
            || self.multiple_choice_consumed.len() >= MAX_DYNAMIC_CONSUMED
        {
            return self.refuse_dynamic_call_intake(&id, params);
        }
        let matches_live = self
            .multiple_choice_live
            .get(&key)
            .is_some_and(|live| live == arguments);
        if !matches_live {
            self.multiple_choice_live.remove(&key);
            self.consume_multiple_choice_call(&key);
            return self.refuse_dynamic_call_intake(&id, params);
        }
        let Ok(question) = MultipleChoiceQuestion::parse_arguments(arguments) else {
            self.multiple_choice_live.remove(&key);
            self.consume_multiple_choice_call(&key);
            return self.refuse_dynamic_call_intake(&id, params);
        };
        self.multiple_choice_live.remove(&key);
        if !self.consume_multiple_choice_call(&key) {
            return self.refuse_dynamic_call_intake(&id, params);
        }
        if self.requests.has_dynamic_pending() {
            return self.refuse_dynamic_call_intake(&id, params);
        }
        let command_id = self
            .multiple_choice_confirmed_turn
            .as_ref()
            .map(|turn| turn.command_id)
            .unwrap_or_default();
        let card_id = format!("dyn-{}", Uuid::now_v7());
        let intake = self.requests.open_dynamic(
            id.clone(),
            "item/tool/call",
            params,
            card_id,
            question,
            key.call_id.clone(),
            key.thread_id.clone(),
            key.turn_id.clone(),
            command_id,
            arguments.clone(),
        );
        self.apply_request_intake(intake, &id);
    }

    fn handle_multiple_choice_notification(&mut self, method: &str, params: &Value) -> bool {
        if method != "item/started" && method != "item/completed" {
            return false;
        }
        let Some(item) = params.get("item") else {
            return false;
        };
        if item.get("type").and_then(Value::as_str) != Some("dynamicToolCall") {
            return false;
        }
        // Любой dynamicToolCall — динамический кадр: в общую карточку инструмента
        // и общие карты элементов он не попадает даже при чужом имени/области.
        if method == "item/started" {
            self.note_dynamic_item_started(params, item);
        } else {
            self.note_dynamic_item_completed(params, item);
        }
        true
    }

    fn dynamic_call_key_from_item(params: &Value, item: &Value) -> Option<DynamicCallKey> {
        let thread_id = params.get("threadId").and_then(Value::as_str)?;
        let turn_id = params.get("turnId").and_then(Value::as_str)?;
        let call_id = item.get("id").and_then(Value::as_str)?;
        if thread_id.is_empty()
            || turn_id.is_empty()
            || call_id.is_empty()
            || call_id.len() > 128
            || call_id.chars().any(char::is_control)
        {
            return None;
        }
        Some(DynamicCallKey {
            thread_id: thread_id.to_owned(),
            turn_id: turn_id.to_owned(),
            call_id: call_id.to_owned(),
        })
    }

    fn note_dynamic_item_started(&mut self, params: &Value, item: &Value) {
        let Some(key) = Self::dynamic_call_key_from_item(params, item) else {
            return;
        };
        let ours = item.get("tool").and_then(Value::as_str) == Some(multiple_choice::TOOL_NAME);
        let arguments = item.get("arguments").filter(|value| value.is_object());
        let encoded_len = arguments
            .and_then(|value| serde_json::to_vec(value).ok())
            .map(|bytes| bytes.len());
        let shape_valid = item.get("type").and_then(Value::as_str) == Some("dynamicToolCall")
            && item.get("namespace").is_some_and(Value::is_null)
            && ours
            && item.get("status").and_then(Value::as_str) == Some("inProgress")
            && arguments.is_some()
            && encoded_len.is_some_and(|len| len <= multiple_choice::MAX_SERIALIZED_BYTES);
        if let Some(request_id) =
            self.requests
                .dynamic_request_id_for_item(&key.thread_id, &key.turn_id, &key.call_id)
        {
            let Some(expectation) = self.requests.dynamic_expectation(&request_id) else {
                return;
            };
            if shape_valid && arguments == Some(&expectation.arguments) {
                // Точный повтор уже открытого старта безвреден.
                return;
            }
            self.multiple_choice_live.remove(&key);
            self.consume_multiple_choice_call(&key);
            if expectation.selected.is_none() {
                if let Some(line) = self.requests.refuse(&request_id) {
                    self.pending_writes.push_back(line);
                }
                self.multiple_choice_proofs.remove(&request_id);
                self.events.push_back(AdapterEvent::RequestClosed {
                    request_id,
                    reason: "dynamic_start_conflict".into(),
                });
                self.publish_multiple_choice_exit_phase();
            } else {
                // Ответ уже записан: ожидание завершения больше не может стать
                // доказательством, а поздний completion не должен его переписать.
                self.requests.retire_dynamic(&request_id);
                self.multiple_choice_proofs.remove(&request_id);
            }
            return;
        }
        if self.multiple_choice_live.contains_key(&key) {
            // Повтор того же старта не заменяет сохранённые аргументы; иной или
            // малоформатный кадр с той же идентичностью закрывает пару.
            if !(shape_valid && arguments == self.multiple_choice_live.get(&key)) {
                self.multiple_choice_live.remove(&key);
                self.consume_multiple_choice_call(&key);
            }
            return;
        }
        if !shape_valid {
            if ours {
                self.consume_multiple_choice_call(&key);
            }
            return;
        }
        let Some(arguments) = arguments else {
            return;
        };
        if !self.multiple_choice_open_eligible(&key.thread_id, &key.turn_id) {
            if ours {
                self.consume_multiple_choice_call(&key);
            }
            return;
        }
        if self.multiple_choice_consumed.contains(&key)
            || self.multiple_choice_consumed.len() >= MAX_DYNAMIC_CONSUMED
            || self.multiple_choice_live.len() >= MAX_DYNAMIC_LIVE
        {
            return;
        }
        self.multiple_choice_live.insert(key, arguments.clone());
    }

    fn note_dynamic_item_completed(&mut self, params: &Value, item: &Value) {
        let Some(key) = Self::dynamic_call_key_from_item(params, item) else {
            return;
        };
        let ours = item.get("tool").and_then(Value::as_str) == Some(multiple_choice::TOOL_NAME);
        let exact_identity = item.get("type").and_then(Value::as_str) == Some("dynamicToolCall")
            && item.get("namespace").is_some_and(Value::is_null)
            && ours;
        if let Some(request_id) =
            self.requests
                .dynamic_request_id_for_item(&key.thread_id, &key.turn_id, &key.call_id)
        {
            let Some(expectation) = self.requests.dynamic_expectation(&request_id) else {
                return;
            };
            self.multiple_choice_live.remove(&key);
            self.consume_multiple_choice_call(&key);
            let Some(selected) = expectation.selected.as_ref() else {
                // До ответа владельца любой терминальный кадр этой пары, включая
                // малоформатный, закрывает ожидание без ложной фазы ожидания.
                if self.requests.retire_dynamic(&request_id) {
                    self.events.push_back(AdapterEvent::RequestClosed {
                        request_id,
                        reason: "cli_cancelled".into(),
                    });
                    self.publish_multiple_choice_exit_phase();
                }
                return;
            };
            let confirmed = exact_identity
                && item.get("arguments") == Some(&expectation.arguments)
                && item.get("status").and_then(Value::as_str) == Some("completed")
                && item.get("success").and_then(Value::as_bool) == Some(true)
                && completion_matches_content_items(item, selected);
            self.multiple_choice_proofs
                .insert(request_id, Some(confirmed));
            return;
        }
        if self.multiple_choice_live.contains_key(&key) {
            // Терминал или малоформатный кадр с точной идентичностью живого старта
            // закрывает пару и запоминает её: чужие thread/turn/call её не трогают.
            self.multiple_choice_live.remove(&key);
            self.consume_multiple_choice_call(&key);
            return;
        }
        if exact_identity || ours {
            // Терминал до RPC тоже оставляет надгробие: повтор старта и вызова
            // на той же идентичности карточку не воскресит.
            self.consume_multiple_choice_call(&key);
        }
    }

    fn on_server_request(&mut self, id: RpcId, method: &str, params: &Value) {
        if method == "item/tool/call" {
            self.on_dynamic_tool_call(id, params);
            return;
        }
        // Занятый RPC id: общая обработка чужого элемента не делается — решает
        // `Requests`, который коллизию отбросит без карточки и ответа.
        let blocked = self.requests.collides(&id, method, params);
        let wire_id = id.to_value();
        // Запрос разрешения по элементу: решает владелец, пометки CLI не будет.
        if !blocked
            && method.ends_with("/requestApproval")
            && let Some(item_id) = params.get("itemId").and_then(Value::as_str)
        {
            if let Some(translator) = self.translator.as_mut() {
                translator.note_approval(item_id);
            }
            self.release_item(item_id, None);
        }
        let main = params.get("threadId").and_then(Value::as_str)
            == self
                .effective
                .as_ref()
                .map(|effective| effective.thread_id.as_str());
        let ctx = requests::RouteCtx {
            agent: if main { "orchestrator" } else { "subagent" },
            item: params
                .get("itemId")
                .and_then(Value::as_str)
                .and_then(|item| self.started_items.get(item))
                .map(|item| item as &Value),
        };
        match self.requests.on_server_request(id, method, params, &ctx) {
            // Вне хода супервизор карточку не откроет, а фаза ожидания держала бы
            // очередь хаба: сервер сразу получает отказ.
            Intake::Open(AdapterEvent::RequestOpened { request_id, .. })
                if !self.turn_running() =>
            {
                self.pending_writes
                    .extend(self.requests.refuse(&request_id));
                self.diagnostic("request_outside_turn", false);
            }
            Intake::Open(event) => {
                let phase = match &event {
                    AdapterEvent::RequestOpened { kind, .. } if kind == "question" => {
                        Some(Phase::AwaitingAnswer)
                    }
                    AdapterEvent::RequestOpened { .. } => Some(Phase::AwaitingPermission),
                    _ => None,
                };
                self.events.push_back(event);
                if let Some(phase) = phase {
                    self.events.push_back(AdapterEvent::Phase {
                        phase,
                        tool_name: None,
                        summary: None,
                    });
                }
            }
            Intake::Reply(line) => self.pending_writes.push_back(line),
            Intake::Dropped { close, conflict } => {
                if conflict {
                    // Ещё не записанные ответы на неоднозначный id на провод не уходят.
                    self.pending_writes
                        .retain(|line| line.get("id") != Some(&wire_id));
                }
                if let Some(request_id) = close {
                    let dynamic = self.requests.retire_dynamic(&request_id);
                    if dynamic {
                        self.multiple_choice_proofs.remove(&request_id);
                    }
                    self.events.push_back(AdapterEvent::RequestClosed {
                        request_id,
                        reason: "rpc_id_collision".into(),
                    });
                    if dynamic {
                        self.publish_multiple_choice_exit_phase();
                    }
                }
            }
        }
        for diagnostic in self.requests.drain_diagnostics() {
            self.events.push_back(diagnostic);
        }
    }

    fn on_translated(&mut self, translated: Translated) {
        match translated {
            Translated::TurnCompleted {
                turn_id,
                status,
                error,
            } => self.on_turn_completed(turn_id, status, error),
            Translated::UntrackedTurnEnded => {
                if !self.turn_running() {
                    self.events.push_back(AdapterEvent::Phase {
                        phase: Phase::AwaitingInput,
                        tool_name: None,
                        summary: None,
                    });
                }
                // Ход сжатия кончился: без завершения элемента сжатие не удалось.
                if self.compact_pending.take().is_some() {
                    let ok = self.compact_done.take().unwrap_or(false);
                    self.compact_turn = false;
                    self.compact_manual = false;
                    self.events.push_back(AdapterEvent::Compacted { ok });
                }
            }
            Translated::RateLimits(snapshot) => {
                for fact in self.limits.on_snapshot(&snapshot) {
                    self.events.push_back(AdapterEvent::Limit(fact));
                }
            }
            Translated::ServerRequestResolved { request_id } => {
                match self.requests.on_resolved(&request_id) {
                    Some(Resolved::Ours { request_id })
                        if self.decision_wait.as_deref() == Some(request_id.as_str()) =>
                    {
                        self.resolved.push_back(Resolved::Ours { request_id })
                    }
                    Some(Resolved::Ours { .. }) => {}
                    Some(Resolved::Cleared { request_id }) if self.outbox.active().is_some() => {
                        self.events.push_back(AdapterEvent::RequestClosed {
                            request_id,
                            reason: "cli_cancelled".into(),
                        });
                    }
                    // Конфликт на id: resolved не доказывает наше решение, ожидание
                    // в `deliver_decision` честно выйдет в неопределённый исход.
                    Some(Resolved::Ambiguous { .. }) => {}
                    Some(Resolved::Cleared { .. }) | None => {}
                }
            }
            Translated::ItemCompleted {
                item_id, status, ..
            } => {
                let mark = self.cli_mark_for(&item_id);
                self.completed_status.insert(item_id.clone(), status);
                self.release_item(&item_id, mark);
            }
            Translated::Goal { goal } => self.events.push_back(AdapterEvent::Goal { goal }),
            Translated::SettingsUpdated(settings) => {
                self.invalidate_catalog(SessionCatalogStatus::Busy);
                // Настройки могли сменить каталог треда: сырая строка устарела.
                self.catalog_cwd = None;
                self.catalog_trusted_cwd = None;
                if let Some(effective) = self.effective.as_mut() {
                    if let Some(policy) = settings.get("approvalPolicy") {
                        effective.approval_policy = policy.clone();
                    }
                    // ThreadSettings называет песочницу sandboxPolicy (ev/question.jsonl).
                    if let Some(sandbox) = settings
                        .get("sandboxPolicy")
                        .or_else(|| settings.get("sandbox"))
                    {
                        effective.sandbox = sandbox.clone();
                    }
                    if let Some(model) = settings.get("model").and_then(Value::as_str) {
                        effective.model = model.to_owned();
                    }
                }
            }
            Translated::UserMessage {
                thread_id,
                turn_id,
                client_id,
            } => {
                let command = client_id.and_then(|id| Uuid::parse_str(&id).ok());
                let main = self
                    .effective
                    .as_ref()
                    .is_some_and(|effective| effective.thread_id == thread_id);
                let was_proof = main && command.is_some() && self.proof_for == command;
                if was_proof {
                    self.proof_for = None;
                    self.proof_seen = true;
                }
                let late_echo = !was_proof
                    && main
                    && command.is_some_and(|command| self.unconfirmed.remove(&command));
                // Свежий корень мог стартовать без рулона, а к первому main-эху
                // CLI уже создал файл: попытка регистрации не даёт прав на ход
                // без отдельного direct-подтверждения, только завершает маркер.
                if main && command.is_some() {
                    self.ensure_fresh_multiple_choice_registration();
                }
                if late_echo && let Some(command_id) = command {
                    // Позднее эхо доказало приём: блок инструкций доехал.
                    self.settle_pending_instructions(command_id);
                    self.events
                        .push_back(AdapterEvent::InputAccepted { command_id });
                }
                if main
                    && let Some(command_id) = command
                    && (was_proof
                        || late_echo
                        || self
                            .multiple_choice_pending_turn
                            .as_ref()
                            .is_some_and(|pending| pending.command_id == command_id)
                        || self
                            .multiple_choice_confirmed_turn
                            .as_ref()
                            .is_some_and(|turn| turn.command_id == command_id))
                {
                    self.proof_echo = Some((command_id, turn_id.clone()));
                    if let Some(pending) = self.multiple_choice_pending_turn.take()
                        && pending.command_id == command_id
                        && pending.turn_id == turn_id
                        && self.outbox.active().is_some_and(|active| {
                            active.turn_id == turn_id && active.command_id == command_id
                        })
                    {
                        self.multiple_choice_confirm_turn(&turn_id, command_id);
                    }
                }
            }
            Translated::TurnStarted { turn_id } => {
                // Малоформатное главное уведомление без id не должно трогать живой ход.
                if turn_id.trim().is_empty() {
                    return;
                }
                let active_conflict = self
                    .outbox
                    .active()
                    .filter(|active| active.turn_id != turn_id)
                    .cloned();
                if let Some(active) = active_conflict {
                    if self.outbox.announced_or_known(&turn_id) {
                        // Поздний повтор уже известного/завершённого хода не
                        // опровергает живой B и не трогает его ожидание.
                        self.outbox.seal_announced(&turn_id);
                        return;
                    }
                    self.multiple_choice_direct_input = None;
                    self.outbox.on_turn_started(&turn_id);
                    self.outbox.seal_announced(&turn_id);
                    if self.pending_turn.is_some() {
                        self.abandon_multiple_choice_turn_state();
                        self.proof_echo = None;
                        self.contradicted_turn = Some(active.turn_id);
                    } else {
                        self.abort_contradicted_turn();
                    }
                    return;
                }
                // Ход, начатый при открытой команде сжатия, — ход самого сжатия.
                let compaction = self.compact_pending.is_some() && !self.turn_running();
                self.multiple_choice_direct_input = None;
                if compaction {
                    self.compact_turn = true;
                }
                let reused = self.outbox.announced_or_known(&turn_id);
                self.outbox.on_turn_started(&turn_id);
                // Ответ turn/start ещё не разобран, а элементы хода уже идут.
                if self.outbox.active().is_none()
                    && let Some(command_id) = self.pending_turn.as_ref().map(|t| t.command_id)
                {
                    if reused {
                        self.diagnostic("turn_merged", true);
                        self.outbox.seal_announced(&turn_id);
                        self.contradicted_pending_command = Some(command_id);
                    } else {
                        self.outbox.adopt(&turn_id, command_id);
                        self.begin_turn(&turn_id, command_id);
                    }
                } else if compaction {
                    // Ход сжатия последней команде не приписывается: он должен кончиться
                    // как неотслеживаемый, только там закрывается команда сжатия.
                    // Приписанный ход держал бы её и ввод владельца до срока сжатия.
                    self.outbox.seal_announced(&turn_id);
                } else if self.outbox.active().is_none() && self.pending_turn.is_none() && !reused {
                    // Ход начат самим app-server: цель продолжает работать без нашего
                    // turn/start. Приписываем его последней команде владельца и открываем
                    // как обычный приписанный ход — так блоки, фазы и RunFinished не
                    // теряются, а сессия показывает работу до конца хода.
                    if let Some(command_id) = self.last_command {
                        self.events.push_back(AdapterEvent::RunAdopted {
                            input_command_id: command_id,
                        });
                        self.outbox.attach(&turn_id, command_id);
                        self.begin_turn(&turn_id, command_id);
                    } else {
                        self.outbox.seal_announced(&turn_id);
                        self.diagnostic("autonomous_run_unattributed", false);
                    }
                } else if reused && self.outbox.active().is_none() {
                    self.outbox.seal_announced(&turn_id);
                }
            }
            Translated::Event(event) => self.on_block_event(event),
            Translated::Ignored => {}
        }
    }

    // Начало результата у отложенного вызова — команда уже выполняется без
    // запроса: вызов отпускается с пометкой, и вывод идёт вживую. Прочие события
    // отложенного блока ждут вместе с ним.
    fn on_block_event(&mut self, event: AdapterEvent) {
        // Кнопочное сжатие Codex идёт методом `thread/compact/start`: кадры триггера не
        // несут, ручным эпизод помечает флаг запроса. Итог закрывает и команду хаба.
        let mut complete_compact: Option<bool> = None;
        let event = match event {
            AdapterEvent::CompactionStarted { manual: false } if self.compact_manual => {
                AdapterEvent::CompactionStarted { manual: true }
            }
            AdapterEvent::CompactionFinished {
                manual: false,
                ok,
                pre_tokens,
                post_tokens,
            } if self.compact_manual => {
                self.compact_manual = false;
                complete_compact = self.compact_item_done(ok);
                AdapterEvent::CompactionFinished {
                    manual: true,
                    ok,
                    pre_tokens,
                    post_tokens,
                }
            }
            AdapterEvent::CompactionFinished { ok, .. } => {
                self.compact_manual = false;
                complete_compact = self.compact_item_done(ok);
                event
            }
            _ => event,
        };
        if let AdapterEvent::BlockStarted {
            kind: BlockKind::ToolResult,
            parent: Some(parent),
            ..
        } = &event
            && let Some(item_id) = self.hold.item_of_block(*parent).map(str::to_owned)
        {
            let mark = self.cli_mark_for(&item_id);
            self.release_item(&item_id, mark);
        }
        if let Some(event) = self.hold.capture(event) {
            self.events.push_back(event);
        }
        if let Some(ok) = complete_compact {
            self.events.push_back(AdapterEvent::Compacted { ok });
        }
    }

    fn on_turn_completed(
        &mut self,
        turn_id: String,
        status: TurnStatus,
        error: Option<TurnErrorInfo>,
    ) {
        let command = self
            .outbox
            .active()
            .filter(|active| active.turn_id == turn_id)
            .map(|active| active.command_id);
        self.clear_multiple_choice_turn();
        self.proof_echo = None;
        let was_active = self.outbox.on_turn_completed(&turn_id);
        if was_active && let Some(broker) = &self.broker {
            broker.end_todo_turn();
        }
        if let Some(command) = command {
            self.unconfirmed.remove(&command);
        }
        // Отложенные вызовы уходят без пометки: ход кончился без их завершения.
        self.hold.release_all(&mut self.events);
        // turn_items живут до следующего хода: при прерывании конец хода приходит
        // раньше списка терминалов (ev/interrupt_cleanup.jsonl:34-37).
        self.completed_status.clear();
        if command.is_some() {
            // Граница реального главного хода: если рулон уже появился, свежий
            // корень получает свой маркер независимо от прямого ввода.
            self.ensure_fresh_multiple_choice_registration();
        }
        if !was_active {
            return;
        }
        self.pending_writes.extend(self.requests.refuse_subagents());
        let mut finish = Vec::new();
        if let Some(translator) = self.translator.as_mut() {
            if let Some(error) = error.as_ref() {
                translator.note_error_category(error.code(), error.http_status);
            }
            finish.push(translator.finish_turn(match status {
                TurnStatus::Completed if error.is_none() => RunEnd::Completed,
                TurnStatus::Interrupted => RunEnd::Interrupted,
                _ => RunEnd::Failed,
            }));
        }
        finish.push(AdapterEvent::Phase {
            phase: Phase::AwaitingInput,
            tool_name: None,
            summary: None,
        });
        match (status, error) {
            (TurnStatus::Interrupted, _) => {}
            (_, None) => {}
            (_, Some(error)) => {
                if let Some(ctx) = self.on_turn_error(error, command) {
                    self.start_fresh_read(ctx, finish);
                    return;
                }
            }
        }
        self.events.extend(finish);
    }

    // `Some` — нужен свежий снимок лимитов до конца хода.
    fn on_turn_error(
        &mut self,
        error: TurnErrorInfo,
        command: Option<Uuid>,
    ) -> Option<CrunchContext> {
        let diagnosis =
            canterlot_proto::codex_failure::Diagnosis::new(error.code(), error.http_status)?;
        self.error_block(diagnosis, command);
        match diagnosis.code {
            "unauthorized" => self.diagnostic("auth_required", false),
            "usageLimitExceeded" | "rateLimitExceeded" => {
                match self.limits.on_turn_failed(
                    &limits::TurnErrorInfo {
                        codex_error_info: Some(error.kind),
                    },
                    limits::now_ms(),
                ) {
                    ReachedDecision::Reached(fact) => {
                        self.events.push_back(AdapterEvent::Limit(fact))
                    }
                    ReachedDecision::NeedFreshRead(ctx) => return Some(ctx),
                    ReachedDecision::NotALimit => {}
                }
            }
            _ => {}
        }
        None
    }

    // Свежие окна без запроса к модели: короткий probe account/rateLimits/read
    // отдельной задачей; конец хода (`finish`) ждёт его завершения.
    fn start_fresh_read(&mut self, ctx: CrunchContext, finish: Vec<AdapterEvent>) {
        let executable = self.cfg.executable.clone();
        let task = tokio::spawn(async move {
            probe::probe(
                &executable,
                "account/rateLimits/read",
                json!({}),
                CRUNCH_PROBE,
            )
            .await
        });
        self.crunch = Some(PendingCrunch { ctx, task, finish });
    }

    fn finish_crunch(&mut self, result: CrunchResult) {
        let Some(pending) = self.crunch.take() else {
            return;
        };
        let facts = match result {
            Ok(Ok(response)) => self
                .limits
                .on_fresh_read(&response, pending.ctx, limits::now_ms()),
            _ => self.limits.on_read_failed(pending.ctx, limits::now_ms()),
        };
        self.events
            .extend(facts.into_iter().map(AdapterEvent::Limit));
        self.events.extend(pending.finish);
    }

    fn on_broker(&mut self, event: BrokerEvent) {
        if let BrokerEvent::AgentTool {
            call_id,
            tool,
            arguments,
            ..
        } = event
        {
            // Вызов пресетов уходит в хаб; итог вернётся через agent_call_result.
            self.events.push_back(AdapterEvent::AgentCall {
                call_id,
                tool: tool.to_owned(),
                arguments,
            });
            return;
        }
        if let BrokerEvent::ShareFile { call_id, arguments } = event {
            self.events
                .push_back(AdapterEvent::ShareFile { call_id, arguments });
            return;
        }
        let BrokerEvent::LimitsQuery { call_id } = event else {
            return;
        };
        let snapshot = self.limits.snapshot();
        let current = [
            (crate::adapter::LimitWindow::FiveHour, snapshot.five_hour),
            (crate::adapter::LimitWindow::Weekly, snapshot.weekly),
        ]
        .into_iter()
        .filter_map(|(window, observation)| {
            observation.map(
                |(used, reset)| canterlot_proto::worker::v1::LimitObservation {
                    window: window.into(),
                    used_permille: used.into(),
                    resets_at_ms: reset.unwrap_or_default(),
                    ..Default::default()
                },
            )
        })
        .collect();
        let text = crate::adapter::canterlot_mcp::mcp::limits_tool_text(
            &canterlot_proto::worker::v1::LimitsSnapshot {
                provider: "codex".into(),
                current,
                ..Default::default()
            },
            "codex",
            chrono::Utc::now(),
        );
        self.limits_calls.insert(call_id, text);
        self.events.push_back(AdapterEvent::Limits { call_id });
    }

    // --- RPC поверх насоса ----------------------------------------------------

    async fn write_request(&mut self, message: Value) -> bool {
        let Some(proc) = self.proc.as_mut() else {
            return false;
        };
        match timeout(self.deadline, proc.write_message(&message)).await {
            Ok(written) => written.is_ok(),
            // Сервер не читает stdin, а цикл супервизора ждёт эту запись: сервер
            // снимается, и исполнение получает ProcessExited.
            Err(_) => {
                signal_group(proc.pid, rustix::process::Signal::KILL);
                false
            }
        }
    }

    async fn wait_response(&mut self, id: i64, until: Instant) -> Option<RpcResult> {
        loop {
            if let Some(result) = self.responses.remove(&id) {
                return Some(result);
            }
            if self.eof || self.exited {
                return None;
            }
            if timeout_at(until, self.flush_writes()).await.is_err()
                || timeout_at(until, self.pump_once()).await.is_err()
            {
                // Опоздавший ответ turn/start ещё нужен settle_late_turn.
                if self
                    .pending_turn
                    .as_ref()
                    .is_none_or(|turn| turn.rpc_id != id)
                {
                    self.rpc.forget(id);
                }
                return self.responses.remove(&id);
            }
        }
    }

    /// `initialize` ждёт дольше обычного шага, пока app-server переносит состояние
    /// в sqlite: в это время он не читает запросы, а убитый перенос оставляет
    /// в базе статус `running`, после которого Codex больше не запускается.
    async fn wait_initialize(&mut self, id: i64) -> Option<RpcResult> {
        let mut until = Instant::now() + self.handshake_step;
        let mut waiting_backfill = false;
        loop {
            if let Some(result) = self.responses.remove(&id) {
                return Some(result);
            }
            if self.eof || self.exited {
                return None;
            }
            if !waiting_backfill && self.stderr_text().contains(BACKFILL_REPORT) {
                waiting_backfill = true;
                until = Instant::now() + self.backfill_timeout;
                self.diagnostic("codex_state_backfill", false);
            }
            if timeout_at(until, self.flush_writes()).await.is_err()
                || timeout_at(until, self.pump_once()).await.is_err()
            {
                self.rpc.forget(id);
                return self.responses.remove(&id);
            }
        }
    }

    fn stderr_text(&self) -> String {
        self.proc
            .as_ref()
            .map(|proc| String::from_utf8_lossy(&proc.stderr_tail()).into_owned())
            .unwrap_or_default()
    }

    /// Отказ рукопожатия: отдельно узнаём застрявший перенос sqlite, чтобы владелец
    /// получил причину и действие, а не общее `app_server_failed`.
    async fn start_failure(&mut self, fallback: &'static str) -> AdapterError {
        let mut tail = self.stderr_text();
        // Читатель stderr — отдельная задача: после выхода процесса даём ей дочитать.
        for _ in 0..50 {
            if tail.contains(BACKFILL_STUCK) || !(self.eof || self.exited) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            tail = self.stderr_text();
        }
        if tail.contains(BACKFILL_STUCK) {
            AdapterError::StartFailed("codex_state_backfill_stuck")
        } else {
            AdapterError::StartFailed(fallback)
        }
    }

    // Строка уходит в буфер процесса синхронно, до первой точки ожидания:
    // отмена посреди записи её не теряет и не рвёт (дописывается следующим вызовом).
    async fn flush_writes(&mut self) {
        // Фаза первая: прежний вывод процесса и ответы на запросы сервера.
        // Ошибка здесь — немедленный выход: каталог в этом сбросе не трогаем.
        {
            let Some(proc) = self.proc.as_mut() else {
                return;
            };
            if proc.flush_out().await.is_err() {
                return;
            }
            while let Some(line) = self.pending_writes.pop_front() {
                if proc.write_message(&line).await.is_err() {
                    return;
                }
            }
        }
        // Фаза вторая: перепроверка после ВСЕХ ожиданий первой фазы —
        // ручка могла быть брошена, срок пройти, ход начаться за это время.
        if self.catalog_outbound.is_none() || self.proc.is_none() {
            return;
        }
        if !self.revalidate_catalog_outbound() {
            return;
        }
        // Фаза третья: слот забирается один раз, и_owned строка уходит
        // писателю без единого ожидания между забором и вызовом записи:
        // запись буферизует строку до своего первого ожидания, поэтому
        // отмена будущего после вызова дубля не даст, а слот уже пуст.
        let Some(proc) = self.proc.as_mut() else {
            return;
        };
        let failed = take_and_write(
            &mut self.catalog_outbound,
            proc,
            async move |proc: &mut AppServerProcess, line: Value| proc.write_message(&line).await,
        )
        .await
        .is_err();
        if failed {
            // Не повторяем: строка могла быть предзаписана в очередь процесса.
            self.fail_catalog_write();
        }
    }

    async fn rpc_round(
        &mut self,
        method: &'static str,
        params: Value,
        per_step: Duration,
    ) -> Option<RpcResult> {
        let (id, message) = self.rpc.request(method, params);
        if !self.write_request(message).await {
            return None;
        }
        self.wait_response(id, Instant::now() + per_step).await
    }

    // --- handshake ------------------------------------------------------------

    /// Базовое рукопожатие: initialize, account/read, config/read. Дом и модели — отдельно.
    async fn handshake_base(&mut self) -> Result<(), AdapterError> {
        self.multiple_choice_live_version_verified = false;
        let resolved_home =
            CodexHome::resolve(&self.cfg, &self.exec_dir, &owner_env(&self.cfg)).ok();
        self.seen = resolved_home
            .as_ref()
            .and_then(|home| SeenStore::beside_home(&home.path));
        self.multiple_choice_store = resolved_home
            .as_ref()
            .and_then(|home| RegistrationStore::beside_home(&home.path));
        self.multiple_choice_store_root = resolved_home
            .as_ref()
            .map(|home| home.owner_home.join("sessions"));
        let worker_version = env!("CARGO_PKG_VERSION");
        let (id, message) = self
            .rpc
            .request("initialize", thread::initialize_params(worker_version));
        if !self.write_request(message).await {
            return Err(self.start_failure("app_server_failed").await);
        }
        let Some(initialized) = self.wait_initialize(id).await else {
            return Err(self.start_failure("app_server_failed").await);
        };
        self.multiple_choice_live_version_verified =
            initialized.as_ref().ok().is_some_and(|result| {
                self.catalog_probe_version.as_deref().is_some_and(|label| {
                    version::supports_session_features(label)
                        && multiple_choice::initialize_reports_exact_version(result, label)
                })
            });
        if !self
            .write_request(RpcClient::notification("initialized", json!({})))
            .await
        {
            return Err(self.start_failure("app_server_failed").await);
        }
        let account = self
            .rpc_round(
                "account/read",
                thread::account_read_params(),
                self.handshake_step,
            )
            .await
            .ok_or(AdapterError::StartFailed("app_server_failed"))?
            .map_err(|_| AdapterError::StartFailed("app_server_failed"))?;
        thread::check_account(&account).map_err(|_| AdapterError::StartFailed("auth_required"))?;
        let config = self
            .rpc_round(
                "config/read",
                thread::config_read_params(&self.workdir),
                self.handshake_step,
            )
            .await
            .ok_or(AdapterError::StartFailed("app_server_failed"))?
            .map_err(|_| AdapterError::StartFailed("app_server_failed"))?;
        if self.isolate_mcp && !mcp::isolated_config(&config, &self.delegate_mcp_kept) {
            return Err(AdapterError::StartFailed("mcp_isolation_failed"));
        }
        self.owner.reread(&config);
        Ok(())
    }

    /// Все страницы model/list на соединении сессии.
    async fn list_models(&mut self) -> Result<Vec<ModelEntry>, AdapterError> {
        let mut models = Vec::new();
        let mut cursor = None;
        for _ in 0..input::MODEL_LIST_MAX_PAGES {
            let page = self
                .rpc_round(
                    "model/list",
                    input::model_list_params(cursor.as_deref()),
                    self.handshake_step,
                )
                .await
                .ok_or(AdapterError::StartFailed("model_list_failed"))?
                .map_err(|_| AdapterError::StartFailed("model_list_failed"))?;
            models.extend(model_entries(&page));
            cursor = input::next_cursor(&page);
            if cursor.is_none() {
                break;
            }
        }
        Ok(models)
    }

    async fn handshake(&mut self, spec: &StartSpec) -> Result<Started, AdapterError> {
        self.workdir = spec.workdir.clone();
        self.handshake_base().await?;
        self.models = self.list_models().await?;
        self.workdir = spec.workdir.clone();
        self.instructions = spec.instructions.clone();
        // Эфемерный только боковой чат: нативная ветка живёт своим тредом и переживает
        // перезапуск.
        self.ephemeral_thread = spec.fork.as_ref().is_some_and(|fork| !fork.is_branch());
        let fresh_multiple_choice = self.multiple_choice_root_allowed
            && !self.isolate_mcp
            && !self.ephemeral_thread
            && spec.fork.is_none()
            && spec.native_conversation_id.is_none()
            && spec.generation == 1
            && self.multiple_choice_version_verified
            && self.multiple_choice_live_version_verified
            && self.multiple_choice_store.is_some()
            && self.multiple_choice_store_root.is_some();
        self.multiple_choice_registration = None;
        self.multiple_choice_fresh_pending = false;
        self.dil_hint = crate::adapter::dil_guidance::eligible(spec);
        self.inline_revision = crate::adapter::inline_next_guidance::revision(spec);
        let (instructions, composed_inline) = thread::compose_developer_instructions_and_revision(
            &spec.instructions,
            &self.owner,
            self.server_instructions(),
            thread::ChangeNote::None,
            self.dil_hint,
            self.inline_revision,
        );
        // Возобновление и форк не подтверждают подсказку: не кладём её и в
        // developerInstructions, даже если версия CLI поле на этом пути игнорирует.
        let (without_inline, _) = thread::compose_developer_instructions_and_revision(
            &spec.instructions,
            &self.owner,
            self.server_instructions(),
            thread::ChangeNote::None,
            self.dil_hint,
            0,
        );
        let model = (!spec.model.is_empty()).then(|| spec.model.clone());
        // Боковой чат: эфемерный форк умирает вместе с процессом сервера, поэтому
        // каждый старт форкает заново от родителя и докладывает свежий форк —
        // мёртвый эфемерный id никогда не resume'ится. Родительский тред этим
        // вызовом не трогается: вопросы и ответы бокового чата его не видят.
        let (effective, fresh_fork) = if let Some(fork) = spec.fork.as_ref() {
            if fork.is_branch() {
                // Нативная ветка: постоянный форк с разрезом перед ходом N. Права,
                // песочница, модель и каталог ветки задаются явно — режим владельца
                // тоже называется значениями, иначе форк унаследовал бы политику источника.
                let (approval, sandbox) = thread::fork_policy(self.mode, &self.owner);
                let result = self
                    .rpc_round(
                        "thread/fork",
                        thread::thread_fork_at_params(
                            &approval,
                            &sandbox,
                            &fork.parent_native_id,
                            fork.cut.as_deref().unwrap_or_default(),
                            model.as_deref(),
                            &spec.workdir,
                            &without_inline,
                        ),
                        self.handshake_step,
                    )
                    .await
                    .ok_or(AdapterError::StartFailed("app_server_failed"))?
                    .map_err(|_| AdapterError::ForkFailed)?;
                let effective =
                    thread::parse_thread_result(&result).map_err(|_| AdapterError::ForkFailed)?;
                if !thread::verify_branch_fork(
                    &result,
                    &effective,
                    &fork.parent_native_id,
                    &spec.workdir,
                    model.as_deref(),
                    &approval,
                    &sandbox,
                ) || !thread::configured_sandbox_matches(&effective.sandbox, &self.owner)
                {
                    tracing::warn!(
                        kind = "codex_branch_fork_mismatch",
                        "the forked thread is not the requested branch"
                    );
                    return Err(AdapterError::ForkFailed);
                }
                // 0.172 не применяет developerInstructions на форке: инструкции ветки
                // доедут служебным блоком первого хода, а «видел» запишет его приём.
                // Сверяем запись самого ребёнка: запись источника могла обновиться после
                // разреза, и тогда пресет ветки потерялся бы вместе с отброшенным ходом.
                self.queue_unseen_instructions(&effective.thread_id);
                (effective, true)
            } else {
                // Форк наследует историю родителя: сверяется запись родителя.
                self.queue_unseen_instructions(&fork.parent_native_id);
                let result = self
                    .rpc_round(
                        "thread/fork",
                        thread::thread_fork_params(
                            &fork.parent_native_id,
                            model.as_deref(),
                            &spec.workdir,
                            &without_inline,
                        ),
                        self.handshake_step,
                    )
                    .await
                    .ok_or(AdapterError::StartFailed("app_server_failed"))?
                    .map_err(|_| AdapterError::ForkFailed)?;
                let effective =
                    thread::parse_thread_result(&result).map_err(|_| AdapterError::ForkFailed)?;
                (effective, true)
            }
        } else if let Some(native) = spec.native_conversation_id.as_deref() {
            let seen = self.seen.as_ref().and_then(|store| store.read(native));
            self.queue_unseen_instructions(native);
            // Запись треда переживает процесс: инструкция, которую он уже видел,
            // остаётся установленной и после возобновления.
            if seen.is_some_and(|seen| {
                seen.matches_guidance(&spec.instructions, self.dil_hint, self.inline_revision)
            }) {
                self.inline_installed = self.inline_revision;
            }
            let launch = ResumeLaunch {
                mode: self.mode,
                launch_mode: spec.instructions.mode,
                model: model.as_deref(),
                dev: &without_inline,
                home: None,
            };
            let effective = self.resume_thread(native, launch).await?;
            self.verify_multiple_choice_resume(native, &effective);
            (effective, false)
        } else {
            let dynamic_tools = json!([multiple_choice::dynamic_tool()]);
            let params = thread::thread_start_params_with_dynamic_tools(
                self.mode,
                model.as_deref(),
                &spec.workdir,
                &instructions,
                fresh_multiple_choice.then_some(&dynamic_tools),
            );
            let result = self
                .rpc_round("thread/start", params, self.handshake_step)
                .await
                .ok_or(AdapterError::StartFailed("app_server_failed"))?
                .map_err(|_| AdapterError::StartFailed("thread_start_failed"))?;
            let effective = thread::parse_thread_result(&result)
                .map_err(|_| AdapterError::StartFailed("thread_start_failed"))?;
            // Старт без полей политики показывает действующую политику владельца.
            if self.mode == PermissionMode::Owner {
                self.owner
                    .observe_thread(&effective.approval_policy, &effective.sandbox);
            }
            // thread/start применил developerInstructions: тред видел их с начала.
            self.record_seen(
                &effective.thread_id,
                Seen::of_guidance(&spec.instructions, self.dil_hint, composed_inline),
            );
            self.inline_installed = composed_inline;
            if fresh_multiple_choice {
                self.register_fresh_multiple_choice(&result, &effective);
            }
            (effective, false)
        };
        let mut translator = Translator::new(&effective.thread_id, &effective.model);
        translator.set_workdir(&spec.workdir);
        self.translator = Some(translator);
        self.confirm_mcp_statuses(&effective.thread_id);
        let started = Started {
            fresh_fork,
            native_conversation_id: effective.thread_id.clone(),
            cli_pid: self.proc.as_ref().map(|proc| proc.pid).unwrap_or_default(),
            cli_start_ticks: self
                .proc
                .as_ref()
                .map(|proc| proc.start_ticks)
                .unwrap_or_default(),
        };
        let expected_thread = if spec.fork.is_none() {
            spec.native_conversation_id.as_deref()
        } else {
            None
        };
        self.note_effective_cwd(&effective, expected_thread);
        self.effective = Some(effective);
        // Если рулон уже физически создан (например, повторный запуск после
        // регистрации), маркер можно записать сразу; иначе его запишет первый
        // подтверждённый прямой ход, когда файл точно появится.
        self.ensure_fresh_multiple_choice_registration();
        Ok(started)
    }

    // --- множественный выбор Codex ---------------------------------------------
    // Регистрация инструмента и право открывать карточки проверяются независимо:
    // хаб подтверждает обычный корневой разговор, воркер — собственную регистрацию
    // на точном треде и прямом вводе владельца для подтверждённого хода.

    fn multiple_choice_evidence(
        &self,
        effective: &thread::Effective,
    ) -> Option<multiple_choice::RolloutEvidence> {
        let root = self.multiple_choice_store_root.as_ref()?;
        multiple_choice::verify_rollout(
            root,
            &effective.thread_id,
            effective.rollout_path.as_deref(),
        )
    }

    fn session_version_matches(&self, label: &str) -> bool {
        version::supports_session_features(label)
            && self.catalog_probe_version.as_deref() == Some(label)
    }

    fn multiple_choice_live_version_ok(&self) -> bool {
        self.multiple_choice_version_verified && self.multiple_choice_live_version_verified
    }

    fn fresh_multiple_choice_allowed(&self, effective: &thread::Effective) -> bool {
        self.multiple_choice_root_allowed
            && !self.isolate_mcp
            && !self.ephemeral_thread
            && self.multiple_choice_live_version_ok()
            && self.session_version_matches(&effective.cli_version)
            && effective.forked_from.is_none()
            && self.multiple_choice_conversation.is_some()
            && self.multiple_choice_store.is_some()
            && self.multiple_choice_store_root.is_some()
            && effective.rollout_path.is_some()
    }

    fn ensure_fresh_multiple_choice_registration(&mut self) -> bool {
        if self.multiple_choice_registration.is_some() {
            return true;
        }
        if !self.multiple_choice_fresh_pending {
            return false;
        }
        let Some(effective) = self.effective.as_ref() else {
            return false;
        };
        if !self.fresh_multiple_choice_allowed(effective) {
            return false;
        }
        let Some(conversation_id) = self.multiple_choice_conversation else {
            return false;
        };
        let Some(store) = self.multiple_choice_store.clone() else {
            return false;
        };
        let Some(evidence) = self.multiple_choice_evidence(effective) else {
            return false;
        };
        let registration = evidence.registration(conversation_id, &effective.thread_id);
        if let Err(error) = store.write(&registration) {
            tracing::warn!(
                kind = "codex_multiple_choice_registration_failed",
                error_kind = ?error.kind(),
                "failed to record the multiple-choice tool registration"
            );
            return false;
        }
        self.multiple_choice_registration = Some(registration);
        self.multiple_choice_fresh_pending = false;
        true
    }

    fn register_fresh_multiple_choice(&mut self, result: &Value, effective: &thread::Effective) {
        self.multiple_choice_fresh_pending = false;
        if effective.forked_from.is_some()
            || result
                .get("thread")
                .and_then(|thread| thread.get("forkedFromId"))
                .is_some_and(|value| !value.is_null())
        {
            return;
        }
        if !self.fresh_multiple_choice_allowed(effective) {
            return;
        }
        // Рулон и каталог сессий CLI может создать только к первому ходу: до этого
        // держим намерение в памяти и пишем маркер при подтверждении прямого хода,
        // когда фактический путь и физический каталог уже можно проверить.
        self.multiple_choice_fresh_pending = true;
        self.ensure_fresh_multiple_choice_registration();
    }

    fn verify_multiple_choice_resume(&mut self, requested: &str, effective: &thread::Effective) {
        self.multiple_choice_registration = None;
        if !self.multiple_choice_root_allowed
            || self.isolate_mcp
            || self.ephemeral_thread
            || !self.multiple_choice_live_version_ok()
            || !self.session_version_matches(&effective.cli_version)
            || effective.thread_id != requested
            || effective.forked_from.is_some()
        {
            return;
        }
        let (Some(conversation_id), Some(store)) = (
            self.multiple_choice_conversation,
            self.multiple_choice_store.as_ref(),
        ) else {
            return;
        };
        let Some(evidence) = self.multiple_choice_evidence(effective) else {
            return;
        };
        let expected = evidence.registration(conversation_id, requested);
        let Some(registration) = store.read(requested) else {
            return;
        };
        if registration == expected {
            self.multiple_choice_registration = Some(registration);
        }
    }

    fn multiple_choice_active(&self) -> bool {
        if self.eof
            || self.exited
            || self.proc.is_none()
            || self.isolate_mcp
            || self.ephemeral_thread
            || !self.multiple_choice_live_version_ok()
        {
            return false;
        }
        let Some(registration) = self.multiple_choice_registration.as_ref() else {
            return false;
        };
        let Some(effective) = self.effective.as_ref() else {
            return false;
        };
        if effective.thread_id != registration.thread_id
            || !self.session_version_matches(&effective.cli_version)
            || effective.forked_from.is_some()
            || self.multiple_choice_conversation != Some(registration.conversation_id)
        {
            return false;
        }
        let Some(evidence) = self.multiple_choice_evidence(effective) else {
            return false;
        };
        if evidence.registration(registration.conversation_id, &registration.thread_id)
            != *registration
        {
            return false;
        }
        self.multiple_choice_store
            .as_ref()
            .and_then(|store| store.read(&registration.thread_id))
            .is_some_and(|stored| &stored == registration)
    }

    fn multiple_choice_open_eligible(&self, thread_id: &str, turn_id: &str) -> bool {
        if !self.multiple_choice_active() {
            return false;
        }
        let Some(registration) = self.multiple_choice_registration.as_ref() else {
            return false;
        };
        let Some(active) = self.outbox.active() else {
            return false;
        };
        registration.thread_id == thread_id
            && active.turn_id == turn_id
            && self
                .multiple_choice_confirmed_turn
                .as_ref()
                .is_some_and(|turn| turn.turn_id == turn_id && turn.command_id == active.command_id)
    }

    fn multiple_choice_write_eligible(
        &self,
        request_id: &str,
        expectation: &requests::DynamicExpectation,
    ) -> bool {
        let Some(registration) = self.multiple_choice_registration.as_ref() else {
            return false;
        };
        self.multiple_choice_active()
            && registration.thread_id == expectation.thread_id
            && self.effective.as_ref().is_some_and(|effective| {
                effective.thread_id == expectation.thread_id
                    && self.session_version_matches(&effective.cli_version)
            })
            && self.outbox.active().is_some_and(|active| {
                active.turn_id == expectation.turn_id && active.command_id == expectation.command_id
            })
            && self
                .multiple_choice_confirmed_turn
                .as_ref()
                .is_some_and(|turn| {
                    turn.turn_id == expectation.turn_id && turn.command_id == expectation.command_id
                })
            && self.requests.dynamic_expectation(request_id).is_some()
            && self
                .requests
                .dynamic_request_id_for_item(
                    &expectation.thread_id,
                    &expectation.turn_id,
                    &expectation.call_id,
                )
                .is_some_and(|id| id.as_str() == request_id)
    }

    fn multiple_choice_confirm_turn(&mut self, turn_id: &str, command_id: Uuid) {
        self.ensure_fresh_multiple_choice_registration();
        if !self.multiple_choice_active() {
            return;
        }
        let Some(registration) = self.multiple_choice_registration.as_ref() else {
            return;
        };
        if registration.thread_id
            != self
                .effective
                .as_ref()
                .map(|effective| effective.thread_id.as_str())
                .unwrap_or_default()
        {
            return;
        }
        self.multiple_choice_confirmed_turn = Some(DirectTurn {
            turn_id: turn_id.to_owned(),
            command_id,
        });
    }

    fn clear_multiple_choice_turn(&mut self) {
        self.multiple_choice_direct_input = None;
        self.multiple_choice_confirmed_turn = None;
        self.multiple_choice_pending_turn = None;
        self.multiple_choice_live.clear();
        self.multiple_choice_consumed.clear();
        self.multiple_choice_proofs.clear();
        self.requests.end_dynamic_turn();
    }

    fn clear_multiple_choice_process(&mut self) {
        self.multiple_choice_registration = None;
        self.multiple_choice_fresh_pending = false;
        self.multiple_choice_live_version_verified = false;
        self.proof_echo = None;
        self.contradicted_turn = None;
        self.contradicted_pending_command = None;
        self.clear_multiple_choice_turn();
    }

    fn note_direct_turn_response(&mut self, turn_id: &str, command_id: Uuid) {
        if let Some((echo_command, echo_turn)) = self.proof_echo.clone()
            && echo_command == command_id
        {
            if echo_turn.as_str() != turn_id {
                // Ответ и эхо сообщения владельца называют разные ходы: не даём
                // прямому вводу подтвердить чужой/подменённый ход.
                self.multiple_choice_pending_turn = None;
                return;
            }
            self.multiple_choice_pending_turn = None;
            if self
                .outbox
                .active()
                .is_some_and(|active| active.turn_id == turn_id && active.command_id == command_id)
            {
                self.multiple_choice_confirm_turn(turn_id, command_id);
            }
            return;
        }
        self.multiple_choice_pending_turn = Some(DirectTurn {
            turn_id: turn_id.to_owned(),
            command_id,
        });
    }

    // Противоречивый ответ/повтор хода: корреляция потеряна, ввод не подтверждаем,
    // но явно завершаем его как неуспешный, чтобы очередь не ждала вечно.
    fn reject_turn_response(&mut self, command_id: Uuid, diagnostic: AdapterEvent) {
        self.clear_multiple_choice_turn();
        self.proof_for = None;
        self.proof_echo = None;
        self.contradicted_turn = None;
        if self.last_command == Some(command_id) {
            self.last_command = None;
        }
        self.events.push_back(diagnostic);
        self.finish_without_turn(command_id, RunEnd::Failed);
    }

    fn fail_contradicted_pending(&mut self, command_id: Uuid) {
        self.proof_for = None;
        self.proof_echo = None;
        self.contradicted_turn = None;
        self.clear_multiple_choice_turn();
        if self.last_command == Some(command_id) {
            self.last_command = None;
        }
        self.finish_without_turn(command_id, RunEnd::Failed);
    }

    fn abandon_multiple_choice_turn_state(&mut self) {
        let refused = self.requests.refuse_open_dynamic_requests();
        self.pending_writes.extend(refused);
        self.clear_multiple_choice_turn();
    }

    // Новый главный turn/started с другим id опровергает активный ход. Не ждём
    // конца чужого/противоречивого хода, чтобы не держать ввод вечно: явный
    // RunFinished Failed освобождает слот, не выдавая подтверждения доставки.
    fn abort_contradicted_turn(&mut self) {
        let active = self.outbox.active().cloned();
        self.contradicted_turn = None;
        self.proof_for = None;
        self.proof_echo = None;
        self.abandon_multiple_choice_turn_state();
        let Some(active) = active else {
            return;
        };
        self.unconfirmed.remove(&active.command_id);
        if self.last_command == Some(active.command_id) {
            self.last_command = None;
        }
        self.outbox.clear_adopted(&active.turn_id);
        self.outbox.on_turn_completed(&active.turn_id);
        if let Some(broker) = &self.broker {
            broker.end_todo_turn();
        }
        self.hold.release_all(&mut self.events);
        self.completed_status.clear();
        self.turn_items.clear();
        self.pending_writes.extend(self.requests.refuse_subagents());
        let mut finish = Vec::new();
        if let Some(translator) = self.translator.as_mut() {
            finish.push(translator.finish_turn(RunEnd::Failed));
        }
        finish.push(AdapterEvent::Phase {
            phase: Phase::AwaitingInput,
            tool_name: None,
            summary: None,
        });
        self.events.extend(finish);
        tracing::warn!(
            kind = "codex_turn_id_contradiction",
            "an active turn contradicts a server turn identifier"
        );
    }

    fn note_multiple_choice_refusal(&mut self) {
        if !self.multiple_choice_diagnostic_noted {
            self.multiple_choice_diagnostic_noted = true;
            self.diagnostic("multiple_choice_unavailable", false);
        }
    }

    /// Фаза после выхода из динамического ожидания: оставшееся обычное ожидание
    /// важнее, иначе возвращаем не-ожидание текущего хода, чтобы карточка не
    /// оставляла в хабе ложный `awaiting_*` до следующего события CLI.
    fn multiple_choice_exit_phase(&self) -> Phase {
        if let Some(phase) = self.requests.native_wait_phase() {
            return phase;
        }
        if self.turn_running() {
            match self.translator.as_ref().map(Translator::current_phase) {
                Some(phase)
                    if !matches!(phase, Phase::AwaitingPermission | Phase::AwaitingAnswer) =>
                {
                    phase
                }
                _ => Phase::Generating,
            }
        } else {
            Phase::AwaitingInput
        }
    }

    fn publish_multiple_choice_exit_phase(&mut self) {
        let phase = self.multiple_choice_exit_phase();
        self.events.push_back(AdapterEvent::Phase {
            phase,
            tool_name: None,
            summary: None,
        });
    }

    // --- передача ---------------------------------------------------------------

    // --- передача ---------------------------------------------------------------

    // --- перезапуск между ходами --------------------------------------------

    /// Остановить старый app-server: stdin EOF, до 5 с ожидания с чтением stdout,
    /// затем SIGTERM группе и до 2 с, затем SIGKILL. Никогда не трогает сдерживание.
    async fn stop_old_server(&mut self) {
        let Some(mut proc) = self.proc.take() else {
            return;
        };
        proc.close_stdin();
        if !drain_until_exit(&mut proc, self, Duration::from_secs(5)).await {
            signal_group(proc.pid, rustix::process::Signal::TERM);
            if !drain_until_exit(&mut proc, self, Duration::from_secs(2)).await {
                signal_group(proc.pid, rustix::process::Signal::KILL);
                // Stdout может держать процесс вне группы: EOF тогда не придёт.
                let _ = timeout(Duration::from_secs(2), drain_to_eof(&mut proc, self)).await;
            }
        }
        self.eof = false;
        self.exited = false;
    }

    /// Запустить app-server для перезапуска: мгновенно упавший процесс —
    /// неудача запуска (init приходит только после первого ввода).
    async fn spawn_for_restart(
        &mut self,
        mode: InstructionMode,
        home: Option<&CodexHome>,
        group: &dyn Containment,
    ) -> Option<AppServerProcess> {
        match version::check_with_cache(
            &self.cfg.executable,
            self.cli_version_probe,
            self.cli_version_cache.as_deref(),
        )
        .await
        {
            Ok(found) => {
                self.multiple_choice_version_verified = matches!(
                    &found,
                    version::CliVersion::Verified(label) if version::supports_session_features(label)
                );
                self.catalog_probe_version = Some(found.label().to_owned());
            }
            Err(_) => return None,
        }
        let relay = self
            .relay_executable
            .clone()
            .unwrap_or_else(|| std::env::current_exe().unwrap_or_default());
        let workdir = self.workdir.clone();
        let exec_dir = self.exec_dir.clone();
        let launch = LaunchSpec {
            executable: &self.cfg.executable,
            exec_dir: &exec_dir,
            workdir: &workdir,
            relay_exe: &relay,
            relay_secret: self.broker.as_ref().map(Broker::relay_secret),
        };
        let mut proc = AppServerProcess::spawn(&launch, group, mode, home).ok()?;
        if exited_early(&mut proc).await {
            return None;
        }
        Some(proc)
    }

    /// thread/resume с новыми инструкциями. Рулоны всех домов лежат в одном
    /// `sessions` (см. `CodexHome::prepare`): параметр `path` в 0.164 не помогает.
    async fn resume_thread(
        &mut self,
        thread_id: &str,
        launch: ResumeLaunch<'_>,
    ) -> Result<thread::Effective, AdapterError> {
        let workdir = self.workdir.clone();
        let params = thread::thread_resume_params(
            thread_id,
            launch.mode,
            launch.model,
            &workdir,
            launch.dev,
        );
        let result = self
            .rpc_round("thread/resume", params, self.handshake_step)
            .await
            .ok_or(AdapterError::StartFailed("app_server_failed"))?
            .map_err(|_| AdapterError::StartFailed("resume_failed"))?;
        thread::parse_thread_result(&result).map_err(|_| AdapterError::StartFailed("resume_failed"))
    }

    /// Перезапустить app-server между ходами с новыми инструкциями.
    async fn restart_for_instructions(
        &mut self,
        change: &SettingsChange,
        group: &dyn Containment,
    ) -> Result<(), &'static str> {
        let next = change
            .instructions
            .clone()
            .ok_or("instructions_change_failed")?;
        let model = change.model.clone().or_else(|| {
            self.effective
                .as_ref()
                .map(|effective| effective.model.clone())
        });
        let mode = change
            .permission_mode
            .as_deref()
            .and_then(|mode| PermissionMode::parse(mode).ok())
            .unwrap_or(self.mode);
        let effort = change.effort.clone().or_else(|| self.effort.clone());
        let new_home = if self.wants_home(next.mode) {
            Some(self.prepare_home(next.mode)?)
        } else {
            None
        };
        self.configure_mcp_statuses();
        // Блок следующего хода несёт пресет и DIL, но не подсказку: она уже
        // установлена в треде этим исполнением или остаётся неподтверждённой.
        let carried_inline = self.inline_installed;
        let (dev, _) = thread::compose_developer_instructions_and_revision(
            &next,
            &self.owner,
            self.server_instructions(),
            thread::change_note(&next),
            self.dil_hint,
            0,
        );
        self.discard_server().await;
        let launch = ResumeLaunch {
            mode,
            launch_mode: next.mode,
            model: model.as_deref(),
            dev: &dev,
            home: new_home.as_ref(),
        };
        match self.spawn_and_resume(launch, group).await {
            Ok(effective) => {
                let started = (
                    self.proc.as_ref().map(|proc| proc.pid).unwrap_or_default(),
                    self.proc
                        .as_ref()
                        .map(|proc| proc.start_ticks)
                        .unwrap_or_default(),
                );
                self.effective = Some(effective);
                self.mode = mode;
                self.effort = effort;
                // 0.172.0 применяет developerInstructions только на thread/start:
                // новые инструкции доедут блоком в следующем ходе.
                self.pending_instructions =
                    Some(PendingInstructions::new(&dev).with_seen(Seen::of_guidance(
                        &next,
                        self.dil_hint,
                        carried_inline,
                    )));
                self.instructions = next;
                self.codex_home = new_home;
                self.events.push_back(AdapterEvent::CliRestarted {
                    cli_pid: started.0,
                    cli_start_ticks: started.1,
                });
                Ok(())
            }
            Err(_) => {
                // Упавший или зависший новый сервер уходит до запасного запуска:
                // иначе он работает рядом, а его eof/exited ломают рукопожатие.
                self.discard_server().await;
                self.respawn_previous(group).await
            }
        }
    }

    fn instructions_snapshot(&self) -> InstructionsSnapshot {
        InstructionsSnapshot {
            instructions: self.instructions.clone(),
            mode: self.mode,
            effort: self.effort.clone(),
            model: self
                .effective
                .as_ref()
                .map(|effective| effective.model.clone()),
            pending: self.pending_instructions.clone(),
        }
    }

    /// Ход после удачного перезапуска со сменой отклонён, а хаб сменой считает только
    /// принятый ввод: адаптер возвращается к прежним инструкциям, режиму и дому тем же
    /// запасным запуском, что и после неудачного перезапуска, и блок новой смены
    /// снимается. Иначе следующий ввод без смены отвёз бы модели пресет, которого хаб
    /// не показывает. Отказ входа остаётся прежним; провал запасного запуска
    /// останавливает исполнение (`ProcessExited`).
    async fn return_to_instructions(
        &mut self,
        before: InstructionsSnapshot,
        group: &dyn Containment,
    ) {
        self.instructions = before.instructions;
        self.mode = before.mode;
        self.effort = before.effort;
        self.pending_instructions = before.pending;
        if let (Some(effective), Some(model)) = (self.effective.as_mut(), before.model) {
            effective.model = model;
        }
        self.discard_server().await;
        // Запасной запуск всегда отвечает отказом входа: отказ уже отдан выше.
        let _ = self.respawn_previous(group).await;
    }

    /// Остановить текущий app-server и забыть состояние его соединения.
    async fn discard_server(&mut self) {
        if let Some(broker) = &self.broker {
            broker.retire_todo_relays();
        }
        self.reset_catalog_process();
        self.reset_mcp_statuses();
        self.stop_old_server().await;
        // Дочитанные кадры прежнего процесса не должны попасть в снимок нового.
        self.mcp_statuses.reset();
        if let Some(translator) = self.translator.as_mut() {
            self.events.extend(translator.abandon_children());
        }
        self.requests.next_generation();
        self.clear_multiple_choice_process();
        self.rpc = RpcClient::new();
        self.responses.clear();
        self.pending_writes.clear();
        self.unconfirmed.clear();
        self.pending_turn = None;
    }

    async fn spawn_and_resume(
        &mut self,
        launch: ResumeLaunch<'_>,
        group: &dyn Containment,
    ) -> Result<thread::Effective, AdapterError> {
        let proc = match self
            .spawn_for_restart(launch.launch_mode, launch.home, group)
            .await
        {
            Some(proc) => proc,
            None => return Err(AdapterError::StartFailed("app_server_failed")),
        };
        self.proc = Some(proc);
        self.handshake_base().await?;
        let thread_id = self.thread_id();
        let effective = self.resume_thread(&thread_id, launch).await?;
        self.verify_multiple_choice_resume(&thread_id, &effective);
        self.note_effective_cwd(&effective, Some(&thread_id));
        self.confirm_mcp_statuses(&effective.thread_id);
        Ok(effective)
    }

    /// Запасной запуск со старыми инструкциями и домом после неудачного
    /// перезапуска. Успех — отказ входа, провал — остановка исполнения.
    async fn respawn_previous(&mut self, group: &dyn Containment) -> Result<(), &'static str> {
        let previous = self.instructions.clone();
        let previous_home = if !self.wants_home(previous.mode) {
            None
        } else {
            match self.prepare_home(previous.mode) {
                Ok(home) => Some(home),
                // Сервера уже нет: без этого события сессия выглядела бы живой.
                Err(_) => {
                    self.push_process_exited(AdapterEvent::ProcessExited {
                        code: None,
                        signal: None,
                    });
                    return Err("instructions_change_failed");
                }
            }
        };
        self.configure_mcp_statuses();
        let mode = self.mode;
        let model = self
            .effective
            .as_ref()
            .map(|effective| effective.model.clone());
        let dev = thread::compose_developer_instructions(
            &previous,
            &self.owner,
            self.server_instructions(),
            thread::ChangeNote::None,
            self.dil_hint,
        );
        let launch = ResumeLaunch {
            mode,
            launch_mode: previous.mode,
            model: model.as_deref(),
            dev: &dev,
            home: previous_home.as_ref(),
        };
        match self.spawn_and_resume(launch, group).await {
            Ok(effective) => {
                let started = (
                    self.proc.as_ref().map(|proc| proc.pid).unwrap_or_default(),
                    self.proc
                        .as_ref()
                        .map(|proc| proc.start_ticks)
                        .unwrap_or_default(),
                );
                self.effective = Some(effective);
                self.codex_home = previous_home;
                self.events.push_back(AdapterEvent::CliRestarted {
                    cli_pid: started.0,
                    cli_start_ticks: started.1,
                });
                Err("instructions_change_failed")
            }
            Err(_) => {
                self.discard_server().await;
                self.push_process_exited(AdapterEvent::ProcessExited {
                    code: None,
                    signal: None,
                });
                Err("instructions_change_failed")
            }
        }
    }

    fn current_settings(&self) -> CurrentSettings {
        CurrentSettings {
            model: self
                .effective
                .as_ref()
                .map(|effective| effective.model.clone()),
            effort: self.effort.clone(),
            mode: self.mode,
        }
    }

    /// Свой дом нужен всем режимам, кроме «Как у владельца»; делегированной сессии нужен и ему.
    fn wants_home(&self, mode: InstructionMode) -> bool {
        mode != InstructionMode::Owner || self.isolate_mcp
    }

    /// Дом canterlot для запуска (релинк при каждом запуске и перезапуске).
    fn prepare_home(&mut self, mode: InstructionMode) -> Result<CodexHome, &'static str> {
        let home_error = |error| match error {
            HomeError::Unusable => "codex_home_unusable",
            HomeError::Io(_) => "codex_home_failed",
        };
        let mut home = CodexHome::resolve(&self.cfg, &self.exec_dir, &owner_env(&self.cfg))
            .map_err(home_error)?;
        if self.isolate_mcp {
            home = home.isolated(mode == InstructionMode::Owner);
        }
        // AGENTS.md общий с другими запусками, включая боковые чаты.
        let report = home
            .prepare_with(
                mcp::SERVER_INSTRUCTIONS,
                self.cfg.home_policy,
                if self.isolate_mcp {
                    &self.delegate_mcp
                } else {
                    &[]
                },
            )
            .map_err(home_error)?;
        self.delegate_mcp_kept = report.mcp_kept;
        for name in report.mcp_missing {
            // Одно сообщение на имя за исполнение: перезапуск снова готовит дом.
            if self.delegate_mcp_reported.contains(&name) {
                continue;
            }
            tracing::info!(
                kind = "delegate_mcp_missing",
                server = %name,
                "allowed MCP server is absent from the owner's Codex config"
            );
            self.delegate_mcp_reported.push(name.clone());
            self.events.push_back(AdapterEvent::Diagnostic {
                kind: "delegate_mcp_missing",
                event_type: "delegate_mcp_missing".into(),
                required: false,
                field_names: vec![name],
            });
        }
        // Настоящий файл вместо ссылки перестал следовать за настройками владельца.
        if !report.conflicts.is_empty() {
            self.events.push_back(AdapterEvent::Diagnostic {
                kind: "codex_home_conflict",
                event_type: "codex_home_conflict".into(),
                required: false,
                field_names: report.conflicts,
            });
        }
        Ok(home)
    }

    fn turn_running(&self) -> bool {
        self.outbox.active().is_some() || self.pending_turn.is_some()
    }

    /// Элемент сжатия завершён. Если сжатие идёт своим ходом, команда ждёт его конца:
    /// иначе ввод владельца ушёл бы в ещё идущий ход сжатия.
    fn compact_item_done(&mut self, ok: bool) -> Option<bool> {
        self.compact_pending?;
        if self.compact_turn {
            self.compact_done = Some(ok);
            return None;
        }
        self.compact_pending = None;
        Some(ok)
    }

    /// Просроченное сжатие — отказ: пара `contextCompaction` так и не пришла,
    /// висеть вечно нельзя, иначе команда хаба останется открытой навсегда.
    /// Эпизод, уже закрытый элементом, второй раз не закрывается.
    fn compact_timed_out(&mut self) {
        if self
            .compact_pending
            .is_some_and(|(_, until)| Instant::now() >= until)
        {
            self.compact_pending = None;
            self.compact_manual = false;
            self.compact_turn = false;
            let done = self.compact_done.take();
            self.events.push_back(AdapterEvent::Compacted {
                ok: done.unwrap_or(false),
            });
            if done.is_none() {
                self.events.push_back(AdapterEvent::CompactionFinished {
                    manual: true,
                    ok: false,
                    pre_tokens: 0,
                    post_tokens: 0,
                });
            }
        }
    }

    fn begin_turn(&mut self, turn_id: &str, command_id: Uuid) {
        // Новый ход в любом процессе эпохи: каталог до него не доказан.
        self.invalidate_catalog(SessionCatalogStatus::Busy);
        self.contradicted_turn = None;
        self.contradicted_pending_command = None;
        self.clear_multiple_choice_turn();
        if let (Some(broker), Some(effective)) = (&self.broker, &self.effective) {
            broker.begin_todo_turn(&effective.thread_id);
        }
        if let Some(translator) = self.translator.as_mut() {
            translator.begin_turn(turn_id, command_id);
        }
        self.turn_items.clear();
    }

    // Ход принят: если он нёс блок новых инструкций, блок доехал до модели.
    fn settle_pending_instructions(&mut self, command_id: Uuid) {
        if self
            .pending_instructions
            .as_ref()
            .is_some_and(|pending| pending.is_carried_by(command_id))
            && let Some(pending) = self.pending_instructions.take()
            && let Some(seen) = pending.seen()
        {
            let thread_id = self.thread_id();
            self.record_seen(&thread_id, seen);
            // Блок доставил пресет и DIL, но не подсказку: ревизию он не
            // подтверждает и не отзывает. Её решает только нативная инструкция
            // треда при старте/возобновлении.
        }
    }

    /// Тред возобновляется или форкается, а `developerInstructions` на этих путях не
    /// применяются: если по записи тред видел другие инструкции, они доедут блоком в
    /// первом ходе. Нет записи (тред старше записей или создан вне canterlot) — блок
    /// нужен пресету и подсказке DIL: «Без инструкций» и «Как у владельца» тред и так
    /// видит, а подсказку без записи мог не получить ни разу.
    ///
    /// Подсказку следующего сообщения блок не несёт: она не должна менять слова
    /// владельца или изображать новый ход. Ревизия из записи сохраняется, чтобы
    /// прежняя установленная подсказка не потеряла подтверждение из-за смены пресета.
    fn queue_unseen_instructions(&mut self, thread_id: &str) {
        let seen = self.seen.as_ref().and_then(|store| store.read(thread_id));
        let stale = match seen {
            Some(seen) => !seen.matches_preset_and_dil(&self.instructions, self.dil_hint),
            None => self.instructions.mode == InstructionMode::Preset || self.dil_hint,
        };
        if !stale {
            return;
        }
        let carried_inline = seen.map(|seen| seen.inline_revision).unwrap_or(0);
        tracing::info!(
            kind = "codex_instructions_unseen",
            seen_mode = ?seen.map(|seen| seen.mode),
            seen_revision = seen.map(|seen| seen.revision),
            mode = ?self.instructions.mode,
            revision = self.instructions.revision,
            inline_revision = self.inline_revision,
            seen_inline_revision = carried_inline,
            "thread has not seen the current instructions; sending them with the next turn"
        );
        let (dev, _) = thread::compose_developer_instructions_and_revision(
            &self.instructions,
            &self.owner,
            self.server_instructions(),
            thread::change_note(&self.instructions),
            self.dil_hint,
            0,
        );
        self.pending_instructions = Some(PendingInstructions::new(&dev).with_seen(
            Seen::of_guidance(&self.instructions, self.dil_hint, carried_inline),
        ));
    }

    /// Запомнить, что тред видел эти инструкции. Эфемерный форк записей не оставляет;
    /// неудача записи не мешает ходу: следующее исполнение лишь повторит блок.
    fn record_seen(&self, thread_id: &str, seen: Seen) {
        if self.ephemeral_thread {
            return;
        }
        let Some(store) = self.seen.as_ref() else {
            return;
        };
        if let Err(error) = store.write(thread_id, &seen) {
            tracing::warn!(
                kind = "codex_seen_write_failed",
                error_kind = ?error.kind(),
                "failed to record the instructions a Codex thread has seen"
            );
        }
    }

    async fn deliver_decision_inner(
        &mut self,
        request_id: &str,
        decision: &DecisionPayload,
    ) -> DecisionOutcome {
        let Some((kind, payload, item_id)) = self.requests.pending_info(request_id) else {
            return DecisionOutcome::NotApplied("request_not_pending".into());
        };
        let dynamic = self.requests.dynamic_expectation(request_id);
        if !requests::check_decision(&kind, &payload, decision) {
            return DecisionOutcome::NotApplied("decision_invalid".into());
        }
        if let Some(expectation) = dynamic {
            if !self.multiple_choice_write_eligible(request_id, &expectation) {
                if let Some(line) = self.requests.refuse(request_id) {
                    self.pending_writes.push_back(line);
                }
                self.publish_multiple_choice_exit_phase();
                return DecisionOutcome::NotApplied("request_not_eligible".into());
            }
            let line = match self.requests.answer(request_id, decision) {
                Ok(line) => line,
                Err(reason) => return DecisionOutcome::NotApplied(reason.into()),
            };
            self.multiple_choice_proofs
                .insert(request_id.to_owned(), None);
            if !self.write_request(line).await {
                self.multiple_choice_proofs.remove(request_id);
                self.requests.retire_dynamic(request_id);
                self.publish_multiple_choice_exit_phase();
                return DecisionOutcome::Undetermined;
            }
            let limit = Instant::now() + Duration::from_secs(5);
            loop {
                if self.requests.is_ambiguous(request_id)
                    || self.requests.dynamic_expectation(request_id).is_none()
                {
                    self.multiple_choice_proofs.remove(request_id);
                    self.requests.retire_dynamic(request_id);
                    self.publish_multiple_choice_exit_phase();
                    return DecisionOutcome::Undetermined;
                }
                if let Some(Some(confirmed)) = self.multiple_choice_proofs.get(request_id).copied()
                {
                    self.multiple_choice_proofs.remove(request_id);
                    self.requests.retire_dynamic(request_id);
                    self.publish_multiple_choice_exit_phase();
                    if !confirmed {
                        return DecisionOutcome::Undetermined;
                    }
                    let mut proof = serde_json::Map::new();
                    proof.insert("request_id".to_owned(), request_id.into());
                    proof.insert("decision_kind".to_owned(), "answer".into());
                    proof.insert("item_status".to_owned(), "completed".into());
                    return DecisionOutcome::Applied(DecisionProof {
                        proof_kind: "codex_dynamic_tool_completed".into(),
                        payload: Value::Object(proof),
                    });
                }
                if self.outbox.active().is_none() || self.eof || self.exited {
                    self.multiple_choice_proofs.remove(request_id);
                    self.requests.retire_dynamic(request_id);
                    self.publish_multiple_choice_exit_phase();
                    return DecisionOutcome::Undetermined;
                }
                if timeout_at(limit, self.flush_writes()).await.is_err()
                    || timeout_at(limit, self.pump_once()).await.is_err()
                {
                    self.multiple_choice_proofs.remove(request_id);
                    self.requests.retire_dynamic(request_id);
                    self.publish_multiple_choice_exit_phase();
                    return DecisionOutcome::Undetermined;
                }
            }
        }
        let line = match self.requests.answer(request_id, decision) {
            Ok(line) => line,
            Err(reason) => return DecisionOutcome::NotApplied(reason.into()),
        };
        if !self.write_request(line).await {
            return DecisionOutcome::Undetermined;
        }
        let decision_kind = match decision {
            DecisionPayload::Permission {
                behavior: PermissionBehavior::Allow,
                ..
            } => "allow",
            DecisionPayload::Permission { .. } => "deny",
            DecisionPayload::Question { .. } => "answer",
        };
        let limit = Instant::now() + Duration::from_secs(5);
        loop {
            if self.outbox.active().is_none() {
                return DecisionOutcome::Undetermined;
            }
            if let Some(position) = self
                .resolved
                .iter()
                .position(|resolved| matches!(resolved, Resolved::Ours { request_id: id } if id.as_str() == request_id))
            {
                self.resolved.remove(position);
                let mut payload = serde_json::Map::new();
                payload.insert("request_id".to_owned(), request_id.into());
                payload.insert("decision_kind".to_owned(), decision_kind.into());
                if let Some(status) = self.completed_status.get(item_id.as_str())
                    && let Some(status) = status
                {
                    payload.insert("item_status".to_owned(), status.clone().into());
                }
                return DecisionOutcome::Applied(DecisionProof {
                    proof_kind: "codex_server_request_resolved".into(),
                    payload: Value::Object(payload),
                });
            }
            if self.eof || self.exited {
                return DecisionOutcome::Undetermined;
            }
            if timeout_at(limit, self.flush_writes()).await.is_err()
                || timeout_at(limit, self.pump_once()).await.is_err()
            {
                return DecisionOutcome::Undetermined;
            }
        }
    }

    // Ответ turn/start после срока: ввод уже назван неподтверждённым. Ход принимается,
    // а отказ освобождает исполнение: иначе конца хода никто не дождётся.
    fn settle_late_turn(&mut self) {
        let Some(rpc_id) = self.pending_turn.as_ref().map(|turn| turn.rpc_id) else {
            return;
        };
        let Some(result) = self.responses.remove(&rpc_id) else {
            if self.outbox.adopted_turn_ended() {
                self.rpc.forget(rpc_id);
                // Ход ввода прошёл: сервер принял ввод с его настройками, и следующий
                // turn/start должен нести их, а не прежние.
                if let Some(pending) = self.pending_turn.take() {
                    let contradicted_pending = self.contradicted_pending_command.take().is_some();
                    let contradicted_active = self.contradicted_turn.take().is_some();
                    if !contradicted_pending && !contradicted_active {
                        self.apply_settings_override(pending.settings.as_ref());
                        self.settle_pending_instructions(pending.command_id);
                    }
                }
            }
            return;
        };
        let Some(pending) = self.pending_turn.take() else {
            return;
        };
        if self.contradicted_pending_command.take().is_some() {
            self.contradicted_turn = None;
            self.fail_contradicted_pending(pending.command_id);
            return;
        }
        if self.contradicted_turn.take().is_some() {
            self.contradicted_pending_command = None;
            self.abort_contradicted_turn();
            return;
        }
        let accepted = result.as_ref().ok().map(input::started_turn_id);
        match accepted {
            Some(Some(turn_id)) => {
                match self.outbox.take_adopted_checked(&turn_id) {
                    AdoptedTurn::Mismatch => {
                        tracing::warn!(
                            kind = "codex_adopted_turn_mismatch",
                            "late turn/start response contradicts the announced turn"
                        );
                        self.multiple_choice_pending_turn = None;
                        self.abort_contradicted_turn();
                        return;
                    }
                    AdoptedTurn::Match => {
                        // Поздний ответ turn/start подтвердил уже принятый ход:
                        // только теперь настройки и Seen становятся действующими.
                        self.apply_settings_override(pending.settings.as_ref());
                        self.settle_pending_instructions(pending.command_id);
                        if pending.direct_owner_input
                            && self.outbox.active().is_some_and(|active| {
                                active.turn_id == turn_id && active.command_id == pending.command_id
                            })
                        {
                            self.note_direct_turn_response(&turn_id, pending.command_id);
                        }
                        return;
                    }
                    AdoptedTurn::None => {}
                }
                match self.outbox.on_turn_response(pending.command_id, &turn_id) {
                    Some(diagnostic) => {
                        self.reject_turn_response(pending.command_id, diagnostic);
                    }
                    None => {
                        self.apply_settings_override(pending.settings.as_ref());
                        self.settle_pending_instructions(pending.command_id);
                        self.begin_turn(&turn_id, pending.command_id);
                        if pending.direct_owner_input
                            && self.outbox.active().is_some_and(|active| {
                                active.turn_id == turn_id && active.command_id == pending.command_id
                            })
                        {
                            self.note_direct_turn_response(&turn_id, pending.command_id);
                        }
                    }
                }
            }
            _ => {
                self.unconfirmed.remove(&pending.command_id);
                self.finish_without_turn(pending.command_id, RunEnd::Failed);
            }
        }
    }

    // Ввод закрыт без хода: конца хода от сервера не будет.
    fn finish_without_turn(&mut self, command_id: Uuid, end: RunEnd) {
        self.events.push_back(AdapterEvent::RunFinished {
            input_command_id: command_id,
            usage: Vec::new(),
            context_tokens: 0,
            context_window_tokens: 0,
            end,
            error_category: None,
        });
        self.events.push_back(AdapterEvent::Phase {
            phase: Phase::AwaitingInput,
            tool_name: None,
            summary: None,
        });
    }

    // Смена настроек едет оверрайдами; действующие правим сразу.
    fn apply_settings_override(&mut self, change: Option<&SettingsChange>) {
        let Some(change) = change else {
            return;
        };
        self.invalidate_catalog(SessionCatalogStatus::Busy);
        if let Some(model) = change.model.clone() {
            if let Some(effective) = self.effective.as_mut() {
                effective.model = model.clone();
            }
            if let Some(translator) = self.translator.as_mut() {
                translator.set_model(&model);
            }
        }
        if let Some(effort) = change.effort.clone() {
            self.effort = Some(effort);
        }
        if let Some(mode) = change.permission_mode.as_deref()
            && let Ok(mode) = PermissionMode::parse(mode)
        {
            self.mode = mode;
            let (approval, sandbox) = thread::turn_policy(mode, &self.owner);
            if let Some(effective) = self.effective.as_mut() {
                if let Some(approval) = approval {
                    effective.approval_policy = approval;
                }
                if let Some(sandbox) = sandbox {
                    effective.sandbox = sandbox;
                }
            }
        }
    }

    // `Err` — истории нет: это не значит, что ввода в ней нет.
    async fn history_lookup(
        &mut self,
        command_id: &str,
    ) -> Result<Option<(String, Option<String>)>, ()> {
        let thread_id = self.thread_id();
        let (id, message) = self.rpc.request(
            "thread/turns/list",
            input::history_lookup_params(&thread_id),
        );
        if !self.write_request(message).await {
            return Err(());
        }
        let result = self
            .wait_response(id, Instant::now() + self.deadline)
            .await
            .ok_or(())?
            .map_err(|_| ())?;
        Ok(input::history_turn(&result, command_id))
    }

    async fn transmit_inner(
        &mut self,
        input: &Transmission,
        group: &dyn Containment,
    ) -> TransmitOutcome {
        if self.translator.is_none() {
            return TransmitOutcome::Undetermined;
        }
        let direct_owner_input = self.multiple_choice_direct_input.take() == Some(input.command_id);
        if let Err(reason) = input::validate_settings(
            input
                .settings
                .as_ref()
                .unwrap_or(&crate::adapter::SettingsChange::default()),
            &self.models,
            self.effective
                .as_ref()
                .map(|effective| effective.model.as_str()),
        ) {
            return TransmitOutcome::Rejected(reason.into());
        }
        // Смена инструкций — перезапуск app-server между ходами, до записи ввода.
        if let Some(change) = input.settings.clone()
            && change
                .instructions
                .as_ref()
                .is_some_and(|next| !next.same_effect(&self.instructions))
        {
            if self.turn_running() {
                return TransmitOutcome::Rejected("turn_active".into());
            }
            if let Err(reason) = self.restart_for_instructions(&change, group).await {
                return TransmitOutcome::Rejected(reason.into());
            }
        }
        if self.turn_running() {
            return TransmitOutcome::Rejected("turn_active".into());
        }
        // Команда становится последней только после прохода проверок: автономные
        // ходы приписываются вводу, который действительно дошёл до app-server.
        self.last_command = Some(input.command_id);
        if input.attempt > 1 {
            let Ok(found) = self.history_lookup(&input.command_id.to_string()).await else {
                // Codex не дедуплицирует clientUserMessageId: повтор вслепую дал бы
                // второй ход. Исход решает владелец.
                self.finish_without_turn(input.command_id, RunEnd::Failed);
                return TransmitOutcome::Undetermined;
            };
            if let Some((turn, status)) = found {
                // Ход, начатый этим вводом, — точка разреза ветки: история знает его и
                // тогда, когда его вёл уже убитый процесс.
                self.outbox.prove(input.command_id, &turn);
                // Ввод уже принят: второй раз не шлём. Цепляемся, только если ход
                // идёт в этом процессе; иначе (ход завершён или остался от убитого
                // процесса) turn/completed не придёт, и ход закрывается сразу.
                if status.as_deref() == Some("inProgress") && self.outbox.knows(&turn) {
                    self.outbox.attach(&turn, input.command_id);
                    self.begin_turn(&turn, input.command_id);
                } else {
                    self.finish_without_turn(
                        input.command_id,
                        match status.as_deref() {
                            Some("completed") => RunEnd::Completed,
                            Some("interrupted") => RunEnd::Interrupted,
                            _ => RunEnd::Failed,
                        },
                    );
                }
                // Ввод уже принят: блок новых инструкций, если он был в нём, доехал.
                self.settle_pending_instructions(input.command_id);
                return TransmitOutcome::Accepted(Proof {
                    command_id: input.command_id,
                    kind: input::PROOF_KIND_HISTORY,
                });
            }
        }
        let note = input::threshold_note(self.limits.snapshot().weekly, &mut self.last_noted);
        let block = self
            .pending_instructions
            .as_ref()
            .map(|pending| pending.block().to_owned());
        let (request, block_sent) = match input::build_turn_request_with_instructions(
            &self.thread_id(),
            input,
            &self.current_settings(),
            &self.owner,
            note.as_deref(),
            block.as_deref(),
        ) {
            Ok(built) => built,
            Err(error) => {
                return TransmitOutcome::Rejected(
                    if error.to_string().contains("input_too_long") {
                        "input_too_long"
                    } else {
                        "input_build_failed"
                    }
                    .into(),
                );
            }
        };
        // Блок мог не уехать: ввод владельца важнее, блок ждёт следующего хода.
        if block_sent && let Some(pending) = self.pending_instructions.as_mut() {
            pending.carry(input.command_id);
        }
        self.outbox.forget_ended_adopted();
        let (id, message) = self.rpc.request("turn/start", request.params);
        // До записи: turn/started и userMessage могут обогнать ответ.
        self.proof_for = Some(input.command_id);
        self.proof_seen = false;
        self.proof_echo = None;
        self.multiple_choice_pending_turn = None;
        self.pending_turn = Some(PendingTurn {
            rpc_id: id,
            command_id: input.command_id,
            settings: input.settings.clone(),
            direct_owner_input,
        });
        if !self.write_request(message).await {
            self.proof_for = None;
            self.pending_turn = None;
            return TransmitOutcome::Undetermined;
        }
        let limit = Instant::now() + self.deadline;
        let Some(response) = self.wait_response(id, limit).await else {
            // pending_turn остаётся: поздний ответ разберёт settle_late_turn.
            self.proof_for = None;
            if let Some(command_id) = self.contradicted_pending_command.take() {
                self.pending_turn = None;
                self.rpc.forget(id);
                self.fail_contradicted_pending(command_id);
                return TransmitOutcome::Undetermined;
            }
            if self.contradicted_turn.take().is_some() {
                self.pending_turn = None;
                self.rpc.forget(id);
                self.abort_contradicted_turn();
                return TransmitOutcome::Undetermined;
            }
            if self.proof_seen {
                self.settle_pending_instructions(input.command_id);
                return TransmitOutcome::Accepted(Proof {
                    command_id: input.command_id,
                    kind: input::PROOF_KIND_MESSAGE,
                });
            }
            self.unconfirmed.insert(input.command_id);
            return TransmitOutcome::Undetermined;
        };
        self.pending_turn = None;
        if let Some(command_id) = self.contradicted_pending_command.take() {
            self.fail_contradicted_pending(command_id);
            return TransmitOutcome::Undetermined;
        }
        if self.contradicted_turn.take().is_some() {
            self.proof_for = None;
            self.abort_contradicted_turn();
            return TransmitOutcome::Undetermined;
        }
        let turn_id = match response {
            Ok(value) => match input::started_turn_id(&value) {
                Some(id) => id,
                None => {
                    self.proof_for = None;
                    return TransmitOutcome::Undetermined;
                }
            },
            Err(error) => {
                self.proof_for = None;
                return TransmitOutcome::Rejected(input::error_rejection(&error));
            }
        };
        match self.outbox.take_adopted_checked(&turn_id) {
            AdoptedTurn::Mismatch => {
                self.proof_for = None;
                self.multiple_choice_pending_turn = None;
                tracing::warn!(
                    kind = "codex_adopted_turn_mismatch",
                    "turn/start response contradicts the announced turn"
                );
                self.abort_contradicted_turn();
                return TransmitOutcome::Undetermined;
            }
            AdoptedTurn::Match => {
                self.apply_settings_override(input.settings.as_ref());
            }
            AdoptedTurn::None => {
                if let Some(diagnostic) = self.outbox.on_turn_response(input.command_id, &turn_id) {
                    self.proof_for = None;
                    self.reject_turn_response(input.command_id, diagnostic);
                    return TransmitOutcome::Undetermined;
                }
                // Настройки хода фиксируются только после положительной
                // корреляции ответа, а не до разбора и проверки turn.id.
                self.apply_settings_override(input.settings.as_ref());
                self.begin_turn(&turn_id, input.command_id);
            }
        }
        if direct_owner_input
            && self.outbox.active().is_some_and(|active| {
                active.turn_id == turn_id && active.command_id == input.command_id
            })
        {
            self.note_direct_turn_response(&turn_id, input.command_id);
        }
        loop {
            if self.proof_seen {
                self.proof_for = None;
                self.settle_pending_instructions(input.command_id);
                return TransmitOutcome::Accepted(Proof {
                    command_id: input.command_id,
                    kind: input::PROOF_KIND_MESSAGE,
                });
            }
            // Ход кончился без userMessage (например, блокирующий хук): ждать нечего.
            if self.eof || self.exited || self.outbox.active().is_none() {
                self.proof_for = None;
                return TransmitOutcome::Undetermined;
            }
            if timeout_at(limit, self.pump_once()).await.is_err() {
                self.proof_for = None;
                self.unconfirmed.insert(input.command_id);
                return TransmitOutcome::Undetermined;
            }
        }
    }

    /// Ответ `thread/goal/set` для этой цели: явный бюджет должен быть положительным
    /// числом, явный `threadId` — нашим тредом. Старые ответы без `threadId` и без
    /// бюджета остаются годными.
    fn goal_snapshot_matches(thread_id: &str, goal: &Value) -> bool {
        if let Some(budget) = goal.get("tokenBudget")
            && !budget.is_null()
            && !budget.as_i64().is_some_and(|budget| budget > 0)
        {
            return false;
        }
        if let Some(goal_thread) = goal.get("threadId")
            && !goal_thread.is_null()
            && goal_thread.as_str() != Some(thread_id)
        {
            return false;
        }
        true
    }

    fn reject_invalid_goal(&mut self) -> GoalCommandOutcome {
        self.events.push_back(AdapterEvent::Diagnostic {
            kind: "codex_goal_invalid",
            event_type: "codex_goal_invalid".into(),
            required: false,
            field_names: Vec::new(),
        });
        GoalCommandOutcome::Failed
    }

    fn thread_id(&self) -> String {
        self.effective
            .as_ref()
            .map(|effective| effective.thread_id.clone())
            .unwrap_or_default()
    }
}

fn completion_matches_content_items(item: &Value, selected: &[String]) -> bool {
    let Some(items) = item.get("contentItems").and_then(Value::as_array) else {
        return false;
    };
    if items.len() != 1 {
        return false;
    }
    let entry = &items[0];
    entry.get("type").and_then(Value::as_str) == Some("inputText")
        && entry
            .get("text")
            .and_then(Value::as_str)
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .is_some_and(|value| value == json!({ "selected": selected }))
}

/// Окружение для дома владельца: явный корень из конфигурации подменяет $CODEX_HOME.
fn owner_env(cfg: &CodexConfig) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let mut env: Vec<_> = std::env::vars_os().collect();
    if let Some(owner) = &cfg.owner_home {
        env.retain(|(key, _)| key.to_string_lossy() != "CODEX_HOME");
        env.push((
            std::ffi::OsString::from("CODEX_HOME"),
            owner.as_os_str().to_os_string(),
        ));
    }
    env
}

fn exit_event(status: std::process::ExitStatus) -> AdapterEvent {
    use std::os::unix::process::ExitStatusExt;
    AdapterEvent::ProcessExited {
        code: status.code(),
        signal: status.signal(),
    }
}

/// Сигнал группе процессов app-server (сервер — лидер своей группы).
fn signal_group(pid: u32, signal: rustix::process::Signal) {
    use rustix::process::{Pid, kill_process_group};
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return;
    };
    let _ = kill_process_group(pid, signal);
}

/// Ранний выход app-server сразу после запуска: процесс не прожил и секунды.
async fn exited_early(proc: &mut AppServerProcess) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(1) {
        match proc.try_wait() {
            Ok(Some(_)) => {
                let _ = proc.wait().await;
                return true;
            }
            Err(error) if reaped(&error) => return true,
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

async fn drain_until_exit(
    proc: &mut AppServerProcess,
    adapter: &mut CodexAdapter,
    limit: Duration,
) -> bool {
    let start = Instant::now();
    loop {
        match proc.try_wait() {
            Ok(Some(_)) => {
                drain_available(proc, adapter).await;
                return true;
            }
            Err(error) if reaped(&error) => return true,
            _ => {}
        }
        if start.elapsed() >= limit {
            return false;
        }
        match timeout(Duration::from_millis(50), proc.next_line()).await {
            // Конец stdout отвечает мгновенно, а процесс ещё жив: без паузы цикл крутился бы.
            Ok(StdoutLine::Eof) => {
                adapter.dispatch_line(StdoutLine::Eof);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Ok(line) => adapter.dispatch_line(line),
            Err(_) => {}
        }
    }
}

async fn drain_available(proc: &mut AppServerProcess, adapter: &mut CodexAdapter) {
    loop {
        match timeout(Duration::from_millis(50), proc.next_line()).await {
            Ok(line @ StdoutLine::Line(_)) => adapter.dispatch_line(line),
            _ => return,
        }
    }
}

async fn drain_to_eof(proc: &mut AppServerProcess, adapter: &mut CodexAdapter) {
    loop {
        match proc.next_line().await {
            line @ StdoutLine::Line(_) => adapter.dispatch_line(line),
            _ => return,
        }
    }
}

#[async_trait::async_trait]
impl Adapter for CodexAdapter {
    fn isolates_mcp(&self) -> bool {
        true
    }

    fn set_todo_capability(&mut self, enabled: bool) {
        self.tool_set = if enabled {
            mcp::ToolSet::Codex
        } else {
            mcp::ToolSet::LimitsOnly
        };
    }

    fn set_multiple_choice_scope(&mut self, conversation_id: Uuid, enabled: bool) {
        let enabled = enabled && !conversation_id.is_nil();
        self.multiple_choice_root_allowed = enabled;
        self.multiple_choice_conversation = enabled.then_some(conversation_id);
        self.multiple_choice_registration = None;
    }

    fn set_direct_owner_input(&mut self, command_id: Uuid, direct: bool) {
        self.multiple_choice_direct_input = (direct && !command_id.is_nil()).then_some(command_id);
    }

    fn inline_suggestion_revision(&self) -> u64 {
        self.inline_installed
    }

    /// Пара `contextCompaction` приходит тем же каналом между ходами: итог чужого
    /// хода приписался бы вводу владельца без hold.
    fn holds_input_during_compaction(&self) -> bool {
        true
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

    fn fork_cut(&self, command_id: Uuid) -> Option<String> {
        self.fork_at
            .then(|| self.outbox.turn_of(command_id))
            .flatten()
    }

    fn set_fork_at(&mut self, enabled: bool) {
        self.fork_at = enabled;
    }

    fn supports_goals(&self) -> bool {
        true
    }

    fn request_session_catalog(&mut self, request: RequestSessionCatalog) -> SessionCatalogHandle {
        self.request_catalog_live(request)
    }

    async fn goal_command(
        &mut self,
        action: GoalAction,
        objective: Option<&str>,
        token_budget: Option<i64>,
    ) -> GoalCommandOutcome {
        if self.eof || self.exited || self.proc.is_none() || self.thread_id().is_empty() {
            return GoalCommandOutcome::NotApplicable;
        }
        let thread_id = self.thread_id();
        let (method, params) = match action {
            GoalAction::Clear => (
                "thread/goal/clear",
                json!({"threadId": thread_id, "origin": "user"}),
            ),
            GoalAction::Pause | GoalAction::Resume | GoalAction::Set => {
                let status = match action {
                    GoalAction::Pause => "paused",
                    GoalAction::Resume | GoalAction::Set => "active",
                    GoalAction::Clear => unreachable!(),
                };
                let mut params = json!({
                    "threadId": thread_id.clone(),
                    "objective": objective,
                    "status": status,
                    // Схема app-server: без provenance пользователь не авторизован.
                    "origin": "user",
                });
                // Хаб не различает `null` и отсутствие бюджета, а CLI различает:
                // без ключа он сохраняет прежний лимит, `null` сбрасывает его.
                if let Some(budget) = token_budget {
                    params["tokenBudget"] = budget.into();
                }
                ("thread/goal/set", params)
            }
        };
        match self.rpc_round(method, params, self.deadline).await {
            Some(Ok(value)) => {
                if action == GoalAction::Clear {
                    self.events.push_back(AdapterEvent::Goal { goal: None });
                    return GoalCommandOutcome::Applied;
                }
                // Успешный ответ без цели нельзя принять за снятие: хаб затёр бы
                // прежнюю верную запись. Битая цель — отказ без повтора.
                let Some(raw_goal) = value.get("goal") else {
                    return self.reject_invalid_goal();
                };
                if !Self::goal_snapshot_matches(&thread_id, raw_goal) {
                    return self.reject_invalid_goal();
                }
                let Some(goal) = Translator::goal_from_value(raw_goal) else {
                    return self.reject_invalid_goal();
                };
                self.events
                    .push_back(AdapterEvent::Goal { goal: Some(goal) });
                GoalCommandOutcome::Applied
            }
            Some(Err(_)) => {
                self.events.push_back(AdapterEvent::Diagnostic {
                    kind: "codex_goal_rejected",
                    event_type: "codex_goal_rejected".into(),
                    required: false,
                    field_names: vec!["code".into()],
                });
                GoalCommandOutcome::Failed
            }
            None => GoalCommandOutcome::Failed,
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
        self.catalog_execution = Some((spec.execution_id, spec.generation));
        self.catalog_was_fork = spec.fork.is_some();
        let found = match version::check_with_cache(
            &self.cfg.executable,
            self.cli_version_probe,
            self.cli_version_cache.as_deref(),
        )
        .await
        {
            Ok(found) => found,
            Err(version::VersionError::NotFound) => {
                return Err(AdapterError::StartFailed("cli_not_found"));
            }
            Err(version::VersionError::BelowMinimum(_)) => {
                // Ниже общего порога CLI форк всё равно невозможен, но ветка ещё может
                // уйти текстом: отказ форка даёт ей запасной путь, `cli_too_old` — нет.
                if spec.fork.as_ref().is_some_and(|fork| fork.is_branch()) {
                    return Err(AdapterError::ForkFailed);
                }
                return Err(AdapterError::StartFailed("cli_too_old"));
            }
            Err(version::VersionError::Timeout) => {
                return Err(AdapterError::StartFailed("cli_version_timeout"));
            }
            Err(_) => return Err(AdapterError::StartFailed("cli_version_failed")),
        };
        if spec.fork.as_ref().is_some_and(|fork| fork.is_branch())
            && !version::supports_fork(&found)
        {
            // Исполняемый файл мог смениться после рукопожатия: форк проверен только
            // с этой версии, а отказ до передачи ещё даёт текстовую ветку.
            return Err(AdapterError::ForkFailed);
        }
        if matches!(found, version::CliVersion::UntestedNewer(_)) {
            self.diagnostic("untested_cli_version", false);
        }
        self.multiple_choice_version_verified = matches!(
            &found,
            version::CliVersion::Verified(label) if version::supports_session_features(label)
        );
        self.clear_multiple_choice_process();
        self.catalog_probe_version = Some(found.label().to_owned());
        self.mode = PermissionMode::parse(&spec.permission_mode)
            .map_err(|_| AdapterError::StartFailed("unknown_permission_mode"))?;
        self.effort = (!spec.effort.is_empty()).then(|| spec.effort.clone());
        self.tool_set = mcp::ToolSet::for_side(spec.fork.as_ref(), self.tool_set);
        let broker = Broker::bind_with(&self.exec_dir, self.tool_set, "codex").await?;
        self.broker = Some(broker);
        let relay = self
            .relay_executable
            .clone()
            .unwrap_or(std::env::current_exe()?);
        // Дом canterlot для всех пресетов, кроме «Как у владельца» (план 2c,
        // задача 7): готов до запуска, иначе первый сервер видит ~/.codex.
        self.isolate_mcp = spec.isolate_mcp;
        self.codex_home = if self.wants_home(spec.instructions.mode) {
            Some(
                self.prepare_home(spec.instructions.mode)
                    .map_err(AdapterError::StartFailed)?,
            )
        } else {
            None
        };
        self.configure_mcp_statuses();
        let launch = LaunchSpec {
            executable: &self.cfg.executable,
            exec_dir: &self.exec_dir,
            workdir: &spec.workdir,
            relay_exe: &relay,
            relay_secret: self.broker.as_ref().map(Broker::relay_secret),
        };
        self.proc = Some(
            AppServerProcess::spawn(
                &launch,
                group,
                spec.instructions.mode,
                self.codex_home.as_ref(),
            )
            .map_err(|error| {
                // Мгновенно упавший сервер: запуск удался, умер сам процесс.
                if matches!(error, process::LaunchError::CliNotFoundInContainment) {
                    AdapterError::StartFailed("app_server_failed")
                } else {
                    AdapterError::StartFailed("cli_launch_failed")
                }
            })?,
        );
        self.handshake(spec).await
    }

    fn validate_transmission(&self, input: &Transmission) -> Result<(), &'static str> {
        input::validate_settings(
            input
                .settings
                .as_ref()
                .unwrap_or(&crate::adapter::SettingsChange::default()),
            &self.models,
            self.effective
                .as_ref()
                .map(|effective| effective.model.as_str()),
        )
    }

    async fn transmit(&mut self, input: &Transmission, group: &dyn Containment) -> TransmitOutcome {
        // До первой точки ожидания: летящий каталог пережил бы начало хода.
        self.invalidate_catalog(SessionCatalogStatus::Busy);
        if self.proc.is_none() || self.exited || self.eof {
            return TransmitOutcome::Undetermined;
        }
        let before = input
            .settings
            .as_ref()
            .and_then(|change| change.instructions.as_ref())
            .filter(|next| !next.same_effect(&self.instructions))
            .map(|_| self.instructions_snapshot());
        let outcome = self.transmit_inner(input, group).await;
        // Перезапуск со сменой удался, а ход отклонён: хаб смену не принял.
        if let (Some(before), TransmitOutcome::Rejected(_)) = (before, &outcome)
            && !before.instructions.same_effect(&self.instructions)
        {
            self.return_to_instructions(before, group).await;
        }
        outcome
    }

    async fn deliver_decision(
        &mut self,
        request_id: &str,
        decision: &DecisionPayload,
    ) -> DecisionOutcome {
        self.decision_wait = Some(request_id.to_owned());
        let outcome = self.deliver_decision_inner(request_id, decision).await;
        self.decision_wait = None;
        self.resolved.clear();
        outcome
    }

    async fn refuse_request(&mut self, request_id: &str, _message: &str) {
        if self.requests.dynamic_expectation(request_id).is_some() {
            if let Some(line) = self.requests.refuse(request_id) {
                self.pending_writes.push_back(line);
            }
            self.multiple_choice_proofs.remove(request_id);
            self.publish_multiple_choice_exit_phase();
            return;
        }
        let Some((kind, ..)) = self.requests.pending_info(request_id) else {
            return;
        };
        let decision = if kind == "question" {
            DecisionPayload::Question {
                answers: Default::default(),
            }
        } else {
            DecisionPayload::Permission {
                behavior: PermissionBehavior::Deny,
                message: None,
            }
        };
        if let Ok(line) = self.requests.answer(request_id, &decision) {
            self.pending_writes.push_back(line);
        }
    }

    async fn agent_call_result(&mut self, call_id: Uuid, result: AgentCallResult) {
        // Итог вызова пресетов уходит запросившему CLI; чужой итог брокер отбросит.
        let result = crate::adapter::limits_fallback(&mut self.limits_calls, call_id, result);
        if let Some(broker) = self.broker.as_mut() {
            broker.answer_agent_tool(call_id, &result).await;
        }
    }

    /// Сжатие по кнопке методом app-server `thread/compact/start` между ходами.
    /// Итог приходит парой `contextCompaction`, ручным эпизод помечает флаг.
    async fn compact(&mut self, command: Uuid) -> CompactOutcome {
        if self.turn_running() || self.compact_manual || self.compact_pending.is_some() {
            return CompactOutcome::NotApplicable;
        }
        if self.eof || self.exited {
            return CompactOutcome::Failed;
        }
        let thread_id = self.thread_id();
        if thread_id.is_empty() {
            return CompactOutcome::Failed;
        }
        // Сжатие — то самое событие, при котором каталог уже не доказан.
        self.invalidate_catalog(SessionCatalogStatus::Busy);
        let (id, message) = self.rpc.request(
            "thread/compact/start",
            serde_json::json!({ "threadId": thread_id }),
        );
        // Кадры хода сжатия могут прийти раньше ответа: команда открыта уже к ним.
        self.compact_manual = true;
        self.compact_pending = Some((command, Instant::now() + COMPACT_TIMEOUT));
        self.compact_turn = false;
        self.compact_done = None;
        let accepted = self.write_request(message).await
            && matches!(
                self.wait_response(id, Instant::now() + self.deadline).await,
                Some(Ok(_))
            );
        if !accepted {
            self.compact_manual = false;
            self.compact_pending = None;
            self.compact_turn = false;
            self.compact_done = None;
            return CompactOutcome::Failed;
        }
        CompactOutcome::Accepted
    }

    async fn interrupt(&mut self) -> InterruptOutcome {
        let Some(active) = self.outbox.active().cloned() else {
            return InterruptOutcome::NotApplicable;
        };
        let dynamic_pending = self.requests.has_dynamic_pending();
        if let Some(broker) = &self.broker {
            broker.end_todo_turn();
        }
        let (id, message) = self.rpc.request(
            "turn/interrupt",
            input::interrupt_params(&self.thread_id(), &active.turn_id),
        );
        // Исход неизвестен, карточки супервизор закрыл и решений больше не примет: если
        // ход на самом деле жив, его запросы не должны ждать вечно. Запрос, который
        // сервер уже снял сам, лишний ответ переживает.
        if !self.write_request(message).await {
            self.pending_writes.extend(self.requests.refuse_all());
            self.clear_multiple_choice_turn();
            if dynamic_pending {
                self.publish_multiple_choice_exit_phase();
            }
            return InterruptOutcome::Undetermined;
        }
        let acknowledged = matches!(
            self.wait_response(id, Instant::now() + input::INTERRUPT_TIMEOUT)
                .await,
            Some(Ok(_))
        );
        if !acknowledged {
            self.pending_writes.extend(self.requests.refuse_all());
            self.clear_multiple_choice_turn();
            if dynamic_pending {
                self.publish_multiple_choice_exit_phase();
            }
            return InterruptOutcome::Undetermined;
        }
        let thread_id = self.thread_id();
        let (list_id, list_message) = self.rpc.request(
            "thread/backgroundTerminals/list",
            input::background_terminals_list_params(&thread_id),
        );
        if self.write_request(list_message).await
            && let Some(Ok(list)) = self
                .wait_response(list_id, Instant::now() + input::INTERRUPT_TIMEOUT)
                .await
        {
            for process_id in input::terminals_to_terminate(&list, &self.turn_items) {
                let (terminate_id, terminate) = self.rpc.request(
                    "thread/backgroundTerminals/terminate",
                    input::background_terminal_terminate_params(&thread_id, &process_id),
                );
                if !self.write_request(terminate).await {
                    break;
                }
                // Нет ответа к сроку или отказ — терминал мог остаться жив.
                if !matches!(
                    self.wait_response(terminate_id, Instant::now() + input::INTERRUPT_TIMEOUT)
                        .await,
                    Some(Ok(_))
                ) {
                    self.diagnostic("interrupt_cleanup_failed", false);
                }
            }
        } else {
            self.diagnostic("interrupt_cleanup_failed", false);
        }
        self.pending_writes.extend(self.requests.refuse_subagents());
        self.requests.drop_all();
        self.clear_multiple_choice_turn();
        if dynamic_pending {
            self.publish_multiple_choice_exit_phase();
        }
        InterruptOutcome::Acknowledged
    }

    /// Влить ожидающий ввод в идущий ход (`turn/steer`): тот же ход,
    /// доказательство — элемент `userMessage` с нашим `clientId`.
    /// Протухший `expectedTurnId` (`-32600`) — не отказ, а конец хода:
    /// ввод остаётся в очереди и уйдёт следующим ходом.
    async fn steer(&mut self, input: &Transmission) -> SteerOutcome {
        self.invalidate_catalog(SessionCatalogStatus::Busy);
        let Some(active) = self.outbox.active().cloned() else {
            return SteerOutcome::NotApplicable("no_turn".into());
        };
        let expected = active.turn_id.clone();
        let request = match input::build_turn_steer(&self.thread_id(), &expected, input) {
            Ok(request) => request,
            Err(error) => {
                return SteerOutcome::Rejected(
                    if error.to_string().contains("input_too_long") {
                        "input_too_long"
                    } else {
                        "input_build_failed"
                    }
                    .into(),
                );
            }
        };
        // До записи: `item/started` вливки может обогнать ответ.
        let (id, message) = self.rpc.request("turn/steer", request);
        self.proof_for = Some(input.command_id);
        self.proof_seen = false;
        self.proof_echo = None;
        self.multiple_choice_pending_turn = None;
        if !self.write_request(message).await {
            self.proof_for = None;
            return SteerOutcome::Undetermined;
        }
        let limit = Instant::now() + self.deadline;
        let response = self.wait_response(id, limit).await;
        match response {
            None => {
                self.proof_for = None;
                if self.proof_seen {
                    return SteerOutcome::Accepted(Proof {
                        command_id: input.command_id,
                        kind: input::PROOF_KIND_MESSAGE,
                    });
                }
                self.unconfirmed.insert(input.command_id);
                SteerOutcome::Undetermined
            }
            Some(Err(error)) => {
                self.proof_for = None;
                if error.code == -32600 {
                    // Хода уже нет или `expectedTurnId` протух: ввод остаётся
                    // в очереди, следующим ходом уйдёт сам.
                    let stale = error.message.contains("expected active turn id");
                    SteerOutcome::NotApplicable(if stale { "stale_turn" } else { "no_turn" }.into())
                } else {
                    SteerOutcome::Rejected(input::error_rejection(&error))
                }
            }
            Some(Ok(value)) => {
                let same = value
                    .get("turnId")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|turn| turn == expected);
                if !same {
                    // Ответ признал чужой ход: доказательство может прийти поздно.
                    self.proof_for = None;
                    self.unconfirmed.insert(input.command_id);
                    return SteerOutcome::Undetermined;
                }
                loop {
                    if self.proof_seen {
                        self.proof_for = None;
                        return SteerOutcome::Accepted(Proof {
                            command_id: input.command_id,
                            kind: input::PROOF_KIND_MESSAGE,
                        });
                    }
                    // Ход кончился без элемента вливки: ждать нечего.
                    if self.eof || self.exited || self.outbox.active().is_none() {
                        self.proof_for = None;
                        return SteerOutcome::Undetermined;
                    }
                    if timeout_at(limit, self.pump_once()).await.is_err() {
                        // Сервер уже подтвердил `turn/steer` тем же ходом: ввод
                        // передаётся, а элемент `userMessage` придёт на границе шага.
                        // Без него после конца хода ввод станет неподтверждённым.
                        self.proof_for = None;
                        self.unconfirmed.insert(input.command_id);
                        return SteerOutcome::Transmitting;
                    }
                }
            }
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
            self.settle_catalogs().await;
            self.compact_timed_out();
            self.flush_writes().await;
            self.settle_late_turn();
            if let Some(event) = self.events.pop_front() {
                return event;
            }
            self.pump_once().await;
        }
    }

    async fn close(
        &mut self,
        mode: CloseMode,
        group: &dyn Containment,
    ) -> Result<(), AdapterError> {
        self.reset_catalog_process();
        if let Some(pending) = self.crunch.take() {
            pending.task.abort();
        }
        if let Some(broker) = &mut self.broker {
            broker.shutdown().await;
        }
        let Some(proc) = &mut self.proc else {
            return Ok(());
        };
        proc.close_stdin();
        let grace = Duration::from_secs(2);
        if !self.exited {
            if matches!(mode, CloseMode::Force)
                || timeout(self.stop_grace, proc.wait()).await.is_err()
            {
                group.signal_member(
                    &crate::containment::Member {
                        pid: proc.pid,
                        start_ticks: proc.start_ticks,
                    },
                    rustix::process::Signal::KILL,
                )?;
                timeout(grace, proc.wait())
                    .await
                    .map_err(|_| AdapterError::Deadline)??;
            }
            self.exited = true;
        }
        Ok(())
    }
}

#[cfg(test)]
mod catalog_revalidate_tests {
    use super::*;
    use crate::adapter::catalog_deadline_after;

    fn request() -> RequestSessionCatalog {
        RequestSessionCatalog {
            request_id: Uuid::now_v7().to_string(),
            conversation_id: Uuid::now_v7().to_string(),
            execution_id: Uuid::now_v7().to_string(),
            execution_generation: 1,
            harness: "codex".into(),
        }
    }

    #[test]
    fn session_features_require_the_same_verified_version() {
        let mut adapter = CodexAdapter::new(
            CodexConfig::default(),
            PathBuf::new(),
            Duration::from_secs(5),
        );
        for label in ["0.177.4", "0.180.0"] {
            adapter.catalog_probe_version = Some(label.into());
            assert!(adapter.session_version_matches(label));
            assert!(!adapter.session_version_matches("0.180.0-rc.1"));
        }
        assert!(!adapter.session_version_matches("0.177.4"));
    }

    fn adapter_with_pending(deadline: Instant) -> (CodexAdapter, SessionCatalogHandle) {
        let mut adapter = CodexAdapter::new(
            CodexConfig::default(),
            PathBuf::new(),
            Duration::from_secs(5),
        );
        let cwd = "/synthetic/project";
        adapter.effective = Some(thread::Effective {
            rollout_path: None,
            forked_from: None,
            thread_id: "thread-1".into(),
            model: "model".into(),
            approval_policy: Value::Null,
            sandbox: Value::Null,
            instruction_sources: 0,
            cli_version: "0.177.4".into(),
            cwd: Some(cwd.into()),
        });
        adapter.catalog_cwd = Some(cwd.into());
        adapter.catalog_trusted_cwd = Some(PathBuf::from(cwd));
        adapter.catalog_probe_version = Some("0.177.4".into());
        let token = adapter.current_catalog_token().expect("token");
        let (handle, sender, guard) = SessionCatalogHandle::pending(deadline);
        adapter.catalog_guard = Some(guard);
        let (id, message) = adapter.rpc.request("skills/list", json!({}));
        adapter.catalog_pending = Some(catalog::PendingCatalog {
            rpc_id: id,
            request: request(),
            token,
            deadline,
            sender,
        });
        adapter.catalog_outbound = Some(message);
        (adapter, handle)
    }

    #[test]
    fn live_pending_passes_the_flush_boundary() {
        let deadline = catalog_deadline_after(Duration::from_secs(60));
        let (mut adapter, mut handle) = adapter_with_pending(deadline);
        assert!(adapter.revalidate_catalog_outbound());
        assert!(adapter.catalog_outbound.is_some());
        assert!(adapter.catalog_pending.is_some());
        assert!(!handle.is_finished());
    }

    #[test]
    fn expired_pending_is_forgotten_at_the_flush_boundary() {
        let (mut adapter, mut handle) =
            adapter_with_pending(catalog_deadline_after(Duration::ZERO));
        assert!(!adapter.revalidate_catalog_outbound());
        assert!(adapter.catalog_outbound.is_none());
        assert!(adapter.catalog_pending.is_none());
        let reply = handle.try_take().expect("busy refusal");
        assert_eq!(reply.status, SessionCatalogStatus::Busy as i32);
    }

    #[test]
    fn dropped_handle_is_forgotten_at_the_flush_boundary() {
        let deadline = catalog_deadline_after(Duration::from_secs(60));
        let (mut adapter, handle) = adapter_with_pending(deadline);
        drop(handle);
        assert!(!adapter.revalidate_catalog_outbound());
        assert!(adapter.catalog_outbound.is_none());
        assert!(adapter.catalog_pending.is_none());
        assert_eq!(adapter.session_catalog_selection("anything"), None);
    }

    #[test]
    fn busy_adapter_blocks_the_flush_boundary() {
        let deadline = catalog_deadline_after(Duration::from_secs(60));
        let (mut adapter, mut handle) = adapter_with_pending(deadline);
        adapter.pending_instructions = Some(PendingInstructions::new("synthetic"));
        assert!(!adapter.revalidate_catalog_outbound());
        assert!(adapter.catalog_outbound.is_none());
        assert!(adapter.catalog_pending.is_none());
        let reply = handle.try_take().expect("busy refusal");
        assert_eq!(reply.status, SessionCatalogStatus::Busy as i32);
    }

    #[tokio::test]
    async fn drop_during_preceding_await_blocks_the_write() {
        let deadline = catalog_deadline_after(Duration::from_secs(60));
        let (mut adapter, handle) = adapter_with_pending(deadline);
        drop(handle);
        tokio::task::yield_now().await;
        assert!(!adapter.revalidate_catalog_outbound());
        assert!(adapter.catalog_outbound.is_none());
        assert!(adapter.catalog_pending.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn expiry_during_preceding_await_blocks_the_write() {
        let deadline = catalog_deadline_after(Duration::from_secs(60));
        let (mut adapter, handle) = adapter_with_pending(deadline);
        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(!adapter.revalidate_catalog_outbound());
        assert!(adapter.catalog_outbound.is_none());
        assert!(adapter.catalog_pending.is_none());
        drop(handle);
    }

    /// Писатель как настоящий процесс: буферизует строку синхронно, затем
    /// ждёт провод навсегда (запись) или сразу отказывает (ошибка).
    struct StallWriter {
        buffered: Vec<Value>,
    }

    impl StallWriter {
        async fn write_stall(&mut self, line: Value) -> std::io::Result<()> {
            self.buffered.push(line);
            std::future::pending::<()>().await;
            Ok(())
        }

        async fn write_ok(&mut self, line: Value) -> std::io::Result<()> {
            self.buffered.push(line);
            Ok(())
        }

        async fn write_err(&mut self, line: Value) -> std::io::Result<()> {
            self.buffered.push(line);
            Err(std::io::Error::other("synthetic write failure"))
        }
    }

    #[test]
    fn cancelled_handoff_appends_exactly_once_and_leaves_the_slot_empty() {
        use std::future::Future as _;
        let mut slot = Some(json!({"id": 7, "method": "skills/list", "params": {}}));
        let mut writer = StallWriter {
            buffered: Vec::new(),
        };
        let mut handoff = Box::pin(take_and_write(
            &mut slot,
            &mut writer,
            async move |writer: &mut StallWriter, line: Value| writer.write_stall(line).await,
        ));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(handoff.as_mut().poll(&mut context).is_pending());
        drop(handoff);
        assert_eq!(writer.buffered.len(), 1);
        assert!(slot.is_none(), "slot is taken before the writer is called");
    }

    #[tokio::test]
    async fn failed_handoff_is_not_requeued() {
        let mut slot = Some(json!({"id": 7, "method": "skills/list", "params": {}}));
        let mut writer = StallWriter {
            buffered: Vec::new(),
        };
        let result = take_and_write(
            &mut slot,
            &mut writer,
            async move |writer: &mut StallWriter, line: Value| writer.write_err(line).await,
        )
        .await;
        assert!(result.is_err());
        assert!(slot.is_none());
        assert_eq!(writer.buffered.len(), 1);
    }

    #[tokio::test]
    async fn successful_handoff_writes_once_and_takes_the_slot() {
        let mut slot = Some(json!({"id": 7, "method": "skills/list", "params": {}}));
        let mut writer = StallWriter {
            buffered: Vec::new(),
        };
        let written = take_and_write(
            &mut slot,
            &mut writer,
            async move |writer: &mut StallWriter, line: Value| writer.write_ok(line).await,
        )
        .await
        .expect("written");
        assert!(written);
        assert!(slot.is_none());
        assert_eq!(writer.buffered.len(), 1);
        let mut empty: Option<Value> = None;
        let written = take_and_write(
            &mut empty,
            &mut writer,
            async move |writer: &mut StallWriter, line: Value| writer.write_ok(line).await,
        )
        .await
        .expect("no line");
        assert!(!written);
        assert_eq!(writer.buffered.len(), 1);
    }
}

#[cfg(test)]
mod inline_next_resume_tests {
    use super::*;
    use tempfile::TempDir;

    fn spec(revision: u64, mode: InstructionMode) -> InstructionSpec {
        InstructionSpec {
            mode,
            text: if mode == InstructionMode::Preset {
                "PRESET_CANARY".into()
            } else {
                String::new()
            },
            preset_id: None,
            revision,
            title: String::new(),
        }
    }

    fn adapter(inline: u64) -> (CodexAdapter, TempDir) {
        let home = TempDir::new().unwrap();
        let mut adapter = CodexAdapter::new(
            CodexConfig::default(),
            PathBuf::from("/srv/exec"),
            Duration::from_secs(5),
        );
        adapter.effective = Some(thread::Effective {
            rollout_path: None,
            forked_from: None,
            thread_id: "thread-1".into(),
            model: "model".into(),
            approval_policy: Value::Null,
            sandbox: Value::Null,
            instruction_sources: 0,
            cli_version: "0.177.4".into(),
            cwd: Some("/srv/repo".into()),
        });
        adapter.owner = thread::owner_defaults_from(&json!({}));
        adapter.instructions = spec(1, InstructionMode::Preset);
        adapter.dil_hint = true;
        adapter.inline_revision = inline;
        adapter.inline_installed = 0;
        adapter.pending_instructions = None;
        adapter.ephemeral_thread = false;
        adapter.seen = Some(SeenStore::beside_home(&home.path().join("codex-home")).unwrap());
        (adapter, home)
    }

    fn settle(adapter: &mut CodexAdapter) {
        let mut pending = adapter.pending_instructions.take().expect("pending block");
        let command = Uuid::now_v7();
        pending.carry(command);
        adapter.pending_instructions = Some(pending);
        adapter.settle_pending_instructions(command);
    }

    #[test]
    fn an_inline_only_change_neither_queues_a_block_nor_confirms_the_new_revision() {
        let (mut adapter, _home) = adapter(6);
        let store = adapter.seen.as_ref().unwrap().clone();
        store
            .write(
                "thread-1",
                &Seen {
                    mode: InstructionMode::Preset,
                    preset_id: None,
                    revision: 1,
                    dil_seen: true,
                    inline_revision: 5,
                },
            )
            .unwrap();

        adapter.queue_unseen_instructions("thread-1");

        assert!(
            adapter.pending_instructions.is_none(),
            "no block for an inline-only change"
        );
        assert_eq!(adapter.inline_installed, 0);
        assert_eq!(store.read("thread-1").unwrap().inline_revision, 5);
    }

    #[test]
    fn a_preset_block_omits_the_inline_hint_and_does_not_confirm_it() {
        let (mut adapter, _home) = adapter(6);

        adapter.queue_unseen_instructions("thread-1");
        let block = adapter
            .pending_instructions
            .as_ref()
            .unwrap()
            .block()
            .to_owned();
        assert!(
            !block.contains("<<<CANTERLOT-INLINE-NEXT>>>"),
            "the block must not carry the hint: {block}"
        );
        assert_eq!(
            adapter
                .pending_instructions
                .as_ref()
                .unwrap()
                .seen()
                .unwrap()
                .inline_revision,
            0
        );

        settle(&mut adapter);
        assert_eq!(adapter.inline_installed, 0);
    }

    #[test]
    fn a_preset_block_keeps_a_previously_seen_matching_revision() {
        let (mut adapter, _home) = adapter(6);
        let store = adapter.seen.as_ref().unwrap().clone();
        store
            .write(
                "thread-1",
                &Seen {
                    mode: InstructionMode::Preset,
                    preset_id: None,
                    revision: 0,
                    dil_seen: true,
                    inline_revision: 6,
                },
            )
            .unwrap();
        adapter.instructions = spec(1, InstructionMode::Preset);
        adapter.inline_installed = 6;

        adapter.queue_unseen_instructions("thread-1");
        assert_eq!(
            adapter
                .pending_instructions
                .as_ref()
                .unwrap()
                .seen()
                .unwrap()
                .inline_revision,
            6
        );
        settle(&mut adapter);

        assert_eq!(
            adapter.inline_installed, 6,
            "the block neither confirms nor revokes"
        );
    }

    #[test]
    fn a_preset_block_does_not_confirm_a_different_revision() {
        let (mut adapter, _home) = adapter(6);
        let store = adapter.seen.as_ref().unwrap().clone();
        store
            .write(
                "thread-1",
                &Seen {
                    mode: InstructionMode::Preset,
                    preset_id: None,
                    revision: 0,
                    dil_seen: true,
                    inline_revision: 5,
                },
            )
            .unwrap();
        adapter.instructions = spec(1, InstructionMode::Preset);

        adapter.queue_unseen_instructions("thread-1");
        settle(&mut adapter);

        assert_eq!(adapter.inline_installed, 0);
    }

    #[test]
    fn a_new_thread_without_seen_instructions_gets_no_inline_block() {
        let (mut adapter, _home) = adapter(6);
        adapter.instructions = spec(0, InstructionMode::Clean);
        adapter.dil_hint = false;

        adapter.queue_unseen_instructions("thread-1");

        assert!(adapter.pending_instructions.is_none());
        assert_eq!(adapter.inline_installed, 0);
    }
}

#[cfg(test)]
mod turn_correlation_settings_tests {
    use super::*;
    use tempfile::TempDir;

    struct Fixture {
        adapter: CodexAdapter,
        home: TempDir,
        command: Uuid,
        seen: Seen,
        rpc_id: i64,
    }

    fn fixture() -> Fixture {
        let home = TempDir::new().unwrap();
        let mut adapter = CodexAdapter::new(
            CodexConfig::default(),
            PathBuf::from("/srv/exec"),
            Duration::from_secs(5),
        );
        adapter.effective = Some(thread::Effective {
            rollout_path: None,
            forked_from: None,
            thread_id: "thread-1".into(),
            model: "old-model".into(),
            approval_policy: json!("on-request"),
            sandbox: json!({"type": "readOnly", "networkAccess": false}),
            instruction_sources: 0,
            cli_version: "0.177.4".into(),
            cwd: Some("/srv/repo".into()),
        });
        adapter.mode = PermissionMode::ReadOnly;
        adapter.effort = Some("low".into());
        adapter.owner = thread::owner_defaults_from(&json!({}));
        adapter.seen = Some(SeenStore::beside_home(&home.path().join("codex-home")).unwrap());
        adapter.translator = Some(Translator::new("thread-1", "old-model"));
        let command = Uuid::now_v7();
        let seen = Seen {
            mode: InstructionMode::Preset,
            preset_id: None,
            revision: 9,
            dil_seen: true,
            inline_revision: 0,
        };
        let mut pending = PendingInstructions::new("synthetic").with_seen(seen);
        pending.carry(command);
        adapter.pending_instructions = Some(pending);
        let (rpc_id, _) = adapter.rpc.request("turn/start", json!({}));
        adapter.pending_turn = Some(PendingTurn {
            rpc_id,
            command_id: command,
            settings: Some(SettingsChange {
                model: Some("new-model".into()),
                effort: Some("high".into()),
                permission_mode: Some("bypass".into()),
                instructions: None,
            }),
            direct_owner_input: false,
        });
        Fixture {
            adapter,
            home,
            command,
            seen,
            rpc_id,
        }
    }

    fn assert_untouched(fixture: &Fixture) {
        let adapter = &fixture.adapter;
        assert_eq!(adapter.mode, PermissionMode::ReadOnly);
        assert_eq!(adapter.effort.as_deref(), Some("low"));
        let effective = adapter.effective.as_ref().unwrap();
        assert_eq!(effective.model, "old-model");
        assert_eq!(effective.approval_policy, json!("on-request"));
        assert_eq!(
            effective.sandbox,
            json!({"type": "readOnly", "networkAccess": false})
        );
        assert_eq!(
            adapter.pending_instructions.as_ref().unwrap().seen(),
            Some(fixture.seen)
        );
        let store = SeenStore::beside_home(&fixture.home.path().join("codex-home")).unwrap();
        assert_eq!(store.read("thread-1"), None);
    }

    fn assert_applied(fixture: &Fixture) {
        let adapter = &fixture.adapter;
        assert_eq!(adapter.mode, PermissionMode::Bypass);
        assert_eq!(adapter.effort.as_deref(), Some("high"));
        let effective = adapter.effective.as_ref().unwrap();
        assert_eq!(effective.model, "new-model");
        assert_eq!(effective.approval_policy, json!("never"));
        assert_eq!(effective.sandbox, json!({"type": "dangerFullAccess"}));
        assert!(adapter.pending_instructions.is_none());
        let store = SeenStore::beside_home(&fixture.home.path().join("codex-home")).unwrap();
        assert_eq!(store.read("thread-1"), Some(fixture.seen));
    }

    fn insert_late_result(fixture: &mut Fixture, result: RpcResult) {
        fixture.adapter.responses.insert(fixture.rpc_id, result);
    }

    #[test]
    fn late_error_after_either_contradiction_flag_does_not_commit_settings_or_seen() {
        for active_flag in [false, true] {
            let mut fixture = fixture();
            if active_flag {
                fixture.adapter.outbox.adopt("turn-old", fixture.command);
                fixture
                    .adapter
                    .translator
                    .as_mut()
                    .unwrap()
                    .begin_turn("turn-old", fixture.command);
                fixture.adapter.contradicted_turn = Some("turn-old".into());
            } else {
                fixture.adapter.contradicted_pending_command = Some(fixture.command);
            }
            insert_late_result(
                &mut fixture,
                Err(RpcError {
                    code: -32600,
                    message: "rejected".into(),
                    data: None,
                }),
            );
            fixture.adapter.settle_late_turn();
            assert_untouched(&fixture);
            assert!(fixture.adapter.pending_turn.is_none());
        }
    }

    #[test]
    fn late_mismatch_and_merged_response_do_not_commit_settings_or_seen() {
        let mut mismatch = fixture();
        mismatch.adapter.outbox.adopt("turn-A", mismatch.command);
        mismatch
            .adapter
            .translator
            .as_mut()
            .unwrap()
            .begin_turn("turn-A", mismatch.command);
        insert_late_result(
            &mut mismatch,
            Ok(json!({"turn": {"id": "turn-B", "status": "inProgress"}})),
        );
        mismatch.adapter.settle_late_turn();
        assert_untouched(&mismatch);
        assert!(mismatch.adapter.pending_turn.is_none());

        let mut merged = fixture();
        merged.adapter.outbox.on_turn_started("turn-known");
        merged.adapter.outbox.seal_announced("turn-known");
        insert_late_result(
            &mut merged,
            Ok(json!({"turn": {"id": "turn-known", "status": "inProgress"}})),
        );
        merged.adapter.settle_late_turn();
        assert_untouched(&merged);
        assert!(merged.adapter.pending_turn.is_none());

        let mut blank = fixture();
        insert_late_result(
            &mut blank,
            Ok(json!({"turn": {"id": "   ", "status": "inProgress"}})),
        );
        blank.adapter.settle_late_turn();
        assert_untouched(&blank);
        assert!(blank.adapter.pending_turn.is_none());
        assert!(blank.adapter.outbox.active().is_none());
    }

    #[test]
    fn positive_late_acceptance_paths_still_apply_settings_and_seen() {
        let mut fresh = fixture();
        insert_late_result(
            &mut fresh,
            Ok(json!({"turn": {"id": "turn-ok", "status": "inProgress"}})),
        );
        fresh.adapter.settle_late_turn();
        assert_applied(&fresh);
        assert_eq!(
            fresh.adapter.outbox.active().map(|a| a.turn_id.as_str()),
            Some("turn-ok")
        );

        let mut adopted = fixture();
        adopted.adapter.outbox.adopt("turn-A", adopted.command);
        adopted
            .adapter
            .translator
            .as_mut()
            .unwrap()
            .begin_turn("turn-A", adopted.command);
        insert_late_result(
            &mut adopted,
            Ok(json!({"turn": {"id": "turn-A", "status": "inProgress"}})),
        );
        adopted.adapter.settle_late_turn();
        assert_applied(&adopted);
        assert_eq!(
            adopted.adapter.outbox.active().map(|a| a.turn_id.as_str()),
            Some("turn-A")
        );

        let mut completed = fixture();
        completed.adapter.outbox.adopt("turn-A", completed.command);
        assert!(completed.adapter.outbox.on_turn_completed("turn-A"));
        completed.adapter.settle_late_turn();
        assert_applied(&completed);
        assert!(completed.adapter.pending_turn.is_none());
    }
}
