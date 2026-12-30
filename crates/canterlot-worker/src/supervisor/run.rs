#[path = "native_go.rs"]
mod native_go;
#[path = "native_input_readiness.rs"]
mod native_input_readiness;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use canterlot_proto::{
    goals::{GoalAction, GoalState},
    limits::{
        BLOCK_FINAL_INLINE_MAX_BYTES, IPC_CAP_GO_EXECUTION_V1, IPC_CAP_GO_NATIVE_EXECUTION_V1,
        IPC_CAP_SESSION_CATALOG_CODEX_V1, IPC_CAP_SESSION_CATALOG_OPENCODE_V1,
        IPC_CAP_SESSION_CATALOG_PI_V1, IPC_PROTOCOL_VERSION, MAX_SESSION_CATALOG_ENTRIES,
        MAX_SESSION_CATALOG_REPLY_BYTES, valid_session_catalog_name,
    },
    release::ReleaseGates,
    requests::DecisionPayload,
    worker::{
        ipc::{
            Attached, CliStarted, ControlToSupervisor, DecisionAck, DeliverAck, Exited,
            MediaResult, MediaUpload, ReceivedInput, SupervisorToControl,
            control_to_supervisor as down, supervisor_to_control as up,
        },
        v1::{
            AdapterDiagnostic, BackgroundTask as ProtoBackgroundTask, BackgroundTaskKind,
            BackgroundTaskState, BackgroundWorkChanged, BlockDelta, BlockFinal, BlockIncomplete,
            BlockMedia, BlockStarted, Command, CompactionEvent, CompactionState, CompactionStatus,
            ContextProgress, DecisionApplied, DecisionNotApplied, DecisionTransmissionStarted,
            DecisionUnconfirmed, DeliverDecision, ForkCut, GoNativeExecutionBinding, GoalChanged,
            InputAcceptanceUnconfirmed, InputAccepted, InputCancelLost, InputCancelWon,
            InputDispatchDeferred, InputRejected, InputTransmissionStarted, InputWithdrawn,
            InterruptState, InterruptStatus, JournalClosed, JournalOpened, PhaseChanged,
            PromptSuggested, RequestClosed, RequestOpened, RequestSessionCatalog, ResolvedForkCut,
            RunFinished, SessionCatalogEntryKind, SessionCatalogReply, SessionCatalogStatus,
            SessionStuck, TodoItem as ProtoTodoItem, TodoStatus as ProtoTodoStatus, TodoUpdated,
            content_block, record_body::Body,
        },
    },
};
use prost::Message as _;
use sha2::{Digest, Sha256};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{Instant, sleep_until, timeout},
};
use uuid::Uuid;

use super::{
    SupervisorError, SupervisorFaults, SupervisorSpec,
    blocks::{OpenBlock, delta_chunks},
    bounds::{
        MAX_REQUEST_ID_BYTES, bounded_background, bounded_json, bounded_record, bounded_todo,
    },
    git_facts,
    ipc::{IpcConnection, IpcServer, constant_time_eq, read_message, write_message},
    sj::Sj,
};
use crate::{
    adapter::{
        Adapter, AdapterContext, AdapterEvent, AgentCallResult, BackgroundKind, BackgroundState,
        BackgroundTask, CloseMode, CompactOutcome, DecisionOutcome, GoalCommandOutcome,
        InstructionSpec, InterruptOutcome, LimitFact, LimitWindow, LocalFile, MediaSource, Phase,
        SessionCatalogHandle, SettingsChange, StartSpec, SteerOutcome, TodoStatus, Transmission,
        TransmitOutcome, frame_names, registry_with, session_catalog_refusal,
    },
    attachments::NativeAttachments,
    containment::{Containment, ContainmentError, Member, Termination, TreeContainment},
    machine::share::{self, Prepared as PreparedShare, ShareError},
    media::{self, Prepared, Skip},
};

/// Сообщений управления, ждущих разбора: медленный цикл притормаживает чтение IPC,
/// а не копит их в памяти без предела.
const CONTROL_QUEUE: usize = 64;
/// Картинки в подготовке и ожидании загрузки на одно исполнение; сверх этого событие пропускается.
const MAX_PENDING_MEDIA: usize = 32;
/// Период уборки зомби усыновлённых процессов: они занимают лимит процессов владельца.
const ORPHAN_REAP_PERIOD: Duration = Duration::from_secs(30);
/// Как редко сигнал жизни хода (размышление без текста, повтор запроса) пишется в журнал.
const PROGRESS_REEMIT: Duration = Duration::from_secs(30);
/// Сколько текст дельт копится в памяти открытого блока, прежде чем уйти в журнал.
/// Предел держит задержку появления текста у владельца, размер — память блока.
const DELTA_FLUSH_INTERVAL: Duration = Duration::from_millis(100);
/// Порог, после которого накопленный текст пишется, не дожидаясь срока.
const DELTA_FLUSH_BYTES: usize = 2 * 1024;
/// Подготовка файла и ожидание очереди: срок не должен истекать, пока передача
/// ждёт за другой загрузкой, поэтому здесь отдельный щедрый запас.
const SHARE_QUEUE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Передача файла: базовый срок и время на размер, крупный файл не обрывается.
const SHARE_TRANSFER_BASE: Duration = Duration::from_secs(60);
const SHARE_TRANSFER_PER_MIB: Duration = Duration::from_secs(2);
const SHARE_TRANSFER_MAX: Duration = Duration::from_secs(15 * 60);

/// Срок одного запроса каталога исполнения: абсолютный от приёма, не
/// продлевается очередным опросом ручки и не превышает десяти секунд.
const SESSION_CATALOG_TIMEOUT: Duration = Duration::from_secs(10);

/// Один принятый запрос каталога: живёт только в памяти, в журнал не пишется
/// и предзаписанного повтора после переподключения не получает.
struct PendingSessionCatalog {
    /// Соединение, с которого пришёл запрос: ответ уходит только ему.
    conn_id: u64,
    request: RequestSessionCatalog,
    handle: SessionCatalogHandle,
    deadline: Instant,
    /// Процесс CLI на момент приёма: замена делает снимок чужим.
    started_pid: u32,
    started_ticks: u64,
}

fn share_transfer_timeout(size: u64) -> Duration {
    let mib = u32::try_from(size / (1024 * 1024)).unwrap_or(u32::MAX);
    SHARE_TRANSFER_BASE
        .saturating_add(SHARE_TRANSFER_PER_MIB.saturating_mul(mib))
        .min(SHARE_TRANSFER_MAX)
}

struct MediaJob {
    media_id: Uuid,
    block_id: Uuid,
    source: MediaSource,
}

/// Очередь картинок: загружается одна за раз через управляющую службу; ссылка `BlockMedia`
/// пишется в SJ только после ответа хаба о надёжной публикации.
#[derive(Default)]
struct MediaQueue {
    preparing: usize,
    ready: VecDeque<Prepared>,
    inflight: Option<Uuid>,
}

struct ShareJob {
    share_id: Uuid,
    call_id: Uuid,
    block_id: Uuid,
    path: PathBuf,
    /// Рабочий каталог сессии: вне него отдаются только файлы из временных каталогов.
    workdir: Option<PathBuf>,
    title: String,
    note: String,
    /// Ход, в котором модель вызвала `share_file`: блок файла встаёт в него же.
    turn: Option<Uuid>,
}

struct PendingShare {
    call_id: Uuid,
    block_id: Uuid,
    turn: Option<Uuid>,
    prepared: PreparedShare,
}

/// Очередь файлов владельцу: читается и загружается по одному, блок и ссылка
/// появляются только после ответа хаба о надёжной публикации.
#[derive(Default)]
struct ShareQueue {
    preparing: usize,
    ready: VecDeque<PendingShare>,
    inflight: Option<Uuid>,
    /// Недавно истёкшие в полёте: поздний ответ хаба «сохранено» ещё должен
    /// связать вложение с блоком, иначе оно останется сиротой.
    expired: HashMap<Uuid, (PendingShare, Instant)>,
}

#[allow(clippy::large_enum_variant)]
enum Control {
    // Локальный запрос выполняется в той же очереди, что отмена и замена IPC.
    #[cfg(all(test, feature = "test-seams"))]
    ReconcileNativeInput {
        attachment: u64,
        journal: Uuid,
        delivery: Box<canterlot_proto::worker::ipc::GoNativeInputDelivery>,
        reply: tokio::sync::oneshot::Sender<native_input_readiness::InputDecision>,
    },
    Message(u64, ControlToSupervisor),
    Closed(u64),
}

struct Conn {
    tx: mpsc::Sender<SupervisorToControl>,
    attached: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputState {
    Queued,
    Transmitting,
    Done,
    Cancelled,
    Withdrawn,
}

struct CommittedInput {
    transmission: Transmission,
    direct_owner_input: bool,
    merge_branches: Vec<String>,
    late_facts: Option<super::evidence::TransmittedFacts>,
    binding: TransmissionBinding,
}

enum TransmissionBinding {
    Ordinary,
    Managed {
        proposed: Option<canterlot_proto::worker::v1::GoExecutionBinding>,
        switching: bool,
    },
    Native {
        proposed: Box<GoNativeExecutionBinding>,
        switching: bool,
        attachments: NativeAttachments,
    },
}

struct Input {
    state: InputState,
    text: String,
    accepted: bool,
    files: Vec<LocalFile>,
    settings: Option<SettingsChange>,
    /// Ветки делегатов для пробы слияния на конец хода этого ввода (`git_merge_probe_v1`).
    merge_branches: Vec<String>,
    /// Обычный прямой ввод владельца для Codex multiple-choice (`codex_multiple_choice_v1`).
    direct_owner_input: bool,
    /// Предложенная привязка именованного ввода; действующей становится только
    /// после подтверждения приёма, а не при постановке в очередь.
    native_binding: Option<GoNativeExecutionBinding>,
    native_steer: bool,
    go_binding: Option<canterlot_proto::worker::v1::GoExecutionBinding>,
}

#[derive(Clone)]
enum StopCause {
    User {
        force: bool,
    },
    StartCancelled,
    StartFailed,
    /// Нативный форк ветки не создался до передачи первого ввода: хаб повторит ветку
    /// текстом, а исполнение закроется причиной `fork_failed`.
    ForkFailed,
    /// Codex оставил в своей базе незавершённый перенос sqlite: запуск без
    /// вмешательства владельца больше не пройдёт.
    CodexStateBackfillStuck,
    InvalidInstructions,
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
    },
    ProtocolIncompatible,
    AuthRequired,
    /// Подписка OpenCode Go не активна: вход в порядке, а ход без оплаты не пройдёт.
    ProviderGoAccess,
    /// Модель недоступна в регионе аккаунта: вход в порядке, поможет другая модель или регион.
    ProviderRegion,
    /// Провайдер отключил организацию или аккаунт: вход заново не поможет, нужна апелляция.
    ProviderAccountDisabled,
    /// Подписка или оплата блокируют ход: вход заново не поможет, подписку надо продлить.
    ProviderBilling,
    CliIncompatible,
    ContextExhausted,
    /// Журнал исполнения не пишется: вывод CLI сохранять некуда.
    StorageFailure,
    /// Машина выключается (`PrepareForShutdown`): сессию продолжит следующий ввод.
    MachineShutdown,
}

struct StopState {
    cause: StopCause,
    force: bool,
    closed: bool,
    next_round: Instant,
    survivors_reported: usize,
    /// Срок мягкой остановки перед выключением: после него остановка идёт как
    /// принудительная, чтобы итог успел в журнал до SIGKILL от systemd.
    escalate_at: Option<Instant>,
}

/// Сколько от срока выключения оставить на принудительное добивание и запись итога.
const SHUTDOWN_KILL_RESERVE: Duration = Duration::from_millis(500);
/// Ожидание после SIGTERM при остановке перед выключением вместо `stop_grace`: на всё
/// у logind по умолчанию 5 секунд.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

enum Lifecycle {
    Starting,
    Running,
    Stopping(StopState),
    Draining { outcome: String },
}

struct Supervisor {
    spec: SupervisorSpec,
    exec_dir: PathBuf,
    secret: Vec<u8>,
    sj: Sj,
    /// Журнал уже отказал при отправке, и об этом сказано в логе: серия отказов
    /// пишется один раз, а не на каждую попытку.
    ship_stalled: bool,
    containment: Arc<dyn Containment>,
    faults: SupervisorFaults,
    pid: u32,
    start_ticks: u64,
    adapter: Option<Box<dyn Adapter>>,
    adapter_exited: bool,
    start_attempted: bool,
    started: Option<CliStarted>,
    ready: bool,
    lifecycle: Lifecycle,
    /// Адаптер на время `close`: цикл продолжает обслуживать поток и команды.
    closing: Option<JoinHandle<Box<dyn Adapter>>>,
    terminate: Option<JoinHandle<Result<Termination, ContainmentError>>>,
    inputs: HashMap<(Uuid, u32), Input>,
    queue: VecDeque<(Uuid, u32)>,
    transmitted: HashSet<Uuid>,
    cancel_marks: HashMap<Uuid, u32>,
    reported: HashSet<(Uuid, u32, &'static str)>,
    /// Влитые вводы, доказательство которых ещё не пришло. Значение — начало
    /// простоя после конца хода; `None` — ход ещё идёт.
    pending_steers: HashMap<(Uuid, u32), Option<Instant>>,
    /// Сколько простой после конца хода ждёт доказательства вливания.
    steer_grace: Duration,
    active_turn: Option<Uuid>,
    /// Команда, которой приписан идущий запуск без ввода.
    adopted_turn: Option<Uuid>,
    turn_started: Option<Instant>,
    pilot_v1: bool,
    todo_v1: bool,
    compact_v1: bool,
    send_now_v1: bool,
    background_v1: bool,
    mcp_servers_v1: bool,
    session_tools_v1: bool,
    /// Хаб включил подсказки и знает запись `PromptSuggested`.
    prompt_suggestions: bool,
    /// Ревизия согласия, которую запуск вправе установить; ноль — инструкции нет.
    inline_suggestion_revision: u64,
    /// Ввод хода, после которого CLI может прислать подсказку; передача следующего ввода
    /// его снимает, и запоздавшая подсказка прошлого хода уже не пишется.
    suggestion_turn: Option<Uuid>,
    /// HEAD рабочего каталога на конец прошлого хода (или на старт CLI).
    git_head: Option<String>,
    /// CLI не стало посреди хода: конца хода с фактами git уже не будет.
    turn_cut: bool,
    /// Факты git оборванного хода для конечного состояния; сняты, когда группа опустела.
    terminal_git: Option<canterlot_proto::worker::v1::GitFacts>,
    /// Ветки, о слиянии которых хаб спросил вместе с вводом идущего хода.
    turn_merge_branches: Vec<String>,
    background_drop_reported: bool,
    /// Потерю списка задач без возможности хаба показываем один раз, а не на каждое обновление.
    todo_drop_reported: bool,
    provider: String,
    /// Харнесс запуска: имя в точке разреза и в решении о форке.
    harness: String,
    /// Соединение объявило нативный форк для этого харнесса: только тогда считаются
    /// точки разреза и существует исход `fork_failed`.
    fork_at_v1: bool,
    /// Старт ветки по рецепту, первый ввод ещё не принят: до приёма форк одноразовый.
    fork_pending: bool,
    /// Первый ввод нативной ветки принят: дальше продолжается своя родная сессия.
    fork_accepted: bool,
    /// Первой доставке ветки ещё нужно сказать агенту новый рабочий каталог.
    fork_workdir_note: bool,
    open_blocks: BTreeMap<Uuid, OpenBlock>,
    /// Срок сброса накопленного текста дельт: ближайшее время, к которому его надо записать.
    delta_deadline: Option<Instant>,
    /// Последняя записанная фаза и время последней записи прогресса: по ним редкий
    /// сигнал жизни хода повторяет фазу, не двигая её отметку на хабе.
    last_phase: Option<PhaseChanged>,
    last_progress_record: Option<Instant>,
    known_interrupts: HashSet<(String, u32)>,
    known_goals: HashSet<(String, u32)>,
    pending_interrupts: Vec<(String, u32)>,
    known_compactions: HashSet<(String, u32)>,
    /// Сжатие принято адаптером, итог придёт событием.
    pending_compaction: Option<(String, u32)>,
    /// Открытый эпизод сжатия для durable ленты: `id` делят старт и финиш, повторный
    /// старт эпизода не дублирует, повторный финиш после закрытия ignored.
    compaction_episode: Option<(Uuid, bool)>,
    interrupted: bool,
    aborting_turn: bool,
    /// Вызовы инструментов агента в ожидании ответа хаба: срок ответа.
    agent_calls: HashMap<Uuid, Instant>,
    conns: HashMap<u64, Conn>,
    attached: Option<u64>,
    /// Неизвестное сообщение IPC уже названо в журнале: дальше молча.
    unknown_ipc_logged: bool,
    backlog_logged: bool,
    next_conn: u64,
    attach_deadline: Option<Instant>,
    workdir: Option<PathBuf>,
    /// Репозиторий-источник изолированной копии, как его назвал хаб.
    source_workdir: Option<PathBuf>,
    media: MediaQueue,
    media_jobs: mpsc::UnboundedSender<MediaJob>,
    shares: ShareQueue,
    share_jobs: mpsc::UnboundedSender<ShareJob>,
    /// Журнал исполнения не пишется: когда повторить запись.
    storage_retry: Option<Instant>,
    /// Неподтверждённые решения, запросы которых адаптер может ещё держать
    /// у себя: журнал их уже закрыл, но конец хода обязан снять их отказом,
    /// как открытые. Живёт отдельно от SJ и переживает его чистку.
    unconfirmed_cleanups: BTreeSet<String>,
    /// Выпускные рубильники: в бою всегда [`ReleaseGates::RELEASE`].
    release: ReleaseGates,
    /// Стартовая неизменяемая привязка именованного исполнения Go.
    go_start_binding: Option<canterlot_proto::worker::v1::GoExecutionBinding>,
    /// Действующая подтверждённая привязка того же исполнения: модель и цена
    /// меняются только принятым вводом, стартовая строка остаётся закреплением.
    go_effective_binding: Option<canterlot_proto::worker::v1::GoExecutionBinding>,
    /// Неподтверждённая передача смены модели/цены блокирует новые именованные
    /// вводы до позднего доказательства или конца исполнения.
    go_switch_blocked: bool,
    /// Команда именованного запуска для идемпотентного повтора.
    go_start_command: Option<String>,
    /// Этот процесс уже заявлен именованным путём: обычный запуск и ввод
    /// в него не принимаются даже при повреждённых или подсунутых конвертах.
    named_only: bool,
    native_go: native_go::NativeGo,
    input_readiness: native_input_readiness::InputReadiness,
    #[cfg(feature = "test-seams")]
    input_audit: native_input_readiness::InputAudit,
    #[cfg(test)]
    native_test_adapter: Option<(Box<dyn Adapter>, crate::adapter::Support)>,
    /// Единственный принятый запрос каталога исполнения, ждущий адаптера.
    pending_catalog: Option<PendingSessionCatalog>,
    /// Срок этого запроса: в бою всегда [`SESSION_CATALOG_TIMEOUT`].
    session_catalog_timeout: Duration,
    /// Доверенный контекст публикации поздней точки разреза (#264): в бою его
    /// пока некому передать, поэтому всегда `None` и путь инертен. Включается
    /// только явным тестовым контекстом запуска, никогда — конфигом или env.
    late_fork: Option<super::evidence::LateForkContext>,
    /// Снимки переданных представлений по `(команда, попытка)`: снимаются в
    /// момент передачи, когда текст ещё целый; без них обычность ввода к
    /// концу хода уже не доказать. Держится не больше одного eligible хода:
    /// запись — только после принятого исхода передачи, всё остальное чистится.
    late_transmitted: HashMap<(Uuid, u32), super::evidence::TransmittedFacts>,
    /// Команды активных ходов, в которые вливали другой ввод: ход смешанный,
    /// доказательство ему не принадлежит.
    late_spoiled: HashSet<Uuid>,
}

/// Как часто повторяется запись журнала, пока хранилище отказывает.
const STORAGE_RETRY: Duration = Duration::from_secs(2);

/// Сколько простой после конца хода ждёт доказательства вливания, прежде чем
/// приём будет назван неподтверждённым: обычно новый ход стартует сразу.
const STEER_IDLE_GRACE: Duration = Duration::from_secs(30);

/// Возможности IPC в `Attached`: выпуск объявляет именованное исполнение Go и
/// не объявляет отложенный каталог навыков; тестовый набор открывает каталог.
fn attached_ipc_capabilities(release: ReleaseGates) -> Vec<String> {
    canterlot_proto::limits::IPC_CAPABILITIES
        .iter()
        .filter(|capability| {
            (release.project_skills_catalog()
                || (**capability != IPC_CAP_SESSION_CATALOG_CODEX_V1
                    && **capability != IPC_CAP_SESSION_CATALOG_PI_V1
                    && **capability != IPC_CAP_SESSION_CATALOG_OPENCODE_V1))
                && (release.go_execution() || **capability != IPC_CAP_GO_EXECUTION_V1)
                && (release.go_native_execution() || **capability != IPC_CAP_GO_NATIVE_EXECUTION_V1)
        })
        .copied()
        .chain(native_input_readiness::advertised_capability(release))
        .map(str::to_owned)
        .collect()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

fn checksum(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn input_with_fork_workdir_note(workdir: Option<&Path>, text: &str) -> String {
    let workdir = workdir.map(Path::to_string_lossy).unwrap_or_default();
    format!(
        "[canterlot] This branch runs in a new working copy at {workdir}. Paths in the inherited history refer to the original copy.\n\n{text}"
    )
}

fn snake<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// Форма ответа адаптера целиком: статус известен, у готового ответа —
/// канонический снимок, не больше предела строк, уникальные канонические
/// ключи выбора, только вид проектного навыка запрошенного харнесса и
/// подписи по тем же строгим правилам (без путей); у отказа снимка и строк
/// нет. Точное совпадение запроса проверяет вызывающий.
fn valid_session_catalog_reply(reply: &SessionCatalogReply, harness: &str) -> bool {
    use crate::adapter::codex::catalog::canonical_uuid;
    if reply.encoded_len() > MAX_SESSION_CATALOG_REPLY_BYTES
        || reply.entries.len() > MAX_SESSION_CATALOG_ENTRIES
    {
        return false;
    }
    let expected_kind = match harness {
        "codex" => SessionCatalogEntryKind::CodexProjectSkill as i32,
        "pi" => SessionCatalogEntryKind::PiProjectSkill as i32,
        "opencode" => SessionCatalogEntryKind::OpencodeProjectSkill as i32,
        _ => return false,
    };
    if reply.status == SessionCatalogStatus::Ready as i32 {
        if !canonical_uuid(&reply.snapshot_id) {
            return false;
        }
        let mut selections = HashSet::with_capacity(reply.entries.len());
        reply.entries.iter().all(|entry| {
            canonical_uuid(&entry.selection_id)
                && selections.insert(entry.selection_id.clone())
                && entry.kind == expected_kind
                && valid_session_catalog_name(&entry.name)
        })
    } else if reply.status == SessionCatalogStatus::Unavailable as i32
        || reply.status == SessionCatalogStatus::Busy as i32
    {
        reply.snapshot_id.is_empty() && reply.entries.is_empty()
    } else {
        false
    }
}

fn diagnostic_fact(
    execution_id: String,
    kind: &str,
    event_type: &str,
    required: bool,
    field_names: &[String],
) -> AdapterDiagnostic {
    let mut fact = AdapterDiagnostic {
        execution_id,
        kind: if required {
            "unknown_required_event"
        } else {
            "unknown_optional_event"
        }
        .into(),
        event_type: diagnostic_event_type(kind, event_type),
        field_names: field_names.to_vec(),
    };
    canterlot_proto::diagnostics::sanitize(&mut fact);
    fact
}

/// Настоящее имя кадра хранится только там, где адаптер кладёт его в `event_type`.
fn diagnostic_event_type(kind: &str, event_type: &str) -> String {
    safe_event_type(
        if matches!(
            kind,
            "unknown_event"
                | "provider_failure"
                | "unknown_notification"
                | "unsupported_server_request"
                | "unsupported_elicitation"
                | "unparsed_event"
        ) && !event_type.is_empty()
        {
            event_type
        } else {
            kind
        },
    )
}

fn safe_event_type(raw: &str) -> String {
    frame_names::safe_name(raw)
}

fn input_text(command: &canterlot_proto::worker::v1::Command) -> Option<String> {
    let content = match &command.kind {
        Some(canterlot_proto::worker::v1::command::Kind::DeliverInput(input)) => &input.content,
        Some(canterlot_proto::worker::v1::command::Kind::SteerInput(steer)) => &steer.content,
        Some(canterlot_proto::worker::v1::command::Kind::GoInput(go)) => {
            &go.input.as_ref()?.content
        }
        Some(canterlot_proto::worker::v1::command::Kind::GoNativeInput(go)) => {
            &go.input.as_ref()?.content
        }
        Some(canterlot_proto::worker::v1::command::Kind::GoSteer(go)) => {
            &go.steer.as_ref()?.content
        }
        Some(canterlot_proto::worker::v1::command::Kind::GoNativeSteer(go)) => {
            &go.steer.as_ref()?.content
        }
        _ => return None,
    };
    Some(
        content
            .iter()
            .filter_map(|block| {
                block.block.as_ref().and_then(|block| match block {
                    content_block::Block::Text(text) => Some(text.text.as_str()),
                    content_block::Block::Attachment(_) => None,
                })
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn input_settings(
    command: &canterlot_proto::worker::v1::Command,
) -> Result<Option<SettingsChange>, crate::adapter::InstructionError> {
    let settings = match &command.kind {
        Some(canterlot_proto::worker::v1::command::Kind::DeliverInput(input)) => {
            input.settings.as_ref()
        }
        Some(canterlot_proto::worker::v1::command::Kind::SteerInput(steer)) => {
            steer.settings.as_ref()
        }
        Some(canterlot_proto::worker::v1::command::Kind::GoInput(go)) => {
            go.input.as_ref().and_then(|input| input.settings.as_ref())
        }
        Some(canterlot_proto::worker::v1::command::Kind::GoNativeInput(go)) => {
            go.input.as_ref().and_then(|input| input.settings.as_ref())
        }
        Some(canterlot_proto::worker::v1::command::Kind::GoSteer(go)) => {
            go.steer.as_ref().and_then(|steer| steer.settings.as_ref())
        }
        Some(canterlot_proto::worker::v1::command::Kind::GoNativeSteer(go)) => {
            go.steer.as_ref().and_then(|steer| steer.settings.as_ref())
        }
        _ => None,
    };
    settings
        .map(|settings| {
            Ok::<_, crate::adapter::InstructionError>(SettingsChange {
                model: (!settings.model.is_empty()).then(|| settings.model.clone()),
                effort: (!settings.effort.is_empty()).then(|| settings.effort.clone()),
                permission_mode: (!settings.permission_mode.is_empty())
                    .then(|| settings.permission_mode.clone()),
                instructions: settings
                    .instructions
                    .as_ref()
                    .map(|preset| InstructionSpec::from_proto(Some(preset)))
                    .transpose()?,
            })
        })
        .transpose()
}

pub(super) async fn run(exec_dir: PathBuf) -> Result<ExitCode, SupervisorError> {
    let (spec, secret) = super::load(&exec_dir)?;
    match rustix::process::setsid() {
        Ok(_) | Err(rustix::io::Errno::PERM) => {}
        Err(error) => return Err(std::io::Error::from(error).into()),
    }
    let containment: Arc<dyn Containment> = Arc::new(TreeContainment::marked_with_agent_nice(
        spec.execution_id.to_string(),
        spec.agent_nice,
    )?);
    crate::containment::write_group_file(&exec_dir, &[])?;
    let sj = Sj::create(&exec_dir)?;
    let recovered = sj.last_seq() > 0;
    let lifecycle = sj
        .closed_reason()
        .map_or(Lifecycle::Starting, |outcome| Lifecycle::Draining {
            outcome,
        });
    let socket = spec
        .ipc_socket
        .clone()
        .unwrap_or_else(|| exec_dir.join("ipc.sock"));
    let server =
        IpcServer::bind_socket(&socket, secret.clone(), rustix::process::getuid().as_raw()).await?;
    let pid = std::process::id();
    let start_ticks = crate::containment::start_ticks(pid)?;
    #[cfg(feature = "test-seams")]
    let release = if std::env::var_os("CANTERLOT_TEST_SEAMS_GO_NATIVE_EXECUTION").as_deref()
        == Some(std::ffi::OsStr::new("1"))
    {
        ReleaseGates::tests_with_go_native_execution()
    } else if std::env::var_os("CANTERLOT_TEST_SEAMS_GO_EXECUTION").as_deref()
        == Some(std::ffi::OsStr::new("1"))
    {
        ReleaseGates::tests_with_go_execution()
    } else {
        ReleaseGates::RELEASE
    };
    #[cfg(not(feature = "test-seams"))]
    let release = ReleaseGates::RELEASE;
    let (media_jobs, prepared) = media_preparer(exec_dir.clone());
    let (share_jobs, share_prepared) = share_preparer(exec_dir.clone());
    let mut supervisor = Supervisor {
        attach_deadline: Some(Instant::now() + spec.timers.attach_wait),
        spec,
        exec_dir,
        secret,
        sj,
        ship_stalled: false,
        containment: containment.clone(),
        faults: SupervisorFaults::from_env(),
        pid,
        start_ticks,
        adapter: None,
        adapter_exited: false,
        start_attempted: recovered,
        started: None,
        ready: false,
        lifecycle,
        closing: None,
        terminate: None,
        inputs: HashMap::new(),
        queue: VecDeque::new(),
        transmitted: HashSet::new(),
        cancel_marks: HashMap::new(),
        reported: HashSet::new(),
        pending_steers: HashMap::new(),
        steer_grace: STEER_IDLE_GRACE,
        active_turn: None,
        adopted_turn: None,
        turn_started: None,
        pilot_v1: false,
        todo_v1: false,
        mcp_servers_v1: false,
        compact_v1: false,
        send_now_v1: false,
        background_v1: false,
        session_tools_v1: false,
        prompt_suggestions: false,
        inline_suggestion_revision: 0,
        suggestion_turn: None,
        git_head: None,
        turn_cut: false,
        terminal_git: None,
        turn_merge_branches: Vec::new(),
        background_drop_reported: false,
        todo_drop_reported: false,
        provider: String::new(),
        harness: String::new(),
        fork_at_v1: false,
        fork_pending: false,
        fork_accepted: false,
        fork_workdir_note: false,
        open_blocks: BTreeMap::new(),
        delta_deadline: None,
        last_phase: None,
        last_progress_record: None,
        known_interrupts: HashSet::new(),
        known_goals: HashSet::new(),
        pending_interrupts: Vec::new(),
        known_compactions: HashSet::new(),
        pending_compaction: None,
        compaction_episode: None,
        interrupted: false,
        aborting_turn: false,
        agent_calls: HashMap::new(),
        conns: HashMap::new(),
        attached: None,
        unknown_ipc_logged: false,
        backlog_logged: false,
        next_conn: 0,
        workdir: None,
        source_workdir: None,
        media: MediaQueue::default(),
        media_jobs,
        shares: ShareQueue::default(),
        share_jobs,
        storage_retry: None,
        unconfirmed_cleanups: BTreeSet::new(),
        release,
        go_start_binding: None,
        go_effective_binding: None,
        go_switch_blocked: false,
        go_start_command: None,
        named_only: false,
        native_go: Default::default(),
        input_readiness: Default::default(),
        #[cfg(feature = "test-seams")]
        input_audit: Default::default(),
        #[cfg(test)]
        native_test_adapter: None,
        pending_catalog: None,
        session_catalog_timeout: SESSION_CATALOG_TIMEOUT,
        // Продуктивная привязка контекста появится с доверенным launch
        // context от слоя exec; до неё публикация поздней точки выключена.
        late_fork: None,
        late_transmitted: HashMap::new(),
        late_spoiled: HashSet::new(),
    };
    if !recovered {
        supervisor.record(Body::JournalOpened(JournalOpened {
            execution_id: supervisor.spec.execution_id.to_string(),
            generation: supervisor.spec.generation,
            supervisor_protocol_version: IPC_PROTOCOL_VERSION,
        }))?;
        supervisor.state_record("starting", "", "", false)?;
    }
    while supervisor.faults.attach_held() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    tracing::info!(execution_id = %supervisor.spec.execution_id, journal_id = %supervisor.sj.journal_id(), "supervisor started");
    match supervisor
        .event_loop(server, prepared, share_prepared)
        .await
    {
        Ok(code) => Ok(code),
        Err(error) => {
            tracing::error!(error_kind = ?std::mem::discriminant(&error), "supervisor failed");
            let _ = containment.terminate(Duration::from_millis(200)).await;
            Err(error)
        }
    }
}

/// Подготовка картинок по одной в порядке событий: чтение источника сразу, копия, SHA-256.
fn media_preparer(
    exec_dir: PathBuf,
) -> (
    mpsc::UnboundedSender<MediaJob>,
    mpsc::UnboundedReceiver<Result<Prepared, Skip>>,
) {
    let (jobs, mut queue) = mpsc::unbounded_channel::<MediaJob>();
    let (done, prepared) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(job) = queue.recv().await {
            let dir = exec_dir.clone();
            let result = tokio::task::spawn_blocking(move || {
                media::prepare(&dir, job.media_id, job.block_id, job.source)
            })
            .await
            .unwrap_or(Err(Skip::Unreadable));
            if done.send(result).is_err() {
                break;
            }
        }
    });
    (jobs, prepared)
}

type SharePrepared = Result<(ShareJob, PreparedShare), (ShareJob, ShareError)>;

fn share_preparer(
    exec_dir: PathBuf,
) -> (
    mpsc::UnboundedSender<ShareJob>,
    mpsc::UnboundedReceiver<SharePrepared>,
) {
    let (jobs, mut queue) = mpsc::unbounded_channel::<ShareJob>();
    let (done, prepared) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(job) = queue.recv().await {
            let dir = exec_dir.clone();
            let (path, title, note) = (job.path.clone(), job.title.clone(), job.note.clone());
            let workdir = job.workdir.clone();
            let share_id = job.share_id;
            let result = tokio::task::spawn_blocking(move || {
                share::prepare(&dir, share_id, &path, title, note, workdir.as_deref())
            })
            .await
            .unwrap_or(Err(ShareError::Unreadable));
            let sent = match result {
                Ok(prepared) => done.send(Ok((job, prepared))),
                Err(error) => done.send(Err((job, error))),
            };
            if sent.is_err() {
                break;
            }
        }
    });
    (jobs, prepared)
}

/// Просмотр /proc — вне цикла супервизора.
async fn reap_orphans(containment: Arc<dyn Containment>) {
    let mut tick =
        tokio::time::interval_at(Instant::now() + ORPHAN_REAP_PERIOD, ORPHAN_REAP_PERIOD);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let containment = containment.clone();
        let _ = tokio::task::spawn_blocking(move || containment.reap_orphans()).await;
    }
}

/// Снимок участников раз в `period`: он находит потомков, потерявших метку группы.
async fn record_group(containment: Arc<dyn Containment>, exec_dir: PathBuf, period: Duration) {
    let mut tick = tokio::time::interval_at(Instant::now() + period, period);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let (containment, dir) = (containment.clone(), exec_dir.clone());
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(members) = containment.observed() {
                let _ = crate::containment::write_group_file(&dir, &members);
            }
        })
        .await;
    }
}

async fn adapter_event(adapter: &mut Option<Box<dyn Adapter>>, gone: bool) -> AdapterEvent {
    match adapter {
        Some(adapter) if !gone => adapter.next_event().await,
        _ => std::future::pending().await,
    }
}

/// Сколько готовых событий адаптера охрана interrupt разбирает до решения.
const GUARD_DRAIN_BUDGET: usize = 64;

async fn ready_adapter_event(adapter: &mut Option<Box<dyn Adapter>>) -> Option<AdapterEvent> {
    let adapter = adapter.as_mut()?;
    let mut event = adapter.next_event();
    std::future::poll_fn(|cx| {
        std::task::Poll::Ready(match event.as_mut().poll(cx) {
            std::task::Poll::Ready(event) => Some(event),
            std::task::Poll::Pending => None,
        })
    })
    .await
}

async fn close_result(
    handle: &mut Option<JoinHandle<Box<dyn Adapter>>>,
) -> Result<Box<dyn Adapter>, tokio::task::JoinError> {
    match handle {
        Some(handle) => handle.await,
        None => std::future::pending().await,
    }
}

async fn terminate_result(
    handle: &mut Option<JoinHandle<Result<Termination, ContainmentError>>>,
) -> Result<Result<Termination, ContainmentError>, tokio::task::JoinError> {
    match handle {
        Some(handle) => handle.await,
        None => std::future::pending().await,
    }
}

/// Ветка цикла для принятого запроса каталога: просыпается от отправителя
/// ручки, а не от событий адаптера, и не занимает насос событий ожиданием.
/// Готовность ручка кэширует сама, поэтому проигравшая ветка ответ не теряет.
async fn catalog_reply_ready(pending: &mut Option<PendingSessionCatalog>) {
    std::future::poll_fn(|cx| match pending.as_mut() {
        Some(pending) => pending.handle.poll_ready(cx),
        None => std::task::Poll::Pending,
    })
    .await
}

/// Хаб подтвердил корень Codex multiple-choice; старое сопровождение поле не знает,
/// а форк, боковая копия и делегированный запуск права не получают даже с флагом.
fn multiple_choice_scope(start: &canterlot_proto::worker::ipc::StartCli) -> bool {
    start.multiple_choice_root
        && start.profile == "codex"
        && !start.isolate_mcp
        && start.canterlot_mcp != "side"
        && start.fork_recipe.is_none()
        && start.fork_from_native.is_empty()
}

impl Supervisor {
    fn limit_reached(&self, window: LimitWindow, resets_at_ms: Option<u64>, model: String) -> Body {
        Body::LimitReached(canterlot_proto::worker::v1::LimitReached {
            execution_id: self.spec.execution_id.to_string(),
            provider: self.provider.clone(),
            window: window.into(),
            resets_at_ms: resets_at_ms.unwrap_or(0),
            input_command_id: self
                .active_turn
                .map(|id| id.to_string())
                .unwrap_or_default(),
            account: self.spec.limit_account(&self.provider).into(),
            model,
        })
    }

    fn record(&mut self, mut body: Body) -> Result<u64, SupervisorError> {
        if let Body::AdapterDiagnostic(fact) = &mut body {
            canterlot_proto::diagnostics::sanitize(fact);
        }
        if canterlot_proto::is_stream_progress(&body) {
            self.last_progress_record = Some(Instant::now());
        }
        self.sj.append(bounded_record(self.spec.execution_id, body))
    }

    /// Точка разреза для квитанции принятия: точка адаптера, привязанная к исполнению,
    /// родной сессии и харнессу. Нет точки (влитый ввод, первое сообщение сессии,
    /// харнесс без нативного форка) — поля нет.
    fn fork_cut(&self, command_id: Uuid) -> Option<ForkCut> {
        let cut = self.adapter.as_ref()?.fork_cut(command_id)?;
        let native_session_id = self
            .started
            .as_ref()
            .map(|started| started.native_conversation_id.clone())
            .filter(|native| !native.is_empty())?;
        Some(ForkCut {
            harness: self.harness.clone(),
            execution_id: self.spec.execution_id.to_string(),
            native_session_id,
            cut,
        })
    }

    /// Квитанция принятия с точкой разреза, если она известна. Принятие первого ввода
    /// ветки расходует рецепт: дальше запуск продолжает свою родную сессию.
    fn input_accepted(&mut self, command_id: String, attempt: u32) -> InputAccepted {
        let cut = self
            .fork_at_v1
            .then(|| Uuid::parse_str(&command_id).ok())
            .flatten()
            .and_then(|id| self.fork_cut(id));
        if cut.is_some() || self.fork_pending {
            self.fork_pending = false;
            self.fork_accepted = true;
        }
        InputAccepted {
            command_id,
            dispatch_attempt: attempt,
            machine_time_ms: now_ms(),
            fork_cut: cut,
        }
    }

    /// Записать снимок принятой передачи: держится только текущий eligible
    /// ход, прежние снимки и пометки испорченных ходов чистятся здесь же.
    fn record_late_transmitted(
        &mut self,
        key: (Uuid, u32),
        facts: Option<super::evidence::TransmittedFacts>,
    ) {
        let Some(facts) = facts else { return };
        self.late_transmitted
            .retain(|candidate, _| *candidate == key);
        self.late_spoiled.retain(|command| *command == key.0);
        self.late_transmitted.insert(key, facts);
    }

    /// Влитый или неподтверждённый ввод испортило текущий активный ход:
    /// доказательство устоявшегося хода ему не принадлежит.
    fn spoil_active_turn(&mut self) {
        if self.late_fork.is_some()
            && let Some(active) = self.active_turn
        {
            self.late_spoiled.insert(active);
        }
    }

    /// Поздняя точка разреза завершающегося хода: одноразовое доказательство
    /// адаптера потребляется здесь ровно один раз, до записи финала. Без
    /// контекста или без адаптера доказательство не трогается вовсе; с
    /// контекстом любой промах означает отсутствие точки, а не сочинение её
    /// заново. Снимки передачи этого ввода после попытки удаляются: второй
    /// `RunFinished` той же команды доказательства уже не получит.
    async fn late_fork_cut(
        &mut self,
        command_id: Uuid,
        completed: bool,
        adopted: bool,
    ) -> Option<ResolvedForkCut> {
        let ctx = self.late_fork.clone()?;
        let mut snapshots: Vec<((Uuid, u32), super::evidence::TransmittedFacts)> = self
            .late_transmitted
            .iter()
            .filter(|((command, _), _)| *command == command_id)
            .map(|(key, facts)| (*key, *facts))
            .collect();
        snapshots.sort_by_key(|(key, _)| key.1);
        let (attempt, transmitted) = match snapshots.as_slice() {
            [(key, facts)] => (Some(key.1), Some(*facts)),
            _ => (None, None),
        };
        // Принят именно этой передачей и ещё не закрыт концом хода: старая
        // принятая запись давно кончившейся команды точкой не является.
        let accepted = attempt.is_some_and(|n| {
            self.inputs
                .get(&(command_id, n))
                .is_some_and(|input| input.accepted && input.state == InputState::Transmitting)
        });
        let steered_pending = self
            .pending_steers
            .keys()
            .any(|(command, _)| *command == command_id);
        let unconfirmed = self
            .reported
            .iter()
            .any(|(command, _, kind)| *command == command_id && *kind == "unconfirmed");
        let facts = super::evidence::LateFinishFacts {
            harness: self.harness.clone(),
            execution_id: self.spec.execution_id,
            generation: self.spec.generation,
            conversation_id: self.spec.conversation_id,
            command_id,
            attempt,
            transmitted,
            completed,
            adopted,
            interrupted: self.aborting_turn || !self.pending_interrupts.is_empty(),
            active: self.active_turn == Some(command_id),
            spoiled: self.late_spoiled.contains(&command_id),
            accepted,
            steered_pending,
            unconfirmed,
            native_session_id: self
                .started
                .as_ref()
                .map(|started| started.native_conversation_id.clone())
                .unwrap_or_default(),
            pid: self.started.as_ref().map_or(0, |started| started.pid),
            start_ticks: self
                .started
                .as_ref()
                .map_or(0, |started| started.start_ticks),
        };
        let evidence = self.adapter.as_mut().and_then(|adapter| {
            adapter.take_late_settled_evidence(command_id, attempt.unwrap_or(0))
        });
        for (key, _) in snapshots {
            self.late_transmitted.remove(&key);
        }
        self.late_spoiled.remove(&command_id);
        let evidence = evidence?;
        super::evidence::late_fork_cut(&ctx, &facts, evidence).await
    }

    /// Отказ запуска до адаптера: строка журнала процесса и диагностика хабу, чтобы
    /// отказ видел владелец, а не только удалённый `supervisor.log` исполнения.
    /// Причина — короткий код, без секретов и путей.
    fn fail_start(&mut self, reason: &'static str) -> Result<(), SupervisorError> {
        tracing::warn!(kind = "start_failed", reason, "adapter start failed");
        self.record(Body::AdapterDiagnostic(AdapterDiagnostic {
            execution_id: self.spec.execution_id.to_string(),
            kind: "start_failed".into(),
            event_type: safe_event_type(reason),
            ..Default::default()
        }))?;
        Ok(())
    }

    fn state_record(
        &mut self,
        state: &str,
        outcome: &str,
        native: &str,
        fresh_fork: bool,
    ) -> Result<(), SupervisorError> {
        // Запуск подтверждён: хаб сверяет домен памяти с настоящим (realpath) каталогом.
        let canonical_workdir = if state == "running" {
            self.workdir
                .as_deref()
                .and_then(crate::memory_scope::canonical_workdir)
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        // Изолированная копия лежит в нейтральной базе: домен задаёт её репозиторий.
        // Путь пришёл от менеджера уже каноническим, тем самым, из которого готовилась копия:
        // второго разбора записи нет.
        let canonical_source = if state == "running" {
            self.source_workdir
                .as_deref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        // Факты оборванного хода несёт только конечное состояние.
        let interrupted_git = if matches!(state, "stopped" | "failed") {
            self.terminal_git.take()
        } else {
            None
        };
        self.record(Body::ExecutionState(
            canterlot_proto::worker::v1::ExecutionState {
                execution_id: self.spec.execution_id.to_string(),
                generation: self.spec.generation,
                state: state.into(),
                outcome: outcome.into(),
                native_conversation_id: native.into(),
                fresh_fork,
                canonical_workdir,
                canonical_source,
                interrupted_git,
            },
        ))?;
        Ok(())
    }

    async fn event_loop(
        &mut self,
        mut server: IpcServer,
        mut prepared: mpsc::UnboundedReceiver<Result<Prepared, Skip>>,
        mut share_prepared: mpsc::UnboundedReceiver<
            Result<(ShareJob, PreparedShare), (ShareJob, ShareError)>,
        >,
    ) -> Result<ExitCode, SupervisorError> {
        let (accepted_tx, mut accepted) = mpsc::channel::<IpcConnection>(8);
        let period = self.spec.periods.socket_check;
        let accept_task = tokio::spawn(async move {
            let mut socket_check = tokio::time::interval_at(Instant::now() + period, period);
            socket_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    connection = server.accept() => {
                        let Ok(connection) = connection else { break };
                        tracing::debug!("control connection accepted");
                        if accepted_tx.send(connection).await.is_err() { break; }
                    }
                    _ = socket_check.tick() => {
                        if server.restore_socket().await.is_err() {
                            tracing::warn!(kind = "ipc_restore_failed", "ipc socket restore failed");
                        }
                    }
                }
            }
        });
        let reaper = tokio::spawn(reap_orphans(self.containment.clone()));
        let recorder = tokio::spawn(record_group(
            self.containment.clone(),
            self.exec_dir.clone(),
            self.spec.periods.group_record,
        ));
        let (control_tx, mut control_rx) = mpsc::channel::<Control>(CONTROL_QUEUE);
        loop {
            let finished = self.after_event().await;
            if let Some(code) = self.survive_storage_failure(finished)? {
                accept_task.abort();
                reaper.abort();
                recorder.abort();
                return Ok(code);
            }
            let wake = self.next_wake();
            let handled = tokio::select! {
                Some(connection) = accepted.recv() => {
                    self.on_connection(connection, &control_tx);
                    Ok(())
                }
                Some(control) = control_rx.recv() => self.on_control(control).await,
                Some(result) = prepared.recv() => {
                    self.on_media_prepared(result);
                    Ok(())
                }
                Some(result) = share_prepared.recv() => self.on_share_prepared(result).await,
                event = adapter_event(&mut self.adapter, self.adapter_exited || matches!(self.lifecycle, Lifecycle::Draining { .. })) => {
                    self.on_adapter_events(event).await
                },
                result = native_input_readiness::native_input_prepared(&mut self.input_readiness) => {
                    self.finish_native_input_preparation(result, &mut control_rx).await
                }
                () = async {
                    #[cfg(feature = "test-seams")]
                    self.input_audit.wait().await;
                    #[cfg(not(feature = "test-seams"))]
                    std::future::pending::<()>().await;
                } => {
                    #[cfg(feature = "test-seams")]
                    self.finish_input_audit();
                    Ok(())
                }
                result = close_result(&mut self.closing) => {
                    self.closing = None;
                    self.adapter = result.ok();
                    Ok(())
                }
                result = terminate_result(&mut self.terminate) => self.on_terminate(result).await,
                () = catalog_reply_ready(&mut self.pending_catalog) => {
                    self.drive_session_catalog();
                    Ok(())
                },
                () = async { match wake { Some(at) => sleep_until(at).await, None => std::future::pending().await } } => {
                    self.attach_deadline = None;
                    Ok(())
                }
            };
            self.survive_storage_failure(handled)?;
        }
    }

    async fn finish_native_input_preparation(
        &mut self,
        result: native_input_readiness::PreparedInput,
        control_rx: &mut mpsc::Receiver<Control>,
    ) -> Result<(), SupervisorError> {
        // Уже ожидающие события получают своё место перед решением о передаче.
        if !self.adapter_exited
            && !matches!(self.lifecycle, Lifecycle::Draining { .. })
            && let Some(event) = ready_adapter_event(&mut self.adapter).await
        {
            let handled = self.on_adapter_events(event).await;
            self.survive_storage_failure(handled)?;
        }
        for _ in 0..control_rx.len() {
            let Ok(control) = control_rx.try_recv() else {
                break;
            };
            let handled = self.on_control(control).await;
            self.survive_storage_failure(handled)?;
        }
        self.on_native_input_prepared(result).await
    }

    /// Событие адаптера и те, что уже готовы следом: одной пачкой до записи в журнал.
    async fn on_adapter_events(&mut self, event: AdapterEvent) -> Result<(), SupervisorError> {
        self.on_adapter_event(event).await?;
        for _ in 0..63 {
            if self.adapter_exited || matches!(self.lifecycle, Lifecycle::Draining { .. }) {
                break;
            }
            let Some(event) = ready_adapter_event(&mut self.adapter).await else {
                break;
            };
            self.on_adapter_event(event).await?;
        }
        Ok(())
    }

    /// Отказ записи журнала (диск полон) не роняет сопровождение: иначе группа была бы
    /// убита за 200 мс, а владелец увидел бы «сопровождение умерло» вместо отказа
    /// хранения. Исполнение уходит в управляемую остановку, записи копятся в памяти и
    /// ложатся в журнал, когда он снова пишется. Остальные ошибки смертельны как прежде.
    fn survive_storage_failure<T: Default>(
        &mut self,
        result: Result<T, SupervisorError>,
    ) -> Result<T, SupervisorError> {
        match result {
            Err(error) if error.is_storage_failure() => {
                self.on_storage_failure()?;
                Ok(T::default())
            }
            other => other,
        }
    }

    fn on_storage_failure(&mut self) -> Result<(), SupervisorError> {
        if self.storage_retry.is_none() {
            tracing::error!(
                kind = "storage_failure",
                "execution journal cannot be written; stopping the execution"
            );
        }
        self.storage_retry = Some(Instant::now() + STORAGE_RETRY);
        if matches!(self.lifecycle, Lifecycle::Starting) {
            // CLI ещё не запущен и уже не запустится.
            self.start_attempted = true;
        }
        // Записи остановки только встают в очередь записи: диск здесь не трогается.
        self.begin_stop(StopCause::StorageFailure, false)
    }

    /// Запись очереди журнала на диск. Пока хранилище отказывает, запись повторяется
    /// не чаще `STORAGE_RETRY`.
    fn commit(&mut self) -> Result<(), SupervisorError> {
        if self.storage_retry.is_some_and(|at| Instant::now() < at) {
            return Ok(());
        }
        let flushed = self.sj.commit();
        if flushed.is_ok() && self.storage_retry.take().is_some() {
            tracing::info!(
                kind = "storage_restored",
                "execution journal is writable again"
            );
        }
        self.survive_storage_failure(flushed)
    }

    fn next_wake(&self) -> Option<Instant> {
        let mut wake: Option<Instant> = None;
        let mut consider = |at: Instant| wake = Some(wake.map_or(at, |current| current.min(at)));
        if let Lifecycle::Stopping(state) = &self.lifecycle {
            if self.terminate.is_none() && self.closing.is_none() {
                consider(state.next_round);
            }
            if let Some(at) = state.escalate_at.filter(|_| !state.force) {
                consider(at);
            }
        }
        if !self.queue.is_empty() && self.faults.gate_held(&self.exec_dir) {
            consider(Instant::now() + Duration::from_millis(25));
        }
        if let Some(at) = self.attach_deadline.filter(|_| self.attached.is_none()) {
            consider(at);
        }
        if let Some(at) = self.storage_retry {
            consider(at);
        }
        if let Some(at) = self.delta_deadline {
            consider(at);
        }
        if let Some(at) = self.sj.ack_deadline() {
            // Пока хранилище отказывает, ack всё равно не запишется: будить цикл по
            // просроченному сроку значит крутиться вхолостую до повтора записи.
            consider(self.storage_retry.map_or(at, |retry| at.max(retry)));
        }
        if let Some(earliest) = self.agent_calls.values().min() {
            consider(*earliest);
        }
        if let Some(earliest) = self
            .pending_steers
            .values()
            .flatten()
            .map(|idle| *idle + self.steer_grace)
            .min()
        {
            consider(earliest);
        }
        if let Some(pending) = &self.pending_catalog {
            consider(pending.deadline);
        }
        wake
    }

    async fn after_event(&mut self) -> Result<Option<ExitCode>, SupervisorError> {
        self.retire_ineligible_input_offer();
        self.flush_due_deltas()?;
        self.commit()?;
        self.drive_session_catalog();
        self.drive_stop().await?;
        self.try_transmit().await?;
        self.expire_agent_calls().await;
        self.expire_pending_steers()?;
        self.commit()?;
        let shipped = self.pump_shipping();
        self.survive_storage_failure(shipped)?;
        if let Lifecycle::Draining { outcome } = &self.lifecycle
            && self.sj.fully_acked()
        {
            let reason = outcome.clone();
            self.send(up::Msg::Exited(Exited { reason }));
            self.conns.clear();
            tokio::time::sleep(Duration::from_millis(50)).await;
            return Ok(Some(ExitCode::SUCCESS));
        }
        Ok(None)
    }

    fn on_connection(&mut self, connection: IpcConnection, control: &mpsc::Sender<Control>) {
        let id = self.next_conn;
        self.next_conn += 1;
        let (mut read, mut write) = connection.into_split();
        let (tx, mut rx) = mpsc::channel::<SupervisorToControl>(64);
        tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                if write_message(&mut write, &message).await.is_err() {
                    break;
                }
            }
        });
        let control = control.clone();
        tokio::spawn(async move {
            loop {
                match read_message::<ControlToSupervisor, _>(&mut read).await {
                    Ok(message) => {
                        if control.send(Control::Message(id, message)).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = control.send(Control::Closed(id)).await;
                        break;
                    }
                }
            }
        });
        self.conns.insert(
            id,
            Conn {
                tx,
                attached: false,
            },
        );
    }

    fn send(&mut self, message: up::Msg) {
        let Some(id) = self.attached else { return };
        let delivered = self.conns.get(&id).is_some_and(|conn| {
            conn.tx
                .try_send(SupervisorToControl { msg: Some(message) })
                .is_ok()
        });
        if !delivered {
            self.drop_connection(id);
        }
    }

    fn drop_connection(&mut self, id: u64) {
        // Запрос каталога старому соединению не переживает: ответ ему уже не уйдёт.
        if self
            .pending_catalog
            .as_ref()
            .is_some_and(|pending| pending.conn_id == id)
        {
            self.pending_catalog = None;
        }
        self.conns.remove(&id);
        if self.attached == Some(id) {
            self.input_readiness.attach(None);
            self.attached = None;
            self.media.inflight = None;
            self.shares.inflight = None;
            self.sj.disable_ship();
        }
    }

    fn pump_shipping(&mut self) -> Result<(), SupervisorError> {
        while self.attached.is_some() {
            match self.sj.next_batch() {
                Ok(Some(batch)) => {
                    self.ship_stalled = false;
                    self.send(up::Msg::SjBatch(batch));
                }
                Ok(None) => {
                    self.ship_stalled = false;
                    break;
                }
                Err(error) => {
                    if !std::mem::replace(&mut self.ship_stalled, true) {
                        tracing::error!(
                            kind = "journal_ship_failed",
                            execution_id = %self.spec.execution_id,
                            error = %error,
                            "cannot read the journal to ship records; retrying"
                        );
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    async fn on_control(&mut self, control: Control) -> Result<(), SupervisorError> {
        let result = self.handle_control(control).await;
        self.retire_ineligible_input_offer();
        result
    }

    async fn handle_control(&mut self, control: Control) -> Result<(), SupervisorError> {
        let (id, message) = match control {
            #[cfg(all(test, feature = "test-seams"))]
            Control::ReconcileNativeInput {
                attachment,
                journal,
                delivery,
                reply,
            } => {
                let decision = self.reconcile_native_input(attachment, journal, &delivery);
                let _ = reply.send(decision);
                return Ok(());
            }
            Control::Closed(id) => {
                self.drop_connection(id);
                return Ok(());
            }
            Control::Message(id, message) => (id, message),
        };
        // Команда — не дельта: накопленный текст блока уходит раньше неё. Подтверждение
        // пакета блоков не трогает, поэтому сброса не требует.
        if !matches!(
            &message.msg,
            Some(
                down::Msg::SjAck(_)
                    | down::Msg::GoNativeInputReconcileRequest(_)
                    | down::Msg::GoNativeInputProbe(_)
                    | down::Msg::GoNativeInputDelivery(_)
            )
        ) {
            self.flush_deltas()?;
        }
        let Some(conn) = self.conns.get(&id) else {
            return Ok(());
        };
        let Some(message) = message.msg else {
            // Новая управляющая служба может прислать то, чего эта сборка не знает:
            // связь остаётся, иначе она рвалась бы на каждом таком сообщении.
            if conn.attached {
                if !std::mem::replace(&mut self.unknown_ipc_logged, true) {
                    tracing::warn!(
                        kind = "ipc_unknown_message",
                        "unknown control message ignored"
                    );
                }
                return Ok(());
            }
            self.drop_connection(id);
            return Ok(());
        };
        if !conn.attached {
            let down::Msg::Attach(attach) = message else {
                self.drop_connection(id);
                return Ok(());
            };
            let valid = attach.protocol_version == IPC_PROTOCOL_VERSION
                && constant_time_eq(&self.secret, &attach.secret)
                && attach.execution_id == self.spec.execution_id.to_string()
                && attach.generation == self.spec.generation;
            if !valid {
                tracing::warn!(kind = "attach_rejected", "attach rejected");
                self.drop_connection(id);
                return Ok(());
            }
            if let Some(previous) = self.attached.take() {
                if self
                    .pending_catalog
                    .as_ref()
                    .is_some_and(|pending| pending.conn_id == previous)
                {
                    self.pending_catalog = None;
                }
                self.conns.remove(&previous);
            }
            self.sj.disable_ship();
            if let Some(conn) = self.conns.get_mut(&id) {
                conn.attached = true;
            }
            self.attached = Some(id);
            self.input_readiness
                .attach(native_input_readiness::advertised_capability(self.release).map(|_| id));
            if !matches!(self.lifecycle, Lifecycle::Draining { .. }) {
                for request in self.sj.open_requests() {
                    self.record(Body::RequestOpened(request))?;
                }
                self.sj.flush()?;
            }
            let received = self.received_table();
            let ipc_capabilities = attached_ipc_capabilities(self.release);
            #[cfg(feature = "test-seams")]
            let ipc_capabilities = {
                let mut caps = ipc_capabilities;
                self.negotiate_input_audit(attach.go_native_input_reconcile_v1, &mut caps);
                caps
            };
            self.send(up::Msg::Attached(Attached {
                protocol_version: IPC_PROTOCOL_VERSION,
                pid: self.pid,
                start_ticks: self.start_ticks,
                sj_journal_id: self.sj.journal_id().to_string(),
                last_sj_seq: self.sj.last_seq(),
                acked_sj_seq: self.sj.acked_seq(),
                received,
                ipc_capabilities,
            }));
            // Подтверждение уже состоявшегося запуска не требует повторной команды.
            if self.native_go.effective.is_some()
                && matches!(self.lifecycle, Lifecycle::Running)
                && self.adapter.is_some()
                && !self.adapter_exited
                && let Some(started) = self.started.clone()
                && crate::containment::stat(started.pid).is_ok_and(|process| {
                    !process.zombie && process.member.start_ticks == started.start_ticks
                })
            {
                self.send(up::Msg::CliStarted(started));
            }
            tracing::info!(kind = "attached", "control attached");
            // Новая управляющая служба получает незавершённую загрузку заново.
            self.media.inflight = None;
            self.pump_media();
            self.shares.inflight = None;
            self.pump_share();
            return Ok(());
        }
        // Проверка готовности не проходит через ограничения очереди и не пишет SJ.
        match message {
            down::Msg::GoNativeInputReconcileRequest(_request) => {
                #[cfg(feature = "test-seams")]
                self.on_input_audit(id, _request);
                return Ok(());
            }
            down::Msg::GoNativeInputProbe(probe) => {
                self.on_native_input_probe(id, probe);
                return Ok(());
            }
            down::Msg::GoNativeInputDelivery(delivery) => {
                self.on_native_input_delivery(id, delivery);
                return Ok(());
            }
            _ => {}
        }
        let native_steer = matches!(
            &message,
            down::Msg::GoNativeDeliver(frame)
                if frame.deliver.as_ref().and_then(|deliver| deliver.command.as_ref()).is_some_and(|command| {
                    matches!(&command.kind, Some(canterlot_proto::worker::v1::command::Kind::GoNativeSteer(_)))
                })
        );
        if native_steer
            || matches!(
                &message,
                down::Msg::Cancel(_)
                    | down::Msg::Withdraw(_)
                    | down::Msg::Interrupt(_)
                    | down::Msg::Goal(_)
                    | down::Msg::DeliverDecision(_)
                    | down::Msg::GoNativeCompact(_)
                    | down::Msg::Stop(_)
            )
        {
            // Операция может начать и закончить работу в пределах одного события.
            self.input_readiness.retire();
        }
        if matches!(self.lifecycle, Lifecycle::Draining { .. }) {
            match message {
                down::Msg::Cancel(cancel) => {
                    self.closed_input_reply(
                        &cancel.target_command_id,
                        cancel.target_dispatch_attempt,
                        "cancel_won",
                    );
                    return Ok(());
                }
                down::Msg::Withdraw(withdraw) => {
                    self.closed_input_reply(
                        &withdraw.target_command_id,
                        withdraw.target_dispatch_attempt,
                        "input_withdrawn",
                    );
                    return Ok(());
                }
                down::Msg::Deliver(_)
                | down::Msg::GoDeliver(_)
                | down::Msg::GoNativeStart(_)
                | down::Msg::GoNativeDeliver(_)
                | down::Msg::GoNativeCompact(_)
                | down::Msg::ShipFrom(_)
                | down::Msg::SjAck(_)
                | down::Msg::DeliverDecision(_)
                | down::Msg::Attach(_) => {}
                _ => return Ok(()),
            }
        }
        if self.sj.backlog_full() {
            match message {
                down::Msg::Attach(_)
                | down::Msg::Stop(_)
                | down::Msg::ShipFrom(_)
                | down::Msg::SjAck(_) => {}
                message => {
                    self.refuse_backlogged(message);
                    return Ok(());
                }
            }
        }
        match message {
            down::Msg::Attach(_) => self.drop_connection(id),
            down::Msg::GoNativeInputProbe(_)
            | down::Msg::GoNativeInputDelivery(_)
            | down::Msg::GoNativeInputReconcileRequest(_) => {}
            down::Msg::StartCli(start) => {
                // Именованный процесс не запускает обычный CLI даже подсунутым
                // конвертом; без именованного запуска прежний путь не меняется.
                if self.native_only() || self.named_only || self.go_start_binding.is_some() {
                    return Ok(());
                }
                self.start_cli(start).await?
            }
            down::Msg::Deliver(deliver) => {
                // В именованное исполнение обычный конверт не превращается во
                // ввод: только явный отказ без очереди и передачи.
                if self.native_only() || self.named_only || self.go_start_binding.is_some() {
                    if let Some(command) = deliver.command {
                        self.send(up::Msg::DeliverAck(DeliverAck {
                            command_id: command.command_id,
                            dispatch_attempt: command.dispatch_attempt,
                            result: "invalid".into(),
                        }));
                    }
                    return Ok(());
                }
                if matches!(
                    &deliver.command,
                    Some(command)
                        if matches!(
                            &command.kind,
                            Some(canterlot_proto::worker::v1::command::Kind::SteerInput(_))
                        )
                ) {
                    self.on_steer(deliver).await?
                } else {
                    self.on_deliver(deliver)
                }
            }
            down::Msg::Cancel(cancel) => {
                self.on_cancel(&cancel.target_command_id, cancel.target_dispatch_attempt)?
            }
            down::Msg::Withdraw(withdraw) => self.on_withdraw(
                &withdraw.target_command_id,
                withdraw.target_dispatch_attempt,
            )?,
            down::Msg::Interrupt(interrupt) => {
                self.on_interrupt_guarded(
                    interrupt.command_id,
                    interrupt.dispatch_attempt,
                    interrupt.expected_turn_id,
                    interrupt.progress_checkpoint,
                )
                .await?
            }
            down::Msg::Compact(compact) => {
                if !self.native_only() {
                    self.on_compact(compact.command_id, compact.dispatch_attempt)
                        .await?;
                }
            }
            down::Msg::Goal(goal) => self.on_goal_command(goal).await?,
            down::Msg::Stop(stop) if stop.machine_shutdown => {
                self.on_machine_shutdown(Duration::from_millis(stop.deadline_ms.into()))?
            }
            down::Msg::Stop(stop) => self.on_stop(stop.force).await?,
            down::Msg::ShipFrom(ship) => self.sj.enable_ship(ship.committed_seq),
            down::Msg::SjAck(ack) => self.sj.ack(ack.up_to_seq)?,
            down::Msg::MediaResult(result) => self.on_media_result(result)?,
            down::Msg::ShareResult(result) => self.on_share_result(result).await?,
            down::Msg::DeliverDecision(decision) => self.on_decision(decision).await?,
            down::Msg::AgentCallResult(result) => self.on_agent_call_result(result).await,
            // Защищённые конверты пока не поддерживаются: без запуска,
            // передачи, подтверждения и распаковки в прежние сообщения.
            down::Msg::GuardedStart(_) | down::Msg::GuardedInput(_) => {}
            down::Msg::GoStart(go) => {
                if self.release.go_execution() && !self.native_only() {
                    self.on_go_start(go).await?;
                }
            }
            down::Msg::GoDeliver(go) => {
                if self.native_only() {
                    if let Some(command) = go.deliver.and_then(|deliver| deliver.command) {
                        self.send(up::Msg::DeliverAck(DeliverAck {
                            command_id: command.command_id,
                            dispatch_attempt: command.dispatch_attempt,
                            result: "invalid".into(),
                        }));
                    }
                } else if self.release.go_execution() {
                    self.on_go_deliver(go).await?;
                }
            }
            down::Msg::GoNativeStart(go) => self.on_native_start(go).await?,
            down::Msg::GoNativeDeliver(go) => self.on_native_deliver(go).await?,
            down::Msg::GoNativeCompact(go) => self.on_native_compact(go).await?,
            down::Msg::RequestSessionCatalog(request) => self.on_session_catalog(id, request),
        }
        Ok(())
    }

    /// Очередь записи SJ полна (журнал долго не пишется): команда не принимается и в
    /// очередь ничего не добавляет. Ввод и решение получают ответ закрытого исполнения,
    /// и их итог фиксирует воркер в CJ; прерывания, сжатия и прочие команды хаб закроет
    /// по итогу исполнения.
    fn refuse_backlogged(&mut self, message: down::Msg) {
        if !std::mem::replace(&mut self.backlog_logged, true) {
            tracing::warn!(
                kind = "sj_backlog_full",
                "execution journal backlog is full; commands are refused"
            );
        }
        match message {
            down::Msg::Deliver(deliver) => {
                if let Some(command) = deliver.command {
                    self.send(up::Msg::DeliverAck(DeliverAck {
                        command_id: command.command_id,
                        dispatch_attempt: command.dispatch_attempt,
                        result: "execution_stopped".into(),
                    }));
                }
            }
            down::Msg::DeliverDecision(decision) => {
                self.send(up::Msg::DecisionAck(DecisionAck {
                    request_id: decision.request_id,
                    decision_id: decision.decision_id,
                    result: "execution_closed".into(),
                }));
            }
            down::Msg::GoDeliver(go) => {
                if let Some(command) = go.deliver.and_then(|deliver| deliver.command) {
                    self.send(up::Msg::DeliverAck(DeliverAck {
                        command_id: command.command_id,
                        dispatch_attempt: command.dispatch_attempt,
                        result: "execution_stopped".into(),
                    }));
                }
            }
            down::Msg::GoNativeDeliver(go) => {
                if let Some(command) = go.deliver.and_then(|deliver| deliver.command) {
                    self.send(up::Msg::DeliverAck(DeliverAck {
                        command_id: command.command_id,
                        dispatch_attempt: command.dispatch_attempt,
                        result: "execution_stopped".into(),
                    }));
                }
            }
            _ => {}
        }
    }

    /// Привязка запроса к доверенной спеке: канонические непустые UUID,
    /// живой разговор, исполнение, поколение и харнесс этого сопровождения
    /// (Codex, Pi или OpenCode — чужой харнесс не принимается). Всё остальное
    /// негодно уже формой: у допустимого запроса все поля фиксированного вида.
    fn session_catalog_binding_ok(&self, request: &RequestSessionCatalog) -> bool {
        use crate::adapter::codex::catalog::canonical_uuid;
        matches!(request.harness.as_str(), "codex" | "pi" | "opencode")
            && request.harness == self.harness
            && canonical_uuid(&request.request_id)
            && canonical_uuid(&request.conversation_id)
            && request.conversation_id == self.spec.conversation_id.to_string()
            && canonical_uuid(&request.execution_id)
            && request.execution_id == self.spec.execution_id.to_string()
            && request.execution_generation == self.spec.generation
            && self.spec.generation != 0
    }

    /// Готовность сопровождения к чтению каталога. Постоянно непригодное
    /// состояние (нет живого первичного запуска, остановка, завершение,
    /// форк или ограниченное исполнение) — `Unavailable`; занятость,
    /// которая пройдёт сама (ход, очередь, открытые запросы и чистки,
    /// сжатие, переход управления), — `Busy`. Доказательств корня и глубины
    /// разговора в спеке нет и новых полей не добавляется: владелец, корень
    /// и очередь хаба доказывает уровень выше (хаб и воркер при отправке),
    /// а здесь доказывается только своё исполнение и живой процесс.
    fn session_catalog_gate(&self) -> Result<(), SessionCatalogStatus> {
        use SessionCatalogStatus::{Busy, Unavailable};
        if !matches!(self.harness.as_str(), "codex" | "pi" | "opencode")
            || self.started.is_none()
            || self.adapter.is_none()
            || self.adapter_exited
            || !matches!(self.lifecycle, Lifecycle::Running)
        {
            return Err(Unavailable);
        }
        if self.fork_pending
            || self.fork_accepted
            || self.fork_workdir_note
            || !self.spec.delegate_mcp_servers.is_empty()
        {
            return Err(Unavailable);
        }
        if !self.ready
            || self.active_turn.is_some()
            || self.aborting_turn
            || self.closing.is_some()
            || self.terminate.is_some()
            || self.pending_compaction.is_some()
            || self.compaction_episode.is_some()
            || !self.queue.is_empty()
            || !self.pending_steers.is_empty()
            || self
                .inputs
                .values()
                .any(|input| matches!(input.state, InputState::Queued | InputState::Transmitting))
            || self.sj.has_open_requests()
            || !self.unconfirmed_cleanups.is_empty()
        {
            return Err(Busy);
        }
        Ok(())
    }

    /// Ответ каталога без снимка текущему соединению.
    fn refuse_session_catalog(
        &mut self,
        request: RequestSessionCatalog,
        status: SessionCatalogStatus,
    ) {
        self.send_session_catalog(session_catalog_refusal(request, status));
    }

    /// Неблокирующая ограниченная отправка ответа каталога: полный канал
    /// теряет только этот ответ, связь и насос событий не трогаются. Ответ
    /// целиком, включая повтор запроса в отказе, обязан влезать в предел
    /// каталога: сверх него ответ молча теряется, связь остаётся целой.
    fn send_session_catalog(&mut self, reply: SessionCatalogReply) {
        if reply.encoded_len() > MAX_SESSION_CATALOG_REPLY_BYTES {
            tracing::debug!(
                kind = "session_catalog_dropped",
                "session catalog reply dropped without disconnecting control"
            );
            return;
        }
        let Some(id) = self.attached else { return };
        let delivered = self.conns.get(&id).is_some_and(|conn| {
            conn.tx
                .try_send(SupervisorToControl {
                    msg: Some(up::Msg::SessionCatalog(reply)),
                })
                .is_ok()
        });
        if !delivered {
            tracing::debug!(
                kind = "session_catalog_dropped",
                "session catalog reply dropped without disconnecting control"
            );
        }
    }

    /// Приём запроса каталога с уже аутентифицированного присоединённого
    /// соединения (`on_control` дальше не пропускает). Синхронно: адаптеру
    /// отдаётся один запрос, ожидание его ответа цикл не блокирует.
    fn on_session_catalog(&mut self, conn_id: u64, request: RequestSessionCatalog) {
        // Выпуск не читает каталог даже по явному запросу старого воркера:
        // отказ уходит до адаптера и до разбора очереди, следов в журнале нет.
        if !self.release.project_skills_catalog() {
            if self.attached == Some(conn_id)
                && self.conns.get(&conn_id).is_some_and(|conn| conn.attached)
                && request.encoded_len() <= MAX_SESSION_CATALOG_REPLY_BYTES
            {
                self.refuse_session_catalog(request, SessionCatalogStatus::Unavailable);
            }
            return;
        }
        // Завершённый или просроченный предыдущий запрос сначала уходит
        // своему соединению: второй запрос судит по оставщемуся месту.
        self.drive_session_catalog();
        if self.attached != Some(conn_id)
            || !self.conns.get(&conn_id).is_some_and(|conn| conn.attached)
        {
            return;
        }
        // Валидный запрос имеет фиксированную форму (канонические UUID) и
        // потому короток: сверх предела каталога — мусор, молча мимо
        // адаптера и без эха, связь остаётся целой.
        if request.encoded_len() > MAX_SESSION_CATALOG_REPLY_BYTES {
            return;
        }
        if !self.session_catalog_binding_ok(&request) {
            self.refuse_session_catalog(request, SessionCatalogStatus::Unavailable);
            return;
        }
        if self.pending_catalog.is_some() {
            self.refuse_session_catalog(request, SessionCatalogStatus::Busy);
            return;
        }
        if let Err(status) = self.session_catalog_gate() {
            self.refuse_session_catalog(request, status);
            return;
        }
        let started = self.started.clone().expect("gate checked started");
        let deadline = Instant::now() + self.session_catalog_timeout.min(SESSION_CATALOG_TIMEOUT);
        let handle = self
            .adapter
            .as_mut()
            .expect("gate checked adapter")
            .request_session_catalog(request.clone());
        self.pending_catalog = Some(PendingSessionCatalog {
            conn_id,
            request,
            handle,
            deadline,
            started_pid: started.pid,
            started_ticks: started.start_ticks,
        });
        self.drive_session_catalog();
    }

    /// Опрос принятого запроса после очередного события цикла: срок,
    /// отключение и готовый ответ. Готовность без событий приносит ветка
    /// `catalog_reply_ready` цикла.
    fn drive_session_catalog(&mut self) {
        let Some((conn_id, deadline_at)) = self
            .pending_catalog
            .as_ref()
            .map(|pending| (pending.conn_id, pending.deadline))
        else {
            return;
        };
        if self.attached != Some(conn_id) || !self.conns.contains_key(&conn_id) {
            self.pending_catalog = None;
            return;
        }
        if Instant::now() >= deadline_at {
            let pending = self.pending_catalog.take().expect("checked above");
            self.refuse_session_catalog(pending.request, SessionCatalogStatus::Busy);
            return;
        }
        let ready = {
            let pending = self
                .pending_catalog
                .as_mut()
                .expect("pending catalog checked above");
            // Готовность проверяется первой и в том же синхронном заходе
            // забирается `try_take`: предзабранный `is_finished` ответ не
            // теряется как пустая ручка, а закрытие без ответа даёт `None`.
            if pending.handle.is_finished() {
                Some(pending.handle.try_take())
            } else {
                pending.handle.try_take().map(Some)
            }
        };
        if let Some(reply) = ready {
            self.finish_session_catalog(reply);
        }
    }

    /// Завершение принятого запроса. Соединение, привязка, процесс и
    /// простой перепроверяются здесь синхронно и непосредственно перед
    /// отправкой — между проверкой и `try_send` нет `await`. Чужой или
    /// битый ответ адаптера наружу не уходит: вместо него отказ с запросом
    /// этого соединения. Закрытая ручка без ответа ничего не публикует.
    fn finish_session_catalog(&mut self, reply: Option<SessionCatalogReply>) {
        let Some(pending) = self.pending_catalog.take() else {
            return;
        };
        if self.attached != Some(pending.conn_id) || !self.conns.contains_key(&pending.conn_id) {
            return;
        }
        let Some(reply) = reply else { return };
        if reply.request.as_ref() != Some(&pending.request)
            || !valid_session_catalog_reply(&reply, &pending.request.harness)
        {
            self.refuse_session_catalog(pending.request, SessionCatalogStatus::Unavailable);
            return;
        }
        let started_ok = self.started.as_ref().is_some_and(|started| {
            started.pid == pending.started_pid && started.start_ticks == pending.started_ticks
        });
        if !started_ok || !self.session_catalog_binding_ok(&pending.request) {
            self.refuse_session_catalog(pending.request, SessionCatalogStatus::Unavailable);
            return;
        }
        match self.session_catalog_gate() {
            Ok(()) => self.send_session_catalog(reply),
            Err(status) => self.refuse_session_catalog(pending.request, status),
        }
    }

    async fn on_agent_call_result(
        &mut self,
        result: canterlot_proto::worker::ipc::AgentCallResult,
    ) {
        let Ok(call_id) = Uuid::parse_str(&result.call_id) else {
            return;
        };
        if self.agent_calls.remove(&call_id).is_none() {
            return;
        }
        let Some(adapter) = self.adapter.as_mut() else {
            return;
        };
        let outcome = if result.error_code.is_empty() {
            match serde_json::from_str(&result.result_json) {
                Ok(value) => AgentCallResult::Ok(value),
                Err(_) => AgentCallResult::Err {
                    code: "hub_error".into(),
                    message: "некорректный ответ хаба".into(),
                },
            }
        } else {
            AgentCallResult::Err {
                code: result.error_code,
                message: result.error_message,
            }
        };
        adapter.agent_call_result(call_id, outcome).await;
    }

    /// Просроченные вызовы получают `hub_timeout`; вызывается после каждого события.
    async fn expire_agent_calls(&mut self) {
        let now = Instant::now();
        self.shares
            .expired
            .retain(|_, (_, at)| now.duration_since(*at) < SHARE_TRANSFER_MAX);
        let expired: Vec<Uuid> = self
            .agent_calls
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(id, _)| *id)
            .collect();
        for call_id in expired {
            self.agent_calls.remove(&call_id);
            // Просроченная отправка файла: убрать из очереди и стереть копию.
            if let Some(position) = self
                .shares
                .ready
                .iter()
                .position(|pending| pending.call_id == call_id)
            {
                let pending = self.shares.ready.remove(position).expect("found share");
                let share_id = pending.prepared.id;
                let in_flight = self.shares.inflight == Some(share_id);
                if in_flight {
                    self.shares.inflight = None;
                    // Загрузка на управляющей службе больше не нужна: её задача снимается.
                    self.send(up::Msg::ShareCancel(
                        canterlot_proto::worker::ipc::ShareCancel {
                            share_id: share_id.to_string(),
                        },
                    ));
                }
                let _ = std::fs::remove_file(media::media_path(&self.exec_dir, share_id));
                if in_flight {
                    self.shares.expired.insert(share_id, (pending, now));
                }
                self.pump_share();
            }
            if let Some(adapter) = self.adapter.as_mut() {
                tracing::info!(
                    kind = "agent_call",
                    call_id = %call_id,
                    outcome = "hub_timeout",
                    "agent call timed out"
                );
                adapter
                    .agent_call_result(
                        call_id,
                        AgentCallResult::Err {
                            code: "hub_timeout".into(),
                            message: "хаб не ответил вовремя".into(),
                        },
                    )
                    .await;
            }
        }
    }

    /// Влитый ввод не дождался доказательства за срок простоя: владелец видит
    /// «приём не подтверждён» и может повторить. Позднее доказательство снимет
    /// паузу обычным путём.
    fn expire_pending_steers(&mut self) -> Result<(), SupervisorError> {
        let now = Instant::now();
        let due: Vec<(Uuid, u32)> = self
            .pending_steers
            .iter()
            .filter(|(_, idle)| idle.is_some_and(|at| now.duration_since(at) >= self.steer_grace))
            .map(|(key, _)| *key)
            .collect();
        for key in due {
            self.pending_steers.remove(&key);
            let Some(input) = self.inputs.get(&key) else {
                continue;
            };
            if input.accepted
                || input.state != InputState::Transmitting
                || self.reported.contains(&(key.0, key.1, "unconfirmed"))
            {
                continue;
            }
            self.record(Body::AcceptanceUnconfirmed(InputAcceptanceUnconfirmed {
                command_id: key.0.to_string(),
                dispatch_attempt: key.1,
                reason: "undetermined".into(),
            }))?;
            self.reported.insert((key.0, key.1, "unconfirmed"));
        }
        Ok(())
    }

    /// При остановке все ожидающие вызовы получают `supervisor_stopping`.
    async fn fail_agent_calls(&mut self) {
        for call_id in std::mem::take(&mut self.agent_calls).keys() {
            if let Some(adapter) = self.adapter.as_mut() {
                adapter
                    .agent_call_result(
                        *call_id,
                        AgentCallResult::Err {
                            code: "supervisor_stopping".into(),
                            message: "сопровождение останавливается".into(),
                        },
                    )
                    .await;
            }
        }
    }

    fn decision_result(&mut self, body: Body) -> Result<(), SupervisorError> {
        use canterlot_proto::worker::ipc::{
            DecisionOutcome as IpcOutcome, decision_outcome::Outcome,
        };
        let outcome = match &body {
            Body::DecisionApplied(f) => Outcome::Applied(f.clone()),
            Body::DecisionNotApplied(f) => Outcome::NotApplied(f.clone()),
            Body::DecisionUnconfirmed(f) => {
                // Адаптер запрос ещё держит: конец хода снимет его отказом.
                self.unconfirmed_cleanups.insert(f.request_id.clone());
                Outcome::Unconfirmed(f.clone())
            }
            _ => return Ok(()),
        };
        if !matches!(self.lifecycle, Lifecycle::Draining { .. }) {
            self.record(body)?;
            self.sj.flush()?;
            // Исход любого решения мог закрыть последний настоящий запрос при
            // живом неподтверждённом: адаптер фазу после этого может не сообщить.
            self.clear_stale_awaiting_phase()?;
        }
        self.send(up::Msg::DecisionOutcome(IpcOutcome {
            outcome: Some(outcome),
        }));
        Ok(())
    }

    /// Неподтверждённое решение закрыло запрос для супервизора, но адаптер его
    /// ещё держит и фазу ожидания не покидает (Claude выходит из неё только по
    /// `Applied` и только когда его `requests` пуст). Последний настоящий запрос
    /// может уйти позже и другим путём — применённым решением или закрытием от
    /// адаптера, — и никакой фазы после этого не придёт: хаб по одной
    /// опубликованной фазе держит очередь и отказывает «Отправить сейчас».
    /// Публикуем `unknown` только пока есть неподтверждённая чистка, кэшированная
    /// фаза — ожидание и открытых запросов не осталось; уже сообщённую адаптером
    /// работу и обычный путь без неподтверждённых не трогаем. Запрос у адаптера
    /// не трогаем: его по-прежнему снимает отказ в конце хода.
    fn clear_stale_awaiting_phase(&mut self) -> Result<(), SupervisorError> {
        if self.unconfirmed_cleanups.is_empty()
            || matches!(self.lifecycle, Lifecycle::Draining { .. })
        {
            return Ok(());
        }
        let waiting = matches!(
            self.last_phase.as_ref().map(|fact| fact.phase.as_str()),
            Some("awaiting_permission" | "awaiting_answer")
        );
        if !waiting || self.sj.has_open_requests() {
            return Ok(());
        }
        let changed = PhaseChanged {
            execution_id: self.spec.execution_id.to_string(),
            phase: snake(&Phase::Unknown),
            tool_name: String::new(),
            summary: String::new(),
            retry: None,
        };
        self.last_phase = Some(changed.clone());
        self.record(Body::PhaseChanged(changed))?;
        Ok(())
    }

    async fn on_decision(&mut self, cmd: DeliverDecision) -> Result<(), SupervisorError> {
        let rejected = |reason: &str| {
            Body::DecisionNotApplied(DecisionNotApplied {
                request_id: cmd.request_id.clone(),
                decision_id: cmd.decision_id.clone(),
                reason: reason.into(),
            })
        };
        if cmd.generation != self.spec.generation {
            return self.decision_result(rejected("stale_generation"));
        }
        if matches!(self.lifecycle, Lifecycle::Draining { .. }) {
            self.send(up::Msg::DecisionAck(DecisionAck {
                request_id: cmd.request_id.clone(),
                decision_id: cmd.decision_id.clone(),
                result: "execution_closed".into(),
            }));
            return self.decision_result(Body::DecisionNotApplied(DecisionNotApplied {
                request_id: cmd.request_id,
                decision_id: cmd.decision_id,
                reason: "request_closed".into(),
            }));
        }
        let Some(request) = self.sj.request(&cmd.request_id) else {
            return self.decision_result(rejected("request_closed"));
        };
        if request.opened.generation != self.spec.generation
            || request.opened.execution_id != self.spec.execution_id.to_string()
        {
            return self.decision_result(rejected("stale_generation"));
        }
        if request.transmission.is_some() {
            return self.decision_result(rejected("already_transmitted"));
        }
        if request.terminal
            || self.aborting_turn
            || !matches!(self.lifecycle, Lifecycle::Running)
            || self.adapter_exited
            || self.active_turn.is_none()
        {
            return self.decision_result(rejected("request_closed"));
        }
        let decision = serde_json::from_slice::<DecisionPayload>(&cmd.decision_payload_json);
        let payload = serde_json::from_slice::<serde_json::Value>(&request.opened.payload_json);
        let (Ok(decision), Ok(payload)) = (decision, payload) else {
            return self.decision_result(rejected("invalid_decision"));
        };
        if cmd.kind != request.opened.kind
            || cmd.decision_id.is_empty()
            || !crate::adapter::valid_decision(&cmd.kind, &payload, &decision)
        {
            return self.decision_result(rejected("invalid_decision"));
        }
        self.sj.intent(Body::DecisionTransmissionStarted(
            DecisionTransmissionStarted {
                request_id: cmd.request_id.clone(),
                decision_id: cmd.decision_id.clone(),
                machine_time_ms: now_ms(),
            },
        ))?;
        self.faults.abort_at("after_decision_intention");
        while self.faults.decision_held() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        self.send(up::Msg::DecisionAck(DecisionAck {
            request_id: cmd.request_id.clone(),
            decision_id: cmd.decision_id.clone(),
            result: "transmitting".into(),
        }));
        let outcome = match self.adapter.as_mut() {
            Some(adapter) => adapter.deliver_decision(&cmd.request_id, &decision).await,
            None => DecisionOutcome::Undetermined,
        };
        self.faults.abort_at("after_decision_adapter_before_record");
        let body = match outcome {
            DecisionOutcome::Applied(proof) => Body::DecisionApplied(DecisionApplied {
                request_id: cmd.request_id,
                decision_id: cmd.decision_id,
                proof_kind: proof.proof_kind,
                proof_payload_json: serde_json::to_vec(&proof.payload)
                    .map_err(|_| SupervisorError::Spec)?,
            }),
            DecisionOutcome::NotApplied(reason) => Body::DecisionNotApplied(DecisionNotApplied {
                request_id: cmd.request_id,
                decision_id: cmd.decision_id,
                reason,
            }),
            DecisionOutcome::Undetermined => Body::DecisionUnconfirmed(DecisionUnconfirmed {
                request_id: cmd.request_id,
                decision_id: cmd.decision_id,
                reason: "undetermined".into(),
            }),
        };
        self.decision_result(body)
    }

    fn close_requests(&mut self, reason: &str) -> Result<(), SupervisorError> {
        for request in self.sj.open_requests() {
            self.record(Body::RequestClosed(RequestClosed {
                request_id: request.request_id,
                reason: reason.into(),
            }))?;
        }
        // Прерывание и остановка снимают запросы внутри адаптера: повторно
        // отказывать по концу хода некому. Конец хода забирает снимок раньше.
        self.unconfirmed_cleanups.clear();
        Ok(())
    }

    /// Без согласия хаба подсказка молча отбрасывается: старый хаб остановил бы журнал на записи.
    /// Подсказка относится к последнему законченному ходу; пришедшая во время хода или после
    /// передачи следующего ввода устарела и не пишется.
    fn on_prompt_suggestion(&mut self, text: String) -> Result<(), SupervisorError> {
        if !self.prompt_suggestions || self.active_turn.is_some() {
            return Ok(());
        }
        let Some(turn) = self.suggestion_turn else {
            return Ok(());
        };
        let Some(text) = canterlot_proto::limits::bound_prompt_suggestion(&text) else {
            return Ok(());
        };
        self.record(Body::PromptSuggested(PromptSuggested {
            execution_id: self.spec.execution_id.to_string(),
            generation: self.spec.generation,
            text,
            input_command_id: turn.to_string(),
        }))?;
        Ok(())
    }

    fn on_mcp_servers(
        &mut self,
        servers: Vec<canterlot_proto::worker::v1::McpServerStatus>,
    ) -> Result<(), SupervisorError> {
        if !self.mcp_servers_v1 {
            return Ok(());
        }
        let servers = servers
            .into_iter()
            .take(64)
            .map(|server| canterlot_proto::worker::v1::McpServerStatus {
                name: server.name.chars().take(128).collect(),
                status: server.status.chars().take(64).collect(),
            })
            .collect();
        self.record(Body::McpServersChanged(
            canterlot_proto::worker::v1::McpServersChanged {
                execution_id: self.spec.execution_id.to_string(),
                generation: self.spec.generation,
                servers,
            },
        ))?;
        Ok(())
    }

    fn on_todo(
        &mut self,
        lane: Option<Uuid>,
        items: Vec<crate::adapter::TodoItem>,
    ) -> Result<(), SupervisorError> {
        if !self.todo_v1 {
            if !std::mem::replace(&mut self.todo_drop_reported, true) {
                self.record(Body::AdapterDiagnostic(AdapterDiagnostic {
                    execution_id: self.spec.execution_id.to_string(),
                    kind: "capability_missing".into(),
                    event_type: "todo_dropped".into(),
                    ..Default::default()
                }))?;
            }
            return Ok(());
        }
        let items = items
            .into_iter()
            .map(|item| ProtoTodoItem {
                text: item.text,
                status: match item.status {
                    TodoStatus::Pending => ProtoTodoStatus::Pending,
                    TodoStatus::InProgress => ProtoTodoStatus::InProgress,
                    TodoStatus::Completed => ProtoTodoStatus::Completed,
                    TodoStatus::Cancelled => ProtoTodoStatus::Cancelled,
                } as i32,
            })
            .collect();
        let (items, omitted) = bounded_todo(items);
        self.record(Body::TodoUpdated(TodoUpdated {
            execution_id: self.spec.execution_id.to_string(),
            generation: self.spec.generation,
            revision: self.sj.next_seq(),
            lane_block_id: lane.map(|id| id.to_string()).unwrap_or_default(),
            items,
            omitted,
        }))?;
        Ok(())
    }

    fn on_background(
        &mut self,
        tasks: Vec<BackgroundTask>,
        wake_turn: bool,
    ) -> Result<(), SupervisorError> {
        if !self.background_v1 {
            if !std::mem::replace(&mut self.background_drop_reported, true) {
                self.record(Body::AdapterDiagnostic(AdapterDiagnostic {
                    execution_id: self.spec.execution_id.to_string(),
                    kind: "capability_missing".into(),
                    event_type: "background_dropped".into(),
                    ..Default::default()
                }))?;
            }
            return Ok(());
        }
        let tasks = tasks
            .into_iter()
            .map(|task| ProtoBackgroundTask {
                task_id: task.task_id,
                kind: match task.kind {
                    BackgroundKind::Agent => BackgroundTaskKind::Agent,
                    BackgroundKind::Bash => BackgroundTaskKind::Bash,
                } as i32,
                block_id: task.block_id.map(|id| id.to_string()).unwrap_or_default(),
                parent_task_id: task.parent_task_id.unwrap_or_default(),
                description: task.description,
                state: match task.state {
                    BackgroundState::Running => BackgroundTaskState::Running,
                    BackgroundState::Completed => BackgroundTaskState::Completed,
                    BackgroundState::Failed => BackgroundTaskState::Failed,
                    BackgroundState::Stopped => BackgroundTaskState::Stopped,
                } as i32,
            })
            .collect();
        let (tasks, omitted) = bounded_background(tasks);
        self.record(Body::BackgroundWorkChanged(BackgroundWorkChanged {
            execution_id: self.spec.execution_id.to_string(),
            generation: self.spec.generation,
            revision: self.sj.next_seq(),
            machine_time_ms: now_ms(),
            tasks,
            omitted,
            wake_turn,
        }))?;
        Ok(())
    }

    fn on_media(&mut self, block_id: Uuid, source: MediaSource) -> Result<(), SupervisorError> {
        if !self.pilot_v1 {
            self.record(Body::AdapterDiagnostic(AdapterDiagnostic {
                execution_id: self.spec.execution_id.to_string(),
                kind: "capability_missing".into(),
                event_type: "media_dropped".into(),
                ..Default::default()
            }))?;
            return Ok(());
        }
        if self.media.preparing + self.media.ready.len() >= MAX_PENDING_MEDIA {
            tracing::warn!(kind = "media_skipped", reason = "backlog", "media skipped");
            return Ok(());
        }
        let source = match source {
            MediaSource::Path(path) if path.is_relative() => match &self.workdir {
                Some(workdir) => MediaSource::Path(workdir.join(path)),
                None => return Ok(()),
            },
            other => other,
        };
        let job = MediaJob {
            media_id: Uuid::now_v7(),
            block_id,
            source,
        };
        if self.media_jobs.send(job).is_ok() {
            self.media.preparing += 1;
        }
        Ok(())
    }

    fn on_media_prepared(&mut self, result: Result<Prepared, Skip>) {
        self.media.preparing = self.media.preparing.saturating_sub(1);
        match result {
            Ok(prepared) if !matches!(self.lifecycle, Lifecycle::Draining { .. }) => {
                self.media.ready.push_back(prepared);
            }
            Ok(prepared) => {
                let _ = std::fs::remove_file(media::media_path(&self.exec_dir, prepared.media_id));
            }
            Err(skip) => {
                tracing::info!(
                    kind = "media_skipped",
                    reason = skip.reason(),
                    "media skipped"
                );
            }
        }
        self.pump_media();
    }

    fn pump_media(&mut self) {
        if self.media.inflight.is_some()
            || self.attached.is_none()
            || matches!(self.lifecycle, Lifecycle::Draining { .. })
        {
            return;
        }
        let Some(next) = self.media.ready.front() else {
            return;
        };
        let request = MediaUpload {
            media_id: next.media_id.to_string(),
            block_id: next.block_id.to_string(),
            mime: next.mime.into(),
            size: next.size,
            sha256: next.sha256.clone(),
        };
        self.media.inflight = Some(next.media_id);
        self.send(up::Msg::MediaUpload(request));
    }

    fn on_media_result(&mut self, result: MediaResult) -> Result<(), SupervisorError> {
        let Ok(id) = Uuid::parse_str(&result.media_id) else {
            return Ok(());
        };
        if self.media.inflight != Some(id)
            || self.media.ready.front().map(|p| p.media_id) != Some(id)
        {
            return Ok(());
        }
        self.media.inflight = None;
        let prepared = self.media.ready.pop_front().expect("front media");
        let _ = std::fs::remove_file(media::media_path(&self.exec_dir, id));
        if result.stored {
            self.record(Body::BlockMedia(BlockMedia {
                block_id: prepared.block_id.to_string(),
                media_id: id.to_string(),
                mime: prepared.mime.into(),
                size: prepared.size,
                sha256: prepared.sha256,
                width: prepared.width,
                height: prepared.height,
            }))?;
        } else {
            tracing::warn!(kind = "media_unavailable", reason = %safe_event_type(&result.reason), "media upload failed");
        }
        self.pump_media();
        Ok(())
    }

    async fn on_share(
        &mut self,
        call_id: Uuid,
        arguments: &serde_json::Value,
    ) -> Result<(), SupervisorError> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            path: String,
            title: Option<String>,
            note: Option<String>,
        }
        let args: Args = match serde_json::from_value(arguments.clone()) {
            Ok(args) => args,
            Err(_) => {
                self.answer_share(
                    call_id,
                    crate::adapter::AgentCallResult::Err {
                        code: "invalid_arguments".into(),
                        message: "invalid share_file arguments".into(),
                    },
                )
                .await;
                return Ok(());
            }
        };
        if args.path.is_empty() || args.path.len() > 2048 || args.path.contains('\0') {
            self.answer_share(
                call_id,
                crate::adapter::AgentCallResult::Err {
                    code: "invalid_arguments".into(),
                    message: "invalid path".into(),
                },
            )
            .await;
            return Ok(());
        }
        let path = PathBuf::from(&args.path);
        let path = if path.is_absolute() {
            path
        } else {
            match self.workdir.clone() {
                Some(workdir) => workdir.join(path),
                None => {
                    self.answer_share(
                        call_id,
                        crate::adapter::AgentCallResult::Err {
                            code: "share_unreadable".into(),
                            message: "the workdir is not known".into(),
                        },
                    )
                    .await;
                    return Ok(());
                }
            }
        };
        if !self.pilot_v1 {
            self.answer_share(
                call_id,
                crate::adapter::AgentCallResult::Err {
                    code: "capability_missing".into(),
                    message: "the hub does not support files yet".into(),
                },
            )
            .await;
            return Ok(());
        }
        if self.shares.preparing + self.shares.ready.len() >= 4 {
            self.answer_share(
                call_id,
                crate::adapter::AgentCallResult::Err {
                    code: "share_busy".into(),
                    message: "too many files are being shared, try again".into(),
                },
            )
            .await;
            return Ok(());
        }
        let job = ShareJob {
            share_id: Uuid::now_v7(),
            call_id,
            block_id: Uuid::now_v7(),
            path,
            workdir: self.workdir.clone(),
            title: args.title.unwrap_or_default(),
            note: args.note.unwrap_or_default(),
            turn: self.active_turn,
        };
        // Подготовка и постановка в очередь ограничены коротко; передача получит
        // свой срок от размера, когда файл действительно пойдёт на хаб.
        self.agent_calls
            .insert(call_id, Instant::now() + SHARE_QUEUE_TIMEOUT);
        if self.share_jobs.send(job).is_ok() {
            self.shares.preparing += 1;
        }
        Ok(())
    }

    async fn on_share_prepared(&mut self, result: SharePrepared) -> Result<(), SupervisorError> {
        self.shares.preparing = self.shares.preparing.saturating_sub(1);
        match result {
            Ok((job, prepared)) if !matches!(self.lifecycle, Lifecycle::Draining { .. }) => {
                if self.agent_calls.contains_key(&job.call_id) {
                    self.shares.ready.push_back(PendingShare {
                        call_id: job.call_id,
                        block_id: job.block_id,
                        turn: job.turn,
                        prepared,
                    });
                } else {
                    // Срок вызова вышел раньше подготовки: ответ уже ушёл, копия не нужна.
                    let _ = std::fs::remove_file(media::media_path(&self.exec_dir, prepared.id));
                }
            }
            Ok((job, prepared)) => {
                let _ = std::fs::remove_file(media::media_path(&self.exec_dir, prepared.id));
                self.answer_share(
                    job.call_id,
                    crate::adapter::AgentCallResult::Err {
                        code: "share_unavailable".into(),
                        message: "the session is stopping".into(),
                    },
                )
                .await;
            }
            Err((job, error)) => {
                self.answer_share(
                    job.call_id,
                    crate::adapter::AgentCallResult::Err {
                        code: error.reason().into(),
                        message: error.message().into(),
                    },
                )
                .await;
            }
        }
        self.pump_share();
        Ok(())
    }

    fn pump_share(&mut self) {
        if self.shares.inflight.is_some()
            || self.attached.is_none()
            || matches!(self.lifecycle, Lifecycle::Draining { .. })
        {
            return;
        }
        let Some(next) = self.shares.ready.front() else {
            return;
        };
        let (share_id, call_id, size) = (next.prepared.id, next.call_id, next.prepared.size);
        let request = canterlot_proto::worker::ipc::ShareUpload {
            share_id: share_id.to_string(),
            call_id: call_id.to_string(),
            block_id: next.block_id.to_string(),
            name: next.prepared.name.clone(),
            title: next.prepared.title.clone(),
            note: next.prepared.note.clone(),
            mime: next.prepared.mime.clone(),
            size: next.prepared.size,
            sha256: next.prepared.sha256.clone(),
            width: next.prepared.width.unwrap_or_default(),
            height: next.prepared.height.unwrap_or_default(),
        };
        self.shares.inflight = Some(share_id);
        // Передача крупного файла получает срок от его размера, а не короткий срок подготовки.
        if let Some(deadline) = self.agent_calls.get_mut(&call_id) {
            *deadline = Instant::now() + share_transfer_timeout(size);
        }
        self.send(up::Msg::ShareUpload(request));
    }

    async fn on_share_result(
        &mut self,
        result: canterlot_proto::worker::ipc::ShareResult,
    ) -> Result<(), SupervisorError> {
        let Ok(id) = Uuid::parse_str(&result.share_id) else {
            return Ok(());
        };
        if self.shares.inflight != Some(id) {
            // Хаб успел сохранить файл, хотя вызов уже получил hub_timeout:
            // вложение не должно остаться без блока и ссылки в ленте.
            if let Some((pending, _)) = self.shares.expired.remove(&id)
                && result.stored
            {
                self.record_share(&pending, id)?;
            }
            return Ok(());
        }
        if self.shares.ready.front().map(|p| p.prepared.id) != Some(id) {
            return Ok(());
        }
        self.shares.inflight = None;
        let pending = self.shares.ready.pop_front().expect("front share");
        let _ = std::fs::remove_file(media::media_path(&self.exec_dir, id));
        if result.stored {
            self.record_share(&pending, id)?;
            let kind = if pending.prepared.mime.starts_with("image/") {
                "image"
            } else if pending.prepared.mime.starts_with("video/") {
                "video"
            } else {
                "file"
            };
            self.answer_share(
                pending.call_id,
                crate::adapter::AgentCallResult::Ok(serde_json::json!({
                    "status": "shared",
                    "attachment_id": id,
                    "name": pending.prepared.name,
                    "mime": pending.prepared.mime,
                    "size": pending.prepared.size,
                    "kind": kind,
                    "title": pending.prepared.title,
                    "note": pending.prepared.note,
                    "hint": "The owner sees this file in this turn: images and videos open on tap, other files download.",
                })),
            )
            .await;
        } else {
            let (code, message) = share_refusal(&result.reason);
            self.answer_share(
                pending.call_id,
                crate::adapter::AgentCallResult::Err {
                    code: code.into(),
                    message,
                },
            )
            .await;
        }
        self.pump_share();
        Ok(())
    }

    fn record_share(&mut self, pending: &PendingShare, id: Uuid) -> Result<(), SupervisorError> {
        // Блок-носитель вложения стоит в том же ходе, что и вызов модели (ход
        // запомнен при вызове: загрузка может закончиться и после хода): лента
        // держит его в карточке хода, а не открывает новую. Метка агента — та же,
        // что у основного агента в адаптерах.
        self.record(Body::BlockStarted(BlockStarted {
            block_id: pending.block_id.to_string(),
            rev: 1,
            kind: "tool_call".into(),
            input_command_id: pending.turn.map(|id| id.to_string()).unwrap_or_default(),
            tool_name: "share_file".into(),
            summary: if pending.prepared.title.is_empty() {
                pending.prepared.name.clone()
            } else {
                pending.prepared.title.clone()
            },
            model: String::new(),
            agent: "orchestrator".into(),
            ..Default::default()
        }))?;
        self.record(Body::BlockFinal(BlockFinal {
            block_id: pending.block_id.to_string(),
            rev: 2,
            text: pending.prepared.note.clone(),
            ..Default::default()
        }))?;
        self.record(Body::BlockFile(canterlot_proto::worker::v1::BlockFile {
            block_id: pending.block_id.to_string(),
            attachment_id: id.to_string(),
            name: pending.prepared.name.clone(),
            mime: pending.prepared.mime.clone(),
            size: pending.prepared.size,
            sha256: pending.prepared.sha256.clone(),
            title: pending.prepared.title.clone(),
            note: pending.prepared.note.clone(),
            width: pending.prepared.width.unwrap_or_default(),
            height: pending.prepared.height.unwrap_or_default(),
        }))?;
        Ok(())
    }

    async fn answer_share(&mut self, call_id: Uuid, result: crate::adapter::AgentCallResult) {
        self.agent_calls.remove(&call_id);
        if let Some(adapter) = self.adapter.as_mut() {
            adapter.agent_call_result(call_id, result).await;
        }
    }

    fn received_table(&self) -> Vec<ReceivedInput> {
        let mut table: Vec<_> = self
            .inputs
            .iter()
            .map(|((command, attempt), input)| ReceivedInput {
                command_id: command.to_string(),
                dispatch_attempt: *attempt,
                state: match input.state {
                    InputState::Queued => "received",
                    InputState::Transmitting => "transmitting",
                    InputState::Done => "done",
                    InputState::Cancelled => "cancelled",
                    InputState::Withdrawn => "withdrawn",
                }
                .into(),
            })
            .collect();
        table.sort_by(|a, b| {
            (&a.command_id, a.dispatch_attempt).cmp(&(&b.command_id, b.dispatch_attempt))
        });
        table
    }

    fn fail_named_start(&mut self, reason: &'static str) -> Result<(), SupervisorError> {
        self.fail_start(reason)?;
        self.begin_stop(StopCause::StartFailed, false)
    }

    async fn recheck_go_binding(
        &self,
        binding: &canterlot_proto::worker::v1::GoExecutionBinding,
    ) -> Result<(), &'static str> {
        if self.spec.usage_only_go_sources.contains(&binding.account) {
            return Err("unsupported_command");
        }
        let data_dir = crate::go_execution::data_dir_from_exec_dir(&self.exec_dir)?;
        let binding = binding.clone();
        let usage_only = self.spec.usage_only_go_sources.clone();
        tokio::task::spawn_blocking(move || {
            crate::go_execution::verify_registry_binding(&data_dir, &binding, &usage_only)
        })
        .await
        .map_err(|_| "go_profile_state_invalid")?
    }

    async fn on_go_start(
        &mut self,
        go: canterlot_proto::worker::ipc::GoStart,
    ) -> Result<(), SupervisorError> {
        if !self.release.go_execution() {
            return Ok(());
        }
        self.named_only = true;
        let Some(binding) = go.binding.clone() else {
            return self.fail_named_start("go_profile_binding_invalid");
        };
        let Some(start) = go.start.clone() else {
            return self.fail_named_start("go_profile_binding_invalid");
        };
        let Some(command) = go.command.clone() else {
            return self.fail_named_start("go_profile_binding_invalid");
        };
        let Some(canterlot_proto::worker::v1::command::Kind::GoStart(inner)) =
            command.kind.as_ref()
        else {
            return self.fail_named_start("go_profile_binding_invalid");
        };
        let Some(inner_start) = inner.start.as_ref() else {
            return self.fail_named_start("go_profile_binding_invalid");
        };
        let valid = crate::go_execution::valid_binding_shape(&binding)
            && inner.binding.as_ref() == Some(&binding)
            && canterlot_proto::limits::valid_go_start(inner)
            && crate::go_execution::canonical_uuid(&command.command_id)
            && crate::go_execution::canonical_uuid(&command.execution_id)
            && command.execution_id == self.spec.execution_id.to_string()
            && command.execution_generation == self.spec.generation
            && command.dispatch_attempt > 0
            && crate::go_execution::canonical_uuid(&inner_start.conversation_id)
            && inner_start.conversation_id == self.spec.conversation_id.to_string()
            && inner_start.fork_from_native.is_empty()
            && inner_start.fork_recipe.is_none()
            && inner_start.worktree.is_none()
            && !start.fork_at_v1
            && start.fork_recipe.is_none()
            && start.fork_from_native.is_empty()
            && start.profile == binding.harness
            && start.profile == inner_start.harness
            && start.workdir == inner_start.workdir
            && start.model == binding.model
            && start.model == inner_start.model
            && start.effort == inner_start.effort
            && start.permission_mode == inner_start.permission_mode
            && start.instructions == inner_start.instructions
            && start.native_conversation_id == inner_start.native_conversation_id
            && start.isolate_mcp == inner_start.isolate_mcp
            && start.fork_at_v1 == inner_start.fork_at
            && start.canterlot_mcp == inner_start.canterlot_mcp
            && start.disable_claude_auto_memory == inner_start.disable_claude_auto_memory;
        if !valid {
            return self.fail_named_start("go_profile_binding_invalid");
        }
        if self.start_attempted || self.started.is_some() {
            if self.go_start_binding.as_ref() == Some(&binding)
                && self.go_start_command.as_deref() == Some(command.command_id.as_str())
                && let Some(started) = self.started.clone()
            {
                self.send(up::Msg::CliStarted(started));
            }
            return Ok(());
        }
        if !matches!(self.lifecycle, Lifecycle::Starting) {
            return Ok(());
        }
        self.go_start_binding = Some(binding.clone());
        self.go_effective_binding = Some(binding.clone());
        self.go_switch_blocked = false;
        self.go_start_command = Some(command.command_id.clone());
        self.start_cli_impl(start, Some((binding, command))).await
    }

    async fn start_cli(
        &mut self,
        start: canterlot_proto::worker::ipc::StartCli,
    ) -> Result<(), SupervisorError> {
        self.start_cli_impl(start, None).await
    }

    async fn start_cli_impl(
        &mut self,
        start: canterlot_proto::worker::ipc::StartCli,
        named: Option<(
            canterlot_proto::worker::v1::GoExecutionBinding,
            canterlot_proto::worker::v1::Command,
        )>,
    ) -> Result<(), SupervisorError> {
        if self.start_attempted {
            if let Some(started) = self.started.clone() {
                self.send(up::Msg::CliStarted(started));
            }
            return Ok(());
        }
        if !matches!(self.lifecycle, Lifecycle::Starting) {
            return Ok(());
        }
        self.start_attempted = true;
        let timers = self.spec.timers.clone();
        let context = AdapterContext {
            transmit_deadline: timers.transmit_deadline,
            ready_deadline: timers.ready_deadline,
            exec_dir: self.exec_dir.clone(),
            claude_code: self.spec.claude_code.clone(),
            codex: self.spec.codex.clone(),
            opencode: self.spec.opencode.clone(),
            pi: self.spec.pi.clone(),
            delegate_mcp_servers: self.spec.delegate_mcp_servers.clone(),
        };
        let mut adapter = if let Some((binding, _)) = &named {
            let data_dir = match crate::go_execution::data_dir_from_exec_dir(&self.exec_dir) {
                Ok(data_dir) => data_dir,
                Err(reason) => return self.fail_named_start(reason),
            };
            if let Err(reason) = self.recheck_go_binding(binding).await {
                return self.fail_named_start(reason);
            }
            match crate::adapter::registry_with_named_go(
                &start.profile,
                &context,
                &data_dir,
                binding,
            ) {
                Ok(Some(adapter)) => adapter,
                Ok(None) => return self.fail_named_start("go_profile_harness_disabled"),
                Err(reason) => return self.fail_named_start(reason),
            }
        } else if self.native_only() {
            let (Some(config), Some(binding)) = (
                self.native_go.config.clone(),
                self.native_go.effective.as_ref(),
            ) else {
                return self.fail_named_start("local_native_config_mismatch");
            };
            if let Err(reason) = Self::recheck_native_binding(config.clone(), binding).await {
                return self.fail_named_start(reason);
            }
            let Some(adapter) = crate::adapter::registry_with_native_go(&context, config, binding)
            else {
                return self.fail_named_start("local_native_config_mismatch");
            };
            adapter
        } else {
            let Some(adapter) = registry_with(&start.profile, &context) else {
                self.fail_start("unknown_profile")?;
                return self.begin_stop(StopCause::StartFailed, false);
            };
            adapter
        };
        #[cfg(test)]
        if self.native_only()
            && let Some((replacement, background_work)) = self.native_test_adapter.take()
        {
            assert_eq!(adapter.capabilities().background_work, background_work);
            adapter = replacement;
        }
        adapter.set_cli_version_probe(timers.cli_version_probe);
        adapter.set_cli_version_cache(self.spec.version_cache.clone().or_else(|| {
            self.exec_dir
                .parent()
                .map(|dir| dir.join(".cli-versions.json"))
        }));
        adapter.set_multiple_choice_scope(self.spec.conversation_id, multiple_choice_scope(&start));
        adapter.set_todo_capability(start.todo_v1 && start.canterlot_mcp != "side");
        adapter.set_fork_at(start.fork_at_v1);
        adapter.set_source_workdir(
            (!start.source_workdir.is_empty()).then(|| PathBuf::from(&start.source_workdir)),
        );
        if start.isolate_mcp && !adapter.isolates_mcp() {
            self.fail_start("mcp_isolation_unsupported")?;
            return self.begin_stop(StopCause::StartFailed, false);
        }
        adapter.set_stop_grace(timers.stop_grace);
        self.pilot_v1 = start.pilot_v1;
        self.todo_v1 = start.todo_v1;
        self.compact_v1 = start.compact_v1;
        self.send_now_v1 = start.send_now_v1;
        self.background_v1 = start.background_v1;
        self.mcp_servers_v1 = start.mcp_servers_v1;
        self.session_tools_v1 = start.session_tools_v1;
        self.prompt_suggestions = start.prompt_suggestions && !start.isolate_mcp;
        self.inline_suggestion_revision = start.inline_suggestion_revision;
        self.harness = start.profile.clone();
        self.fork_at_v1 = start.fork_at_v1;
        self.fork_pending = start.fork_at_v1 && start.fork_recipe.is_some();
        self.fork_workdir_note = self.fork_pending;
        self.workdir = Some(PathBuf::from(&start.workdir));
        self.source_workdir =
            (!start.source_workdir.is_empty()).then(|| PathBuf::from(&start.source_workdir));
        if self.session_tools_v1 {
            self.git_head = git_facts::head(Path::new(&start.workdir)).await;
        }
        self.provider = canterlot_proto::harness::provider_of(&start.profile)
            .unwrap_or_default()
            .into();
        let Some(instructions) = start.instructions.as_ref() else {
            // Хаб всегда присылает инструкции (план 2c, задача 3): их отсутствие —
            // старый хаб, молчаливый откат на конфигурацию владельца запрещён.
            self.fail_start("instructions_missing")?;
            return self.begin_stop(StopCause::InvalidInstructions, false);
        };
        let instructions = match InstructionSpec::from_proto(Some(instructions)) {
            Ok(instructions) => instructions,
            Err(_) => {
                self.fail_start("invalid_instructions")?;
                return self.begin_stop(StopCause::InvalidInstructions, false);
            }
        };
        let spec = StartSpec {
            execution_id: self.spec.execution_id,
            generation: self.spec.generation,
            workdir: PathBuf::from(&start.workdir),
            native_conversation_id: (!start.native_conversation_id.is_empty())
                .then(|| start.native_conversation_id.clone()),
            profile: start.profile.clone(),
            model: start.model,
            effort: start.effort,
            permission_mode: start.permission_mode,
            instructions,
            isolate_mcp: start.isolate_mcp,
            prompt_suggestions: self.prompt_suggestions,
            inline_suggestion_revision: self.inline_suggestion_revision,
            disable_claude_auto_memory: start.disable_claude_auto_memory,
            fork: start
                .fork_recipe
                .as_ref()
                .map(|recipe| crate::adapter::ForkSpec {
                    parent_native_id: recipe.native_session_id.clone(),
                    side_mcp: start.canterlot_mcp == "side",
                    cut: Some(recipe.cut.clone()),
                })
                .or_else(|| {
                    (!start.fork_from_native.is_empty()).then(|| crate::adapter::ForkSpec {
                        parent_native_id: start.fork_from_native.clone(),
                        side_mcp: start.canterlot_mcp == "side",
                        cut: None,
                    })
                }),
        };
        self.faults.abort_at("before_adapter_start");
        let outcome = timeout(
            timers.ready_deadline,
            adapter.start(&spec, &*self.containment),
        )
        .await;
        let started = match outcome {
            Ok(Ok(started)) => started,
            other => {
                let detail = match &other {
                    Ok(Err(error)) => error.to_string(),
                    _ => "deadline".to_owned(),
                };
                tracing::warn!(
                    kind = "start_failed",
                    reason = "adapter_start",
                    detail,
                    "adapter start failed"
                );
                // Шаг запуска без текста разговора: иначе владелец увидит только «не запустилось».
                // Отказ адаптера, его прочая ошибка и срок дают разные коды причины.
                let event_type = match &other {
                    Ok(Err(crate::adapter::AdapterError::StartFailed(reason))) => {
                        safe_event_type(reason)
                    }
                    Ok(Err(crate::adapter::AdapterError::ForkFailed)) => "fork_failed".into(),
                    Ok(Err(_)) => "adapter_error".into(),
                    _ => "adapter_start_timeout".into(),
                };
                self.record(Body::AdapterDiagnostic(AdapterDiagnostic {
                    execution_id: self.spec.execution_id.to_string(),
                    kind: "start_failed".into(),
                    event_type,
                    ..Default::default()
                }))?;
                let cause = match &other {
                    Ok(Err(error)) => start_cause(error, self.fork_pending),
                    _ => StopCause::StartFailed,
                };
                return self.begin_stop(cause, false);
            }
        };
        let info = CliStarted {
            pid: started.cli_pid,
            start_ticks: started.cli_start_ticks,
            native_conversation_id: started.native_conversation_id.clone(),
        };
        self.adapter = Some(adapter);
        self.started = Some(info.clone());
        self.lifecycle = Lifecycle::Running;
        self.send(up::Msg::CliStarted(info));
        self.state_record(
            "running",
            "",
            &started.native_conversation_id,
            started.fresh_fork,
        )?;
        self.phase_record(Phase::AwaitingInput)?;
        self.ready = true;
        Ok(())
    }

    fn phase_record(&mut self, phase: Phase) -> Result<(), SupervisorError> {
        self.record(Body::PhaseChanged(PhaseChanged {
            execution_id: self.spec.execution_id.to_string(),
            phase: snake(&phase),
            ..Default::default()
        }))?;
        Ok(())
    }

    fn valid_named_delivery(
        &self,
        envelope: &canterlot_proto::worker::v1::GoExecutionBinding,
        command: &Command,
    ) -> bool {
        let (Some(start), Some(effective)) = (
            self.go_start_binding.as_ref(),
            self.go_effective_binding.as_ref(),
        ) else {
            return false;
        };
        if !self.release.go_execution()
            || !crate::go_execution::same_go_identity(start, effective)
            || !crate::go_execution::valid_binding_shape(envelope)
            || !crate::go_execution::canonical_uuid(&command.command_id)
            || !crate::go_execution::canonical_uuid(&command.execution_id)
            || command.execution_id != self.spec.execution_id.to_string()
            || command.execution_generation != self.spec.generation
            || command.dispatch_attempt == 0
        {
            return false;
        }
        let conversation = self.spec.conversation_id.to_string();
        match &command.kind {
            Some(canterlot_proto::worker::v1::command::Kind::GoInput(go)) => {
                let Some(current) = go.binding.as_ref() else {
                    return false;
                };
                current == envelope
                    && crate::go_execution::same_go_identity(start, current)
                    && crate::go_execution::valid_go_input_switch(
                        effective,
                        current,
                        go.input
                            .as_ref()
                            .and_then(|input| input.settings.as_ref())
                            .map(|settings| settings.model.as_str()),
                    )
                    && canterlot_proto::limits::valid_go_input(go)
                    && go.input.as_ref().is_some_and(|input| {
                        crate::go_execution::canonical_uuid(&input.input_id)
                            && input.conversation_id == conversation
                    })
            }
            Some(canterlot_proto::worker::v1::command::Kind::GoSteer(go)) => {
                let Some(current) = go.binding.as_ref() else {
                    return false;
                };
                current == envelope
                    && crate::go_execution::same_go_identity(start, current)
                    && crate::go_execution::valid_go_steer_effective(
                        effective,
                        current,
                        go.steer
                            .as_ref()
                            .and_then(|steer| steer.settings.as_ref())
                            .map(|settings| settings.model.as_str()),
                        go.steer
                            .as_ref()
                            .and_then(|steer| steer.settings.as_ref())
                            .is_some_and(|settings| {
                                !settings.effort.is_empty()
                                    || !settings.permission_mode.is_empty()
                                    || settings.instructions.is_some()
                            }),
                    )
                    && canterlot_proto::limits::valid_go_steer(go)
                    && go.steer.as_ref().is_some_and(|steer| {
                        crate::go_execution::canonical_uuid(&steer.input_id)
                            && steer.conversation_id == conversation
                            && (steer.expected_running_command_id.is_empty()
                                || crate::go_execution::canonical_uuid(
                                    &steer.expected_running_command_id,
                                ))
                    })
            }
            _ => false,
        }
    }

    async fn on_go_deliver(
        &mut self,
        go: canterlot_proto::worker::ipc::GoDeliver,
    ) -> Result<(), SupervisorError> {
        let Some(deliver) = go.deliver else {
            return Ok(());
        };
        let Some(command) = deliver.command else {
            return Ok(());
        };
        let steer = matches!(
            &command.kind,
            Some(canterlot_proto::worker::v1::command::Kind::GoSteer(_))
        );
        let ack_result = |result: &str| {
            up::Msg::DeliverAck(DeliverAck {
                command_id: command.command_id.clone(),
                dispatch_attempt: command.dispatch_attempt,
                result: result.into(),
            })
        };
        let valid = go
            .binding
            .as_ref()
            .is_some_and(|binding| self.valid_named_delivery(binding, &command));
        if !valid {
            // Обычный конверт или чужая привязка не становятся вводом и не
            // получают записи в журнале: только явный отказ без очереди.
            self.send(ack_result("invalid"));
            return Ok(());
        }
        if matches!(self.lifecycle, Lifecycle::Draining { .. }) {
            self.send(ack_result("execution_closed"));
            return Ok(());
        }
        if matches!(self.lifecycle, Lifecycle::Stopping(_)) {
            self.send(ack_result("execution_stopped"));
            return Ok(());
        }
        let id = Uuid::parse_str(&command.command_id).map_err(|_| SupervisorError::Spec)?;
        let key = (id, command.dispatch_attempt);
        if self.inputs.contains_key(&key) || self.transmitted.contains(&id) {
            self.send(ack_result(if steer {
                "steer_duplicate"
            } else {
                "duplicate"
            }));
            return Ok(());
        }
        let Some(binding) = crate::go_execution::command_binding(&command).cloned() else {
            self.send(ack_result("invalid"));
            return Ok(());
        };
        if let Err(reason) = self.recheck_go_binding(&binding).await {
            self.record(Body::InputRejected(InputRejected {
                command_id: command.command_id.clone(),
                dispatch_attempt: command.dispatch_attempt,
                reason: reason.into(),
            }))?;
            self.send(ack_result(if steer {
                "steer_rejected"
            } else {
                "rejected"
            }));
            return Ok(());
        }
        if steer {
            self.on_steer_command(command, deliver.files).await
        } else {
            self.accept_deliver_command(command, deliver.files);
            Ok(())
        }
    }

    fn on_deliver(&mut self, deliver: canterlot_proto::worker::ipc::Deliver) {
        let ack = |command_id: String, attempt: u32, result: &str| {
            up::Msg::DeliverAck(DeliverAck {
                command_id,
                dispatch_attempt: attempt,
                result: result.into(),
            })
        };
        let Some(command) = deliver.command else {
            return;
        };
        // Связанная именованная команда, подсунутая в прежний Deliver, не становится
        // обычным вводом даже с испорченным содержимым: только явный отказ без запуска.
        if matches!(
            &command.kind,
            Some(
                canterlot_proto::worker::v1::command::Kind::GoStart(_)
                    | canterlot_proto::worker::v1::command::Kind::GoInput(_)
                    | canterlot_proto::worker::v1::command::Kind::GoSteer(_)
                    | canterlot_proto::worker::v1::command::Kind::GoNativeStart(_)
                    | canterlot_proto::worker::v1::command::Kind::GoNativeInput(_)
                    | canterlot_proto::worker::v1::command::Kind::GoNativeSteer(_)
                    | canterlot_proto::worker::v1::command::Kind::GoNativeCompact(_)
            )
        ) {
            return self.send(ack(command.command_id, command.dispatch_attempt, "invalid"));
        }
        self.accept_deliver_command(command, deliver.files);
    }

    fn accept_deliver_command(
        &mut self,
        command: Command,
        files: Vec<canterlot_proto::worker::ipc::LocalFile>,
    ) {
        let ack = |command_id: String, attempt: u32, result: &str| {
            up::Msg::DeliverAck(DeliverAck {
                command_id,
                dispatch_attempt: attempt,
                result: result.into(),
            })
        };
        if matches!(
            &command.kind,
            Some(canterlot_proto::worker::v1::command::Kind::GoNativeInput(_))
        ) {
            return self.send(ack(command.command_id, command.dispatch_attempt, "invalid"));
        }
        let parsed = Uuid::parse_str(&command.command_id).ok();
        let (Some(id), Some(text)) = (parsed, input_text(&command)) else {
            return self.send(ack(command.command_id, command.dispatch_attempt, "invalid"));
        };
        let Ok(settings) = input_settings(&command) else {
            return self.send(ack(command.command_id, command.dispatch_attempt, "invalid"));
        };
        let merge_branches = match &command.kind {
            Some(canterlot_proto::worker::v1::command::Kind::DeliverInput(input)) => {
                input.merge_branches.clone()
            }
            _ => Vec::new(),
        };
        let direct_owner_input = match &command.kind {
            Some(canterlot_proto::worker::v1::command::Kind::DeliverInput(input)) => {
                input.direct_owner_input
            }
            Some(canterlot_proto::worker::v1::command::Kind::GoInput(go)) => go
                .input
                .as_ref()
                .is_some_and(|input| input.direct_owner_input),
            _ => false,
        };
        let attempt = command.dispatch_attempt;
        let key = (id, attempt);
        let proposed_go_binding = match &command.kind {
            Some(canterlot_proto::worker::v1::command::Kind::GoInput(go)) => go.binding.clone(),
            _ => None,
        };
        let result = if command.execution_id != self.spec.execution_id.to_string()
            || command.execution_generation != self.spec.generation
        {
            "generation_mismatch"
        } else if self.inputs.contains_key(&key) || self.transmitted.contains(&id) {
            "duplicate"
        } else if matches!(self.lifecycle, Lifecycle::Draining { .. }) {
            "execution_closed"
        } else if matches!(self.lifecycle, Lifecycle::Stopping(_)) {
            "execution_stopped"
        } else if self
            .cancel_marks
            .get(&id)
            .is_some_and(|from| attempt >= *from)
        {
            self.inputs.insert(
                key,
                Input {
                    state: InputState::Cancelled,
                    text: String::new(),
                    accepted: false,
                    files: Vec::new(),
                    settings: None,
                    merge_branches: Vec::new(),
                    direct_owner_input: false,
                    native_binding: None,
                    native_steer: false,
                    go_binding: None,
                },
            );
            "duplicate"
        } else {
            self.inputs.insert(
                key,
                Input {
                    state: InputState::Queued,
                    text,
                    accepted: false,
                    files: files
                        .into_iter()
                        .map(|f| LocalFile {
                            path: f.path.into(),
                            name: f.name,
                            mime: f.mime,
                            size: f.size,
                            image: f.image,
                        })
                        .collect(),
                    settings,
                    merge_branches,
                    direct_owner_input,
                    native_binding: None,
                    native_steer: false,
                    go_binding: proposed_go_binding,
                },
            );
            self.queue.push_back(key);
            "accepted_for_gate"
        };
        self.send(ack(command.command_id, attempt, result));
    }

    /// Влить ожидающий ввод в идущий ход («Отправить сейчас»). Новый ход не
    /// открывается: доказательство приписывает ввод чужому ходу, слот хода и
    /// очередь не трогаются. Любой отказ оставляет ввод в очереди хаба —
    /// следующим ходом он уйдёт сам, дубля нет.
    async fn on_steer(
        &mut self,
        deliver: canterlot_proto::worker::ipc::Deliver,
    ) -> Result<(), SupervisorError> {
        let Some(command) = deliver.command else {
            return Ok(());
        };
        self.on_steer_command(command, deliver.files).await
    }

    async fn on_steer_command(
        &mut self,
        command: Command,
        files: Vec<canterlot_proto::worker::ipc::LocalFile>,
    ) -> Result<(), SupervisorError> {
        let ack = |command_id: String, attempt: u32, result: &str| {
            up::Msg::DeliverAck(DeliverAck {
                command_id,
                dispatch_attempt: attempt,
                result: result.into(),
            })
        };
        // Подтверждения steer каналу управления не нужны: итог едет записью
        // журнала, хаб маршрутизирует её по виду команды. Строки здесь ни с чем
        // не пересекаются, управляющая служба их игнорирует.
        let native_steer = matches!(
            &command.kind,
            Some(canterlot_proto::worker::v1::command::Kind::GoNativeSteer(_))
        );
        let steer = match command.kind.clone() {
            Some(canterlot_proto::worker::v1::command::Kind::SteerInput(steer)) => steer,
            Some(canterlot_proto::worker::v1::command::Kind::GoSteer(go)) => {
                let Some(steer) = go.steer else {
                    return Ok(());
                };
                steer
            }
            Some(canterlot_proto::worker::v1::command::Kind::GoNativeSteer(go)) => {
                let Some(steer) = go.steer else {
                    return Ok(());
                };
                steer
            }
            _ => return Ok(()),
        };
        let (Ok(sid), Ok(_input_id), Some(text)) = (
            Uuid::parse_str(&command.command_id),
            Uuid::parse_str(&steer.input_id),
            input_text(&command),
        ) else {
            return Ok(());
        };
        let attempt = command.dispatch_attempt;
        let key = (sid, attempt);
        let expected: Option<Uuid> = Uuid::parse_str(&steer.expected_running_command_id).ok();
        let deferred = |supervisor: &mut Self, reason: &str| {
            supervisor.record(Body::DispatchDeferred(InputDispatchDeferred {
                command_id: command.command_id.clone(),
                dispatch_attempt: attempt,
                reason: reason.into(),
            }))?;
            supervisor.send(ack(command.command_id.clone(), attempt, "steer_deferred"));
            Ok(())
        };
        // Журнал закрыт: запись в SJ невозможна, итог фиксирует воркер в CJ по ответу,
        // как для любой команды закрытого исполнения.
        if matches!(self.lifecycle, Lifecycle::Draining { .. }) {
            self.send(ack(command.command_id.clone(), attempt, "execution_closed"));
            return Ok(());
        }
        // Проверка в порядке дешевизны: поколение, дубли, затем состояние хода.
        if command.execution_id != self.spec.execution_id.to_string()
            || command.execution_generation != self.spec.generation
        {
            return deferred(self, "generation_closed");
        }
        if !matches!(self.lifecycle, Lifecycle::Running) {
            return deferred(self, "generation_closed");
        }
        if self.inputs.contains_key(&key) {
            // Повторная выдача той же команды: итог уже записан или пишется.
            self.send(ack(command.command_id.clone(), attempt, "steer_duplicate"));
            return Ok(());
        }
        if !self.send_now_v1 {
            return deferred(self, "steer_unsupported");
        }
        let running = match self.active_turn {
            Some(turn) if expected.is_none_or(|want| want == turn) => turn,
            _ => return deferred(self, "steer_no_turn"),
        };
        let _ = running;
        if self.aborting_turn {
            return deferred(self, "steer_aborting");
        }
        if self.sj.has_open_requests() {
            return deferred(self, "steer_request_open");
        }
        if self.pending_compaction.is_some() || self.compaction_episode.is_some() {
            return deferred(self, "steer_compacting");
        }
        if self.adapter.is_none() {
            return deferred(self, "steer_no_turn");
        }
        let Ok(settings) = input_settings(&command) else {
            self.record(Body::InputRejected(InputRejected {
                command_id: command.command_id.clone(),
                dispatch_attempt: attempt,
                reason: "invalid".into(),
            }))?;
            self.send(ack(command.command_id.clone(), attempt, "steer_rejected"));
            return Ok(());
        };
        self.inputs.insert(
            key,
            Input {
                state: InputState::Queued,
                text,
                accepted: false,
                files: files
                    .into_iter()
                    .map(|f| LocalFile {
                        path: f.path.into(),
                        name: f.name,
                        mime: f.mime,
                        size: f.size,
                        image: f.image,
                    })
                    .collect(),
                settings,
                merge_branches: Vec::new(),
                direct_owner_input: false,
                native_binding: None,
                native_steer,
                go_binding: None,
            },
        );
        let transmission = Transmission {
            command_id: sid,
            attempt,
            text: std::mem::take(&mut self.inputs.get_mut(&key).unwrap().text),
            files: std::mem::take(&mut self.inputs.get_mut(&key).unwrap().files),
            settings: self.inputs.get_mut(&key).unwrap().settings.take(),
        };
        let attachments =
            native_steer.then(|| NativeAttachments::new(&self.exec_dir, &steer.content));
        if let Some(attachments) = &attachments
            && let Err(reason) = attachments.verify(&transmission.files).await
        {
            self.reject_native_input(key, reason)?;
            self.send(ack(command.command_id.clone(), attempt, "steer_rejected"));
            return Ok(());
        }
        self.inputs.get_mut(&key).unwrap().state = InputState::Transmitting;
        if native_steer {
            self.sj
                .intent(Body::TransmissionStarted(InputTransmissionStarted {
                    command_id: command.command_id.clone(),
                    dispatch_attempt: attempt,
                    machine_time_ms: now_ms(),
                }))?;
        }
        let adapter = self.adapter.as_mut().expect("checked steer adapter");
        adapter.set_direct_owner_input(sid, false);
        // Снимка влитому вводу не нужно: он испортит доказательство
        // родительского хода пометкой ниже, а не отдельной записью.
        let outcome = match &attachments {
            Some(attachments) => adapter.steer_native(&transmission, attachments).await,
            None => adapter.steer(&transmission).await,
        };
        match outcome {
            SteerOutcome::Accepted(_) => {
                self.spoil_active_turn();
                self.pending_steers.remove(&key);
                if let Some(input) = self.inputs.get_mut(&key) {
                    input.accepted = true;
                    input.state = InputState::Done;
                }
                self.record(Body::InputAccepted(InputAccepted {
                    command_id: command.command_id.clone(),
                    dispatch_attempt: attempt,
                    machine_time_ms: now_ms(),
                    fork_cut: None,
                }))?;
                self.send(ack(command.command_id.clone(), attempt, "steer_accepted"));
            }
            SteerOutcome::Transmitting => {
                self.spoil_active_turn();
                // Кадр уже в stdin, процесс жив: это обычная передача, а не
                // неподтверждённый приём. Доказательство придёт на границе шага.
                if !native_steer {
                    self.record(Body::TransmissionStarted(InputTransmissionStarted {
                        command_id: command.command_id.clone(),
                        dispatch_attempt: attempt,
                        machine_time_ms: now_ms(),
                    }))?;
                }
                self.pending_steers.insert(key, None);
                self.send(ack(
                    command.command_id.clone(),
                    attempt,
                    "steer_transmitting",
                ));
            }
            SteerOutcome::Rejected(reason) => {
                self.pending_steers.remove(&key);
                let reason: String = reason.chars().take(128).collect();
                self.inputs.remove(&key);
                self.record(Body::InputRejected(InputRejected {
                    command_id: command.command_id.clone(),
                    dispatch_attempt: attempt,
                    reason,
                }))?;
                self.send(ack(command.command_id.clone(), attempt, "steer_rejected"));
            }
            SteerOutcome::NotApplicable(reason) => {
                self.pending_steers.remove(&key);
                self.inputs.remove(&key);
                self.record(Body::DispatchDeferred(InputDispatchDeferred {
                    command_id: command.command_id.clone(),
                    dispatch_attempt: attempt,
                    reason,
                }))?;
                self.send(ack(command.command_id.clone(), attempt, "steer_deferred"));
            }
            SteerOutcome::Undetermined => {
                self.spoil_active_turn();
                self.pending_steers.remove(&key);
                self.record(Body::AcceptanceUnconfirmed(InputAcceptanceUnconfirmed {
                    command_id: command.command_id.clone(),
                    dispatch_attempt: attempt,
                    reason: "undetermined".into(),
                }))?;
                self.reported.insert((sid, attempt, "unconfirmed"));
                self.send(ack(
                    command.command_id.clone(),
                    attempt,
                    "steer_unconfirmed",
                ));
            }
        }
        Ok(())
    }

    fn closed_input_reply(&mut self, target: &str, attempt: u32, result: &str) {
        let result = if Uuid::parse_str(target).is_ok_and(|id| self.transmitted.contains(&id)) {
            "not_applicable"
        } else {
            result
        };
        self.send(up::Msg::DeliverAck(DeliverAck {
            command_id: target.into(),
            dispatch_attempt: attempt,
            result: result.into(),
        }));
    }

    fn on_cancel(&mut self, target: &str, attempt: u32) -> Result<(), SupervisorError> {
        let Ok(id) = Uuid::parse_str(target) else {
            return Ok(());
        };
        self.cancel_marks
            .entry(id)
            .and_modify(|from| *from = (*from).min(attempt))
            .or_insert(attempt);
        let mut won = false;
        let mut keys: Vec<_> = self
            .inputs
            .iter()
            .filter(|((command, n), input)| {
                *command == id && *n >= attempt && input.state == InputState::Queued
            })
            .map(|(key, _)| *key)
            .collect();
        keys.sort();
        for key in keys {
            self.finish_queued(key, InputState::Cancelled);
            self.record(Body::CancelWon(InputCancelWon {
                command_id: id.to_string(),
                dispatch_attempt: key.1,
            }))?;
            won = true;
        }
        let transmitted = self.transmitted.contains(&id);
        if transmitted {
            if self.reported.insert((id, attempt, "cancel_lost")) {
                self.record(Body::CancelLost(InputCancelLost {
                    command_id: id.to_string(),
                    dispatch_attempt: attempt,
                    reason: "transmission_started".into(),
                }))?;
            }
        } else if !won && !self.inputs.contains_key(&(id, attempt)) {
            self.inputs.insert(
                (id, attempt),
                Input {
                    state: InputState::Cancelled,
                    text: String::new(),
                    accepted: false,
                    files: Vec::new(),
                    settings: None,
                    merge_branches: Vec::new(),
                    direct_owner_input: false,
                    native_binding: None,
                    native_steer: false,
                    go_binding: None,
                },
            );
            self.record(Body::CancelWon(InputCancelWon {
                command_id: id.to_string(),
                dispatch_attempt: attempt,
            }))?;
        }
        Ok(())
    }

    fn on_withdraw(&mut self, target: &str, attempt: u32) -> Result<(), SupervisorError> {
        let Ok(id) = Uuid::parse_str(target) else {
            return Ok(());
        };
        let key = (id, attempt);
        match self.inputs.get(&key).map(|input| input.state) {
            Some(InputState::Queued) => {
                self.finish_queued(key, InputState::Withdrawn);
                self.record(Body::InputWithdrawn(InputWithdrawn {
                    command_id: id.to_string(),
                    dispatch_attempt: attempt,
                }))?;
            }
            Some(InputState::Cancelled | InputState::Withdrawn) => {}
            Some(InputState::Transmitting | InputState::Done) => {
                self.refuse_withdraw(id, attempt)?
            }
            None if self.transmitted.contains(&id) => self.refuse_withdraw(id, attempt)?,
            None => {
                self.inputs.insert(
                    key,
                    Input {
                        state: InputState::Withdrawn,
                        text: String::new(),
                        accepted: false,
                        files: Vec::new(),
                        settings: None,
                        merge_branches: Vec::new(),
                        direct_owner_input: false,
                        native_binding: None,
                        native_steer: false,
                        go_binding: None,
                    },
                );
                self.record(Body::InputWithdrawn(InputWithdrawn {
                    command_id: id.to_string(),
                    dispatch_attempt: attempt,
                }))?;
            }
        }
        Ok(())
    }

    fn refuse_withdraw(&mut self, id: Uuid, attempt: u32) -> Result<(), SupervisorError> {
        if self.reported.insert((id, attempt, "withdraw_refused")) {
            self.record(Body::WithdrawRefused(
                canterlot_proto::worker::v1::WithdrawRefused {
                    command_id: id.to_string(),
                    dispatch_attempt: attempt,
                    reason: "too_late".into(),
                },
            ))?;
        }
        Ok(())
    }

    fn finish_queued(&mut self, key: (Uuid, u32), state: InputState) {
        if let Some(input) = self.inputs.get_mut(&key) {
            input.state = state;
            input.text = String::new();
        }
        self.queue.retain(|queued| *queued != key);
    }

    /// Hold — решение адаптера: серверное сжатие очереди ввода не держит.
    /// Без адаптера держим: передать всё равно некому, а потерять нельзя.
    fn compaction_holds_input(&self) -> bool {
        self.pending_compaction.is_some()
            && self
                .adapter
                .as_ref()
                .is_none_or(|adapter| adapter.holds_input_during_compaction())
    }

    fn reject_native_input(
        &mut self,
        key: (Uuid, u32),
        reason: &str,
    ) -> Result<(), SupervisorError> {
        if let Some(input) = self.inputs.get_mut(&key) {
            input.state = InputState::Done;
            input.text.clear();
            input.files.clear();
        }
        self.record(Body::InputRejected(InputRejected {
            command_id: key.0.to_string(),
            dispatch_attempt: key.1,
            reason: reason.into(),
        }))?;
        Ok(())
    }

    async fn try_transmit(&mut self) -> Result<(), SupervisorError> {
        if !matches!(self.lifecycle, Lifecycle::Running)
            || self.adapter_exited
            || !self.ready
            || self.active_turn.is_some()
            || self.compaction_holds_input()
            || self.faults.gate_held(&self.exec_dir)
            || (self.go_start_binding.is_some() && self.go_switch_blocked)
            || self.native_go.selected
        {
            return Ok(());
        }
        while let Some(key) = self.queue.pop_front() {
            self.input_readiness.retire();
            let mut proposed_go_binding: Option<canterlot_proto::worker::v1::GoExecutionBinding> =
                None;
            let mut is_go_switch = false;
            if let Some(effective) = self.go_effective_binding.clone() {
                let candidate = self.inputs.get(&key).is_some_and(|input| {
                    input.state == InputState::Queued
                        && !self
                            .cancel_marks
                            .get(&key.0)
                            .is_some_and(|from| key.1 >= *from)
                });
                if candidate {
                    let Some(input) = self.inputs.get(&key) else {
                        continue;
                    };
                    let proposed = input
                        .go_binding
                        .clone()
                        .unwrap_or_else(|| effective.clone());
                    let settings_model = input
                        .settings
                        .as_ref()
                        .and_then(|settings| settings.model.as_deref());
                    is_go_switch = proposed != effective;
                    let mut refusal: Option<&'static str> = None;
                    if is_go_switch
                        && !crate::go_execution::valid_go_input_switch(
                            &effective,
                            &proposed,
                            settings_model,
                        )
                    {
                        refusal = Some("unsupported_command");
                    }
                    if refusal.is_none()
                        && is_go_switch
                        && let Some(adapter) = self.adapter.as_mut()
                        && let Err(reason) = adapter.authorize_go_switch(&proposed.model)
                    {
                        refusal = Some(reason);
                    }
                    if refusal.is_none()
                        && let Err(reason) = self.recheck_go_binding(&proposed).await
                    {
                        refusal = Some(reason);
                    }
                    if let Some(reason) = refusal {
                        if let Some(input) = self.inputs.get_mut(&key) {
                            input.state = InputState::Done;
                            input.text.clear();
                        }
                        self.record(Body::InputRejected(InputRejected {
                            command_id: key.0.to_string(),
                            dispatch_attempt: key.1,
                            reason: reason.into(),
                        }))?;
                        continue;
                    }
                    proposed_go_binding = input.go_binding.clone();
                }
            }
            let Some(input) = self.inputs.get_mut(&key) else {
                continue;
            };
            if input.state != InputState::Queued
                || self
                    .cancel_marks
                    .get(&key.0)
                    .is_some_and(|from| key.1 >= *from)
            {
                continue;
            }
            if self.transmitted.contains(&key.0) {
                input.state = InputState::Done;
                input.text = String::new();
                self.record(Body::DispatchDeferred(InputDispatchDeferred {
                    command_id: key.0.to_string(),
                    dispatch_attempt: key.1,
                    reason: "already_transmitted".into(),
                }))?;
                continue;
            }
            let mut text = std::mem::take(&mut input.text);
            let mut transformed = false;
            // Ветка работает в новой рабочей копии, а унаследованная история называет
            // пути источника: первую доставку начинаем с настоящего каталога.
            if self.fork_workdir_note {
                transformed = true;
                self.fork_workdir_note = false;
                text = input_with_fork_workdir_note(self.workdir.as_deref(), &text);
            }
            let direct_owner_input = input.direct_owner_input;
            let transmission = Transmission {
                command_id: key.0,
                attempt: key.1,
                text,
                files: std::mem::take(&mut input.files),
                settings: input.settings.take(),
            };
            // Снимок именно переданного представления захватывается сейчас,
            // пока текст ещё целый, но записывается только после принятого
            // исхода передачи ниже: отклонённый или неподтверждённый ввод
            // следа в снимках не оставляет.
            let late_facts = self.late_fork.as_ref().map(|_| {
                super::evidence::TransmittedFacts::capture(
                    &transmission.text,
                    !transmission.files.is_empty(),
                    transmission.settings.is_some(),
                    transformed,
                )
            });
            let merge_branches = std::mem::take(&mut input.merge_branches);
            if let Some(adapter) = self.adapter.as_ref()
                && let Err(reason) = adapter.validate_transmission(&transmission)
            {
                input.state = InputState::Done;
                self.record(Body::InputRejected(InputRejected {
                    command_id: key.0.to_string(),
                    dispatch_attempt: key.1,
                    reason: reason.into(),
                }))?;
                continue;
            }
            // Смена инструкций, требующая нового процесса, готовится до намерения:
            // рецепт форка ещё цел, и перезапуск снова форкает источник. После намерения
            // рецепт израсходован, и `--resume` ребёнка без записи уже не поднялся бы.
            if let Some(adapter) = self.adapter.as_mut()
                && let Err(reason) = adapter
                    .prepare_transmission(&transmission, &*self.containment)
                    .await
            {
                input.state = InputState::Done;
                self.record(Body::InputRejected(InputRejected {
                    command_id: key.0.to_string(),
                    dispatch_attempt: key.1,
                    reason: reason.into(),
                }))?;
                continue;
            }
            input.state = InputState::Transmitting;
            self.transmitted.insert(key.0);
            self.suggestion_turn = None;
            self.turn_started = Some(Instant::now());
            self.journal_input_intent(key)?;
            let binding = if self.go_start_binding.is_some() {
                TransmissionBinding::Managed {
                    proposed: proposed_go_binding,
                    switching: is_go_switch,
                }
            } else {
                TransmissionBinding::Ordinary
            };
            self.transmit_committed_input(CommittedInput {
                transmission,
                direct_owner_input,
                merge_branches,
                late_facts,
                binding,
            })
            .await?;
            break;
        }
        Ok(())
    }

    fn journal_input_intent(&mut self, key: (Uuid, u32)) -> Result<(), SupervisorError> {
        self.sj
            .intent(Body::TransmissionStarted(InputTransmissionStarted {
                command_id: key.0.to_string(),
                dispatch_attempt: key.1,
                machine_time_ms: now_ms(),
            }))
    }

    async fn transmit_committed_input(
        &mut self,
        input: CommittedInput,
    ) -> Result<(), SupervisorError> {
        let CommittedInput {
            transmission,
            direct_owner_input,
            merge_branches,
            late_facts,
            binding,
        } = input;
        let key = (transmission.command_id, transmission.attempt);
        // Только записанное намерение расходует рецепт. При отказе SJ до CLI не доходим.
        if let Some(adapter) = self.adapter.as_mut() {
            adapter.retire_fork_recipe();
        }
        self.pump_shipping()?;
        self.faults.abort_at("before_first_byte");
        if matches!(&binding, TransmissionBinding::Native { .. }) {
            self.send_native_input_ack(key, "accepted_for_gate");
        }
        self.ready = false;
        self.aborting_turn = false;
        self.interrupted = false;
        self.active_turn = Some(key.0);
        self.turn_merge_branches = merge_branches;
        let Some(adapter) = self.adapter.as_mut() else {
            return Ok(());
        };
        adapter.set_direct_owner_input(key.0, direct_owner_input);
        let outcome = match &binding {
            TransmissionBinding::Native { attachments, .. } => {
                adapter
                    .transmit_native(&transmission, attachments, &*self.containment)
                    .await
            }
            _ => adapter.transmit(&transmission, &*self.containment).await,
        };
        match outcome {
            TransmitOutcome::Accepted(_) => {
                self.faults.abort_at("after_accepted_before_record");
                if let Some(input) = self.inputs.get_mut(&key) {
                    input.accepted = true;
                }
                match binding {
                    TransmissionBinding::Managed {
                        proposed: Some(proposed),
                        ..
                    } => {
                        self.go_effective_binding = Some(proposed);
                        self.go_switch_blocked = false;
                    }
                    TransmissionBinding::Native { proposed, .. } => {
                        self.native_go.effective = Some(*proposed);
                    }
                    _ => {}
                }
                self.record_late_transmitted(key, late_facts);
                let accepted = self.input_accepted(key.0.to_string(), key.1);
                self.record(Body::InputAccepted(accepted))?;
            }
            TransmitOutcome::Rejected(reason) => {
                self.record(Body::InputRejected(InputRejected {
                    command_id: key.0.to_string(),
                    dispatch_attempt: key.1,
                    reason: journal_rejection(&reason),
                }))?;
                if let Some(input) = self.inputs.get_mut(&key) {
                    input.state = InputState::Done;
                }
                self.active_turn = None;
                self.ready = true;
            }
            TransmitOutcome::Transmitting => {
                // Пока CLI держит ввод за своим ходом, ждём событие принятия.
                if matches!(
                    binding,
                    TransmissionBinding::Native {
                        switching: true,
                        ..
                    }
                ) {
                    self.native_go.switching = Some(key);
                }
                self.record_late_transmitted(key, late_facts);
                self.pending_steers.insert(key, None);
            }
            TransmitOutcome::Undetermined => {
                match binding {
                    TransmissionBinding::Managed {
                        switching: true, ..
                    } => self.go_switch_blocked = true,
                    TransmissionBinding::Native {
                        switching: true, ..
                    } => self.native_go.switching = Some(key),
                    _ => {}
                }
                self.record(Body::AcceptanceUnconfirmed(InputAcceptanceUnconfirmed {
                    command_id: key.0.to_string(),
                    dispatch_attempt: key.1,
                    reason: "undetermined".into(),
                }))?;
                self.reported.insert((key.0, key.1, "unconfirmed"));
            }
        }
        Ok(())
    }

    async fn on_adapter_event(&mut self, event: AdapterEvent) -> Result<(), SupervisorError> {
        // Пачка событий адаптера может пройти через занятость и снова стать свободной
        // до возврата в цикл. Проверяем каждое событие отдельно.
        match &event {
            AdapterEvent::DeferredRestartDue | AdapterEvent::SessionStuck => {
                self.input_readiness.set_recovering(true);
            }
            AdapterEvent::CliRestarted { .. } => self.input_readiness.set_recovering(false),
            AdapterEvent::Phase { phase, .. } if !matches!(phase, Phase::AwaitingInput) => {
                self.input_readiness.retire();
            }
            AdapterEvent::RequestOpened { .. } | AdapterEvent::CompactionStarted { .. } => {
                self.input_readiness.retire();
            }
            _ => {}
        }
        let idle = matches!(
            &event,
            AdapterEvent::Phase {
                phase: Phase::AwaitingInput,
                ..
            }
        );
        let result = self.handle_adapter_event(event).await;
        if idle && result.is_ok() {
            self.input_readiness.confirm_recovery();
        }
        self.retire_ineligible_input_offer();
        result
    }

    async fn handle_adapter_event(&mut self, event: AdapterEvent) -> Result<(), SupervisorError> {
        // Любое не-дельта событие сначала дописывает накопленный текст: порядок записей
        // одного хода остаётся причинным.
        if !matches!(&event, AdapterEvent::BlockDelta { .. }) {
            self.flush_deltas()?;
        }
        match event {
            AdapterEvent::RequestOpened {
                request_id,
                kind,
                payload,
            } => {
                if self.sj.request(&request_id).is_some() {
                    return Ok(());
                }
                if self.active_turn.is_none() || !matches!(self.lifecycle, Lifecycle::Running) {
                    // Решения принимаются только в ходе: фоновому субагенту между ходами
                    // ответить некому, а CLI ждал бы вечно.
                    return self
                        .refuse(&request_id, "request_outside_turn", "No active turn")
                        .await;
                }
                let payload_json = (request_id.len() <= MAX_REQUEST_ID_BYTES)
                    .then(|| bounded_json(&kind, payload))
                    .flatten();
                let Some(payload_json) = payload_json else {
                    return self
                        .refuse(
                            &request_id,
                            "request_too_large",
                            "Request is too large to show to the owner",
                        )
                        .await;
                };
                self.record(Body::RequestOpened(RequestOpened {
                    request_id: request_id.clone(),
                    execution_id: self.spec.execution_id.to_string(),
                    generation: self.spec.generation,
                    kind,
                    payload_json,
                }))?;
                if self.aborting_turn {
                    // Карточка закрыта сразу: ответить на неё нельзя, CLI нужен отказ.
                    self.close_requests("interrupted")?;
                    if let Some(adapter) = self.adapter.as_mut() {
                        adapter
                            .refuse_request(&request_id, "The turn is being interrupted")
                            .await;
                    }
                }
            }
            AdapterEvent::RequestClosed { request_id, reason } => {
                // Адаптер закрыл запрос у себя сам: отказ по концу хода не нужен.
                self.unconfirmed_cleanups.remove(&request_id);
                self.record(Body::RequestClosed(RequestClosed { request_id, reason }))?;
                // Закрытие могло увести последний настоящий запрос при живом
                // неподтверждённом: фазы после него адаптер может не прислать.
                self.clear_stale_awaiting_phase()?;
            }
            AdapterEvent::Phase {
                phase,
                tool_name,
                summary,
            } => {
                // Без открытого запроса фаза ожидания держала бы очередь разговора.
                if matches!(phase, Phase::AwaitingPermission | Phase::AwaitingAnswer)
                    && !self.sj.has_open_requests()
                {
                    // Кэшированная фаза ожидания при этом могла остаться от
                    // неподтверждённого запроса: снять её, а не только отбросить новую.
                    self.clear_stale_awaiting_phase()?;
                    return Ok(());
                }
                let ready = matches!(phase, Phase::AwaitingInput);
                let changed = PhaseChanged {
                    execution_id: self.spec.execution_id.to_string(),
                    phase: snake(&phase),
                    tool_name: tool_name.unwrap_or_default(),
                    summary: summary.unwrap_or_default(),
                    retry: None,
                };
                self.last_phase = Some(changed.clone());
                self.record(Body::PhaseChanged(changed))?;
                if ready {
                    self.ready = true;
                }
            }
            AdapterEvent::Retry { info } => {
                let changed = PhaseChanged {
                    execution_id: self.spec.execution_id.to_string(),
                    phase: snake(&Phase::Generating),
                    summary: crate::adapter::retry::summary(&info),
                    retry: Some(info),
                    ..Default::default()
                };
                self.last_phase = Some(changed.clone());
                self.record(Body::PhaseChanged(changed))?;
            }
            AdapterEvent::Progress => {
                // Сигнал жизни хода повторяет текущую фазу: хаб видит свежий прогресс, а
                // отметку начала фазы (`phase_at`) не двигает, потому что фаза та же.
                if self.active_turn.is_some()
                    && self
                        .last_progress_record
                        .is_none_or(|at| at.elapsed() >= PROGRESS_REEMIT)
                    && let Some(phase) = self.last_phase.clone()
                {
                    self.record(Body::PhaseChanged(phase))?;
                }
            }
            AdapterEvent::BlockStarted {
                block_id,
                kind,
                input_command_id,
                parent,
                agent,
                model,
                tool_name,
                summary,
                approved_by,
                main_assistant_text,
            } => {
                self.open_blocks.insert(block_id, OpenBlock::new());
                // Подтверждается только ревизия, с которой текущий адаптер действительно
                // установил инструкцию; запрошенная ревизия сама по себе ничего не значит.
                let inline_suggestion_revision = if main_assistant_text {
                    self.adapter
                        .as_ref()
                        .map(|adapter| adapter.inline_suggestion_revision())
                        .unwrap_or(0)
                } else {
                    0
                };
                self.record(Body::BlockStarted(BlockStarted {
                    block_id: block_id.to_string(),
                    rev: 1,
                    kind: snake(&kind),
                    input_command_id: input_command_id
                        .map(|id| id.to_string())
                        .unwrap_or_default(),
                    parent_block_id: parent.map(|id| id.to_string()).unwrap_or_default(),
                    agent,
                    model,
                    tool_name: tool_name.unwrap_or_default(),
                    summary: summary.unwrap_or_default(),
                    approved_by: approved_by.unwrap_or_default(),
                    main_assistant_text,
                    inline_suggestion_revision,
                }))?;
            }
            AdapterEvent::BlockDelta { block_id, append } => {
                self.buffer_delta(block_id, &append)?;
            }
            AdapterEvent::BlockFinal {
                block_id,
                text,
                summary,
            } => {
                let Some(mut block) = self.open_blocks.remove(&block_id) else {
                    return Ok(());
                };
                let omitted = text.len() > BLOCK_FINAL_INLINE_MAX_BYTES;
                if omitted {
                    let tail = block.missing_tail(&text);
                    self.ship_deltas(block_id, &mut block, tail)?;
                }
                self.record(Body::BlockFinal(BlockFinal {
                    block_id: block_id.to_string(),
                    rev: block.rev + 1,
                    checksum: checksum(&text),
                    text: if omitted { String::new() } else { text },
                    text_omitted: omitted,
                    summary: summary.unwrap_or_default(),
                }))?;
            }
            AdapterEvent::RunAdopted { input_command_id } => {
                self.adopted_turn = Some(input_command_id);
                if self.active_turn.is_none() && matches!(self.lifecycle, Lifecycle::Running) {
                    self.active_turn = Some(input_command_id);
                    self.turn_started = Some(Instant::now());
                    self.ready = false;
                    self.aborting_turn = false;
                }
            }
            AdapterEvent::InterruptedRunEnded => {
                // Ход команды продолжается, кончился только прерванный прогон перед ним.
                // Ждать конца хода нельзя: прерывание досталось бы уже другой работе.
                if !self.pending_interrupts.is_empty() {
                    self.close_blocks("interrupted")?;
                    self.complete_interrupts()?;
                }
            }
            AdapterEvent::RunFinished {
                input_command_id,
                usage,
                context_tokens,
                context_window_tokens,
                end,
                error_category,
            } => {
                let adopted = self.adopted_turn == Some(input_command_id);
                if adopted {
                    self.adopted_turn = None;
                }
                // Конец приписанного запуска мог прийти, когда новый ввод уже передан.
                let ours = !adopted || self.active_turn == Some(input_command_id);
                let reason = if self.pending_interrupts.is_empty() {
                    "turn_ended"
                } else {
                    "interrupted"
                };
                let git = self.turn_git_facts().await;
                let open = self.sj.open_requests();
                let unconfirmed = std::mem::take(&mut self.unconfirmed_cleanups);
                self.close_blocks(reason)?;
                self.close_requests(reason)?;
                let started = if ours { self.turn_started.take() } else { None };
                let duration_ms = started.map_or(0, |at| {
                    u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX)
                });
                // Манифест обязан быть долговечен до того, как точка станет
                // видна в журнале: публикация — до записи финала, а не после.
                let resolved_fork_cut = self
                    .late_fork_cut(
                        input_command_id,
                        matches!(end, crate::adapter::RunEnd::Completed),
                        adopted,
                    )
                    .await;
                self.record(Body::RunFinished(RunFinished {
                    adopted,
                    execution_id: self.spec.execution_id.to_string(),
                    input_command_id: input_command_id.to_string(),
                    usage: usage
                        .into_iter()
                        .map(|u| canterlot_proto::worker::v1::ModelUsage {
                            model: u.model,
                            agent: u.agent,
                            input_tokens: u.input_tokens,
                            output_tokens: u.output_tokens,
                            cache_read_tokens: u.cache_read_tokens,
                            cache_write_tokens: u.cache_write_tokens,
                            cost_micro_usd: u.cost_micro_usd,
                            cost_source: if u.cost_micro_usd.is_some() {
                                if u.cost_partial {
                                    canterlot_proto::worker::v1::CostSource::CliPartial as i32
                                } else {
                                    canterlot_proto::worker::v1::CostSource::Cli as i32
                                }
                            } else {
                                canterlot_proto::worker::v1::CostSource::Unspecified as i32
                            },
                        })
                        .collect(),
                    git,
                    context_tokens,
                    context_window_tokens,
                    duration_ms,
                    machine_time_ms: now_ms(),
                    end: match end {
                        crate::adapter::RunEnd::Completed => {
                            canterlot_proto::worker::v1::RunEnd::Completed
                        }
                        crate::adapter::RunEnd::Failed => {
                            canterlot_proto::worker::v1::RunEnd::Failed
                        }
                        crate::adapter::RunEnd::Interrupted => {
                            canterlot_proto::worker::v1::RunEnd::Interrupted
                        }
                    } as i32,
                    error_category: error_category.unwrap_or_default().to_owned(),
                    resolved_fork_cut,
                }))?;
                if ours {
                    self.active_turn = None;
                    if !input_command_id.is_nil() {
                        self.suggestion_turn = Some(input_command_id);
                    }
                    // Прерванный ход закончился, процесс жив: сессия снова idle,
                    // следующий ввод уйдёт в тот же CLI. Без сброса решения
                    // следующего хода отклонялись бы как «во время прерывания».
                    self.aborting_turn = false;
                    // Вливание ещё не доказано, а ход кончился: новый ход с ним
                    // обычно стартует сразу, поэтому срок простоя пошёл.
                    let now = Instant::now();
                    for idle in self.pending_steers.values_mut() {
                        idle.get_or_insert(now);
                    }
                }
                // Ввод, который CLI держал за своим ходом, кончился без доказательства: ждать
                // нечего, и «передаётся» хаб показывал бы до конца исполнения.
                let mut unproven = Vec::new();
                let mut switch_unproven = false;
                for (key, input) in self.inputs.iter_mut() {
                    if key.0 == input_command_id && input.state == InputState::Transmitting {
                        input.state = InputState::Done;
                        if !input.accepted
                            && input.go_binding.as_ref().is_some_and(|proposed| {
                                self.go_effective_binding.as_ref() != Some(proposed)
                            })
                        {
                            switch_unproven = true;
                        }
                        if !input.accepted && self.pending_steers.remove(key).is_some() {
                            unproven.push(*key);
                        }
                    }
                }
                if switch_unproven {
                    self.go_switch_blocked = true;
                }
                for key in unproven {
                    if self.reported.insert((key.0, key.1, "unconfirmed")) {
                        self.record(Body::AcceptanceUnconfirmed(InputAcceptanceUnconfirmed {
                            command_id: key.0.to_string(),
                            dispatch_attempt: key.1,
                            reason: "undetermined".into(),
                        }))?;
                    }
                }
                self.complete_interrupts()?;
                // Карточка закрыта, ответить на неё уже нельзя: фоновому субагенту нужен отказ.
                // Неподтверждённые журнал уже закрыл, но адаптер их ещё держит:
                // отказом снимается и их состояние, без повторной передачи решения.
                if let Some(adapter) = self.adapter.as_mut() {
                    let mut refused: BTreeSet<String> = open
                        .iter()
                        .map(|request| request.request_id.clone())
                        .collect();
                    refused.extend(unconfirmed);
                    for request_id in refused {
                        adapter
                            .refuse_request(&request_id, "The turn has ended")
                            .await;
                    }
                }
            }
            AdapterEvent::Limit(fact) => {
                if !self.pilot_v1 {
                    self.record(Body::AdapterDiagnostic(AdapterDiagnostic {
                        execution_id: self.spec.execution_id.to_string(),
                        kind: "capability_missing".into(),
                        event_type: "limit_fact_dropped".into(),
                        ..Default::default()
                    }))?;
                } else {
                    let body = match fact {
                        LimitFact::Observed {
                            window: w,
                            used_permille,
                            resets_at_ms,
                        } => Body::LimitObserved(canterlot_proto::worker::v1::LimitObservation {
                            provider: self.provider.clone(),
                            window: w.into(),
                            used_permille: u32::from(used_permille),
                            resets_at_ms: resets_at_ms.unwrap_or(0),
                            observed_machine_ms: now_ms(),
                            account: self.spec.limit_account(&self.provider).into(),
                            ..Default::default()
                        }),
                        LimitFact::Reached {
                            window: w,
                            resets_at_ms,
                        } => self.limit_reached(w, resets_at_ms, String::new()),
                        LimitFact::ModelReached {
                            model,
                            window: w,
                            resets_at_ms,
                        } => self.limit_reached(w, resets_at_ms, model),
                        LimitFact::CredentialExpires { expires_at_ms } => Body::ProviderCredential(
                            canterlot_proto::worker::v1::ProviderCredential {
                                provider: self.provider.clone(),
                                expires_at_ms,
                                observed_machine_ms: now_ms(),
                            },
                        ),
                    };
                    self.record(body)?;
                }
            }
            AdapterEvent::Media { block_id, source } => self.on_media(block_id, source)?,
            AdapterEvent::TodoUpdated { lane, items } => self.on_todo(lane, items)?,
            AdapterEvent::McpServers { servers } => self.on_mcp_servers(servers)?,
            AdapterEvent::PromptSuggested { text } => self.on_prompt_suggestion(text)?,
            AdapterEvent::BackgroundWork { tasks, wake_turn } => {
                self.on_background(tasks, wake_turn)?
            }
            AdapterEvent::DeferredRestartDue => {
                if matches!(self.lifecycle, Lifecycle::Running)
                    && !self.adapter_exited
                    && self.active_turn.is_none()
                    && let Some(adapter) = self.adapter.as_mut()
                {
                    adapter.apply_deferred(&*self.containment).await;
                }
            }
            AdapterEvent::SessionStuck => self.on_stuck()?,
            AdapterEvent::Compacted { ok } => {
                if let Some((id, attempt)) = self.pending_compaction.take() {
                    // Квитанция закрывает только команду: эпизод ленты ведёт
                    // собственный `CompactionFinished`, иначе чужие адаптеры
                    // (Claude/Codex) создают вторую строку истории или теряют
                    // открытый автоэпизод.
                    let state = if ok {
                        CompactionState::Completed
                    } else {
                        CompactionState::Failed
                    };
                    self.compaction_record(&id, attempt, state)?;
                }
            }
            AdapterEvent::CompactionStarted { manual } => self.on_compaction_started(manual)?,
            AdapterEvent::CompactionFinished {
                manual,
                ok,
                pre_tokens,
                post_tokens,
            } => self.on_compaction_finished(manual, ok, pre_tokens, post_tokens)?,
            AdapterEvent::ContextProgress {
                context_tokens,
                context_window_tokens,
            } => self.on_context_progress(context_tokens, context_window_tokens)?,
            AdapterEvent::Goal { goal } => self.on_goal(goal)?,
            AdapterEvent::ContextExhausted => {
                self.begin_stop(StopCause::ContextExhausted, false)?;
            }
            AdapterEvent::Diagnostic {
                kind,
                event_type,
                required,
                field_names,
            } => {
                self.record(Body::AdapterDiagnostic(diagnostic_fact(
                    self.spec.execution_id.to_string(),
                    kind,
                    &event_type,
                    required,
                    &field_names,
                )))?;
                if required {
                    self.begin_stop(required_diagnostic_cause(kind), false)?;
                }
            }
            AdapterEvent::ProcessExited { code, signal } => {
                self.adapter_exited = true;
                self.turn_cut |= self.active_turn.take().is_some();
                self.begin_stop(StopCause::Exited { code, signal }, false)?;
            }
            AdapterEvent::InputAccepted { command_id } => {
                // Доказательство вливания: ввод ещё передаётся; если о нём уже
                // сказано «не подтверждён», хаб снимает паузу unconfirmed_delivery.
                let key = self
                    .inputs
                    .iter()
                    .find(|(key, input)| {
                        key.0 == command_id
                            && (input.state == InputState::Transmitting
                                || self.native_go.switching == Some(**key))
                            && !input.accepted
                    })
                    .map(|(key, _)| *key);
                if let Some(key) = key {
                    self.pending_steers.remove(&key);
                    let proposed = self
                        .inputs
                        .get(&key)
                        .and_then(|input| input.go_binding.clone());
                    if let Some(input) = self.inputs.get_mut(&key) {
                        input.accepted = true;
                        // У нативного вливания не будет собственного RunFinished. Основной
                        // ввод тоже может ждать доказательство, но его ход ещё продолжается.
                        if input.native_steer {
                            input.state = InputState::Done;
                        }
                        if let Some(binding) = input.native_binding.clone() {
                            self.native_go.effective = Some(binding);
                            if self.native_go.switching == Some(key) {
                                self.native_go.switching = None;
                            }
                        }
                    }
                    if let Some(proposed) = proposed
                        && self.go_start_binding.is_some()
                    {
                        self.go_effective_binding = Some(proposed);
                        self.go_switch_blocked = false;
                    }
                    let accepted = self.input_accepted(key.0.to_string(), key.1);
                    self.record(Body::InputAccepted(accepted))?;
                }
            }
            AdapterEvent::InputRejected { command_id, reason } => {
                // CLI сам снял влитый ввод с очереди: точный отказ после начала передачи.
                // Хаб вернёт ввод в очередь, срок простоя и «приём не подтверждён» не нужны.
                let key = self
                    .inputs
                    .iter()
                    .find(|(key, input)| {
                        key.0 == command_id
                            && input.state == InputState::Transmitting
                            && !input.accepted
                            && self.pending_steers.contains_key(key)
                    })
                    .map(|(key, _)| *key);
                if let Some(key) = key {
                    self.pending_steers.remove(&key);
                    self.inputs.remove(&key);
                    self.late_transmitted.remove(&key);
                    self.record(Body::InputRejected(InputRejected {
                        command_id: key.0.to_string(),
                        dispatch_attempt: key.1,
                        reason: journal_rejection(&reason),
                    }))?;
                }
            }
            AdapterEvent::CliRestarted {
                cli_pid,
                cli_start_ticks,
            } => {
                // Перезапуск CLI между ходами: нативный ID тот же, владелец следит за новым pid.
                if let Some(started) = self.started.as_mut() {
                    started.pid = cli_pid;
                    started.start_ticks = cli_start_ticks;
                    let info = started.clone();
                    self.send(up::Msg::CliStarted(info));
                }
            }
            AdapterEvent::ShareFile { call_id, arguments } => {
                self.on_share(call_id, &arguments).await?;
            }
            AdapterEvent::Limits { call_id } => {
                let tool = "limits.report".to_owned();
                let arguments = serde_json::json!({"provider": self.provider});
                let deadline = crate::exec::deadline_for(&tool, &arguments).supervisor;
                self.agent_calls.insert(call_id, Instant::now() + deadline);
                self.send(up::Msg::AgentCall(
                    canterlot_proto::worker::ipc::AgentCall {
                        call_id: call_id.to_string(),
                        tool,
                        arguments_json: arguments.to_string(),
                    },
                ));
            }
            AdapterEvent::AgentCall {
                call_id,
                tool,
                arguments,
            } => {
                use canterlot_proto::limits::MAX_AGENT_CALL_BYTES;
                let arguments_json = serde_json::to_string(&arguments).unwrap_or_default();
                if arguments_json.len() > MAX_AGENT_CALL_BYTES {
                    if let Some(adapter) = self.adapter.as_mut() {
                        adapter
                            .agent_call_result(
                                call_id,
                                AgentCallResult::Err {
                                    code: "too_large".into(),
                                    message: "аргументы больше лимита".into(),
                                },
                            )
                            .await;
                    }
                    return Ok(());
                }
                // Ответа хаба ждём столько, сколько допускает инструмент: ожидание сессии длиннее прочих.
                let deadline = crate::exec::deadline_for(&tool, &arguments).supervisor;
                self.agent_calls.insert(call_id, Instant::now() + deadline);
                self.send(up::Msg::AgentCall(
                    canterlot_proto::worker::ipc::AgentCall {
                        call_id: call_id.to_string(),
                        tool,
                        arguments_json,
                    },
                ));
            }
        }
        Ok(())
    }

    /// Запрос, который нельзя показать владельцу, получает явный отказ: иначе
    /// CLI ждал бы ответа вечно. В журнале остаётся только отметка.
    async fn refuse(
        &mut self,
        request_id: &str,
        event_type: &str,
        message: &str,
    ) -> Result<(), SupervisorError> {
        self.record(Body::AdapterDiagnostic(AdapterDiagnostic {
            execution_id: self.spec.execution_id.to_string(),
            kind: "unknown_optional_event".into(),
            event_type: event_type.into(),
            ..Default::default()
        }))?;
        if let Some(adapter) = self.adapter.as_mut() {
            adapter.refuse_request(request_id, message).await;
        }
        Ok(())
    }

    /// Текст дельты копится в открытом блоке; на пороге размера он уходит сразу.
    fn buffer_delta(&mut self, block_id: Uuid, text: &str) -> Result<(), SupervisorError> {
        let Some(block) = self.open_blocks.get_mut(&block_id) else {
            return Ok(());
        };
        block.buffer(text);
        let full = block.pending.len() >= DELTA_FLUSH_BYTES;
        if self.delta_deadline.is_none() {
            self.delta_deadline = Some(Instant::now() + DELTA_FLUSH_INTERVAL);
        }
        if full { self.flush_deltas() } else { Ok(()) }
    }

    /// Срок накопленного текста вышел: пишем его, не дожидаясь события адаптера.
    fn flush_due_deltas(&mut self) -> Result<(), SupervisorError> {
        if self.delta_deadline.is_some_and(|at| Instant::now() >= at) {
            self.flush_deltas()?;
        }
        Ok(())
    }

    /// Дописывает накопленный текст всех открытых блоков: внутри блока порядок прихода,
    /// между блоками — порядок карты.
    fn flush_deltas(&mut self) -> Result<(), SupervisorError> {
        self.delta_deadline = None;
        let pending: Vec<Uuid> = self
            .open_blocks
            .iter()
            .filter(|(_, block)| !block.pending.is_empty())
            .map(|(id, _)| *id)
            .collect();
        for block_id in pending {
            let Some(mut block) = self.open_blocks.remove(&block_id) else {
                continue;
            };
            let text = block.take_pending();
            let shipped = self.ship_deltas(block_id, &mut block, &text);
            self.open_blocks.insert(block_id, block);
            shipped?;
        }
        Ok(())
    }

    /// Текст дельтами не крупнее лимита, ревизии подряд от последней ушедшей.
    fn ship_deltas(
        &mut self,
        block_id: Uuid,
        block: &mut OpenBlock,
        text: &str,
    ) -> Result<(), SupervisorError> {
        for chunk in delta_chunks(text) {
            self.record(Body::BlockDelta(BlockDelta {
                block_id: block_id.to_string(),
                base_rev: block.rev,
                rev: block.rev + 1,
                append: chunk.to_owned(),
            }))?;
            block.sent(chunk);
        }
        Ok(())
    }

    /// Факты git на конец хода; без возможности хаба их нет вовсе. Недоступное чтение
    /// оставляет прежний HEAD, и следующий ход покроет оба.
    async fn turn_git_facts(&mut self) -> Option<canterlot_proto::worker::v1::GitFacts> {
        if !self.session_tools_v1 {
            return None;
        }
        let workdir = self.workdir.clone()?;
        let branches = std::mem::take(&mut self.turn_merge_branches);
        let facts = git_facts::collect(&workdir, self.git_head.as_deref(), &branches).await;
        if facts.available {
            self.git_head = Some(facts.head_after.clone());
        }
        Some(facts)
    }

    /// Факты git хода, который кончился вместе с CLI: RunFinished у него не будет. Снимаются,
    /// когда вся группа уже вышла и рабочая копия больше не меняется, тем же сбором и с тем же
    /// сроком, что на конце хода. Недоступное чтение не отправляется: хаб оставит «unknown».
    async fn cut_turn_git_facts(&mut self) -> Option<canterlot_proto::worker::v1::GitFacts> {
        if !self.turn_cut && self.active_turn.is_none() {
            return None;
        }
        self.turn_git_facts().await.filter(|facts| facts.available)
    }

    fn close_blocks(&mut self, reason: &str) -> Result<(), SupervisorError> {
        self.flush_deltas()?;
        for (block_id, block) in std::mem::take(&mut self.open_blocks) {
            self.record(Body::BlockIncomplete(BlockIncomplete {
                block_id: block_id.to_string(),
                rev: block.rev + 1,
                reason: reason.into(),
            }))?;
        }
        Ok(())
    }

    /// Прерванный прогон CLI кончился: ждущие прерывания выполнены, и следующие запросы
    /// агента уже не «во время прерывания», даже если ход команды ещё идёт.
    fn complete_interrupts(&mut self) -> Result<(), SupervisorError> {
        if !self.pending_interrupts.is_empty() {
            self.aborting_turn = false;
        }
        for (command_id, attempt) in std::mem::take(&mut self.pending_interrupts) {
            self.record(Body::InterruptStatus(InterruptStatus {
                command_id,
                dispatch_attempt: attempt,
                state: InterruptState::Completed as i32,
            }))?;
        }
        Ok(())
    }

    fn interrupt_record(
        &mut self,
        id: &str,
        attempt: u32,
        state: InterruptState,
    ) -> Result<(), SupervisorError> {
        self.record(Body::InterruptStatus(InterruptStatus {
            command_id: id.to_owned(),
            dispatch_attempt: attempt,
            state: state as i32,
        }))?;
        Ok(())
    }

    /// Барьер перед прерыванием не лёг на диск, и CLI не прерван. Намерение
    /// `SentToAgent` могло уже стоять в очереди или даже на диске, поэтому за ним
    /// встаёт явный терминальный исход «не передано» (`Superseded`): исполнение уходит
    /// в остановку по отказу хранения. Ключ остаётся в `known_interrupts`, и повтор той
    /// же команды агенту не уйдёт.
    fn interrupt_not_transmitted(
        &mut self,
        id: &str,
        attempt: u32,
        error: SupervisorError,
    ) -> Result<(), SupervisorError> {
        self.interrupt_record(id, attempt, InterruptState::Superseded)?;
        Err(error)
    }

    #[cfg(test)]
    async fn on_interrupt(&mut self, id: String, attempt: u32) -> Result<(), SupervisorError> {
        self.on_interrupt_guarded(id, attempt, String::new(), 0)
            .await
    }

    /// Interrupt, рассчитанный на конкретный ход: пустой `expected_turn` — прежний
    /// безусловный. Опоздавший interrupt не должен прервать следующий ход или ход,
    /// который успел ожить: расхождение отвечает `TurnMismatch`, процесс не трогается.
    async fn on_interrupt_guarded(
        &mut self,
        id: String,
        attempt: u32,
        expected_turn: String,
        checkpoint: u64,
    ) -> Result<(), SupervisorError> {
        if !self.known_interrupts.insert((id.clone(), attempt)) {
            return Ok(());
        }
        if !expected_turn.is_empty() {
            // Охрана сверяется с журналом после событий адаптера, которые уже готовы:
            // цикл мог выбрать управляющее сообщение раньше записи прогресса.
            let mut budget_exhausted = false;
            for drained in 0..=GUARD_DRAIN_BUDGET {
                if self.adapter_exited || matches!(self.lifecycle, Lifecycle::Draining { .. }) {
                    break;
                }
                let Some(event) = ready_adapter_event(&mut self.adapter).await else {
                    break;
                };
                self.on_adapter_event(event).await?;
                // Бюджет вышел, а готовые события ещё есть: картина неполная, а ход,
                // который мог ожить, прерывать нельзя. Охрана закрывается отказом.
                budget_exhausted = drained == GUARD_DRAIN_BUDGET;
            }
            // Дельты копятся в блоке, а не в журнале: без сброса охрана не увидит
            // прогресс живого хода и прервёт его.
            if let Err(error) = self.flush_deltas() {
                return self.interrupt_not_transmitted(&id, attempt, error);
            }
            if let Err(error) = self.sj.flush() {
                return self.interrupt_not_transmitted(&id, attempt, error);
            }
            if budget_exhausted {
                return self.interrupt_record(&id, attempt, InterruptState::TurnMismatch);
            }
            let same_turn = self.active_turn.map(|turn| turn.to_string()).as_deref()
                == Some(expected_turn.as_str());
            if !same_turn || self.sj.progress_seq() > checkpoint {
                return self.interrupt_record(&id, attempt, InterruptState::TurnMismatch);
            }
        }
        match &self.lifecycle {
            Lifecycle::Stopping(_) | Lifecycle::Draining { .. } => {
                return self.interrupt_record(&id, attempt, InterruptState::Superseded);
            }
            _ => {}
        }
        if self.active_turn.is_none() || self.adapter.is_none() {
            return self.interrupt_record(&id, attempt, InterruptState::NotApplicable);
        }
        self.interrupt_record(&id, attempt, InterruptState::SentToAgent)?;
        if let Err(error) = self.sj.flush() {
            return self.interrupt_not_transmitted(&id, attempt, error);
        }
        self.aborting_turn = true;
        let Some(adapter) = self.adapter.as_mut() else {
            return Ok(());
        };
        match adapter.interrupt().await {
            InterruptOutcome::Acknowledged => {
                self.interrupted = true;
                self.close_requests("interrupted")?;
                self.interrupt_record(&id, attempt, InterruptState::Acknowledged)?;
                self.pending_interrupts.push((id, attempt));
            }
            InterruptOutcome::Undetermined => {
                self.interrupted = true;
                self.close_requests("interrupted")?;
                self.pending_interrupts.push((id, attempt));
            }
            InterruptOutcome::NotApplicable => {
                // Прерывать было нечего: ход и его запросы остаются как были.
                self.aborting_turn = false;
                self.interrupt_record(&id, attempt, InterruptState::NotApplicable)?;
            }
        }
        Ok(())
    }

    fn compaction_record(
        &mut self,
        id: &str,
        attempt: u32,
        state: CompactionState,
    ) -> Result<(), SupervisorError> {
        self.record(Body::CompactionStatus(CompactionStatus {
            command_id: id.to_owned(),
            dispatch_attempt: attempt,
            state: state.into(),
        }))?;
        Ok(())
    }

    fn on_stuck(&mut self) -> Result<(), SupervisorError> {
        if !self.compact_v1 {
            self.record(Body::AdapterDiagnostic(AdapterDiagnostic {
                execution_id: self.spec.execution_id.to_string(),
                kind: "capability_missing".into(),
                event_type: "session_stuck_dropped".into(),
                ..Default::default()
            }))?;
            return Ok(());
        }
        self.record(Body::SessionStuck(SessionStuck {
            execution_id: self.spec.execution_id.to_string(),
            generation: self.spec.generation,
        }))?;
        Ok(())
    }

    /// Начало эпизода сжатия для durable ленты. Повторный старт того же эпизода
    /// (CLI дублирует статус) запись не дублирует; без возможности хаба эпизод
    /// отбрасывается, как `SessionStuck`.
    fn on_compaction_started(&mut self, manual: bool) -> Result<(), SupervisorError> {
        if !self.compact_v1 {
            self.record(Body::AdapterDiagnostic(AdapterDiagnostic {
                execution_id: self.spec.execution_id.to_string(),
                kind: "capability_missing".into(),
                event_type: "compaction_event_dropped".into(),
                ..Default::default()
            }))?;
            return Ok(());
        }
        if self.compaction_episode.is_some() {
            return Ok(());
        }
        let id = Uuid::now_v7();
        self.compaction_episode = Some((id, manual));
        self.record(Body::CompactionEvent(CompactionEvent {
            id: id.to_string(),
            execution_id: self.spec.execution_id.to_string(),
            generation: self.spec.generation,
            started: true,
            manual,
            ok: false,
            pre_tokens: 0,
        }))?;
        Ok(())
    }

    /// Конец эпизода сжатия. Финиш без старта (переподключение в середине) открывает
    /// и закрывает эпизод сразу, чтобы тихая строка всё равно пережила перезагрузку.
    /// Удачное сжатие обнуляет живой контекст: индикатор ждёт новый размер, а не
    /// показывает досжаточные проценты.
    fn on_compaction_finished(
        &mut self,
        manual: bool,
        ok: bool,
        pre_tokens: u64,
        post_tokens: u64,
    ) -> Result<(), SupervisorError> {
        if !self.compact_v1 {
            self.record(Body::AdapterDiagnostic(AdapterDiagnostic {
                execution_id: self.spec.execution_id.to_string(),
                kind: "capability_missing".into(),
                event_type: "compaction_event_dropped".into(),
                ..Default::default()
            }))?;
            return Ok(());
        }
        let (id, _) = match self.compaction_episode.take() {
            Some(episode) => episode,
            None => (Uuid::now_v7(), manual),
        };
        self.record(Body::CompactionEvent(CompactionEvent {
            id: id.to_string(),
            execution_id: self.spec.execution_id.to_string(),
            generation: self.spec.generation,
            started: false,
            manual,
            ok,
            pre_tokens,
        }))?;
        if ok {
            // Новый размер известен сразу: индикатор показывает его, а не прячется.
            // Без него расход гасится, окно при этом не трогаем.
            self.record(Body::ContextProgress(ContextProgress {
                execution_id: self.spec.execution_id.to_string(),
                generation: self.spec.generation,
                context_tokens: post_tokens,
                context_window_tokens: 0,
            }))?;
        }
        Ok(())
    }

    /// Живой расход контекста в ходу. Без возможности хаба молча отбрасывается:
    /// поток частый, диагностика на каждое обновление залила бы журнал.
    fn on_context_progress(
        &mut self,
        context_tokens: u64,
        context_window_tokens: u64,
    ) -> Result<(), SupervisorError> {
        if !self.compact_v1 {
            return Ok(());
        }
        self.record(Body::ContextProgress(ContextProgress {
            execution_id: self.spec.execution_id.to_string(),
            generation: self.spec.generation,
            context_tokens,
            context_window_tokens,
        }))?;
        Ok(())
    }

    /// Запись SJ — полный снимок цели; пусто означает, что цель снята.
    fn on_goal(&mut self, goal: Option<GoalState>) -> Result<(), SupervisorError> {
        let goal = goal.map(|goal| {
            let goal = goal.bounded();
            canterlot_proto::worker::v1::GoalState {
                objective: goal.objective,
                status: goal.status.as_str().into(),
                tokens_used: goal.tokens_used,
                time_used_seconds: goal.time_used_seconds,
                token_budget: goal.token_budget,
                turns_used: goal.turns_used,
                updated_at_ms: goal.updated_at_ms,
            }
        });
        self.record(Body::GoalChanged(GoalChanged {
            execution_id: self.spec.execution_id.to_string(),
            generation: self.spec.generation,
            goal,
        }))?;
        Ok(())
    }

    /// Команда владельца уходит адаптеру; состояние вернётся событием `Goal`. Команда,
    /// которую адаптер не применил, получает в SJ отказ `CommandRejected` с причиной:
    /// воркер гасит команду сразу после передачи по IPC, и без отказа хаб не узнал бы,
    /// что цель осталась прежней.
    async fn on_goal_command(
        &mut self,
        command: canterlot_proto::worker::ipc::GoalRequest,
    ) -> Result<(), SupervisorError> {
        // Смена актора исполнения может прислать ту же команду дважды: ключ живёт столько
        // же, сколько сопровождение, и адаптер получает её один раз, а итог пишется один раз.
        if !command.command_id.is_empty()
            && !self
                .known_goals
                .insert((command.command_id.clone(), command.dispatch_attempt))
        {
            return Ok(());
        }
        let reason = match self.apply_goal(&command).await {
            GoalCommandOutcome::Applied => return Ok(()),
            GoalCommandOutcome::Busy => "goal_busy",
            GoalCommandOutcome::NotApplicable => "goal_not_applicable",
            GoalCommandOutcome::Failed => "goal_failed",
        };
        self.reject_goal(&command, reason)
    }

    async fn apply_goal(
        &mut self,
        command: &canterlot_proto::worker::ipc::GoalRequest,
    ) -> GoalCommandOutcome {
        if matches!(
            self.lifecycle,
            Lifecycle::Stopping(_) | Lifecycle::Draining { .. }
        ) {
            return GoalCommandOutcome::NotApplicable;
        }
        let Some(action) = GoalAction::parse(&command.action) else {
            return GoalCommandOutcome::NotApplicable;
        };
        if action == GoalAction::Set && command.objective.is_empty() {
            return GoalCommandOutcome::NotApplicable;
        }
        let Some(adapter) = self.adapter.as_mut() else {
            return GoalCommandOutcome::NotApplicable;
        };
        let objective = (!command.objective.is_empty()).then_some(command.objective.as_str());
        adapter
            .goal_command(action, objective, command.token_budget)
            .await
    }

    fn reject_goal(
        &mut self,
        command: &canterlot_proto::worker::ipc::GoalRequest,
        reason: &str,
    ) -> Result<(), SupervisorError> {
        // Запрос воркера прежней версии ключа не несёт: отказ нечем назвать.
        if command.command_id.is_empty() {
            return Ok(());
        }
        let reason = match &self.lifecycle {
            Lifecycle::Stopping(_) => "execution_stopped",
            // Журнал закрыт: записать отказ некуда. Команда остаётся у хаба сохранённой на
            // машине и после итога исполнения ничего не держит (откат смотрит только живые).
            Lifecycle::Draining { .. } => return Ok(()),
            _ if GoalAction::parse(&command.action).is_none()
                || (GoalAction::parse(&command.action) == Some(GoalAction::Set)
                    && command.objective.is_empty()) =>
            {
                "invalid_goal_command"
            }
            _ => reason,
        };
        self.record(Body::CommandRejected(
            canterlot_proto::worker::v1::CommandRejected {
                command_id: command.command_id.clone(),
                dispatch_attempt: command.dispatch_attempt,
                reason: reason.into(),
            },
        ))?;
        Ok(())
    }

    // Сжатие запускает отдельный период работы: во время хода его не начать.
    async fn on_compact(&mut self, id: String, attempt: u32) -> Result<(), SupervisorError> {
        if !self.known_compactions.insert((id.clone(), attempt)) {
            return Ok(());
        }
        if matches!(
            self.lifecycle,
            Lifecycle::Stopping(_) | Lifecycle::Draining { .. }
        ) {
            return self.compaction_record(&id, attempt, CompactionState::Superseded);
        }
        // Без compact_v1 хаб не примет ни эпизод, ни сброс контекста: сжатие прошло бы
        // без строки в ленте.
        if !self.compact_v1 {
            return self.compaction_record(&id, attempt, CompactionState::NotApplicable);
        }
        let (Some(command), None, Some(adapter)) = (
            Uuid::parse_str(&id).ok(),
            self.active_turn,
            self.adapter.as_mut(),
        ) else {
            return self.compaction_record(&id, attempt, CompactionState::NotApplicable);
        };
        match adapter.compact(command).await {
            CompactOutcome::Accepted => {
                // Удержание и единственная ожидающая команда ставятся до записи
                // намерения: события адаптера уже не обгонят pending_compaction.
                self.pending_compaction = Some((id.clone(), attempt));
                self.compaction_record(&id, attempt, CompactionState::SentToAgent)?;
                Ok(())
            }
            CompactOutcome::NotApplicable => {
                self.compaction_record(&id, attempt, CompactionState::NotApplicable)
            }
            CompactOutcome::Failed => self.compaction_record(&id, attempt, CompactionState::Failed),
        }
    }

    async fn on_stop(&mut self, force: bool) -> Result<(), SupervisorError> {
        match &mut self.lifecycle {
            Lifecycle::Stopping(state) => {
                if force && !state.force {
                    state.force = true;
                    if matches!(state.cause, StopCause::User { .. }) {
                        state.cause = StopCause::User { force: true };
                    }
                    state.next_round = Instant::now();
                    // Адаптер уходит вместе с задачей, а CLI убивает kill_on_drop.
                    if let Some(closing) = &self.closing {
                        closing.abort();
                    }
                }
                Ok(())
            }
            Lifecycle::Draining { .. } => Ok(()),
            Lifecycle::Starting => {
                self.start_attempted = true;
                self.begin_stop(StopCause::StartCancelled, force)
            }
            Lifecycle::Running => self.begin_stop(StopCause::User { force }, force),
        }
    }

    /// Остановка перед выключением машины. Уже идущая остановка сохраняет свою причину
    /// (остановка владельцем остаётся его решением), но получает тот же срок.
    fn on_machine_shutdown(&mut self, deadline: Duration) -> Result<(), SupervisorError> {
        let escalate_at = Instant::now() + deadline.saturating_sub(SHUTDOWN_KILL_RESERVE);
        tracing::info!(
            kind = "machine_shutdown",
            deadline_ms = deadline.as_millis() as u64,
            "stopping for machine shutdown"
        );
        match &mut self.lifecycle {
            Lifecycle::Draining { .. } => return Ok(()),
            Lifecycle::Stopping(_) => {}
            Lifecycle::Starting => {
                self.start_attempted = true;
                self.begin_stop(StopCause::MachineShutdown, false)?;
            }
            Lifecycle::Running => self.begin_stop(StopCause::MachineShutdown, false)?,
        }
        if let Lifecycle::Stopping(state) = &mut self.lifecycle {
            state.escalate_at = Some(
                state
                    .escalate_at
                    .map_or(escalate_at, |at| at.min(escalate_at)),
            );
        }
        Ok(())
    }

    /// Срок выключения вышел, а мягкая остановка ещё идёт: адаптер уходит вместе с
    /// задачей закрытия (CLI убивает kill_on_drop), остаток группы добивается коротко.
    fn escalate_overdue_stop(&mut self) {
        let Lifecycle::Stopping(state) = &mut self.lifecycle else {
            return;
        };
        if state.force || state.escalate_at.is_none_or(|at| Instant::now() < at) {
            return;
        }
        tracing::warn!(
            kind = "machine_shutdown_overdue",
            "soft stop missed the shutdown deadline; killing the group"
        );
        state.force = true;
        state.next_round = Instant::now();
        if let Some(closing) = &self.closing {
            closing.abort();
        }
    }

    fn begin_stop(&mut self, cause: StopCause, force: bool) -> Result<(), SupervisorError> {
        self.input_readiness.retire();
        match &mut self.lifecycle {
            Lifecycle::Stopping(_) | Lifecycle::Draining { .. } => return Ok(()),
            _ => {}
        }
        if matches!(cause, StopCause::Exited { .. }) {
            self.complete_interrupts()?;
        }
        self.close_requests(
            if matches!(cause, StopCause::User { .. } | StopCause::StartCancelled) {
                "interrupted"
            } else {
                "execution_terminal"
            },
        )?;
        self.state_record("stopping", "", "", false)?;
        self.lifecycle = Lifecycle::Stopping(StopState {
            cause,
            force,
            closed: false,
            next_round: Instant::now(),
            survivors_reported: 0,
            escalate_at: None,
        });
        Ok(())
    }

    async fn drive_stop(&mut self) -> Result<(), SupervisorError> {
        self.escalate_overdue_stop();
        let (force, closed, shutdown) = match &self.lifecycle {
            Lifecycle::Stopping(state)
                if self.terminate.is_none()
                    && self.closing.is_none()
                    && Instant::now() >= state.next_round =>
            {
                (state.force, state.closed, state.escalate_at.is_some())
            }
            _ => return Ok(()),
        };
        if !closed {
            if let Lifecycle::Stopping(state) = &mut self.lifecycle {
                state.closed = true;
            }
            self.fail_agent_calls().await;
            if let Some(mut adapter) = self.adapter.take() {
                let mode = if force {
                    CloseMode::Force
                } else {
                    CloseMode::Graceful
                };
                if shutdown {
                    adapter.set_stop_grace(self.spec.timers.stop_grace.min(SHUTDOWN_GRACE));
                }
                let containment = self.containment.clone();
                self.closing = Some(tokio::spawn(async move {
                    let _ = adapter.close(mode, &*containment).await;
                    adapter
                }));
                return Ok(());
            }
        }
        let grace = if force {
            Duration::from_millis(200)
        } else if shutdown {
            self.spec.timers.stop_grace.min(SHUTDOWN_GRACE)
        } else {
            self.spec.timers.stop_grace
        };
        let fake = self.faults.take_survivor(&self.exec_dir);
        let error = self.faults.take_error();
        let containment = self.containment.clone();
        self.terminate = Some(tokio::spawn(async move {
            if error {
                Err(ContainmentError::Process(rustix::io::Errno::PERM))
            } else if fake {
                Ok(Termination::Survivors(vec![Member {
                    pid: 0,
                    start_ticks: 0,
                }]))
            } else {
                containment.terminate(grace).await
            }
        }));
        Ok(())
    }

    async fn on_terminate(
        &mut self,
        result: Result<Result<Termination, ContainmentError>, tokio::task::JoinError>,
    ) -> Result<(), SupervisorError> {
        self.terminate = None;
        let empty = matches!(result, Ok(Ok(Termination::Empty)))
            && matches!(self.containment.populated(), Ok(false));
        if empty {
            self.terminal_git = self.cut_turn_git_facts().await;
            return self.finish_stop();
        }
        let survivors = match &result {
            Ok(Ok(Termination::Survivors(members))) => members.len(),
            _ => usize::MAX,
        };
        let report = match &mut self.lifecycle {
            Lifecycle::Stopping(state) => {
                state.next_round = Instant::now() + self.spec.timers.stop_retry;
                let report = survivors > 0 && state.survivors_reported != survivors;
                if report {
                    state.survivors_reported = survivors;
                }
                report
            }
            _ => false,
        };
        if report {
            self.record(Body::AdapterDiagnostic(AdapterDiagnostic {
                execution_id: self.spec.execution_id.to_string(),
                kind: "containment_survivors".into(),
                event_type: String::new(),
                ..Default::default()
            }))?;
        }
        Ok(())
    }

    fn finish_stop(&mut self) -> Result<(), SupervisorError> {
        let Lifecycle::Stopping(state) = &self.lifecycle else {
            return Ok(());
        };
        let cause = state.cause.clone();
        let cli_started = self.started.is_some();
        let (terminal, outcome, reason) = match cause {
            StopCause::User { force } if cli_started => (
                "stopped",
                if force { "force_stopped" } else { "user_stop" },
                "stopped",
            ),
            StopCause::User { .. } | StopCause::StartCancelled => {
                ("stopped", "start_cancelled", "stopped")
            }
            StopCause::StartFailed => ("failed", "start_failed", "start_failed"),
            StopCause::ForkFailed => ("failed", "fork_failed", "fork_failed"),
            StopCause::CodexStateBackfillStuck => (
                "failed",
                "codex_state_backfill_stuck",
                "codex_state_backfill_stuck",
            ),
            StopCause::InvalidInstructions => {
                ("failed", "invalid_instructions", "invalid_instructions")
            }
            StopCause::AuthRequired => ("failed", "auth_required", "auth_required"),
            StopCause::ProviderGoAccess => ("failed", "provider_go_access", "provider_go_access"),
            StopCause::ProviderRegion => ("failed", "provider_region", "provider_region"),
            StopCause::ProviderAccountDisabled => (
                "failed",
                "provider_account_disabled",
                "provider_account_disabled",
            ),
            StopCause::ProviderBilling => ("failed", "provider_billing", "provider_billing"),
            StopCause::CliIncompatible => ("failed", "cli_incompatible", "cli_incompatible"),
            StopCause::ContextExhausted => ("failed", "context_exhausted", "context_exhausted"),
            StopCause::StorageFailure => ("failed", "storage_failure", "storage_failure"),
            StopCause::MachineShutdown => ("stopped", "machine_shutdown", "stopped"),
            StopCause::ProtocolIncompatible => {
                ("failed", "protocol_incompatible", "protocol_incompatible")
            }
            StopCause::Exited { code, signal } => {
                let (terminal, outcome) = super::exit_outcome(code, signal, self.interrupted);
                (terminal, outcome, "process_exited")
            }
        };
        self.close_blocks(reason)?;
        self.complete_interrupts()?;
        if let Some((id, attempt)) = self.pending_compaction.take() {
            self.compaction_record(&id, attempt, CompactionState::Superseded)?;
        }
        // Открытый эпизод остановленного исполнения закрывает хаб при переходе
        // в терминальное состояние; в сопровождении он больше не держит занятость.
        self.compaction_episode = None;
        self.pending_steers.clear();
        // Форк не удался до передачи: первый ещё не переданный ввод отклоняется
        // причиной `fork_failed`, чтобы хаб повторил ветку текстом. Пока ни один ввод
        // исполнения не передан — иначе возможная передача уже была, и повторный текст
        // исполнил бы ввод дважды.
        let mut fork_failure = self.fork_pending
            && !self.fork_accepted
            && self.transmitted.is_empty()
            && self.started.is_some()
            && matches!(
                cause,
                StopCause::Exited { .. }
                    | StopCause::StartFailed
                    | StopCause::ForkFailed
                    | StopCause::ProtocolIncompatible
            );
        let mut keys: Vec<_> = self.inputs.keys().copied().collect();
        keys.sort();
        for key in keys {
            let state = self.inputs[&key].state;
            match state {
                InputState::Queued if fork_failure && !self.transmitted.contains(&key.0) => {
                    fork_failure = false;
                    self.finish_queued(key, InputState::Done);
                    self.record(Body::InputRejected(InputRejected {
                        command_id: key.0.to_string(),
                        dispatch_attempt: key.1,
                        reason: "fork_failed".into(),
                    }))?;
                }
                InputState::Queued => {
                    self.finish_queued(key, InputState::Done);
                    self.record(Body::DispatchDeferred(InputDispatchDeferred {
                        command_id: key.0.to_string(),
                        dispatch_attempt: key.1,
                        reason: "execution_stopped".into(),
                    }))?;
                }
                InputState::Transmitting
                    if !self.inputs[&key].accepted
                        && !self.reported.contains(&(key.0, key.1, "unconfirmed")) =>
                {
                    self.record(Body::AcceptanceUnconfirmed(InputAcceptanceUnconfirmed {
                        command_id: key.0.to_string(),
                        dispatch_attempt: key.1,
                        reason: "execution_terminal".into(),
                    }))?;
                }
                _ => {}
            }
        }
        self.state_record(terminal, outcome, "", false)?;
        if self.faults.will_abort("after_stopped_before_closed") {
            self.sj.flush()?;
        }
        self.faults.abort_at("after_stopped_before_closed");
        self.record(Body::JournalClosed(JournalClosed {
            execution_id: self.spec.execution_id.to_string(),
            generation: self.spec.generation,
            reason: outcome.into(),
        }))?;
        // Картинки, не опубликованные к закрытию журнала, отбрасываются вместе с каталогом исполнения.
        self.media.ready.clear();
        self.media.inflight = None;
        self.lifecycle = Lifecycle::Draining {
            outcome: outcome.into(),
        };
        tracing::info!(kind = "execution_closed", outcome, "execution closed");
        Ok(())
    }
}

/// Причина отказа ввода для журнала. `fork_failed` зарезервирована за типизированным
/// отказом шага форка: свободный текст CLI с тем же значением остаётся обычной причиной
/// и не запускает текстовый запасной путь хаба после передачи.
fn journal_rejection(reason: &str) -> String {
    let reason: String = reason.chars().take(128).collect();
    if reason == "fork_failed" {
        "rejected".into()
    } else {
        reason
    }
}

/// Причина остановки по ошибке запуска адаптера: `ForkFailed` — типизированный отказ
/// шага форка ветки, остальные коды — общий отказ запуска. Без рецепта ветки и
/// согласованной возможности это обычный отказ: так жил боковой чат OpenCode до T2.
fn start_cause(error: &crate::adapter::AdapterError, fork_pending: bool) -> StopCause {
    match error {
        crate::adapter::AdapterError::StartFailed(reason) => start_failure_cause(Some(*reason)),
        crate::adapter::AdapterError::ForkFailed if fork_pending => StopCause::ForkFailed,
        _ => StopCause::StartFailed,
    }
}

/// Причина остановки по отказу запуска: застрявший перенос базы Codex — свой исход.
fn start_failure_cause(reason: Option<&str>) -> StopCause {
    match reason {
        Some("cli_too_old") => StopCause::CliIncompatible,
        Some("codex_state_backfill_stuck") => StopCause::CodexStateBackfillStuck,
        _ => StopCause::StartFailed,
    }
}

/// Причина остановки по обязательной диагностике адаптера; неизвестная трактуется как несовместимость.
fn required_diagnostic_cause(kind: &str) -> StopCause {
    match kind {
        "auth_required" => StopCause::AuthRequired,
        "provider_go_access" => StopCause::ProviderGoAccess,
        "provider_region" => StopCause::ProviderRegion,
        "provider_account_disabled" => StopCause::ProviderAccountDisabled,
        "provider_billing" => StopCause::ProviderBilling,
        "cli_too_old" | "session_id_mismatch" => StopCause::CliIncompatible,
        // CLI не прислал init в срок запуска: протокол не нарушен, процесс не поднялся.
        "mcp_unavailable"
        | "mcp_isolation_failed"
        | "mcp_not_ready"
        | "restart_failed"
        | "cli_init_missing" => StopCause::StartFailed,
        _ => StopCause::ProtocolIncompatible,
    }
}

/// Отказ хаба по файлу `share_file` (причина `PutError::reason`) → код и текст для модели.
/// `share_unavailable` остаётся только за хабом без поддержки файлов и недоступным хабом;
/// названная хабом причина становится своим кодом, остальное — `share_rejected` с причиной.
fn share_refusal(reason: &str) -> (&'static str, String) {
    match reason {
        "too_large" => (
            "share_too_large",
            "the hub refused the file: it is larger than the hub limit of 50 MiB".into(),
        ),
        "invalid_name" => (
            "share_invalid_name",
            "the hub refused the file name; rename the file (at most 255 bytes, no control characters or path separators) and share it again".into(),
        ),
        "invalid_type" => (
            "share_invalid_type",
            "the hub refused the file type: the content does not match it (an image needs its signature; an empty file cannot be an image or a video)".into(),
        ),
        "invalid_text" => (
            "invalid_arguments",
            "the hub refused the title or the note: too long or contains control characters".into(),
        ),
        "rejected" => (
            "share_unavailable",
            "the hub does not accept shared files (rejected); the hub may need an update".into(),
        ),
        "hub_unreachable" => ("share_unavailable", "the hub is unreachable".into()),
        "io" => (
            "share_unreadable",
            "the prepared copy of the file could not be read; share it again".into(),
        ),
        "checksum_mismatch" => (
            "share_rejected",
            "the hub did not accept the file: the content did not match its checksum on the way; share it again".into(),
        ),
        other => (
            "share_rejected",
            format!("the hub did not accept the file ({other})"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use canterlot_proto::worker::v1::SessionCatalogEntry;

    use super::*;

    #[test]
    fn multiple_choice_scope_needs_flag_ordinary_codex_and_no_copy() {
        use canterlot_proto::worker::ipc::StartCli;
        let start = |flag: bool, profile: &str, isolate: bool, side: bool| StartCli {
            profile: profile.into(),
            multiple_choice_root: flag,
            isolate_mcp: isolate,
            canterlot_mcp: if side { "side".into() } else { String::new() },
            ..Default::default()
        };
        assert!(multiple_choice_scope(&start(true, "codex", false, false)));
        assert!(!multiple_choice_scope(&start(false, "codex", false, false)));
        assert!(!multiple_choice_scope(&start(
            true,
            "claude_code",
            false,
            false
        )));
        assert!(!multiple_choice_scope(&start(true, "codex", true, false)));
        assert!(!multiple_choice_scope(&start(true, "codex", false, true)));
        let mut fork = start(true, "codex", false, false);
        fork.fork_recipe = Some(canterlot_proto::worker::v1::ForkRecipe::default());
        assert!(!multiple_choice_scope(&fork));
        let mut native = start(true, "codex", false, false);
        native.fork_from_native = "thread-parent".into();
        assert!(!multiple_choice_scope(&native));
    }

    async fn start_text_block(supervisor: &mut Supervisor) -> Uuid {
        let block_id = Uuid::now_v7();
        supervisor
            .on_adapter_event(AdapterEvent::BlockStarted {
                main_assistant_text: false,
                block_id,
                kind: crate::adapter::BlockKind::Text,
                input_command_id: None,
                parent: None,
                agent: String::new(),
                model: String::new(),
                tool_name: None,
                summary: None,
                approved_by: None,
            })
            .await
            .unwrap();
        block_id
    }

    async fn push_text(supervisor: &mut Supervisor, block_id: Uuid, text: &str) {
        supervisor
            .on_adapter_event(AdapterEvent::BlockDelta {
                block_id,
                append: text.into(),
            })
            .await
            .unwrap();
    }

    fn deltas(bodies: &[Body]) -> Vec<&BlockDelta> {
        bodies
            .iter()
            .filter_map(|body| match body {
                Body::BlockDelta(delta) => Some(delta),
                _ => None,
            })
            .collect()
    }

    /// Наблюдаемый снимок MCP доходит до журнала одной записью и режется теми же
    /// потолками, что и остальные факты; новая запись заменяет прежнюю в хабе.
    #[tokio::test]
    async fn mcp_server_snapshot_reaches_the_journal_with_bounded_rows() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        supervisor.mcp_servers_v1 = true;
        let servers = (0..70)
            .map(|index| canterlot_proto::worker::v1::McpServerStatus {
                name: format!("{index:02}-{}", "x".repeat(140)),
                status: "s".repeat(70),
            })
            .collect();
        supervisor
            .on_adapter_event(AdapterEvent::McpServers { servers })
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        let snapshot = bodies
            .iter()
            .find_map(|body| match body {
                Body::McpServersChanged(fact) => Some(fact),
                _ => None,
            })
            .expect("snapshot recorded");
        assert_eq!(snapshot.servers.len(), 64);
        for server in &snapshot.servers {
            assert!(server.name.chars().count() <= 128);
            assert!(server.status.chars().count() <= 64);
        }
        supervisor
            .on_adapter_event(AdapterEvent::McpServers {
                servers: Vec::new(),
            })
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        let empty = bodies
            .iter()
            .filter_map(|body| match body {
                Body::McpServersChanged(fact) => Some(fact),
                _ => None,
            })
            .next_back()
            .expect("empty snapshot recorded");
        assert!(empty.servers.is_empty());
    }

    /// Признак происхождения основного текста доходит до журнала как есть, а начало без
    /// подтверждения остаётся false.
    #[tokio::test]
    async fn block_started_carries_main_text_provenance_to_the_journal() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        let block_id = Uuid::now_v7();
        supervisor
            .on_adapter_event(AdapterEvent::BlockStarted {
                block_id,
                kind: crate::adapter::BlockKind::Text,
                input_command_id: None,
                parent: None,
                agent: String::new(),
                model: String::new(),
                tool_name: None,
                summary: None,
                approved_by: None,
                main_assistant_text: true,
            })
            .await
            .unwrap();
        let plain = start_text_block(&mut supervisor).await;
        let bodies = shipped_bodies(&mut supervisor);
        let started = |id: Uuid| {
            bodies
                .iter()
                .find_map(|body| match body {
                    Body::BlockStarted(started) if started.block_id == id.to_string() => {
                        Some(started)
                    }
                    _ => None,
                })
                .expect("block start recorded")
        };
        assert!(started(block_id).main_assistant_text);
        assert!(!started(plain).main_assistant_text);
    }

    /// Подтверждённая ревизия инструкции доходит до журнала только у главного текста;
    /// обычный блок и блок без подтверждения остаются с нулём.
    #[tokio::test]
    async fn block_started_carries_the_installed_inline_revision() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().inline_revision = 6;
        let main = Uuid::now_v7();
        supervisor
            .on_adapter_event(AdapterEvent::BlockStarted {
                block_id: main,
                kind: crate::adapter::BlockKind::Text,
                input_command_id: None,
                parent: None,
                agent: String::new(),
                model: String::new(),
                tool_name: None,
                summary: None,
                approved_by: None,
                main_assistant_text: true,
            })
            .await
            .unwrap();
        let plain = start_text_block(&mut supervisor).await;
        let bodies = shipped_bodies(&mut supervisor);
        let started = |id: Uuid| {
            bodies
                .iter()
                .find_map(|body| match body {
                    Body::BlockStarted(started) if started.block_id == id.to_string() => {
                        Some(started)
                    }
                    _ => None,
                })
                .expect("block start recorded")
        };
        assert_eq!(started(main).inline_suggestion_revision, 6);
        assert_eq!(started(plain).inline_suggestion_revision, 0);
    }

    /// Мелкие дельты копятся в памяти блока и уходят одной записью только по сбросу.
    #[tokio::test]
    async fn small_deltas_are_held_until_a_flush() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        let block_id = start_text_block(&mut supervisor).await;
        for part in ["a", "b", "c"] {
            push_text(&mut supervisor, block_id, part).await;
        }
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            deltas(&bodies).is_empty(),
            "deltas must wait for the flush point"
        );
        supervisor.flush_deltas().unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        let recorded = deltas(&bodies);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].append, "abc");
        assert_eq!((recorded[0].base_rev, recorded[0].rev), (1, 2));
    }

    /// Любое не-дельта событие сначала дописывает накопленный текст: порядок хода
    /// и ревизий не меняется.
    #[tokio::test]
    async fn a_non_delta_event_flushes_pending_text_before_itself() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        let block_id = start_text_block(&mut supervisor).await;
        push_text(&mut supervisor, block_id, "abc").await;
        supervisor
            .on_adapter_event(AdapterEvent::Phase {
                phase: Phase::Generating,
                tool_name: None,
                summary: None,
            })
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        let delta_at = bodies
            .iter()
            .position(|body| matches!(body, Body::BlockDelta(_)))
            .expect("delta recorded");
        let phase_at = bodies
            .iter()
            .position(|body| matches!(body, Body::PhaseChanged(_)))
            .expect("phase recorded");
        assert!(delta_at < phase_at, "delta must precede the phase record");
        assert_eq!(deltas(&bodies)[0].append, "abc");
    }

    /// Финал видит уже ушедший текст: крупный финал дополняется только хвостом,
    /// а сумма дельт совпадает с его текстом.
    #[tokio::test]
    async fn a_block_final_flushes_pending_text_and_streams_the_missing_tail() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        let block_id = start_text_block(&mut supervisor).await;
        push_text(&mut supervisor, block_id, "abc").await;
        let text = format!("abc{}", "x".repeat(BLOCK_FINAL_INLINE_MAX_BYTES));
        supervisor
            .on_adapter_event(AdapterEvent::BlockFinal {
                block_id,
                text: text.clone(),
                summary: None,
            })
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        let streamed: String = deltas(&bodies)
            .iter()
            .map(|delta| delta.append.as_str())
            .collect();
        assert_eq!(streamed, text, "deltas carry exactly the final text");
        let final_block = bodies
            .iter()
            .find_map(|body| match body {
                Body::BlockFinal(final_block) => Some(final_block),
                _ => None,
            })
            .expect("final recorded");
        assert!(final_block.text_omitted);
        assert_eq!(final_block.checksum, checksum(&text));
        assert!(deltas(&bodies).iter().all(|delta| !delta.append.is_empty()));
    }

    /// Число записей, пакетов и синхронизаций на 1000 мелких дельт: до слияния это
    /// было 1001 запись, 1000 пакетов и 6000 синхронизаций.
    #[tokio::test(start_paused = true)]
    async fn a_thousand_small_deltas_cost_a_few_records() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        let block_id = start_text_block(&mut supervisor).await;
        supervisor.sj.enable_ship(0);
        let mut batches = 0usize;
        for index in 0..1000 {
            push_text(&mut supervisor, block_id, "0123456789abcdef").await;
            if index % 100 == 99 {
                // Проверка ack идёт раз в 500 мс, а не на каждую дельту.
                tokio::time::advance(Duration::from_millis(500)).await;
            }
            supervisor.sj.commit().unwrap();
            batches += ship_batches(&mut supervisor);
        }
        supervisor.flush_deltas().unwrap();
        supervisor.sj.commit().unwrap();
        batches += ship_batches(&mut supervisor);
        // Чистая остановка дописывает последнее подтверждение сразу.
        supervisor.sj.flush().unwrap();
        println!(
            "MEASURE records={} commits={} batches={} syncs={}",
            supervisor.sj.last_seq(),
            supervisor.sj.commits(),
            batches,
            supervisor.sj.syncs()
        );
        assert_eq!(
            supervisor.sj.last_seq(),
            9,
            "block_started plus eight coalesced deltas"
        );
        assert_eq!(batches, 8);
        assert!(
            supervisor.sj.syncs() < 100,
            "ack checkpoints are rare: {} syncs",
            supervisor.sj.syncs()
        );
    }

    /// Отправка журнала отказала: первая же попытка говорит об этом в лог, повтор не
    /// повторяет строку, а вернувшийся журнал отдаёт пакет без перезапуска.
    #[tokio::test]
    async fn a_failed_ship_logs_once_and_retries_after_the_journal_returns() {
        #[derive(Clone, Default)]
        struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (dir, mut supervisor, _state) = test_supervisor();
        supervisor.sj.enable_ship(0);
        let block_id = start_text_block(&mut supervisor).await;
        push_text(&mut supervisor, block_id, "abc").await;
        supervisor.sj.commit().unwrap();
        // Без подключения отправка не начинается.
        let (tx, mut rx) = mpsc::channel(8);
        supervisor.conns.insert(0, Conn { tx, attached: true });
        supervisor.attached = Some(0);
        let segment = std::fs::read_dir(dir.path().join("sj"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("seg-"))
            })
            .unwrap();
        let hidden = dir.path().join("seg-hidden.log");
        std::fs::rename(&segment, &hidden).unwrap();
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_target(false)
            .with_writer(move || writer.clone())
            .finish();
        {
            let _guard = tracing::subscriber::set_default(subscriber);
            assert!(supervisor.pump_shipping().is_err());
            assert!(supervisor.pump_shipping().is_err());
            let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
            assert_eq!(
                text.matches("journal_ship_failed").count(),
                1,
                "one line per failure streak: {text}"
            );
            assert_eq!(
                text.matches(&supervisor.spec.execution_id.to_string())
                    .count(),
                1,
                "the execution is named once: {text}"
            );
        }
        std::fs::rename(&hidden, &segment).unwrap();
        supervisor.pump_shipping().unwrap();
        assert!(
            rx.try_recv().is_ok(),
            "the batch goes out when the journal returns"
        );
    }

    fn attach_shipping(supervisor: &mut Supervisor) -> mpsc::Receiver<SupervisorToControl> {
        supervisor.sj.enable_ship(0);
        let (tx, rx) = mpsc::channel(8);
        supervisor.conns.insert(0, Conn { tx, attached: true });
        supervisor.attached = Some(0);
        rx
    }

    fn sj_segment(exec_dir: &std::path::Path) -> std::path::PathBuf {
        std::fs::read_dir(exec_dir.join("sj"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("seg-"))
            })
            .unwrap()
    }

    /// Журнал отказал в чтении перед передачей: остановка уже начинается, и ввод до CLI
    /// не доходит.
    #[tokio::test]
    async fn a_journal_read_failure_before_transmit_keeps_the_input_from_the_cli() {
        let (_dir, mut supervisor, state) = test_supervisor();
        let _shipped = attach_shipping(&mut supervisor);
        queue_owner(&mut supervisor);
        // Отказывает только чтение: намерение передачи ещё ложится в журнал.
        supervisor.sj.fail_reads = true;
        let sent = supervisor.try_transmit().await;
        assert!(sent.is_err_and(|error| error.is_storage_failure()));
        assert!(state.lock().unwrap().transmit_calls.is_empty());
        supervisor.sj.fail_reads = false;
        assert!(
            shipped_bodies(&mut supervisor)
                .iter()
                .any(|body| matches!(body, Body::TransmissionStarted(_))),
            "the failure must be the read, not the write of the intent"
        );
    }

    /// Испорченная запись не лечится повтором: ошибка выходит из цикла, а не уходит в
    /// ожидание хранилища.
    #[tokio::test]
    async fn a_corrupted_record_ends_the_loop_instead_of_retrying() {
        let (dir, mut supervisor, _state) = test_supervisor();
        let _shipped = attach_shipping(&mut supervisor);
        supervisor
            .record(Body::PhaseChanged(Default::default()))
            .unwrap();
        supervisor.sj.flush().unwrap();
        let segment = sj_segment(dir.path());
        let mut bytes = std::fs::read(&segment).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&segment, bytes).unwrap();
        let finished = supervisor.after_event().await;
        assert!(
            matches!(
                finished,
                Err(SupervisorError::Journal(
                    canterlot_journal::JournalError::Corrupted { .. }
                ))
            ),
            "{finished:?}"
        );
        assert!(supervisor.storage_retry.is_none());
    }

    fn ship_batches(supervisor: &mut Supervisor) -> usize {
        let mut batches = 0;
        while let Some(batch) = supervisor.sj.next_batch().unwrap() {
            let has_delta = batch.records.iter().any(|record| {
                matches!(
                    record.body.as_ref().and_then(|b| b.body.as_ref()),
                    Some(Body::BlockDelta(_))
                )
            });
            if has_delta {
                batches += 1;
            }
            let last = batch.records.last().map(|record| record.seq).unwrap_or(0);
            supervisor.sj.ack(last).unwrap();
        }
        batches
    }

    #[test]
    fn hub_refusals_of_a_shared_file_keep_their_reason() {
        use crate::media::PutError;
        let code =
            |message: &str| share_refusal(PutError::from_invalid_argument(message).reason()).0;
        assert_eq!(code("media_too_large"), "share_too_large");
        assert_eq!(code("media_invalid_name"), "share_invalid_name");
        assert_eq!(code("media_invalid_type"), "share_invalid_type");
        assert_eq!(code("media_invalid_text"), "invalid_arguments");
        // Хаб без поддержки share отвечает общим `media_invalid`.
        assert_eq!(code("media_invalid"), "share_unavailable");
        assert_eq!(
            share_refusal(PutError::Transport.reason()).0,
            "share_unavailable"
        );
        assert_eq!(
            share_refusal(PutError::Corrupt.reason()).0,
            "share_rejected"
        );
        let (code, message) = share_refusal(PutError::Conflict.reason());
        assert_eq!(code, "share_rejected");
        assert!(message.contains("conflict"), "{message}");
        assert_eq!(share_refusal(PutError::Io.reason()).0, "share_unreadable");
        let (_, message) = share_refusal("invalid_type");
        assert!(message.contains("empty file"), "{message}");
    }

    #[test]
    fn missing_init_stops_as_start_failure_not_protocol_incompatibility() {
        assert!(matches!(
            required_diagnostic_cause("cli_init_missing"),
            StopCause::StartFailed
        ));
        assert!(matches!(
            required_diagnostic_cause("unknown_required_event"),
            StopCause::ProtocolIncompatible
        ));
        assert!(matches!(
            required_diagnostic_cause("mcp_isolation_failed"),
            StopCause::StartFailed
        ));
        assert!(matches!(
            required_diagnostic_cause("mcp_not_ready"),
            StopCause::StartFailed
        ));
    }

    #[test]
    fn provider_refusals_stop_with_their_own_reason() {
        assert!(matches!(
            required_diagnostic_cause("provider_account_disabled"),
            StopCause::ProviderAccountDisabled
        ));
        assert!(matches!(
            required_diagnostic_cause("provider_billing"),
            StopCause::ProviderBilling
        ));
    }

    #[test]
    fn stuck_codex_state_backfill_keeps_its_reason() {
        assert!(matches!(
            start_failure_cause(Some("codex_state_backfill_stuck")),
            StopCause::CodexStateBackfillStuck
        ));
        assert!(matches!(
            start_failure_cause(Some("app_server_failed")),
            StopCause::StartFailed
        ));
        assert!(matches!(
            start_failure_cause(Some("cli_too_old")),
            StopCause::CliIncompatible
        ));
    }

    #[test]
    fn real_name_survives_for_kinds_that_carry_one() {
        for (kind, name, stored) in [
            (
                "unknown_notification",
                "thread/futureThing",
                "thread_futureThing",
            ),
            ("unsupported_server_request", "item/new/ask", "item_new_ask"),
            ("unsupported_elicitation", "openai/form", "openai_form"),
            ("unparsed_event", "permission.asked", "permission_asked"),
            ("unknown_event", "session.new", "session_new"),
            ("provider_failure", "rate_limit", "rate_limit"),
        ] {
            assert_eq!(diagnostic_event_type(kind, name), stored, "{kind}");
        }
    }

    #[test]
    fn sj_record_construction_omits_arbitrary_mock_field_names() {
        let mut labels: Vec<String> = (0..40).map(|n| format!("fixture_sj_field_{n}")).collect();
        labels.push("type".to_owned());
        let fact = diagnostic_fact(
            uuid::Uuid::now_v7().to_string(),
            "unknown_event",
            "record_too_large",
            false,
            &labels,
        );
        assert_eq!(fact.field_names, ["type"]);
        assert_eq!(fact.kind, "unknown_optional_event");
        assert_eq!(fact.event_type, "record_too_large");
        assert!(
            fact.field_names
                .iter()
                .all(|field| !field.starts_with("fixture_sj_field_")),
            "before recording to SJ, retain only the known field vocabulary"
        );
    }

    #[test]
    fn journal_fact_carries_only_bounded_names() {
        let raw: Vec<String> = canterlot_proto::diagnostics::FIELDS
            .iter()
            .copied()
            .map(str::to_owned)
            .chain(["bad key!".to_owned(), "x".repeat(200)])
            .collect();
        let fact = diagnostic_fact("e".into(), "unknown_event", "future", false, &raw);
        assert_eq!(fact.kind, "unknown_optional_event");
        assert_eq!(fact.event_type, "unknown_reason");
        assert_eq!(fact.field_names.len(), 32);
        assert!(fact.field_names.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(
            fact.field_names
                .iter()
                .all(|name| name.chars().count() <= 64)
        );
        assert!(
            fact.field_names
                .iter()
                .all(|name| { name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') })
        );
        assert!(
            diagnostic_fact("e".into(), "k", "k", true, &[])
                .field_names
                .is_empty()
        );
    }

    #[test]
    fn kinds_without_a_name_keep_their_own_label() {
        for kind in ["oversized_frame", "todo_lane_unknown", "unparsed_line"] {
            assert_eq!(diagnostic_event_type(kind, ""), kind);
        }
        assert_eq!(
            diagnostic_event_type("codex_warning", "codex_warning"),
            "codex_warning"
        );
    }

    #[derive(Default)]
    struct StubState {
        start_calls: usize,
        steer_calls: Vec<Uuid>,
        transmit_calls: Vec<Uuid>,
        agent_call_errors: Vec<(Uuid, String)>,
        ack_interrupt: bool,
        interrupt_calls: u32,
        steer_accept: bool,
        steer_transmitting: bool,
        steer_undetermined: bool,
        /// Прямой ввод вернётся адаптером как `Undetermined`: доказательство придёт позже событием.
        transmit_undetermined: bool,
        /// Адаптер держит переданный ввод за ходом CLI: доказательство придёт позже.
        native_input_epoch: u64,
        native_input_recovering: bool,
        transmit_queued: bool,
        decision_undetermined: bool,
        /// Запросы, по которым адаптер вернёт `Undetermined`, не трогая общий флаг.
        undetermined_requests: Vec<String>,
        /// Запросы, по которым адаптер подтвердит применение решения.
        applied_requests: Vec<String>,
        decision_calls: Vec<String>,
        /// Запросы, которые адаптер всё ещё держит у себя после `Undetermined`:
        /// брокер Claude после ошибки записи возвращает вызов в pending.
        pending_requests: Vec<String>,
        refused: Vec<String>,
        compact_calls: usize,
        /// События, которые адаптер уже отдал бы без ожидания.
        ready_events: std::collections::VecDeque<AdapterEvent>,
        goal_calls: u32,
        /// Что адаптер ответит на команду цели; без значения — `Applied`.
        goal_outcome: Option<crate::adapter::GoalCommandOutcome>,
        /// Точка разреза, которую адаптер назовёт для принятого ввода.
        fork_cut: Option<String>,
        /// Одноразовые доказательства устоявшегося хода по очереди забора.
        late_evidence: VecDeque<crate::adapter::LateSettledEvidence>,
        /// Тексты, ушедшие в адаптер.
        transmit_texts: Vec<String>,
        /// Ревизия инструкции подсказки, которую адаптер якобы установил.
        inline_revision: u64,
        /// Текст отказа, который адаптер вернёт вместо приёма ввода.
        reject_reason: Option<String>,
        /// Порядок «рецепт израсходован» и «ввод ушёл в адаптер».
        calls: Vec<&'static str>,
        /// Запросы каталога, дошедшие до адаптера.
        catalog_calls: Vec<RequestSessionCatalog>,
        /// Готовые ответы каталога по очереди: следующий вызов вернёт первый.
        catalog_ready: std::collections::VecDeque<SessionCatalogReply>,
        /// Вызовы без готового ответа висят до отправки тестом вручную.
        catalog_pending: bool,
        /// Отправители и стражи зависших вызовов: тест завершает или отзывает.
        catalog_senders: Vec<(
            tokio::sync::oneshot::Sender<SessionCatalogReply>,
            std::sync::Arc<crate::adapter::SessionCatalogGuard>,
        )>,
    }

    struct StubAdapter {
        state: std::sync::Arc<std::sync::Mutex<StubState>>,
        hold_compaction: bool,
    }

    #[async_trait::async_trait]
    impl Adapter for StubAdapter {
        fn native_input_ready_epoch(&self) -> Option<u64> {
            let state = self.state.lock().unwrap();
            (!state.native_input_recovering).then_some(state.native_input_epoch)
        }

        fn holds_input_during_compaction(&self) -> bool {
            self.hold_compaction
        }

        fn capabilities(&self) -> crate::adapter::Capabilities {
            crate::adapter::Capabilities {
                streaming: crate::adapter::Support::Supported,
                resume: crate::adapter::Support::Supported,
                interrupt: crate::adapter::Support::Supported,
                approvals: crate::adapter::Support::Supported,
                questions: crate::adapter::Support::Supported,
                background_work: crate::adapter::Support::Supported,
                interrupt_keeps_process: false,
            }
        }

        fn fork_cut(&self, _command_id: Uuid) -> Option<String> {
            self.state.lock().unwrap().fork_cut.clone()
        }
        fn inline_suggestion_revision(&self) -> u64 {
            self.state.lock().unwrap().inline_revision
        }

        fn take_late_settled_evidence(
            &mut self,
            command_id: Uuid,
            attempt: u32,
        ) -> Option<crate::adapter::LateSettledEvidence> {
            // Как настоящий адаптер: забор всегда удаляет голову очереди,
            // отдаётся она только при точной паре команда/попытка.
            let evidence = self.state.lock().unwrap().late_evidence.pop_front()?;
            (evidence.command_id == command_id && evidence.attempt == attempt).then_some(evidence)
        }

        fn retire_fork_recipe(&mut self) {
            self.state.lock().unwrap().calls.push("retire");
        }

        async fn prepare_transmission(
            &mut self,
            _input: &Transmission,
            _group: &dyn Containment,
        ) -> Result<(), &'static str> {
            self.state.lock().unwrap().calls.push("prepare");
            Ok(())
        }

        async fn start(
            &mut self,
            _spec: &StartSpec,
            _group: &dyn Containment,
        ) -> Result<crate::adapter::Started, crate::adapter::AdapterError> {
            self.state.lock().unwrap().start_calls += 1;
            Ok(crate::adapter::Started {
                native_conversation_id: "stub".into(),
                cli_pid: 0,
                cli_start_ticks: 0,
                fresh_fork: false,
            })
        }

        async fn transmit(
            &mut self,
            input: &Transmission,
            _group: &dyn Containment,
        ) -> TransmitOutcome {
            let mut state = self.state.lock().unwrap();
            state.calls.push("transmit");
            state.transmit_calls.push(input.command_id);
            state.transmit_texts.push(input.text.clone());
            drop(state);
            if self.state.lock().unwrap().transmit_queued {
                return TransmitOutcome::Transmitting;
            }
            if self.state.lock().unwrap().transmit_undetermined {
                return TransmitOutcome::Undetermined;
            }
            if let Some(reason) = self.state.lock().unwrap().reject_reason.clone() {
                return TransmitOutcome::Rejected(reason);
            }
            TransmitOutcome::Accepted(crate::adapter::Proof {
                command_id: input.command_id,
                kind: "stub_proof",
            })
        }

        async fn deliver_decision(
            &mut self,
            request_id: &str,
            _decision: &DecisionPayload,
        ) -> DecisionOutcome {
            let mut state = self.state.lock().unwrap();
            state.decision_calls.push(request_id.to_owned());
            if state.decision_undetermined
                || state
                    .undetermined_requests
                    .iter()
                    .any(|id| id == request_id)
            {
                state.pending_requests.push(request_id.to_owned());
                DecisionOutcome::Undetermined
            } else if state.applied_requests.iter().any(|id| id == request_id) {
                state
                    .pending_requests
                    .retain(|pending| pending != request_id);
                DecisionOutcome::Applied(crate::adapter::DecisionProof {
                    proof_kind: "stub_applied".into(),
                    payload: serde_json::json!({"request_id": request_id}),
                })
            } else {
                DecisionOutcome::NotApplied("stub".into())
            }
        }

        async fn interrupt(&mut self) -> InterruptOutcome {
            self.state.lock().unwrap().interrupt_calls += 1;
            if self.state.lock().unwrap().ack_interrupt {
                InterruptOutcome::Acknowledged
            } else {
                InterruptOutcome::NotApplicable
            }
        }

        async fn compact(&mut self, _command: Uuid) -> crate::adapter::CompactOutcome {
            self.state.lock().unwrap().compact_calls += 1;
            crate::adapter::CompactOutcome::Accepted
        }

        async fn goal_command(
            &mut self,
            _action: canterlot_proto::goals::GoalAction,
            _objective: Option<&str>,
            _token_budget: Option<i64>,
        ) -> crate::adapter::GoalCommandOutcome {
            let mut state = self.state.lock().unwrap();
            state.goal_calls += 1;
            state
                .goal_outcome
                .unwrap_or(crate::adapter::GoalCommandOutcome::Applied)
        }

        fn request_session_catalog(
            &mut self,
            request: RequestSessionCatalog,
        ) -> SessionCatalogHandle {
            let mut state = self.state.lock().unwrap();
            state.catalog_calls.push(request.clone());
            if let Some(reply) = state.catalog_ready.pop_front() {
                return SessionCatalogHandle::ready(reply);
            }
            if state.catalog_pending {
                let (handle, sender, guard) = SessionCatalogHandle::pending(
                    crate::adapter::catalog_deadline_after(Duration::from_secs(60)),
                );
                state.catalog_senders.push((sender, guard));
                return handle;
            }
            SessionCatalogHandle::ready(session_catalog_refusal(
                request,
                SessionCatalogStatus::Unavailable,
            ))
        }

        async fn refuse_request(&mut self, request_id: &str, _message: &str) {
            let mut state = self.state.lock().unwrap();
            state.refused.push(request_id.to_owned());
            state
                .pending_requests
                .retain(|pending| pending != request_id);
        }

        async fn steer(&mut self, input: &Transmission) -> SteerOutcome {
            let mut state = self.state.lock().unwrap();
            state.steer_calls.push(input.command_id);
            if state.steer_accept {
                SteerOutcome::Accepted(crate::adapter::Proof {
                    command_id: input.command_id,
                    kind: "stub_steer",
                })
            } else if state.steer_transmitting {
                SteerOutcome::Transmitting
            } else if state.steer_undetermined {
                SteerOutcome::Undetermined
            } else {
                SteerOutcome::NotApplicable("unsupported".into())
            }
        }

        async fn next_event(&mut self) -> AdapterEvent {
            let ready = self.state.lock().unwrap().ready_events.pop_front();
            match ready {
                Some(event) => event,
                None => std::future::pending().await,
            }
        }

        async fn agent_call_result(&mut self, call_id: Uuid, result: AgentCallResult) {
            let code = match &result {
                AgentCallResult::Ok(_) => "ok".to_owned(),
                AgentCallResult::Err { code, .. } => code.clone(),
            };
            self.state
                .lock()
                .unwrap()
                .agent_call_errors
                .push((call_id, code));
        }

        async fn close(
            &mut self,
            _mode: CloseMode,
            _group: &dyn Containment,
        ) -> Result<(), crate::adapter::AdapterError> {
            Ok(())
        }
    }

    fn test_supervisor() -> (
        tempfile::TempDir,
        Supervisor,
        std::sync::Arc<std::sync::Mutex<StubState>>,
    ) {
        test_supervisor_with_hold(true)
    }

    fn test_supervisor_with_hold(
        hold_compaction: bool,
    ) -> (
        tempfile::TempDir,
        Supervisor,
        std::sync::Arc<std::sync::Mutex<StubState>>,
    ) {
        let dir = tempfile::TempDir::new().unwrap();
        let sj = Sj::create(dir.path()).unwrap();
        let (media_jobs, _prepared) = mpsc::unbounded_channel();
        let (share_jobs, _share_prepared) = mpsc::unbounded_channel();
        let state = std::sync::Arc::new(std::sync::Mutex::new(StubState::default()));
        let adapter: Option<Box<dyn Adapter>> = Some(Box::new(StubAdapter {
            state: state.clone(),
            hold_compaction,
        }));
        let supervisor = Supervisor {
            attach_deadline: None,
            spec: SupervisorSpec {
                execution_id: Uuid::now_v7(),
                generation: 1,
                conversation_id: Uuid::now_v7(),
                protocol_version: canterlot_proto::limits::IPC_PROTOCOL_VERSION,
                ipc_socket: None,
                version_cache: None,
                agent_nice: 0,
                timers: Default::default(),
                periods: Default::default(),
                claude_code: None,
                codex: None,
                opencode: None,
                pi: None,
                delegate_mcp_servers: Vec::new(),
                usage_only_go_sources: BTreeSet::new(),
                native_go: None,
            },
            exec_dir: dir.path().to_owned(),
            secret: Vec::new(),
            sj,
            ship_stalled: false,
            containment: Arc::new(TreeContainment::new().unwrap()),
            faults: SupervisorFaults::from_env(),
            pid: 0,
            start_ticks: 0,
            adapter,
            adapter_exited: false,
            start_attempted: false,
            started: None,
            ready: true,
            lifecycle: Lifecycle::Running,
            closing: None,
            terminate: None,
            inputs: HashMap::new(),
            queue: VecDeque::new(),
            transmitted: HashSet::new(),
            cancel_marks: HashMap::new(),
            reported: HashSet::new(),
            pending_steers: HashMap::new(),
            steer_grace: STEER_IDLE_GRACE,
            active_turn: None,
            adopted_turn: None,
            turn_started: None,
            pilot_v1: false,
            todo_v1: false,
            mcp_servers_v1: false,
            compact_v1: true,
            send_now_v1: true,
            background_v1: false,
            session_tools_v1: false,
            prompt_suggestions: false,
            inline_suggestion_revision: 0,
            suggestion_turn: None,
            git_head: None,
            turn_cut: false,
            terminal_git: None,
            turn_merge_branches: Vec::new(),
            background_drop_reported: false,
            todo_drop_reported: false,
            provider: "claude_code".into(),
            harness: "claude_code".into(),
            fork_at_v1: false,
            fork_pending: false,
            fork_accepted: false,
            fork_workdir_note: false,
            open_blocks: BTreeMap::new(),
            delta_deadline: None,
            last_phase: None,
            last_progress_record: None,
            known_interrupts: HashSet::new(),
            known_goals: HashSet::new(),
            pending_interrupts: Vec::new(),
            known_compactions: HashSet::new(),
            pending_compaction: None,
            compaction_episode: None,
            interrupted: false,
            aborting_turn: false,
            agent_calls: HashMap::new(),
            conns: HashMap::new(),
            attached: None,
            unknown_ipc_logged: false,
            backlog_logged: false,
            next_conn: 0,
            workdir: None,
            source_workdir: None,
            media: MediaQueue::default(),
            media_jobs,
            shares: ShareQueue::default(),
            share_jobs,
            storage_retry: None,
            unconfirmed_cleanups: BTreeSet::new(),
            release: ReleaseGates::tests_with_project_skills_catalog(),
            go_start_binding: None,
            go_effective_binding: None,
            go_switch_blocked: false,
            go_start_command: None,
            named_only: false,
            native_go: Default::default(),
            input_readiness: Default::default(),
            #[cfg(feature = "test-seams")]
            input_audit: Default::default(),
            #[cfg(test)]
            native_test_adapter: None,
            pending_catalog: None,
            session_catalog_timeout: SESSION_CATALOG_TIMEOUT,
            late_fork: None,
            late_transmitted: HashMap::new(),
            late_spoiled: HashSet::new(),
        };
        (dir, supervisor, state)
    }

    // --- каталог исполнения -------------------------------------------------

    const CATALOG_CONN: u64 = 7;

    fn catalog_request(supervisor: &Supervisor) -> RequestSessionCatalog {
        RequestSessionCatalog {
            request_id: Uuid::now_v7().to_string(),
            conversation_id: supervisor.spec.conversation_id.to_string(),
            execution_id: supervisor.spec.execution_id.to_string(),
            execution_generation: supervisor.spec.generation,
            harness: "codex".into(),
        }
    }

    fn catalog_ready_reply(request: &RequestSessionCatalog, names: &[&str]) -> SessionCatalogReply {
        SessionCatalogReply {
            request: Some(request.clone()),
            status: SessionCatalogStatus::Ready as i32,
            snapshot_id: Uuid::now_v7().to_string(),
            entries: names
                .iter()
                .map(|name| SessionCatalogEntry {
                    selection_id: Uuid::now_v7().to_string(),
                    kind: SessionCatalogEntryKind::CodexProjectSkill as i32,
                    name: (*name).to_owned(),
                })
                .collect(),
        }
    }

    fn catalog_supervisor() -> (
        tempfile::TempDir,
        Supervisor,
        std::sync::Arc<std::sync::Mutex<StubState>>,
        mpsc::Receiver<SupervisorToControl>,
    ) {
        let (dir, mut supervisor, state) = test_supervisor();
        supervisor.harness = "codex".into();
        supervisor.started = Some(CliStarted {
            pid: 4242,
            start_ticks: 99,
            native_conversation_id: "thread-1".into(),
        });
        let (tx, rx) = mpsc::channel(64);
        supervisor
            .conns
            .insert(CATALOG_CONN, Conn { tx, attached: true });
        supervisor.attached = Some(CATALOG_CONN);
        supervisor.next_conn = CATALOG_CONN + 1;
        (dir, supervisor, state, rx)
    }

    async fn send_catalog(supervisor: &mut Supervisor, request: RequestSessionCatalog) {
        supervisor
            .on_control(Control::Message(
                CATALOG_CONN,
                ControlToSupervisor {
                    msg: Some(down::Msg::RequestSessionCatalog(request)),
                },
            ))
            .await
            .unwrap();
    }

    fn catalog_reply(rx: &mut mpsc::Receiver<SupervisorToControl>) -> SessionCatalogReply {
        match rx.try_recv() {
            Ok(message) => match message.msg {
                Some(up::Msg::SessionCatalog(reply)) => reply,
                _ => panic!("expected a session catalog reply"),
            },
            Err(error) => panic!("session catalog reply missing: {error}"),
        }
    }

    fn assert_catalog_refusal(
        reply: &SessionCatalogReply,
        request: &RequestSessionCatalog,
        status: SessionCatalogStatus,
    ) {
        assert_eq!(reply.status, status as i32);
        assert_eq!(reply.request.as_ref(), Some(request));
        assert!(reply.snapshot_id.is_empty(), "refusal carries no snapshot");
        assert!(reply.entries.is_empty(), "refusal carries no entries");
    }

    fn assert_no_message(rx: &mut mpsc::Receiver<SupervisorToControl>) {
        assert!(
            rx.try_recv().is_err(),
            "no message expected (disconnected counts: the sender is gone)"
        );
    }

    fn complete_pending_catalog(
        state: &std::sync::Arc<std::sync::Mutex<StubState>>,
        reply: SessionCatalogReply,
    ) -> std::sync::Arc<crate::adapter::SessionCatalogGuard> {
        let (sender, guard) = state
            .lock()
            .unwrap()
            .catalog_senders
            .pop()
            .expect("pending catalog sender");
        let _ = sender.send(reply);
        guard
    }

    #[test]
    fn released_supervisor_announces_go_execution_and_no_project_skills_catalog() {
        let released = attached_ipc_capabilities(ReleaseGates::RELEASE);
        assert!(
            released
                .iter()
                .any(|capability| capability == IPC_CAP_GO_EXECUTION_V1),
            "released supervisor must announce named Go execution"
        );
        assert!(
            !released
                .iter()
                .any(|capability| capability == IPC_CAP_SESSION_CATALOG_CODEX_V1
                    || capability == IPC_CAP_SESSION_CATALOG_PI_V1
                    || capability == IPC_CAP_SESSION_CATALOG_OPENCODE_V1)
        );
        let off = attached_ipc_capabilities(ReleaseGates::tests_with_go_off());
        assert!(
            !off.iter()
                .any(|capability| capability == IPC_CAP_GO_EXECUTION_V1),
            "explicit off seam must hide named Go execution"
        );
        let tests = attached_ipc_capabilities(ReleaseGates::tests_with_project_skills_catalog());
        assert!(
            tests
                .iter()
                .any(|capability| capability == IPC_CAP_SESSION_CATALOG_CODEX_V1
                    || capability == IPC_CAP_SESSION_CATALOG_PI_V1
                    || capability == IPC_CAP_SESSION_CATALOG_OPENCODE_V1),
            "the test seam must keep the positive protocol path available"
        );
    }

    #[tokio::test]
    async fn released_supervisor_refuses_catalog_before_the_adapter() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        supervisor.release = ReleaseGates::RELEASE;
        let request = catalog_request(&supervisor);
        send_catalog(&mut supervisor, request.clone()).await;
        assert_catalog_refusal(
            &catalog_reply(&mut rx),
            &request,
            SessionCatalogStatus::Unavailable,
        );
        assert!(
            state.lock().unwrap().catalog_calls.is_empty(),
            "the released supervisor must not call the adapter"
        );
    }

    #[tokio::test]
    async fn session_catalog_ready_is_returned_without_unrelated_activity() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        let request = catalog_request(&supervisor);
        state
            .lock()
            .unwrap()
            .catalog_ready
            .push_back(catalog_ready_reply(&request, &["review"]));
        let seq_before = supervisor.sj.next_seq();

        send_catalog(&mut supervisor, request.clone()).await;

        let reply = catalog_reply(&mut rx);
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.request.as_ref(), Some(&request));
        assert!(Uuid::parse_str(&reply.snapshot_id).is_ok());
        assert_eq!(reply.entries.len(), 1);
        assert_eq!(reply.entries[0].name, "review");
        assert_eq!(
            reply.entries[0].kind,
            SessionCatalogEntryKind::CodexProjectSkill as i32
        );
        assert!(Uuid::parse_str(&reply.entries[0].selection_id).is_ok());
        assert_eq!(
            state.lock().unwrap().catalog_calls,
            vec![request],
            "adapter asked exactly once"
        );
        assert!(state.lock().unwrap().transmit_calls.is_empty());
        assert_eq!(
            supervisor.sj.next_seq(),
            seq_before,
            "catalog request writes no journal entries"
        );
        assert!(supervisor.pending_catalog.is_none());
    }

    fn catalog_ready_reply_pi(
        request: &RequestSessionCatalog,
        names: &[&str],
    ) -> SessionCatalogReply {
        let mut reply = catalog_ready_reply(request, names);
        for entry in &mut reply.entries {
            entry.kind = SessionCatalogEntryKind::PiProjectSkill as i32;
        }
        reply
    }

    #[tokio::test]
    async fn session_catalog_pi_ready_reply_passes_with_pi_kind() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        supervisor.harness = "pi".into();
        let mut request = catalog_request(&supervisor);
        request.harness = "pi".into();
        state
            .lock()
            .unwrap()
            .catalog_ready
            .push_back(catalog_ready_reply_pi(&request, &["review", "triage"]));

        send_catalog(&mut supervisor, request.clone()).await;

        let reply = catalog_reply(&mut rx);
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.entries.len(), 2);
        assert!(
            reply
                .entries
                .iter()
                .all(|entry| entry.kind == SessionCatalogEntryKind::PiProjectSkill as i32)
        );
        assert_eq!(state.lock().unwrap().catalog_calls, vec![request]);
    }

    fn catalog_ready_reply_opencode(
        request: &RequestSessionCatalog,
        names: &[&str],
    ) -> SessionCatalogReply {
        let mut reply = catalog_ready_reply(request, names);
        for entry in &mut reply.entries {
            entry.kind = SessionCatalogEntryKind::OpencodeProjectSkill as i32;
        }
        reply
    }

    #[test]
    fn released_supervisor_also_hides_the_opencode_catalog_capability() {
        let released = attached_ipc_capabilities(ReleaseGates::RELEASE);
        assert!(
            !released
                .iter()
                .any(|capability| capability == IPC_CAP_SESSION_CATALOG_OPENCODE_V1)
        );
        let tests = attached_ipc_capabilities(ReleaseGates::tests_with_project_skills_catalog());
        assert!(
            tests
                .iter()
                .any(|capability| capability == IPC_CAP_SESSION_CATALOG_OPENCODE_V1)
        );
    }

    #[tokio::test]
    async fn session_catalog_opencode_ready_reply_passes_with_opencode_kind() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        supervisor.harness = "opencode".into();
        let mut request = catalog_request(&supervisor);
        request.harness = "opencode".into();
        state
            .lock()
            .unwrap()
            .catalog_ready
            .push_back(catalog_ready_reply_opencode(&request, &["review"]));

        send_catalog(&mut supervisor, request.clone()).await;

        let reply = catalog_reply(&mut rx);
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.request.as_ref(), Some(&request));
        assert_eq!(reply.entries.len(), 1);
        assert_eq!(
            reply.entries[0].kind,
            SessionCatalogEntryKind::OpencodeProjectSkill as i32
        );
        assert_eq!(state.lock().unwrap().catalog_calls, vec![request]);
    }

    #[tokio::test]
    async fn session_catalog_opencode_harness_rejects_other_kind_and_foreign_harness() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        supervisor.harness = "opencode".into();
        let foreign = catalog_request(&supervisor);
        send_catalog(&mut supervisor, foreign.clone()).await;
        let reply = catalog_reply(&mut rx);
        assert_catalog_refusal(&reply, &foreign, SessionCatalogStatus::Unavailable);
        assert!(state.lock().unwrap().catalog_calls.is_empty());

        let mut request = catalog_request(&supervisor);
        request.harness = "opencode".into();
        state
            .lock()
            .unwrap()
            .catalog_ready
            .push_back(catalog_ready_reply(&request, &["review"]));
        send_catalog(&mut supervisor, request.clone()).await;
        let reply = catalog_reply(&mut rx);
        assert_catalog_refusal(&reply, &request, SessionCatalogStatus::Unavailable);
        assert_eq!(state.lock().unwrap().catalog_calls, vec![request]);
    }

    #[tokio::test]
    async fn session_catalog_pi_harness_rejects_codex_kind_and_foreign_harness() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        supervisor.harness = "pi".into();
        // Чужой харнесс запроса: привязка не проходит, адаптер не зовётся.
        let foreign = catalog_request(&supervisor);
        send_catalog(&mut supervisor, foreign.clone()).await;
        let reply = catalog_reply(&mut rx);
        assert_catalog_refusal(&reply, &foreign, SessionCatalogStatus::Unavailable);
        assert!(
            state.lock().unwrap().catalog_calls.is_empty(),
            "foreign harness must not reach the adapter"
        );

        // Вид строки Codex под запросом Pi: форма ответа не сходится.
        let mut request = catalog_request(&supervisor);
        request.harness = "pi".into();
        state
            .lock()
            .unwrap()
            .catalog_ready
            .push_back(catalog_ready_reply(&request, &["review"]));
        send_catalog(&mut supervisor, request.clone()).await;
        let reply = catalog_reply(&mut rx);
        assert_catalog_refusal(&reply, &request, SessionCatalogStatus::Unavailable);
        assert_eq!(state.lock().unwrap().catalog_calls, vec![request]);
    }

    #[tokio::test]
    async fn session_catalog_ready_empty_list_is_ready_with_snapshot() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        let request = catalog_request(&supervisor);
        state
            .lock()
            .unwrap()
            .catalog_ready
            .push_back(catalog_ready_reply(&request, &[]));

        send_catalog(&mut supervisor, request.clone()).await;

        let reply = catalog_reply(&mut rx);
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.request.as_ref(), Some(&request));
        assert!(Uuid::parse_str(&reply.snapshot_id).is_ok());
        assert!(reply.entries.is_empty());
    }

    #[tokio::test]
    async fn session_catalog_wrong_binding_is_unavailable_without_adapter_call() {
        type Mutate = Box<dyn Fn(&mut RequestSessionCatalog)>;
        let mutations: Vec<Mutate> = vec![
            Box::new(|request| request.harness = "pi".into()),
            Box::new(|request| request.conversation_id = Uuid::now_v7().to_string()),
            Box::new(|request| {
                request.conversation_id = format!("{{{}}}", request.conversation_id)
            }),
            Box::new(|request| request.execution_id = Uuid::now_v7().to_string()),
            Box::new(|request| request.execution_id = format!("{{{}}}", request.execution_id)),
            Box::new(|request| request.execution_generation += 1),
            Box::new(|request| request.execution_generation = 0),
            Box::new(|request| request.request_id = String::new()),
            Box::new(|request| request.request_id = "not-a-uuid".into()),
            Box::new(|request| request.request_id = "00000000-0000-0000-0000-000000000000".into()),
            Box::new(|request| request.request_id = format!("{{{}}}", request.request_id)),
        ];
        for mutate in mutations {
            let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
            let mut request = catalog_request(&supervisor);
            mutate(&mut request);
            let seq_before = supervisor.sj.next_seq();

            send_catalog(&mut supervisor, request.clone()).await;

            let reply = catalog_reply(&mut rx);
            assert_catalog_refusal(&reply, &request, SessionCatalogStatus::Unavailable);
            assert!(
                state.lock().unwrap().catalog_calls.is_empty(),
                "invalid binding must not reach the adapter"
            );
            assert_eq!(supervisor.sj.next_seq(), seq_before);
        }
        // Харнесс живого запуска не Codex — тоже отказ без вызова.
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        supervisor.harness = "claude_code".into();
        let request = catalog_request(&supervisor);
        send_catalog(&mut supervisor, request.clone()).await;
        let reply = catalog_reply(&mut rx);
        assert_catalog_refusal(&reply, &request, SessionCatalogStatus::Unavailable);
        assert!(state.lock().unwrap().catalog_calls.is_empty());
    }

    #[tokio::test]
    async fn session_catalog_busy_gates_refuse_without_adapter_call() {
        enum Gate {
            Turn,
            QueuedInput,
            Compaction,
            OpenRequest,
            PendingCleanup,
        }
        for gate in [
            Gate::Turn,
            Gate::QueuedInput,
            Gate::Compaction,
            Gate::OpenRequest,
            Gate::PendingCleanup,
        ] {
            let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
            match gate {
                Gate::Turn => supervisor.active_turn = Some(Uuid::now_v7()),
                Gate::QueuedInput => {
                    queue_owner(&mut supervisor);
                }
                Gate::Compaction => {
                    supervisor.pending_compaction = Some(("compact-1".into(), 1));
                }
                Gate::OpenRequest => {
                    supervisor
                        .record(Body::RequestOpened(RequestOpened {
                            request_id: "req-1".into(),
                            execution_id: supervisor.spec.execution_id.to_string(),
                            generation: supervisor.spec.generation,
                            kind: "permission".into(),
                            payload_json: vec![1],
                        }))
                        .unwrap();
                }
                Gate::PendingCleanup => {
                    supervisor.unconfirmed_cleanups.insert("req-1".into());
                }
            }
            let request = catalog_request(&supervisor);
            let seq_before = supervisor.sj.next_seq();

            send_catalog(&mut supervisor, request.clone()).await;

            let reply = catalog_reply(&mut rx);
            assert_catalog_refusal(&reply, &request, SessionCatalogStatus::Busy);
            assert!(state.lock().unwrap().catalog_calls.is_empty());
            assert_eq!(supervisor.sj.next_seq(), seq_before);
        }
    }

    #[tokio::test]
    async fn session_catalog_unavailable_gates_refuse_without_adapter_call() {
        enum Gate {
            NotStarted,
            Exited,
            Fork,
            Restricted,
            Stopping,
        }
        for gate in [
            Gate::NotStarted,
            Gate::Exited,
            Gate::Fork,
            Gate::Restricted,
            Gate::Stopping,
        ] {
            let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
            match gate {
                Gate::NotStarted => supervisor.started = None,
                Gate::Exited => supervisor.adapter_exited = true,
                Gate::Fork => supervisor.fork_pending = true,
                Gate::Restricted => {
                    supervisor.spec.delegate_mcp_servers.push("side".into());
                }
                Gate::Stopping => {
                    supervisor.on_stop(false).await.unwrap();
                }
            }
            let request = catalog_request(&supervisor);

            send_catalog(&mut supervisor, request.clone()).await;

            let reply = catalog_reply(&mut rx);
            assert_catalog_refusal(&reply, &request, SessionCatalogStatus::Unavailable);
            assert!(state.lock().unwrap().catalog_calls.is_empty());
        }
    }

    #[tokio::test]
    async fn session_catalog_second_request_is_busy_and_first_completes() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        state.lock().unwrap().catalog_pending = true;
        let first = catalog_request(&supervisor);
        send_catalog(&mut supervisor, first.clone()).await;
        assert_no_message(&mut rx);

        let second = catalog_request(&supervisor);
        send_catalog(&mut supervisor, second.clone()).await;

        let reply = catalog_reply(&mut rx);
        assert_catalog_refusal(&reply, &second, SessionCatalogStatus::Busy);
        assert_eq!(state.lock().unwrap().catalog_calls, vec![first.clone()]);

        complete_pending_catalog(&state, catalog_ready_reply(&first, &["review"]));
        supervisor.drive_session_catalog();

        let reply = catalog_reply(&mut rx);
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.request.as_ref(), Some(&first));
        assert_eq!(reply.entries.len(), 1);
        assert!(supervisor.pending_catalog.is_none());
    }

    #[tokio::test]
    async fn session_catalog_ready_future_wakes_without_adapter_events() {
        use std::future::Future as _;
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        state.lock().unwrap().catalog_pending = true;
        let request = catalog_request(&supervisor);
        send_catalog(&mut supervisor, request.clone()).await;

        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        {
            let mut future = Box::pin(catalog_reply_ready(&mut supervisor.pending_catalog));
            assert!(
                future.as_mut().poll(&mut cx).is_pending(),
                "no wake before the adapter answers"
            );
            complete_pending_catalog(&state, catalog_ready_reply(&request, &["review"]));
            assert!(
                future.as_mut().poll(&mut cx).is_ready(),
                "ready future must complete after the adapter answers"
            );
        }
        supervisor.drive_session_catalog();

        let reply = catalog_reply(&mut rx);
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.request.as_ref(), Some(&request));
    }

    #[tokio::test]
    async fn session_catalog_reattach_drops_pending_without_stale_reply() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        state.lock().unwrap().catalog_pending = true;
        let request = catalog_request(&supervisor);
        send_catalog(&mut supervisor, request.clone()).await;
        assert!(supervisor.pending_catalog.is_some());

        let (tx8, mut rx8) = mpsc::channel(64);
        supervisor.conns.insert(
            CATALOG_CONN + 1,
            Conn {
                tx: tx8,
                attached: false,
            },
        );
        supervisor
            .on_control(Control::Message(
                CATALOG_CONN + 1,
                ControlToSupervisor {
                    msg: Some(down::Msg::Attach(canterlot_proto::worker::ipc::Attach {
                        go_native_input_reconcile_v1: None,
                        protocol_version: IPC_PROTOCOL_VERSION,
                        secret: Vec::new(),
                        execution_id: supervisor.spec.execution_id.to_string(),
                        generation: supervisor.spec.generation,
                    })),
                },
            ))
            .await
            .unwrap();
        let _ = rx8.try_recv();
        assert!(
            supervisor.pending_catalog.is_none(),
            "reattach must drop the pending request"
        );

        complete_pending_catalog(&state, catalog_ready_reply(&request, &["review"]));
        supervisor.drive_session_catalog();

        assert_no_message(&mut rx);
        assert_no_message(&mut rx8);
        assert_eq!(state.lock().unwrap().catalog_calls.len(), 1);
    }

    #[tokio::test]
    async fn session_catalog_disconnect_drops_pending() {
        let (_dir, mut supervisor, state, _rx) = catalog_supervisor();
        state.lock().unwrap().catalog_pending = true;
        let request = catalog_request(&supervisor);
        send_catalog(&mut supervisor, request.clone()).await;

        supervisor.drop_connection(CATALOG_CONN);

        assert!(supervisor.pending_catalog.is_none());
        complete_pending_catalog(&state, catalog_ready_reply(&request, &["review"]));
        supervisor.drive_session_catalog();
        assert!(supervisor.pending_catalog.is_none());
    }

    #[tokio::test]
    async fn session_catalog_timeout_is_busy_and_late_reply_is_dropped() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        supervisor.session_catalog_timeout = Duration::ZERO;
        state.lock().unwrap().catalog_pending = true;
        let request = catalog_request(&supervisor);

        send_catalog(&mut supervisor, request.clone()).await;

        let reply = catalog_reply(&mut rx);
        assert_catalog_refusal(&reply, &request, SessionCatalogStatus::Busy);
        assert!(supervisor.pending_catalog.is_none());
        assert_eq!(state.lock().unwrap().catalog_calls.len(), 1);

        complete_pending_catalog(&state, catalog_ready_reply(&request, &["review"]));
        supervisor.drive_session_catalog();
        assert_no_message(&mut rx);
    }

    #[tokio::test]
    async fn session_catalog_revoked_ready_reply_is_busy() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        state.lock().unwrap().catalog_pending = true;
        let request = catalog_request(&supervisor);
        send_catalog(&mut supervisor, request.clone()).await;

        let guard = complete_pending_catalog(&state, catalog_ready_reply(&request, &["review"]));
        guard.revoke();
        supervisor.drive_session_catalog();

        let reply = catalog_reply(&mut rx);
        assert_catalog_refusal(&reply, &request, SessionCatalogStatus::Busy);
    }

    #[tokio::test]
    async fn session_catalog_prefetched_reply_is_delivered_not_dropped() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        state.lock().unwrap().catalog_pending = true;
        let request = catalog_request(&supervisor);
        send_catalog(&mut supervisor, request.clone()).await;

        complete_pending_catalog(&state, catalog_ready_reply(&request, &["review"]));
        // Предзабор в том же опросе, что и гонка из разбора: ответ уже
        // закэширован в ручке до `drive_session_catalog`, терять его нельзя.
        let prefetched = supervisor
            .pending_catalog
            .as_mut()
            .expect("pending catalog")
            .handle
            .is_finished();
        assert!(prefetched, "reply must be prefetched into the handle");

        supervisor.drive_session_catalog();

        let reply = catalog_reply(&mut rx);
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.request.as_ref(), Some(&request));
        assert_eq!(reply.entries.len(), 1);
        assert!(supervisor.pending_catalog.is_none());
    }

    #[tokio::test]
    async fn session_catalog_prefetched_ready_after_adapter_exit_is_unavailable() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        state.lock().unwrap().catalog_pending = true;
        let request = catalog_request(&supervisor);
        send_catalog(&mut supervisor, request.clone()).await;

        complete_pending_catalog(&state, catalog_ready_reply(&request, &["review"]));
        // Ответ уже лёг в ручку до выхода: наружу он всё равно не уходит.
        supervisor.adapter_exited = true;
        supervisor.drive_session_catalog();

        let reply = catalog_reply(&mut rx);
        assert_catalog_refusal(&reply, &request, SessionCatalogStatus::Unavailable);
        assert!(supervisor.pending_catalog.is_none());
    }

    #[tokio::test]
    async fn session_catalog_closed_handle_publishes_nothing_and_connection_survives() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        state.lock().unwrap().catalog_pending = true;
        let request = catalog_request(&supervisor);
        send_catalog(&mut supervisor, request.clone()).await;

        let (sender, _guard) = state
            .lock()
            .unwrap()
            .catalog_senders
            .pop()
            .expect("pending catalog sender");
        drop(sender);
        supervisor.drive_session_catalog();

        assert_no_message(&mut rx);
        assert!(
            supervisor.pending_catalog.is_none(),
            "closed handle must finish the pending request silently"
        );

        // Соединение живо: следующий валидный запрос на нём работает.
        state.lock().unwrap().catalog_pending = false;
        let second = catalog_request(&supervisor);
        state
            .lock()
            .unwrap()
            .catalog_ready
            .push_back(catalog_ready_reply(&second, &["review"]));
        send_catalog(&mut supervisor, second.clone()).await;
        let reply = catalog_reply(&mut rx);
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.request.as_ref(), Some(&second));
    }

    #[tokio::test]
    async fn session_catalog_oversized_malformed_request_is_dropped_and_connection_survives() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        let valid = catalog_request(&supervisor);
        state
            .lock()
            .unwrap()
            .catalog_ready
            .push_back(catalog_ready_reply(&valid, &["review"]));
        let mut oversized = catalog_request(&supervisor);
        oversized.request_id = "x".repeat(70_000);
        let seq_before = supervisor.sj.next_seq();

        send_catalog(&mut supervisor, oversized).await;

        assert_no_message(&mut rx);
        assert!(
            state.lock().unwrap().catalog_calls.is_empty(),
            "oversized malformed input must not reach the adapter or be echoed"
        );
        assert_eq!(supervisor.attached, Some(CATALOG_CONN));
        assert_eq!(supervisor.sj.next_seq(), seq_before);
        assert!(supervisor.pending_catalog.is_none());

        // То же соединение: валидный запрос следом доставляется как обычно.
        send_catalog(&mut supervisor, valid.clone()).await;

        let reply = catalog_reply(&mut rx);
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.request.as_ref(), Some(&valid));
        assert_eq!(state.lock().unwrap().catalog_calls, vec![valid]);
    }

    #[tokio::test]
    async fn session_catalog_malformed_reply_is_unavailable_not_forwarded() {
        type Make = fn(&RequestSessionCatalog) -> SessionCatalogReply;
        let variants: Vec<Make> = vec![
            |request| {
                let mut reply = catalog_ready_reply(request, &["review"]);
                reply.request = Some(RequestSessionCatalog {
                    request_id: Uuid::now_v7().to_string(),
                    ..request.clone()
                });
                reply
            },
            |request| {
                let mut reply = catalog_ready_reply(request, &["review"]);
                reply.status = 0;
                reply
            },
            |request| {
                let mut reply = catalog_ready_reply(request, &["review"]);
                reply.snapshot_id = String::new();
                reply
            },
            |request| {
                let mut reply = catalog_ready_reply(request, &["review"]);
                reply.snapshot_id = "bogus".into();
                reply
            },
            |request| {
                let mut reply = catalog_ready_reply(request, &["review", "deploy"]);
                reply.entries[1].selection_id = reply.entries[0].selection_id.clone();
                reply
            },
            |request| {
                let mut reply = catalog_ready_reply(request, &["review"]);
                reply.entries[0].kind = 0;
                reply
            },
            |request| {
                let mut reply = catalog_ready_reply(request, &["review"]);
                reply.entries[0].name = "../secret".into();
                reply
            },
            |request| {
                let mut reply = catalog_ready_reply(request, &["review"]);
                reply.status = SessionCatalogStatus::Busy as i32;
                reply.snapshot_id = String::new();
                reply
            },
            |request| SessionCatalogReply {
                request: Some(request.clone()),
                status: SessionCatalogStatus::Ready as i32,
                snapshot_id: Uuid::now_v7().to_string(),
                entries: (0..257)
                    .map(|_| SessionCatalogEntry {
                        selection_id: Uuid::now_v7().to_string(),
                        kind: SessionCatalogEntryKind::CodexProjectSkill as i32,
                        name: "skill".into(),
                    })
                    .collect(),
            },
        ];
        for make in variants {
            let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
            let request = catalog_request(&supervisor);
            state
                .lock()
                .unwrap()
                .catalog_ready
                .push_back(make(&request));

            send_catalog(&mut supervisor, request.clone()).await;

            let reply = catalog_reply(&mut rx);
            assert_catalog_refusal(&reply, &request, SessionCatalogStatus::Unavailable);
            assert_eq!(state.lock().unwrap().catalog_calls.len(), 1);
        }
    }

    #[tokio::test]
    async fn session_catalog_input_arriving_while_pending_makes_ready_busy() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        state.lock().unwrap().catalog_pending = true;
        let request = catalog_request(&supervisor);
        send_catalog(&mut supervisor, request.clone()).await;

        queue_owner(&mut supervisor);
        complete_pending_catalog(&state, catalog_ready_reply(&request, &["review"]));
        supervisor.drive_session_catalog();

        let reply = catalog_reply(&mut rx);
        assert_catalog_refusal(&reply, &request, SessionCatalogStatus::Busy);
        assert!(
            state.lock().unwrap().transmit_calls.is_empty(),
            "queued input must not be transmitted by catalog handling"
        );
    }

    #[tokio::test]
    async fn session_catalog_stop_while_pending_makes_ready_unavailable() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        state.lock().unwrap().catalog_pending = true;
        let request = catalog_request(&supervisor);
        send_catalog(&mut supervisor, request.clone()).await;

        supervisor.on_stop(false).await.unwrap();
        let seq_before = supervisor.sj.next_seq();
        complete_pending_catalog(&state, catalog_ready_reply(&request, &["review"]));
        supervisor.drive_session_catalog();

        let reply = catalog_reply(&mut rx);
        assert_catalog_refusal(&reply, &request, SessionCatalogStatus::Unavailable);
        assert_eq!(
            supervisor.sj.next_seq(),
            seq_before,
            "finishing a catalog request writes no journal entries"
        );
        assert!(state.lock().unwrap().transmit_calls.is_empty());
    }

    #[tokio::test]
    async fn session_catalog_from_unknown_connection_is_ignored() {
        let (_dir, mut supervisor, state, mut rx) = catalog_supervisor();
        let request = catalog_request(&supervisor);

        supervisor
            .on_control(Control::Message(
                99,
                ControlToSupervisor {
                    msg: Some(down::Msg::RequestSessionCatalog(request)),
                },
            ))
            .await
            .unwrap();

        assert_no_message(&mut rx);
        assert!(state.lock().unwrap().catalog_calls.is_empty());
        assert!(supervisor.pending_catalog.is_none());
    }

    fn queue_owner(supervisor: &mut Supervisor) -> (Uuid, u32) {
        let id = Uuid::now_v7();
        supervisor.inputs.insert(
            (id, 1),
            Input {
                state: InputState::Queued,
                text: "held input".into(),
                accepted: false,
                files: Vec::new(),
                settings: None,
                merge_branches: Vec::new(),
                direct_owner_input: false,
                native_binding: None,
                native_steer: false,
                go_binding: None,
            },
        );
        supervisor.queue.push_back((id, 1));
        (id, 1)
    }

    fn shipped_bodies(supervisor: &mut Supervisor) -> Vec<Body> {
        // Цикл сбрасывает журнал после событий, тест — явно.
        supervisor.sj.flush().unwrap();
        let sj = &mut supervisor.sj;
        sj.enable_ship(0);
        let mut out = Vec::new();
        while let Some(batch) = sj.next_batch().unwrap() {
            let last = batch.records.last().map(|record| record.seq).unwrap_or(0);
            for record in batch.records {
                if let Some(body) = record.body.and_then(|record| record.body) {
                    out.push(body);
                }
            }
            sj.ack(last).unwrap();
            // Как в цикле сопровождения: подтверждение и компакция доходят до диска.
            sj.flush().unwrap();
        }
        out
    }

    fn assert_delivered_once_with_proof(
        supervisor: &mut Supervisor,
        state: &std::sync::Arc<std::sync::Mutex<StubState>>,
        key: (Uuid, u32),
    ) {
        assert_eq!(
            state.lock().unwrap().transmit_calls,
            vec![key.0],
            "held input is delivered exactly once"
        );
        assert!(supervisor.inputs[&key].accepted, "delivery proof recorded");
        let bodies = shipped_bodies(supervisor);
        assert!(
            bodies
                .iter()
                .any(|body| matches!(body, Body::InputAccepted(_))),
            "delivery proof shipped: {bodies:?}"
        );
        assert!(
            bodies
                .iter()
                .all(|body| !matches!(body, Body::AcceptanceUnconfirmed(_))),
            "no undetermined state: {bodies:?}"
        );
    }

    #[tokio::test]
    async fn owner_input_held_while_compaction_in_flight() {
        let (_dir, mut supervisor, state) = test_supervisor();
        // Ввод пришёл до границы сжатия: сжатие принято, итога ещё нет.
        supervisor.pending_compaction = Some(("compact-1".into(), 1));
        let key = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        assert!(
            state.lock().unwrap().transmit_calls.is_empty(),
            "no transmission while compaction is in flight"
        );
        assert!(matches!(supervisor.inputs[&key].state, InputState::Queued));
        assert!(supervisor.active_turn.is_none());
        // Итог сжатия снял hold: ввод уходит сам, по порядку.
        supervisor
            .on_adapter_event(AdapterEvent::Compacted { ok: true })
            .await
            .unwrap();
        supervisor.try_transmit().await.unwrap();
        assert_delivered_once_with_proof(&mut supervisor, &state, key);
    }

    #[tokio::test]
    async fn owner_input_held_after_compact_boundary_until_result() {
        let (_dir, mut supervisor, state) = test_supervisor();
        // Ввод пришёл между границей и служебным итогом: эпизод закрыт,
        // команда сжатия открыта, hold держится до Compacted.
        supervisor.pending_compaction = Some(("compact-1".into(), 1));
        supervisor
            .on_adapter_event(AdapterEvent::CompactionStarted { manual: true })
            .await
            .unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::CompactionFinished {
                manual: true,
                ok: true,
                pre_tokens: 41_000,
                post_tokens: 15_000,
            })
            .await
            .unwrap();
        assert!(
            supervisor.pending_compaction.is_some(),
            "boundary must not complete the compact command"
        );
        let key = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        assert!(
            state.lock().unwrap().transmit_calls.is_empty(),
            "no transmission before the service result is consumed"
        );
        assert!(matches!(supervisor.inputs[&key].state, InputState::Queued));
        supervisor
            .on_adapter_event(AdapterEvent::Compacted { ok: true })
            .await
            .unwrap();
        supervisor.try_transmit().await.unwrap();
        assert_delivered_once_with_proof(&mut supervisor, &state, key);
    }

    #[tokio::test]
    async fn server_side_compaction_does_not_hold_owner_input() {
        let (_dir, mut supervisor, state) = test_supervisor_with_hold(false);
        // Сжатие серверное (delivery "queue", как у OpenCode): hold не нужен,
        // ввод уходит сразу, как до фикса.
        supervisor.pending_compaction = Some(("compact-1".into(), 1));
        let key = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        assert_delivered_once_with_proof(&mut supervisor, &state, key);
    }

    /// Квитанция команды не закрывает эпизод ленты: Claude присылает
    /// `Compacted` раньше настоящего `CompactionFinished`, и синтетическое
    /// закрытие создало бы вторую строку истории.
    #[tokio::test]
    async fn compacted_does_not_settle_timeline_episode_before_real_finish() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        supervisor.pending_compaction = Some(("compact-1".into(), 1));
        supervisor
            .on_adapter_event(AdapterEvent::CompactionStarted { manual: true })
            .await
            .unwrap();
        let episode = supervisor.compaction_episode.as_ref().unwrap().0;
        supervisor
            .on_adapter_event(AdapterEvent::Compacted { ok: false })
            .await
            .unwrap();
        let mut bodies = shipped_bodies(&mut supervisor);
        assert!(
            !bodies
                .iter()
                .any(|body| matches!(body, Body::CompactionEvent(fact) if !fact.started)),
            "Compacted must not synthesize a timeline finish: {bodies:?}"
        );
        assert_eq!(
            supervisor.compaction_episode.map(|(id, _)| id),
            Some(episode),
            "the open episode belongs to its own finish"
        );
        assert_eq!(
            bodies
                .iter()
                .filter(|body| matches!(
                    body,
                    Body::CompactionStatus(fact)
                        if fact.command_id == "compact-1"
                            && fact.state == CompactionState::Failed as i32
                ))
                .count(),
            1
        );
        supervisor
            .on_adapter_event(AdapterEvent::CompactionFinished {
                manual: true,
                ok: false,
                pre_tokens: 0,
                post_tokens: 0,
            })
            .await
            .unwrap();
        bodies.extend(shipped_bodies(&mut supervisor));
        let starts: Vec<_> = bodies
            .iter()
            .filter_map(|body| match body {
                Body::CompactionEvent(fact) if fact.started => Some(fact),
                _ => None,
            })
            .collect();
        let finishes: Vec<_> = bodies
            .iter()
            .filter_map(|body| match body {
                Body::CompactionEvent(fact) if !fact.started => Some(fact),
                _ => None,
            })
            .collect();
        assert_eq!(starts.len(), 1, "{bodies:?}");
        assert_eq!(finishes.len(), 1, "{bodies:?}");
        assert_eq!(starts[0].id, finishes[0].id);
        assert_eq!(starts[0].id, episode.to_string());
    }

    /// Открытый автоэпизод не поглощается отказом ручной команды: он ждёт
    /// собственный конец, а команда получает свой один терминальный статус.
    #[tokio::test]
    async fn compacted_does_not_consume_open_auto_episode() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        supervisor.pending_compaction = Some(("compact-1".into(), 1));
        supervisor
            .on_adapter_event(AdapterEvent::CompactionStarted { manual: false })
            .await
            .unwrap();
        let episode = supervisor.compaction_episode.as_ref().unwrap().0;
        supervisor
            .on_adapter_event(AdapterEvent::Compacted { ok: false })
            .await
            .unwrap();
        let mut bodies = shipped_bodies(&mut supervisor);
        assert!(
            !bodies
                .iter()
                .any(|body| matches!(body, Body::CompactionEvent(fact) if !fact.started)),
            "{bodies:?}"
        );
        assert_eq!(
            supervisor.compaction_episode.map(|(id, _)| id),
            Some(episode)
        );
        supervisor
            .on_adapter_event(AdapterEvent::CompactionFinished {
                manual: false,
                ok: false,
                pre_tokens: 0,
                post_tokens: 0,
            })
            .await
            .unwrap();
        bodies.extend(shipped_bodies(&mut supervisor));
        let finishes: Vec<_> = bodies
            .iter()
            .filter_map(|body| match body {
                Body::CompactionEvent(fact) if !fact.started => Some(fact),
                _ => None,
            })
            .collect();
        assert_eq!(finishes.len(), 1, "{bodies:?}");
        assert_eq!(finishes[0].id, episode.to_string());
        assert!(!finishes[0].manual);
        assert_eq!(
            bodies
                .iter()
                .filter(|body| matches!(body, Body::CompactionEvent(fact) if fact.started))
                .count(),
            1,
            "{bodies:?}"
        );
    }

    /// Отказ записи в stdin CLI останавливает исполнение и даёт один
    /// `Superseded`, не отправляя удержанный ввод в сломанный CLI.
    #[tokio::test]
    async fn transport_write_failure_supersedes_pending_compaction_without_input() {
        let (_dir, mut supervisor, state) = test_supervisor();
        supervisor.pending_compaction = Some(("compact-1".into(), 1));
        let key = queue_owner(&mut supervisor);
        supervisor
            .on_adapter_event(AdapterEvent::Diagnostic {
                kind: "pi_rpc_write_failed",
                event_type: "pi_rpc_write_failed".into(),
                required: true,
                field_names: Vec::new(),
            })
            .await
            .unwrap();
        assert!(matches!(supervisor.lifecycle, Lifecycle::Stopping(_)));
        supervisor.adapter_exited = true;
        supervisor.finish_stop().unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        let statuses: Vec<_> = bodies
            .iter()
            .filter_map(|body| match body {
                Body::CompactionStatus(fact) if fact.command_id == "compact-1" => Some(fact),
                _ => None,
            })
            .collect();
        assert_eq!(statuses.len(), 1, "{statuses:?}");
        assert_eq!(statuses[0].state, CompactionState::Superseded as i32);
        assert!(state.lock().unwrap().transmit_calls.is_empty());
        assert!(
            !bodies.iter().any(|body| matches!(
                body,
                Body::TransmissionStarted(fact) if fact.command_id == key.0.to_string()
            )),
            "{bodies:?}"
        );
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::DispatchDeferred(fact)
                if fact.command_id == key.0.to_string()
                    && fact.reason == "execution_stopped"
        )));
    }

    fn steer_deliver(
        supervisor: &Supervisor,
        running_command: Uuid,
        text: &str,
    ) -> canterlot_proto::worker::ipc::Deliver {
        use canterlot_proto::worker::v1::{
            Command, ContentBlock, SteerInput, TextBlock, command::Kind,
        };
        let steer_id = Uuid::now_v7();
        canterlot_proto::worker::ipc::Deliver {
            command: Some(Command {
                command_id: steer_id.to_string(),
                dispatch_attempt: 0,
                execution_id: supervisor.spec.execution_id.to_string(),
                execution_generation: supervisor.spec.generation,
                kind: Some(Kind::SteerInput(SteerInput {
                    input_id: Uuid::now_v7().to_string(),
                    conversation_id: supervisor.spec.conversation_id.to_string(),
                    content: vec![ContentBlock {
                        block: Some(canterlot_proto::worker::v1::content_block::Block::Text(
                            TextBlock {
                                text: text.to_owned(),
                            },
                        )),
                    }],
                    settings: None,
                    expected_running_command_id: running_command.to_string(),
                })),
            }),
            files: Vec::new(),
        }
    }

    fn steer_key(deliver: &canterlot_proto::worker::ipc::Deliver) -> (Uuid, u32) {
        let command = deliver.command.as_ref().unwrap();
        (
            Uuid::parse_str(&command.command_id).unwrap(),
            command.dispatch_attempt,
        )
    }

    #[tokio::test]
    async fn deliver_stores_hub_text_verbatim_for_later_transmission() {
        // Сопровождение не держит текст очереди заранее: что прислал хаб в
        // `deliver_input`, то и уйдёт агенту. Правка живёт только на хабе.
        use canterlot_proto::worker::v1::{
            Command, ContentBlock, DeliverInput, TextBlock, command::Kind,
        };
        let (_dir, mut supervisor, _state) = test_supervisor();
        let deliver_id = Uuid::now_v7();
        supervisor.on_deliver(canterlot_proto::worker::ipc::Deliver {
            command: Some(Command {
                command_id: deliver_id.to_string(),
                dispatch_attempt: 1,
                execution_id: supervisor.spec.execution_id.to_string(),
                execution_generation: supervisor.spec.generation,
                kind: Some(Kind::DeliverInput(DeliverInput {
                    input_id: Uuid::now_v7().to_string(),
                    conversation_id: supervisor.spec.conversation_id.to_string(),
                    content: vec![ContentBlock {
                        block: Some(canterlot_proto::worker::v1::content_block::Block::Text(
                            TextBlock {
                                text: "отредактировано на хабе".into(),
                            },
                        )),
                    }],
                    settings: None,
                    merge_branches: Vec::new(),
                    direct_owner_input: false,
                })),
            }),
            files: Vec::new(),
        });
        let stored = supervisor
            .inputs
            .get(&(deliver_id, 1))
            .expect("delivered input is stored");
        assert_eq!(stored.text, "отредактировано на хабе");
        assert!(matches!(stored.state, InputState::Queued));
    }

    #[tokio::test]
    async fn steer_into_running_turn_is_accepted_without_second_turn() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().steer_accept = true;
        // Ход идёт: ввод передан, ход активен.
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        assert_eq!(supervisor.active_turn, Some(first.0));
        // Вливание второго ввода в тот же ход. Даже если адаптер назвал бы точку
        // разреза, у влитого ввода её нет: он делит ход с предыдущим.
        state.lock().unwrap().fork_cut = Some("shared-turn".into());
        let deliver = steer_deliver(&supervisor, first.0, "send now");
        let key = steer_key(&deliver);
        supervisor.on_steer(deliver).await.unwrap();
        // Доказательство записано, ход тот же, сессия бежит.
        assert!(supervisor.inputs[&key].accepted);
        assert!(matches!(supervisor.inputs[&key].state, InputState::Done));
        assert_eq!(supervisor.active_turn, Some(first.0));
        assert!(matches!(supervisor.lifecycle, Lifecycle::Running));
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            bodies.iter().any(|body| matches!(
                body,
                Body::InputAccepted(accepted) if accepted.command_id == key.0.to_string()
                    && accepted.fork_cut.is_none()
            )),
            "steer proof shipped without a cut: {bodies:?}"
        );
        assert!(
            !bodies.iter().any(|body| matches!(
                body,
                Body::TransmissionStarted(started) if started.command_id == key.0.to_string()
            )) && !bodies
                .iter()
                .any(|body| matches!(body, Body::DispatchDeferred(_) | Body::InputRejected(_))),
            "no second turn, no refusal: {bodies:?}"
        );
        // Конец хода закрывает его как обычно, влитый ввод историю не ломает.
        supervisor
            .on_adapter_event(AdapterEvent::RunFinished {
                input_command_id: first.0,
                usage: Vec::new(),
                context_tokens: 0,
                context_window_tokens: 0,
                end: crate::adapter::RunEnd::Completed,
                error_category: None,
            })
            .await
            .unwrap();
        assert!(supervisor.active_turn.is_none());
    }

    #[tokio::test]
    async fn steer_without_turn_stays_queued_for_next_turn() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        let running = Uuid::now_v7();
        let deliver = steer_deliver(&supervisor, running, "too late");
        let key = steer_key(&deliver);
        supervisor.on_steer(deliver).await.unwrap();
        // Хода нет: ввод не записан, хаб вернёт его в очередь следующим ходом.
        assert!(!supervisor.inputs.contains_key(&key));
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            bodies.iter().any(|body| matches!(
                body,
                Body::DispatchDeferred(deferred)
                    if deferred.command_id == key.0.to_string() && deferred.reason == "steer_no_turn"
            )),
            "steer defers without taking the input: {bodies:?}"
        );
    }

    #[tokio::test]
    async fn steer_into_wrong_turn_stays_queued() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().steer_accept = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        // Ход другой команды: вливать некуда.
        let deliver = steer_deliver(&supervisor, Uuid::now_v7(), "stale");
        let key = steer_key(&deliver);
        supervisor.on_steer(deliver).await.unwrap();
        assert!(!supervisor.inputs.contains_key(&key));
        assert_eq!(supervisor.active_turn, Some(first.0));
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::DispatchDeferred(deferred)
                if deferred.command_id == key.0.to_string() && deferred.reason == "steer_no_turn"
        )));
        assert_eq!(state.lock().unwrap().transmit_calls, vec![first.0]);
    }

    #[tokio::test]
    async fn steer_during_open_request_or_compaction_defers() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        // Открытый запрос: вливать некуда, итог хода решит владелец.
        supervisor
            .on_adapter_event(AdapterEvent::RequestOpened {
                request_id: "req-1".into(),
                kind: "permission".into(),
                payload: serde_json::json!({"tool": "Bash"}),
            })
            .await
            .unwrap();
        let deliver = steer_deliver(&supervisor, first.0, "during prompt");
        supervisor.on_steer(deliver).await.unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::DispatchDeferred(deferred) if deferred.reason == "steer_request_open"
        )));
        supervisor
            .on_adapter_event(AdapterEvent::RequestClosed {
                request_id: "req-1".into(),
                reason: "answered".into(),
            })
            .await
            .unwrap();
        // Сжатие: тот же отказ, ввод остаётся в очереди.
        supervisor.pending_compaction = Some(("compact-1".into(), 1));
        let deliver = steer_deliver(&supervisor, first.0, "during compact");
        supervisor.on_steer(deliver).await.unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::DispatchDeferred(deferred) if deferred.reason == "steer_compacting"
        )));
    }

    #[tokio::test]
    async fn steer_undetermined_resolves_by_late_proof() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().steer_undetermined = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let deliver = steer_deliver(&supervisor, first.0, "unconfirmed");
        let key = steer_key(&deliver);
        supervisor.on_steer(deliver).await.unwrap();
        assert!(matches!(
            supervisor.inputs[&key].state,
            InputState::Transmitting
        ));
        assert!(
            supervisor.reported.contains(&(key.0, key.1, "unconfirmed")),
            "late proof is awaited, not dropped"
        );
        // Ход при этом чужой и продолжается.
        assert_eq!(supervisor.active_turn, Some(first.0));
        // Позднее доказательство закрывает вливание, ход не трогает.
        supervisor
            .on_adapter_event(AdapterEvent::InputAccepted { command_id: key.0 })
            .await
            .unwrap();
        assert!(supervisor.inputs[&key].accepted);
        assert_eq!(supervisor.active_turn, Some(first.0));
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::InputAccepted(accepted) if accepted.command_id == key.0.to_string()
        )));
    }

    /// Прямой ввод (не вливание) с `Undetermined`: хаб получает неподтверждение с точной
    /// попыткой, позднее событие адаптера записывает приём ровно один раз с той же
    /// попыткой; чужое доказательство и повторы журнал не плодят, передача одна.
    #[tokio::test]
    async fn direct_prompt_undetermined_resolves_by_late_proof_once() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().transmit_undetermined = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        assert_eq!(
            state.lock().unwrap().transmit_calls,
            vec![first.0],
            "one prompt only"
        );
        assert!(matches!(
            supervisor.inputs[&first].state,
            InputState::Transmitting
        ));
        assert!(!supervisor.inputs[&first].accepted);
        let bodies = shipped_bodies(&mut supervisor);
        let unconfirmed: Vec<_> = bodies
            .iter()
            .filter_map(|body| match body {
                Body::AcceptanceUnconfirmed(fact) if fact.command_id == first.0.to_string() => {
                    Some(fact)
                }
                _ => None,
            })
            .collect();
        assert_eq!(unconfirmed.len(), 1, "{bodies:?}");
        assert_eq!(unconfirmed[0].dispatch_attempt, 1);
        assert_eq!(unconfirmed[0].reason, "undetermined");
        assert!(
            bodies
                .iter()
                .all(|body| !matches!(body, Body::InputAccepted(_))),
            "{bodies:?}"
        );

        // Чужое доказательство приём не доказывает.
        supervisor
            .on_adapter_event(AdapterEvent::InputAccepted {
                command_id: Uuid::now_v7(),
            })
            .await
            .unwrap();
        assert!(!supervisor.inputs[&first].accepted);
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            bodies
                .iter()
                .all(|body| !matches!(body, Body::InputAccepted(_))),
            "{bodies:?}"
        );

        // Позднее настоящее доказательство: ровно один факт с точной командой и попыткой.
        supervisor
            .on_adapter_event(AdapterEvent::InputAccepted {
                command_id: first.0,
            })
            .await
            .unwrap();
        assert!(supervisor.inputs[&first].accepted);
        let bodies = shipped_bodies(&mut supervisor);
        let accepted: Vec<_> = bodies
            .iter()
            .filter_map(|body| match body {
                Body::InputAccepted(fact) => Some(fact),
                _ => None,
            })
            .collect();
        assert_eq!(accepted.len(), 1, "{bodies:?}");
        assert_eq!(accepted[0].command_id, first.0.to_string());
        assert_eq!(accepted[0].dispatch_attempt, 1);

        // Повтор того же события и конец хода приём заново не записывают.
        supervisor
            .on_adapter_event(AdapterEvent::InputAccepted {
                command_id: first.0,
            })
            .await
            .unwrap();
        supervisor
            .on_adapter_event(run_finished(first.0, crate::adapter::RunEnd::Completed))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::InputAccepted {
                command_id: first.0,
            })
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            bodies
                .iter()
                .all(|body| !matches!(body, Body::InputAccepted(_))),
            "replay must not record again: {bodies:?}"
        );
        assert_eq!(state.lock().unwrap().transmit_calls, vec![first.0]);
    }

    #[tokio::test]
    async fn slow_steer_proof_is_transmitting_without_pause() {
        let (_dir, mut supervisor, state) = test_supervisor();
        {
            let mut state = state.lock().unwrap();
            state.steer_transmitting = true;
            state.ack_interrupt = true;
        }
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let deliver = steer_deliver(&supervisor, first.0, "slow proof");
        let key = steer_key(&deliver);
        supervisor.on_steer(deliver).await.unwrap();
        // Кадр записан, доказательство ещё в пути: это передача, а не пауза.
        assert!(matches!(
            supervisor.inputs[&key].state,
            InputState::Transmitting
        ));
        assert!(!supervisor.inputs[&key].accepted);
        assert_eq!(supervisor.active_turn, Some(first.0));
        assert_eq!(supervisor.pending_steers.get(&key), Some(&None));
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            bodies.iter().any(|body| matches!(
                body,
                Body::TransmissionStarted(started) if started.command_id == key.0.to_string()
            )),
            "transmission started: {bodies:?}"
        );
        assert!(
            bodies
                .iter()
                .all(|body| !matches!(body, Body::AcceptanceUnconfirmed(_))),
            "no false pause: {bodies:?}"
        );
        // Сопровождение не занято ожиданием: прерывание проходит сразу.
        supervisor
            .on_interrupt(Uuid::now_v7().to_string(), 0)
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::InterruptStatus(status)
                if status.state == InterruptState::Acknowledged as i32
        )));
        // Доказательство пришло: ввод принят, ход чужой и цел.
        supervisor
            .on_adapter_event(AdapterEvent::InputAccepted { command_id: key.0 })
            .await
            .unwrap();
        assert!(supervisor.inputs[&key].accepted);
        assert!(supervisor.pending_steers.is_empty());
        assert_eq!(supervisor.active_turn, Some(first.0));
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::InputAccepted(accepted) if accepted.command_id == key.0.to_string()
        )));
    }

    /// CLI снял влитое сообщение с очереди: это точный отказ, а не «приём не
    /// подтверждён». Ввод больше не ждёт доказательства и не тревожит владельца
    /// предупреждением о возможном дубле.
    #[tokio::test]
    async fn steer_cancelled_by_the_cli_is_an_exact_rejection_not_an_unconfirmed_one() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().steer_transmitting = true;
        supervisor.steer_grace = Duration::ZERO;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let deliver = steer_deliver(&supervisor, first.0, "dropped by the cli");
        let key = steer_key(&deliver);
        supervisor.on_steer(deliver).await.unwrap();
        assert_eq!(supervisor.pending_steers.get(&key), Some(&None));
        supervisor
            .on_adapter_event(AdapterEvent::InputRejected {
                command_id: key.0,
                reason: "cli_cancelled".into(),
            })
            .await
            .unwrap();
        assert!(supervisor.pending_steers.is_empty());
        assert!(!supervisor.inputs.contains_key(&key));
        // Конец хода и истёкший срок простоя уже ничего не добавляют.
        supervisor
            .on_adapter_event(AdapterEvent::RunFinished {
                input_command_id: first.0,
                usage: Vec::new(),
                context_tokens: 0,
                context_window_tokens: 0,
                end: crate::adapter::RunEnd::Interrupted,
                error_category: None,
            })
            .await
            .unwrap();
        supervisor.expire_pending_steers().unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        let rejected: Vec<_> = bodies
            .iter()
            .filter_map(|body| match body {
                Body::InputRejected(rejected) if rejected.command_id == key.0.to_string() => {
                    Some((rejected.dispatch_attempt, rejected.reason.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(rejected, vec![(key.1, "cli_cancelled")], "{bodies:?}");
        assert!(
            bodies
                .iter()
                .all(|body| !matches!(body, Body::AcceptanceUnconfirmed(_))),
            "no duplicate warning: {bodies:?}"
        );
        // Повторный отказ по тому же вводу и отказ по неизвестному вводу ничего не пишут.
        supervisor
            .on_adapter_event(AdapterEvent::InputRejected {
                command_id: key.0,
                reason: "cli_cancelled".into(),
            })
            .await
            .unwrap();
        assert!(
            shipped_bodies(&mut supervisor)
                .iter()
                .all(|body| !matches!(body, Body::InputRejected(_)))
        );
    }

    #[tokio::test]
    async fn steer_without_proof_after_turn_end_becomes_unconfirmed_after_grace() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().steer_transmitting = true;
        supervisor.steer_grace = Duration::from_millis(20);
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let deliver = steer_deliver(&supervisor, first.0, "never replayed");
        let key = steer_key(&deliver);
        supervisor.on_steer(deliver).await.unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::RunFinished {
                input_command_id: first.0,
                usage: Vec::new(),
                context_tokens: 0,
                context_window_tokens: 0,
                end: crate::adapter::RunEnd::Completed,
                error_category: None,
            })
            .await
            .unwrap();
        assert!(
            supervisor
                .pending_steers
                .get(&key)
                .is_some_and(|idle| idle.is_some()),
            "idle period started"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
        supervisor.expire_pending_steers().unwrap();
        assert!(supervisor.pending_steers.is_empty());
        assert!(supervisor.reported.contains(&(key.0, key.1, "unconfirmed")));
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::AcceptanceUnconfirmed(unconfirmed)
                if unconfirmed.command_id == key.0.to_string()
                    && unconfirmed.reason == "undetermined"
        )));
        // Позднее доказательство после тревоги всё ещё принимается.
        supervisor
            .on_adapter_event(AdapterEvent::InputAccepted { command_id: key.0 })
            .await
            .unwrap();
        assert!(supervisor.inputs[&key].accepted);
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::InputAccepted(accepted) if accepted.command_id == key.0.to_string()
        )));
    }

    /// Журнал закрыт (`finish_stop` поставил терминальные записи в очередь), а хаб ещё
    /// видит прежнее состояние и шлёт steer. Ответ идёт по IPC, как любой команде закрытого
    /// исполнения, и итог фиксирует воркер в CJ: в закрытый SJ ничего не дописывается,
    /// и сопровождение не падает, теряя очередь с итогом исполнения.
    #[tokio::test]
    async fn a_late_steer_after_the_journal_closed_is_answered_without_touching_the_sj() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .begin_stop(StopCause::StorageFailure, false)
            .unwrap();
        supervisor.adapter_exited = true;
        supervisor.finish_stop().unwrap();
        assert!(matches!(supervisor.lifecycle, Lifecycle::Draining { .. }));
        let (tx, mut rx) = mpsc::channel(8);
        supervisor.conns.insert(0, Conn { tx, attached: true });
        supervisor.attached = Some(0);
        let next = supervisor.sj.next_seq();
        let deliver = steer_deliver(&supervisor, first.0, "too late");
        let key = steer_key(&deliver);
        supervisor.on_steer(deliver).await.unwrap();
        assert_eq!(supervisor.sj.next_seq(), next, "nothing is appended");
        let reply = rx.try_recv().expect("the steer is answered");
        assert!(matches!(
            reply.msg,
            Some(up::Msg::DeliverAck(ack))
                if ack.command_id == key.0.to_string()
                    && ack.dispatch_attempt == key.1
                    && ack.result == "execution_closed"
        ));
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::ExecutionState(fact) if fact.outcome == "storage_failure"
        )));
        assert!(matches!(bodies.last(), Some(Body::JournalClosed(_))));
    }

    /// Журнал не пишется, а группа не опустела: сопровождение долго стоит в остановке.
    /// Очередь записи в памяти не растёт от новых команд сверх предела: сжатия,
    /// прерывания и решения не принимаются (решение и вливание получают ответ закрытого
    /// исполнения, итог фиксирует воркер в CJ), а обязательные итоги остановки
    /// по-прежнему встают в очередь.
    #[tokio::test]
    async fn a_full_sj_backlog_stops_accepting_commands_but_keeps_terminal_records() {
        use canterlot_proto::worker::ipc::{
            CompactRequest, InterruptRequest, control_to_supervisor::Msg as Down,
        };
        let (_dir, mut supervisor, _state) = test_supervisor();
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .begin_stop(StopCause::StorageFailure, false)
            .unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        supervisor.conns.insert(0, Conn { tx, attached: true });
        supervisor.attached = Some(0);
        supervisor.sj.set_backlog_limit(1);
        assert!(supervisor.sj.backlog_full());
        let next = supervisor.sj.next_seq();
        let steer = steer_deliver(&supervisor, first.0, "late");
        let steer_key = steer_key(&steer);
        let messages = vec![
            Down::Compact(CompactRequest {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
            }),
            Down::Interrupt(InterruptRequest {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                ..Default::default()
            }),
            Down::DeliverDecision(DeliverDecision {
                request_id: "r1".into(),
                decision_id: "d1".into(),
                generation: supervisor.spec.generation,
                ..Default::default()
            }),
            Down::Deliver(steer),
        ];
        for message in messages {
            supervisor
                .on_control(Control::Message(
                    0,
                    ControlToSupervisor { msg: Some(message) },
                ))
                .await
                .unwrap();
        }
        assert_eq!(supervisor.sj.next_seq(), next, "no command adds records");
        let mut replies = Vec::new();
        while let Ok(reply) = rx.try_recv() {
            replies.push(reply.msg);
        }
        assert!(replies.iter().any(|reply| matches!(
            reply,
            Some(up::Msg::DecisionAck(ack))
                if ack.decision_id == "d1" && ack.result == "execution_closed"
        )));
        assert!(replies.iter().any(|reply| matches!(
            reply,
            Some(up::Msg::DeliverAck(ack))
                if ack.command_id == steer_key.0.to_string()
                    && ack.result == "execution_stopped"
        )));
        supervisor.adapter_exited = true;
        supervisor.finish_stop().unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::ExecutionState(fact) if fact.outcome == "storage_failure"
        )));
        assert!(matches!(bodies.last(), Some(Body::JournalClosed(_))));
    }

    /// Запись в SJ отказывает, чтение работает (как при заполненном диске).
    fn set_sj_writable(exec_dir: &std::path::Path, writable: bool) {
        use std::os::unix::fs::PermissionsExt;
        let sj = exec_dir.join("sj");
        let (dir_mode, file_mode) = if writable {
            (0o700, 0o600)
        } else {
            (0o500, 0o400)
        };
        for entry in std::fs::read_dir(&sj).unwrap().flatten() {
            if entry.file_name().to_string_lossy().starts_with("seg-") {
                std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(file_mode))
                    .unwrap();
            }
        }
        std::fs::set_permissions(&sj, std::fs::Permissions::from_mode(dir_mode)).unwrap();
    }

    /// Пока хранилище отказывает, должный `ack` не должен будить цикл раньше повтора:
    /// иначе срок подтверждения в прошлом крутит цикл на 100% CPU.
    #[tokio::test(start_paused = true)]
    async fn an_owed_ack_does_not_wake_the_loop_before_the_storage_retry() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        supervisor
            .record(Body::PhaseChanged(Default::default()))
            .unwrap();
        supervisor.sj.flush().unwrap();
        let last = supervisor.sj.last_seq();
        supervisor.sj.ack(last).unwrap();
        assert!(!supervisor.sj.fully_acked());
        let ack_at = supervisor
            .sj
            .ack_deadline()
            .expect("an owed ack has a deadline");
        let mut retry_at = ack_at + STORAGE_RETRY;
        supervisor.storage_retry = Some(retry_at);
        let mut previous: Option<Instant> = None;
        for _ in 0..5 {
            let wake = supervisor
                .next_wake()
                .expect("the retry keeps the loop awake");
            assert!(
                wake > ack_at,
                "the overdue ack deadline must not be a wake time"
            );
            if let Some(previous) = previous {
                assert_eq!(
                    wake.duration_since(previous),
                    STORAGE_RETRY,
                    "the loop wakes once per retry interval"
                );
            }
            // Повтор записи снова отказал: следующий срок — ещё через STORAGE_RETRY.
            retry_at += STORAGE_RETRY;
            supervisor.storage_retry = Some(retry_at);
            previous = Some(wake);
        }
    }

    /// CLI держит записанное сообщение за собственным ходом: `transmit` вернулся, не дождавшись
    /// доказательства, и прерывание уходит в адаптер сразу, а не после срока передачи.
    #[tokio::test]
    async fn input_queued_behind_a_cli_turn_lets_an_interrupt_through() {
        let (_dir, mut supervisor, state) = test_supervisor();
        {
            let mut state = state.lock().unwrap();
            state.transmit_queued = true;
            state.ack_interrupt = true;
        }
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        assert!(matches!(
            supervisor.inputs[&first].state,
            InputState::Transmitting
        ));
        assert!(!supervisor.inputs[&first].accepted);
        assert_eq!(supervisor.active_turn, Some(first.0));
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            bodies.iter().all(|body| !matches!(
                body,
                Body::AcceptanceUnconfirmed(_) | Body::InputAccepted(_)
            )),
            "not unconfirmed and not yet proven: {bodies:?}"
        );

        supervisor.on_interrupt("int-1".into(), 1).await.unwrap();
        assert_eq!(state.lock().unwrap().interrupt_calls, 1);
        // Прервался пробуждающий ход CLI; ввод ждёт своего хода, это не его прерывание.
        supervisor
            .on_adapter_event(AdapterEvent::InterruptedRunEnded)
            .await
            .unwrap();
        assert_eq!(supervisor.active_turn, Some(first.0));
        // Доказательство приходит, когда CLI берёт сообщение в работу.
        supervisor
            .on_adapter_event(AdapterEvent::InputAccepted {
                command_id: first.0,
            })
            .await
            .unwrap();
        assert!(supervisor.inputs[&first].accepted);
        let bodies = shipped_bodies(&mut supervisor);
        assert_eq!(
            interrupt_states(&bodies, "int-1"),
            [
                InterruptState::SentToAgent as i32,
                InterruptState::Acknowledged as i32,
                InterruptState::Completed as i32,
            ],
            "{bodies:?}"
        );
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::InputAccepted(accepted) if accepted.command_id == first.0.to_string()
        )));
        assert!(
            bodies
                .iter()
                .all(|body| !matches!(body, Body::AcceptanceUnconfirmed(_))),
            "{bodies:?}"
        );
    }

    /// Ход ввода кончился, а CLI так и не подтвердил, что взял сообщение: хаб не должен видеть
    /// его «передаваемым» до конца исполнения, приём называется неподтверждённым.
    #[tokio::test]
    async fn input_queued_behind_a_cli_turn_that_ends_without_proof_is_unconfirmed() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().transmit_queued = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        assert_eq!(supervisor.pending_steers.get(&first), Some(&None));
        supervisor
            .on_adapter_event(run_finished(first.0, crate::adapter::RunEnd::Completed))
            .await
            .unwrap();
        assert!(supervisor.pending_steers.is_empty());
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::AcceptanceUnconfirmed(unconfirmed)
                if unconfirmed.command_id == first.0.to_string()
        )));
    }

    fn interrupt_states(bodies: &[Body], id: &str) -> Vec<i32> {
        bodies
            .iter()
            .filter_map(|body| match body {
                Body::InterruptStatus(status) if status.command_id == id => Some(status.state),
                _ => None,
            })
            .collect()
    }

    /// Барьер перед прерыванием (запись намерения `SentToAgent` либо сверка охраны)
    /// не лёг на диск, и CLI не прерван. Команда получает явный терминальный исход
    /// «не передано» (`Superseded`), а повтор того же ключа агенту не уходит.
    #[tokio::test]
    async fn a_failed_interrupt_barrier_ends_the_command_as_not_transmitted() {
        for guarded in [false, true] {
            let (dir, mut supervisor, state) = test_supervisor();
            state.lock().unwrap().ack_interrupt = true;
            let first = queue_owner(&mut supervisor);
            supervisor.try_transmit().await.unwrap();
            supervisor.sj.flush().unwrap();
            let id = Uuid::now_v7().to_string();
            let (turn, checkpoint) = if guarded {
                (first.0.to_string(), supervisor.sj.progress_seq())
            } else {
                (String::new(), 0)
            };
            set_sj_writable(dir.path(), false);
            let result = supervisor
                .on_interrupt_guarded(id.clone(), 1, turn.clone(), checkpoint)
                .await;
            assert!(
                result.is_err_and(|error| error.is_storage_failure()),
                "guarded {guarded}"
            );
            assert_eq!(state.lock().unwrap().interrupt_calls, 0);
            assert!(!supervisor.aborting_turn);
            set_sj_writable(dir.path(), true);
            supervisor
                .on_interrupt_guarded(id.clone(), 1, turn, checkpoint)
                .await
                .unwrap();
            assert_eq!(state.lock().unwrap().interrupt_calls, 0, "no retry");
            let bodies = shipped_bodies(&mut supervisor);
            let states = interrupt_states(&bodies, &id);
            assert_eq!(
                states.last().copied(),
                Some(InterruptState::Superseded as i32),
                "guarded {guarded}: {states:?}"
            );
        }
    }

    /// Актор исполнения сменился, и команда цели пришла сопровождению второй раз (штатным
    /// путём и из снимка хранилища). Адаптер получает её один раз: ключ команды едет в IPC.
    /// Запрос без ключа (воркер прежней версии) идёт как раньше.
    #[tokio::test]
    async fn a_goal_command_redelivered_by_a_new_actor_reaches_the_adapter_once() {
        use canterlot_proto::worker::ipc::GoalRequest;
        let (_dir, mut supervisor, state) = test_supervisor();
        let request = GoalRequest {
            action: "set".into(),
            objective: "ship".into(),
            token_budget: None,
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
        };
        for _ in 0..2 {
            supervisor.on_goal_command(request.clone()).await.unwrap();
        }
        assert_eq!(state.lock().unwrap().goal_calls, 1);
        let mut retry = request.clone();
        retry.dispatch_attempt = 2;
        supervisor.on_goal_command(retry).await.unwrap();
        assert_eq!(state.lock().unwrap().goal_calls, 2, "a new attempt is new");
        let legacy = GoalRequest {
            command_id: String::new(),
            dispatch_attempt: 0,
            ..request
        };
        for _ in 0..2 {
            supervisor.on_goal_command(legacy.clone()).await.unwrap();
        }
        assert_eq!(state.lock().unwrap().goal_calls, 4);
    }

    fn goal_rejections(bodies: &[Body]) -> Vec<(String, u32, String)> {
        bodies
            .iter()
            .filter_map(|body| match body {
                Body::CommandRejected(fact) => Some((
                    fact.command_id.clone(),
                    fact.dispatch_attempt,
                    fact.reason.clone(),
                )),
                _ => None,
            })
            .collect()
    }

    /// Команда цели, которую адаптер не применил (ход идёт, действие не поддерживается,
    /// CLI не принял), не пропадает молча: в SJ ложится отказ этой команды с причиной,
    /// и хаб закрывает её отказом. Применённая команда отказа не получает, повтор того же
    /// ключа второй записи не даёт.
    #[tokio::test]
    async fn a_goal_command_the_adapter_did_not_apply_is_rejected_in_the_sj() {
        use crate::adapter::GoalCommandOutcome;
        use canterlot_proto::worker::ipc::GoalRequest;
        let cases = [
            (Some(GoalCommandOutcome::Busy), Some("goal_busy")),
            (
                Some(GoalCommandOutcome::NotApplicable),
                Some("goal_not_applicable"),
            ),
            (Some(GoalCommandOutcome::Failed), Some("goal_failed")),
            (None, None),
        ];
        for (outcome, reason) in cases {
            let (_dir, mut supervisor, state) = test_supervisor();
            state.lock().unwrap().goal_outcome = outcome;
            let request = GoalRequest {
                action: "clear".into(),
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 2,
                ..Default::default()
            };
            for _ in 0..2 {
                supervisor.on_goal_command(request.clone()).await.unwrap();
            }
            let expected: Vec<_> = reason
                .map(|reason| (request.command_id.clone(), 2, reason.to_owned()))
                .into_iter()
                .collect();
            assert_eq!(
                goal_rejections(&shipped_bodies(&mut supervisor)),
                expected,
                "{outcome:?}"
            );
        }
    }

    /// Без адаптера, с неизвестным действием или в остановке команда цели тоже получает
    /// отказ; запрос без ключа (воркер прежней версии) отказа не получает: его нечем назвать.
    #[tokio::test]
    async fn a_goal_command_that_never_reaches_the_adapter_is_rejected_too() {
        use canterlot_proto::worker::ipc::GoalRequest;
        let request = |action: &str| GoalRequest {
            action: action.into(),
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            ..Default::default()
        };
        let (_dir, mut supervisor, state) = test_supervisor();
        let unknown = request("teleport");
        supervisor.on_goal_command(unknown.clone()).await.unwrap();
        let empty_set = request("set");
        supervisor.on_goal_command(empty_set.clone()).await.unwrap();
        supervisor
            .on_goal_command(GoalRequest {
                command_id: String::new(),
                ..request("teleport")
            })
            .await
            .unwrap();
        supervisor
            .begin_stop(StopCause::User { force: false }, false)
            .unwrap();
        let stopping = request("clear");
        supervisor.on_goal_command(stopping.clone()).await.unwrap();
        assert_eq!(state.lock().unwrap().goal_calls, 0);
        let reasons: Vec<_> = goal_rejections(&shipped_bodies(&mut supervisor))
            .into_iter()
            .map(|(id, _, reason)| (id, reason))
            .collect();
        assert_eq!(
            reasons,
            [
                (unknown.command_id, "invalid_goal_command".to_owned()),
                (empty_set.command_id, "invalid_goal_command".to_owned()),
                (stopping.command_id, "execution_stopped".to_owned()),
            ]
        );
    }

    /// Журнал закрыт (`Draining`), а воркер ещё передал команду цели: адаптер её не получает,
    /// в закрытый SJ ничего не дописывается, и сопровождение не падает. Хаб отказа не ждёт:
    /// неподтверждённая команда цели держит откат только до конца исполнения.
    #[tokio::test]
    async fn a_goal_command_after_the_journal_closed_touches_neither_adapter_nor_sj() {
        use canterlot_proto::worker::ipc::GoalRequest;
        let (_dir, mut supervisor, state) = test_supervisor();
        supervisor
            .begin_stop(StopCause::StorageFailure, false)
            .unwrap();
        supervisor.adapter_exited = true;
        supervisor.finish_stop().unwrap();
        assert!(matches!(supervisor.lifecycle, Lifecycle::Draining { .. }));
        let next = supervisor.sj.next_seq();
        for action in ["set", "clear", "teleport"] {
            supervisor
                .on_goal_command(GoalRequest {
                    action: action.into(),
                    objective: "late".into(),
                    command_id: Uuid::now_v7().to_string(),
                    dispatch_attempt: 1,
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        assert_eq!(supervisor.sj.next_seq(), next, "nothing is appended");
        assert_eq!(state.lock().unwrap().goal_calls, 0);
        assert!(goal_rejections(&shipped_bodies(&mut supervisor)).is_empty());
    }

    #[tokio::test]
    async fn steer_pending_when_the_process_exits_ends_unconfirmed() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().steer_transmitting = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let deliver = steer_deliver(&supervisor, first.0, "cli dies");
        let key = steer_key(&deliver);
        supervisor.on_steer(deliver).await.unwrap();
        // Процесс вышел, доказательства не будет: путь остановки тот же, что и раньше.
        supervisor
            .on_adapter_event(AdapterEvent::ProcessExited {
                code: Some(1),
                signal: None,
            })
            .await
            .unwrap();
        supervisor.finish_stop().unwrap();
        assert!(supervisor.pending_steers.is_empty());
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::AcceptanceUnconfirmed(unconfirmed)
                if unconfirmed.command_id == key.0.to_string()
                    && unconfirmed.reason == "execution_terminal"
        )));
    }

    fn queued_share() -> (Uuid, Uuid, PendingShare) {
        let share_id = Uuid::now_v7();
        let call_id = Uuid::now_v7();
        let pending = PendingShare {
            call_id,
            block_id: Uuid::now_v7(),
            turn: None,
            prepared: PreparedShare {
                id: share_id,
                name: "doc.txt".into(),
                title: String::new(),
                note: String::new(),
                mime: "text/plain".into(),
                size: 6,
                sha256: "e".repeat(64),
                width: None,
                height: None,
            },
        };
        (share_id, call_id, pending)
    }

    #[tokio::test]
    async fn reattach_restarts_share_upload_like_media() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        // Прерванная загрузка: очередь и полёт, как при обрыве связи посередине.
        let (share_id, call_id, pending) = queued_share();
        let block_id = pending.block_id;
        supervisor.shares.ready.push_back(pending);
        supervisor.shares.inflight = Some(share_id);
        supervisor.media.inflight = Some(Uuid::now_v7());
        let (old_tx, _old_rx) = mpsc::channel(64);
        supervisor.conns.insert(
            0,
            Conn {
                tx: old_tx,
                attached: true,
            },
        );
        supervisor.attached = Some(0);
        supervisor.drop_connection(0);
        assert!(
            supervisor.shares.inflight.is_none(),
            "interrupted share upload leaves flight"
        );
        assert!(supervisor.media.inflight.is_none());
        assert_eq!(
            supervisor.shares.ready.len(),
            1,
            "queued share survives disconnect"
        );
        // Новая служба: загрузка уходит заново тем же блоком.
        let (tx, mut rx) = mpsc::channel(64);
        supervisor.conns.insert(
            1,
            Conn {
                tx,
                attached: false,
            },
        );
        let attach = canterlot_proto::worker::ipc::control_to_supervisor::Msg::Attach(
            canterlot_proto::worker::ipc::Attach {
                go_native_input_reconcile_v1: None,
                protocol_version: IPC_PROTOCOL_VERSION,
                secret: Vec::new(),
                execution_id: supervisor.spec.execution_id.to_string(),
                generation: supervisor.spec.generation,
            },
        );
        supervisor
            .on_control(Control::Message(
                1,
                ControlToSupervisor { msg: Some(attach) },
            ))
            .await
            .unwrap();
        assert_eq!(supervisor.shares.inflight, Some(share_id));
        let mut upload = None;
        for _ in 0..4 {
            match rx.recv().await.expect("share upload resent").msg {
                Some(up::Msg::ShareUpload(request)) => {
                    upload = Some(request);
                    break;
                }
                // Приложенный ответ о присоединении идёт первым.
                Some(up::Msg::Attached(_)) => {}
                other => panic!("expected ShareUpload, got {other:?}"),
            }
        }
        let upload = upload.expect("share upload resent");
        assert_eq!(upload.share_id, share_id.to_string());
        assert_eq!(upload.call_id, call_id.to_string());
        assert_eq!(upload.block_id, block_id.to_string());
    }

    #[test]
    fn share_transfer_deadline_scales_with_size_and_caps() {
        assert_eq!(share_transfer_timeout(0), Duration::from_secs(60));
        assert_eq!(
            share_transfer_timeout(10 * 1024 * 1024),
            Duration::from_secs(80)
        );
        assert_eq!(
            share_transfer_timeout(u64::MAX),
            Duration::from_secs(15 * 60)
        );
    }

    // Ожидание за другой загрузкой не должно съедать короткий срок подготовки:
    // иначе вызов отвечает hub_timeout, хотя хаб ещё не спрашивали.
    #[tokio::test(start_paused = true)]
    async fn a_share_waiting_behind_another_upload_keeps_its_deadline() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        supervisor.pilot_v1 = true;
        let call_id = Uuid::now_v7();
        supervisor
            .on_share(call_id, &serde_json::json!({"path": "/tmp/doc.txt"}))
            .await
            .unwrap();
        let (_, _, mut pending) = queued_share();
        pending.call_id = call_id;
        supervisor.shares.ready.push_back(pending);
        supervisor.shares.inflight = Some(Uuid::now_v7());
        tokio::time::advance(Duration::from_secs(5 * 60)).await;
        supervisor.expire_agent_calls().await;
        assert!(
            supervisor.agent_calls.contains_key(&call_id),
            "a queued share keeps its call alive"
        );
        assert_eq!(supervisor.shares.ready.len(), 1);
        assert_eq!(supervisor.shares.ready[0].call_id, call_id);
    }

    // Поздний ответ хаба «сохранено» после истечения срока: вложение уже принято,
    // значит записи блока должны появиться, иначе оно остаётся сиротой.
    #[tokio::test]
    async fn late_stored_share_result_records_the_block_after_expiry() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        let (share_id, call_id, pending) = queued_share();
        let block_id = pending.block_id;
        supervisor.shares.ready.push_back(pending);
        supervisor.shares.inflight = Some(share_id);
        supervisor
            .agent_calls
            .insert(call_id, Instant::now() - Duration::from_secs(1));
        let (tx, _rx) = mpsc::channel(8);
        supervisor.conns.insert(0, Conn { tx, attached: true });
        supervisor.attached = Some(0);
        supervisor.expire_agent_calls().await;
        assert!(supervisor.shares.ready.is_empty(), "the call expired");
        supervisor
            .on_share_result(canterlot_proto::worker::ipc::ShareResult {
                share_id: share_id.to_string(),
                stored: true,
                reason: String::new(),
            })
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            bodies.iter().any(|body| matches!(
                body,
                Body::BlockFile(file)
                    if file.attachment_id == share_id.to_string()
                        && file.block_id == block_id.to_string()
            )),
            "a late stored result still links the attachment to its block"
        );
    }

    #[tokio::test]
    async fn large_share_upload_gets_a_scaled_deadline_and_success_is_honoured() {
        let (_dir, mut supervisor, state) = test_supervisor();
        let (share_id, call_id, mut pending) = queued_share();
        pending.prepared.size = 300 * 1024 * 1024;
        supervisor.shares.ready.push_back(pending);
        supervisor
            .agent_calls
            .insert(call_id, Instant::now() + SHARE_QUEUE_TIMEOUT);
        let (tx, mut rx) = mpsc::channel(64);
        supervisor.conns.insert(0, Conn { tx, attached: true });
        supervisor.attached = Some(0);
        supervisor.pump_share();
        assert!(
            supervisor.agent_calls[&call_id] > Instant::now() + SHARE_TRANSFER_BASE,
            "the transfer deadline scales with the file size"
        );
        match rx.recv().await.expect("share upload").msg {
            Some(up::Msg::ShareUpload(request)) => {
                assert_eq!(request.share_id, share_id.to_string());
            }
            other => panic!("expected ShareUpload, got {other:?}"),
        }
        // Успех до истечения срока всегда принимается.
        supervisor
            .on_share_result(canterlot_proto::worker::ipc::ShareResult {
                share_id: share_id.to_string(),
                stored: true,
                reason: String::new(),
            })
            .await
            .unwrap();
        assert!(supervisor.shares.ready.is_empty());
        assert!(!supervisor.agent_calls.contains_key(&call_id));
        assert!(
            state
                .lock()
                .unwrap()
                .agent_call_errors
                .iter()
                .any(|(id, code)| *id == call_id && code == "ok"),
            "the agent is told the file was shared"
        );
    }

    #[tokio::test]
    async fn shared_file_block_stays_in_the_active_turn_as_the_main_agent() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        let turn = Uuid::now_v7();
        let (share_id, call_id, mut pending) = queued_share();
        // Ход запомнен при вызове; к концу загрузки он может уже закончиться.
        pending.turn = Some(turn);
        let block_id = pending.block_id;
        supervisor.shares.ready.push_back(pending);
        supervisor.shares.inflight = Some(share_id);
        supervisor
            .agent_calls
            .insert(call_id, Instant::now() + SHARE_QUEUE_TIMEOUT);
        supervisor
            .on_share_result(canterlot_proto::worker::ipc::ShareResult {
                share_id: share_id.to_string(),
                stored: true,
                reason: String::new(),
            })
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        let started = bodies
            .iter()
            .find_map(|body| match body {
                Body::BlockStarted(started) if started.block_id == block_id.to_string() => {
                    Some(started.clone())
                }
                _ => None,
            })
            .expect("carrier block recorded");
        assert_eq!(started.input_command_id, turn.to_string());
        assert_eq!(started.agent, "orchestrator");
        assert_eq!(started.tool_name, "share_file");
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::BlockFile(file) if file.block_id == block_id.to_string()
                && file.attachment_id == share_id.to_string()
        )));
    }

    #[tokio::test]
    async fn expired_share_upload_fails_the_call_and_deletes_the_copy() {
        let (_dir, mut supervisor, state) = test_supervisor();
        let (share_id, call_id, pending) = queued_share();
        supervisor.shares.ready.push_back(pending);
        supervisor.shares.inflight = Some(share_id);
        supervisor
            .agent_calls
            .insert(call_id, Instant::now() - Duration::from_secs(1));
        let (tx, mut rx) = mpsc::channel(8);
        supervisor.conns.insert(0, Conn { tx, attached: true });
        supervisor.attached = Some(0);
        let copy = media::media_path(&supervisor.exec_dir, share_id);
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        std::fs::write(&copy, b"shared").unwrap();
        supervisor.expire_agent_calls().await;
        assert!(
            supervisor.shares.ready.is_empty(),
            "expired share leaves the queue"
        );
        assert!(
            supervisor.shares.inflight.is_none(),
            "expired share leaves flight"
        );
        assert!(!copy.exists(), "expired share copy is deleted");
        assert!(
            state
                .lock()
                .unwrap()
                .agent_call_errors
                .iter()
                .any(|(id, code)| *id == call_id && code == "hub_timeout"),
            "the agent gets a bounded error, not silence"
        );
        match rx.recv().await.expect("share cancellation").msg {
            Some(up::Msg::ShareCancel(cancel)) => {
                assert_eq!(cancel.share_id, share_id.to_string());
            }
            other => panic!("expected ShareCancel, got {other:?}"),
        }
    }

    // --- поздняя точка разреза через манифест (#264) -------------------------

    fn late_checkpoints(supervisor: &Supervisor, mode: u32) -> PathBuf {
        use std::os::unix::fs::DirBuilderExt as _;
        let dir = supervisor.exec_dir.join("checkpoints");
        std::fs::DirBuilder::new().mode(mode).create(&dir).unwrap();
        dir
    }

    fn late_setup(
        supervisor: &mut Supervisor,
        harness: &str,
        checkpoints: PathBuf,
    ) -> (Uuid, Uuid) {
        let machine = Uuid::from_u128(0x2640_0000_0000_0000_0000_0000_0000_00a1);
        let creator = if harness == "pi" {
            supervisor.spec.execution_id
        } else {
            Uuid::from_u128(0x2640_0000_0000_0000_0000_0000_0000_00a2)
        };
        supervisor.harness = harness.into();
        // Форма wire-идентичности как в настоящем запуске: у Pi это строка
        // закреплённого файла сессии, у OpenCode — идентификатор сессии.
        let native = if harness == "pi" {
            "/srv/pi-test/sessions/2026-12-02T05-47-05-674Z_native-session.jsonl"
        } else {
            "ses_native-session"
        };
        supervisor.started = Some(CliStarted {
            pid: 4242,
            start_ticks: 777,
            native_conversation_id: native.into(),
        });
        supervisor.late_fork = Some(super::super::evidence::LateForkContext {
            machine_id: machine,
            creator_execution_id: creator,
            checkpoint_dir: checkpoints,
            publish_timeout: Duration::from_secs(5),
        });
        (machine, creator)
    }

    fn late_evidence_for(
        supervisor: &Supervisor,
        command: Uuid,
        attempt: u32,
        harness: crate::native_checkpoint::NativeCheckpointHarness,
        fresh: bool,
    ) -> crate::adapter::LateSettledEvidence {
        crate::adapter::LateSettledEvidence {
            harness,
            execution_id: supervisor.spec.execution_id,
            generation: supervisor.spec.generation,
            command_id: command,
            attempt,
            native_session_id: supervisor
                .started
                .as_ref()
                .map(|started| started.native_conversation_id.clone())
                .unwrap_or_default(),
            pid: 4242,
            start_ticks: 777,
            store_sha256: [1; 32],
            cwd_sha256: [2; 32],
            transmitted_sha256: Sha256::digest(b"held input").into(),
            anchor_sha256: [5; 32],
            before_sha256: [6; 32],
            before_count: 2,
            through_sha256: [7; 32],
            through_count: 5,
            fresh,
        }
    }

    async fn finish_late_turn(
        supervisor: &mut Supervisor,
        command: Uuid,
        end: crate::adapter::RunEnd,
    ) -> RunFinished {
        supervisor
            .on_adapter_event(AdapterEvent::RunFinished {
                input_command_id: command,
                usage: vec![crate::adapter::ModelUsage {
                    model: "mock/model".into(),
                    agent: "main".into(),
                    input_tokens: 11,
                    output_tokens: 7,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cost_micro_usd: None,
                    cost_partial: false,
                }],
                context_tokens: 18,
                context_window_tokens: 200_000,
                end,
                error_category: None,
            })
            .await
            .unwrap();
        shipped_bodies(supervisor)
            .into_iter()
            .find_map(|body| match body {
                Body::RunFinished(fact) if fact.input_command_id == command.to_string() => {
                    Some(fact)
                }
                _ => None,
            })
            .expect("finish recorded in SJ")
    }

    #[tokio::test]
    async fn pi_late_cut_publishes_durable_manifest_before_the_finish_record() {
        use crate::native_checkpoint::{
            CheckpointToken, NativeCheckpointHarness, NativeCheckpointStore,
            TransmittedRepresentation,
        };
        let (_dir, mut supervisor, state) = test_supervisor();
        let checkpoints = late_checkpoints(&supervisor, 0o700);
        let (machine, creator) = late_setup(&mut supervisor, "pi", checkpoints.clone());
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        state
            .lock()
            .unwrap()
            .late_evidence
            .push_back(late_evidence_for(
                &supervisor,
                first.0,
                first.1,
                NativeCheckpointHarness::Pi,
                true,
            ));
        let fact =
            finish_late_turn(&mut supervisor, first.0, crate::adapter::RunEnd::Completed).await;
        // Обычный финал и его статистика не потеряны ради точки.
        assert_eq!(fact.usage.len(), 1);
        assert_eq!(fact.usage[0].input_tokens, 11);
        let resolved = fact.resolved_fork_cut.expect("late cut published");
        assert_eq!(resolved.dispatch_attempt, first.1);
        let cut = resolved.cut.expect("cut present");
        assert_eq!(cut.harness, "pi");
        assert_eq!(cut.execution_id, supervisor.spec.execution_id.to_string());
        // Wire-идентичность Pi — строка закреплённого файла, как в `Started`.
        assert_eq!(
            cut.native_session_id,
            "/srv/pi-test/sessions/2026-12-02T05-47-05-674Z_native-session.jsonl"
        );
        let token = CheckpointToken::parse(&cut.cut).expect("c2 token");
        // Манифест уже durable и переоткрывается по той же привязке.
        let manifest = NativeCheckpointStore::read(&checkpoints, &token).unwrap();
        let binding = manifest.binding().clone();
        assert_eq!(binding.machine, machine);
        assert_eq!(binding.conversation, supervisor.spec.conversation_id);
        assert_eq!(binding.creator_execution, creator);
        assert_eq!(binding.accepting_execution, supervisor.spec.execution_id);
        assert_eq!(binding.command, first.0);
        assert_eq!(binding.dispatch_attempt, u64::from(first.1));
        let native_digest: [u8; 32] =
            Sha256::digest(b"/srv/pi-test/sessions/2026-12-02T05-47-05-674Z_native-session.jsonl")
                .into();
        assert_eq!(binding.native_session_sha256, native_digest);
        let TransmittedRepresentation::PlainText { sha256, byte_len } = binding.transmitted;
        let held_digest: [u8; 32] = Sha256::digest(b"held input").into();
        assert_eq!(sha256, held_digest);
        assert_eq!(byte_len, "held input".len() as u64);
        assert_eq!(
            NativeCheckpointStore::open(&checkpoints, &binding).unwrap(),
            manifest
        );
        // Доказательство потреблено ровно один раз: очередь пуста и повторный
        // финал той же команды точки не рождает.
        assert!(state.lock().unwrap().late_evidence.is_empty());
        let again =
            finish_late_turn(&mut supervisor, first.0, crate::adapter::RunEnd::Completed).await;
        assert!(again.resolved_fork_cut.is_none());
        assert_eq!(std::fs::read_dir(&checkpoints).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn opencode_late_cut_binds_a_resumed_session_to_its_creator() {
        use crate::native_checkpoint::{NativeCheckpointHarness, NativeCheckpointStore};
        let (_dir, mut supervisor, state) = test_supervisor();
        let checkpoints = late_checkpoints(&supervisor, 0o700);
        let (_machine, creator) = late_setup(&mut supervisor, "opencode", checkpoints.clone());
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        state
            .lock()
            .unwrap()
            .late_evidence
            .push_back(late_evidence_for(
                &supervisor,
                first.0,
                first.1,
                NativeCheckpointHarness::OpenCode,
                false,
            ));
        let fact =
            finish_late_turn(&mut supervisor, first.0, crate::adapter::RunEnd::Completed).await;
        let cut = fact
            .resolved_fork_cut
            .expect("late cut published")
            .cut
            .expect("cut present");
        assert_eq!(cut.harness, "opencode");
        assert_eq!(cut.native_session_id, "ses_native-session");
        let token = crate::native_checkpoint::CheckpointToken::parse(&cut.cut).expect("c2 token");
        let manifest = NativeCheckpointStore::read(&checkpoints, &token).unwrap();
        assert_eq!(manifest.binding().creator_execution, creator);
        assert_eq!(
            manifest.binding().harness,
            NativeCheckpointHarness::OpenCode
        );
    }

    #[tokio::test]
    async fn repeated_identical_prompts_publish_distinct_manifests() {
        use crate::native_checkpoint::NativeCheckpointStore;
        let (_dir, mut supervisor, state) = test_supervisor();
        let checkpoints = late_checkpoints(&supervisor, 0o700);
        late_setup(&mut supervisor, "pi", checkpoints.clone());
        let mut tokens = Vec::new();
        for _ in 0..2 {
            let queued = queue_owner(&mut supervisor);
            supervisor.try_transmit().await.unwrap();
            state
                .lock()
                .unwrap()
                .late_evidence
                .push_back(late_evidence_for(
                    &supervisor,
                    queued.0,
                    queued.1,
                    crate::native_checkpoint::NativeCheckpointHarness::Pi,
                    true,
                ));
            let fact =
                finish_late_turn(&mut supervisor, queued.0, crate::adapter::RunEnd::Completed)
                    .await;
            tokens.push(
                fact.resolved_fork_cut
                    .expect("cut per turn")
                    .cut
                    .expect("cut present")
                    .cut,
            );
            supervisor
                .on_adapter_event(AdapterEvent::Phase {
                    phase: crate::adapter::Phase::AwaitingInput,
                    tool_name: None,
                    summary: None,
                })
                .await
                .unwrap();
        }
        assert_ne!(tokens[0], tokens[1], "different commands, different tokens");
        assert_eq!(std::fs::read_dir(&checkpoints).unwrap().count(), 2);
        for text in tokens {
            let token = crate::native_checkpoint::CheckpointToken::parse(&text).unwrap();
            assert!(NativeCheckpointStore::read(&checkpoints, &token).is_ok());
        }
    }

    #[tokio::test]
    async fn disabled_context_never_consumes_evidence_and_keeps_legacy_finish() {
        let (_dir, mut supervisor, state) = test_supervisor();
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        state
            .lock()
            .unwrap()
            .late_evidence
            .push_back(late_evidence_for(
                &supervisor,
                first.0,
                first.1,
                crate::native_checkpoint::NativeCheckpointHarness::Pi,
                true,
            ));
        let fact =
            finish_late_turn(&mut supervisor, first.0, crate::adapter::RunEnd::Completed).await;
        assert!(fact.resolved_fork_cut.is_none());
        assert_eq!(
            state.lock().unwrap().late_evidence.len(),
            1,
            "no context: adapter evidence untouched"
        );
    }

    #[tokio::test]
    async fn wrong_native_identity_and_late_attempt_consume_without_a_cut() {
        use crate::native_checkpoint::NativeCheckpointHarness;
        for variant in ["native", "attempt"] {
            let (_dir, mut supervisor, state) = test_supervisor();
            let checkpoints = late_checkpoints(&supervisor, 0o700);
            late_setup(&mut supervisor, "pi", checkpoints.clone());
            let first = queue_owner(&mut supervisor);
            supervisor.try_transmit().await.unwrap();
            let mut evidence = late_evidence_for(
                &supervisor,
                first.0,
                first.1,
                NativeCheckpointHarness::Pi,
                true,
            );
            if variant == "native" {
                // Тот же заголовок/имя сессии в другом файле: проводная
                // идентичность иная — точка запрещена.
                evidence.native_session_id =
                    "/srv/pi-test/sessions/2026-12-02T05-47-05-674Z_changed.jsonl".into();
            } else {
                evidence.attempt = first.1 + 1;
            }
            state.lock().unwrap().late_evidence.push_back(evidence);
            let fact =
                finish_late_turn(&mut supervisor, first.0, crate::adapter::RunEnd::Completed).await;
            assert!(fact.resolved_fork_cut.is_none(), "{variant} must not cut");
            assert_eq!(fact.usage.len(), 1, "{variant} keeps the ordinary finish");
            assert!(
                state.lock().unwrap().late_evidence.is_empty(),
                "{variant} evidence consumed exactly once"
            );
            assert_eq!(
                std::fs::read_dir(&checkpoints).unwrap().count(),
                0,
                "{variant} publishes no manifest"
            );
        }
    }

    #[tokio::test]
    async fn manifest_publication_failure_keeps_the_finish_without_a_cut() {
        let (_dir, mut supervisor, state) = test_supervisor();
        // Каталог манифестов с открытым режимом: хранилище отказывает.
        let checkpoints = late_checkpoints(&supervisor, 0o755);
        late_setup(&mut supervisor, "pi", checkpoints.clone());
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        state
            .lock()
            .unwrap()
            .late_evidence
            .push_back(late_evidence_for(
                &supervisor,
                first.0,
                first.1,
                crate::native_checkpoint::NativeCheckpointHarness::Pi,
                true,
            ));
        let fact =
            finish_late_turn(&mut supervisor, first.0, crate::adapter::RunEnd::Completed).await;
        assert!(fact.resolved_fork_cut.is_none());
        assert_eq!(fact.usage.len(), 1);
        assert_eq!(std::fs::read_dir(&checkpoints).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn attachments_settings_and_interrupted_turns_never_cut() {
        use crate::native_checkpoint::NativeCheckpointHarness;
        // Вложения в передаче: снимок помечает ход непригодным.
        let (_dir, mut supervisor, state) = test_supervisor();
        let checkpoints = late_checkpoints(&supervisor, 0o700);
        late_setup(&mut supervisor, "opencode", checkpoints.clone());
        let id = Uuid::now_v7();
        supervisor.inputs.insert(
            (id, 1),
            Input {
                state: InputState::Queued,
                text: "held input".into(),
                accepted: false,
                files: vec![LocalFile {
                    path: PathBuf::from("/srv/attachment.bin"),
                    name: "attachment.bin".into(),
                    mime: "application/octet-stream".into(),
                    size: 3,
                    image: false,
                }],
                settings: None,
                merge_branches: Vec::new(),
                direct_owner_input: false,
                native_binding: None,
                native_steer: false,
                go_binding: None,
            },
        );
        supervisor.queue.push_back((id, 1));
        supervisor.try_transmit().await.unwrap();
        state
            .lock()
            .unwrap()
            .late_evidence
            .push_back(late_evidence_for(
                &supervisor,
                id,
                1,
                NativeCheckpointHarness::OpenCode,
                true,
            ));
        let fact = finish_late_turn(&mut supervisor, id, crate::adapter::RunEnd::Completed).await;
        assert!(fact.resolved_fork_cut.is_none(), "attachments deny the cut");
        assert_eq!(std::fs::read_dir(&checkpoints).unwrap().count(), 0);

        // Прерванный ход: доказательство потреблено и отброшено.
        let (_dir, mut supervisor, state) = test_supervisor();
        let checkpoints = late_checkpoints(&supervisor, 0o700);
        late_setup(&mut supervisor, "pi", checkpoints.clone());
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .late_transmitted
            .get_mut(&first)
            .unwrap()
            .has_settings = true;
        state
            .lock()
            .unwrap()
            .late_evidence
            .push_back(late_evidence_for(
                &supervisor,
                first.0,
                first.1,
                NativeCheckpointHarness::Pi,
                true,
            ));
        let fact = finish_late_turn(
            &mut supervisor,
            first.0,
            crate::adapter::RunEnd::Interrupted,
        )
        .await;
        assert!(
            fact.resolved_fork_cut.is_none(),
            "interrupted/settings deny"
        );
        assert_eq!(std::fs::read_dir(&checkpoints).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn stale_accepted_command_outside_the_active_turn_never_cuts() {
        use crate::native_checkpoint::NativeCheckpointHarness;
        let (_dir, mut supervisor, state) = test_supervisor();
        let checkpoints = late_checkpoints(&supervisor, 0o700);
        late_setup(&mut supervisor, "pi", checkpoints.clone());
        // Идёт настоящий ход A.
        let active = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        // Устаревшая принятая передача B: снимок и принятый Transmitting-ввод
        // есть, но активен сейчас A, а не B.
        let stale = (Uuid::now_v7(), 1);
        supervisor.inputs.insert(
            stale,
            Input {
                state: InputState::Transmitting,
                text: "held input".into(),
                accepted: true,
                files: Vec::new(),
                settings: None,
                merge_branches: Vec::new(),
                direct_owner_input: false,
                native_binding: None,
                native_steer: false,
                go_binding: None,
            },
        );
        supervisor.late_transmitted.insert(
            stale,
            super::super::evidence::TransmittedFacts::capture("held input", false, false, false),
        );
        state
            .lock()
            .unwrap()
            .late_evidence
            .push_back(late_evidence_for(
                &supervisor,
                stale.0,
                stale.1,
                NativeCheckpointHarness::Pi,
                true,
            ));
        let fact =
            finish_late_turn(&mut supervisor, stale.0, crate::adapter::RunEnd::Completed).await;
        assert!(fact.resolved_fork_cut.is_none(), "stale turn must not cut");
        assert!(
            state.lock().unwrap().late_evidence.is_empty(),
            "stale evidence consumed exactly once"
        );
        assert_eq!(std::fs::read_dir(&checkpoints).unwrap().count(), 0);
        assert!(
            supervisor.late_transmitted.contains_key(&active),
            "the active turn's snapshot survives a stale finish"
        );
        assert!(!supervisor.late_transmitted.contains_key(&stale));
    }

    #[tokio::test]
    async fn repeated_rejected_transmits_leave_no_late_snapshots() {
        let (_dir, mut supervisor, state) = test_supervisor();
        let checkpoints = late_checkpoints(&supervisor, 0o700);
        late_setup(&mut supervisor, "pi", checkpoints);
        state.lock().unwrap().reject_reason = Some("stub-reject".into());
        for _ in 0..3 {
            queue_owner(&mut supervisor);
            supervisor.try_transmit().await.unwrap();
            assert!(
                supervisor.late_transmitted.is_empty(),
                "rejected transmits store no snapshot"
            );
            assert!(supervisor.late_spoiled.is_empty());
            assert_eq!(supervisor.active_turn, None);
        }
    }

    #[tokio::test]
    async fn steer_spoils_the_parent_turn_without_storing_a_snapshot() {
        use crate::native_checkpoint::NativeCheckpointHarness;
        let (_dir, mut supervisor, state) = test_supervisor();
        let checkpoints = late_checkpoints(&supervisor, 0o700);
        late_setup(&mut supervisor, "pi", checkpoints.clone());
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        assert_eq!(supervisor.late_transmitted.len(), 1);
        state.lock().unwrap().steer_accept = true;
        let deliver = steer_deliver(&supervisor, first.0, "send now");
        let steer_key = steer_key(&deliver);
        supervisor.on_steer(deliver).await.unwrap();
        assert!(
            supervisor.late_spoiled.contains(&first.0),
            "parent turn spoiled by the steer"
        );
        assert_eq!(
            supervisor.late_transmitted.len(),
            1,
            "steer stores no snapshot of its own"
        );
        assert!(!supervisor.late_transmitted.contains_key(&steer_key));
        state
            .lock()
            .unwrap()
            .late_evidence
            .push_back(late_evidence_for(
                &supervisor,
                first.0,
                first.1,
                NativeCheckpointHarness::Pi,
                true,
            ));
        let fact =
            finish_late_turn(&mut supervisor, first.0, crate::adapter::RunEnd::Completed).await;
        assert!(
            fact.resolved_fork_cut.is_none(),
            "spoiled turn must not cut"
        );
        assert_eq!(fact.usage.len(), 1, "ordinary finish kept");
        assert!(supervisor.late_transmitted.is_empty());
        assert!(supervisor.late_spoiled.is_empty());
        assert_eq!(std::fs::read_dir(&checkpoints).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn acknowledged_interrupt_is_turn_aborted_not_session_stopped() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().ack_interrupt = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        assert_eq!(supervisor.active_turn, Some(first.0));
        supervisor.on_interrupt("int-1".into(), 1).await.unwrap();
        assert!(supervisor.aborting_turn, "the turn is being aborted");
        assert!(
            matches!(supervisor.lifecycle, Lifecycle::Running),
            "no stop while the process survives"
        );
        // Прерванный ход закончился кадром итога: сессия idle, остановка не начата.
        supervisor
            .on_adapter_event(AdapterEvent::RunFinished {
                input_command_id: first.0,
                usage: Vec::new(),
                context_tokens: 0,
                context_window_tokens: 0,
                end: crate::adapter::RunEnd::Completed,
                error_category: None,
            })
            .await
            .unwrap();
        assert!(supervisor.active_turn.is_none());
        assert!(!supervisor.aborting_turn, "the abort ended with its turn");
        assert!(
            matches!(supervisor.lifecycle, Lifecycle::Running),
            "the execution stays running for the next input"
        );
        assert!(!supervisor.adapter_exited);
        // CLI готов к следующему вводу той же фазой, что после обычного хода.
        supervisor
            .on_adapter_event(AdapterEvent::Phase {
                phase: crate::adapter::Phase::AwaitingInput,
                tool_name: None,
                summary: None,
            })
            .await
            .unwrap();
        // Следующий ввод уходит в тот же процесс без перезапуска.
        let second = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        assert_eq!(supervisor.active_turn, Some(second.0));
        assert_eq!(
            state.lock().unwrap().transmit_calls,
            vec![first.0, second.0]
        );
    }

    #[tokio::test]
    async fn the_first_branch_delivery_names_the_new_working_directory_once() {
        let (_dir, mut supervisor, state) = test_supervisor();
        supervisor.fork_workdir_note = true;
        supervisor.workdir = Some("/srv/branch".into());
        queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let first = state.lock().unwrap().transmit_texts[0].clone();
        assert!(
            first.starts_with("[canterlot] This branch runs in a new working copy at /srv/branch."),
            "{first}"
        );
        assert!(
            first.contains("held input"),
            "the owner words are kept: {first}"
        );
        // Второй доставке пометка не нужна.
        supervisor
            .on_adapter_event(AdapterEvent::RunFinished {
                input_command_id: supervisor.active_turn.unwrap(),
                usage: Vec::new(),
                context_tokens: 0,
                context_window_tokens: 0,
                end: crate::adapter::RunEnd::Completed,
                error_category: None,
            })
            .await
            .unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::Phase {
                phase: crate::adapter::Phase::AwaitingInput,
                tool_name: None,
                summary: None,
            })
            .await
            .unwrap();
        queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        assert_eq!(state.lock().unwrap().transmit_texts[1], "held input");
    }

    #[tokio::test]
    async fn a_late_acceptance_also_carries_the_cut() {
        let (_dir, mut supervisor, state) = test_supervisor();
        supervisor.fork_at_v1 = true;
        state.lock().unwrap().fork_cut = Some("parent-uuid".into());
        state.lock().unwrap().transmit_queued = true;
        supervisor.harness = "codex".into();
        supervisor.fork_pending = true;
        supervisor.started = Some(CliStarted {
            pid: 0,
            start_ticks: 0,
            native_conversation_id: "native".into(),
        });
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        // Доказательство пришло позже срока: квитанция всё равно несёт точку.
        supervisor
            .on_adapter_event(AdapterEvent::InputAccepted {
                command_id: first.0,
            })
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        let cut = bodies
            .iter()
            .find_map(|body| match body {
                Body::InputAccepted(accepted) if accepted.command_id == first.0.to_string() => {
                    accepted.fork_cut.clone()
                }
                _ => None,
            })
            .expect("late receipt with a cut");
        assert_eq!(cut.harness, "codex");
        assert_eq!(cut.cut, "parent-uuid");
        assert!(!supervisor.fork_pending);
    }

    #[tokio::test]
    async fn the_first_delivery_retires_the_branch_recipe_before_the_first_byte() {
        let (_dir, mut supervisor, state) = test_supervisor();
        supervisor.fork_pending = true;
        supervisor.harness = "claude_code".into();
        supervisor.started = Some(CliStarted {
            pid: 0,
            start_ticks: 0,
            native_conversation_id: "native".into(),
        });
        queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        // Намерение передачи уже в журнале: даже если байты не ушли, доказать это нельзя,
        // и перезапуск не вправе форкнуть источник второй раз. Смена инструкций при этом
        // готовится раньше намерения, пока рецепт ещё цел.
        assert_eq!(
            state.lock().unwrap().calls,
            ["prepare", "retire", "transmit"]
        );
    }

    #[tokio::test]
    async fn a_queued_input_behind_a_transmitted_branch_input_is_not_a_fork_failure() {
        let (_dir, mut supervisor, state) = test_supervisor();
        // Первый ввод передан, но приём ещё не доказан: рецепт не израсходован приёмом.
        state.lock().unwrap().transmit_queued = true;
        supervisor.fork_pending = true;
        supervisor.harness = "claude_code".into();
        supervisor.started = Some(CliStarted {
            pid: 0,
            start_ticks: 0,
            native_conversation_id: "native".into(),
        });
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        assert!(
            matches!(supervisor.inputs[&first].state, InputState::Transmitting),
            "the first input is transmitted"
        );
        let second = queue_owner(&mut supervisor);
        supervisor
            .begin_stop(
                StopCause::Exited {
                    code: Some(1),
                    signal: None,
                },
                false,
            )
            .unwrap();
        supervisor.finish_stop().unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            !bodies.iter().any(|body| matches!(
                body,
                Body::InputRejected(rejected) if rejected.command_id == second.0.to_string()
            )),
            "a different input was already transmitted: {bodies:?}"
        );
        assert!(
            bodies.iter().any(|body| matches!(
                body,
                Body::DispatchDeferred(deferred) if deferred.command_id == second.0.to_string()
            )),
            "the queued input stays for the next start: {bodies:?}"
        );
    }

    #[test]
    fn a_typed_fork_failure_is_a_fork_failure_not_a_free_code() {
        assert!(matches!(
            start_cause(&crate::adapter::AdapterError::ForkFailed, true),
            StopCause::ForkFailed
        ));
        // Без рецепта ветки и согласованной возможности — обычный отказ запуска:
        // так заканчивается отказ форка бокового чата OpenCode.
        assert!(matches!(
            start_cause(&crate::adapter::AdapterError::ForkFailed, false),
            StopCause::StartFailed
        ));
        assert!(matches!(
            start_cause(
                &crate::adapter::AdapterError::StartFailed("resume_failed"),
                true
            ),
            StopCause::StartFailed
        ));
        // Свободный код причины не становится отказом форка, даже если совпал строкой.
        assert!(matches!(
            start_cause(
                &crate::adapter::AdapterError::StartFailed("fork_failed"),
                true
            ),
            StopCause::StartFailed
        ));
    }

    #[tokio::test]
    async fn a_rejection_text_equal_to_fork_failed_stays_an_ordinary_reason() {
        let (_dir, mut supervisor, state) = test_supervisor();
        // Свободный текст CLI не должен выдавать себя за зарезервированную причину
        // отказа форка: хаб по ней повторил бы ветку текстом уже после передачи.
        state.lock().unwrap().reject_reason = Some("fork_failed".into());
        queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        let reasons: Vec<String> = bodies
            .iter()
            .filter_map(|body| match body {
                Body::InputRejected(rejected) => Some(rejected.reason.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(reasons, ["rejected"], "{bodies:?}");
    }

    #[tokio::test]
    async fn a_failed_branch_fork_rejects_the_first_input_before_transmission() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        supervisor.fork_pending = true;
        supervisor.harness = "claude_code".into();
        supervisor.started = Some(CliStarted {
            pid: 0,
            start_ticks: 0,
            native_conversation_id: "native".into(),
        });
        let first = queue_owner(&mut supervisor);
        supervisor
            .begin_stop(
                StopCause::Exited {
                    code: Some(1),
                    signal: None,
                },
                false,
            )
            .unwrap();
        supervisor.finish_stop().unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            bodies.iter().any(|body| matches!(
                body,
                Body::InputRejected(rejected)
                    if rejected.command_id == first.0.to_string()
                        && rejected.reason == "fork_failed"
            )),
            "the first input is rejected as fork_failed: {bodies:?}"
        );
        assert!(
            !bodies
                .iter()
                .any(|body| matches!(body, Body::DispatchDeferred(_))),
            "not a generic deferral: {bodies:?}"
        );
    }

    #[tokio::test]
    async fn an_accepted_input_carries_the_cut_of_its_native_turn() {
        let (_dir, mut supervisor, state) = test_supervisor();
        supervisor.fork_at_v1 = true;
        state.lock().unwrap().fork_cut = Some("parent-uuid".into());
        supervisor.harness = "claude_code".into();
        supervisor.fork_pending = true;
        supervisor.started = Some(CliStarted {
            pid: 0,
            start_ticks: 0,
            native_conversation_id: "native".into(),
        });
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let execution_id = supervisor.spec.execution_id.to_string();
        let bodies = shipped_bodies(&mut supervisor);
        let cut = bodies
            .iter()
            .find_map(|body| match body {
                Body::InputAccepted(accepted) if accepted.command_id == first.0.to_string() => {
                    accepted.fork_cut.clone()
                }
                _ => None,
            })
            .expect("accepted receipt with a cut");
        assert_eq!(cut.harness, "claude_code");
        assert_eq!(cut.native_session_id, "native");
        assert_eq!(cut.cut, "parent-uuid");
        assert_eq!(cut.execution_id, execution_id);
        // Принятие первого ввода расходует рецепт.
        assert!(!supervisor.fork_pending);
        assert!(supervisor.fork_accepted);
    }

    /// Старый хаб не согласовал нативный форк: квитанция без точки, как до T2.
    #[tokio::test]
    async fn an_accepted_input_without_the_negotiated_bit_carries_no_cut() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().fork_cut = Some("parent-uuid".into());
        supervisor.harness = "claude_code".into();
        supervisor.started = Some(CliStarted {
            pid: 0,
            start_ticks: 0,
            native_conversation_id: "native".into(),
        });
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        let accepted = bodies
            .iter()
            .find_map(|body| match body {
                Body::InputAccepted(accepted) if accepted.command_id == first.0.to_string() => {
                    Some(accepted)
                }
                _ => None,
            })
            .expect("accepted receipt");
        assert!(
            accepted.fork_cut.is_none(),
            "no cut without the negotiated bit: {accepted:?}"
        );
    }
    #[tokio::test]
    async fn dynamic_close_phase_unblocks_steer_before_the_next_cli_event() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().steer_accept = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::RequestOpened {
                request_id: "dyn-1".into(),
                kind: "question".into(),
                payload: serde_json::json!({"questions": [{"id": "q0", "text": "?", "options": [{"label": "A"}, {"label": "B"}], "multi_select": true, "allow_custom": false}]}),
            })
            .await
            .unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::Phase {
                phase: crate::adapter::Phase::AwaitingAnswer,
                tool_name: None,
                summary: None,
            })
            .await
            .unwrap();
        assert_eq!(
            supervisor.last_phase.as_ref().unwrap().phase,
            "awaiting_answer"
        );
        // Адаптер закрывает динамическую карточку и сразу публикует реальную
        // не-ожидающую фазу: без неё один только прежний awaiting_answer держал бы
        // «Отправить сейчас» до следующего события CLI.
        supervisor
            .on_adapter_event(AdapterEvent::RequestClosed {
                request_id: "dyn-1".into(),
                reason: "cli_cancelled".into(),
            })
            .await
            .unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::Phase {
                phase: crate::adapter::Phase::Generating,
                tool_name: None,
                summary: None,
            })
            .await
            .unwrap();
        assert_eq!(supervisor.last_phase.as_ref().unwrap().phase, "generating");
        assert!(!supervisor.sj.has_open_requests());
        let deliver = steer_deliver(&supervisor, first.0, "now");
        let key = steer_key(&deliver);
        supervisor.on_steer(deliver).await.unwrap();
        assert!(
            supervisor.inputs[&key].accepted,
            "stale wait must not block steer once the dynamic card is gone"
        );
        let bodies = shipped_bodies(&mut supervisor);
        assert!(!bodies.iter().any(|body| matches!(
            body,
            Body::DispatchDeferred(deferred) if deferred.reason == "steer_request_open"
        )));
    }

    #[tokio::test]
    async fn dynamic_success_keeps_open_native_permission_phase_in_journal() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        let _first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::RequestOpened {
                request_id: "perm-1".into(),
                kind: "permission".into(),
                payload: serde_json::json!({
                    "tool_name": "shell",
                    "command": "ls",
                    "cwd": "/tmp",
                    "input": {}
                }),
            })
            .await
            .unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::Phase {
                phase: crate::adapter::Phase::AwaitingPermission,
                tool_name: None,
                summary: None,
            })
            .await
            .unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::RequestOpened {
                request_id: "dyn-1".into(),
                kind: "question".into(),
                payload: serde_json::json!({"questions": [{"id": "q0", "text": "?", "options": [{"label": "A"}], "multi_select": true, "allow_custom": false}]}),
            })
            .await
            .unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::Phase {
                phase: crate::adapter::Phase::AwaitingAnswer,
                tool_name: None,
                summary: None,
            })
            .await
            .unwrap();
        assert_eq!(
            supervisor.last_phase.as_ref().unwrap().phase,
            "awaiting_answer"
        );
        assert_eq!(supervisor.sj.open_requests().len(), 2);
        supervisor
            .record(Body::DecisionTransmissionStarted(
                DecisionTransmissionStarted {
                    request_id: "dyn-1".into(),
                    decision_id: "dec-1".into(),
                    machine_time_ms: 0,
                },
            ))
            .unwrap();
        supervisor
            .record(Body::DecisionApplied(DecisionApplied {
                request_id: "dyn-1".into(),
                decision_id: "dec-1".into(),
                proof_kind: "codex_dynamic_tool_completed".into(),
                proof_payload_json: b"{}".to_vec(),
            }))
            .unwrap();
        let open_after = supervisor.sj.open_requests();
        assert_eq!(open_after.len(), 1);
        assert_eq!(open_after[0].request_id, "perm-1");
        supervisor
            .on_adapter_event(AdapterEvent::Phase {
                phase: crate::adapter::Phase::AwaitingPermission,
                tool_name: None,
                summary: None,
            })
            .await
            .unwrap();
        assert_eq!(
            supervisor.last_phase.as_ref().unwrap().phase,
            "awaiting_permission",
            "an open native sibling must keep its real wait after dynamic success"
        );
        let bodies = shipped_bodies(&mut supervisor);
        let phases: Vec<&str> = bodies
            .iter()
            .filter_map(|body| match body {
                Body::PhaseChanged(fact) => Some(fact.phase.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            phases,
            vec![
                "awaiting_permission",
                "awaiting_answer",
                "awaiting_permission"
            ]
        );
        supervisor
            .on_adapter_event(AdapterEvent::RequestClosed {
                request_id: "perm-1".into(),
                reason: "rpc_id_collision".into(),
            })
            .await
            .unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::Phase {
                phase: crate::adapter::Phase::Generating,
                tool_name: None,
                summary: None,
            })
            .await
            .unwrap();
        assert_eq!(supervisor.last_phase.as_ref().unwrap().phase, "generating");
        assert!(!supervisor.sj.has_open_requests());
    }

    #[tokio::test]
    async fn retry_event_becomes_a_generating_phase_with_the_typed_payload() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let info = canterlot_proto::worker::v1::RetryInfo {
            attempt: 2,
            max_retries: 10,
            delay_ms: 8000,
            http_status: 529,
            category: "overloaded".into(),
            no_response_waited_ms: 0,
        };
        supervisor
            .on_adapter_event(AdapterEvent::Retry { info: info.clone() })
            .await
            .unwrap();
        let phase = supervisor.last_phase.clone().expect("phase recorded");
        assert_eq!(phase.phase, "generating");
        assert_eq!(phase.summary, "retry 2/10");
        assert_eq!(phase.retry, Some(info));
    }

    #[tokio::test]
    async fn guarded_interrupt_for_another_turn_is_refused_without_touching_the_cli() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().ack_interrupt = true;
        queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let checkpoint = supervisor.sj.progress_seq();
        supervisor
            .on_interrupt_guarded("int-1".into(), 1, Uuid::now_v7().to_string(), checkpoint)
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().interrupt_calls, 0);
        assert!(!supervisor.aborting_turn && !supervisor.interrupted);
        assert!(supervisor.pending_interrupts.is_empty());
    }

    #[tokio::test]
    async fn guarded_interrupt_after_newer_progress_is_refused() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().ack_interrupt = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let checkpoint = supervisor.sj.progress_seq();
        // Ход ожил после того, как хаб принял решение по старой картине.
        supervisor
            .on_adapter_event(AdapterEvent::Phase {
                phase: crate::adapter::Phase::Generating,
                tool_name: None,
                summary: None,
            })
            .await
            .unwrap();
        assert!(supervisor.sj.progress_seq() > checkpoint);
        supervisor
            .on_interrupt_guarded("int-1".into(), 1, first.0.to_string(), checkpoint)
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().interrupt_calls, 0);
        assert!(!supervisor.aborting_turn && supervisor.pending_interrupts.is_empty());
    }

    /// Событие прогресса уже готово у адаптера, но ещё не записано в журнал: охрана не
    /// должна решать по картине до него, иначе прервёт ход, который ожил.
    #[tokio::test]
    async fn guarded_interrupt_sees_a_ready_but_unjournaled_progress_event() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().ack_interrupt = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let checkpoint = supervisor.sj.progress_seq();
        state
            .lock()
            .unwrap()
            .ready_events
            .push_back(AdapterEvent::Phase {
                phase: crate::adapter::Phase::Generating,
                tool_name: None,
                summary: None,
            });
        supervisor
            .on_interrupt_guarded("int-1".into(), 1, first.0.to_string(), checkpoint)
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().interrupt_calls, 0);
        assert!(!supervisor.aborting_turn && supervisor.pending_interrupts.is_empty());
    }

    /// Мелкая дельта уже открытого блока — тоже прогресс хода. Без сброса накопленного
    /// текста в журнал охрана видит старую картину и прерывает живой ход.
    #[tokio::test]
    async fn guarded_interrupt_sees_a_ready_but_unjournaled_block_delta() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().ack_interrupt = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let block_id = start_text_block(&mut supervisor).await;
        supervisor.sj.flush().unwrap();
        let checkpoint = supervisor.sj.progress_seq();
        state
            .lock()
            .unwrap()
            .ready_events
            .push_back(AdapterEvent::BlockDelta {
                block_id,
                append: "small delta".into(),
            });
        supervisor
            .on_interrupt_guarded("int-1".into(), 1, first.0.to_string(), checkpoint)
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().interrupt_calls, 0);
        assert!(!supervisor.aborting_turn && supervisor.pending_interrupts.is_empty());
    }

    /// Готовых событий больше, чем бюджет охраны: решать по неполной картине нельзя,
    /// interrupt отклоняется, процесс не трогается.
    #[tokio::test]
    async fn guarded_interrupt_refuses_when_more_ready_events_remain_than_the_budget() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().ack_interrupt = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let checkpoint = supervisor.sj.progress_seq();
        for _ in 0..(GUARD_DRAIN_BUDGET + 10) {
            state
                .lock()
                .unwrap()
                .ready_events
                .push_back(AdapterEvent::Progress);
        }
        supervisor
            .on_interrupt_guarded("int-1".into(), 1, first.0.to_string(), checkpoint)
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().interrupt_calls, 0);
        assert!(!supervisor.aborting_turn && supervisor.pending_interrupts.is_empty());
    }

    /// Ровно столько готовых событий, сколько вмещает бюджет, и ни одного сверх него:
    /// картина полная, охрана решает как обычно.
    #[tokio::test]
    async fn guarded_interrupt_with_exactly_the_budget_of_ready_events_still_decides() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().ack_interrupt = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let checkpoint = supervisor.sj.progress_seq();
        for _ in 0..GUARD_DRAIN_BUDGET {
            state
                .lock()
                .unwrap()
                .ready_events
                .push_back(AdapterEvent::Progress);
        }
        supervisor
            .on_interrupt_guarded("int-1".into(), 1, first.0.to_string(), checkpoint)
            .await
            .unwrap();
        assert!(state.lock().unwrap().ready_events.is_empty());
    }

    #[tokio::test]
    async fn guarded_interrupt_for_the_same_turn_and_checkpoint_goes_through() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().ack_interrupt = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let checkpoint = supervisor.sj.progress_seq();
        supervisor
            .on_interrupt_guarded("int-1".into(), 1, first.0.to_string(), checkpoint)
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().interrupt_calls, 1);
        assert!(supervisor.aborting_turn);
        assert_eq!(supervisor.pending_interrupts.len(), 1);
    }

    #[tokio::test]
    async fn adapter_progress_is_journaled_as_stream_progress_without_moving_the_phase() {
        let (_dir, mut supervisor, _state) = test_supervisor();
        queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::Phase {
                phase: crate::adapter::Phase::Generating,
                tool_name: None,
                summary: None,
            })
            .await
            .unwrap();
        let after_phase = supervisor.sj.progress_seq();
        // Первый сигнал жизни сразу после смены фазы лишний: запись уже свежая.
        supervisor
            .on_adapter_event(AdapterEvent::Progress)
            .await
            .unwrap();
        assert_eq!(supervisor.sj.progress_seq(), after_phase);
        // Записи прогресса давно не было: сигнал записывается, хаб видит, что ход жив.
        supervisor.last_progress_record = None;
        supervisor
            .on_adapter_event(AdapterEvent::Progress)
            .await
            .unwrap();
        assert!(supervisor.sj.progress_seq() > after_phase);
    }

    fn permission_opened(request_id: &str) -> AdapterEvent {
        AdapterEvent::RequestOpened {
            request_id: request_id.into(),
            kind: "permission".into(),
            payload: serde_json::json!({"tool_name": "Bash", "input": {"command": "ls"}}),
        }
    }

    #[tokio::test]
    async fn request_opened_during_an_interrupt_is_refused_to_the_cli() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().ack_interrupt = true;
        queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor.on_interrupt("int-1".into(), 1).await.unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-late"))
            .await
            .unwrap();
        assert!(!supervisor.sj.has_open_requests());
        assert_eq!(state.lock().unwrap().refused, vec!["req-late".to_owned()]);
    }

    #[tokio::test]
    async fn interrupt_not_applicable_leaves_the_turn_answerable() {
        let (_dir, mut supervisor, state) = test_supervisor();
        queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-1"))
            .await
            .unwrap();
        supervisor.on_interrupt("int-1".into(), 1).await.unwrap();
        assert!(!supervisor.aborting_turn, "nothing is being aborted");
        assert!(
            supervisor.sj.request("req-1").is_some() && supervisor.sj.has_open_requests(),
            "the request stays open for the owner"
        );
        assert!(state.lock().unwrap().refused.is_empty());
    }

    /// Неподтверждённая передача: запрос закрыт для супервизора (вливание больше
    /// не откладывается до конца хода, повторная команда не передаётся адаптеру
    /// второй раз — и после чистки журнала из SJ), а соседний по-настоящему
    /// открытый запрос по-прежнему откладывает вливание. Адаптер неподтверждённый
    /// запрос ещё держит у себя, поэтому конец хода обязан снять его отказом,
    /// как делал до терминального состояния в SJ.
    #[tokio::test]
    async fn an_unconfirmed_decision_closes_the_request_without_retransmitting() {
        let (_dir, mut supervisor, state) = test_supervisor();
        {
            let mut state = state.lock().unwrap();
            state.decision_undetermined = true;
            state.steer_accept = true;
        }
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-1"))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-2"))
            .await
            .unwrap();
        let decision = |supervisor: &Supervisor| DeliverDecision {
            request_id: "req-1".into(),
            decision_id: "d1".into(),
            generation: supervisor.spec.generation,
            kind: "permission".into(),
            decision_payload_json: serde_json::to_vec(&DecisionPayload::Permission {
                behavior: canterlot_proto::requests::PermissionBehavior::Allow,
                message: None,
            })
            .unwrap(),
        };
        supervisor.on_decision(decision(&supervisor)).await.unwrap();
        assert_eq!(state.lock().unwrap().decision_calls, ["req-1"]);
        assert_eq!(
            state.lock().unwrap().pending_requests,
            ["req-1"],
            "the adapter still holds the unconfirmed request"
        );
        let request = supervisor
            .sj
            .request("req-1")
            .expect("unconfirmed request stays known");
        assert!(request.terminal, "unconfirmed is closed for the supervisor");
        assert_eq!(request.transmission.as_deref(), Some("d1"));
        assert_eq!(
            supervisor
                .sj
                .open_requests()
                .iter()
                .map(|request| request.request_id.as_str())
                .collect::<Vec<_>>(),
            ["req-2"],
            "the separate pending request stays open"
        );
        // Повторная выдача той же команды не уходит адаптеру второй раз.
        supervisor.on_decision(decision(&supervisor)).await.unwrap();
        assert_eq!(
            state.lock().unwrap().decision_calls,
            ["req-1"],
            "no second transmission of the same decision"
        );
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::DecisionUnconfirmed(fact)
                if fact.request_id == "req-1" && fact.decision_id == "d1"
        )));
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::DecisionNotApplied(fact)
                if fact.request_id == "req-1"
                    && fact.decision_id == "d1"
                    && fact.reason == "already_transmitted"
        )));
        // Отправка подтвердила журнал: неподтверждённый запрос из SJ ушёл,
        // повторная команда адаптеру больше не передаётся.
        assert!(
            supervisor.sj.request("req-1").is_none(),
            "acked unconfirmed request is pruned from the journal"
        );
        supervisor.on_decision(decision(&supervisor)).await.unwrap();
        assert_eq!(
            state.lock().unwrap().decision_calls,
            ["req-1"],
            "a retry after pruning never re-enters the adapter"
        );
        assert_eq!(
            state.lock().unwrap().pending_requests,
            ["req-1"],
            "the retry does not touch the adapter-held request either"
        );
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::DecisionNotApplied(fact)
                if fact.request_id == "req-1"
                    && fact.decision_id == "d1"
                    && fact.reason == "request_closed"
        )));
        // Пока открыт соседний запрос, вливание откладывается как раньше.
        let blocked = steer_deliver(&supervisor, first.0, "blocked by req-2");
        let blocked_key = steer_key(&blocked);
        supervisor.on_steer(blocked).await.unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::DispatchDeferred(deferred)
                if deferred.command_id == blocked_key.0.to_string()
                    && deferred.reason == "steer_request_open"
        )));
        supervisor
            .on_adapter_event(AdapterEvent::RequestClosed {
                request_id: "req-2".into(),
                reason: "answered".into(),
            })
            .await
            .unwrap();
        // Неподтверждённый запрос вливание больше не держит.
        let deliver = steer_deliver(&supervisor, first.0, "after unconfirmed");
        let key = steer_key(&deliver);
        supervisor.on_steer(deliver).await.unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            !bodies.iter().any(|body| matches!(
                body,
                Body::DispatchDeferred(deferred)
                    if deferred.command_id == key.0.to_string()
                        && deferred.reason == "steer_request_open"
            )),
            "steer is not deferred for the rest of the turn: {bodies:?}"
        );
        assert!(supervisor.inputs[&key].accepted, "steer reached the agent");
        // Конец хода отказывает и по-настоящему открытому запросу, и
        // неподтверждённому, который адаптер всё ещё держит: снимок только
        // открытых запросов его бы пропустил и оставил висеть между ходами.
        supervisor
            .on_adapter_event(permission_opened("req-3"))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(run_finished(first.0, crate::adapter::RunEnd::Completed))
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().refused, ["req-1", "req-3"]);
        assert!(
            state.lock().unwrap().pending_requests.is_empty(),
            "turn end retires every request the adapter still held"
        );
    }

    /// Адаптер закрыл неподтверждённый запрос сам (событие `RequestClosed`):
    /// его состояние у адаптера уже снято, конец хода повторно не отказывает.
    #[tokio::test]
    async fn a_close_event_for_an_unconfirmed_request_skips_turn_end_refusal() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().decision_undetermined = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-1"))
            .await
            .unwrap();
        supervisor
            .on_decision(DeliverDecision {
                request_id: "req-1".into(),
                decision_id: "d1".into(),
                generation: supervisor.spec.generation,
                kind: "permission".into(),
                decision_payload_json: serde_json::to_vec(&DecisionPayload::Permission {
                    behavior: canterlot_proto::requests::PermissionBehavior::Allow,
                    message: None,
                })
                .unwrap(),
            })
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().pending_requests, ["req-1"]);
        supervisor
            .on_adapter_event(AdapterEvent::RequestClosed {
                request_id: "req-1".into(),
                reason: "answered".into(),
            })
            .await
            .unwrap();
        // Адаптер событием подтвердил, что снял запрос у себя.
        state
            .lock()
            .unwrap()
            .pending_requests
            .retain(|pending| pending != "req-1");
        supervisor
            .on_adapter_event(run_finished(first.0, crate::adapter::RunEnd::Completed))
            .await
            .unwrap();
        assert!(
            state.lock().unwrap().refused.is_empty(),
            "an adapter-closed request is not refused again at turn end"
        );
    }

    fn phase_event(phase: crate::adapter::Phase) -> AdapterEvent {
        AdapterEvent::Phase {
            phase,
            tool_name: None,
            summary: None,
        }
    }

    fn permission_decision(
        supervisor: &Supervisor,
        request_id: &str,
        decision_id: &str,
    ) -> DeliverDecision {
        DeliverDecision {
            request_id: request_id.into(),
            decision_id: decision_id.into(),
            generation: supervisor.spec.generation,
            kind: "permission".into(),
            decision_payload_json: serde_json::to_vec(&DecisionPayload::Permission {
                behavior: canterlot_proto::requests::PermissionBehavior::Allow,
                message: None,
            })
            .unwrap(),
        }
    }

    fn shipped_phases(bodies: &[Body]) -> Vec<&str> {
        bodies
            .iter()
            .filter_map(|body| match body {
                Body::PhaseChanged(fact) => Some(fact.phase.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Фазы после неподтверждённого факта: журнал в тестах отдаётся целиком,
    /// поэтому до решения фазы смотреть нельзя.
    fn phases_after_unconfirmed(bodies: &[Body]) -> Vec<&str> {
        let at = bodies
            .iter()
            .rposition(|body| matches!(body, Body::DecisionUnconfirmed(_)))
            .expect("the unconfirmed fact is shipped");
        shipped_phases(&bodies[at + 1..])
    }

    /// Неподтверждённое решение последнего открытого запроса: адаптер фазу ожидания
    /// сам не покидает (Claude выходит из неё только по `Applied`), а CLI молчит.
    /// Супервизор обязан снять устаревшую кэшированную и опубликованную фазу ожидания,
    /// иначе хаб по фазе держит очередь и отказывает «Отправить сейчас», хотя
    /// открытого запроса уже нет. Запрос у адаптера это не трогает: отказ — в конце хода.
    #[tokio::test]
    async fn an_unconfirmed_decision_clears_the_stale_awaiting_phase() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().decision_undetermined = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-1"))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(phase_event(crate::adapter::Phase::AwaitingPermission))
            .await
            .unwrap();
        assert_eq!(
            supervisor
                .last_phase
                .as_ref()
                .map(|fact| fact.phase.as_str()),
            Some("awaiting_permission"),
            "the waiting phase is cached and published before the decision"
        );
        let _ = shipped_bodies(&mut supervisor);
        supervisor
            .on_decision(permission_decision(&supervisor, "req-1", "d1"))
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert_eq!(
            phases_after_unconfirmed(&bodies).last(),
            Some(&"unknown"),
            "the stale waiting phase is cleared in the journal: {bodies:?}"
        );
        assert_eq!(
            supervisor
                .last_phase
                .as_ref()
                .map(|fact| fact.phase.as_str()),
            Some("unknown"),
            "the cached phase no longer says awaiting"
        );
        // Адаптер запрос по-прежнему держит: решение не передано повторно,
        // отказ не выдуман до конца хода.
        assert_eq!(state.lock().unwrap().decision_calls, ["req-1"]);
        assert_eq!(state.lock().unwrap().pending_requests, ["req-1"]);
        assert!(state.lock().unwrap().refused.is_empty());
        // Сигнал жизни хода повторяет кэш: устаревшее ожидание не воскресает.
        supervisor.last_progress_record = None;
        supervisor
            .on_adapter_event(AdapterEvent::Progress)
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        // После подтверждения и компакции журнал может отдать только новую запись.
        let phases = match bodies
            .iter()
            .rposition(|body| matches!(body, Body::DecisionUnconfirmed(_)))
        {
            Some(at) => shipped_phases(&bodies[at + 1..]),
            None => shipped_phases(&bodies),
        };
        assert_eq!(
            phases.last(),
            Some(&"unknown"),
            "progress heartbeat re-emits the cleared phase: {bodies:?}"
        );
        assert!(
            !phases.contains(&"awaiting_permission"),
            "the waiting phase does not come back: {bodies:?}"
        );
        // Прежняя чистка в конце хода цела: запрос у адаптера снимается отказом.
        supervisor
            .on_adapter_event(run_finished(first.0, crate::adapter::RunEnd::Completed))
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().refused, ["req-1"]);
    }

    /// Живой соседний запрос: фаза ожидания настоящая, сброс по неподтверждённому
    /// решению другого запроса её не снимает.
    #[tokio::test]
    async fn an_unconfirmed_decision_keeps_the_waiting_phase_while_a_sibling_is_open() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().decision_undetermined = true;
        queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-1"))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-2"))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(phase_event(crate::adapter::Phase::AwaitingPermission))
            .await
            .unwrap();
        let _ = shipped_bodies(&mut supervisor);
        supervisor
            .on_decision(permission_decision(&supervisor, "req-1", "d1"))
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            phases_after_unconfirmed(&bodies).is_empty(),
            "the waiting phase stands while the sibling request is open: {bodies:?}"
        );
        assert_eq!(
            supervisor
                .last_phase
                .as_ref()
                .map(|fact| fact.phase.as_str()),
            Some("awaiting_permission")
        );
        supervisor.last_progress_record = None;
        supervisor
            .on_adapter_event(AdapterEvent::Progress)
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert_eq!(
            phases_after_unconfirmed(&bodies),
            vec!["awaiting_permission"],
            "heartbeat still reports the real waiting phase: {bodies:?}"
        );
        // Адаптер закрыл живой запрос и сообщил настоящую работу: она и побеждает.
        supervisor
            .on_adapter_event(AdapterEvent::RequestClosed {
                request_id: "req-2".into(),
                reason: "answered".into(),
            })
            .await
            .unwrap();
        supervisor
            .on_adapter_event(phase_event(crate::adapter::Phase::Generating))
            .await
            .unwrap();
        assert_eq!(
            supervisor
                .last_phase
                .as_ref()
                .map(|fact| fact.phase.as_str()),
            Some("generating"),
            "real adapter progress is never overridden"
        );
    }

    /// Настоящий прогресс адаптера успел прийти до неподтверждённого исхода:
    /// кэшированная фаза уже не ожидание, и сброс её не трогает.
    #[tokio::test]
    async fn an_unconfirmed_decision_does_not_override_reported_progress() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().decision_undetermined = true;
        queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-1"))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(phase_event(crate::adapter::Phase::AwaitingPermission))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(phase_event(crate::adapter::Phase::Generating))
            .await
            .unwrap();
        let _ = shipped_bodies(&mut supervisor);
        supervisor
            .on_decision(permission_decision(&supervisor, "req-1", "d1"))
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            phases_after_unconfirmed(&bodies).is_empty(),
            "no phase is fabricated over the reported progress: {bodies:?}"
        );
        assert_eq!(
            supervisor
                .last_phase
                .as_ref()
                .map(|fact| fact.phase.as_str()),
            Some("generating")
        );
        assert_eq!(state.lock().unwrap().pending_requests, ["req-1"]);
    }

    /// Неподтверждённое решение не по последнему запросу: пока соседний жив,
    /// фаза ожидания стоит. Но когда соседний применён, адаптер Claude фазу не
    /// покидает — у него в `requests` остаётся неподтверждённый запрос, и
    /// `leave_request_phase` молчит. Сброс обязан случиться в этот момент,
    /// иначе молчащий CLI навсегда остаётся в опубликованном ожидании.
    #[tokio::test]
    async fn an_applied_sibling_after_an_unconfirmed_decision_clears_the_waiting_phase() {
        let (_dir, mut supervisor, state) = test_supervisor();
        {
            let mut state = state.lock().unwrap();
            state.undetermined_requests.push("req-1".into());
            state.applied_requests.push("req-2".into());
        }
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-1"))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-2"))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(phase_event(crate::adapter::Phase::AwaitingPermission))
            .await
            .unwrap();
        supervisor
            .on_decision(permission_decision(&supervisor, "req-1", "d1"))
            .await
            .unwrap();
        assert_eq!(
            supervisor
                .last_phase
                .as_ref()
                .map(|fact| fact.phase.as_str()),
            Some("awaiting_permission"),
            "the live sibling keeps the waiting phase"
        );
        assert_eq!(state.lock().unwrap().pending_requests, ["req-1"]);
        // Соседнее решение применено: события фазы от адаптера не будет.
        supervisor
            .on_decision(permission_decision(&supervisor, "req-2", "d2"))
            .await
            .unwrap();
        assert_eq!(
            state.lock().unwrap().decision_calls,
            ["req-1", "req-2"],
            "each decision reaches the adapter once"
        );
        assert_eq!(
            supervisor
                .last_phase
                .as_ref()
                .map(|fact| fact.phase.as_str()),
            Some("unknown"),
            "retiring the last sibling clears the stale waiting phase without an adapter phase event"
        );
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            shipped_phases(&bodies).contains(&"unknown"),
            "the cleared phase is published: {bodies:?}"
        );
        // Запрос у адаптера не тронут: снятие по-прежнему в конце хода.
        assert_eq!(state.lock().unwrap().pending_requests, ["req-1"]);
        assert!(state.lock().unwrap().refused.is_empty());
        supervisor.last_progress_record = None;
        supervisor
            .on_adapter_event(AdapterEvent::Progress)
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            !shipped_phases(&bodies).contains(&"awaiting_permission")
                || shipped_phases(&bodies).last() == Some(&"unknown"),
            "heartbeat does not rearm the stale wait: {bodies:?}"
        );
        assert_eq!(shipped_phases(&bodies).last(), Some(&"unknown"));
        supervisor
            .on_adapter_event(run_finished(first.0, crate::adapter::RunEnd::Completed))
            .await
            .unwrap();
        assert_eq!(
            state.lock().unwrap().refused,
            ["req-1"],
            "turn end still retires the request the adapter holds"
        );
    }

    /// Тот же остаток, но последний соседний запрос закрывает сам адаптер
    /// событием `RequestClosed` — и никакой фазы после него не приходит:
    /// у адаптера неподтверждённый запрос остался в `requests`.
    #[tokio::test]
    async fn a_sibling_closed_by_the_adapter_after_an_unconfirmed_decision_clears_the_phase() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state
            .lock()
            .unwrap()
            .undetermined_requests
            .push("req-1".into());
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-1"))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-2"))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(phase_event(crate::adapter::Phase::AwaitingPermission))
            .await
            .unwrap();
        supervisor
            .on_decision(permission_decision(&supervisor, "req-1", "d1"))
            .await
            .unwrap();
        assert_eq!(
            supervisor
                .last_phase
                .as_ref()
                .map(|fact| fact.phase.as_str()),
            Some("awaiting_permission"),
            "the live sibling keeps the waiting phase"
        );
        supervisor
            .on_adapter_event(AdapterEvent::RequestClosed {
                request_id: "req-2".into(),
                reason: "cancelled".into(),
            })
            .await
            .unwrap();
        assert_eq!(
            supervisor
                .last_phase
                .as_ref()
                .map(|fact| fact.phase.as_str()),
            Some("unknown"),
            "the adapter retiring the last sibling clears the stale phase even without a phase event"
        );
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            shipped_phases(&bodies).contains(&"unknown"),
            "the cleared phase is published: {bodies:?}"
        );
        assert_eq!(state.lock().unwrap().pending_requests, ["req-1"]);
        assert!(state.lock().unwrap().refused.is_empty());
        supervisor.last_progress_record = None;
        supervisor
            .on_adapter_event(AdapterEvent::Progress)
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert_eq!(shipped_phases(&bodies).last(), Some(&"unknown"));
        supervisor
            .on_adapter_event(run_finished(first.0, crate::adapter::RunEnd::Completed))
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().refused, ["req-1"]);
    }

    /// Обычный путь без неподтверждённых решений не меняется: применённый
    /// соседний запрос сам по себе фазу ожидания не сбрасывает — её уберёт
    /// настоящая фаза адаптера, как раньше.
    #[tokio::test]
    async fn an_applied_sibling_without_unconfirmed_leaves_the_phase_unchanged() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().applied_requests.push("req-2".into());
        queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-1"))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-2"))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(phase_event(crate::adapter::Phase::AwaitingPermission))
            .await
            .unwrap();
        let _ = shipped_bodies(&mut supervisor);
        supervisor
            .on_decision(permission_decision(&supervisor, "req-2", "d2"))
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            !shipped_phases(&bodies).contains(&"unknown"),
            "no phase is fabricated without an unconfirmed cleanup: {bodies:?}"
        );
        assert_eq!(
            supervisor
                .last_phase
                .as_ref()
                .map(|fact| fact.phase.as_str()),
            Some("awaiting_permission"),
            "the ordinary applied path is unchanged"
        );
    }

    /// Прерывание закрывает неподтверждённый запрос внутри адаптера: конец
    /// прерванного хода не отказывает ему второй раз.
    #[tokio::test]
    async fn an_interrupt_retires_an_unconfirmed_request_without_turn_end_refusal() {
        let (_dir, mut supervisor, state) = test_supervisor();
        {
            let mut state = state.lock().unwrap();
            state.decision_undetermined = true;
            state.ack_interrupt = true;
        }
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor
            .on_adapter_event(permission_opened("req-1"))
            .await
            .unwrap();
        supervisor
            .on_decision(DeliverDecision {
                request_id: "req-1".into(),
                decision_id: "d1".into(),
                generation: supervisor.spec.generation,
                kind: "permission".into(),
                decision_payload_json: serde_json::to_vec(&DecisionPayload::Permission {
                    behavior: canterlot_proto::requests::PermissionBehavior::Allow,
                    message: None,
                })
                .unwrap(),
            })
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().pending_requests, ["req-1"]);
        supervisor.on_interrupt("int-1".into(), 1).await.unwrap();
        // Прерывание адаптера снимает его запросы внутри адаптера.
        state
            .lock()
            .unwrap()
            .pending_requests
            .retain(|pending| pending != "req-1");
        supervisor
            .on_adapter_event(run_finished(first.0, crate::adapter::RunEnd::Interrupted))
            .await
            .unwrap();
        assert!(
            state.lock().unwrap().refused.is_empty(),
            "an interrupted request is not refused again at turn end"
        );
    }

    #[tokio::test]
    async fn interrupt_mark_does_not_outlive_the_next_turn() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().ack_interrupt = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        supervisor.on_interrupt("int-1".into(), 1).await.unwrap();
        assert!(supervisor.interrupted);
        supervisor
            .on_adapter_event(AdapterEvent::RunFinished {
                input_command_id: first.0,
                usage: Vec::new(),
                context_tokens: 0,
                context_window_tokens: 0,
                end: crate::adapter::RunEnd::Completed,
                error_category: None,
            })
            .await
            .unwrap();
        assert!(
            supervisor.interrupted,
            "an exit right after it is still a user stop"
        );
        supervisor
            .on_adapter_event(AdapterEvent::Phase {
                phase: crate::adapter::Phase::AwaitingInput,
                tool_name: None,
                summary: None,
            })
            .await
            .unwrap();
        queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        assert!(
            !supervisor.interrupted,
            "a later clean exit is a normal exit"
        );
    }

    fn run_finished(command: Uuid, end: crate::adapter::RunEnd) -> AdapterEvent {
        AdapterEvent::RunFinished {
            input_command_id: command,
            usage: Vec::new(),
            context_tokens: 0,
            context_window_tokens: 0,
            end,
            error_category: None,
        }
    }

    /// CLI прервал прогон, не приписанный ни одной команде: прерывание кончилось с ним,
    /// а не с ходом команды, который идёт дальше.
    #[tokio::test]
    async fn interrupt_completes_with_the_run_it_interrupted_not_with_the_next_one() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().ack_interrupt = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        // Без ждущего прерывания такой конец ничего не значит.
        supervisor
            .on_adapter_event(AdapterEvent::InterruptedRunEnded)
            .await
            .unwrap();

        supervisor.on_interrupt("int-1".into(), 1).await.unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::InterruptedRunEnded)
            .await
            .unwrap();
        assert_eq!(
            interrupt_states(&shipped_bodies(&mut supervisor), "int-1"),
            [
                InterruptState::SentToAgent as i32,
                InterruptState::Acknowledged as i32,
                InterruptState::Completed as i32,
            ]
        );
        assert_eq!(supervisor.active_turn, Some(first.0), "the turn goes on");
        assert!(!supervisor.aborting_turn, "nothing is being aborted now");
        // Ход команды отвечает владельцу как обычно.
        supervisor
            .on_adapter_event(permission_opened("req-1"))
            .await
            .unwrap();
        assert!(supervisor.sj.request("req-1").is_some() && supervisor.sj.has_open_requests());
        assert!(state.lock().unwrap().refused.is_empty());

        supervisor.on_interrupt("int-2".into(), 1).await.unwrap();
        supervisor
            .on_adapter_event(run_finished(first.0, crate::adapter::RunEnd::Interrupted))
            .await
            .unwrap();
        let bodies = shipped_bodies(&mut supervisor);
        assert!(interrupt_states(&bodies, "int-1").is_empty(), "{bodies:?}");
        assert_eq!(
            interrupt_states(&bodies, "int-2").last(),
            Some(&(InterruptState::Completed as i32))
        );
    }

    /// Прерванный пробуждающий ход приписан прежней команде, а передана уже новая: прерывание
    /// кончилось с ним, и запросы новой команды не отклоняются как «во время прерывания».
    #[tokio::test]
    async fn interrupted_adopted_run_leaves_the_transmitted_turn_answerable() {
        let (_dir, mut supervisor, state) = test_supervisor();
        state.lock().unwrap().ack_interrupt = true;
        let first = queue_owner(&mut supervisor);
        supervisor.try_transmit().await.unwrap();
        let earlier = Uuid::now_v7();
        supervisor
            .on_adapter_event(AdapterEvent::RunAdopted {
                input_command_id: earlier,
            })
            .await
            .unwrap();
        supervisor.on_interrupt("int-1".into(), 1).await.unwrap();
        supervisor
            .on_adapter_event(run_finished(earlier, crate::adapter::RunEnd::Interrupted))
            .await
            .unwrap();
        assert_eq!(
            interrupt_states(&shipped_bodies(&mut supervisor), "int-1").last(),
            Some(&(InterruptState::Completed as i32))
        );
        assert_eq!(supervisor.active_turn, Some(first.0));
        supervisor
            .on_adapter_event(permission_opened("req-1"))
            .await
            .unwrap();
        assert!(supervisor.sj.has_open_requests());
        assert!(state.lock().unwrap().refused.is_empty());
    }

    #[tokio::test]
    async fn compaction_without_compact_v1_is_not_applicable() {
        let (_dir, mut supervisor, state) = test_supervisor();
        supervisor.compact_v1 = false;
        let id = Uuid::now_v7().to_string();
        supervisor.on_compact(id.clone(), 1).await.unwrap();
        assert_eq!(
            state.lock().unwrap().compact_calls,
            0,
            "never sent to the agent"
        );
        assert!(supervisor.pending_compaction.is_none());
        let bodies = shipped_bodies(&mut supervisor);
        assert!(
            bodies.iter().any(|body| matches!(
                body,
                Body::CompactionStatus(status)
                    if status.command_id == id
                        && status.state == i32::from(CompactionState::NotApplicable)
            )),
            "{bodies:?}"
        );
    }

    #[tokio::test]
    async fn guarded_ipc_arms_are_ignored_without_ack_or_execution() {
        use canterlot_proto::worker::ipc::{self, control_to_supervisor::Msg as Down};
        use canterlot_proto::worker::v1::{
            Command, GuardedInput, GuardedStart, NativeChildBinding, command,
        };
        let (_dir, mut supervisor, state) = test_supervisor();
        let (tx, mut rx) = mpsc::channel(16);
        supervisor.conns.insert(0, Conn { tx, attached: true });
        supervisor.attached = Some(0);
        let next = supervisor.sj.next_seq();
        let binding = NativeChildBinding {
            child_conversation_id: Uuid::now_v7().to_string(),
            recipe_sha256: vec![1; 32],
            payload_sha256: vec![2; 32],
        };
        let guarded_start = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: supervisor.spec.execution_id.to_string(),
            execution_generation: supervisor.spec.generation,
            kind: Some(command::Kind::GuardedStart(GuardedStart {
                binding: Some(binding.clone()),
                start: Some(canterlot_proto::worker::v1::StartExecution::default()),
            })),
        };
        let guarded_input = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: supervisor.spec.execution_id.to_string(),
            execution_generation: supervisor.spec.generation,
            kind: Some(command::Kind::GuardedInput(GuardedInput {
                binding: Some(binding),
                input: Some(canterlot_proto::worker::v1::DeliverInput::default()),
            })),
        };
        for message in [
            Down::GuardedStart(ipc::GuardedStart {
                command: Some(guarded_start.clone()),
                grant_nonce: vec![9; 32],
                start_cli: Some(ipc::StartCli::default()),
            }),
            Down::GuardedInput(ipc::GuardedInput {
                command: Some(guarded_input.clone()),
                grant_nonce: vec![9; 32],
            }),
        ] {
            supervisor
                .on_control(Control::Message(
                    0,
                    ControlToSupervisor { msg: Some(message) },
                ))
                .await
                .unwrap();
        }
        assert_eq!(supervisor.sj.next_seq(), next, "no journal records");
        assert!(supervisor.inputs.is_empty(), "no queued input");
        assert!(!supervisor.start_attempted, "no CLI start");
        assert!(rx.try_recv().is_err(), "no ack of any kind");
        assert!(
            state.lock().unwrap().transmit_calls.is_empty(),
            "adapter never received input"
        );

        // Прежний конверт Deliver с защищённой командой внутри тоже не
        // выполняется: адаптер ввода не находит текста и отказывает.
        supervisor
            .on_control(Control::Message(
                0,
                ControlToSupervisor {
                    msg: Some(Down::Deliver(ipc::Deliver {
                        command: Some(guarded_input),
                        files: vec![],
                    })),
                },
            ))
            .await
            .unwrap();
        assert!(supervisor.inputs.is_empty());
        let reply = rx.try_recv().unwrap().msg;
        assert!(
            matches!(&reply, Some(up::Msg::DeliverAck(ack)) if ack.result == "invalid"),
            "{reply:?}"
        );
    }

    #[tokio::test]
    async fn go_named_ipc_arms_are_ignored_and_smuggled_bound_commands_are_refused() {
        use canterlot_proto::worker::ipc::{self, control_to_supervisor::Msg as Down};
        use canterlot_proto::worker::v1::{
            Command, GoExecutionBinding, GoInput, GoPricing, GoStart, GoSteer, command,
        };
        let (_dir, mut supervisor, state) = test_supervisor();
        supervisor.release = ReleaseGates::tests_with_go_off();
        let (tx, mut rx) = mpsc::channel(16);
        supervisor.conns.insert(0, Conn { tx, attached: true });
        supervisor.attached = Some(0);
        let next = supervisor.sj.next_seq();
        let binding = GoExecutionBinding {
            account: "go-primary".into(),
            profile_id: "00000000-0000-0000-0000-000000000005".into(),
            binding_revision: "00000000-0000-0000-0000-000000000006".into(),
            harness: "opencode".into(),
            model: "opencode-go/deepseek-v4.1-flash".into(),
            pricing: GoPricing::Paid as i32,
        };
        let bound_start = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: supervisor.spec.execution_id.to_string(),
            execution_generation: supervisor.spec.generation,
            kind: Some(command::Kind::GoStart(GoStart {
                binding: Some(binding.clone()),
                start: Some(canterlot_proto::worker::v1::StartExecution::default()),
            })),
        };
        let bound_input = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: supervisor.spec.execution_id.to_string(),
            execution_generation: supervisor.spec.generation,
            kind: Some(command::Kind::GoInput(GoInput {
                binding: Some(binding.clone()),
                input: Some(canterlot_proto::worker::v1::DeliverInput::default()),
            })),
        };
        let bound_steer = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: supervisor.spec.execution_id.to_string(),
            execution_generation: supervisor.spec.generation,
            kind: Some(command::Kind::GoSteer(GoSteer {
                binding: Some(binding.clone()),
                steer: Some(canterlot_proto::worker::v1::SteerInput::default()),
            })),
        };
        for message in [
            Down::GoStart(ipc::GoStart {
                binding: Some(binding.clone()),
                start: Some(ipc::StartCli::default()),
                command: Some(bound_start.clone()),
            }),
            Down::GoDeliver(ipc::GoDeliver {
                binding: Some(binding.clone()),
                deliver: Some(ipc::Deliver {
                    command: Some(bound_input.clone()),
                    files: vec![],
                }),
            }),
            Down::GoDeliver(ipc::GoDeliver {
                binding: Some(binding.clone()),
                deliver: Some(ipc::Deliver {
                    command: Some(bound_steer.clone()),
                    files: vec![],
                }),
            }),
        ] {
            supervisor
                .on_control(Control::Message(
                    0,
                    ControlToSupervisor { msg: Some(message) },
                ))
                .await
                .unwrap();
        }
        assert_eq!(supervisor.sj.next_seq(), next, "no journal records");
        assert!(supervisor.inputs.is_empty(), "no queued input");
        assert!(!supervisor.start_attempted, "no CLI start");
        assert!(rx.try_recv().is_err(), "no ack of any kind");
        assert!(
            state.lock().unwrap().transmit_calls.is_empty(),
            "adapter never received input"
        );

        for command in [bound_start, bound_input, bound_steer] {
            supervisor
                .on_control(Control::Message(
                    0,
                    ControlToSupervisor {
                        msg: Some(Down::Deliver(ipc::Deliver {
                            command: Some(command),
                            files: vec![],
                        })),
                    },
                ))
                .await
                .unwrap();
            assert!(supervisor.inputs.is_empty());
            assert!(!supervisor.start_attempted, "smuggled start never launches");
            assert_eq!(supervisor.sj.next_seq(), next);
            let reply = rx.try_recv().unwrap().msg;
            assert!(
                matches!(&reply, Some(up::Msg::DeliverAck(ack)) if ack.result == "invalid"),
                "{reply:?}"
            );
        }
        assert!(
            state.lock().unwrap().transmit_calls.is_empty(),
            "smuggled bound commands never reach the adapter"
        );
    }

    #[tokio::test]
    async fn usage_only_binding_is_rejected_before_registry_lookup() {
        use canterlot_proto::worker::v1::{GoExecutionBinding, GoPricing};
        let (_dir, mut supervisor, state) = test_supervisor();
        supervisor.release = ReleaseGates::tests_with_go_execution();
        supervisor
            .spec
            .usage_only_go_sources
            .insert("go-primary".into());
        let binding = GoExecutionBinding {
            account: "go-primary".into(),
            profile_id: "00000000-0000-0000-0000-000000000005".into(),
            binding_revision: "00000000-0000-0000-0000-000000000006".into(),
            harness: "pi".into(),
            model: "opencode-go/deepseek-v4.1-flash".into(),
            pricing: GoPricing::Paid as i32,
        };
        assert_eq!(
            supervisor.recheck_go_binding(&binding).await,
            Err("unsupported_command"),
            "usage-only source must not reach the registry or open a key"
        );
        assert!(state.lock().unwrap().transmit_calls.is_empty());
    }

    fn named_switch_supervisor() -> (
        tempfile::TempDir,
        Supervisor,
        std::sync::Arc<std::sync::Mutex<StubState>>,
        canterlot_proto::worker::v1::GoExecutionBinding,
        canterlot_proto::worker::v1::GoExecutionBinding,
    ) {
        use canterlot_proto::worker::v1::{GoExecutionBinding, GoPricing};
        let (dir, mut supervisor, state) = test_supervisor();
        let data = dir.path().join("data");
        let exec = data.join("executions/exec");
        std::fs::create_dir_all(&exec).unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        for path in [&data, &data.join("executions"), &exec] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let profile = crate::go_profiles::GoProfiles::new(&data)
            .create(
                "go-primary",
                &["pi".to_owned()],
                true,
                true,
                b"synthetic-switch-key",
            )
            .unwrap();
        let start = GoExecutionBinding {
            account: profile.account,
            profile_id: profile.profile_id,
            binding_revision: profile.binding_revision,
            harness: "pi".into(),
            model: "opencode-go/deepseek-v4.1-flash".into(),
            pricing: GoPricing::Paid as i32,
        };
        let mut switched = start.clone();
        switched.model = "opencode-go/subq-savant-1.4-free".into();
        switched.pricing = GoPricing::Free as i32;
        supervisor.exec_dir = exec;
        supervisor.harness = "pi".into();
        supervisor.release = ReleaseGates::tests_with_go_execution();
        supervisor.named_only = true;
        supervisor.go_start_binding = Some(start.clone());
        supervisor.go_effective_binding = Some(start.clone());
        (dir, supervisor, state, start, switched)
    }

    fn named_input_command(
        supervisor: &Supervisor,
        binding: &canterlot_proto::worker::v1::GoExecutionBinding,
        attempt: u32,
        settings_model: Option<&str>,
        text: &str,
    ) -> Command {
        use canterlot_proto::worker::v1::{
            ContentBlock, DeliverInput, GoInput, SettingsOverride, TextBlock, command,
            content_block,
        };
        Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: attempt,
            execution_id: supervisor.spec.execution_id.to_string(),
            execution_generation: supervisor.spec.generation,
            kind: Some(command::Kind::GoInput(GoInput {
                binding: Some(binding.clone()),
                input: Some(DeliverInput {
                    input_id: Uuid::now_v7().to_string(),
                    conversation_id: supervisor.spec.conversation_id.to_string(),
                    content: vec![ContentBlock {
                        block: Some(content_block::Block::Text(TextBlock { text: text.into() })),
                    }],
                    settings: settings_model.map(|model| SettingsOverride {
                        model: model.into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            })),
        }
    }

    async fn deliver_named(
        supervisor: &mut Supervisor,
        binding: &canterlot_proto::worker::v1::GoExecutionBinding,
        command: Command,
    ) {
        supervisor
            .on_go_deliver(canterlot_proto::worker::ipc::GoDeliver {
                binding: Some(binding.clone()),
                deliver: Some(canterlot_proto::worker::ipc::Deliver {
                    command: Some(command),
                    files: Vec::new(),
                }),
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn supervisor_applies_accepted_switch_and_keeps_effective_for_next_input() {
        let (_dir, mut supervisor, state, start, switched) = named_switch_supervisor();
        let first = named_input_command(&supervisor, &switched, 1, Some(&switched.model), "switch");
        deliver_named(&mut supervisor, &switched, first.clone()).await;
        assert!(
            supervisor
                .inputs
                .contains_key(&(Uuid::parse_str(&first.command_id).unwrap(), 1))
        );
        assert_eq!(supervisor.go_effective_binding.as_ref(), Some(&start));
        supervisor.try_transmit().await.unwrap();
        assert_eq!(supervisor.go_effective_binding.as_ref(), Some(&switched));
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::InputAccepted(fact) if fact.command_id == first.command_id
        )));
        let first_id = Uuid::parse_str(&first.command_id).unwrap();
        supervisor
            .on_adapter_event(run_finished(first_id, crate::adapter::RunEnd::Completed))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::Phase {
                phase: crate::adapter::Phase::AwaitingInput,
                tool_name: None,
                summary: None,
            })
            .await
            .unwrap();
        // Следующий ввод идёт без смены и остаётся на действующей границе.
        let second = named_input_command(&supervisor, &switched, 2, None, "next");
        deliver_named(&mut supervisor, &switched, second.clone()).await;
        supervisor.try_transmit().await.unwrap();
        assert_eq!(supervisor.go_effective_binding.as_ref(), Some(&switched));
        assert_eq!(state.lock().unwrap().transmit_calls.len(), 2);
    }

    #[tokio::test]
    async fn supervisor_rejected_switch_leaves_effective_intact() {
        let (_dir, mut supervisor, state, start, switched) = named_switch_supervisor();
        state.lock().unwrap().reject_reason = Some("go_profile_model_switch_unsupported".into());
        let failed = named_input_command(
            &supervisor,
            &switched,
            1,
            Some(&switched.model),
            "rejected switch",
        );
        deliver_named(&mut supervisor, &switched, failed.clone()).await;
        supervisor.try_transmit().await.unwrap();
        assert_eq!(supervisor.go_effective_binding.as_ref(), Some(&start));
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::InputRejected(fact) if fact.command_id == failed.command_id
        )));
        assert!(!bodies.iter().any(|body| matches!(
            body,
            Body::InputAccepted(fact) if fact.command_id == failed.command_id
        )));
        // После отказа прежняя модель остаётся действующей и принимает ввод.
        state.lock().unwrap().reject_reason = None;
        let next = named_input_command(&supervisor, &start, 2, None, "old model");
        deliver_named(&mut supervisor, &start, next.clone()).await;
        supervisor.try_transmit().await.unwrap();
        assert_eq!(supervisor.go_effective_binding.as_ref(), Some(&start));
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::InputAccepted(fact) if fact.command_id == next.command_id
        )));
    }

    #[tokio::test]
    async fn supervisor_undetermined_switch_blocks_until_late_proof_and_updates_effective() {
        let (_dir, mut supervisor, state, start, switched) = named_switch_supervisor();
        state.lock().unwrap().transmit_undetermined = true;
        let switch = named_input_command(
            &supervisor,
            &switched,
            1,
            Some(&switched.model),
            "uncertain switch",
        );
        deliver_named(&mut supervisor, &switched, switch.clone()).await;
        supervisor.try_transmit().await.unwrap();
        assert_eq!(supervisor.go_effective_binding.as_ref(), Some(&start));
        assert!(supervisor.go_switch_blocked);
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::AcceptanceUnconfirmed(fact) if fact.command_id == switch.command_id
        )));
        // Новый ввод не передаётся, пока исход смены не подтверждён.
        state.lock().unwrap().transmit_undetermined = false;
        let next = named_input_command(
            &supervisor,
            &switched,
            2,
            Some(&switched.model),
            "after switch",
        );
        deliver_named(&mut supervisor, &switched, next.clone()).await;
        supervisor.try_transmit().await.unwrap();
        assert_eq!(state.lock().unwrap().transmit_calls.len(), 1);
        // Позднее доказательство обновляет действующую границу без повтора.
        supervisor
            .on_adapter_event(AdapterEvent::InputAccepted {
                command_id: Uuid::parse_str(&switch.command_id).unwrap(),
            })
            .await
            .unwrap();
        assert_eq!(supervisor.go_effective_binding.as_ref(), Some(&switched));
        assert!(!supervisor.go_switch_blocked);
        supervisor
            .on_adapter_event(run_finished(
                Uuid::parse_str(&switch.command_id).unwrap(),
                crate::adapter::RunEnd::Completed,
            ))
            .await
            .unwrap();
        supervisor
            .on_adapter_event(AdapterEvent::Phase {
                phase: crate::adapter::Phase::AwaitingInput,
                tool_name: None,
                summary: None,
            })
            .await
            .unwrap();
        supervisor.try_transmit().await.unwrap();
        assert_eq!(state.lock().unwrap().transmit_calls.len(), 2);
        let bodies = shipped_bodies(&mut supervisor);
        assert!(bodies.iter().any(|body| matches!(
            body,
            Body::InputAccepted(fact) if fact.command_id == next.command_id
        )));
    }

    #[tokio::test]
    async fn supervisor_refuses_incompatible_retarget_and_cancelled_switch_keeps_effective() {
        let (_dir, mut supervisor, state, start, switched) = named_switch_supervisor();
        // Смена модели без совпадающей настройки модели отклоняется до очереди.
        let bad = named_input_command(&supervisor, &switched, 1, None, "missing settings");
        deliver_named(&mut supervisor, &switched, bad).await;
        assert!(supervisor.inputs.is_empty());
        // Вливание с другой моделью — перенацеливание, а не вливание.
        let steer = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: supervisor.spec.execution_id.to_string(),
            execution_generation: supervisor.spec.generation,
            kind: Some(canterlot_proto::worker::v1::command::Kind::GoSteer(
                canterlot_proto::worker::v1::GoSteer {
                    binding: Some(switched.clone()),
                    steer: Some(canterlot_proto::worker::v1::SteerInput {
                        input_id: Uuid::now_v7().to_string(),
                        conversation_id: supervisor.spec.conversation_id.to_string(),
                        content: Vec::new(),
                        settings: None,
                        expected_running_command_id: Uuid::now_v7().to_string(),
                    }),
                },
            )),
        };
        deliver_named(&mut supervisor, &switched, steer).await;
        assert!(supervisor.inputs.is_empty());
        // Отменённая до передачи смена не меняет действующую границу.
        let cancelled = named_input_command(
            &supervisor,
            &switched,
            2,
            Some(&switched.model),
            "cancelled switch",
        );
        let key = (Uuid::parse_str(&cancelled.command_id).unwrap(), 2);
        deliver_named(&mut supervisor, &switched, cancelled).await;
        supervisor.on_cancel(&key.0.to_string(), key.1).unwrap();
        supervisor.try_transmit().await.unwrap();
        assert_eq!(supervisor.go_effective_binding.as_ref(), Some(&start));
        assert!(state.lock().unwrap().transmit_calls.is_empty());
        assert!(matches!(
            supervisor.inputs[&key].state,
            InputState::Cancelled
        ));
    }

    #[test]
    fn go_steer_effective_identity_rejects_old_model_after_switch() {
        use canterlot_proto::worker::v1::{GoExecutionBinding, GoPricing};
        let paid = GoExecutionBinding {
            account: "go-primary".into(),
            profile_id: "00000000-0000-0000-0000-000000000005".into(),
            binding_revision: "00000000-0000-0000-0000-000000000006".into(),
            harness: "pi".into(),
            model: "opencode-go/deepseek-v4.1-flash".into(),
            pricing: GoPricing::Paid as i32,
        };
        let mut free = paid.clone();
        free.model = "opencode-go/subq-savant-1.4-free".into();
        free.pricing = GoPricing::Free as i32;
        assert!(crate::go_execution::valid_go_steer_effective(
            &free, &free, None, false
        ));
        assert!(!crate::go_execution::valid_go_steer_effective(
            &free, &paid, None, false
        ));
        assert!(!crate::go_execution::valid_go_steer_effective(
            &free,
            &free,
            Some("opencode-go/deepseek-v4.1-flash"),
            false
        ));
        assert!(!crate::go_execution::valid_go_steer_effective(
            &free, &free, None, true
        ));
    }

    #[test]
    fn native_ipc_capability_is_independent_of_named_execution() {
        for release in [ReleaseGates::RELEASE, ReleaseGates::default()] {
            let caps = attached_ipc_capabilities(release);
            assert!(caps.iter().any(|cap| cap == IPC_CAP_GO_NATIVE_EXECUTION_V1));
            assert!(caps.iter().any(|cap| cap == IPC_CAP_GO_EXECUTION_V1));
        }
        for release in [
            ReleaseGates::tests_without_go_native_execution(),
            ReleaseGates::tests_with_go_off(),
            ReleaseGates::tests_with_go_execution(),
            ReleaseGates::tests_with_go_declarations(),
            ReleaseGates::tests_with_go_usage_poll(),
        ] {
            assert!(
                !attached_ipc_capabilities(release)
                    .iter()
                    .any(|capability| capability == IPC_CAP_GO_NATIVE_EXECUTION_V1)
            );
        }
        let native = attached_ipc_capabilities(ReleaseGates::tests_with_go_native_execution());
        assert!(
            native
                .iter()
                .any(|capability| capability == IPC_CAP_GO_NATIVE_EXECUTION_V1)
        );
        assert!(
            !native
                .iter()
                .any(|capability| capability == IPC_CAP_GO_EXECUTION_V1)
        );
    }

    #[tokio::test]
    async fn supervisor_native_attached_offer_follows_the_current_release_gate() {
        use canterlot_proto::worker::ipc;
        let (_dir, mut supervisor, _state) = test_supervisor();
        let (tx, mut rx) = mpsc::channel(16);
        supervisor.conns.insert(
            0,
            Conn {
                tx,
                attached: false,
            },
        );
        // Меняем рубильник между подключениями: прежнее объявление не запоминается.
        supervisor.release = ReleaseGates::tests_with_go_native_execution();
        supervisor
            .on_control(Control::Message(
                0,
                ControlToSupervisor {
                    msg: Some(down::Msg::Attach(ipc::Attach {
                        go_native_input_reconcile_v1: None,
                        protocol_version: canterlot_proto::limits::IPC_PROTOCOL_VERSION,
                        secret: Vec::new(),
                        execution_id: supervisor.spec.execution_id.to_string(),
                        generation: supervisor.spec.generation,
                    })),
                },
            ))
            .await
            .unwrap();
        let Some(up::Msg::Attached(attached)) = rx.recv().await.unwrap().msg else {
            panic!("expected attached");
        };
        assert!(
            attached
                .ipc_capabilities
                .iter()
                .any(|capability| capability == IPC_CAP_GO_NATIVE_EXECUTION_V1)
        );
        supervisor.on_control(Control::Closed(0)).await.unwrap();
        supervisor.release = ReleaseGates::tests_without_go_native_execution();
        let (tx, mut rx) = mpsc::channel(16);
        supervisor.conns.insert(
            1,
            Conn {
                tx,
                attached: false,
            },
        );
        supervisor
            .on_control(Control::Message(
                1,
                ControlToSupervisor {
                    msg: Some(down::Msg::Attach(ipc::Attach {
                        go_native_input_reconcile_v1: None,
                        protocol_version: canterlot_proto::limits::IPC_PROTOCOL_VERSION,
                        secret: Vec::new(),
                        execution_id: supervisor.spec.execution_id.to_string(),
                        generation: supervisor.spec.generation,
                    })),
                },
            ))
            .await
            .unwrap();
        let Some(up::Msg::Attached(attached)) = rx.recv().await.unwrap().msg else {
            panic!("expected attached");
        };
        assert!(
            !attached
                .ipc_capabilities
                .iter()
                .any(|capability| capability == IPC_CAP_GO_NATIVE_EXECUTION_V1)
        );
    }

    #[path = "native_go_tests.rs"]
    mod native_go_tests;

    #[tokio::test]
    async fn g2_330_native_start_attempt_prevents_ordinary_compaction() {
        for native_start in [false, true] {
            let (_dir, mut supervisor, state) = test_supervisor();
            supervisor.release = ReleaseGates::tests_with_go_native_execution();
            let (tx, _rx) = mpsc::channel(16);
            supervisor.conns.insert(0, Conn { tx, attached: true });
            supervisor.attached = Some(0);
            let next = supervisor.sj.next_seq();
            if native_start {
                supervisor
                    .on_control(Control::Message(
                        0,
                        ControlToSupervisor {
                            msg: Some(down::Msg::GoNativeStart(Default::default())),
                        },
                    ))
                    .await
                    .unwrap();
                assert_eq!(supervisor.sj.next_seq(), next);
                assert!(!supervisor.start_attempted);
            }
            supervisor
                .on_control(Control::Message(
                    0,
                    ControlToSupervisor {
                        msg: Some(down::Msg::Compact(
                            canterlot_proto::worker::ipc::CompactRequest {
                                command_id: Uuid::now_v7().to_string(),
                                dispatch_attempt: 1,
                            },
                        )),
                    },
                ))
                .await
                .unwrap();
            assert_eq!(
                state.lock().unwrap().compact_calls,
                usize::from(!native_start)
            );
        }
    }

    #[tokio::test]
    async fn native_go_ipc_arms_are_refused_without_effects_or_positive_ack() {
        use canterlot_proto::worker::ipc::{self, control_to_supervisor::Msg as Down};
        use canterlot_proto::worker::v1::{
            Command, CompactSession, GoNativeCompact, GoNativeExecutionBinding, GoNativeInput,
            GoNativeStart, GoPricing, StartExecution, command,
        };
        let (_dir, mut supervisor, state) = test_supervisor();
        supervisor.release = ReleaseGates::tests_with_go_native_execution();
        let (tx, mut rx) = mpsc::channel(16);
        supervisor.conns.insert(0, Conn { tx, attached: true });
        supervisor.attached = Some(0);
        let next = supervisor.sj.next_seq();
        let id = |slot: u8| format!("00000000-0000-0000-0000-{slot:012x}");
        let binding = GoNativeExecutionBinding {
            profile_name: "open-launch".into(),
            harness: "opencode".into(),
            native_profile_id: id(0x20),
            native_revision: id(0x21),
            usage_source: "reader-open".into(),
            source_profile_id: id(0x22),
            source_binding_revision: id(0x23),
            account_revision: 0x24,
            pair_generation: 0x25,
            approval_request_id: id(0x26),
            restore_generation: id(0x10),
            target_machine_id: id(0x11),
            model: "opencode-go/mock-paid".into(),
            pricing: GoPricing::Paid as i32,
        };
        let command = |kind: command::Kind| Command {
            command_id: id(0x01),
            dispatch_attempt: 3,
            execution_id: supervisor.spec.execution_id.to_string(),
            execution_generation: supervisor.spec.generation,
            kind: Some(kind),
        };
        let start_command = command(command::Kind::GoNativeStart(GoNativeStart {
            binding: Some(binding.clone()),
            start: Some(StartExecution {
                conversation_id: supervisor.spec.conversation_id.to_string(),
                harness: "opencode".into(),
                model: binding.model.clone(),
                ..Default::default()
            }),
        }));
        let input_command = command(command::Kind::GoNativeInput(GoNativeInput {
            binding: Some(binding.clone()),
            input: Some(canterlot_proto::worker::v1::DeliverInput {
                conversation_id: supervisor.spec.conversation_id.to_string(),
                ..Default::default()
            }),
        }));
        let compact_command = Command {
            command_id: id(0x09),
            dispatch_attempt: 3,
            execution_id: supervisor.spec.execution_id.to_string(),
            execution_generation: supervisor.spec.generation,
            kind: Some(command::Kind::GoNativeCompact(GoNativeCompact {
                binding: Some(binding.clone()),
                compact: Some(CompactSession {}),
            })),
        };
        for message in [
            Down::GoNativeStart(ipc::GoNativeStart {
                binding: Some(binding.clone()),
                start: Some(ipc::StartCli::default()),
                command: Some(start_command),
            }),
            Down::GoNativeDeliver(ipc::GoNativeDeliver {
                binding: Some(binding.clone()),
                deliver: Some(ipc::Deliver {
                    command: Some(input_command),
                    files: Vec::new(),
                }),
            }),
            Down::GoNativeCompact(ipc::GoNativeCompact {
                binding: Some(binding),
                compact: Some(ipc::CompactRequest {
                    command_id: id(0x09),
                    dispatch_attempt: 3,
                }),
                command: Some(compact_command),
            }),
        ] {
            supervisor
                .on_control(Control::Message(
                    0,
                    ControlToSupervisor { msg: Some(message) },
                ))
                .await
                .unwrap();
        }
        assert_eq!(supervisor.sj.next_seq(), next, "no journal records");
        assert!(supervisor.inputs.is_empty(), "no queued input");
        assert!(!supervisor.start_attempted, "no CLI start");
        assert_eq!(state.lock().unwrap().compact_calls, 0);
        assert!(state.lock().unwrap().transmit_calls.is_empty());
        let Some(up::Msg::DeliverAck(ack)) = rx.recv().await.unwrap().msg else {
            panic!("expected negative deliver acknowledgment");
        };
        assert_eq!(ack.command_id, id(0x01));
        assert_eq!(ack.result, "invalid");
        assert!(rx.try_recv().is_err(), "no other ack");
    }
}
