//! Адаптер Pi: RPC-процесс через загрузчик canterlot, перевод ленты, ввод с живым
//! доказательством, прерывание и продолжение по файлу сессии.
//!
//! Гейт разрешений — расширение Pi, загружаемое последним: в `ask` он спрашивает
//! владельца, в `read_only` закрывает несвободные вызовы. Адаптер сопоставляет
//! уведомления гейта с карточками, ведёт подтверждения и гасит их при прерывании.

pub mod agentdir;
pub mod assets;
pub mod catalog;
pub mod context;
pub mod events;
pub mod failure;
pub mod gate;
pub mod go_catalog;
pub mod go_profile;
pub mod input;
pub mod install;
pub mod mcp;
mod native_go;
pub mod process;
#[cfg(feature = "synthetic-adapter")]
pub mod replay;
pub mod rpc;
pub mod sessions;
pub mod settled;
pub mod usage;
pub mod version;

pub use assets::{PiAssets, launch_command, write_assets, write_usage_extension};
pub use catalog::{PiCatalog, PiModel, PiProbeError};
pub use install::{PiInstall, PiInstallError, owner_agent_dir, resolve};

use self::{
    events::{
        CompactionIdentity, RunMode, Translator, compaction_end_fact, compaction_result_identity,
    },
    gate::{AckOutcome, ConfirmAction, ForeignMethod, Gate, NoticeAction, UiFrame},
    process::{ExecLayout, PiProcess, PiStartError},
    sessions::{
        ResumeError,
        capture::{
            FreshProcessProof, FreshSpawnFacts, PinnedSessionExpectation, PreTurnCursor,
            capture_pre_turn_cursor, confirm_settled_file, verify_settled_after_turn,
        },
        check_resume,
        checkpoint::{UserInputFingerprint, user_input_fingerprint},
        session_id_from_path,
    },
    settled::{SETTLED_STATUS_KEY, SettledBinding, SettledSourceEvidence, Witness, WitnessKind},
};
use crate::adapter::canterlot_mcp::{Broker, BrokerEvent, ToolSet};
use crate::adapter::{
    Adapter, AdapterError, AdapterEvent, AgentCallResult, BlockKind, Capabilities, CloseMode,
    CompactOutcome, DecisionOutcome, DecisionProof, InterruptOutcome, ModelUsage, Phase, Proof,
    RunEnd, SessionCatalogHandle, SettingsChange, StartSpec, Started, SteerOutcome, Support,
    Transmission, TransmitOutcome,
};
use crate::attachments::NativeAttachments;
use crate::config::PiConfig;
use crate::containment::Containment;
use canterlot_proto::requests::{AnswerValue, DecisionPayload, PermissionBehavior};
use canterlot_proto::worker::v1::{RequestSessionCatalog, SessionCatalogStatus};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    ffi::OsString,
    fs, io,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

const READY_WAIT: Duration = Duration::from_secs(20);
const STOP_GRACE: Duration = Duration::from_secs(5);
/// Срок подключения relay к сокету исполнения: заметно меньше бюджета старта 90 с.
const MCP_READY_WAIT: Duration = Duration::from_secs(30);
/// Запас бюджета старта: отказ должен прийти раньше, чем сопровождение отменит запуск.
const START_MARGIN: Duration = Duration::from_secs(5);
const CONTROL_FILE: &str = "pi-control.json";
/// Статус экземпляра рантайма расширения: замена сессии сохраняет nonce и
/// поколение политики, поэтому старые карточки закрываются только по нему.
const RUNTIME_STATUS_KEY: &str = "canterlot-runtime";
/// Сколько ждать подтверждение владельца после ответа на диалог Pi.
const DECISION_WAIT: Duration = Duration::from_secs(10);
/// Сколько ждать, пока Pi пришлёт кадр подтверждения для уже открытой карточки.
const CONFIRM_WAIT: Duration = Duration::from_secs(5);

/// Единственный просроченный `prompt` этого процесса, чей запоздалый ответ
/// ещё может доказать приём: ровно один, только пока жив исходный ход.
/// Вторая попытка той же команды в этом процессе не появляется: приёмник
/// супервизора ведёт передачи по одному `command_id`, а новый `begin_run`
/// здесь отравляет прежнее удержание, а не делит его.
#[derive(Clone)]
struct LatePrompt {
    proof_id: String,
    command_id: Uuid,
    attempt: u32,
    /// Явная ошибка той же команды за время исходного ожидания, которую срок
    /// унёс из канала: `handled` с ней закрывается отказом, как при ответе в
    /// срок. После удержания ошибки той же команды считает сам канал.
    command_failed: bool,
}

/// Ожидающее ручное сжатие. Команда уходит неблокирующим запросом с уникальным
/// id; `Compacted` выходит только по точному ответу на него и после настоящего
/// `compaction_end` (в том числе пути без старта). События сжатия не несут RPC id,
/// поэтому ручной эпизод, замеченный при открытой команде, считается её итогом.
#[derive(Clone, Copy)]
struct ManualCompactionEnd {
    ok: bool,
    /// Идентичность положительного результата для сверки с ответом RPC.
    identity: Option<CompactionIdentity>,
}

struct ManualCompaction {
    rpc_id: String,
    /// Видел ли адаптер ручной старт текущего эпизода команды.
    started: bool,
    /// Открыл ли этот старт эпизод ленты (а не пришёл поверх автоэпизода).
    owns_episode: bool,
    /// Последний ручной итог после последнего старта; новый старт его сбрасывает.
    ended: Option<ManualCompactionEnd>,
}

/// Переведённый конец хода, ждущий ответа `get_session_stats`. Живёт в адаптере,
/// а не в будущем `next_event`: отмена будущего не должна терять конец хода.
struct Finishing {
    input_command_id: Uuid,
    usage: Vec<ModelUsage>,
    end: RunEnd,
    /// Категория финальной ошибки: у успешного хода нет.
    error_category: Option<&'static str>,
    /// id запроса статистики: ответ приходит обычным кадром и сверяется с ним.
    stats_id: String,
    deadline: Instant,
    /// Числа контекста, уже пришедшие кадром: конец хода ждёт только
    /// доказательства свидетеля, а не повторного ответа статистики.
    stats_result: Option<(u64, u64)>,
    /// Ожидающее доказательство устоявшейся границы, если ход был кандидатом.
    settled: Option<FinishingSettled>,
    /// Доказательство закрыто (собрано либо отклонено): `RunFinished` можно
    /// отдать, как только придёт статистика или истечёт срок.
    settled_closed: bool,
    /// Канал исхода фоновой сверки с файлом: заполняется ровно один раз.
    settled_verify_rx: Option<SettledVerifyRx>,
    /// Задача фоновой сверки; гасится отменой при любом закрытии окна.
    settled_verify_task: Option<tokio::task::JoinHandle<()>>,
    /// Собранное доказательство, ещё не опубликованное: отдаётся владельцу
    /// только в момент фактического `RunFinished`, не раньше.
    settled_ready: Option<SettledSourceEvidence>,
}

type SettledVerifyRx =
    Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<Option<SettledSourceEvidence>>>>;
type SettledFailRx = Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<()>>>;

/// Кандидат доказательства в окне конца хода: устоявшийся свидетель уже
/// принят, осталось два подтверждения по приватному каналу и сверка с файлом.
/// Задача подтверждения владеется здесь и гасится при любом закрытии окна.
struct FinishingSettled {
    pending: SettledPending,
    witness: Witness,
    req: String,
    confirms_seen: u8,
    last_confirm: Option<Witness>,
    task: Option<tokio::task::JoinHandle<()>>,
    fail_rx: Option<SettledFailRx>,
}

/// Кандидат доказательства на время хода: курсор перед передачей, привязка
/// запуска и команды, отпечаток переданного текста. Любое встречное событие
/// вне обычного текстового хода помечает кандидата испорченным.
struct SettledPending {
    binding: SettledBinding,
    cursor: PreTurnCursor,
    fingerprint: UserInputFingerprint,
    command_id: Uuid,
    attempt: u32,
    spoiled: bool,
    agent_starts: u32,
    settled_witness: Option<Witness>,
}

/// Состояние свидетеля одного процесса: nonce и сокет запуска, эпоха
/// процесса, стартовая привязка и монотонный номер кадров свидетеля.
struct SettledRuntime {
    nonce: String,
    socket: PathBuf,
    /// Собственный каталог сокета (0700): удаляется только целиком и только
    /// если создан этим запуском.
    socket_dir: PathBuf,
    socket_dir_owned: bool,
    /// Доверенный корень сессий из данных запуска адаптера, а не из ответа Pi.
    creator_root: PathBuf,
    execution_id: Uuid,
    generation: u64,
    process_epoch: Uuid,
    pid: u32,
    start_ticks: u64,
    version: (u32, u32, u32),
    cwd: String,
    fresh_spawn: bool,
    start_witness: Option<Witness>,
    last_seq: u64,
    confirm_seq: u64,
    poisoned: bool,
}

pub struct PiAdapter {
    cfg: PiConfig,
    exec_dir: PathBuf,
    deadline: Duration,
    ready_wait: Duration,
    stop_grace: Duration,
    /// Каталог данных воркера для долговечного корня сессий; по умолчанию выводится из `exec_dir`.
    data_dir: Option<PathBuf>,
    /// Замены окружения для тестов: временный HOME и XDG.
    env_overrides: Vec<(OsString, OsString)>,
    start_attempted: bool,
    proc: Option<PiProcess>,
    /// Проекция именованной версии на tmpfs: живёт с процессом и убирается при закрытии.
    go_projection: Option<go_profile::GoProfileProjection>,
    assets: Option<PiAssets>,
    translator: Option<Translator>,
    events: VecDeque<AdapterEvent>,
    spec: Option<StartSpec>,
    /// Явная привязка именованного профиля Go; без неё путь адаптера прежний.
    go_profile: Option<go_profile::GoProfileBinding>,
    /// Нативный подготовленный профиль Go: отдельный режим без проекции и ключа опроса.
    native_go: Option<native_go::NativeGoMode>,
    /// Ревизия согласия, с которой текущий процесс действительно получил инструкцию.
    inline_installed: u64,
    mode: RunMode,
    model: String,
    effort: String,
    running: bool,
    exited: bool,
    /// Свободные вызовы режима: список пишет воркер, политику держит он, не гейт.
    free_tools: Vec<Value>,
    /// Каталоги, чтение из которых свободный вызов не делает свободным.
    protected_paths: Vec<PathBuf>,
    /// Поколение политики: растёт на каждой перезаписи контрольного файла.
    control_generation: u64,
    gate: Gate,
    /// Кадры, прочитанные до готовности и ждущие переводчика.
    pending_frames: VecDeque<Value>,
    /// Чужой диалог, погашенный во время ожидания RPC; нужна одна диагностика.
    foreign_seen: Arc<AtomicBool>,
    /// Идёт прерывание: новые подтверждения гейта тоже гасятся отменой.
    aborting: Arc<AtomicBool>,
    /// Дополнительные аргументы загрузчика: живые тесты подключают расширения через `-e`.
    extra_args: Vec<OsString>,
    /// Единственная ожидающая ручная команда сжатия: её ответ и эпизод.
    manual_compact: Option<ManualCompaction>,
    /// Счётчик уникальных id запросов сжатия в этом процессе.
    compact_seq: u64,
    /// Открытый эпизод сжатия и его источник: ручной или авто. Первый старт
    /// владеет эпизодом, как и в ленте сопровождения.
    open_compaction: Option<bool>,
    /// `compaction_start` получен, `compaction_end` ещё нет: вливать некуда.
    compacting: bool,
    /// Ошибка записи в stdin уже отдана как терминальная диагностика.
    transport_failed: bool,
    /// Текущая модель принимает картинки; `None` — Pi не назвал вход модели.
    model_images: Option<bool>,
    /// Именованная смена модели/усилия не доказана или не восстановлена:
    /// процесс больше не получает ввод, пока не подтверждён его выход.
    go_switch_unusable: bool,
    /// Брокер MCP этого исполнения: сокет, секрет и вызовы инструментов canterlot.
    broker: Option<Broker>,
    /// Чем запускать relay; по умолчанию — текущий бинарник воркера.
    relay_executable: Option<PathBuf>,
    /// `[execution].delegate_mcp_servers`: серверы владельца, разрешённые делегату.
    delegate_mcp: Vec<String>,
    /// Срок ожидания подключения relay; в тестах короче, чтобы не ждать 90 с.
    mcp_wait: Duration,
    /// Изолированное исполнение: гейт закрывает чужие MCP namespace.
    isolated: bool,
    /// Разрешённые MCP namespace этого исполнения.
    mcp_allowed: Vec<String>,
    /// Серверы отчёта этого исполнения с однозначным namespace: только их имена
    /// можно показывать по наблюдению расширения.
    mcp_known: Vec<mcp::KnownServer>,
    /// Экземпляр рантайма, к которому привязано наблюдение. После привязки
    /// кадры без runtime или от прежнего экземпляра отбрасываются.
    mcp_runtime: Option<String>,
    /// Последний отправленный снимок наблюдаемых MCP: одинаковый повтор не шлётся.
    mcp_published: Option<Vec<canterlot_proto::worker::v1::McpServerStatus>>,
    /// Что гейт увидел в `pi.getAllTools()`: доказательство готовности canterlot.
    mcp_namespaces: Option<Vec<String>>,
    /// Номер последнего принятого экземпляра расширения в этом процессе.
    runtime_seq: u64,
    /// Вызовы `canterlot_limits`, чей ответ ждёт замена местным снимком.
    limits_calls: HashMap<Uuid, String>,
    /// Конец хода ждёт статистику контекста; переживает отмену `next_event`.
    finishing: Option<Finishing>,
    /// Номер запроса статистики: ответ сверяется по id, как и через `request`.
    stats_seq: u64,
    /// Единственный фоновый замер. Его ответ не завершает ход и не задерживает ввод.
    context_request: Option<String>,
    /// Статус вышедшего процесса: ждём один раз и не теряем при отмене ожидания.
    exit_status: Option<Option<std::process::ExitStatus>>,
    /// Просроченный `prompt` в ожидании запоздалого доказательства приёма.
    late_prompt: Option<LatePrompt>,
    /// Частный opt-in доказательства устоявшейся границы: в обычном запуске
    /// выключен, и адаптер не делает ни одной дополнительной операции.
    settled_opt_in: bool,
    /// Состояние свидетеля живого процесса; живёт только в его пределах.
    settled_runtime: Option<SettledRuntime>,
    /// Кандидат текущего хода, если передача была обычным принятым текстом.
    settled_pending: Option<SettledPending>,
    /// Собранные доказательства по командам: отдаются ровно один раз методом
    /// `take_settled_source_evidence` и сбрасываются перед новым вводом.
    settled_evidence: HashMap<Uuid, SettledSourceEvidence>,
    /// В этом процессе уже отправлялся ввод: свежий первый ход этим закрыт.
    settled_inputs_sent: bool,
    /// Только для юнит-тестов: синтетическая идентичность процесса вместо
    /// живого (в продукции поля нет, и проверка всегда идёт по живому процессу).
    #[cfg(test)]
    settled_synthetic_identity: bool,
    /// Живой каталог проекта: один запрос `get_commands` в действующем
    /// процессе, только просмотр. Состояние — только в памяти адаптера.
    live_catalog: catalog::live::LiveCatalog,
    /// Срок одного запроса каталога; в тестах короче боевого.
    catalog_timeout: Duration,
}

impl PiAdapter {
    pub fn new(cfg: PiConfig, exec_dir: PathBuf, deadline: Duration) -> Self {
        Self {
            cfg,
            exec_dir,
            deadline,
            ready_wait: READY_WAIT,
            stop_grace: STOP_GRACE,
            data_dir: None,
            env_overrides: Vec::new(),
            start_attempted: false,
            proc: None,
            go_projection: None,
            assets: None,
            translator: None,
            events: VecDeque::new(),
            spec: None,
            go_profile: None,
            native_go: None,
            inline_installed: 0,
            mode: RunMode::Owner,
            model: String::new(),
            effort: String::new(),
            running: false,
            exited: false,
            free_tools: Vec::new(),
            protected_paths: Vec::new(),
            control_generation: 0,
            gate: Gate::new("", RunMode::Owner, 0),
            pending_frames: VecDeque::new(),
            foreign_seen: Arc::new(AtomicBool::new(false)),
            aborting: Arc::new(AtomicBool::new(false)),
            extra_args: Vec::new(),
            manual_compact: None,
            compact_seq: 0,
            open_compaction: None,
            compacting: false,
            transport_failed: false,
            model_images: None,
            go_switch_unusable: false,
            broker: None,
            relay_executable: None,
            delegate_mcp: Vec::new(),
            mcp_wait: MCP_READY_WAIT,
            isolated: false,
            mcp_allowed: Vec::new(),
            mcp_known: Vec::new(),
            mcp_runtime: None,
            mcp_published: None,
            mcp_namespaces: None,
            runtime_seq: 0,
            limits_calls: HashMap::new(),
            finishing: None,
            stats_seq: 0,
            context_request: None,
            exit_status: None,
            late_prompt: None,
            settled_opt_in: false,
            settled_runtime: None,
            settled_pending: None,
            settled_evidence: HashMap::new(),
            settled_inputs_sent: false,
            #[cfg(test)]
            settled_synthetic_identity: false,
            live_catalog: catalog::live::LiveCatalog::new(),
            catalog_timeout: Duration::from_secs(10),
        }
    }

    /// Срок запроса живого каталога для тестов.
    pub fn with_catalog_timeout(mut self, timeout: Duration) -> Self {
        self.catalog_timeout = timeout;
        self
    }

    /// Включить частное доказательство устоявшейся границы для следующих
    /// запусков: точная версия 1.10.0, только гейты canterlot, свидетель в
    /// гейте и подтверждение по приватному сокету. Обычный запуск не меняется.
    /// В обычной сборке этого включения не существует: только тесты и
    /// синтетический профиль (`synthetic-adapter`), как у прочих отладочных
    /// включений адаптеров.
    #[cfg(any(test, feature = "synthetic-adapter"))]
    pub fn with_settled_source(mut self) -> Self {
        self.settled_opt_in = true;
        self
    }

    /// Забрать собранное доказательство ровно один раз: повторный вызов и
    /// вызов для чужой команды возвращают `None`. Живой процесс обязан быть
    /// всё ещё тем же, что назван в доказательстве, и в момент забора:
    /// недействительное доказательство сбрасывается, а не отдаётся.
    /// Потребитель — будущая публикация манифеста вне адаптера; до неё метод
    /// живёт для тестов.
    #[allow(dead_code)]
    pub(crate) fn take_settled_source_evidence(
        &mut self,
        command_id: Uuid,
    ) -> Option<SettledSourceEvidence> {
        let valid = self
            .settled_evidence
            .get(&command_id)
            .is_some_and(|evidence| self.settled_matches_runtime(evidence));
        let taken = self.settled_evidence.remove(&command_id);
        if valid { taken } else { None }
    }

    /// Закрыть ожидание доказательства в окне конца хода: задачи отменены,
    /// готовое доказательство сброшено, канал исхода забыт.
    fn abandon_settled_finishing(&mut self) {
        if let Some(finishing) = self.finishing.as_mut() {
            if let Some(active) = finishing.settled.take()
                && let Some(task) = active.task
            {
                task.abort();
            }
            finishing.settled_verify_rx = None;
            if let Some(task) = finishing.settled_verify_task.take() {
                task.abort();
            }
            finishing.settled_ready = None;
            finishing.settled_closed = true;
        }
    }

    fn clear_settled_candidate(&mut self) {
        self.settled_pending = None;
        self.settled_evidence.clear();
        self.abandon_settled_finishing();
    }

    fn clear_settled_runtime(&mut self) {
        if let Some(runtime) = self.settled_runtime.take()
            && runtime.socket_dir_owned
        {
            // Только собственный каталог этого запуска: имя со случайным
            // суффиксом, создан каталог адаптером с 0700, чужие не трогаем.
            let _ = fs::remove_file(runtime.socket_dir.join("csettled.sock"));
            let _ = fs::remove_dir(&runtime.socket_dir);
        }
        self.settled_inputs_sent = false;
        self.clear_settled_candidate();
    }

    /// Событие вне обычного хода портит кандидата и закрывает ожидание в
    /// конце хода: доказательство не собирается, ход завершается как обычно.
    fn spoil_settled(&mut self) {
        if let Some(pending) = self.settled_pending.as_mut() {
            pending.spoiled = true;
        }
        self.abandon_settled_finishing();
        if let Some(finishing) = self.finishing.as_ref() {
            let command_id = finishing.input_command_id;
            self.settled_evidence.remove(&command_id);
        }
    }

    /// Вход модели из её описания Pi: `input: ["text","image"]`.
    fn images_of_model(model: &Value) -> Option<bool> {
        model
            .get("input")
            .and_then(Value::as_array)
            .map(|inputs| inputs.iter().any(|input| input.as_str() == Some("image")))
    }

    fn attach_images(&self) -> bool {
        self.model_images.unwrap_or(true)
    }

    pub fn with_ready_wait(mut self, wait: Duration) -> Self {
        self.ready_wait = wait;
        self
    }

    /// Срок ожидания relay; тест укорачивает его, чтобы отказ не ждал 90 с.
    pub fn with_mcp_wait(mut self, wait: Duration) -> Self {
        self.mcp_wait = wait;
        self
    }

    pub fn with_delegate_mcp_servers(mut self, names: &[String]) -> Self {
        self.delegate_mcp = crate::adapter::delegate_mcp_names(names);
        self
    }

    /// Явное включение именованного профиля Go; `StartSpec.profile` его не выбирает.
    pub fn with_go_profile(mut self, binding: go_profile::GoProfileBinding) -> Self {
        self.go_profile = Some(binding);
        self
    }

    /// Явное включение нативного подготовленного профиля Go. Точка входа
    /// будущего сопровождения: в этом срезе вызовов в рантайме нет.
    #[allow(dead_code)]
    pub(crate) fn with_native_go_profile(
        mut self,
        config: Arc<crate::config::WorkerConfig>,
        binding: canterlot_proto::worker::v1::GoNativeExecutionBinding,
    ) -> Self {
        self.native_go = Some(native_go::NativeGoMode::new(config, binding));
        self
    }

    /// Тестовый шов: синтетическое родительское окружение подаётся до
    /// настоящей фильтрации окружения нативного дочернего процесса.
    #[cfg(feature = "test-seams")]
    pub fn with_native_go_profile_for_test(
        self,
        config: Arc<crate::config::WorkerConfig>,
        binding: canterlot_proto::worker::v1::GoNativeExecutionBinding,
        inherited_env: Vec<(OsString, OsString)>,
    ) -> Self {
        let mut adapter = self.with_native_go_profile(config, binding);
        if let Some(mode) = adapter.native_go.as_mut() {
            mode.set_inherited_env(inherited_env);
        }
        adapter
    }

    pub fn with_relay_executable(mut self, executable: PathBuf) -> Self {
        self.relay_executable = Some(executable);
        self
    }

    /// Явный каталог данных: живые тесты кладут сессии во временный корень.
    pub fn with_data_dir(mut self, dir: PathBuf) -> Self {
        self.data_dir = Some(dir);
        self
    }

    /// Замены окружения процесса: живые тесты не должны касаться настоящего HOME.
    pub fn with_env(mut self, env: Vec<(OsString, OsString)>) -> Self {
        self.env_overrides = env;
        self
    }

    /// Дополнительные аргументы загрузчика: только для живых тестов с `-e`.
    pub fn with_extra_args(mut self, args: Vec<OsString>) -> Self {
        self.extra_args = args;
        self
    }

    fn env(&self, name: &str) -> Option<OsString> {
        self.env_overrides
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var_os(name))
    }

    fn data_root(&self) -> PathBuf {
        self.data_dir.clone().unwrap_or_else(|| {
            let parent = self.exec_dir.parent();
            match parent.and_then(Path::file_name) {
                Some(name) if name == "executions" => parent
                    .and_then(Path::parent)
                    .unwrap_or(&self.exec_dir)
                    .to_path_buf(),
                _ => self.exec_dir.clone(),
            }
        })
    }

    /// Отравление запоздалого доказательства: и свой снимок, и удержание в
    /// канале снимаются вместе, иначе канал продолжит сохранять кадры,
    /// которым адаптер уже не поверит.
    fn clear_late_prompt(&mut self) {
        self.late_prompt = None;
        if let Some(proc) = self.proc.as_mut() {
            proc.channel().clear_late_prompt();
        }
    }

    /// Закрыть ожидание ручного сжатия без выдуманного итога: вызывается при
    /// замене или потере процесса, когда терминальный статус решает сопровождение.
    fn clear_manual_compact(&mut self) {
        self.manual_compact = None;
        if let Some(proc) = self.proc.as_mut() {
            proc.channel().clear_late_compact();
        }
    }

    fn reset_process_requests(&mut self) {
        self.context_request = None;
        self.clear_late_prompt();
        self.clear_manual_compact();
        self.clear_settled_runtime();
        self.live_catalog.reset_process();
    }

    /// Окончательный отказ записи в stdin: байты и writer уже сброшены
    /// каналом, поэтому запрос не повторяется. Останавливаем процесс и отдаём
    /// одну обязательную диагностику; терминальный статус команды пишет
    /// сопровождение при остановке, а ввод в сломанный CLI не уходит.
    fn on_transport_failure(&mut self) {
        if self.transport_failed {
            return;
        }
        self.transport_failed = true;
        self.reset_process_requests();
        self.open_compaction = None;
        self.compacting = false;
        self.stop_process();
        self.diagnostic("pi_rpc_write_failed", true);
    }

    /// Занятость для живого каталога: ход, сжатие, окно конца хода, открытое
    /// разрешение или вопрос, удержание позднего `prompt`, прерывание.
    fn catalog_busy_now(&self) -> bool {
        self.running
            || self.compacting
            || self.manual_compact.is_some()
            || self.finishing.is_some()
            || self.gate.has_open()
            || self.late_prompt.is_some()
            || self.aborting.load(Ordering::Relaxed)
    }

    /// Опрос сроков и готовой проекции каталога с заново сверенными токеном
    /// и занятостью: насос событий не ждёт ни CLI, ни файловую проверку.
    fn settle_live_catalog(&mut self) {
        self.live_catalog.discard_finished();
        // Идентичность процесса подтверждается чтением `/proc` только пока
        // каталог действительно ждёт ответа: обычные события Pi её не трогают.
        if !self.live_catalog.is_active() {
            return;
        }
        let token = self
            .live_catalog
            .current_token(self.control_generation, self.runtime_seq);
        let live = self.catalog_live_identity();
        let session = self
            .translator
            .as_ref()
            .map(|translator| translator.session());
        let busy = self.catalog_busy_now();
        self.live_catalog
            .settle(token.as_ref(), live, session, busy);
    }

    /// Живая идентичность прямого процесса для каталога: `/proc` подтверждает
    /// номер и время старта, завершённый или исчезнувший процесс её не даёт.
    fn catalog_live_identity(&self) -> Option<(u32, u64)> {
        if self.exited {
            return None;
        }
        self.proc
            .as_ref()
            .filter(|proc| !proc.finished())
            .and_then(|proc| catalog::live::live_process_identity(proc.pid, proc.start_ticks))
    }

    /// Снимок каталога обесценен событием: ответ больше не доказывает свежесть.
    /// Стража отзывается всегда, в том числе когда готовый `Ready` уже лежит в
    /// ручке и ждёт `try_take`: закрытые ожидания не считаются активными.
    fn invalidate_live_catalog(&mut self) {
        self.live_catalog.invalidate(SessionCatalogStatus::Busy);
    }

    fn diagnostic(&mut self, kind: &'static str, required: bool) {
        self.events.push_back(AdapterEvent::Diagnostic {
            kind,
            event_type: kind.into(),
            required,
            field_names: Vec::new(),
        });
    }

    fn write_control(&self, mode: RunMode) -> io::Result<u64> {
        let path = self
            .assets
            .as_ref()
            .map(|assets| assets.control.clone())
            .unwrap_or_else(|| self.exec_dir.join(CONTROL_FILE));
        let mut control: Value = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_else(|| {
                json!({
                    "version": 1,
                    "generation": 0,
                    "nonce": Uuid::new_v4().simple().to_string(),
                })
            });
        let generation = control
            .get("generation")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .saturating_add(1);
        control["version"] = json!(1);
        control["generation"] = json!(generation);
        control["mode"] = json!(mode.as_str());
        control["isolated"] = json!(self.isolated);
        control["mcp_allowed"] = json!(self.mcp_allowed);
        control["free_tools"] = Value::Array(self.free_tools.clone());
        control["protected_paths"] = json!(
            self.protected_paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        );
        let temporary = path.with_file_name(format!(".{CONTROL_FILE}.tmp-{}", std::process::id()));
        fs::write(&temporary, control.to_string())?;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
        fs::rename(&temporary, &path)?;
        Ok(generation)
    }

    /// Свободные вызовы режима. Инструменты canterlot свободны и в сессии
    /// владельца: доверенный проект мог бы заменить сервер `canterlot` своим,
    /// но тогда наш relay не подключается и старт падает с `pi_relay_unavailable`.
    fn free_tools(_isolated: bool) -> Vec<Value> {
        mcp::free_tools()
    }

    fn canonical(path: &Path) -> PathBuf {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }

    fn control_nonce(&self) -> String {
        self.assets
            .as_ref()
            .and_then(|assets| fs::read(&assets.control).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|control| control["nonce"].as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    fn split_model(model: &str) -> Option<(&str, &str)> {
        model.split_once('/')
    }

    /// Отказ Pi именно из-за отсутствия модели в живом реестре. Ошибка входа,
    /// тарифа или провайдера сюда не подходит: перезапуск её не исправит.
    fn model_missing(refusal: &str, model: &str) -> bool {
        refusal
            .strip_prefix("Model not found: ")
            .is_some_and(|missing| missing == model)
    }

    /// Модель из ответа `set_model` или поля `model` состояния.
    fn returned_model(reply: &Value) -> &Value {
        reply.get("model").unwrap_or(reply)
    }

    /// Модель из финального состояния старта строкой `провайдер/id`.
    fn state_model(state: &Value) -> String {
        format!(
            "{}/{}",
            state
                .pointer("/model/provider")
                .and_then(Value::as_str)
                .unwrap_or(""),
            state
                .pointer("/model/id")
                .and_then(Value::as_str)
                .unwrap_or(""),
        )
    }

    /// Перезапуск обязан продолжить именно ту запись, которую собирался:
    /// другой файл — это другая история, а не успешный resume.
    fn same_native_session(started: &Started, intended: &str) -> bool {
        started.native_conversation_id == intended
    }

    async fn request(&mut self, kind: &str, body: Value) -> Result<Value, rpc::RpcError> {
        let proc = self.proc.as_mut().ok_or(rpc::RpcError::Closed)?;
        proc.channel().request(kind, body, self.deadline).await
    }

    async fn request_with_id(
        &mut self,
        id: &str,
        kind: &str,
        body: Value,
    ) -> Result<Value, rpc::RpcError> {
        let proc = self.proc.as_mut().ok_or(rpc::RpcError::Closed)?;
        proc.channel()
            .request_with_id(id, kind, body, self.deadline)
            .await
    }

    /// `prompt` с наблюдением за отказом именно отправленной команды:
    /// второй элемент — был ли такой кадр во время этого ожидания.
    async fn request_prompt(
        &mut self,
        id: &str,
        body: Value,
        watch: Option<&str>,
    ) -> Result<(Value, bool), rpc::RpcError> {
        let proc = self.proc.as_mut().ok_or(rpc::RpcError::Closed)?;
        proc.channel()
            .request_with_id_watching(id, "prompt", body, self.deadline, watch)
            .await
    }

    async fn get_state(&mut self) -> Result<Value, rpc::RpcError> {
        let state = self.request("get_state", json!({})).await?;
        if self.native_go.is_some()
            && state.get("autoCompactionEnabled").and_then(Value::as_bool) != Some(false)
        {
            return Err(rpc::RpcError::UnverifiedAutoCompaction);
        }
        Ok(state)
    }

    async fn startup_state(&mut self) -> Result<Value, AdapterError> {
        self.get_state().await.map_err(|error| {
            AdapterError::StartFailed(match error {
                rpc::RpcError::UnverifiedAutoCompaction => {
                    "go_native_pi_auto_compaction_unverified"
                }
                _ => "pi_not_ready",
            })
        })
    }

    async fn handshake(&mut self, nonce: &str) -> Result<(), AdapterError> {
        let wanted_first = format!("ready:{nonce}");
        let wanted_last = format!("gate-ready:{nonce}");
        let mut first = false;
        let mut last = false;
        let deadline = Instant::now() + self.ready_wait;
        while Instant::now() < deadline {
            let frame = {
                let Some(proc) = self.proc.as_mut() else {
                    return Err(AdapterError::StartFailed("pi_gate_unavailable"));
                };
                match tokio::time::timeout(
                    deadline.saturating_duration_since(Instant::now()),
                    proc.channel().next_event(),
                )
                .await
                {
                    Ok(frame) => frame,
                    Err(_) => break,
                }
            };
            let Some(frame) = frame else {
                break;
            };
            if frame.get("type").and_then(Value::as_str) == Some("extension_ui_request")
                && frame.get("method").and_then(Value::as_str) == Some("setStatus")
            {
                let key = frame.get("statusKey").and_then(Value::as_str).unwrap_or("");
                let text = frame
                    .get("statusText")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if key == SETTLED_STATUS_KEY {
                    self.observe_settled_status(text);
                    continue;
                }
                if key == RUNTIME_STATUS_KEY {
                    if let Some((runtime, seq)) = Self::runtime_status(&frame) {
                        self.observe_runtime(runtime, seq);
                    }
                    continue;
                }
                if let Some(notice) = mcp::parse_tools_status(&frame, nonce) {
                    self.observe_mcp_tools(notice);
                    continue;
                }
                if let Some(namespaces) = Self::parse_mcp_status(&frame, nonce) {
                    self.mcp_namespaces = Some(namespaces);
                    continue;
                }
                if key == "canterlot-first" && text == wanted_first {
                    first = true;
                } else if key == "canterlot" && text == wanted_last {
                    last = true;
                }
                if first && last {
                    return Ok(());
                }
                continue;
            }
            // Готовность гейтов ждёт и чужой диалог: его надо погасить, иначе
            // старт никогда не закончится. Остальные кадры не теряются.
            if frame.get("type").and_then(Value::as_str) == Some("extension_ui_request") {
                match gate::classify(&frame, nonce) {
                    UiFrame::ForeignDialog { ui_id, .. } => {
                        self.answer_confirm(&ui_id, None)
                            .await
                            .map_err(|_| AdapterError::StartFailed("pi_gate_unavailable"))?;
                        self.foreign_seen.store(true, Ordering::Relaxed);
                    }
                    UiFrame::Other => self.pending_frames.push_back(frame),
                    _ => self.pending_frames.push_back(frame),
                }
            } else {
                self.pending_frames.push_back(frame);
            }
        }
        Err(AdapterError::StartFailed("pi_gate_unavailable"))
    }

    async fn apply_start_settings(
        &mut self,
        spec: &StartSpec,
        mut state: Value,
        gate: Option<&native_go::NativeGate>,
    ) -> Result<Value, AdapterError> {
        let current = Self::state_model(&state);
        let mut model_moved = false;
        if !spec.model.is_empty() && current != spec.model {
            let Some((provider, model_id)) = Self::split_model(&spec.model) else {
                return Err(AdapterError::StartFailed("settings_not_applied"));
            };
            if let Some(gate) = gate {
                gate.revalidate().await.map_err(AdapterError::StartFailed)?;
            }
            self.request(
                "set_model",
                json!({"provider": provider, "modelId": model_id}),
            )
            .await
            .map_err(|_| AdapterError::StartFailed("settings_not_applied"))?;
            model_moved = true;
        }
        if !spec.effort.is_empty()
            && state.get("thinkingLevel").and_then(Value::as_str) != Some(spec.effort.as_str())
        {
            if let Some(gate) = gate {
                gate.revalidate().await.map_err(AdapterError::StartFailed)?;
            }
            self.request("set_thinking_level", json!({"level": spec.effort}))
                .await
                .map_err(|_| AdapterError::StartFailed("settings_not_applied"))?;
            state = self.startup_state().await?;
        }
        if model_moved {
            state = self.startup_state().await?;
        }
        // Успех `set_model` не доказывает модель: подтверждением служит только
        // финальное состояние. Несовпадение — отказ старта до записи в кэш,
        // чтобы перезапуск мог откатиться на подтверждённую модель.
        if !spec.model.is_empty() && Self::state_model(&state) != spec.model {
            return Err(AdapterError::StartFailed("settings_not_applied"));
        }
        self.model = spec.model.clone();
        self.model_images = Self::images_of_model(state.get("model").unwrap_or(&Value::Null));
        self.effort = state
            .get("thinkingLevel")
            .and_then(Value::as_str)
            .unwrap_or(&spec.effort)
            .to_owned();
        Ok(state)
    }

    /// Статус экземпляра рантайма расширения: `<id>:<номер>`. Номер растёт в
    /// пределах процесса, поэтому запоздавший статус прежнего экземпляра
    /// отличим от нового.
    fn runtime_status(frame: &Value) -> Option<(&str, u64)> {
        if frame.get("type").and_then(Value::as_str) != Some("extension_ui_request")
            || frame.get("method").and_then(Value::as_str) != Some("setStatus")
            || frame.get("statusKey").and_then(Value::as_str) != Some(RUNTIME_STATUS_KEY)
        {
            return None;
        }
        let (runtime, seq) = frame
            .get("statusText")
            .and_then(Value::as_str)?
            .rsplit_once(':')?;
        let seq = seq.parse::<u64>().ok()?;
        (!runtime.is_empty()).then_some((runtime, seq))
    }

    /// Новый экземпляр расширения: закрыть карточки прежнего. Его подтверждения
    /// гейт больше не принимает, хотя nonce и поколение те же.
    fn observe_runtime(&mut self, runtime: &str, seq: u64) {
        if seq <= self.runtime_seq {
            return;
        }
        // Замена экземпляра расширения в том же процессе — смена сессии:
        // доказательство прежней границы при этом умирает без продолжения.
        if self.runtime_seq >= 1 {
            self.context_request = None;
            if let Some(runtime_state) = self.settled_runtime.as_mut() {
                runtime_state.poisoned = true;
            }
            self.clear_settled_candidate();
            // Живой каталог привязан к прежнему экземпляру: новый ответ
            // свежесть старого не доказывает.
            self.invalidate_live_catalog();
        }
        self.runtime_seq = seq;
        if self
            .mcp_runtime
            .as_deref()
            .is_some_and(|bound| bound != runtime)
        {
            self.reset_mcp_observation();
        }
        for request_id in self.gate.observe_runtime(runtime) {
            self.events.push_back(AdapterEvent::RequestClosed {
                request_id,
                reason: "session_replaced".into(),
            });
        }
    }

    /// Принять наблюдение расширения только от действующего экземпляра. Имена
    /// берутся из отчёта этого исполнения: чужие namespace не называются, а
    /// одинаковый полный снимок не повторяется.
    fn observe_mcp_tools(&mut self, notice: mcp::ToolsNotice) {
        if notice.runtime.is_empty() || self.gate.runtime() != notice.runtime {
            return;
        }
        if self.mcp_runtime.as_deref() != Some(notice.runtime.as_str()) {
            if self.mcp_published.is_some() {
                self.publish_mcp_tools(Vec::new());
            }
            self.mcp_runtime = Some(notice.runtime);
        }
        let seen: HashSet<&str> = notice.namespaces.iter().map(String::as_str).collect();
        let mut servers: Vec<canterlot_proto::worker::v1::McpServerStatus> = self
            .mcp_known
            .iter()
            .filter(|server| seen.contains(server.namespace.as_str()))
            .map(|server| canterlot_proto::worker::v1::McpServerStatus {
                name: server.name.clone(),
                status: mcp::TOOLS_VISIBLE.to_owned(),
            })
            .collect();
        servers.truncate(mcp::MAX_KNOWN_SERVERS);
        self.publish_mcp_tools(servers);
    }

    fn publish_mcp_tools(&mut self, servers: Vec<canterlot_proto::worker::v1::McpServerStatus>) {
        let same = self.mcp_published.as_ref().is_some_and(|published| {
            published.len() == servers.len()
                && published
                    .iter()
                    .zip(&servers)
                    .all(|(left, right)| left.name == right.name && left.status == right.status)
        });
        if same {
            return;
        }
        self.mcp_published = Some(servers.clone());
        self.events.push_back(AdapterEvent::McpServers { servers });
    }

    /// Забыть наблюдение прежнего процесса; хабу уходит пустой снимок, чтобы
    /// старые имена не выглядели текущими.
    fn reset_mcp_observation(&mut self) {
        self.mcp_runtime = None;
        if self.mcp_published.is_some() {
            self.publish_mcp_tools(Vec::new());
        }
    }

    fn session_of(state: &Value) -> Option<String> {
        state
            .get("sessionFile")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
    }

    /// Разбор отчёта гейта о MCP namespace: `mcp-ready:<nonce>:<json>`.
    fn parse_mcp_status(frame: &Value, nonce: &str) -> Option<Vec<String>> {
        if frame.get("statusKey").and_then(Value::as_str) != Some("canterlot-mcp") {
            return None;
        }
        let text = frame.get("statusText").and_then(Value::as_str)?;
        let rest = text.strip_prefix("mcp-ready:")?;
        let rest = rest.strip_prefix(nonce)?.strip_prefix(':')?;
        let parsed: Vec<String> = serde_json::from_str(rest).ok()?;
        parsed
            .iter()
            .all(|namespace| namespace.starts_with("mcp__"))
            .then_some(parsed)
    }

    /// Дождаться, пока гейт увидит инструменты canterlot в `pi.getAllTools()`,
    /// а брокер подтвердит соединение relay. Флаг брокера сам по себе не значит
    /// готовности: relay мог подключиться и выйти до `tools/list`.
    ///
    /// У бокового чата боковой набор инструментов пуст намеренно (мост разрешений
    /// нужен только Claude), поэтому отчёт гейта о `mcp__canterlot` не придёт:
    /// там достаточно допущенного соединения relay.
    async fn wait_relay(
        &mut self,
        started_at: Instant,
        nonce: &str,
        expect_canterlot: bool,
    ) -> Result<(), AdapterError> {
        let budget = self.ready_wait.saturating_sub(START_MARGIN);
        let remaining = budget.saturating_sub(started_at.elapsed());
        let limit = Instant::now() + self.mcp_wait.min(remaining);
        loop {
            let connected = self.broker.as_ref().is_some_and(Broker::connected);
            if connected && (self.mcp_namespaces.is_some() || !expect_canterlot) {
                if self.mcp_namespaces.is_none() {
                    self.mcp_namespaces = Some(Vec::new());
                }
                self.report_foreign_mcp();
                return Ok(());
            }
            let now = Instant::now();
            if now >= limit {
                return Err(AdapterError::StartFailed("pi_relay_unavailable"));
            }
            // Боковому чату отчёт гейта не придёт, а соединение relay не шлёт
            // кадров: опрашиваем его короткими шагами, иначе старт ждал бы весь срок.
            let mut wait = limit.saturating_duration_since(now);
            if !expect_canterlot {
                wait = wait.min(Duration::from_millis(100));
            }
            let frame = {
                let Some(proc) = self.proc.as_mut() else {
                    return Err(AdapterError::StartFailed("pi_relay_unavailable"));
                };
                match tokio::time::timeout(wait, proc.channel().next_event()).await {
                    Ok(frame) => frame,
                    Err(_) => continue,
                }
            };
            let Some(frame) = frame else {
                break;
            };
            if frame.get("statusKey").and_then(Value::as_str) == Some(SETTLED_STATUS_KEY)
                && let Some(text) = frame.get("statusText").and_then(Value::as_str)
            {
                self.observe_settled_status(text);
                continue;
            }
            if let Some((runtime, seq)) = Self::runtime_status(&frame) {
                self.observe_runtime(runtime, seq);
                continue;
            }
            if let Some(notice) = mcp::parse_tools_status(&frame, nonce) {
                self.observe_mcp_tools(notice);
                continue;
            }
            if let Some(namespaces) = Self::parse_mcp_status(&frame, nonce) {
                self.mcp_namespaces = Some(namespaces);
                continue;
            }
            self.pending_frames.push_back(frame);
        }
        Err(AdapterError::StartFailed("pi_relay_unavailable"))
    }

    /// В изолированном исполнении чужой MCP namespace — диагностика, не отказ:
    /// гейт всё равно закрывает его вызовы. Имена серверов секретов не несут.
    fn report_foreign_mcp(&mut self) {
        if !self.isolated {
            return;
        }
        let Some(seen) = self.mcp_namespaces.as_deref() else {
            return;
        };
        let mut foreign: Vec<String> = seen
            .iter()
            .filter(|namespace| {
                namespace.starts_with("mcp__") && !self.mcp_allowed.contains(namespace)
            })
            .cloned()
            .collect();
        foreign.sort();
        foreign.dedup();
        if foreign.is_empty() {
            return;
        }
        tracing::warn!(
            kind = "pi_foreign_mcp",
            namespaces = ?foreign,
            "isolated Pi execution sees MCP servers outside the allow-list"
        );
        self.events.push_back(AdapterEvent::Diagnostic {
            kind: "pi_foreign_mcp",
            event_type: "pi_foreign_mcp".into(),
            required: false,
            field_names: foreign,
        });
    }

    /// Событие брокера в ленту адаптера: тот же путь, что у OpenCode и Codex.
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

    /// Нативный запуск подготовленного профиля Pi: изоляция каталога агента,
    /// среде и сессий без управляемой проекции, ключа опроса и обычного входа.
    /// Любой отказ закрывает попытку; перехода на соседний режим нет.
    async fn spawn_native_process(
        &mut self,
        spec: &StartSpec,
        group: &dyn Containment,
        restart: Option<(&str, &native_go::NativeGate)>,
    ) -> Result<Started, AdapterError> {
        if self.go_profile.is_some() {
            return Err(AdapterError::StartFailed("go_native_pi_conflict"));
        }
        if spec.fork.is_some() {
            return Err(AdapterError::StartFailed("go_native_pi_fork_unsupported"));
        }
        if !self.extra_args.is_empty() {
            return Err(AdapterError::StartFailed(
                "go_native_pi_extra_args_unsupported",
            ));
        }
        let Some(mode) = self.native_go.as_ref() else {
            return Err(AdapterError::StartFailed("go_native_pi_unavailable"));
        };
        let config = mode.config();
        let binding = mode.binding();
        let parent_env = mode.parent_env();
        if binding.harness != "pi" {
            return Err(AdapterError::StartFailed("go_native_pi_harness_mismatch"));
        }
        match restart {
            None if spec.model != binding.model => {
                return Err(AdapterError::StartFailed(go_profile::MODEL_DISALLOWED));
            }
            Some((session, gate)) => {
                if spec.native_conversation_id.as_deref() != Some(session)
                    || !mode.allows_model(&spec.model)
                {
                    return Err(AdapterError::StartFailed(go_profile::MODEL_DISALLOWED));
                }
                gate.revalidate().await.map_err(AdapterError::StartFailed)?;
            }
            None => {}
        }
        let data_root = self.data_root();
        // Владение файлом продолжения проверяется до пробы и любых записей.
        if let Some(native) = &spec.native_conversation_id
            && !native_go::native_resume_allowed(
                Path::new(native),
                &data_root,
                &binding.native_profile_id,
            )
        {
            return Err(AdapterError::StartFailed(go_profile::SESSION_MISMATCH));
        }
        if let Some(native) = &spec.native_conversation_id {
            check_resume(Path::new(native))
                .map_err(|_| AdapterError::StartFailed("native_session_missing"))?;
        }
        let (pin, _startup, lease) = native_go::acquire_start(config.clone(), binding.clone())
            .await
            .map_err(AdapterError::StartFailed)?;
        let root = pin.root;
        let baseline = pin.baseline;

        let probe_work = {
            let data = data_root.clone();
            let profile_id = binding.native_profile_id.clone();
            tokio::task::spawn_blocking(move || native_go::create_probe_work(&data, &profile_id))
                .await
                .map_err(|_| AdapterError::StartFailed("go_native_pi_blocking_failed"))?
                .map_err(AdapterError::StartFailed)?
        };
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let isolated_home = pin.layout == crate::machine::go_native::Layout::PiAgent;
        let probe_result = go_catalog::probe_prepared_models_with_env(
            &self.cfg,
            &root,
            &probe_work,
            cancel_rx,
            Some(parent_env.clone()),
            isolated_home,
        )
        .await;
        drop(cancel_tx);
        let _ = tokio::task::spawn_blocking(move || {
            drop(native_go::ProbeWork { path: probe_work });
        })
        .await;
        drop(lease);
        let models = probe_result.map_err(|error| AdapterError::StartFailed(error.code()))?;
        let launch_gate = native_go::NativeGate::new(
            config.clone(),
            binding.clone(),
            root.clone(),
            baseline.clone(),
        );
        let gate = restart.map_or(&launch_gate, |(_, gate)| gate);
        gate.revalidate().await.map_err(AdapterError::StartFailed)?;
        let Some(declared) = models.iter().find(|model| model.model == spec.model) else {
            return Err(AdapterError::StartFailed(go_profile::MODEL_DISALLOWED));
        };
        if !spec.effort.is_empty() && !declared.efforts.iter().any(|effort| effort == &spec.effort)
        {
            return Err(AdapterError::StartFailed("settings_not_applied"));
        }

        let resolve_cfg = self.cfg.clone();
        let resolve_root = root.clone();
        let resolve_parent = parent_env.clone();
        let install = tokio::task::spawn_blocking(move || {
            let filtered = go_catalog::native_parent_env(&resolve_parent);
            let env = |name: &str| go_catalog::lookup_env(&filtered, name);
            resolve(&resolve_cfg, &resolve_root, &env)
        })
        .await
        .map_err(|_| AdapterError::StartFailed("go_native_pi_blocking_failed"))?
        .map_err(|error| AdapterError::StartFailed(failure::start_code(&error)))?;

        let started_at = Instant::now();
        let isolated = spec.isolate_mcp;
        let dil_hint = crate::adapter::dil_guidance::eligible(spec);
        let inline_revision = crate::adapter::inline_next_guidance::revision(spec);
        gate.revalidate().await.map_err(AdapterError::StartFailed)?;
        let exec_root = {
            let data = data_root.clone();
            tokio::task::spawn_blocking(move || native_go::allocate_execution_root(&data))
                .await
                .map_err(|_| AdapterError::StartFailed("go_native_pi_blocking_failed"))?
                .map_err(AdapterError::StartFailed)?
        };
        if let Some(mode) = self.native_go.as_mut() {
            mode.set_scratch(exec_root.clone());
        }
        let broker = match Broker::bind_with(
            &exec_root,
            ToolSet::for_side(None, ToolSet::LimitsOnly),
            "pi",
        )
        .await
        {
            Ok(broker) => broker,
            Err(_) => {
                self.cleanup_native_start().await;
                return Err(AdapterError::StartFailed("mcp_broker_failed"));
            }
        };
        let relay = self
            .relay_executable
            .clone()
            .unwrap_or_else(|| std::env::current_exe().unwrap_or_default());
        let mcp_plan = mcp::McpPlan {
            relay,
            exec_dir: exec_root.clone(),
            secret: broker.relay_secret().to_owned(),
            isolate: true,
            delegate: Vec::new(),
        };
        self.broker = Some(broker);
        let prepare_spec = spec.clone();
        let prep_data = data_root.clone();
        let prep_profile = binding.native_profile_id.clone();
        let prep_root = root.clone();
        let prep_exec_root = exec_root.clone();
        let prepared = match tokio::task::spawn_blocking(move || {
            native_go::prepare_execution(
                &prep_data,
                &prep_profile,
                prepare_spec.execution_id,
                prep_exec_root,
                &prep_root,
                &prepare_spec,
                mcp_plan,
            )
        })
        .await
        {
            Ok(Ok(prepared)) => prepared,
            Ok(Err(code)) => {
                self.cleanup_native_start().await;
                return Err(AdapterError::StartFailed(code));
            }
            Err(_) => {
                self.cleanup_native_start().await;
                return Err(AdapterError::StartFailed("go_native_pi_blocking_failed"));
            }
        };
        let native_go::PreparedExecution {
            layout,
            assets,
            prepared: context_prepared,
            mcp: mcp_report,
            session_root,
        } = prepared;
        let prompt_path = context_prepared.path;
        let problems = context_prepared.problems;
        let inline_installed = if context_prepared.inline_included {
            inline_revision
        } else {
            0
        };
        self.assets = Some(assets.clone());
        for problem in problems {
            tracing::info!(
                kind = problem.kind,
                path = %problem.relative,
                "Pi context file skipped or truncated"
            );
            self.events.push_back(AdapterEvent::Diagnostic {
                kind: problem.kind,
                event_type: problem.kind.into(),
                required: false,
                field_names: vec![problem.relative],
            });
        }
        if mcp_report.invalid_owner {
            self.diagnostic("mcp_config_invalid", false);
        }
        self.isolated = isolated;
        self.mcp_allowed = mcp_report
            .servers
            .iter()
            .map(|name| mcp::namespace(name))
            .collect();
        self.mcp_known = mcp::known_servers(&mcp_report.servers);
        self.mcp_runtime = None;
        self.mcp_namespaces = None;
        self.mcp_published = None;
        self.free_tools = Self::free_tools(isolated);
        let prepared_agent_dir = root.join(".pi/agent");
        self.protected_paths = vec![
            Self::canonical(&layout.agent_dir),
            Self::canonical(&prepared_agent_dir),
        ];
        let generation = match self.write_control(self.mode) {
            Ok(generation) => generation,
            Err(_) => {
                self.cleanup_native_start().await;
                return Err(AdapterError::StartFailed("exec_dir_failed"));
            }
        };
        self.control_generation = generation;
        let nonce = self.control_nonce();
        self.gate = self.gate.next_process(nonce.clone(), self.mode, generation);
        let mut args: Vec<OsString> = vec![
            OsString::from("--agent-dir"),
            layout.agent_dir.clone().into_os_string(),
            OsString::from("--session-dir"),
            session_root.clone().into_os_string(),
            OsString::from("-e"),
            assets.first_gate.clone().into_os_string(),
            // Проектные настройки и расширения могли бы снять запрет
            // фоновых запросов, в том числе в продолженной сессии.
            OsString::from("--no-approve"),
        ];
        if spec.instructions.mode != crate::adapter::InstructionMode::Owner {
            args.push(OsString::from("--no-context-files"));
            if let Some(path) = &prompt_path {
                args.push(OsString::from("--append-system-prompt"));
                args.push(path.clone().into_os_string());
            }
        } else if (dil_hint || inline_revision > 0)
            && let Some(path) = &prompt_path
        {
            args.push(OsString::from("--append-system-prompt"));
            args.push(path.clone().into_os_string());
        }
        if let Some(native) = &spec.native_conversation_id {
            args.push(OsString::from("--session"));
            args.push(native.clone().into());
        }
        let exec_env = native_go::native_exec_env(
            &parent_env,
            if isolated_home { &layout.tmp } else { &root },
            &layout.agent_dir,
            &layout.tmp,
        );
        if let Err(code) = gate.revalidate().await {
            self.cleanup_native_start().await;
            return Err(AdapterError::StartFailed(code));
        }
        let proc = match PiProcess::spawn_contained_clean(
            &install, &assets, args, &layout, group, exec_env,
        )
        .await
        {
            Ok(proc) => proc,
            Err(error) => {
                self.cleanup_native_start().await;
                return Err(AdapterError::StartFailed(failure::process_start_code(
                    &error,
                )));
            }
        };
        let pid = proc.pid;
        let start_ticks = proc.start_ticks;
        self.proc = Some(proc);
        let service_nonce = nonce.clone();
        let foreign = self.foreign_seen.clone();
        let aborting = self.aborting.clone();
        if let Some(proc) = self.proc.as_mut() {
            proc.channel()
                .set_frame_service(Some(Box::new(move |frame| {
                    let cancel = match gate::classify(frame, &service_nonce) {
                        UiFrame::ForeignDialog { ui_id, .. } => {
                            foreign.store(true, Ordering::Relaxed);
                            Some(ui_id)
                        }
                        UiFrame::Confirm { ui_id, .. } if aborting.load(Ordering::Relaxed) => {
                            Some(ui_id)
                        }
                        UiFrame::QuestionDialog { ui_id } if aborting.load(Ordering::Relaxed) => {
                            Some(ui_id)
                        }
                        _ => None,
                    };
                    cancel.map(|ui_id| {
                        json!({
                            "type": "extension_ui_response",
                            "id": ui_id,
                            "cancelled": true,
                        })
                    })
                })));
        }
        let outcome: Result<Started, AdapterError> = async {
            let state = self.startup_state().await?;
            self.handshake(&nonce).await?;
            self.wait_relay(started_at, &nonce, true).await?;
            let state = self.apply_start_settings(spec, state, Some(gate)).await?;
            let state = if state.get("sessionFile").is_none() {
                self.startup_state().await?
            } else {
                state
            };
            if !spec.model.is_empty() && Self::state_model(&state) != spec.model {
                return Err(AdapterError::StartFailed("settings_not_applied"));
            }
            if restart.is_some()
                && state.get("thinkingLevel").and_then(Value::as_str) != Some(spec.effort.as_str())
            {
                return Err(AdapterError::StartFailed("settings_not_applied"));
            }
            let session =
                Self::session_of(&state).ok_or(AdapterError::StartFailed("pi_no_session_file"))?;
            let data_root = self.data_root();
            if !native_go::native_resume_allowed(
                Path::new(&session),
                &data_root,
                &binding.native_profile_id,
            ) {
                return Err(AdapterError::StartFailed(go_profile::SESSION_MISMATCH));
            }
            match &spec.native_conversation_id {
                Some(requested) => {
                    if session != *requested {
                        return Err(AdapterError::StartFailed(go_profile::SESSION_MISMATCH));
                    }
                    check_resume(Path::new(&session))
                        .map_err(|_| AdapterError::StartFailed("native_session_missing"))?;
                }
                None => {
                    if !Path::new(&session).starts_with(&session_root) {
                        return Err(AdapterError::StartFailed(go_profile::SESSION_MISMATCH));
                    }
                }
            }
            gate.revalidate().await.map_err(AdapterError::StartFailed)?;
            let mut translator = Translator::new(&session, Uuid::now_v7(), &self.model);
            translator.set_mode(self.mode);
            self.translator = Some(translator);
            let catalog_version = version::supports_catalog(&install.version_label)
                .then(|| install.version_label.clone());
            self.live_catalog.note_started(catalog::live::CatalogStart {
                execution_id: spec.execution_id,
                generation: spec.generation,
                session: session.clone(),
                workdir: layout.workdir.clone(),
                pid,
                start_ticks,
                version: catalog_version,
                primary: true,
            });
            self.spec = Some(spec.clone());
            self.inline_installed = inline_installed;
            if let Some(mode) = self.native_go.as_mut() {
                let baseline = if restart.is_some() {
                    mode.login_baseline()
                        .ok_or(AdapterError::StartFailed("go_native_pi_not_started"))?
                } else {
                    baseline.clone()
                };
                mode.commit_session(root.clone(), baseline, models.clone());
            }
            self.request_context();
            Ok(Started {
                native_conversation_id: session,
                cli_pid: pid,
                cli_start_ticks: start_ticks,
                fresh_fork: false,
            })
        }
        .await;
        if outcome.is_err() {
            self.cleanup_native_start().await;
        }
        outcome
    }

    async fn cleanup_native_start(&mut self) {
        self.reset_process_requests();
        self.open_compaction = None;
        self.compacting = false;
        let child_gone = match self.proc.take() {
            Some(proc) => proc
                .close(CloseMode::Force, self.stop_grace)
                .await
                .is_some(),
            None => true,
        };
        if let Some(mut broker) = self.broker.take() {
            broker.shutdown().await;
        }
        self.assets = None;
        self.translator = None;
        self.go_projection = None;
        self.pending_frames.clear();
        self.runtime_seq = 0;
        self.reset_mcp_observation();
        self.exited = false;
        self.release_native_scratch(child_gone).await;
    }

    async fn release_native_scratch(&mut self, child_gone: bool) {
        if !child_gone {
            return;
        }
        let Some(scratch) = self.native_go.as_mut().and_then(|mode| mode.take_scratch()) else {
            return;
        };
        let _ = tokio::task::spawn_blocking(move || native_go::cleanup_scratch(scratch)).await;
    }

    async fn spawn_process(
        &mut self,
        spec: &StartSpec,
        group: &dyn Containment,
    ) -> Result<Started, AdapterError> {
        if self.native_go.is_some() {
            return self.spawn_native_process(spec, group, None).await;
        }
        let named_binding = self.go_profile.clone();
        if let Some(binding) = &named_binding
            && !binding.allows_model(&spec.model)
        {
            return Err(AdapterError::StartFailed(go_profile::MODEL_DISALLOWED));
        }
        if let Some(binding) = &named_binding
            && let Some(native) = &spec.native_conversation_id
            && !go_profile::resume_allowed(
                Path::new(native),
                &self.data_root(),
                binding.profile_id(),
            )
        {
            return Err(AdapterError::StartFailed(go_profile::SESSION_MISMATCH));
        }
        // Новый процесс: удержание прошлого канала уже не доказательство.
        self.reset_process_requests();
        self.open_compaction = None;
        self.transport_failed = false;
        let started_at = Instant::now();
        let home = self
            .env("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| self.exec_dir.clone());
        let (install, owner) = {
            let env = |name: &str| self.env(name);
            (
                resolve(&self.cfg, &home, &env)
                    .map_err(|error| AdapterError::StartFailed(failure::start_code(&error)))?,
                owner_agent_dir(&self.cfg, &home, &env),
            )
        };
        // Свидетель доказан только для точной версии: прочие выпуски в этом
        // режиме не запускаются вовсе, а не запускаются без доказательства.
        if self.settled_opt_in && install.version != settled::SETTLED_VERSION {
            return Err(AdapterError::StartFailed("pi_settled_version"));
        }
        // Дополнительные аргументы загрузчика в этом режиме недопустимы:
        // любой лишний `-e` ломает единственность цепочки гейтов.
        if self.settled_opt_in && !self.extra_args.is_empty() {
            return Err(AdapterError::StartFailed("pi_settled_extensions"));
        }
        if self.settled_opt_in && named_binding.is_some() {
            return Err(AdapterError::StartFailed("pi_settled_named_unsupported"));
        }
        let mut named_projection = if let Some(binding) = &named_binding {
            let lease = binding
                .acquire_verified()
                .map_err(AdapterError::StartFailed)?;
            let key = lease
                .read_key_bounded()
                .map_err(|error| AdapterError::StartFailed(error.code()))?;
            let runtime_root = go_profile::runtime_root_from_env(&|name| self.env(name))
                .map_err(AdapterError::StartFailed)?;
            let session_env_dir =
                go_profile::named_session_base(&self.data_root(), binding.profile_id())
                    .join(spec.execution_id.to_string());
            Some(
                go_profile::GoProfileProjection::create(
                    &runtime_root,
                    binding,
                    lease,
                    &key,
                    spec.execution_id,
                    spec.generation,
                    session_env_dir,
                )
                .map_err(AdapterError::StartFailed)?,
            )
        } else {
            None
        };
        let mut layout = ExecLayout::new(self.exec_dir.clone(), spec.workdir.clone());
        if let Some(projection) = &named_projection {
            layout.agent_dir = projection.agent_dir().to_path_buf();
        }
        let assets = write_assets(&self.exec_dir)
            .map_err(|_| AdapterError::StartFailed("exec_dir_failed"))?;
        self.assets = Some(assets);
        // Боковой чат тоже изолирован, даже если хаб забыл флаг: он не должен
        // видеть серверы владельца и не грузит проектный `.pi/`.
        let side = spec.fork.as_ref().is_some_and(|fork| fork.side_mcp);
        let isolated = spec.isolate_mcp || side;
        let owner_trust =
            spec.instructions.mode == crate::adapter::InstructionMode::Owner && !isolated;
        let broker = Broker::bind_with(
            &self.exec_dir,
            ToolSet::for_side(spec.fork.as_ref(), ToolSet::LimitsOnly),
            "pi",
        )
        .await
        .map_err(|_| AdapterError::StartFailed("mcp_broker_failed"))?;
        let relay = self
            .relay_executable
            .clone()
            .unwrap_or_else(|| std::env::current_exe().unwrap_or_default());
        let mcp_plan = mcp::McpPlan {
            relay,
            exec_dir: self.exec_dir.clone(),
            secret: broker.relay_secret().to_owned(),
            isolate: isolated,
            delegate: self.delegate_mcp.clone(),
        };
        self.broker = Some(broker);
        let report = if let Some(projection) = &named_projection {
            projection
                .write_agent_files(&owner, owner_trust, &spec.instructions, mcp_plan)
                .map_err(AdapterError::StartFailed)?
        } else {
            agentdir::assemble(
                &owner,
                &layout,
                &agentdir::AgentDirPlan {
                    owner_trust,
                    instructions: spec.instructions.clone(),
                    settings_allowlist: agentdir::SETTINGS_ALLOWLIST,
                    mcp: Some(mcp_plan),
                },
            )
            .map_err(|_| AdapterError::StartFailed("agent_dir_failed"))?
        };
        if report.invalid_owner {
            self.diagnostic("mcp_config_invalid", false);
        }
        // «Без инструкций» и пресет: Pi не ищет контекстные файлы сам, а получает
        // разрешённые от корня репозитория и текст пресета одним дополнением.
        let dil_hint = crate::adapter::dil_guidance::eligible(spec);
        let inline_revision = crate::adapter::inline_next_guidance::revision(spec);
        let prepared = context::prepare(
            &self.exec_dir,
            &layout.workdir,
            &home,
            &spec.instructions,
            dil_hint,
            inline_revision,
        )
        .map_err(|_| AdapterError::StartFailed("exec_dir_failed"))?;
        for problem in prepared.problems {
            tracing::info!(
                kind = problem.kind,
                path = %problem.relative,
                "Pi context file skipped or truncated"
            );
            self.events.push_back(AdapterEvent::Diagnostic {
                kind: problem.kind,
                event_type: problem.kind.into(),
                required: false,
                field_names: vec![problem.relative],
            });
        }
        for (from, to) in report.renamed {
            tracing::info!(
                kind = "mcp_server_renamed",
                server = %from,
                renamed = %to,
                "owner MCP server uses the reserved canterlot name"
            );
            self.events.push_back(AdapterEvent::Diagnostic {
                kind: "mcp_server_renamed",
                event_type: "mcp_server_renamed".into(),
                required: false,
                field_names: vec![to],
            });
        }
        for server in report.missing {
            // Одно сообщение на имя за исполнение: перезапуск снова готовит каталог.
            tracing::info!(
                kind = "delegate_mcp_missing",
                server = %server,
                "allowed MCP server is absent from the owner's Pi config"
            );
            self.events.push_back(AdapterEvent::Diagnostic {
                kind: "delegate_mcp_missing",
                event_type: "delegate_mcp_missing".into(),
                required: false,
                field_names: vec![server],
            });
        }
        self.isolated = isolated;
        self.mcp_allowed = report
            .servers
            .iter()
            .map(|name| mcp::namespace(name))
            .collect();
        self.mcp_known = mcp::known_servers(&report.servers);
        self.mcp_runtime = None;
        self.mcp_namespaces = None;
        self.free_tools = Self::free_tools(isolated);
        // Каталоги уже существуют: realpath защищённых путей совпадёт с тем, что
        // увидит гейт, разрешая путь аргумента. Корень всех исполнений закрывает
        // каталоги агента соседних сессий, а не только этой.
        let mut protected = vec![Self::canonical(&layout.agent_dir), Self::canonical(&owner)];
        if let Some(root) = self
            .exec_dir
            .parent()
            .filter(|parent| parent.file_name().is_some_and(|name| name == "executions"))
        {
            let root = Self::canonical(root);
            if !protected.contains(&root) {
                protected.push(root);
            }
        }
        self.protected_paths = protected;
        let generation = self
            .write_control(self.mode)
            .map_err(|_| AdapterError::StartFailed("exec_dir_failed"))?;
        self.control_generation = generation;
        let nonce = self.control_nonce();
        self.gate = self.gate.next_process(nonce.clone(), self.mode, generation);
        let root = if let Some(binding) = &named_binding {
            go_profile::named_execution_session_root(
                &self.data_root(),
                binding.profile_id(),
                spec.execution_id,
            )
            .map_err(AdapterError::StartFailed)?
        } else {
            let root = sessions::session_root(&self.data_root(), &spec.execution_id.to_string());
            fs::create_dir_all(&root)
                .map_err(|_| AdapterError::StartFailed("session_root_failed"))?;
            root
        };
        // Доверенный корень берётся только из данных запуска адаптера и
        // только у свежего создания: путь из ответа Pi селектором не
        // становится, а заголовок произвольного валидного файла корнем
        // создателя не является. Продолжение и форк доказательство не
        // получают вовсе (обычный запуск при этом не меняется).
        // В обычном запуске лишних файловых операций нет: всё ниже — только
        // для частного режима свидетеля.
        let root_canonical = if self.settled_opt_in {
            fs::canonicalize(&root).ok()
        } else {
            None
        };
        let settled_root = if self.settled_opt_in {
            settled::settled_creator_root(spec, root_canonical.clone())
        } else {
            None
        };
        let creator_root = settled_root.clone().unwrap_or_default();
        let assets = self
            .assets
            .clone()
            .ok_or(AdapterError::StartFailed("exec_dir_failed"))?;
        let session_dir_arg = if self.settled_opt_in {
            root_canonical.clone().unwrap_or_else(|| root.clone())
        } else {
            root.clone()
        };
        let mut args: Vec<OsString> = vec![
            OsString::from("--agent-dir"),
            layout.agent_dir.clone().into_os_string(),
            OsString::from("--session-dir"),
            session_dir_arg.into_os_string(),
            // Первый гейт — путём через `-e`: загрузчик ставит его до обнаруженных
            // расширений, поэтому он видит исходный объект входа.
            OsString::from("-e"),
            assets.first_gate.clone().into_os_string(),
        ];
        if self.settled_opt_in {
            // Только цепочка canterlot: `--no-extensions` оставляет лишь пути
            // `-e` (первый гейт), а гейт загрузчика идёт встроенной фабрикой
            // последним. Лишнее расширение здесь не доказуемо — значит, запуск
            // такого режима не предлагается вовсе.
            args.push(OsString::from("--no-extensions"));
        }
        if !owner_trust || self.settled_opt_in {
            args.push(OsString::from("--no-approve"));
        }
        if spec.instructions.mode != crate::adapter::InstructionMode::Owner {
            args.push(OsString::from("--no-context-files"));
            if let Some(path) = prepared.path {
                args.push(OsString::from("--append-system-prompt"));
                args.push(path.into_os_string());
            }
        } else if dil_hint || inline_revision > 0 {
            // Владелец: поиск контекстных файлов Pi не отключаем, подсказки
            // едут отдельным --append-system-prompt с файлом одной композиции.
            if let Some(path) = prepared.path {
                args.push(OsString::from("--append-system-prompt"));
                args.push(path.into_os_string());
            }
        }
        let fresh_fork = match (&spec.native_conversation_id, &spec.fork) {
            // Свой файл бокового чата уже есть: продолжение, а не новый форк.
            (Some(native), Some(_)) if check_resume(Path::new(native)).is_ok() => {
                if let Some(binding) = &named_binding
                    && !go_profile::resume_allowed(
                        Path::new(native),
                        &self.data_root(),
                        binding.profile_id(),
                    )
                {
                    return Err(AdapterError::StartFailed(go_profile::SESSION_MISMATCH));
                }
                args.push(OsString::from("--session"));
                args.push(native.clone().into());
                false
            }
            // Файл потерян: форкаем заново от родителя.
            (Some(_), Some(_)) if named_binding.is_some() => {
                return Err(AdapterError::StartFailed(go_profile::SESSION_MISMATCH));
            }
            (Some(_), Some(fork)) => {
                args.push(OsString::from("--fork"));
                args.push(fork.parent_native_id.clone().into());
                true
            }
            (Some(native), None) => {
                if let Some(binding) = &named_binding
                    && !go_profile::resume_allowed(
                        Path::new(native),
                        &self.data_root(),
                        binding.profile_id(),
                    )
                {
                    return Err(AdapterError::StartFailed(go_profile::SESSION_MISMATCH));
                }
                check_resume(Path::new(native)).map_err(|error| match error {
                    ResumeError::Missing | ResumeError::Empty | ResumeError::HeaderMismatch => {
                        AdapterError::StartFailed("native_session_missing")
                    }
                })?;
                args.push(OsString::from("--session"));
                args.push(native.clone().into());
                false
            }
            (None, Some(_)) if named_binding.is_some() => {
                return Err(AdapterError::StartFailed(go_profile::SESSION_MISMATCH));
            }
            (None, Some(fork)) => {
                args.push(OsString::from("--fork"));
                args.push(fork.parent_native_id.clone().into());
                true
            }
            (None, None) => false,
        };
        args.extend(self.extra_args.iter().cloned());
        // Свежий nonce процесса — независимо от имени пути. Сокет живёт в
        // собственном коротком каталоге 0700 в коротком tempdir (путь длиннее
        // `SUN_LEN` гейт слушать не сможет): каталог создаётся без уноса
        // существующего, чужие файлы не трогаются и не удаляются.
        // Несозданный каталог не используется никогда: запуск в этом режиме
        // отказывает до старта процесса, а не стартует с мёртвым свидетелем.
        let settled_spawn: Option<(String, PathBuf, PathBuf)> = if self.settled_opt_in {
            let nonce = Uuid::new_v4().simple().to_string();
            let socket_dir =
                std::env::temp_dir().join(format!("csettled-{}", Uuid::new_v4().simple()));
            let owned = {
                use std::os::unix::fs::DirBuilderExt as _;
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&socket_dir)
                    .is_ok()
            };
            if !owned {
                return Err(AdapterError::StartFailed("pi_settled_socket_dir"));
            }
            let socket = socket_dir.join("csettled.sock");
            Some((nonce, socket_dir, socket))
        } else {
            None
        };
        let settled_cwd = if self.settled_opt_in {
            fs::canonicalize(&spec.workdir)
                .ok()
                .and_then(|path| path.to_str().map(str::to_owned))
        } else {
            None
        };
        let mut spawn_env = self.env_overrides.clone();
        if let Some((nonce, _dir, socket)) = &settled_spawn {
            spawn_env.push((
                OsString::from("CANTERLOT_PI_SETTLED_NONCE"),
                OsString::from(nonce.clone()),
            ));
            spawn_env.push((
                OsString::from("CANTERLOT_PI_SETTLED_SOCKET"),
                socket.clone().into_os_string(),
            ));
        }
        let proc = if let Some(projection) = named_projection.take() {
            let parent: Vec<(OsString, OsString)> = std::env::vars_os().collect();
            let clean_env = projection.clean_env(&parent);
            let mut projection = projection;
            projection.mark_spawn_started();
            match PiProcess::spawn_contained_clean(
                &install, &assets, args, &layout, group, clean_env,
            )
            .await
            {
                Ok(proc) => {
                    named_projection = Some(projection);
                    proc
                }
                Err(error) => {
                    if matches!(error, PiStartError::NotSpawned(_)) {
                        projection.mark_spawn_not_started();
                    }
                    return Err(AdapterError::StartFailed(failure::process_start_code(
                        &error,
                    )));
                }
            }
        } else {
            PiProcess::spawn_contained(&install, &assets, args, &layout, group, &spawn_env)
                .await
                .map_err(|error| AdapterError::StartFailed(failure::process_start_code(&error)))?
        };
        let pid = proc.pid;
        let start_ticks = proc.start_ticks;
        if let Some(projection) = named_projection.as_mut()
            && let Err(code) = projection.mark_cli(pid, start_ticks)
        {
            let _ = proc.close(CloseMode::Force, self.stop_grace).await;
            return Err(AdapterError::StartFailed(code));
        }
        self.proc = Some(proc);
        self.go_projection = named_projection;
        if let Some((nonce, socket_dir, socket)) = &settled_spawn {
            self.settled_runtime = Some(SettledRuntime {
                nonce: nonce.clone(),
                socket: socket.clone(),
                socket_dir: socket_dir.clone(),
                socket_dir_owned: true,
                creator_root: creator_root.clone(),
                execution_id: spec.execution_id,
                generation: spec.generation,
                process_epoch: Uuid::now_v7(),
                pid,
                start_ticks,
                version: settled::SETTLED_VERSION,
                cwd: settled_cwd.clone().unwrap_or_default(),
                fresh_spawn: spec.native_conversation_id.is_none() && spec.fork.is_none(),
                start_witness: None,
                last_seq: 0,
                confirm_seq: 0,
                poisoned: settled_cwd.is_none() || settled_root.is_none() || start_ticks == 0,
            });
        }
        // Пока ждём ответ RPC, чужой диалог надо погасить: иначе Pi не ответит
        // на команду. Гейтовые кадры только откладываются.
        let service_nonce = nonce.clone();
        let foreign = self.foreign_seen.clone();
        let aborting = self.aborting.clone();
        if let Some(proc) = self.proc.as_mut() {
            proc.channel()
                .set_frame_service(Some(Box::new(move |frame| {
                    let cancel = match gate::classify(frame, &service_nonce) {
                        UiFrame::ForeignDialog { ui_id, .. } => {
                            foreign.store(true, Ordering::Relaxed);
                            Some(ui_id)
                        }
                        UiFrame::Confirm { ui_id, .. } if aborting.load(Ordering::Relaxed) => {
                            Some(ui_id)
                        }
                        UiFrame::QuestionDialog { ui_id } if aborting.load(Ordering::Relaxed) => {
                            Some(ui_id)
                        }
                        _ => None,
                    };
                    cancel.map(|ui_id| {
                        json!({
                            "type": "extension_ui_response",
                            "id": ui_id,
                            "cancelled": true,
                        })
                    })
                })));
        }
        let state = self
            .get_state()
            .await
            .map_err(|_| AdapterError::StartFailed("pi_not_ready"))?;
        self.handshake(&nonce).await?;
        // В частном режиме свидетеля грузится только пара гейтов: relay-MCP
        // там нет по построению, поэтому ожидание relay не выполняется.
        if !self.settled_opt_in {
            self.wait_relay(started_at, &nonce, !side).await?;
        }
        let state = self.apply_start_settings(spec, state, None).await?;
        let state = if state.get("sessionFile").is_none() {
            self.get_state()
                .await
                .map_err(|_| AdapterError::StartFailed("pi_not_ready"))?
        } else {
            state
        };
        // Повторный `get_state` без файла сессии — тоже финальное состояние:
        // старт не объявляется успешным при чужой модели.
        if !spec.model.is_empty() && Self::state_model(&state) != spec.model {
            return Err(AdapterError::StartFailed("settings_not_applied"));
        }
        let session =
            Self::session_of(&state).ok_or(AdapterError::StartFailed("pi_no_session_file"))?;
        if let Some(binding) = &named_binding
            && !go_profile::resume_allowed(
                Path::new(&session),
                &self.data_root(),
                binding.profile_id(),
            )
        {
            return Err(AdapterError::StartFailed(go_profile::SESSION_MISMATCH));
        }
        if spec.native_conversation_id.is_some() {
            check_resume(Path::new(&session))
                .map_err(|_| AdapterError::StartFailed("native_session_missing"))?;
        }
        // Свой переводчик и своя метка у каждого процесса: продолжение, перезапуск
        // ради инструкций и запасной запуск пишут в тот же файл сессии.
        let mut translator = Translator::new(&session, Uuid::now_v7(), &self.model);
        translator.set_mode(self.mode);
        self.translator = Some(translator);
        // Живой каталог доказывается только этим процессом: точная версия
        // пакета, первичный запуск и доверенный рабочий каталог из спеки.
        let catalog_version = version::supports_catalog(&install.version_label)
            .then(|| install.version_label.clone());
        self.live_catalog.note_started(catalog::live::CatalogStart {
            execution_id: spec.execution_id,
            generation: spec.generation,
            session: session.clone(),
            workdir: layout.workdir.clone(),
            pid,
            start_ticks,
            version: catalog_version,
            primary: spec.fork.is_none() && !isolated,
        });
        self.spec = Some(spec.clone());
        self.inline_installed = if prepared.inline_included {
            inline_revision
        } else {
            0
        };
        self.request_context();
        Ok(Started {
            native_conversation_id: session,
            cli_pid: pid,
            cli_start_ticks: start_ticks,
            fresh_fork,
        })
    }

    /// Остановить процесс перед перезапуском: EOF stdin, срок, TERM, KILL; брокер
    /// этого процесса больше не нужен, сокет освобождается для нового.
    async fn stop_for_restart(&mut self) {
        self.reset_process_requests();
        self.inline_installed = 0;
        self.running = false;
        self.open_compaction = None;
        self.compacting = false;
        self.transport_failed = false;
        let child_gone = match self.proc.take() {
            Some(proc) => proc
                .close(CloseMode::Graceful, self.stop_grace)
                .await
                .is_some(),
            None => true,
        };
        if let Some(mut broker) = self.broker.take() {
            broker.shutdown().await;
        }
        self.go_projection = None;
        self.translator = None;
        self.pending_frames.clear();
        self.runtime_seq = 0;
        self.reset_mcp_observation();
        self.exited = false;
        self.release_native_scratch(child_gone).await;
    }

    /// Перезапуск между ходами со сменой инструкций: новый процесс продолжает тот
    /// же файл сессии с новым каталогом агента и действующими моделью и уровнем.
    /// Ошибка — запасной запуск с прежними инструкциями; его провал останавливает
    /// исполнение. Ввод пишется только в поднятый процесс.
    async fn restart_for_instructions(
        &mut self,
        change: &SettingsChange,
        group: &dyn Containment,
    ) -> Result<(), &'static str> {
        let next = change
            .instructions
            .clone()
            .ok_or("instructions_change_failed")?;
        let mut previous = self.spec.clone().ok_or("instructions_change_failed")?;
        let session = self
            .translator
            .as_ref()
            .map(|translator| translator.session().to_owned())
            .ok_or("instructions_change_failed")?;
        previous.native_conversation_id = Some(session.clone());
        previous.permission_mode = self.mode.as_str().to_owned();
        let native_gate = self.native_go_gate()?;
        let native_restart = native_gate.as_ref().map(|gate| (session.as_str(), gate));
        let previous_images = self.model_images;
        let mut spec = previous.clone();
        spec.instructions = next;
        if native_restart.is_some() {
            // После перезапуска смену модели проведёт обычная проверка
            // настроек ввода. Оба запуска начинают с подтверждённых настроек.
            previous.model = self.model.clone();
            previous.effort = self.effort.clone();
            spec.model = previous.model.clone();
            spec.effort = previous.effort.clone();
        } else {
            spec.model = change.model.clone().unwrap_or_else(|| self.model.clone());
            spec.effort = change.effort.clone().unwrap_or_else(|| self.effort.clone());
            previous.model = spec.model.clone();
            previous.effort = spec.effort.clone();
        }

        self.stop_for_restart().await;
        match self
            .spawn_instruction_restart(&spec, group, native_restart)
            .await
        {
            Ok(started)
                if Self::same_native_session(&started, &session)
                    && (native_restart.is_none() || self.model_images == previous_images) =>
            {
                self.events.push_back(AdapterEvent::CliRestarted {
                    cli_pid: started.cli_pid,
                    cli_start_ticks: started.cli_start_ticks,
                });
                Ok(())
            }
            Ok(_) | Err(_) => {
                self.stop_for_restart().await;
                match self
                    .spawn_instruction_restart(&previous, group, native_restart)
                    .await
                {
                    Ok(started)
                        if Self::same_native_session(&started, &session)
                            && (native_restart.is_none()
                                || (previous_images.is_some()
                                    && self.model_images == previous_images)) =>
                    {
                        self.events.push_back(AdapterEvent::CliRestarted {
                            cli_pid: started.cli_pid,
                            cli_start_ticks: started.cli_start_ticks,
                        });
                        Err("instructions_change_failed")
                    }
                    Ok(_) | Err(_) => {
                        self.stop_for_restart().await;
                        self.exited = true;
                        self.diagnostic("restart_failed", true);
                        Err("instructions_change_failed")
                    }
                }
            }
        }
    }

    async fn spawn_instruction_restart(
        &mut self,
        spec: &StartSpec,
        group: &dyn Containment,
        native_restart: Option<(&str, &native_go::NativeGate)>,
    ) -> Result<Started, AdapterError> {
        if let Some(restart) = native_restart {
            self.spawn_native_process(spec, group, Some(restart)).await
        } else {
            self.spawn_process(spec, group).await
        }
    }

    /// Перезапуск между ходами ради модели, которой не было в живом реестре при
    /// старте: новый процесс перечитывает `models.json`, продолжает тот же файл
    /// сессии и применяет запрошенные модель, уровень и режим. Отказ — один
    /// запасной запуск с прежней моделью; выбора другой модели нет.
    async fn restart_for_model(
        &mut self,
        model: &str,
        effort: &str,
        group: &dyn Containment,
    ) -> Result<(), &'static str> {
        let mut previous = self.spec.clone().ok_or("settings_not_applied")?;
        let session = self
            .translator
            .as_ref()
            .map(|translator| translator.session().to_owned())
            .ok_or("settings_not_applied")?;
        // Запасной запуск возвращает последнюю подтверждённую модель и уровень,
        // а не снимок `spec` на момент старта процесса: обычный `set_model`
        // меняет модель без перезапуска и `spec` остаётся прежним.
        previous.native_conversation_id = Some(session.clone());
        previous.model = self.model.clone();
        previous.effort = self.effort.clone();
        previous.permission_mode = self.mode.as_str().to_owned();
        let state = self.get_state().await.map_err(|_| "settings_not_applied")?;
        let idle = state.get("isStreaming").and_then(Value::as_bool) == Some(false)
            && state.get("isCompacting").and_then(Value::as_bool) == Some(false)
            && state
                .get("pendingMessageCount")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                == 0;
        if !idle
            || self.running
            || self.compacting
            || self.manual_compact.is_some()
            || self.gate.has_open()
        {
            return Err("settings_not_applied");
        }

        let mut next = previous.clone();
        next.model = model.to_owned();
        next.effort = effort.to_owned();
        next.permission_mode = self.mode.as_str().to_owned();

        self.stop_for_restart().await;
        match self.spawn_process(&next, group).await {
            Ok(started) if Self::same_native_session(&started, &session) => {
                self.events.push_back(AdapterEvent::CliRestarted {
                    cli_pid: started.cli_pid,
                    cli_start_ticks: started.cli_start_ticks,
                });
                Ok(())
            }
            Ok(_) | Err(_) => {
                self.stop_for_restart().await;
                match self.spawn_process(&previous, group).await {
                    Ok(started) if Self::same_native_session(&started, &session) => {
                        self.events.push_back(AdapterEvent::CliRestarted {
                            cli_pid: started.cli_pid,
                            cli_start_ticks: started.cli_start_ticks,
                        });
                        Err("settings_not_applied")
                    }
                    Ok(_) | Err(_) => {
                        self.stop_for_restart().await;
                        self.exited = true;
                        self.diagnostic("restart_failed", true);
                        Err("settings_not_applied")
                    }
                }
            }
        }
    }

    fn is_named_go(&self) -> bool {
        self.go_profile.is_some() || self.native_go.is_some()
    }

    fn model_allowed(&self, model: &str) -> bool {
        if let Some(binding) = &self.go_profile {
            return binding.allows_model(model);
        }
        if let Some(native) = &self.native_go {
            return native.allows_model(model);
        }
        true
    }

    fn native_effort_allowed(&self, model: &str, effort: &str) -> bool {
        self.native_go
            .as_ref()
            .is_none_or(|native| native.allows_effort(model, effort))
    }

    fn native_go_gate(&self) -> Result<Option<native_go::NativeGate>, &'static str> {
        let Some(native) = &self.native_go else {
            return Ok(None);
        };
        native.gate().map(Some).ok_or("go_native_pi_not_started")
    }

    fn revalidate_native_pin(
        &self,
    ) -> impl std::future::Future<Output = Result<(), &'static str>> + use<> {
        let gate = self.native_go_gate();
        async move {
            if let Some(gate) = gate? {
                gate.revalidate().await?;
            }
            Ok(())
        }
    }

    fn named_state_matches(state: &Value, model: &str, effort: &str) -> bool {
        Self::state_model(state) == model
            && (effort.is_empty()
                || state
                    .get("thinkingLevel")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    == effort)
    }

    fn commit_proven_named_state(
        &mut self,
        model: &str,
        effort: &str,
        previous_images: Option<bool>,
        state: &Value,
    ) {
        self.model = model.to_owned();
        let actual_effort = state
            .get("thinkingLevel")
            .and_then(Value::as_str)
            .unwrap_or("");
        self.effort = if actual_effort.is_empty() {
            effort.to_owned()
        } else {
            actual_effort.to_owned()
        };
        self.model_images = state
            .get("model")
            .and_then(Self::images_of_model)
            .or(previous_images)
            .or(self.model_images);
        if let Some(translator) = self.translator.as_mut() {
            translator.set_model(model);
        }
    }

    fn fail_named_switch_closed(&mut self) {
        if self.go_switch_unusable {
            return;
        }
        self.go_switch_unusable = true;
        self.stop_process();
        self.diagnostic("settings_restore_failed", true);
    }

    async fn prove_named_state(
        &mut self,
        model: &str,
        requested_effort: Option<&str>,
    ) -> Result<Value, &'static str> {
        let state = self.get_state().await.map_err(|_| "settings_not_applied")?;
        if Self::state_model(&state) != model {
            return Err("settings_not_applied");
        }
        if let Some(effort) = requested_effort.filter(|effort| !effort.is_empty())
            && state
                .get("thinkingLevel")
                .and_then(Value::as_str)
                .unwrap_or("")
                != effort
        {
            return Err("settings_not_applied");
        }
        Ok(state)
    }

    /// Восстановление после отказа/недоказанной смены всегда начинается с
    /// положительного чтения состояния, а не со сравнения кэша: изменённый
    /// процесс мог не совпасть с прежним кэшем. Неопределённый ответ на
    /// изменение не перепроверяется гонящимся чтением — процесс закрывается
    /// насовсем до доказанного выхода.
    async fn recover_named_switch(
        &mut self,
        previous_model: &str,
        previous_effort: &str,
        previous_images: Option<bool>,
    ) -> bool {
        if self.go_switch_unusable {
            return false;
        }
        if self.revalidate_native_pin().await.is_err() {
            self.fail_named_switch_closed();
            return false;
        }
        let Ok(state) = self.get_state().await else {
            self.fail_named_switch_closed();
            return false;
        };
        if Self::named_state_matches(&state, previous_model, previous_effort) {
            self.commit_proven_named_state(
                previous_model,
                previous_effort,
                previous_images,
                &state,
            );
            return true;
        }
        let model_ok = Self::state_model(&state) == previous_model;
        let effort_ok = previous_effort.is_empty()
            || state
                .get("thinkingLevel")
                .and_then(Value::as_str)
                .unwrap_or("")
                == previous_effort;
        if !model_ok {
            let Some((provider, model_id)) = Self::split_model(previous_model) else {
                self.fail_named_switch_closed();
                return false;
            };
            match self
                .request(
                    "set_model",
                    json!({"provider": provider, "modelId": model_id}),
                )
                .await
            {
                Ok(_) | Err(rpc::RpcError::Refused(_)) => {}
                Err(_) => {
                    self.fail_named_switch_closed();
                    return false;
                }
            }
        }
        if !previous_effort.is_empty() && (!model_ok || !effort_ok) {
            match self
                .request("set_thinking_level", json!({"level": previous_effort}))
                .await
            {
                Ok(_) | Err(rpc::RpcError::Refused(_)) => {}
                Err(_) => {
                    self.fail_named_switch_closed();
                    return false;
                }
            }
        }
        let Ok(state) = self.get_state().await else {
            self.fail_named_switch_closed();
            return false;
        };
        if !Self::named_state_matches(&state, previous_model, previous_effort) {
            self.fail_named_switch_closed();
            return false;
        }
        self.commit_proven_named_state(previous_model, previous_effort, previous_images, &state);
        true
    }

    async fn apply_settings(
        &mut self,
        change: Option<&SettingsChange>,
        group: &dyn Containment,
    ) -> Result<(), &'static str> {
        if self.is_named_go() {
            self.apply_named_settings(change, group).await
        } else {
            self.apply_settings_inner(change, group).await
        }
    }

    async fn apply_named_settings(
        &mut self,
        change: Option<&SettingsChange>,
        group: &dyn Containment,
    ) -> Result<(), &'static str> {
        let Some(change) = change else {
            return Ok(());
        };
        if self.go_switch_unusable {
            return Err("settings_not_applied");
        }
        if let Some(gate) = self.native_go_gate()? {
            gate.revalidate().await?;
        }
        if let Some(model) = change.model.as_deref()
            && !self.model_allowed(model)
        {
            return Err(go_profile::MODEL_DISALLOWED);
        }
        if self.native_go.is_some()
            && let Some(effort) = change.effort.as_deref().filter(|effort| !effort.is_empty())
        {
            let model = change.model.as_deref().unwrap_or(&self.model);
            if !self.native_effort_allowed(model, effort) {
                return Err("settings_not_applied");
            }
        }
        if let Some(mode) = change.permission_mode.as_deref() {
            let parsed = RunMode::parse(mode).ok_or("settings_not_applied")?;
            if self.mode.tightens_to(parsed) {
                match self.invalidate_open(false).await {
                    Ok(closed) => {
                        for request_id in closed {
                            self.events.push_back(AdapterEvent::RequestClosed {
                                request_id,
                                reason: "mode_changed".into(),
                            });
                        }
                    }
                    Err(_) => {
                        self.stop_process();
                        return Err("settings_not_applied");
                    }
                }
            }
            let generation = self
                .write_control(parsed)
                .map_err(|_| "settings_not_applied")?;
            self.control_generation = generation;
            self.invalidate_live_catalog();
            self.mode = parsed;
            self.gate.set_policy(parsed, generation);
            if let Some(translator) = self.translator.as_mut() {
                translator.set_mode(parsed);
            }
        }
        if let Some(change_instructions) = change.instructions.as_ref() {
            let applied = self
                .spec
                .as_ref()
                .map(|spec| &spec.instructions)
                .is_some_and(|current| current.same_effect(change_instructions));
            if !applied {
                self.restart_for_instructions(change, group).await?;
                if self.native_go.is_some() {
                    let model = change.model.as_deref().unwrap_or(&self.model);
                    if !self.model_allowed(model) {
                        return Err(go_profile::MODEL_DISALLOWED);
                    }
                    if let Some(effort) = change.effort.as_deref()
                        && !self.native_effort_allowed(model, effort)
                    {
                        return Err("settings_not_applied");
                    }
                }
            }
        }
        let requested_model = change.model.clone().filter(|model| !model.is_empty());
        let requested_effort = change.effort.clone().filter(|effort| !effort.is_empty());
        let target_model = requested_model.unwrap_or_else(|| self.model.clone());
        let target_effort = requested_effort
            .clone()
            .unwrap_or_else(|| self.effort.clone());
        let model_moved = !target_model.is_empty() && target_model != self.model;
        let effort_moved = requested_effort
            .as_deref()
            .is_some_and(|effort| effort != self.effort);
        if !model_moved && !effort_moved {
            return Ok(());
        }
        let previous_model = self.model.clone();
        let previous_effort = self.effort.clone();
        let previous_images = self.model_images;
        if model_moved {
            let Some((provider, model_id)) = Self::split_model(&target_model) else {
                return Err("settings_not_applied");
            };
            let provider = provider.to_owned();
            let model_id = model_id.to_owned();
            match self
                .request(
                    "set_model",
                    json!({"provider": provider, "modelId": model_id}),
                )
                .await
            {
                Ok(_) => {}
                Err(rpc::RpcError::Refused(_)) => {
                    let _ = self
                        .recover_named_switch(&previous_model, &previous_effort, previous_images)
                        .await;
                    return Err("settings_not_applied");
                }
                Err(_) => {
                    self.fail_named_switch_closed();
                    return Err("settings_not_applied");
                }
            }
        }
        if !target_effort.is_empty() && (model_moved || effort_moved) {
            match self
                .request("set_thinking_level", json!({"level": target_effort}))
                .await
            {
                Ok(_) => {}
                Err(rpc::RpcError::Refused(_)) => {
                    let _ = self
                        .recover_named_switch(&previous_model, &previous_effort, previous_images)
                        .await;
                    return Err("settings_not_applied");
                }
                Err(_) => {
                    self.fail_named_switch_closed();
                    return Err("settings_not_applied");
                }
            }
        }
        match self
            .prove_named_state(&target_model, requested_effort.as_deref())
            .await
        {
            Ok(state) => {
                self.commit_proven_named_state(
                    &target_model,
                    &target_effort,
                    previous_images,
                    &state,
                );
                Ok(())
            }
            Err(reason) => {
                let _ = self
                    .recover_named_switch(&previous_model, &previous_effort, previous_images)
                    .await;
                Err(reason)
            }
        }
    }

    async fn apply_settings_inner(
        &mut self,
        change: Option<&SettingsChange>,
        group: &dyn Containment,
    ) -> Result<(), &'static str> {
        let Some(change) = change else {
            return Ok(());
        };
        if let Some(binding) = &self.go_profile
            && let Some(model) = change.model.as_deref()
            && !binding.allows_model(model)
        {
            return Err(go_profile::MODEL_DISALLOWED);
        }
        if let Some(mode) = change.permission_mode.as_deref() {
            let parsed = RunMode::parse(mode).ok_or("settings_not_applied")?;
            if self.mode.tightens_to(parsed) {
                match self.invalidate_open(false).await {
                    Ok(closed) => {
                        for request_id in closed {
                            self.events.push_back(AdapterEvent::RequestClosed {
                                request_id,
                                reason: "mode_changed".into(),
                            });
                        }
                    }
                    Err(_) => {
                        self.stop_process();
                        return Err("settings_not_applied");
                    }
                }
            }
            let generation = self
                .write_control(parsed)
                .map_err(|_| "settings_not_applied")?;
            self.control_generation = generation;
            // Смена политики — новое поколение: прежний снимок каталога её
            // уже не описывает, даже если готовый ответ ждёт забора.
            self.invalidate_live_catalog();
            self.mode = parsed;
            self.gate.set_policy(parsed, generation);
            if let Some(translator) = self.translator.as_mut() {
                translator.set_mode(parsed);
            }
        }
        if let Some(change_instructions) = change.instructions.as_ref() {
            let applied = self
                .spec
                .as_ref()
                .map(|spec| &spec.instructions)
                .is_some_and(|current| current.same_effect(change_instructions));
            if !applied {
                self.restart_for_instructions(change, group).await?;
            }
        }
        let model = change.model.clone().unwrap_or_else(|| self.model.clone());
        let effort = change.effort.clone().unwrap_or_else(|| self.effort.clone());
        let model_moved = !model.is_empty() && model != self.model;
        if model_moved {
            let (provider, model_id) = Self::split_model(&model).ok_or("settings_not_applied")?;
            let provider = provider.to_owned();
            let model_id = model_id.to_owned();
            let applied = self
                .request(
                    "set_model",
                    json!({"provider": provider, "modelId": model_id}),
                )
                .await;
            match applied {
                Ok(reply) => {
                    let returned = Self::returned_model(&reply);
                    let got = format!(
                        "{}/{}",
                        returned
                            .get("provider")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        returned.get("id").and_then(Value::as_str).unwrap_or(""),
                    );
                    if got != model {
                        return Err("settings_not_applied");
                    }
                    self.model = model.clone();
                    self.model_images = Self::images_of_model(returned);
                    if let Some(translator) = self.translator.as_mut() {
                        translator.set_model(&model);
                    }
                }
                // Живой реестр снят при старте процесса. Явно запрошенная модель,
                // появившаяся в models.json позже, требует нового процесса.
                // Успешный перезапуск уже сверил финальное состояние внутри
                // запуска и записал подтверждённую модель в кэш: вторая
                // проверка после `CliRestarted` оставила бы ложный кэш при
                // несовпадении.
                Err(rpc::RpcError::Refused(refusal)) if Self::model_missing(&refusal, &model) => {
                    self.restart_for_model(&model, &effort, group).await?;
                }
                Err(_) => return Err("settings_not_applied"),
            }
        }
        if !effort.is_empty() && (effort != self.effort || model_moved) {
            self.request("set_thinking_level", json!({"level": effort}))
                .await
                .map_err(|_| "settings_not_applied")?;
            let state = self.get_state().await.map_err(|_| "settings_not_applied")?;
            let effective = state
                .get("thinkingLevel")
                .and_then(Value::as_str)
                .unwrap_or(&effort);
            if effective != effort {
                self.warning(format!(
                    "Pi принял уровень рассуждений «{effective}» вместо «{effort}»."
                ));
            }
            self.effort = effective.to_owned();
        }
        Ok(())
    }

    fn warning(&mut self, text: String) {
        let block_id = Uuid::now_v7();
        self.events.push_back(AdapterEvent::BlockStarted {
            main_assistant_text: false,
            block_id,
            kind: BlockKind::Warning,
            input_command_id: None,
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

    async fn transmit_inner(
        &mut self,
        input: &Transmission,
        attachments: Option<&NativeAttachments>,
        group: &dyn Containment,
    ) -> TransmitOutcome {
        // Новый ввод отравляет удержание прежнего: два доказательства в одном
        // процессе не делят ни ход, ни ответ с тем же положением в канале.
        self.clear_late_prompt();
        // Доказательство прежнего хода новому вводу не достаётся.
        self.clear_settled_candidate();
        // Настройки ввода могут сменить модель ещё до отправки prompt.
        self.context_request = None;
        let previous_model_for_switch = self.model.clone();
        let previous_effort_for_switch = self.effort.clone();
        let previous_images_for_switch = self.model_images;
        if let Err(reason) = self.apply_settings(input.settings.as_ref(), group).await {
            return TransmitOutcome::Rejected(reason.into());
        }
        let named_go = self.is_named_go();
        let frame = match attachments {
            Some(attachments) => {
                input::native_frame(input, self.attach_images(), attachments).await
            }
            None => input::prompt_frame(input, self.attach_images()),
        };
        let body = match frame {
            Ok(body) => body,
            Err(reason) => {
                if named_go
                    && (self.model != previous_model_for_switch
                        || self.effort != previous_effort_for_switch)
                {
                    let _ = self
                        .recover_named_switch(
                            &previous_model_for_switch,
                            &previous_effort_for_switch,
                            previous_images_for_switch,
                        )
                        .await;
                }
                return TransmitOutcome::Rejected(reason.into());
            }
        };
        if let Err(reason) = self.revalidate_native_pin().await {
            // До этого места модель уже могла измениться. Профиль больше
            // не доказывает право даже на RPC отката; закрываем процесс
            // до того, как следующий ввод сможет уйти под старой привязкой.
            if self.model != previous_model_for_switch
                || self.effort != previous_effort_for_switch
                || self.model_images != previous_images_for_switch
            {
                self.fail_named_switch_closed();
            }
            return TransmitOutcome::Rejected(reason.into());
        }
        // Применение настроек могло перезапустить Pi и начать новый замер.
        self.context_request = None;
        let id = input::proof_id(input.command_id, input.attempt);
        // Имя команды берётся из отправляемого кадра, а не из исходного текста:
        // вложения меняют текст, и именно кадр увидит Pi.
        let watch = command_extension_path(&input::visible_text(&body));
        // Курсор перед ходом берётся до передачи, только для обычного
        // принятого текста: сбой курсора не мешает самой передаче.
        self.settled_pending = self.prepare_settled_pending(input, &body);
        self.settled_inputs_sent = true;
        if let Some(translator) = self.translator.as_mut() {
            translator.begin_run(input.command_id);
        }
        let outcome = match self.request_prompt(&id, body, watch.as_deref()).await {
            Ok((reply, command_failed)) => {
                let disposition = reply
                    .get("disposition")
                    .and_then(Value::as_str)
                    .unwrap_or("started");
                match disposition {
                    "started" => {
                        self.running = true;
                        TransmitOutcome::Accepted(Proof {
                            command_id: input.command_id,
                            kind: "pi_prompt_started",
                        })
                    }
                    "handled" => {
                        self.settled_pending = None;
                        self.running = false;
                        // Отказ команды виден только когда пришёл до ответа на
                        // этот самый `prompt`: приём всё равно подтверждён,
                        // поэтому не отказ и не повтор, а один конец хода.
                        let events = match self.translator.as_mut() {
                            Some(translator) if command_failed => {
                                translator.handled_failed(input.command_id)
                            }
                            Some(translator) => translator.handled(input.command_id),
                            None => Vec::new(),
                        };
                        for event in events {
                            if matches!(event, AdapterEvent::RunFinished { .. }) {
                                self.push_run_finished(event, true);
                            } else {
                                self.events.push_back(event);
                            }
                        }
                        TransmitOutcome::Accepted(Proof {
                            command_id: input.command_id,
                            kind: "pi_prompt_handled",
                        })
                    }
                    "queued" => {
                        self.settled_pending = None;
                        self.running = true;
                        self.diagnostic("prompt_queued", false);
                        TransmitOutcome::Accepted(Proof {
                            command_id: input.command_id,
                            kind: "pi_prompt_queued",
                        })
                    }
                    _ => {
                        self.settled_pending = None;
                        if let Some(translator) = self.translator.as_mut() {
                            translator.abandon_run();
                        }
                        if named_go {
                            // Ответ с неизвестным disposition не доказывает
                            // отсутствие передачи: не откатываем модель и не
                            // повторяем ввод, оставляя исход неопределённым.
                            TransmitOutcome::Undetermined
                        } else {
                            TransmitOutcome::Rejected("pi_disposition_unknown".into())
                        }
                    }
                }
            }
            Err(rpc::RpcError::Refused(text)) => {
                self.settled_pending = None;
                if let Some(translator) = self.translator.as_mut() {
                    translator.abandon_run();
                }
                TransmitOutcome::Rejected(text)
            }
            Err(rpc::RpcError::Timeout(command_failed)) => {
                // Приём не подтверждён в срок: доказательство границы не
                // строится, даже если запоздалый ответ позже подтвердит приём.
                self.settled_pending = None;
                // Кадр `prompt` уже полностью записан: срок ждёт только ответ,
                // а ошибки записи и закрытие канала сюда не попадают. Ввод мог
                // быть принят, но живого доказательства пока нет; исходный ход
                // остаётся открытым у переводчика, и ровно его запоздалый ответ
                // по точному id сможет доказать приём до конца этого хода.
                self.running = true;
                let still_open = self.finishing.is_none()
                    && self
                        .translator
                        .as_ref()
                        .is_some_and(|translator| translator.command() == Some(input.command_id));
                if still_open {
                    self.late_prompt = Some(LatePrompt {
                        proof_id: id.clone(),
                        command_id: input.command_id,
                        attempt: input.attempt,
                        command_failed,
                    });
                    if let Some(proc) = self.proc.as_mut() {
                        proc.channel()
                            .retain_late_prompt(&id, watch.as_deref(), command_failed);
                    }
                }
                TransmitOutcome::Undetermined
            }
            Err(_) => {
                self.settled_pending = None;
                if let Some(translator) = self.translator.as_mut() {
                    translator.abandon_run();
                }
                TransmitOutcome::Undetermined
            }
        };
        if named_go
            && matches!(&outcome, TransmitOutcome::Rejected(_))
            && (self.model != previous_model_for_switch
                || self.effort != previous_effort_for_switch)
        {
            let restored = self
                .recover_named_switch(
                    &previous_model_for_switch,
                    &previous_effort_for_switch,
                    previous_images_for_switch,
                )
                .await;
            if !restored {
                return TransmitOutcome::Rejected("settings_not_applied".into());
            }
        }
        outcome
    }

    /// Кандидат доказательства перед передачей: только покойный процесс с
    /// верным стартовым свидетелем, обычный текст без вложений, картинок,
    /// команды и смены настроек, и курсор закреплённого файла под дескриптором
    /// корня. Любой сбой означает «без доказательства», а не отказ передаче.
    fn prepare_settled_pending(
        &self,
        input: &Transmission,
        body: &Value,
    ) -> Option<SettledPending> {
        if !self.settled_opt_in {
            return None;
        }
        let runtime = self.settled_runtime.as_ref()?;
        if runtime.poisoned
            || !runtime.fresh_spawn
            || runtime.version != settled::SETTLED_VERSION
            || runtime.cwd.is_empty()
        {
            return None;
        }
        // Живой процесс обязан быть тем, кого назвал свидетель; без процесса
        // передача всё равно не уходит (`transmit` это запрещает раньше).
        if let Some(proc) = self.proc.as_ref()
            && proc.pid != runtime.pid
        {
            return None;
        }
        if self.running
            || self.finishing.is_some()
            || self.compacting
            || self.manual_compact.is_some()
            || self.aborting.load(Ordering::Relaxed)
            || self.gate.has_open()
        {
            return None;
        }
        if input.settings.is_some() || !input.files.is_empty() || body.get("images").is_some() {
            return None;
        }
        let visible = input::visible_text(body);
        if visible.is_empty() || command_extension_path(&visible).is_some() {
            return None;
        }
        let spec = self.spec.as_ref()?;
        let pinned_text = self.translator.as_ref()?.session().to_owned();
        let pinned_path = PathBuf::from(&pinned_text);
        let session_id = session_id_from_path(&pinned_path)?;
        // Корень доверия — из данных запуска адаптера (только свежее создание):
        // ответ Pi обязан лечь прямым ребёнком именно туда, иначе кандидат
        // не готовится вовсе.
        let root = runtime.creator_root.clone();
        if pinned_path.parent() != Some(root.as_path()) {
            return None;
        }
        // Стартовый свидетель обязан называть тот же процесс, файл, сессию и
        // фактический каталог, что известны адаптеру из собственного запуска.
        let start = runtime.start_witness.as_ref()?;
        if start.kind != WitnessKind::Start
            || start.is_refused()
            || start.bound_mismatch()
            || !start.counts_agree()
            || start.nonce() != runtime.nonce
            || start.pid() != runtime.pid
            || start.session_id() != session_id
            || start.session_file() != pinned_text
            || start.cwd() != runtime.cwd
        {
            return None;
        }
        let expectation = PinnedSessionExpectation {
            session_root: &root,
            pinned_session_path: &pinned_path,
            session_id: &session_id,
            cwd: &runtime.cwd,
        };
        let facts = FreshSpawnFacts {
            fresh_process: runtime.fresh_spawn,
            resumed: !runtime.fresh_spawn,
            forked: spec.fork.is_some(),
            earlier_input_sent: self.settled_inputs_sent,
        };
        let fresh_proof = FreshProcessProof::new(&session_id, facts);
        let cursor = capture_pre_turn_cursor(&expectation, Some(&fresh_proof)).ok()?;
        Some(SettledPending {
            binding: SettledBinding::new(
                spec.execution_id,
                spec.generation,
                runtime.process_epoch,
                runtime.nonce.clone(),
                runtime.pid,
                runtime.start_ticks,
                runtime.version,
                root,
                pinned_path,
                session_id,
                runtime.cwd.clone(),
            ),
            cursor,
            fingerprint: user_input_fingerprint(&visible),
            command_id: input.command_id,
            attempt: input.attempt,
            spoiled: false,
            agent_starts: 0,
            settled_witness: None,
        })
    }

    /// Запрос после готовности или сжатия живёт до первого ответа либо смены
    /// контекста. Отдельный id не позволяет старому ответу закрыть новый замер.
    fn request_context(&mut self) {
        let id = format!("canterlot_context_{}", Uuid::now_v7());
        self.context_request = self
            .write_request(&id, "get_session_stats", json!({}))
            .ok()
            .map(|()| id);
    }

    /// Числа контекста из ответа `get_session_stats`; нет полей — нули, как и
    /// при отказе или сроке.
    fn stats_of(data: &Value) -> (u64, u64) {
        let tokens = data
            .pointer("/contextUsage/tokens")
            .and_then(Value::as_u64)
            .filter(|value| i64::try_from(*value).is_ok())
            .unwrap_or(0);
        let window = data
            .pointer("/contextUsage/contextWindow")
            .and_then(Value::as_u64)
            .filter(|value| i64::try_from(*value).is_ok())
            .unwrap_or(0);
        (tokens, window)
    }

    /// Запрос без ожидания ответа: кадр ложится в буфер канала, ответ придёт
    /// обычным кадром. Нужен там, где ждать нельзя — отмена будущего не должна
    /// уносить отправленный запрос вместе с его смыслом.
    fn write_request(&mut self, id: &str, kind: &str, body: Value) -> io::Result<()> {
        let Value::Object(mut fields) = body else {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        };
        fields.insert("id".into(), Value::String(id.to_owned()));
        fields.insert("type".into(), Value::String(kind.to_owned()));
        let Some(proc) = self.proc.as_mut() else {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        };
        proc.channel().write_raw(&Value::Object(fields))
    }

    /// Срок конца хода от текущего момента: единственный источник этого
    /// момента для окна конца хода.
    fn finishing_deadline(&self) -> Instant {
        Instant::now() + self.deadline
    }

    /// Начать конец хода: запросить статистику и запомнить, что `RunFinished`
    /// ещё не отдан. Ответ придёт кадром в `next_event`; срок обрывает ожидание.
    fn begin_finishing(
        &mut self,
        input_command_id: Uuid,
        usage: Vec<ModelUsage>,
        end: RunEnd,
        error_category: Option<&'static str>,
    ) {
        // Конец исходного хода закрывает удержание: доказательство после
        // него ход не переоткрывает.
        self.clear_late_prompt();
        // Незакрытый прошлый конец не должен зависнуть: отдаём его без чисел.
        if self.finishing.is_some() {
            self.finish_run(0, 0, true, false);
        }
        self.context_request = None;
        let stats_id = format!("canterlot_stats_{}", self.stats_seq);
        self.stats_seq += 1;
        let deadline = self.finishing_deadline();
        let (settled, settled_closed) =
            self.take_settled_for_finishing(input_command_id, end, error_category, deadline);
        self.finishing = Some(Finishing {
            input_command_id,
            usage,
            end,
            error_category,
            stats_id: stats_id.clone(),
            deadline,
            stats_result: None,
            settled,
            settled_closed,
            settled_verify_rx: None,
            settled_verify_task: None,
            settled_ready: None,
        });
        if self
            .write_request(&stats_id, "get_session_stats", json!({}))
            .is_err()
        {
            // Канал в Pi закрыт: следом придёт выход процесса, готовности нет.
            self.finish_run(0, 0, false, false);
        }
    }

    /// Отдать ждущий `RunFinished` ровно один раз; `tokens`/`window` — числа
    /// контекста из ответа или нули, если ответа нет. `ready` ложно, когда
    /// процесс уходит: готовность к вводу тогда не наступает. `publish`
    /// разрешает публикацию готового доказательства: только обычный финиш
    /// со статистикой внутри абсолютного срока; срок, вынужденный финиш и
    /// уход процесса доказательство всегда сбрасывают.
    fn finish_run(
        &mut self,
        context_tokens: u64,
        context_window_tokens: u64,
        ready: bool,
        publish: bool,
    ) {
        self.clear_late_prompt();
        let Some(mut finishing) = self.finishing.take() else {
            return;
        };
        if let Some(task) = finishing.settled_verify_task.take() {
            task.abort();
        }
        if let Some(active) = finishing.settled.take()
            && let Some(task) = active.task
        {
            task.abort();
        }
        // Доказательство публикуется только сейчас, в момент фактического
        // успешного `RunFinished`, только по обычному финишу внутри
        // абсолютного срока, только для этой команды и только если живой
        // процесс всё ещё тот.
        let publishing = publish
            && ready
            && Instant::now() <= finishing.deadline
            && finishing.end == RunEnd::Completed
            && finishing.settled_ready.as_ref().is_some_and(|evidence| {
                evidence.command_id() == finishing.input_command_id
                    && self.settled_matches_runtime(evidence)
            });
        if publishing && let Some(evidence) = finishing.settled_ready.take() {
            self.settled_evidence
                .insert(evidence.command_id(), evidence);
        }
        // Пришедшие кадром числа важнее нулей вызывающего: статистика могла
        // прийти, пока ждали подтверждения свидетеля.
        let (context_tokens, context_window_tokens) = finishing
            .stats_result
            .unwrap_or((context_tokens, context_window_tokens));
        self.push_run_finished(
            AdapterEvent::RunFinished {
                input_command_id: finishing.input_command_id,
                usage: finishing.usage,
                context_tokens,
                context_window_tokens,
                end: finishing.end,
                error_category: finishing.error_category,
            },
            ready,
        );
    }

    /// Конец хода и готовность к вводу кладутся в очередь вместе и без ожиданий:
    /// супервизор передаёт следующий ввод только после `AwaitingInput`, и без
    /// неё второй ввод навсегда остаётся на машине.
    fn push_run_finished(&mut self, finished: AdapterEvent, ready: bool) {
        self.events.push_back(finished);
        if ready {
            self.events.push_back(AdapterEvent::Phase {
                phase: Phase::AwaitingInput,
                tool_name: None,
                summary: None,
            });
        }
    }

    /// Отдать конец хода, если статистика уже есть и ожидание свидетеля
    /// закрыто: числа лишь запоминаются кадром, срок остаётся прежним.
    fn maybe_finish_run(&mut self) {
        if let Some(finishing) = self.finishing.as_ref()
            && finishing.settled.is_none()
            && finishing.settled_closed
            && let Some((tokens, window)) = finishing.stats_result
        {
            self.finish_run(tokens, window, true, true);
        }
    }

    fn close_settled_finishing(&mut self) {
        self.abandon_settled_finishing();
        self.maybe_finish_run();
    }

    /// Живой процесс и запуск всё ещё те, что названы в доказательстве:
    /// ненулевые pid и время старта, эпоха, исполнение и поколение, а в
    /// продукции — ещё и фактическая живость процесса с теми же тиками
    /// старта из `/proc`. Отсутствующий или умерший процесс — всегда отказ.
    /// Синтетическая идентичность существует только в тестовой сборке.
    fn settled_matches_runtime(&self, evidence: &SettledSourceEvidence) -> bool {
        if evidence.pid() == 0 || evidence.start_ticks() == 0 {
            return false;
        }
        let Some(runtime) = self.settled_runtime.as_ref() else {
            return false;
        };
        if runtime.poisoned
            || runtime.pid == 0
            || runtime.start_ticks == 0
            || evidence.execution_id() != runtime.execution_id
            || evidence.generation() != runtime.generation
            || evidence.process_epoch() != runtime.process_epoch
            || evidence.pid() != runtime.pid
            || evidence.start_ticks() != runtime.start_ticks
            || evidence.nonce() != runtime.nonce
        {
            return false;
        }
        #[cfg(test)]
        if self.settled_synthetic_identity {
            return true;
        }
        let Some(proc) = self.proc.as_ref() else {
            return false;
        };
        if proc.finished()
            || proc.pid != evidence.pid()
            || proc.start_ticks != evidence.start_ticks()
        {
            return false;
        }
        crate::containment::start_ticks(proc.pid).is_ok_and(|ticks| ticks == evidence.start_ticks())
    }

    /// Взять кандидата в окно конца хода: только успешный конец без ошибки,
    /// неиспорченный кандидат и годный устоявшийся свидетель той же
    /// привязки запуска. Тогда сразу уходит первое подтверждение.
    fn take_settled_for_finishing(
        &mut self,
        command_id: Uuid,
        end: RunEnd,
        error_category: Option<&'static str>,
        deadline: Instant,
    ) -> (Option<FinishingSettled>, bool) {
        let Some(mut pending) = self.settled_pending.take() else {
            return (None, true);
        };
        let Some(witness) = pending.settled_witness.take() else {
            return (None, true);
        };
        if pending.command_id != command_id
            || pending.spoiled
            || end != RunEnd::Completed
            || error_category.is_some()
            || !witness.usable_settled()
        {
            return (None, true);
        }
        let Some(runtime) = self.settled_runtime.as_ref() else {
            return (None, true);
        };
        let pinned_text = pending.binding.pinned_path().to_str().unwrap_or_default();
        if witness.nonce() != runtime.nonce
            || witness.pid() != runtime.pid
            || witness.session_id() != pending.binding.session_id()
            || witness.session_file() != pinned_text
            || witness.cwd() != pending.binding.cwd()
            || pending.binding.execution_id() != runtime.execution_id
            || pending.binding.generation() != runtime.generation
            || pending.binding.process_epoch() != runtime.process_epoch
            || pending.binding.start_ticks() != runtime.start_ticks
        {
            return (None, true);
        }
        let req = self.next_settled_req();
        let (task, fail_rx) = self.spawn_settled_confirm(&req, deadline);
        let Some(task) = task else {
            // Нет рантайна, нет времени или нет процесса: окно закрывается
            // сразу, а не держит ход до полного срока.
            return (None, true);
        };
        (
            Some(FinishingSettled {
                pending,
                witness,
                req,
                confirms_seen: 0,
                last_confirm: None,
                task: Some(task),
                fail_rx,
            }),
            false,
        )
    }

    fn next_settled_req(&mut self) -> String {
        match self.settled_runtime.as_mut() {
            Some(runtime) => {
                runtime.confirm_seq += 1;
                format!("s{}", runtime.confirm_seq)
            }
            None => "s0".to_owned(),
        }
    }

    /// Подтверждение по приватному сокету гейта: владеемая задача целиком
    /// ограничена тем же абсолютным сроком конца хода; неудача соединения,
    /// записи, чтения или срока приходит по каналу отказа, чтобы окно
    /// закрылось сразу, а не по полному сроку. Успех канала не шлёт:
    /// подтверждение всё равно придёт кадром через `next_event`.
    fn spawn_settled_confirm(
        &self,
        req: &str,
        deadline: Instant,
    ) -> (Option<tokio::task::JoinHandle<()>>, Option<SettledFailRx>) {
        let Some(runtime) = self.settled_runtime.as_ref() else {
            return (None, None);
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return (None, None);
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return (None, None);
        };
        let (tx, rx) = tokio::sync::mpsc::channel::<()>(1);
        let socket = runtime.socket.clone();
        let nonce = runtime.nonce.clone();
        let req = req.to_owned();
        let task = handle.spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let run = async {
                let mut stream = tokio::net::UnixStream::connect(&socket).await.ok()?;
                let line = format!(
                    "{{\"v\":1,\"op\":\"confirm\",\"nonce\":\"{nonce}\",\"req\":\"{req}\"}}\n"
                );
                stream.write_all(line.as_bytes()).await.ok()?;
                let mut buffer = [0u8; 256];
                stream
                    .read(&mut buffer)
                    .await
                    .ok()
                    .filter(|amount| *amount > 0)?;
                Some(())
            };
            if tokio::time::timeout(remaining, run)
                .await
                .ok()
                .flatten()
                .is_none()
            {
                let _ = tx.send(()).await;
            }
        });
        (Some(task), Some(Arc::new(tokio::sync::Mutex::new(rx))))
    }

    /// Неудача подтверждения закрывает доказательство сразу; ход при этом
    /// завершается обычным путём, как только будет статистика или срок.
    fn on_settled_confirm_failed(&mut self) {
        self.abandon_settled_finishing();
        self.maybe_finish_run();
    }

    /// Исход фоновой сверки с файлом: доказательство удерживается готовым до
    /// фактического `RunFinished` и только в пределах абсолютного срока.
    fn on_settled_verify_outcome(&mut self, outcome: Option<SettledSourceEvidence>) {
        let Some(deadline) = self.finishing.as_ref().map(|finishing| finishing.deadline) else {
            return;
        };
        let within = Instant::now() <= deadline;
        let ready = outcome.filter(|evidence| within && self.settled_matches_runtime(evidence));
        if let Some(finishing) = self.finishing.as_mut() {
            finishing.settled_verify_rx = None;
            if let Some(task) = finishing.settled_verify_task.take() {
                task.abort();
            }
            finishing.settled_ready = ready;
            finishing.settled_closed = true;
        }
        self.maybe_finish_run();
    }

    fn observe_settled_status(&mut self, text: &str) {
        if !self.settled_opt_in {
            return;
        }
        match settled::parse_witness(text) {
            Some(witness) => self.on_settled_witness(witness),
            None => self.spoil_settled(),
        }
    }

    /// Маршрутизация свидетелей по монотонному номеру процесса. Повтор,
    /// откат номера или новый старт после ввода отравляют доказательство;
    /// сам ход при этом не трогается.
    fn on_settled_witness(&mut self, witness: Witness) {
        let stale = match self.settled_runtime.as_ref() {
            None => return,
            Some(runtime) => runtime.poisoned || witness.seq <= runtime.last_seq,
        };
        if stale {
            if let Some(runtime) = self.settled_runtime.as_mut() {
                runtime.poisoned = true;
            }
            self.spoil_settled();
            return;
        }
        if let Some(runtime) = self.settled_runtime.as_mut() {
            runtime.last_seq = witness.seq;
        }
        match witness.kind {
            WitnessKind::Start => {
                let poison = self
                    .settled_runtime
                    .as_ref()
                    .is_none_or(|runtime| runtime.start_witness.is_some())
                    || self.settled_inputs_sent
                    || self.settled_pending.is_some();
                if poison {
                    if let Some(runtime) = self.settled_runtime.as_mut() {
                        runtime.poisoned = true;
                    }
                    self.spoil_settled();
                    return;
                }
                if let Some(runtime) = self.settled_runtime.as_mut() {
                    runtime.start_witness = Some(witness);
                }
            }
            WitnessKind::Settled => {
                if self.finishing.is_some() {
                    // Запоздалое после `agent_settled`: окно уже закрыто.
                    self.spoil_settled();
                    return;
                }
                if let Some(pending) = self.settled_pending.as_mut() {
                    if pending.settled_witness.is_some() {
                        pending.spoiled = true;
                    } else {
                        pending.settled_witness = Some(witness);
                    }
                }
            }
            WitnessKind::Confirm => {
                enum ConfirmStep {
                    First,
                    Second,
                    Reject,
                }
                let step = {
                    let Some(finishing) = self.finishing.as_ref() else {
                        return;
                    };
                    let Some(active) = finishing.settled.as_ref() else {
                        return;
                    };
                    let matches = witness.req() == Some(active.req.as_str())
                        && witness.usable_settled()
                        && witness.core_matches(&active.witness)
                        && witness.seq > active.witness.seq;
                    if !matches {
                        ConfirmStep::Reject
                    } else if active.confirms_seen == 0 {
                        ConfirmStep::First
                    } else {
                        ConfirmStep::Second
                    }
                };
                match step {
                    ConfirmStep::Reject => self.close_settled_finishing(),
                    ConfirmStep::First => {
                        let deadline = self.finishing.as_ref().map(|f| f.deadline);
                        let req = self.next_settled_req();
                        let spawned = deadline.and_then(|deadline| {
                            let (task, fail_rx) = self.spawn_settled_confirm(&req, deadline);
                            task.map(|task| (task, fail_rx))
                        });
                        match spawned {
                            Some((task, fail_rx)) => {
                                if let Some(finishing) = self.finishing.as_mut()
                                    && let Some(active) = finishing.settled.as_mut()
                                {
                                    if let Some(old) = active.task.take() {
                                        old.abort();
                                    }
                                    active.task = Some(task);
                                    active.fail_rx = fail_rx;
                                    active.confirms_seen = 1;
                                    active.last_confirm = Some(witness);
                                    active.req = req.clone();
                                }
                            }
                            None => self.close_settled_finishing(),
                        }
                    }
                    ConfirmStep::Second => {
                        let active = self
                            .finishing
                            .as_mut()
                            .and_then(|finishing| finishing.settled.take());
                        if let Some(active) = active {
                            self.spawn_settled_verify(active, witness);
                        }
                    }
                }
            }
        }
    }

    /// Финальная сверка после двух подтверждений — вне насоса адаптера:
    /// блокирующая задача читает файл по правилам захвата дважды, сверяет
    /// свидетеля с телом без заголовка и возвращает исход по каналу. Срок
    /// проверяется после процессорной работы внутри задачи и ещё раз при
    /// приёме исхода; задача подтверждения при этом уже не нужна.
    fn spawn_settled_verify(&mut self, active: FinishingSettled, confirm: Witness) {
        let FinishingSettled {
            pending,
            witness,
            task,
            ..
        } = active;
        if let Some(task) = task {
            task.abort();
        }
        let Some(deadline) = self.finishing.as_ref().map(|f| f.deadline) else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.close_settled_finishing();
            return;
        };
        let SettledPending {
            binding,
            cursor,
            fingerprint,
            command_id,
            attempt,
            ..
        } = pending;
        let (tx, rx) = tokio::sync::mpsc::channel::<Option<SettledSourceEvidence>>(1);
        let blocking = handle.spawn_blocking(move || -> Option<SettledSourceEvidence> {
            let expectation = PinnedSessionExpectation {
                session_root: binding.session_root(),
                pinned_session_path: binding.pinned_path(),
                session_id: binding.session_id(),
                cwd: binding.cwd(),
            };
            let file = verify_settled_after_turn(&cursor, &expectation, fingerprint).ok()?;
            confirm_settled_file(&file, &expectation).ok()?;
            if Instant::now() > deadline {
                return None;
            }
            let evidence = settled::complete(
                binding,
                command_id,
                attempt,
                fingerprint,
                &witness,
                &confirm,
                file,
            )?;
            if Instant::now() > deadline {
                return None;
            }
            Some(evidence)
        });
        let forwarder = handle.spawn(async move {
            let outcome = blocking.await.ok().flatten();
            let _ = tx.send(outcome).await;
        });
        if let Some(finishing) = self.finishing.as_mut() {
            finishing.settled_verify_rx = Some(Arc::new(tokio::sync::Mutex::new(rx)));
            finishing.settled_verify_task = Some(forwarder);
        }
    }

    /// События хода вне обычного текстового сценария: инструменты, сжатие,
    /// повторы, а также второй старт или сообщение после устоявшегося
    /// свидетеля (отложенное действие) портят доказательство.
    fn observe_settled_run_frame(&mut self, frame: &Value) {
        let kind = frame.get("type").and_then(Value::as_str);
        if self.finishing.is_some() {
            if matches!(
                kind,
                Some(
                    "agent_start"
                        | "message_start"
                        | "tool_execution_start"
                        | "compaction_start"
                        | "compaction_end"
                        | "auto_retry_start"
                        | "auto_retry_end"
                )
            ) {
                self.spoil_settled();
            }
            return;
        }
        let Some(pending) = self.settled_pending.as_mut() else {
            return;
        };
        match kind {
            Some(
                "tool_execution_start"
                | "compaction_start"
                | "compaction_end"
                | "auto_retry_start"
                | "auto_retry_end",
            ) => pending.spoiled = true,
            Some("agent_start") => {
                pending.agent_starts += 1;
                if pending.agent_starts > 1 || pending.settled_witness.is_some() {
                    pending.spoiled = true;
                }
            }
            Some("message_start") if pending.settled_witness.is_some() => {
                pending.spoiled = true;
            }
            _ => {}
        }
    }

    /// Разобрать кадр целиком синхронно: всё, что нужно пережить отмену
    /// `next_event`, лежит в `self` или в буфере канала, а не в локальных
    /// переменных будущего. Ответы на диалоги только буферизуются: ближайший
    /// `flush`/`next_event` отправит их, и отмена ничего не потеряет.
    fn handle_frame(&mut self, frame: Value) {
        // Свидетель gated ключом статуса: без opt-in таких кадров не бывает,
        // а при opt-in кадр уходит свидетелю и переводчика не касается.
        if frame.get("type").and_then(Value::as_str) == Some("extension_ui_request")
            && frame.get("method").and_then(Value::as_str) == Some("setStatus")
            && frame.get("statusKey").and_then(Value::as_str) == Some(SETTLED_STATUS_KEY)
        {
            if self.settled_opt_in {
                match frame.get("statusText").and_then(Value::as_str) {
                    Some(text) => self.observe_settled_status(text),
                    None => self.spoil_settled(),
                }
            }
            return;
        }
        self.observe_settled_run_frame(&frame);
        // Начало хода или сжатия делает снимок каталога чужим раньше любого
        // ответа сервера: ожидание получает временный отказ сразу.
        if matches!(
            frame.get("type").and_then(Value::as_str),
            Some("agent_start" | "message_start" | "compaction_start" | "auto_retry_start")
        ) {
            self.invalidate_live_catalog();
            self.context_request = None;
        }
        let kind = frame.get("type").and_then(Value::as_str);
        if kind == Some("response") {
            self.on_response(frame);
            return;
        }
        if kind == Some("extension_ui_request") {
            if let Some((runtime, seq)) = Self::runtime_status(&frame) {
                self.observe_runtime(runtime, seq);
                return;
            }
            let nonce = self.gate.nonce().to_owned();
            if let Some(notice) = mcp::parse_tools_status(&frame, &nonce) {
                self.observe_mcp_tools(notice);
                return;
            }
            match gate::classify(&frame, &nonce) {
                UiFrame::Notice(notice) => {
                    if !self.gate.belongs(&notice.runtime) {
                        return;
                    }
                    // Уведомление гейта значит вызов инструмента: обычный
                    // текстовый ход этим уже не является.
                    self.spoil_settled();
                    let events = match self.translator.as_mut() {
                        Some(translator) => translator.on_gate_notice(&notice),
                        None => Vec::new(),
                    };
                    let action = self.gate.on_notice(&notice);
                    self.absorb(events);
                    if let NoticeAction::Open(request_id) = action {
                        let payload = gate::permission_payload(&notice);
                        self.events.push_back(AdapterEvent::RequestOpened {
                            request_id,
                            kind: "permission".into(),
                            payload,
                        });
                        self.events.push_back(AdapterEvent::Phase {
                            phase: Phase::AwaitingPermission,
                            tool_name: None,
                            summary: None,
                        });
                    }
                    return;
                }
                UiFrame::Decision(ack) => {
                    if !self.gate.belongs(&ack.runtime) {
                        return;
                    }
                    let decision = ack.clone();
                    // Отказ помечает вызов только после проверки гейта: чужая
                    // или устаревшая квитанция не должна менять новый вызов с
                    // тем же id.
                    if self.gate.on_decision(ack) == AckOutcome::Matched
                        && let Some(translator) = self.translator.as_mut()
                    {
                        translator.on_gate_decision(&decision);
                    }
                    return;
                }
                UiFrame::Confirm { ui_id, notice } => {
                    match self.gate.on_confirm(&notice.tool_call_id, &ui_id, &notice) {
                        ConfirmAction::Attach(_) => {}
                        ConfirmAction::RefuseCancelled => {
                            if !self.queue_dialog_answer(&ui_id, None) {
                                return;
                            }
                        }
                        ConfirmAction::RefuseStale => {
                            if !self.queue_dialog_answer(&ui_id, Some(false)) {
                                return;
                            }
                            if let Some(request_id) =
                                self.gate.request_for_call(&notice.tool_call_id)
                            {
                                self.gate.remove(&request_id);
                                self.events.push_back(AdapterEvent::RequestClosed {
                                    request_id,
                                    reason: "mode_changed".into(),
                                });
                            }
                        }
                        ConfirmAction::Unmatched => {
                            if !self.queue_dialog_answer(&ui_id, Some(false)) {
                                return;
                            }
                            self.diagnostic("gate_confirm_unmatched", false);
                        }
                    }
                    return;
                }
                UiFrame::Question(notice) => {
                    let questions = notice.questions.clone();
                    let action = self.gate.on_question_notice(&notice);
                    if let NoticeAction::Open(request_id) = action {
                        self.events.push_back(AdapterEvent::RequestOpened {
                            request_id,
                            kind: "question".into(),
                            payload: json!({
                                "questions": questions,
                                "tool_use_id": notice.tool_call_id,
                                "agent": "orchestrator",
                            }),
                        });
                        self.events.push_back(AdapterEvent::Phase {
                            phase: Phase::AwaitingAnswer,
                            tool_name: None,
                            summary: None,
                        });
                    }
                    return;
                }
                UiFrame::QuestionAnswer(ack) => {
                    self.gate.on_question_answer(ack);
                    return;
                }
                UiFrame::Todo(notice) => {
                    if !self.gate.belongs(&notice.runtime) {
                        return;
                    }
                    // Список ждёт успешного конца вызова: уведомление само ничего не шлёт.
                    // После начала прерывания новый список не принимается.
                    if !self.aborting.load(Ordering::Relaxed)
                        && !self.gate.aborting()
                        && let Some(translator) = self.translator.as_mut()
                    {
                        translator.on_todo_notice(&notice);
                    }
                    return;
                }
                UiFrame::QuestionDialog { ui_id } => {
                    if self.aborting.load(Ordering::Relaxed) || self.gate.aborting() {
                        if !self.queue_dialog_answer(&ui_id, None) {
                            return;
                        }
                        return;
                    }
                    if self.gate.on_question_dialog(&ui_id).is_none() {
                        // Вопрос закрыли раньше (отказ без владельца), а Pi уже
                        // открыл диалог: ответить отменой, чтобы вызов не висел.
                        if !self.queue_dialog_answer(&ui_id, None) {
                            return;
                        }
                        self.diagnostic("question_dialog_unmatched", false);
                    }
                    return;
                }
                UiFrame::ForeignDialog { ui_id, dialog } => {
                    if self.aborting.load(Ordering::Relaxed) || self.gate.aborting() {
                        if !self.queue_dialog_answer(&ui_id, None) {
                            return;
                        }
                        return;
                    }
                    match gate::foreign_payload(&dialog).and_then(|payload| {
                        self.gate
                            .on_foreign_dialog(&dialog, &payload, &ui_id)
                            .map(|request_id| (request_id, payload))
                    }) {
                        Some((request_id, payload)) => {
                            self.events.push_back(AdapterEvent::RequestOpened {
                                request_id,
                                kind: "question".into(),
                                payload,
                            });
                            self.events.push_back(AdapterEvent::Phase {
                                phase: Phase::AwaitingAnswer,
                                tool_name: None,
                                summary: None,
                            });
                        }
                        None => {
                            if !self.queue_dialog_answer(&ui_id, None) {
                                return;
                            }
                            self.diagnostic("foreign_dialog_refused", false);
                        }
                    }
                    return;
                }
                UiFrame::Other => {}
            }
        }
        if matches!(kind, Some("compaction_start") | Some("compaction_end")) {
            self.observe_compaction_frame(&frame);
        }
        let events = match self.translator.as_mut() {
            Some(translator) => translator.on_frame(&frame),
            None => Vec::new(),
        };
        self.absorb(events);
    }

    /// Запоздалое доказательство просроченного `prompt`, пока исходный ход
    /// ещё открыт. Совпадение только по точному id этого удержания, команде
    /// `prompt`, явному успеху и известному расположению; совпавший, но
    /// неверный кадр удержание отравляет и ничего не доказывает — пауза
    /// «приём не подтверждён» при этом не снимается молча.
    fn try_late_prompt(&mut self, frame: &Value) -> bool {
        let Some(armed) = self.late_prompt.clone() else {
            return false;
        };
        let frame_id = frame.get("id").and_then(Value::as_str);
        if frame_id != Some(armed.proof_id.as_str()) {
            return false;
        }
        let disposition = frame
            .get("data")
            .and_then(|data| data.get("disposition"))
            .and_then(Value::as_str);
        let still_open = self.finishing.is_none()
            && self
                .translator
                .as_ref()
                .is_some_and(|translator| translator.command() == Some(armed.command_id));
        let valid = frame.get("type").and_then(Value::as_str) == Some("response")
            && frame.get("command").and_then(Value::as_str) == Some("prompt")
            && frame.get("success").and_then(Value::as_bool) == Some(true)
            && matches!(disposition, Some("started" | "queued" | "handled"))
            && still_open
            && input::proof_id(armed.command_id, armed.attempt) == armed.proof_id;
        // Отказ команды после удержания канал уже посчитал при приёме кадра;
        // свой флаг добавляет отказ за время исходного ожидания.
        let channel_failed = match self.proc.as_mut() {
            Some(proc) => proc.channel().late_prompt_failed(),
            None => false,
        };
        let command_failed = armed.command_failed || channel_failed;
        self.clear_late_prompt();
        if !valid {
            // Отравлено только доказательство, не владение ходом: переводчик
            // остаётся привязан к команде, и настоящие события Pi (вплоть до
            // `agent_settled`) придут с этим же `command_id`, а не с `nil`.
            // Если явный отказ — последнее событие и больше ничего не
            // придёт, ввод остаётся неподтверждённым как есть: пауза не
            // снимается, успех не синтезируется, повторной отправки нет.
            return true;
        }
        self.events.push_back(AdapterEvent::InputAccepted {
            command_id: armed.command_id,
        });
        match disposition {
            Some("handled") => {
                // Исход решает явная ошибка именно этой команды: за исходное
                // ожидание её принёс срок (`Timeout(bool)`), после удержания
                // канал посчитал её при приёме. Чужие и прежние кадры сюда
                // не попадают ни с той, ни с другой стороны.
                self.running = false;
                let events = match self.translator.as_mut() {
                    Some(translator) if command_failed => {
                        translator.handled_failed(armed.command_id)
                    }
                    Some(translator) => translator.handled(armed.command_id),
                    None => Vec::new(),
                };
                for event in events {
                    if matches!(event, AdapterEvent::RunFinished { .. }) {
                        self.push_run_finished(event, true);
                    } else {
                        self.events.push_back(event);
                    }
                }
            }
            Some("queued") => {
                self.diagnostic("prompt_queued", false);
            }
            _ => {}
        }
        true
    }

    /// Учесть границы сжатия до перевода: первый старт открывает эпизод ленты,
    /// новый ручной старт сбрасывает прежний несвязанный конец, а ручной конец
    /// сравнивается с ответом по идентичности результата.
    fn observe_compaction_frame(&mut self, frame: &Value) {
        match frame.get("type").and_then(Value::as_str) {
            Some("compaction_start") => {
                let manual = frame.get("reason").and_then(Value::as_str) == Some("manual");
                let opened = self.open_compaction.is_none();
                if opened {
                    self.open_compaction = Some(manual);
                }
                if manual && let Some(pending) = self.manual_compact.as_mut() {
                    if opened {
                        pending.started = true;
                        pending.owns_episode = true;
                        pending.ended = None;
                    } else if self.open_compaction == Some(false) {
                        // Автоэпизод уже открыт: ручной старт не становится его владельцем.
                        pending.started = true;
                        pending.owns_episode = false;
                        pending.ended = None;
                    } else if !pending.started {
                        pending.started = true;
                        pending.owns_episode = false;
                        pending.ended = None;
                    }
                }
            }
            Some("compaction_end") => {
                let fact = compaction_end_fact(frame);
                let closed = self.open_compaction.take().is_some();
                if let Some(pending) = self.manual_compact.as_mut() {
                    if closed && pending.owns_episode {
                        pending.owns_episode = false;
                    }
                    if fact.manual {
                        pending.ended = Some(ManualCompactionEnd {
                            ok: fact.ok,
                            identity: fact.identity,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    /// Разобрать ответ на ожидающее ручное сжатие по точному id. Успех требует
    /// валидного `CompactionResult` и совпадения с идентичностью ручного конца;
    /// при старте без конца собственный эпизод закрывается отказом до одного
    /// `Compacted` и с возвратом фазы.
    fn on_manual_compact_response(&mut self, frame: &Value) -> bool {
        let Some(pending) = self.manual_compact.as_ref() else {
            return false;
        };
        if frame.get("id").and_then(Value::as_str) != Some(pending.rpc_id.as_str()) {
            return false;
        }
        let response_identity = if frame.get("type").and_then(Value::as_str) == Some("response")
            && frame.get("command").and_then(Value::as_str) == Some("compact")
            && frame.get("success").and_then(Value::as_bool) == Some(true)
        {
            frame.get("data").and_then(compaction_result_identity)
        } else {
            None
        };
        let started = pending.started;
        let owns_episode = pending.owns_episode;
        let ended = pending.ended;
        let mut ok = response_identity.is_some_and(|identity| {
            ended.is_some_and(|end| end.ok && end.identity == Some(identity))
        });
        if started && ended.is_none() && owns_episode {
            // Ответ закрыл собственный ручной эпизод раньше конца: возвращаем
            // фазу и закрываем его отказом один раз, не трогая чужой эпизод.
            self.compacting = false;
            self.open_compaction = None;
            self.events.push_back(AdapterEvent::Phase {
                phase: Phase::Generating,
                tool_name: None,
                summary: None,
            });
            self.events.push_back(AdapterEvent::CompactionFinished {
                manual: true,
                ok: false,
                pre_tokens: 0,
                post_tokens: 0,
            });
            ok = false;
        }
        self.clear_manual_compact();
        self.events.push_back(AdapterEvent::Compacted { ok });
        true
    }

    /// Ответ на запрос, пришедший без ожидающего `request`: так приходит
    /// статистика сессии и конца хода. Просроченные ответы отбрасываются.
    fn on_response(&mut self, frame: Value) {
        // Ответ живого каталога со своим RPC-идентификатором разбирает его
        // модуль: ни статистику, ни удержание позднего `prompt` он не трогает.
        if self.live_catalog.take_response(&frame) {
            return;
        }
        if self.on_manual_compact_response(&frame) {
            return;
        }
        if self.try_late_prompt(&frame) {
            return;
        }
        let Some(id) = frame.get("id").and_then(Value::as_str) else {
            return;
        };
        let progress = self.context_request.as_deref() == Some(id);
        if !progress && self.finishing.as_ref().is_none_or(|f| f.stats_id != id) {
            return;
        }
        let (tokens, window) = if frame.get("command").and_then(Value::as_str)
            == Some("get_session_stats")
            && frame.get("success").and_then(Value::as_bool) == Some(true)
        {
            Self::stats_of(frame.get("data").unwrap_or(&Value::Null))
        } else {
            (0, 0)
        };
        if progress {
            self.context_request = None;
            // Ноль в ContextProgress гасит расход. Отсутствие ответа не сбрасывает
            // замер, а успешное сжатие уже погасило старый расход в сопровождении.
            if tokens > 0 {
                self.events.push_back(AdapterEvent::ContextProgress {
                    context_tokens: tokens,
                    context_window_tokens: window,
                });
            }
            return;
        }
        // Конец хода ждёт ещё и свидетеля, если кандидат был: числа просто
        // запоминаются, а срок конца хода остаётся прежним.
        if let Some(finishing) = self.finishing.as_mut() {
            finishing.stats_result = Some((tokens, window));
        }
        self.maybe_finish_run();
    }

    /// Разложить события перевода по очереди и закрыть ход, если он кончился.
    fn absorb(&mut self, events: Vec<AdapterEvent>) {
        for event in events {
            match event {
                AdapterEvent::RunFinished {
                    input_command_id,
                    usage,
                    end,
                    error_category,
                    ..
                } => {
                    self.clear_late_prompt();
                    self.running = false;
                    self.compacting = false;
                    self.gate.end_abort();
                    self.aborting.store(false, Ordering::Relaxed);
                    // Числа контекста спросим без ожидания: RunFinished выйдет,
                    // когда ответ придёт кадром, либо по сроку с нулями.
                    self.begin_finishing(input_command_id, usage, end, error_category);
                }
                AdapterEvent::CompactionStarted { manual } => {
                    self.compacting = true;
                    self.events
                        .push_back(AdapterEvent::CompactionStarted { manual });
                }
                AdapterEvent::CompactionFinished {
                    manual,
                    ok,
                    pre_tokens,
                    post_tokens,
                } => {
                    self.compacting = false;
                    self.events.push_back(AdapterEvent::CompactionFinished {
                        manual,
                        ok,
                        pre_tokens,
                        post_tokens,
                    });
                    self.context_request = None;
                    if ok {
                        self.request_context();
                    }
                }
                other => self.events.push_back(other),
            }
        }
        // Вызов исполнился без решения гейта: останавливаем ход. Карточка уже
        // вышла без пометки разрешения. Итог внутреннего прерывания не читает
        // никто, поэтому его кадры только буферизуются.
        if self
            .translator
            .as_mut()
            .and_then(Translator::take_protocol_violation)
            .is_some()
            && !self.gate.aborting()
        {
            self.interrupt_now();
        }
    }

    /// Кадр ответа на диалог; `None` в `confirmed` — отмена, иначе явное да/нет.
    fn write_dialog_answer(&mut self, id: &str, confirmed: Option<bool>) -> io::Result<()> {
        let frame = match confirmed {
            Some(confirmed) => json!({
                "type": "extension_ui_response",
                "id": id,
                "confirmed": confirmed,
            }),
            None => json!({
                "type": "extension_ui_response",
                "id": id,
                "cancelled": true,
            }),
        };
        let Some(proc) = self.proc.as_mut() else {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        };
        proc.channel().write_raw(&frame)
    }

    /// Ответ на диалог Pi со сбросом: для вызовов вне `next_event`, где можно ждать.
    async fn answer_confirm(&mut self, id: &str, confirmed: Option<bool>) -> io::Result<()> {
        self.write_dialog_answer(id, confirmed)?;
        // `write_raw` только буферизует: без сброса Pi не увидит ответ.
        let Some(proc) = self.proc.as_mut() else {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        };
        proc.channel().flush().await
    }

    /// Ответ на диалог с обработкой ошибки записи. Сброс делает `next_event`.
    fn queue_dialog_answer(&mut self, id: &str, confirmed: Option<bool>) -> bool {
        match self.write_dialog_answer(id, confirmed) {
            Ok(()) => true,
            Err(_) => {
                self.diagnostic("gate_reply_failed", false);
                self.stop_process();
                false
            }
        }
    }

    /// Ответ на диалог с обработкой ошибки доставки; для вызовов вне `next_event`.
    async fn answer_dialog(&mut self, id: &str, confirmed: Option<bool>) -> bool {
        match self.answer_confirm(id, confirmed).await {
            Ok(()) => true,
            Err(_) => {
                self.diagnostic("gate_reply_failed", false);
                self.stop_process();
                false
            }
        }
    }

    /// Ответ не доставлен — процесс больше не управляем: закрываем его.
    fn stop_process(&self) {
        if let Some(proc) = self.proc.as_ref() {
            proc.signal(rustix::process::Signal::TERM);
        }
    }

    /// Кадры отказа открытым подтверждениям. Сброс отдельно: он безопасен к
    /// отмене, а кадры остаются в буфере канала.
    fn write_invalidate(&mut self, cancelled: bool) -> io::Result<Vec<String>> {
        let out = if cancelled {
            // Прерывание: неподтверждённые списки задач не должны пережить его.
            if let Some(translator) = self.translator.as_mut() {
                translator.stop_todos();
            }
            self.gate.begin_abort()
        } else {
            self.gate.tighten()
        };
        for frame in &out.frames {
            let Some(proc) = self.proc.as_mut() else {
                break;
            };
            proc.channel().write_raw(frame)?;
        }
        Ok(out.closed)
    }

    /// Отказ от открытых подтверждений и закрытие их карточек. Для сужения режима
    /// закрытие остаётся за адаптером: супервизор об этом изменении не знает.
    async fn invalidate_open(&mut self, cancelled: bool) -> io::Result<Vec<String>> {
        let closed = self.write_invalidate(cancelled)?;
        if let Some(proc) = self.proc.as_mut() {
            proc.channel().flush().await?;
        }
        Ok(closed)
    }

    /// Прерывание по нарушению протокола: итог никто не читает, поэтому кадры
    /// только буферизуются и не появляется ожидания, которое можно отменить.
    fn interrupt_now(&mut self) {
        self.clear_late_prompt();
        self.aborting.store(true, Ordering::Relaxed);
        if self.write_invalidate(true).is_err() {
            self.stop_process();
            return;
        }
        let seq = self.stats_seq;
        self.stats_seq += 1;
        let _ = self.write_request(
            &format!("canterlot_clear_queue_{seq}"),
            "clear_queue",
            json!({}),
        );
        let _ = self.write_request(&format!("canterlot_abort_{seq}"), "abort", json!({}));
    }

    /// Пока ждём статистику, чужой диалог и подтверждение во время прерывания
    /// гасим, как обработчик кадров `request`: иначе Pi не ответит на запрос.
    /// Остальные кадры откладываются до конца хода.
    fn cancel_transient(&mut self, frame: &Value) -> bool {
        if frame.get("type").and_then(Value::as_str) != Some("extension_ui_request") {
            return false;
        }
        if let Some((runtime, seq)) = Self::runtime_status(frame) {
            self.observe_runtime(runtime, seq);
            return true;
        }
        let nonce = self.gate.nonce().to_owned();
        if let Some(notice) = mcp::parse_tools_status(frame, &nonce) {
            self.observe_mcp_tools(notice);
            return true;
        }
        let ui_id = match gate::classify(frame, &nonce) {
            UiFrame::ForeignDialog { ui_id, .. } => {
                self.foreign_seen.store(true, Ordering::Relaxed);
                Some(ui_id)
            }
            UiFrame::Confirm { ui_id, .. } if self.aborting.load(Ordering::Relaxed) => Some(ui_id),
            UiFrame::QuestionDialog { ui_id } if self.aborting.load(Ordering::Relaxed) => {
                Some(ui_id)
            }
            _ => None,
        };
        let Some(ui_id) = ui_id else {
            return false;
        };
        let _ = self.write_dialog_answer(&ui_id, None);
        true
    }

    /// Дождаться кадра подтверждения для уже открытой карточки.
    async fn wait_confirm(&mut self, request_id: &str) -> Option<String> {
        let deadline = Instant::now() + CONFIRM_WAIT;
        loop {
            if self.gate.target(request_id).is_err() {
                return None;
            }
            if let Some(ui_id) = self.gate.ui_of(request_id) {
                return Some(ui_id);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let frame = match self.proc.as_mut() {
                Some(proc) => {
                    match tokio::time::timeout(remaining, proc.channel().next_event()).await {
                        Ok(frame) => frame,
                        Err(_) => return None,
                    }
                }
                None => return None,
            };
            self.handle_frame(frame?);
        }
    }

    /// Дождаться диалога вопроса с нужным номером: гейт открывает их по порядку.
    async fn wait_question_dialog(&mut self, request_id: &str, index: usize) -> Option<String> {
        let deadline = Instant::now() + CONFIRM_WAIT;
        loop {
            if let Some(ui_id) = self.gate.question_ui(request_id, index) {
                return Some(ui_id);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let frame = match self.proc.as_mut() {
                Some(proc) => {
                    match tokio::time::timeout(remaining, proc.channel().next_event()).await {
                        Ok(frame) => frame,
                        Err(_) => return None,
                    }
                }
                None => return None,
            };
            self.handle_frame(frame?);
        }
    }

    /// Ответ на вопрос отправляется и сбрасывается сразу: без сброса Pi не увидит
    /// значение и не откроет следующий диалог.
    async fn answer_question(&mut self, ui_id: &str, value: &str) -> bool {
        let frame = json!({"type": "extension_ui_response", "id": ui_id, "value": value});
        self.answer_dialog_frame(frame).await
    }

    async fn answer_dialog_frame(&mut self, frame: Value) -> bool {
        let written = match self.proc.as_mut() {
            Some(proc) => proc.channel().write_raw(&frame).is_ok(),
            None => false,
        };
        if !written {
            self.diagnostic("gate_reply_failed", false);
            return false;
        }
        let flushed = match self.proc.as_mut() {
            Some(proc) => proc.channel().flush().await.is_ok(),
            None => false,
        };
        if !flushed {
            self.diagnostic("gate_reply_failed", false);
            self.stop_process();
            return false;
        }
        true
    }

    /// Подтверждение ответов `ask_user`: гейт присылает его уже после того, как
    /// инструмент получил все значения.
    async fn await_answer_ack(&mut self, request_id: &str) -> bool {
        let deadline = Instant::now() + DECISION_WAIT;
        loop {
            if self.gate.take_answer_ack(request_id) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let frame = match self.proc.as_mut() {
                Some(proc) => {
                    match tokio::time::timeout(remaining, proc.channel().next_event()).await {
                        Ok(frame) => frame,
                        Err(_) => return false,
                    }
                }
                None => return false,
            };
            let Some(frame) = frame else {
                return false;
            };
            self.handle_frame(frame);
        }
    }

    /// Отказ без владельца: вопрос закрывается отменой всех своих диалогов.
    async fn cancel_question(&mut self, request_id: &str) {
        for ui_id in self.gate.question_dialogs(request_id) {
            let _ = self.answer_dialog(&ui_id, None).await;
        }
        self.gate.remove_question(request_id);
    }

    fn is_idle(&self) -> bool {
        !self.running
    }

    /// Доказательство — подтверждение гейта с тем же диалогом и тем же решением,
    /// а не запись в stdin: она лишь буферизуется и может потеряться.
    async fn await_decision(
        &mut self,
        tool_call_id: &str,
        dialog_id: &str,
        allowed: bool,
    ) -> DecisionOutcome {
        let deadline = Instant::now() + DECISION_WAIT;
        loop {
            if self.gate.request_for_call(tool_call_id).is_none() {
                return DecisionOutcome::Undetermined;
            }
            if self.gate.take_mismatch(tool_call_id).is_some() {
                self.diagnostic("gate_ack_mismatch", false);
                return DecisionOutcome::Undetermined;
            }
            if self.gate.take_ack(tool_call_id, dialog_id, allowed) {
                self.events.push_back(AdapterEvent::Phase {
                    phase: if allowed {
                        Phase::RunningTool
                    } else {
                        Phase::Generating
                    },
                    tool_name: None,
                    summary: None,
                });
                return DecisionOutcome::Applied(DecisionProof {
                    proof_kind: "pi_permission_ack".into(),
                    payload: json!({
                        "tool_call_id": tool_call_id,
                        "dialog_id": dialog_id,
                        "decision_kind": if allowed { "allow" } else { "deny" },
                    }),
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return DecisionOutcome::Undetermined;
            }
            let frame = match self.proc.as_mut() {
                Some(proc) => {
                    match tokio::time::timeout(remaining, proc.channel().next_event()).await {
                        Ok(frame) => frame,
                        Err(_) => return DecisionOutcome::Undetermined,
                    }
                }
                None => return DecisionOutcome::Undetermined,
            };
            let Some(frame) = frame else {
                return DecisionOutcome::Undetermined;
            };
            self.handle_frame(frame);
            if self.gate.request_for_call(tool_call_id).is_none() {
                return DecisionOutcome::Undetermined;
            }
        }
    }

    /// Ответ владельца на вопрос. `ask_user` получает по одному значению на
    /// вопрос, чужой диалог — одно значение нужной формы.
    async fn deliver_question(
        &mut self,
        request_id: &str,
        answers: &BTreeMap<String, AnswerValue>,
    ) -> DecisionOutcome {
        let Ok(target) = self.gate.question_target(request_id) else {
            return DecisionOutcome::NotApplied("request_not_pending".into());
        };
        let payload = json!({"questions": target.questions});
        let decision = DecisionPayload::Question {
            answers: answers.clone(),
        };
        if !crate::adapter::valid_decision("question", &payload, &decision) {
            return DecisionOutcome::NotApplied("decision_invalid".into());
        }
        self.gate.mark_question_answered(request_id);

        if let Some(method) = target.foreign {
            let Some(ui_id) = self.gate.question_ui(request_id, 0) else {
                self.gate.remove_question(request_id);
                return DecisionOutcome::Undetermined;
            };
            let Some(answer) = target
                .questions
                .first()
                .and_then(|question| question_answer(question, answers))
            else {
                self.gate.remove_question(request_id);
                return DecisionOutcome::NotApplied("decision_invalid".into());
            };
            let frame = match method {
                ForeignMethod::Confirm => {
                    let confirmed = if answer == "Да" {
                        true
                    } else if answer == "Нет" {
                        false
                    } else {
                        self.gate.remove_question(request_id);
                        return DecisionOutcome::NotApplied("decision_invalid".into());
                    };
                    json!({"type": "extension_ui_response", "id": ui_id, "confirmed": confirmed})
                }
                ForeignMethod::Select | ForeignMethod::Input => {
                    json!({"type": "extension_ui_response", "id": ui_id, "value": answer})
                }
                ForeignMethod::Editor => {
                    self.gate.remove_question(request_id);
                    return DecisionOutcome::NotApplied("decision_invalid".into());
                }
            };
            match self.native_go_gate() {
                Ok(Some(gate)) => {
                    if let Err(reason) = gate.revalidate().await {
                        self.gate.remove_question(request_id);
                        return DecisionOutcome::NotApplied(reason.into());
                    }
                }
                Ok(None) => {}
                Err(reason) => {
                    self.gate.remove_question(request_id);
                    return DecisionOutcome::NotApplied(reason.into());
                }
            }
            let sent = self.answer_dialog_frame(frame).await;
            self.gate.remove_question(request_id);
            return if sent {
                DecisionOutcome::Applied(DecisionProof {
                    proof_kind: "pi_question".into(),
                    payload: json!({"request_id": request_id}),
                })
            } else {
                DecisionOutcome::Undetermined
            };
        }

        // `ask_user`: каждый вопрос — свой диалог, гейт открывает их по порядку.
        for (index, question) in target.questions.iter().enumerate() {
            let Some(ui_id) = self.wait_question_dialog(request_id, index).await else {
                self.gate.remove_question(request_id);
                return DecisionOutcome::Undetermined;
            };
            let Some(value) = question_answer(question, answers) else {
                self.gate.remove_question(request_id);
                return DecisionOutcome::NotApplied("decision_invalid".into());
            };
            match self.native_go_gate() {
                Ok(Some(gate)) => {
                    if let Err(reason) = gate.revalidate().await {
                        self.gate.remove_question(request_id);
                        return DecisionOutcome::NotApplied(reason.into());
                    }
                }
                Ok(None) => {}
                Err(reason) => {
                    self.gate.remove_question(request_id);
                    return DecisionOutcome::NotApplied(reason.into());
                }
            }
            if !self.answer_question(&ui_id, &value).await {
                self.gate.remove_question(request_id);
                return DecisionOutcome::Undetermined;
            }
        }
        let proved = self.await_answer_ack(request_id).await;
        let tool_call_id = target.tool_call_id.unwrap_or_default();
        self.gate.remove_question(request_id);
        if !proved {
            return DecisionOutcome::Undetermined;
        }
        self.events.push_back(AdapterEvent::Phase {
            phase: Phase::Generating,
            tool_name: None,
            summary: None,
        });
        DecisionOutcome::Applied(DecisionProof {
            proof_kind: "pi_question_ack".into(),
            payload: json!({"tool_call_id": tool_call_id}),
        })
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
        if self.proc.is_none() || self.exited {
            return TransmitOutcome::Undetermined;
        }
        if self.is_named_go() && self.go_switch_unusable {
            return TransmitOutcome::Rejected("settings_not_applied".into());
        }
        match self.native_go_gate() {
            Ok(Some(gate)) => {
                if let Err(reason) = gate.revalidate().await {
                    return TransmitOutcome::Rejected(reason.into());
                }
            }
            Ok(None) => {}
            Err(reason) => return TransmitOutcome::Rejected(reason.into()),
        }
        // Начало хода делает снимок каталога чужим ещё до первого кадра Pi.
        self.invalidate_live_catalog();
        let previous = if self.native_go.is_some()
            && let Some(wanted) = input
                .settings
                .as_ref()
                .and_then(|change| change.instructions.as_ref())
            && let Some(spec) = self.spec.as_ref()
            && !spec.instructions.same_effect(wanted)
        {
            Some(spec.instructions.clone())
        } else {
            None
        };
        let outcome = self.transmit_inner(input, attachments, group).await;
        // Успешный перезапуск ещё не доказывает приём ввода. После точного
        // отказа новый пресет не должен достаться следующему ходу.
        if matches!(outcome, TransmitOutcome::Rejected(_))
            && let (Some(previous), Some(current)) = (&previous, &self.spec)
            && !previous.same_effect(&current.instructions)
        {
            self.fail_named_switch_closed();
            let _ = self.close(CloseMode::Force, group).await;
        }
        outcome
    }

    /// Влить ввод в идущий ход. Pi ставит его в очередь и отдаёт на границе
    /// шага; ответ `queued` доказывает только запись, не доставку.
    async fn steer_checked(
        &mut self,
        input: &Transmission,
        attachments: Option<&NativeAttachments>,
    ) -> SteerOutcome {
        if self.native_go.is_some() && attachments.is_none() && !input.files.is_empty() {
            return SteerOutcome::Rejected("attachment_unreadable".into());
        }
        if self.proc.is_none() || self.exited {
            return SteerOutcome::Undetermined;
        }
        if self.is_named_go() && self.go_switch_unusable {
            return SteerOutcome::Rejected("settings_not_applied".into());
        }
        match self.native_go_gate() {
            Ok(Some(gate)) => {
                if let Err(reason) = gate.revalidate().await {
                    return SteerOutcome::Rejected(reason.into());
                }
            }
            Ok(None) => {}
            Err(reason) => return SteerOutcome::Rejected(reason.into()),
        }
        // Вливание в ход несовместимо со снимком каталога по построению.
        self.invalidate_live_catalog();
        if self.is_idle() {
            return SteerOutcome::NotApplicable("no_turn".into());
        }
        if self.aborting.load(Ordering::Relaxed) {
            return SteerOutcome::NotApplicable("aborting".into());
        }
        if self.compacting {
            return SteerOutcome::NotApplicable("compacting".into());
        }
        if self.gate.has_open() {
            return SteerOutcome::NotApplicable("request_open".into());
        }
        // Любое вливание делает ход не единственным обычным: доказательство
        // умирает, сама передача идёт обычным путём.
        self.spoil_settled();
        let frame = match attachments {
            Some(attachments) => {
                input::native_frame(input, self.attach_images(), attachments).await
            }
            None => input::steer_frame(input, self.attach_images()),
        };
        let body = match frame {
            Ok(body) => body,
            Err(reason) => return SteerOutcome::Rejected(reason.into()),
        };
        if attachments.is_some()
            && let Err(reason) = self.revalidate_native_pin().await
        {
            return SteerOutcome::Rejected(reason.into());
        }
        let message = input::visible_text(&body);
        let id = input::steer_id(input.command_id, input.attempt);
        if let Some(translator) = self.translator.as_mut() {
            // До записи: пользовательское сообщение могло обогнать ответ.
            translator.steer_queued(input.command_id, &message);
        }
        match self.request_with_id(&id, "steer", body).await {
            Ok(reply) => {
                let disposition = reply
                    .get("disposition")
                    .and_then(Value::as_str)
                    .unwrap_or("queued");
                match disposition {
                    "queued" => SteerOutcome::Transmitting,
                    "handled" => {
                        // Обработчик расширения поглотил ввод: сообщения не будет.
                        if let Some(translator) = self.translator.as_mut() {
                            translator.steer_dropped(input.command_id);
                        }
                        SteerOutcome::Accepted(Proof {
                            command_id: input.command_id,
                            kind: "pi_steer_handled",
                        })
                    }
                    _ => {
                        if let Some(translator) = self.translator.as_mut() {
                            translator.steer_dropped(input.command_id);
                        }
                        SteerOutcome::Undetermined
                    }
                }
            }
            Err(rpc::RpcError::Refused(text)) => {
                if let Some(translator) = self.translator.as_mut() {
                    translator.steer_dropped(input.command_id);
                }
                SteerOutcome::Rejected(text)
            }
            Err(_) => SteerOutcome::Undetermined,
        }
    }
}

/// Путь команды из фактически отправленного текста Pi: `/имя`, дальше имя —
/// до первого пробела. Подрезка по краям не делается: текст с ведущими
/// пробелами команды не называет, и угадывать её нельзя. Длинное имя не
/// наблюдаем: состояние ожидания должно оставаться ограниченным.
fn command_extension_path(message: &str) -> Option<String> {
    const MAX_COMMAND_NAME: usize = 128;
    let name = message
        .strip_prefix('/')?
        .split(' ')
        .next()
        .filter(|name| !name.is_empty() && name.len() <= MAX_COMMAND_NAME)?;
    Some(format!("command:{name}"))
}

/// Значение ответа для диалога Pi: одиночное — строкой, множественное — JSON.
/// Гейт разбирает массив сам; `select` и `input` принимают любую строку.
fn question_answer(question: &Value, answers: &BTreeMap<String, AnswerValue>) -> Option<String> {
    let id = question.get("id").and_then(Value::as_str)?;
    match answers.get(id)? {
        AnswerValue::Single(value) => Some(value.clone()),
        AnswerValue::Multiple(values) => serde_json::to_string(values).ok(),
    }
}

#[async_trait::async_trait]
impl Adapter for PiAdapter {
    /// Ответ хаба на вызов инструмента canterlot уходит в relay; чужой итог брокер отбросит.
    async fn agent_call_result(&mut self, call_id: Uuid, result: AgentCallResult) {
        let result = crate::adapter::limits_fallback(&mut self.limits_calls, call_id, result);
        if let Some(broker) = self.broker.as_mut() {
            broker.answer_agent_tool(call_id, &result).await;
        }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: Support::Supported,
            resume: Support::Supported,
            interrupt: Support::Supported,
            approvals: Support::Supported,
            questions: Support::Supported,
            background_work: Support::Unsupported,
            interrupt_keeps_process: true,
        }
    }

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
        // Одноразовый забор по команде: запись удаляется в любом случае, а
        // отдаётся только при точной попытке — чужое доказательство не живёт
        // до следующего хода.
        let evidence = self.take_settled_source_evidence(command_id)?;
        (evidence.attempt() == attempt).then(|| settled::late_evidence_of(&evidence))
    }

    fn authorize_go_switch(&mut self, model: &str) -> Result<(), &'static str> {
        if let Some(binding) = self.go_profile.as_mut() {
            return binding.allow_model(model);
        }
        if self
            .native_go
            .as_ref()
            .is_some_and(|native| native.allows_model(model))
        {
            return Ok(());
        }
        Err(go_profile::MODEL_DISALLOWED)
    }

    fn validate_transmission(&self, input: &Transmission) -> Result<(), &'static str> {
        if self.is_named_go() {
            if self.go_switch_unusable {
                return Err("settings_not_applied");
            }
            if let Some(model) = input
                .settings
                .as_ref()
                .and_then(|change| change.model.as_deref())
                && !self.model_allowed(model)
            {
                return Err(go_profile::MODEL_DISALLOWED);
            }
            if self.native_go.is_some() {
                let model = input
                    .settings
                    .as_ref()
                    .and_then(|change| change.model.as_deref())
                    .unwrap_or(&self.model);
                if let Some(effort) = input
                    .settings
                    .as_ref()
                    .and_then(|change| change.effort.as_deref())
                    .filter(|effort| !effort.is_empty())
                    && !self.native_effort_allowed(model, effort)
                {
                    return Err("settings_not_applied");
                }
            }
            let moved = input.settings.as_ref().is_some_and(|change| {
                change
                    .model
                    .as_deref()
                    .is_some_and(|model| model != self.model)
                    || change
                        .effort
                        .as_deref()
                        .is_some_and(|effort| effort != self.effort)
            });
            if moved
                && (self.running
                    || self.compacting
                    || self.manual_compact.is_some()
                    || self.finishing.is_some()
                    || self.gate.has_open()
                    || self.aborting.load(std::sync::atomic::Ordering::Relaxed))
            {
                return Err("settings_not_applied");
            }
        }
        input::prompt_frame(input, self.native_go.is_none() && self.attach_images()).map(|_| ())
    }

    async fn start(
        &mut self,
        spec: &StartSpec,
        group: &dyn Containment,
    ) -> Result<Started, AdapterError> {
        // Пока адаптер не проверяет границу ветки, нельзя подменять её полной копией истории.
        if spec.fork.as_ref().is_some_and(|fork| fork.is_branch()) {
            return Err(AdapterError::ForkFailed);
        }
        if self.start_attempted {
            return Err(AdapterError::AlreadyStarted);
        }
        self.start_attempted = true;
        self.mode = RunMode::parse(&spec.permission_mode)
            .ok_or(AdapterError::StartFailed("unknown_permission_mode"))?;
        self.spawn_process(spec, group).await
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

    async fn deliver_decision(
        &mut self,
        request_id: &str,
        decision: &DecisionPayload,
    ) -> DecisionOutcome {
        if self.proc.is_none() || self.exited {
            return DecisionOutcome::NotApplied("request_not_pending".into());
        }
        if self.is_named_go() && self.go_switch_unusable {
            return DecisionOutcome::NotApplied("settings_not_applied".into());
        }
        let allowed = match decision {
            DecisionPayload::Permission {
                behavior: PermissionBehavior::Allow,
                ..
            } => true,
            DecisionPayload::Permission { .. } => false,
            DecisionPayload::Question { answers } => {
                return self.deliver_question(request_id, answers).await;
            }
        };
        let Ok((tool_call_id, ui_id, dialog_id)) = self.gate.target(request_id) else {
            return DecisionOutcome::NotApplied("request_not_pending".into());
        };
        let (ui_id, dialog_id) = match (ui_id, dialog_id) {
            (Some(ui_id), Some(dialog_id)) => (ui_id, dialog_id),
            _ => {
                let Some(ui_id) = self.wait_confirm(request_id).await else {
                    self.gate.remove(request_id);
                    return DecisionOutcome::Undetermined;
                };
                let Some(dialog_id) = self.gate.dialog_of(request_id) else {
                    self.gate.remove(request_id);
                    return DecisionOutcome::NotApplied("request_not_pending".into());
                };
                (ui_id, dialog_id)
            }
        };
        if allowed {
            match self.native_go_gate() {
                Ok(Some(gate)) => {
                    if let Err(reason) = gate.revalidate().await {
                        self.gate.remove(request_id);
                        return DecisionOutcome::NotApplied(reason.into());
                    }
                }
                Ok(None) => {}
                Err(reason) => {
                    self.gate.remove(request_id);
                    return DecisionOutcome::NotApplied(reason.into());
                }
            }
        }
        self.gate.mark_answered(request_id, allowed);
        if !self.answer_dialog(&ui_id, Some(allowed)).await {
            self.gate.remove(request_id);
            return DecisionOutcome::Undetermined;
        }
        let outcome = self
            .await_decision(&tool_call_id, &dialog_id, allowed)
            .await;
        self.gate.remove(request_id);
        outcome
    }

    /// Отказ без владельца: вопрос гасится отменой, разрешение — обычным отказом.
    async fn refuse_request(&mut self, request_id: &str, message: &str) {
        if self.gate.question_target(request_id).is_ok() {
            self.cancel_question(request_id).await;
            return;
        }
        let deny = DecisionPayload::Permission {
            behavior: PermissionBehavior::Deny,
            message: Some(message.to_owned()),
        };
        let _ = self.deliver_decision(request_id, &deny).await;
    }

    async fn interrupt(&mut self) -> InterruptOutcome {
        // Прерывание отзывает снимок каталога и на простое: ожидание при
        // этом не должно пережить смену владельца хода.
        self.invalidate_live_catalog();
        if self.is_idle() || self.proc.is_none() || self.exited {
            return InterruptOutcome::NotApplicable;
        }
        // Прерывание закрывает удержание: доказательство, пришедшее после
        // прерывания, уже не перед концом этого хода.
        self.clear_late_prompt();
        self.spoil_settled();
        // Сначала отказ открытым и будущим подтверждениям гейта, затем `abort`:
        // Pi разрешает confirm отменой, а новый confirm до `agent_settled` тоже
        // должен получить отмену, а не ждать владельца. Карточки закрывает
        // супервизор: второй `RequestClosed` отсюда не нужен.
        self.aborting.store(true, Ordering::Relaxed);
        if self.invalidate_open(true).await.is_err() {
            self.stop_process();
            return InterruptOutcome::Undetermined;
        }
        let cleared = match self.request("clear_queue", json!({})).await {
            Ok(data) => data,
            Err(_) => return InterruptOutcome::Undetermined,
        };
        let returned: Vec<String> = cleared
            .get("steering")
            .and_then(Value::as_array)
            .map(|texts| {
                texts
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(translator) = self.translator.as_mut() {
            translator.steer_cleared(&returned);
        }
        if !returned.is_empty() {
            // Владелец должен увидеть, что вливание не доехало, а не ждать молча.
            self.events.push_back(AdapterEvent::Diagnostic {
                kind: "steer_cleared",
                event_type: format!("steer_cleared:{}", returned.len()),
                required: false,
                field_names: Vec::new(),
            });
        }
        match self.request("abort", json!({})).await {
            Ok(_) => InterruptOutcome::Acknowledged,
            Err(_) => InterruptOutcome::Undetermined,
        }
    }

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

    /// Сжать контекст. Команда только отправляет запрос с уникальным id и не ждёт
    /// долгую генерацию суммы: ответ разбирает насос событий. Pi не принимает
    /// ввод во время сжатия, поэтому `NotApplicable` для хода и уже идущего сжатия.
    async fn compact(&mut self, command: Uuid) -> CompactOutcome {
        if self.proc.is_none() || self.exited || self.go_switch_unusable {
            return CompactOutcome::Failed;
        }
        match self.native_go_gate() {
            Ok(Some(gate)) => {
                if gate.revalidate().await.is_err() {
                    return CompactOutcome::Failed;
                }
            }
            Ok(None) => {}
            Err(_) => return CompactOutcome::Failed,
        }
        if self.running
            || self.compacting
            || self.manual_compact.is_some()
            || self.finishing.is_some()
            || self.transport_failed
        {
            return CompactOutcome::NotApplicable;
        }
        // Сжатие меняет контекст проекта: снимок каталога до него чужой.
        self.invalidate_live_catalog();
        self.spoil_settled();
        self.context_request = None;
        self.compact_seq += 1;
        let rpc_id = input::compact_id(command, self.compact_seq);
        self.manual_compact = Some(ManualCompaction {
            rpc_id: rpc_id.clone(),
            started: false,
            owns_episode: false,
            ended: None,
        });
        if let Some(proc) = self.proc.as_mut() {
            proc.channel().retain_late_compact(&rpc_id);
        }
        if self.write_request(&rpc_id, "compact", json!({})).is_err() {
            self.clear_manual_compact();
            return CompactOutcome::Failed;
        }
        CompactOutcome::Accepted
    }

    /// Pi отвечает на `prompt` во время сжатия отказом, а не очередью: ввод
    /// держит сопровождение, иначе он потерялся бы.
    fn holds_input_during_compaction(&self) -> bool {
        true
    }

    /// Запрос живого каталога Pi: ровно один `get_commands` в действующем
    /// процессе на простое, без `prompt` и без второго процесса. Кадр только
    /// буферизуется каналом; отправит его ближайший `next_event`, ответ
    /// придёт тем же насосом и только с этим RPC-идентификатором.
    fn request_session_catalog(&mut self, request: RequestSessionCatalog) -> SessionCatalogHandle {
        use SessionCatalogStatus::{Busy, Unavailable};
        // Просроченный или брошенный запрос освобождает место до решения о
        // занятости; живой снимок не отбирается.
        self.live_catalog.reap_stale();
        let identity_ok = request.harness == "pi"
            && catalog::live::canonical_uuid(&request.request_id)
            && catalog::live::canonical_uuid(&request.conversation_id)
            && catalog::live::canonical_uuid(&request.execution_id)
            && self
                .live_catalog
                .execution()
                .is_some_and(|(execution, generation)| {
                    request.execution_id == execution.to_string()
                        && request.execution_generation == generation
                        && generation != 0
                });
        if !identity_ok {
            // Неизвестный запрос снимок живого уточнения не снимает.
            if !self.live_catalog.is_active() {
                self.live_catalog.clear_snapshot();
            }
            return SessionCatalogHandle::ready(crate::adapter::session_catalog_refusal(
                request,
                Unavailable,
            ));
        }
        if self.live_catalog.is_active() {
            return SessionCatalogHandle::ready(crate::adapter::session_catalog_refusal(
                request, Busy,
            ));
        }
        // Новый запрос и любой отказ после него снимают прежний снимок.
        self.live_catalog.clear_snapshot();
        if self.catalog_busy_now() {
            return SessionCatalogHandle::ready(crate::adapter::session_catalog_refusal(
                request, Busy,
            ));
        }
        let alive = self.catalog_live_identity().is_some()
            && self.translator.is_some()
            && self.live_catalog.execution().is_some();
        let Some(token) = self
            .live_catalog
            .current_token(self.control_generation, self.runtime_seq)
        else {
            return SessionCatalogHandle::ready(crate::adapter::session_catalog_refusal(
                request,
                Unavailable,
            ));
        };
        if !alive {
            return SessionCatalogHandle::ready(crate::adapter::session_catalog_refusal(
                request,
                Unavailable,
            ));
        }
        let request_clone = request.clone();
        match self
            .live_catalog
            .begin(request, token, self.catalog_timeout)
        {
            Ok((rpc_id, handle)) => {
                let frame = json!({"id": rpc_id, "type": "get_commands"});
                let written = self
                    .proc
                    .as_mut()
                    .is_some_and(|proc| proc.channel().write_raw(&frame).is_ok());
                if !written {
                    // Ручка закрывается без ответа: сопровождение такой итог
                    // наружу не публикует, снимка здесь не было и не будет.
                    self.live_catalog.fail_write();
                }
                handle
            }
            Err(status) => SessionCatalogHandle::ready(crate::adapter::session_catalog_refusal(
                request_clone,
                status,
            )),
        }
    }

    async fn next_event(&mut self) -> AdapterEvent {
        loop {
            // Ответ на диалог и запрос лежит в буфере канала: сбрасываем его
            // до любого ожидания, чтобы отмена не оставила кадр неотправленным.
            // Ошибка записи окончательна: не повторяем байты и останавливаем
            // процесс одной обязательной диагностикой.
            let flush_failed = if self.transport_failed {
                false
            } else {
                match self.proc.as_mut() {
                    Some(proc) => proc.channel().flush().await.is_err(),
                    None => false,
                }
            };
            if flush_failed {
                self.on_transport_failure();
                continue;
            }
            // Сроки каталога и готовая фоновая проекция разбираются здесь же:
            // ожидание насоса это не блокирует, а готовность приносит ветка
            // выбора ниже.
            self.settle_live_catalog();
            if let Some(event) = self.events.pop_front() {
                if matches!(event, AdapterEvent::RunFinished { .. }) {
                    self.running = false;
                }
                return event;
            }
            if self.foreign_seen.swap(false, Ordering::Relaxed) {
                self.diagnostic("foreign_dialog", false);
                continue;
            }
            // Отложенные во время ожидания статистики кадры идут только после
            // `RunFinished`: иначе события после `agent_settled` обгонят конец
            // хода, как было, пока ждали ответ внутри `absorb`.
            if self.finishing.is_none()
                && let Some(frame) = self.pending_frames.pop_front()
            {
                self.handle_frame(frame);
                continue;
            }
            let remaining = self
                .finishing
                .as_ref()
                .map(|finishing| finishing.deadline.saturating_duration_since(Instant::now()));
            if remaining.is_some_and(|remaining| remaining.is_zero()) {
                // Ответа нет: конец хода важнее чисел контекста. Срок истёк —
                // готовое доказательство при этом не публикуется.
                self.finish_run(0, 0, true, false);
                continue;
            }
            // Брокер ждём вместе с кадром: вызов MCP во время конца хода не должен
            // стоять до срока статистики. Оба ожидания переносят отмену: событие
            // брокера остаётся в очереди канала, кадр — в буфере канала.
            enum Wake {
                Broker(BrokerEvent),
                Frame(Option<Value>),
                StatsTimeout,
                SettledVerify(Box<Option<SettledSourceEvidence>>),
                SettledFailed,
                SettledGone,
                Catalog,
            }
            // Каналы свидетеля клонируются дугами до ожидания: их всего два,
            // и только в окне конца хода при включённом opt-in.
            let verify_rx: Option<SettledVerifyRx> = if self.settled_opt_in {
                self.finishing
                    .as_ref()
                    .and_then(|finishing| finishing.settled_verify_rx.clone())
            } else {
                None
            };
            let fail_rx = if self.settled_opt_in {
                self.finishing
                    .as_ref()
                    .and_then(|finishing| finishing.settled.as_ref())
                    .and_then(|active| active.fail_rx.clone())
            } else {
                None
            };
            // Готовность фоновой проекции каталога будит насос без кадра Pi:
            // уведомление ничего не забирает, итог читает `settle` в начале цикла.
            let catalog_notify = self.live_catalog.projection_notify();
            let wake = {
                let broker_event = async {
                    match self.broker.as_mut() {
                        Some(broker) => Some(broker.next().await),
                        None => std::future::pending().await,
                    }
                };
                let settled_wake = async {
                    if let Some(rx) = &verify_rx {
                        let mut guard = rx.lock().await;
                        return match guard.recv().await {
                            Some(outcome) => Wake::SettledVerify(Box::new(outcome)),
                            None => Wake::SettledGone,
                        };
                    }
                    if let Some(rx) = &fail_rx {
                        let mut guard = rx.lock().await;
                        return match guard.recv().await {
                            Some(()) => Wake::SettledFailed,
                            None => Wake::SettledGone,
                        };
                    }
                    std::future::pending().await
                };
                let catalog_wake = async {
                    match &catalog_notify {
                        Some(notify) => {
                            notify.notified().await;
                            Wake::Catalog
                        }
                        None => std::future::pending().await,
                    }
                };
                let next_frame = async {
                    match (self.proc.as_mut(), remaining) {
                        (Some(proc), Some(remaining)) => {
                            match tokio::time::timeout(remaining, proc.channel().next_event()).await
                            {
                                Ok(frame) => Wake::Frame(frame),
                                Err(_) => Wake::StatsTimeout,
                            }
                        }
                        (Some(proc), None) => Wake::Frame(proc.channel().next_event().await),
                        (None, _) => Wake::Frame(None),
                    }
                };
                tokio::select! {
                    event = broker_event => match event {
                        Some(event) => Wake::Broker(event),
                        None => Wake::Frame(None),
                    },
                    wake = next_frame => wake,
                    wake = settled_wake => wake,
                    wake = catalog_wake => wake,
                }
            };
            let frame = match wake {
                Wake::Catalog => {
                    // Итог проекции уже в канале: его заберёт `settle` в начале цикла.
                    continue;
                }
                Wake::SettledVerify(outcome) => {
                    self.on_settled_verify_outcome(*outcome);
                    continue;
                }
                Wake::SettledFailed => {
                    self.on_settled_confirm_failed();
                    continue;
                }
                Wake::SettledGone => {
                    // Канал закрыт без исхода: снять его из окна, чтобы цикл
                    // не будился впустую; успех подтверждения придёт кадром.
                    if let Some(finishing) = self.finishing.as_mut() {
                        if finishing.settled_verify_rx.is_some() {
                            finishing.settled_verify_rx = None;
                            finishing.settled_closed = true;
                        } else if let Some(active) = finishing.settled.as_mut() {
                            active.fail_rx = None;
                        }
                    }
                    self.maybe_finish_run();
                    continue;
                }
                Wake::Broker(event) => {
                    // Событие уже в `self`: отмена `next_event` его не теряет.
                    self.on_broker(event);
                    continue;
                }
                Wake::StatsTimeout => {
                    // Ответа нет: конец хода важнее чисел контекста. Срок истёк —
                    // готовое доказательство при этом не публикуется.
                    self.finish_run(0, 0, true, false);
                    continue;
                }
                Wake::Frame(frame) => frame,
            };
            let Some(frame) = frame else {
                // stdout закрыт: сначала отдаём ждущий конец хода, потом выход.
                // Готовности нет: ввод в умерший процесс ушёл бы в никуда.
                if self.finishing.is_some() {
                    self.finish_run(0, 0, false, false);
                    continue;
                }
                if !self.exited {
                    self.reset_process_requests();
                    self.open_compaction = None;
                    self.compacting = false;
                    self.exited = true;
                    let stderr = self
                        .proc
                        .as_ref()
                        .map(process::PiProcess::stderr_tail)
                        .unwrap_or_default();
                    if let Some(kind) = failure::exit_cause(&stderr) {
                        self.diagnostic(kind, false);
                    }
                    if let Some(translator) = self.translator.as_mut() {
                        translator.drop_steers();
                    }
                }
                // Статус запоминаем в `self`: отмена ожидания его не теряет.
                if self.exit_status.is_none() {
                    let status = match self.proc.as_mut() {
                        Some(proc) => proc.wait().await,
                        None => None,
                    };
                    self.exit_status = Some(status);
                }
                use std::os::unix::process::ExitStatusExt as _;
                let status = self.exit_status.flatten();
                self.events.push_back(AdapterEvent::ProcessExited {
                    code: status.and_then(|status| status.code()),
                    signal: status.and_then(|status| status.signal()),
                });
                continue;
            };
            if self.finishing.is_some() {
                // Отложенное действие или новый ход в окне конца хода убивают
                // доказательство; сам кадр уходит в очередь после `RunFinished`.
                if matches!(
                    frame.get("type").and_then(Value::as_str),
                    Some(
                        "agent_start"
                            | "message_start"
                            | "tool_execution_start"
                            | "compaction_start"
                            | "compaction_end"
                            | "auto_retry_start"
                            | "auto_retry_end"
                    )
                ) {
                    self.spoil_settled();
                    // До ответа уже началось следующее действие. Завершаем
                    // настоящий ход без устаревших чисел, сохраняя порядок кадров.
                    if let Some(finishing) = self.finishing.as_mut() {
                        finishing.stats_result = None;
                    }
                    self.finish_run(0, 0, true, false);
                }
                // Кадр свидетеля разбирается сейчас же: подтверждение ждёт
                // ровно это окно, а не очередь после `RunFinished`.
                if frame.get("type").and_then(Value::as_str) == Some("extension_ui_request")
                    && frame.get("method").and_then(Value::as_str) == Some("setStatus")
                    && frame.get("statusKey").and_then(Value::as_str) == Some(SETTLED_STATUS_KEY)
                {
                    self.handle_frame(frame);
                    continue;
                }
                if frame.get("type").and_then(Value::as_str) == Some("response") {
                    // Единственный кадр, который можно разобрать сейчас: ответ на
                    // статистику. Просроченные ответы `on_response` отбросит.
                    self.handle_frame(frame);
                } else if !self.cancel_transient(&frame) {
                    self.pending_frames.push_back(frame);
                }
                continue;
            }
            self.handle_frame(frame);
        }
    }

    fn set_stop_grace(&mut self, grace: Duration) {
        self.stop_grace = grace;
    }

    async fn close(
        &mut self,
        mode: CloseMode,
        _group: &dyn Containment,
    ) -> Result<(), AdapterError> {
        self.reset_process_requests();
        self.open_compaction = None;
        self.compacting = false;
        let child_gone = match self.proc.take() {
            Some(proc) => proc.close(mode, self.stop_grace).await.is_some(),
            None => true,
        };
        if let Some(mut broker) = self.broker.take() {
            broker.shutdown().await;
        }
        self.go_projection = None;
        self.release_native_scratch(child_gone).await;
        self.exited = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_tools_are_builtin_reads_and_canterlot_in_any_session() {
        let isolated = PiAdapter::free_tools(true);
        let names: Vec<&str> = isolated
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect();
        assert!(names.starts_with(&["read", "ls", "grep", "find"]));
        assert!(names.contains(&"mcp__canterlot__memory_write"));
        // У MCP-инструментов источник один на все серверы: сервер называет `namespace`.
        for tool in isolated.iter().filter(|tool| {
            tool.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.starts_with("mcp__"))
        }) {
            assert_eq!(tool["namespace"], "mcp__canterlot");
            assert_eq!(tool["source"], "builtin:mcp");
        }
        // Сессия владельца: подмена сервера проектом рвёт старт без relay,
        // поэтому инструменты canterlot свободны и здесь.
        let owner = PiAdapter::free_tools(false);
        assert_eq!(owner, isolated);
    }

    #[test]
    fn relay_wait_fits_inside_the_default_start_budget() {
        let ready = crate::config::SupervisorTimers::default().ready_deadline;
        assert!(MCP_READY_WAIT + START_MARGIN < ready, "{ready:?}");
    }
    #[test]
    fn only_the_exact_missing_model_refusal_permits_a_restart() {
        assert!(PiAdapter::model_missing(
            "Model not found: mock/y",
            "mock/y"
        ));
        assert!(!PiAdapter::model_missing(
            "Model not found: mock/other",
            "mock/y"
        ));
        assert!(!PiAdapter::model_missing(
            "No API key found for \"mock\"",
            "mock/y"
        ));
        assert!(!PiAdapter::model_missing("401 invalid api key", "mock/y"));
        assert!(!PiAdapter::model_missing("", "mock/y"));
    }

    #[test]
    fn a_restart_must_continue_the_intended_session_file() {
        let started = Started {
            native_conversation_id: "/sessions/a.jsonl".into(),
            cli_pid: 1,
            cli_start_ticks: 1,
            fresh_fork: false,
        };
        assert!(PiAdapter::same_native_session(
            &started,
            "/sessions/a.jsonl"
        ));
        assert!(!PiAdapter::same_native_session(
            &started,
            "/sessions/b.jsonl"
        ));
    }

    #[test]
    fn a_runtime_status_needs_an_instance_and_a_sequence() {
        let frame = |text: &str| {
            json!({
                "type": "extension_ui_request",
                "method": "setStatus",
                "statusKey": RUNTIME_STATUS_KEY,
                "statusText": text,
            })
        };
        assert_eq!(
            PiAdapter::runtime_status(&frame("runtime-1:7")),
            Some(("runtime-1", 7))
        );
        for text in ["runtime-1", "runtime-1:", ":7", "runtime-1:no", ""] {
            assert_eq!(PiAdapter::runtime_status(&frame(text)), None, "{text}");
        }
    }

    fn adapter_with_known(known: &[(&str, &str)]) -> (PiAdapter, tempfile::TempDir) {
        let root = tempfile::TempDir::new().unwrap();
        let mut adapter = PiAdapter::new(
            PiConfig::default(),
            root.path().join("exec"),
            Duration::from_secs(1),
        );
        adapter.gate = Gate::new("nonce-1", RunMode::Owner, 1);
        adapter.observe_runtime("runtime-1", 1);
        adapter.mcp_known = known
            .iter()
            .map(|(name, namespace)| mcp::KnownServer {
                name: (*name).into(),
                namespace: (*namespace).into(),
            })
            .collect();
        (adapter, root)
    }

    fn observe(adapter: &mut PiAdapter, runtime: &str, namespaces: &[&str]) {
        adapter.observe_mcp_tools(mcp::ToolsNotice {
            runtime: runtime.into(),
            namespaces: namespaces
                .iter()
                .map(|namespace| (*namespace).into())
                .collect(),
        });
    }

    fn mcp_events(adapter: &mut PiAdapter) -> Vec<Vec<(String, String)>> {
        let mut rows = Vec::new();
        while let Some(event) = adapter.events.pop_front() {
            if let AdapterEvent::McpServers { servers } = event {
                rows.push(
                    servers
                        .into_iter()
                        .map(|server| (server.name, server.status))
                        .collect(),
                );
            }
        }
        rows
    }

    #[test]
    fn a_tools_report_lists_only_known_namespaces_under_their_safe_names() {
        let (mut adapter, _root) = adapter_with_known(&[
            ("canterlot", "mcp__canterlot"),
            ("context7", "mcp__context7"),
        ]);
        observe(
            &mut adapter,
            "runtime-1",
            &["mcp__canterlot", "mcp__unknown", "mcp__canterlot"],
        );
        assert_eq!(
            mcp_events(&mut adapter),
            vec![vec![("canterlot".to_owned(), "tools_visible".to_owned()),]]
        );
    }

    #[test]
    fn a_repeated_tools_report_is_not_sent_twice() {
        let (mut adapter, _root) = adapter_with_known(&[("canterlot", "mcp__canterlot")]);
        observe(&mut adapter, "runtime-1", &["mcp__canterlot"]);
        observe(&mut adapter, "runtime-1", &["mcp__canterlot"]);
        assert_eq!(mcp_events(&mut adapter).len(), 1);
    }

    #[test]
    fn an_empty_tools_report_clears_previous_names() {
        let (mut adapter, _root) = adapter_with_known(&[("canterlot", "mcp__canterlot")]);
        observe(&mut adapter, "runtime-1", &["mcp__canterlot"]);
        observe(&mut adapter, "runtime-1", &[]);
        let rows = mcp_events(&mut adapter);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].len(), 1);
        assert!(rows[1].is_empty());
    }

    #[test]
    fn a_runtime_replacement_clears_names_and_ignores_the_old_runtime() {
        let (mut adapter, _root) = adapter_with_known(&[
            ("canterlot", "mcp__canterlot"),
            ("context7", "mcp__context7"),
        ]);
        observe(&mut adapter, "runtime-1", &["mcp__canterlot"]);
        adapter.observe_runtime("runtime-2", 2);
        observe(&mut adapter, "runtime-1", &["mcp__context7"]);
        observe(&mut adapter, "runtime-2", &["mcp__context7"]);
        let rows = mcp_events(&mut adapter);
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0],
            vec![("canterlot".to_owned(), "tools_visible".to_owned())]
        );
        assert!(rows[1].is_empty(), "the replaced runtime clears old names");
        assert_eq!(
            rows[2],
            vec![("context7".to_owned(), "tools_visible".to_owned())]
        );
    }

    #[test]
    fn a_tools_report_needs_the_exact_active_runtime() {
        let (mut adapter, _root) = adapter_with_known(&[("canterlot", "mcp__canterlot")]);
        observe(&mut adapter, "", &["mcp__canterlot"]);
        observe(&mut adapter, "runtime-2", &["mcp__canterlot"]);
        assert!(mcp_events(&mut adapter).is_empty());

        let root = tempfile::TempDir::new().unwrap();
        let mut idle = PiAdapter::new(
            PiConfig::default(),
            root.path().join("exec"),
            Duration::from_secs(1),
        );
        idle.mcp_known = vec![mcp::KnownServer {
            name: "canterlot".into(),
            namespace: "mcp__canterlot".into(),
        }];
        observe(&mut idle, "runtime-1", &["mcp__canterlot"]);
        assert!(mcp_events(&mut idle).is_empty(), "no runtime is bound yet");
    }

    #[test]
    fn a_tools_report_does_not_name_disallowed_namespaces() {
        let (mut adapter, _root) = adapter_with_known(&[("canterlot", "mcp__canterlot")]);
        observe(&mut adapter, "runtime-1", &["mcp__context7"]);
        assert_eq!(mcp_events(&mut adapter), vec![Vec::new()]);
    }

    #[test]
    fn only_observed_rows_are_capped_so_a_later_server_stays_visible() {
        let root = tempfile::TempDir::new().unwrap();
        let mut adapter = PiAdapter::new(
            PiConfig::default(),
            root.path().join("exec"),
            Duration::from_secs(1),
        );
        adapter.gate = Gate::new("nonce-1", RunMode::Owner, 1);
        adapter.observe_runtime("runtime-1", 1);
        let names: Vec<String> = (0..70).map(|index| format!("srv-{index:02}")).collect();
        adapter.mcp_known = mcp::known_servers(&names);
        adapter.observe_mcp_tools(mcp::ToolsNotice {
            runtime: "runtime-1".into(),
            namespaces: vec![mcp::namespace("srv-69")],
        });
        let rows = mcp_events(&mut adapter);
        assert_eq!(
            rows,
            vec![vec![("srv-69".to_owned(), "tools_visible".to_owned())]]
        );

        adapter.observe_mcp_tools(mcp::ToolsNotice {
            runtime: "runtime-1".into(),
            namespaces: names.iter().map(|name| mcp::namespace(name)).collect(),
        });
        let rows = mcp_events(&mut adapter);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].len(), 64, "only the observed rows are capped");
    }

    #[test]
    fn a_url_like_configured_name_never_reaches_an_event() {
        let root = tempfile::TempDir::new().unwrap();
        let mut adapter = PiAdapter::new(
            PiConfig::default(),
            root.path().join("exec"),
            Duration::from_secs(1),
        );
        adapter.gate = Gate::new("nonce-1", RunMode::Owner, 1);
        adapter.observe_runtime("runtime-1", 1);
        adapter.mcp_known = mcp::known_servers(&["https://example.invalid/mcp".to_owned()]);
        observe(
            &mut adapter,
            "runtime-1",
            &["mcp__https://example.invalid/mcp"],
        );
        let rows = mcp_events(&mut adapter);
        assert_eq!(rows, vec![Vec::new()]);
        assert!(!format!("{rows:?}").contains("https"));
    }

    #[test]
    fn a_malformed_tools_status_leaves_no_user_event() {
        let (mut adapter, _root) = adapter_with_known(&[("canterlot", "mcp__canterlot")]);
        adapter.handle_frame(json!({
            "type": "extension_ui_request",
            "method": "setStatus",
            "statusKey": mcp::TOOLS_STATUS_KEY,
            "statusText": r#"tools-visible:runtime-1:nonce-1:{"secret":"SECRET"}"#,
        }));
        assert!(mcp_events(&mut adapter).is_empty());

        let oversized = format!(
            r#"tools-visible:runtime-1:nonce-1:["{}"]"#,
            "x".repeat(70_000)
        );
        adapter.handle_frame(json!({
            "type": "extension_ui_request",
            "method": "setStatus",
            "statusKey": mcp::TOOLS_STATUS_KEY,
            "statusText": oversized,
        }));
        assert!(mcp_events(&mut adapter).is_empty());
    }

    #[tokio::test]
    async fn a_normal_restart_clears_the_previous_snapshot() {
        let (mut adapter, _root) = adapter_with_known(&[("canterlot", "mcp__canterlot")]);
        observe(&mut adapter, "runtime-1", &["mcp__canterlot"]);
        adapter.stop_for_restart().await;
        let rows = mcp_events(&mut adapter);
        assert_eq!(rows.len(), 2);
        assert!(rows[1].is_empty());
    }

    fn adapter_with_late(
        command: Uuid,
        attempt: u32,
        failed: bool,
    ) -> (PiAdapter, tempfile::TempDir) {
        let root = tempfile::TempDir::new().unwrap();
        let mut adapter = PiAdapter::new(
            PiConfig::default(),
            root.path().join("exec"),
            Duration::from_secs(1),
        );
        let mut translator = Translator::new("session", Uuid::now_v7(), "mock/m");
        translator.begin_run(command);
        adapter.translator = Some(translator);
        adapter.running = true;
        adapter.late_prompt = Some(LatePrompt {
            proof_id: input::proof_id(command, attempt),
            command_id: command,
            attempt,
            command_failed: failed,
        });
        (adapter, root)
    }

    fn late_frame(command: Uuid, attempt: u32, data: Value) -> Value {
        json!({
            "type": "response",
            "id": input::proof_id(command, attempt),
            "command": "prompt",
            "success": true,
            "data": data,
        })
    }

    fn drain(adapter: &mut PiAdapter) -> Vec<AdapterEvent> {
        std::mem::take(&mut adapter.events).into_iter().collect()
    }

    #[test]
    fn a_late_started_proves_once_and_a_wrong_attempt_does_not_poison() {
        let command = Uuid::now_v7();
        let (mut adapter, _root) = adapter_with_late(command, 1, false);
        adapter.on_response(late_frame(command, 2, json!({"disposition": "started"})));
        assert!(drain(&mut adapter).is_empty());
        assert!(
            adapter.late_prompt.is_some(),
            "a foreign id is not a refusal"
        );
        adapter.on_response(late_frame(command, 1, json!({"disposition": "started"})));
        let events = drain(&mut adapter);
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(matches!(
            events[0],
            AdapterEvent::InputAccepted { command_id } if command_id == command
        ));
        assert!(adapter.late_prompt.is_none());
        adapter.on_response(late_frame(command, 1, json!({"disposition": "started"})));
        assert!(
            drain(&mut adapter).is_empty(),
            "a duplicate proves nothing more"
        );
    }

    #[test]
    fn an_invalid_matched_late_response_poisons_without_proof() {
        let command = Uuid::now_v7();
        let mut frames = vec![
            json!({"type": "response", "id": input::proof_id(command, 1), "command": "prompt",
                   "success": false, "error": "late refusal"}),
            json!({"type": "response", "id": input::proof_id(command, 1), "command": "steer",
                   "success": true, "data": {"disposition": "queued"}}),
            late_frame(command, 1, json!({"disposition": "bogus"})),
            late_frame(command, 1, json!({})),
            late_frame(command, 1, json!({"disposition": 125})),
            json!({"type": "event", "id": input::proof_id(command, 1), "command": "prompt",
                   "success": true, "data": {"disposition": "started"}}),
        ];
        for frame in frames.drain(..) {
            let (mut adapter, _root) = adapter_with_late(command, 1, false);
            adapter.on_response(frame);
            assert!(
                drain(&mut adapter).is_empty(),
                "an invalid matched response proves nothing"
            );
            assert!(adapter.late_prompt.is_none(), "the retention is poisoned");
            assert_eq!(
                adapter.translator.as_ref().and_then(Translator::command),
                Some(command),
                "only the proof is poisoned, the run stays attributed"
            );
        }
    }

    #[test]
    fn a_late_proof_for_a_changed_run_is_refused() {
        let command = Uuid::now_v7();
        let other = Uuid::now_v7();
        let (mut adapter, _root) = adapter_with_late(command, 1, false);
        adapter
            .translator
            .as_mut()
            .expect("translator")
            .begin_run(other);
        adapter.on_response(late_frame(command, 1, json!({"disposition": "started"})));
        assert!(drain(&mut adapter).is_empty());
        assert!(adapter.late_prompt.is_none());
        assert_eq!(
            adapter.translator.as_ref().and_then(Translator::command),
            Some(other),
            "the new run is not abandoned for the stale proof"
        );
    }

    #[test]
    fn a_late_proof_after_the_turn_finished_is_refused() {
        let command = Uuid::now_v7();
        let (mut adapter, _root) = adapter_with_late(command, 1, false);
        // Конец хода приходит раньше ответа: удержание отравлено поглощением
        // конца, и запоздалый ответ не воскрешает закрытый ход.
        adapter.handle_frame(json!({"type": "agent_settled", "aborted": false}));
        let events = drain(&mut adapter);
        assert!(events.iter().any(|event| matches!(
            event,
            AdapterEvent::RunFinished { input_command_id, .. } if *input_command_id == command
        )));
        assert!(adapter.late_prompt.is_none());
        adapter.on_response(late_frame(command, 1, json!({"disposition": "started"})));
        assert!(drain(&mut adapter).is_empty());
        assert!(adapter.late_prompt.is_none());
    }

    #[test]
    fn a_late_handled_ends_exactly_once_after_acceptance() {
        for (failed, end) in [(false, RunEnd::Completed), (true, RunEnd::Failed)] {
            let command = Uuid::now_v7();
            let (mut adapter, _root) = adapter_with_late(command, 1, failed);
            adapter.on_response(late_frame(command, 1, json!({"disposition": "handled"})));
            let events = drain(&mut adapter);
            assert_eq!(events.len(), 3, "{events:?}");
            assert!(matches!(
                events[0],
                AdapterEvent::InputAccepted { command_id } if command_id == command
            ));
            assert!(matches!(
                &events[1],
                AdapterEvent::RunFinished { input_command_id, end: actual, .. }
                    if *input_command_id == command && *actual == end
            ));
            assert!(matches!(
                events[2],
                AdapterEvent::Phase {
                    phase: Phase::AwaitingInput,
                    ..
                }
            ));
            adapter.on_response(late_frame(command, 1, json!({"disposition": "handled"})));
            assert!(
                drain(&mut adapter).is_empty(),
                "a duplicate handled ends nothing twice"
            );
        }
    }

    #[test]
    fn a_late_queued_proves_and_notes_the_queue() {
        let command = Uuid::now_v7();
        let (mut adapter, _root) = adapter_with_late(command, 3, false);
        adapter.on_response(late_frame(command, 3, json!({"disposition": "queued"})));
        let events = drain(&mut adapter);
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(matches!(
            events[0],
            AdapterEvent::InputAccepted { command_id } if command_id == command
        ));
    }

    #[test]
    fn a_malformed_late_response_then_real_events_finish_the_same_command() {
        let command = Uuid::now_v7();
        let (mut adapter, _root) = adapter_with_late(command, 1, false);
        adapter.handle_frame(late_frame(command, 1, json!({"disposition": "bogus"})));
        assert!(
            drain(&mut adapter).is_empty(),
            "a malformed reply proves nothing"
        );
        assert!(adapter.late_prompt.is_none(), "the retention is poisoned");
        assert_eq!(
            adapter.translator.as_ref().and_then(Translator::command),
            Some(command),
            "the run is not abandoned for a malformed reply"
        );
        // Хороший дубликат того же id доказательство не воскрешает.
        adapter.handle_frame(late_frame(command, 1, json!({"disposition": "started"})));
        assert!(drain(&mut adapter).is_empty());
        // Настоящие события хода приходят с тем же command_id, а не с nil.
        adapter.handle_frame(json!({"type": "agent_settled", "aborted": false}));
        let events = drain(&mut adapter);
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(matches!(
            &events[0],
            AdapterEvent::RunFinished { input_command_id, end: RunEnd::Completed, .. }
                if *input_command_id == command
        ));
        assert!(
            !events.iter().any(|event| matches!(
                event,
                AdapterEvent::InputAccepted { .. } | AdapterEvent::InputRejected { .. }
            )),
            "no receipt is manufactured from an invalid reply: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_restart_poisons_the_late_retention() {
        let command = Uuid::now_v7();
        let (mut adapter, _root) = adapter_with_late(command, 1, false);
        adapter.stop_for_restart().await;
        assert!(adapter.late_prompt.is_none());
        adapter.on_response(late_frame(command, 1, json!({"disposition": "started"})));
        assert!(drain(&mut adapter).is_empty());
    }

    // --- Доказательство устоявшейся границы: синтетические кадры и файл ---

    const SETTLED_TEST_NONCE: &str = "0123456789abcdef0123456789abcdef";
    const SETTLED_TEST_NAME: &str =
        "2026-12-02T05-47-05-674Z_00000000-0000-0000-0000-000000000001.jsonl";
    const SETTLED_TEST_SID: &str = "00000000-0000-0000-0000-000000000001";

    fn settled_line(value: Value) -> String {
        value.to_string()
    }

    fn settled_pair(
        user_id: &str,
        parent: Option<&str>,
        assistant_id: &str,
        text: &str,
        answer: &str,
        msg: &str,
    ) -> Vec<String> {
        vec![
            settled_line(json!({"type": "message", "id": user_id, "parentId": parent,
                        "timestamp": "2026-12-02T05:47:05.674Z",
                        "message": {"role": "user",
                                    "content": [{"type": "text", "text": text}],
                                    "timestamp": 1760000000000i64}})),
            settled_line(
                json!({"type": "message", "id": assistant_id, "parentId": user_id,
                        "timestamp": "2026-12-02T05:47:06.674Z",
                        "message": {"role": "assistant",
                                    "content": [{"type": "text", "text": answer,
                                                 "textSignature": json!({"v": 1, "id": msg}).to_string()}],
                                    "api": "openai-responses", "provider": "fake-provider",
                                    "model": "fake-model", "stopReason": "stop",
                                    "timestamp": 1760000001000i64}}),
            ),
        ]
    }

    fn settled_preamble(cwd: &str) -> Vec<String> {
        vec![
            settled_line(
                json!({"type": "session", "version": 3, "id": SETTLED_TEST_SID,
                        "timestamp": "2026-12-02T05:47:05.674Z", "cwd": cwd}),
            ),
            settled_line(json!({"type": "model_change", "id": "m1", "parentId": null,
                        "timestamp": "2026-12-02T05:47:05.674Z",
                        "provider": "fake-provider", "modelId": "fake-model"})),
            settled_line(
                json!({"type": "thinking_level_change", "id": "t1", "parentId": "m1",
                        "timestamp": "2026-12-02T05:47:05.674Z", "thinkingLevel": "off"}),
            ),
            settled_line(json!({"type": "message", "id": "s1", "parentId": "t1",
                        "timestamp": "2026-12-02T05:47:05.674Z",
                        "message": {"role": "system", "content": "",
                                    "sections": {"preamble": "boot", "cwd": "work"},
                                    "timestamp": 1760000000000i64}})),
        ]
    }

    fn settled_bytes(lines: &[String]) -> Vec<u8> {
        let mut text = lines.join("\n");
        text.push('\n');
        text.into_bytes()
    }

    struct SettledFx {
        adapter: PiAdapter,
        _dir: tempfile::TempDir,
        pinned: PathBuf,
        command: Uuid,
        final_bytes: Vec<u8>,
        leaf: &'static str,
        count: u64,
        anchor: &'static str,
    }

    fn settled_fx(fresh: bool, opt_in: bool, text: &str) -> SettledFx {
        let dir = tempfile::TempDir::new().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let sessions = root.join("sessions");
        let project = root.join("project");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&project).unwrap();
        let sessions = fs::canonicalize(&sessions).unwrap();
        let project = fs::canonicalize(&project).unwrap();
        let cwd = project.to_string_lossy().to_string();
        let pinned = sessions.join(SETTLED_TEST_NAME);
        let mut lines = settled_preamble(&cwd);
        if !fresh {
            let first = settled_pair("u1", Some("s1"), "a1", "alpha", "answer one", "msg1");
            let baseline: Vec<String> = settled_preamble(&cwd)
                .into_iter()
                .chain(first.iter().cloned())
                .collect();
            fs::write(&pinned, settled_bytes(&baseline)).unwrap();
            lines.extend(first);
            lines.extend(settled_pair(
                "u2",
                Some("a1"),
                "a2",
                text,
                "answer two",
                "msg2",
            ));
            settled_adapter(
                dir, root, project, pinned, cwd, fresh, opt_in, lines, "a2", 7, "u2",
            )
        } else {
            lines.extend(settled_pair(
                "u1",
                Some("s1"),
                "a1",
                text,
                "answer one",
                "msg1",
            ));
            settled_adapter(
                dir, root, project, pinned, cwd, fresh, opt_in, lines, "a1", 5, "u1",
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn settled_adapter(
        dir: tempfile::TempDir,
        _root: PathBuf,
        project: PathBuf,
        pinned: PathBuf,
        cwd: String,
        fresh: bool,
        opt_in: bool,
        lines: Vec<String>,
        leaf: &'static str,
        count: u64,
        anchor: &'static str,
    ) -> SettledFx {
        let command = Uuid::parse_str("00000000-0000-0000-0000-0000000000aa").unwrap();
        let final_bytes = settled_bytes(&lines);
        let mut adapter = PiAdapter::new(
            PiConfig::default(),
            dir.path().join("exec"),
            Duration::from_secs(5),
        );
        if opt_in {
            adapter = adapter.with_settled_source();
        }
        let pinned_text = pinned.to_string_lossy().to_string();
        let mut translator = Translator::new(&pinned_text, Uuid::now_v7(), "mock/m");
        translator.begin_run(command);
        adapter.translator = Some(translator);
        // Фикстура всегда моделирует свежее создание: `fresh` здесь лишь
        // «файла ещё нет» (первый ход) против «первый ход уже был в этом же
        // процессе» (второй обычный ввод, файл уже на месте).
        adapter.settled_inputs_sent = !fresh;
        adapter.spec = Some(StartSpec {
            execution_id: Uuid::parse_str("00000000-0000-0000-0000-0000000000e1").unwrap(),
            generation: 1,
            workdir: project,
            native_conversation_id: None,
            profile: "pi".into(),
            model: "mock/m".into(),
            effort: "low".into(),
            permission_mode: "owner".into(),
            instructions: crate::adapter::InstructionSpec {
                mode: crate::adapter::InstructionMode::Clean,
                text: String::new(),
                preset_id: None,
                revision: 0,
                title: String::new(),
            },
            isolate_mcp: false,
            prompt_suggestions: false,
            inline_suggestion_revision: 0,
            disable_claude_auto_memory: false,
            fork: None,
        });
        let start_count = 2;
        let start_text = json!({
            "v": 1, "kind": "start", "seq": 1, "nonce": SETTLED_TEST_NONCE, "pid": 4242,
            "sessionId": SETTLED_TEST_SID, "sessionFile": pinned_text, "cwd": cwd,
            "leaf": "t1", "idle": true, "pending": false,
            "hasCountApi": true, "countApi": start_count, "count": start_count,
            "digest": "00".repeat(32), "canonicalBytes": 10,
        })
        .to_string();
        let creator_root = pinned.parent().expect("pinned parent").to_path_buf();
        // Тестовая инъекция идентичности: только в cfg(test), только здесь.
        adapter.settled_synthetic_identity = true;
        adapter.settled_runtime = Some(SettledRuntime {
            nonce: SETTLED_TEST_NONCE.to_owned(),
            socket: dir.path().join("settled.sock"),
            socket_dir: dir.path().to_path_buf(),
            socket_dir_owned: false,
            creator_root,
            execution_id: Uuid::parse_str("00000000-0000-0000-0000-0000000000e1").unwrap(),
            generation: 1,
            process_epoch: Uuid::parse_str("00000000-0000-0000-0000-0000000000e2").unwrap(),
            pid: 4242,
            start_ticks: 9,
            version: settled::SETTLED_VERSION,
            cwd,
            fresh_spawn: true,
            start_witness: settled::parse_witness(&start_text),
            last_seq: 1,
            confirm_seq: 0,
            poisoned: false,
        });
        SettledFx {
            adapter,
            _dir: dir,
            pinned,
            command,
            final_bytes,
            leaf,
            count,
            anchor,
        }
    }

    fn settled_witness_frame(fx: &SettledFx, kind: &str, seq: u64, req: Option<&str>) -> Value {
        use sha2::{Digest as _, Sha256};
        let all = &fx.final_bytes;
        let header_end = all.iter().position(|byte| *byte == b'\n').unwrap() + 1;
        let body = &all[header_end..];
        let mut text = json!({
            "v": 1, "kind": kind, "seq": seq, "nonce": SETTLED_TEST_NONCE, "pid": 4242,
            "sessionId": SETTLED_TEST_SID,
            "sessionFile": fx.pinned.to_string_lossy().to_string(),
            "cwd": fx.adapter.settled_runtime.as_ref().expect("runtime").cwd.clone(),
            "leaf": fx.leaf, "idle": true, "pending": false,
            "hasCountApi": true, "countApi": fx.count, "count": fx.count,
            "digest": body.iter().fold(String::new(), |acc, _| acc),
            "canonicalBytes": body.len(),
        });
        text["digest"] = Value::String(
            Sha256::digest(body)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        );
        if let Some(req) = req {
            text["req"] = Value::String(req.to_owned());
        }
        json!({
            "type": "extension_ui_request", "method": "setStatus",
            "statusKey": SETTLED_STATUS_KEY, "statusText": text.to_string(),
        })
    }

    fn settled_input(command: Uuid, text: &str) -> Transmission {
        Transmission {
            command_id: command,
            attempt: 1,
            text: text.into(),
            files: Vec::new(),
            settings: None,
        }
    }

    /// Подготовить кандидата, «дописать» ход в файл и принять устоявшегося
    /// свидетеля; возвращает адаптер, готовый к окну конца хода.
    fn settled_ready(fresh: bool, text: &str) -> SettledFx {
        settled_ready_with(settled_fx(fresh, true, text), fresh, text)
    }

    fn settled_ready_with(mut fx: SettledFx, fresh: bool, text: &str) -> SettledFx {
        let input = settled_input(fx.command, text);
        let body = input::prompt_frame(&input, true).unwrap();
        let pending = fx
            .adapter
            .prepare_settled_pending(&input, &body)
            .expect("ordinary text is a settled candidate");
        if fresh {
            assert!(pending.cursor.is_first_input());
        }
        fx.adapter.settled_pending = Some(pending);
        fs::write(&fx.pinned, &fx.final_bytes).unwrap();
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "settled", 2, None));
        fx
    }

    fn settled_open_finishing(fx: &mut SettledFx) {
        let deadline = fx.adapter.finishing_deadline();
        let (settled, closed) =
            fx.adapter
                .take_settled_for_finishing(fx.command, RunEnd::Completed, None, deadline);
        assert!(settled.is_some() && !closed, "candidate enters finishing");
        fx.adapter.finishing = Some(Finishing {
            input_command_id: fx.command,
            usage: Vec::new(),
            end: RunEnd::Completed,
            error_category: None,
            stats_id: "canterlot_stats_0".to_owned(),
            deadline,
            stats_result: None,
            settled,
            settled_closed: closed,
            settled_verify_rx: None,
            settled_verify_task: None,
            settled_ready: None,
        });
    }

    /// Исход фоновой сверки по каналу, как его читает `next_event`.
    async fn settled_outcome(adapter: &PiAdapter) -> Option<SettledSourceEvidence> {
        let rx = adapter
            .finishing
            .as_ref()
            .and_then(|finishing| finishing.settled_verify_rx.clone())
            .expect("verify receiver installed");
        let mut guard = rx.lock().await;
        match tokio::time::timeout(Duration::from_secs(10), guard.recv()).await {
            Ok(Some(outcome)) => outcome,
            _ => None,
        }
    }

    /// Сигнал неудачи подтверждения по каналу задачи соединения.
    async fn settled_fail_signal(adapter: &PiAdapter) {
        let rx = adapter
            .finishing
            .as_ref()
            .and_then(|finishing| finishing.settled.as_ref())
            .and_then(|active| active.fail_rx.clone())
            .expect("confirm failure receiver installed");
        let mut guard = rx.lock().await;
        let signal = tokio::time::timeout(Duration::from_secs(10), guard.recv()).await;
        assert!(
            matches!(signal, Ok(Some(()))),
            "failed confirmation signals promptly"
        );
    }

    fn settled_stats_frame() -> Value {
        json!({"type": "response", "id": "canterlot_stats_0",
               "command": "get_session_stats", "success": true,
               "data": {"contextUsage": {"tokens": 123, "contextWindow": 999}}})
    }

    #[tokio::test]
    async fn settled_evidence_completes_once_for_first_and_second_turns() {
        for (fresh, text) in [(true, "alpha"), (false, "beta")] {
            let mut fx = settled_ready(fresh, text);
            settled_open_finishing(&mut fx);
            // Статистика пришла раньше подтверждений: конец хода ждёт.
            fx.adapter.handle_frame(settled_stats_frame());
            assert!(
                !drain(&mut fx.adapter)
                    .iter()
                    .any(|event| matches!(event, AdapterEvent::RunFinished { .. })),
                "RunFinished waits for the settled evidence"
            );
            fx.adapter
                .handle_frame(settled_witness_frame(&fx, "confirm", 3, Some("s1")));
            assert!(
                fx.adapter
                    .take_settled_source_evidence(fx.command)
                    .is_none()
            );
            fx.adapter
                .handle_frame(settled_witness_frame(&fx, "confirm", 4, Some("s2")));
            // Фоновая сверка ещё не принята: доказательство не опубликовано.
            assert!(
                fx.adapter
                    .take_settled_source_evidence(fx.command)
                    .is_none(),
                "evidence is held until the matching RunFinished"
            );
            let outcome = settled_outcome(&fx.adapter).await;
            fx.adapter.on_settled_verify_outcome(outcome);
            let events = drain(&mut fx.adapter);
            assert!(
                events.iter().any(|event| matches!(
                    event,
                    AdapterEvent::RunFinished {
                        context_tokens: 123,
                        context_window_tokens: 999,
                        ..
                    }
                )),
                "stats survive the evidence wait: {events:?}"
            );
            let evidence = fx
                .adapter
                .take_settled_source_evidence(fx.command)
                .expect("evidence completes after two confirms and file proof");
            assert_eq!(evidence.anchor_entry_id(), fx.anchor);
            assert_eq!(evidence.command_id(), fx.command);
            assert!(
                fx.adapter
                    .take_settled_source_evidence(fx.command)
                    .is_none(),
                "evidence is taken exactly once"
            );
        }
    }

    #[tokio::test]
    async fn late_evidence_identity_is_the_pinned_file_not_the_header_id() {
        let mut fx = settled_ready(false, "beta");
        settled_open_finishing(&mut fx);
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "confirm", 3, Some("s1")));
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "confirm", 4, Some("s2")));
        let outcome = settled_outcome(&fx.adapter).await;
        fx.adapter.on_settled_verify_outcome(outcome);
        fx.adapter.handle_frame(settled_stats_frame());
        let events = drain(&mut fx.adapter);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AdapterEvent::RunFinished { .. })),
            "stats-driven finish publishes the held evidence: {events:?}"
        );
        // Трейт-забор: родная идентичность — закреплённый файл запуска (как в
        // `Started`), попытка точная, повторный забор пуст.
        let late =
            Adapter::take_late_settled_evidence(&mut fx.adapter, fx.command, 1).expect("late");
        assert_eq!(late.native_session_id, fx.pinned.to_string_lossy());
        assert_eq!(late.command_id, fx.command);
        assert_eq!(late.attempt, 1);
        assert!(late.fresh);
        assert!(
            Adapter::take_late_settled_evidence(&mut fx.adapter, fx.command, 1).is_none(),
            "one take only"
        );
    }

    #[test]
    fn settled_non_fresh_runtime_never_prepares_a_candidate() {
        // Решение запуска (`settled::settled_creator_root`) этот случай
        // отклоняет до рантайма; здесь — вторая линия обороны на случай
        // собранного вручную состояния.
        let mut fx = settled_fx(false, true, "beta");
        fx.adapter
            .settled_runtime
            .as_mut()
            .expect("runtime")
            .fresh_spawn = false;
        let input = settled_input(fx.command, "beta");
        let body = input::prompt_frame(&input, true).unwrap();
        assert!(
            fx.adapter.prepare_settled_pending(&input, &body).is_none(),
            "non-fresh launches are ineligible even with a bound runtime"
        );
    }

    #[test]
    fn settled_disabled_adapter_never_prepares_a_candidate() {
        let fx = settled_fx(false, false, "beta");
        let input = settled_input(fx.command, "beta");
        let body = input::prompt_frame(&input, true).unwrap();
        assert!(fx.adapter.prepare_settled_pending(&input, &body).is_none());
    }

    #[tokio::test]
    async fn settled_late_and_duplicate_witnesses_poison_the_candidate() {
        // Дубликат устоявшегося свидетеля до конца хода.
        let mut fx = settled_ready(false, "beta");
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "settled", 3, None));
        assert!(
            fx.adapter
                .settled_pending
                .as_ref()
                .is_some_and(|pending| pending.spoiled),
            "a second settled witness spoils the candidate"
        );
        // Запоздалый свидетель уже в окне конца хода.
        let mut fx = settled_ready(false, "beta");
        settled_open_finishing(&mut fx);
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "settled", 3, None));
        fx.adapter.handle_frame(settled_stats_frame());
        let events = drain(&mut fx.adapter);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AdapterEvent::RunFinished { .. }))
        );
        assert!(
            fx.adapter
                .take_settled_source_evidence(fx.command)
                .is_none()
        );
        // Подтверждение с неверным запросом отклоняется без доказательства.
        let mut fx = settled_ready(false, "beta");
        settled_open_finishing(&mut fx);
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "confirm", 3, Some("other")));
        fx.adapter.handle_frame(settled_stats_frame());
        assert!(
            drain(&mut fx.adapter)
                .iter()
                .any(|event| matches!(event, AdapterEvent::RunFinished { .. }))
        );
        assert!(
            fx.adapter
                .take_settled_source_evidence(fx.command)
                .is_none()
        );
    }

    #[tokio::test]
    async fn settled_agent_start_in_finishing_abandons_evidence_but_not_the_run() {
        let mut fx = settled_ready(false, "beta");
        settled_open_finishing(&mut fx);
        fx.adapter.handle_frame(json!({"type": "agent_start"}));
        fx.adapter.handle_frame(settled_stats_frame());
        let events = drain(&mut fx.adapter);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AdapterEvent::RunFinished { .. }))
        );
        assert!(
            fx.adapter
                .take_settled_source_evidence(fx.command)
                .is_none()
        );
    }

    #[test]
    fn settled_response_outside_creator_root_is_ineligible() {
        let mut fx = settled_fx(true, true, "alpha");
        // Ответ Pi называет файл вне корня запуска:prepare обязан отказать,
        // даже если стартовый свидетель подстроен под этот же путь.
        let outside = fx
            .adapter
            .settled_runtime
            .as_ref()
            .expect("runtime")
            .creator_root
            .parent()
            .expect("creator parent")
            .join(format!("outside_{SETTLED_TEST_SID}.jsonl"));
        let outside_text = outside.to_string_lossy().to_string();
        let cwd = fx
            .adapter
            .settled_runtime
            .as_ref()
            .expect("runtime")
            .cwd
            .clone();
        let start_text = json!({
            "v": 1, "kind": "start", "seq": 1, "nonce": SETTLED_TEST_NONCE, "pid": 4242,
            "sessionId": SETTLED_TEST_SID, "sessionFile": outside_text, "cwd": cwd,
            "leaf": "t1", "idle": true, "pending": false,
            "hasCountApi": true, "countApi": 2, "count": 2,
            "digest": "00".repeat(32), "canonicalBytes": 10,
        })
        .to_string();
        fx.adapter.translator = Some(Translator::new(&outside_text, Uuid::now_v7(), "mock/m"));
        fx.adapter
            .settled_runtime
            .as_mut()
            .expect("runtime")
            .start_witness = settled::parse_witness(&start_text);
        let input = settled_input(fx.command, "alpha");
        let body = input::prompt_frame(&input, true).unwrap();
        assert!(
            fx.adapter.prepare_settled_pending(&input, &body).is_none(),
            "RPC path outside the creator root never becomes trusted"
        );
    }

    /// Настоящий сокетный сервер свидетельского протокола для теста:
    /// принимает соединение, отдаёт строку запроса тесту, отвечает успехом.
    fn settled_test_server(
        path: PathBuf,
    ) -> (
        Arc<std::sync::Mutex<std::sync::mpsc::Receiver<String>>>,
        Arc<AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let requests = Arc::new(std::sync::Mutex::new(rx));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = std::thread::spawn(move || {
            use std::io::{BufRead as _, BufReader, Write as _};
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let mut reader = BufReader::new(&stream);
                        let mut line = String::new();
                        if reader.read_line(&mut line).is_ok() && !line.trim().is_empty() {
                            let _ = tx.send(line);
                        }
                        let mut writer = &stream;
                        let _ = writer.write_all(b"{\"ok\":true,\"seq\":99}\n");
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::yield_now();
                    }
                    Err(_) => break,
                }
            }
        });
        (requests, stop, handle)
    }

    async fn settled_next_request(
        requests: &Arc<std::sync::Mutex<std::sync::mpsc::Receiver<String>>>,
    ) -> Value {
        let requests = requests.clone();
        let line = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::task::spawn_blocking(move || requests.lock().unwrap().recv()),
        )
        .await
        .expect("socket request within the deadline")
        .expect("request receiver task")
        .expect("socket request delivered");
        serde_json::from_str(line.trim()).expect("socket request is json")
    }

    #[tokio::test]
    async fn settled_connected_socket_confirmations_complete_evidence() {
        let mut fx = settled_fx(false, true, "beta");
        let socket_path = fx._dir.path().join("real-sock").join("csettled.sock");
        fs::create_dir_all(socket_path.parent().expect("socket parent")).unwrap();
        let (requests, stop, server) = settled_test_server(socket_path.clone());
        {
            let runtime = fx.adapter.settled_runtime.as_mut().expect("runtime");
            runtime.socket = socket_path;
            runtime.socket_dir_owned = false;
        }
        let mut fx = settled_ready_with(fx, false, "beta");
        settled_open_finishing(&mut fx);
        // Первая задача подтверждения реально соединяется и шлёт nonce+req.
        let first = settled_next_request(&requests).await;
        assert_eq!(first["nonce"], SETTLED_TEST_NONCE);
        assert_eq!(first["req"], "s1");
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "confirm", 3, Some("s1")));
        let second = settled_next_request(&requests).await;
        assert_eq!(second["nonce"], SETTLED_TEST_NONCE);
        assert_eq!(second["req"], "s2");
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "confirm", 4, Some("s2")));
        let outcome = settled_outcome(&fx.adapter).await;
        fx.adapter.on_settled_verify_outcome(outcome);
        assert!(
            fx.adapter
                .take_settled_source_evidence(fx.command)
                .is_none(),
            "ready evidence stays held until RunFinished is emitted"
        );
        fx.adapter.handle_frame(settled_stats_frame());
        let evidence = fx
            .adapter
            .take_settled_source_evidence(fx.command)
            .expect("connected confirmations complete the evidence");
        assert_eq!(evidence.anchor_entry_id(), fx.anchor);
        stop.store(true, Ordering::Relaxed);
        let _ = server.join();
    }

    #[tokio::test]
    async fn settled_failed_confirmation_closes_without_holding_the_turn() {
        let mut fx = settled_fx(false, true, "beta");
        {
            let runtime = fx.adapter.settled_runtime.as_mut().expect("runtime");
            runtime.socket = fx._dir.path().join("no-listener.sock");
        }
        let mut fx = settled_ready_with(fx, false, "beta");
        settled_open_finishing(&mut fx);
        settled_fail_signal(&fx.adapter).await;
        fx.adapter.on_settled_confirm_failed();
        fx.adapter.handle_frame(settled_stats_frame());
        let events = drain(&mut fx.adapter);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AdapterEvent::RunFinished { .. }))
        );
        assert!(
            fx.adapter
                .take_settled_source_evidence(fx.command)
                .is_none()
        );
    }

    #[tokio::test]
    async fn settled_ready_evidence_dropped_by_late_activity_before_stats() {
        let mut fx = settled_ready(false, "beta");
        settled_open_finishing(&mut fx);
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "confirm", 3, Some("s1")));
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "confirm", 4, Some("s2")));
        let outcome = settled_outcome(&fx.adapter).await;
        fx.adapter.on_settled_verify_outcome(outcome);
        assert!(
            fx.adapter
                .take_settled_source_evidence(fx.command)
                .is_none(),
            "held until RunFinished, not visible between confirm and stats"
        );
        fx.adapter.handle_frame(json!({"type": "agent_start"}));
        fx.adapter.handle_frame(settled_stats_frame());
        let events = drain(&mut fx.adapter);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AdapterEvent::RunFinished { .. }))
        );
        assert!(
            fx.adapter
                .take_settled_source_evidence(fx.command)
                .is_none(),
            "late activity before RunFinished drops the held evidence"
        );
    }

    #[tokio::test]
    async fn settled_timeout_finish_never_publishes_ready_evidence() {
        // Готовое доказательство без статистики: срок истекает обычным финишем
        // по таймауту — `RunFinished` ровно один, доказательства нет.
        let mut fx = settled_ready(false, "beta");
        settled_open_finishing(&mut fx);
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "confirm", 3, Some("s1")));
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "confirm", 4, Some("s2")));
        let outcome = settled_outcome(&fx.adapter).await;
        fx.adapter.on_settled_verify_outcome(outcome);
        assert!(
            fx.adapter
                .finishing
                .as_ref()
                .is_some_and(|finishing| finishing.settled_ready.is_some()),
            "evidence completed before the deadline"
        );
        fx.adapter.finish_run(0, 0, true, false);
        let events = drain(&mut fx.adapter);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AdapterEvent::RunFinished { .. }))
                .count(),
            1,
            "timeout finish emits RunFinished exactly once: {events:?}"
        );
        assert!(
            fx.adapter
                .take_settled_source_evidence(fx.command)
                .is_none(),
            "timeout finish never publishes ready evidence"
        );

        // Тот же готовый свидетель, но финиш уже после абсолютного срока:
        // публикация запрещена даже на обычном пути со статистикой.
        let mut fx = settled_ready(false, "beta");
        settled_open_finishing(&mut fx);
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "confirm", 3, Some("s1")));
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "confirm", 4, Some("s2")));
        let outcome = settled_outcome(&fx.adapter).await;
        fx.adapter.on_settled_verify_outcome(outcome);
        {
            let finishing = fx.adapter.finishing.as_mut().expect("finishing");
            finishing.stats_result = Some((7, 7));
            finishing.deadline = finishing
                .deadline
                .checked_sub(Duration::from_secs(10))
                .expect("deadline stays representable");
        }
        fx.adapter.maybe_finish_run();
        let events = drain(&mut fx.adapter);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AdapterEvent::RunFinished { .. }))
                .count(),
            1,
            "late finish still emits RunFinished exactly once: {events:?}"
        );
        assert!(
            fx.adapter
                .take_settled_source_evidence(fx.command)
                .is_none(),
            "emission after the absolute deadline never publishes"
        );
    }

    #[tokio::test]
    async fn settled_take_rechecks_the_live_identity() {
        let mut fx = settled_ready(false, "beta");
        settled_open_finishing(&mut fx);
        fx.adapter.handle_frame(settled_stats_frame());
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "confirm", 3, Some("s1")));
        fx.adapter
            .handle_frame(settled_witness_frame(&fx, "confirm", 4, Some("s2")));
        let outcome = settled_outcome(&fx.adapter).await;
        fx.adapter.on_settled_verify_outcome(outcome);
        // Доказательство опубликовано финишем; без живой идентичности
        // (синтетика выключена, процесса нет) забор обязан отказать.
        fx.adapter.settled_synthetic_identity = false;
        assert!(
            fx.adapter
                .take_settled_source_evidence(fx.command)
                .is_none(),
            "a missing process is never a valid identity at take time"
        );
    }

    #[tokio::test]
    async fn settled_restart_removes_only_the_owned_socket_dir() {
        let mut fx = settled_ready(false, "beta");
        let owned = fx._dir.path().join("csettled-owned");
        fs::create_dir_all(&owned).unwrap();
        let socket_file = owned.join("csettled.sock");
        fs::write(&socket_file, b"").unwrap();
        let foreign = fx._dir.path().join("foreign.sock");
        fs::write(&foreign, b"").unwrap();
        {
            let runtime = fx.adapter.settled_runtime.as_mut().expect("runtime");
            runtime.socket_dir = owned.clone();
            runtime.socket = socket_file.clone();
            runtime.socket_dir_owned = true;
        }
        fx.adapter.stop_for_restart().await;
        assert!(fx.adapter.settled_runtime.is_none());
        assert!(!owned.exists(), "owned socket dir removed on restart");
        assert!(foreign.exists(), "foreign files are never touched");
    }
}
