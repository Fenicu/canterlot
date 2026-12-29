use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use canterlot_proto::{
    limits::{
        MAX_SESSION_CATALOG_ENTRIES, MAX_SESSION_CATALOG_REPLY_BYTES, valid_session_catalog_name,
    },
    worker::v1::{
        AgentCallRequest, Command, ExecutionObservation, JournalCursor, JournalRecord,
        RequestSessionCatalog, SessionCatalogEntryKind, SessionCatalogReply, SessionCatalogStatus,
        StartExecution, command::Kind, record_body::Body,
    },
};
use tokio::{
    sync::{OnceCell, mpsc, watch},
    task::JoinHandle,
    time::Instant,
};
use uuid::Uuid;

use crate::{
    attachments::AttachmentSource,
    config::{
        ClaudeCodeConfig, CodexConfig, ExecutionConfig, OpenCodeConfig, SupervisorTimers,
        WorkerAttachmentsConfig,
    },
    media::MediaSink,
    session::WorkerError,
    session_store::StoreClient,
    store::{Accept, NamedGoLocalOptIn, NamedGoLocalOptInAuthorized, StoreError, WorkerStore},
    supervisor::ipc::IpcError,
};

mod group;
mod ipc_caps;
mod lost;
pub(crate) mod maintenance;
mod manager;
#[cfg(feature = "test-seams")]
#[doc(hidden)]
pub use manager::native_probe::NativeInputWitness;
#[cfg(all(test, feature = "test-seams"))]
pub(crate) use manager::{install_paired_actor, install_probe_test_actor};

mod procfs;
pub(crate) mod retired;
mod spawn;
mod worktree_queue;

use manager::{Msg, Start};

/// Одновременных запросов каталога на машину: больше хаб и не держит.
pub const MAX_SESSION_CATALOGS_PER_MACHINE: usize = 4;
/// Абсолютный срок запроса каталога от управляющего канала до ответа.
pub const SESSION_CATALOG_WAIT: Duration = Duration::from_secs(10);

/// Единственная точка, где бюджет каталога превращается в абсолютный срок.
pub(crate) fn session_catalog_deadline(after: Duration) -> Instant {
    Instant::now() + after
}

/// Неповторяемая привязка запроса к живому исполнению: исполнение, разговор,
/// поколение и номер соединения. Снимок делается синхронно при приёме запроса
/// и сверяется до записи в IPC и до выдачи ответа хабу.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SessionCatalogBinding {
    pub execution_id: Uuid,
    pub conversation_id: Uuid,
    pub generation: u64,
    pub attachment: u64,
}

/// Ожидание каталога в реестре исполнений. Ключ — `request_id`, который
/// чеканит хаб; `execution_id` нужен для предела «одно ожидание на исполнение».
pub(crate) struct PendingSessionCatalog {
    pub execution_id: Uuid,
}

/// Ожидание одного запроса каталога: снимается при любом выходе из вызова,
/// включая отмену будущего при обрыве управляющего канала.
struct SessionCatalogSlot {
    shared: Arc<Shared>,
    request_id: String,
    execution_id: Uuid,
    cancelled: Arc<Mutex<bool>>,
}

impl Drop for SessionCatalogSlot {
    fn drop(&mut self) {
        *self.cancelled.lock().expect("session catalog cancel lock") = true;
        // Снимается только своя запись: одинаковый request_id у чужого
        // исполнения не должен исчезнуть из-за этого ожидания.
        {
            let mut pending = self
                .shared
                .session_catalogs
                .lock()
                .expect("session catalog lock");
            if pending
                .get(&self.request_id)
                .is_some_and(|pending| pending.execution_id == self.execution_id)
            {
                pending.remove(&self.request_id);
            }
        }
        if let Some(sender) = self
            .shared
            .actors
            .lock()
            .expect("actors lock")
            .get(&self.execution_id)
        {
            let _ = sender.send(Msg::SessionCatalogCancel {
                request_id: self.request_id.clone(),
            });
        }
    }
}

/// Канонический непустой UUID: строка ровно та, что печатает `Uuid::to_string`.
fn canonical_uuid(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|parsed| parsed != Uuid::nil() && parsed.to_string() == text)
}

/// Запрос каталога допустим только в точной форме, которую чеканит хаб: путь,
/// имя навыка и исходный источник сюда не попадают. Всё остальное, включая
/// превышение размера, молча отбрасывается без эха.
pub(crate) fn valid_session_catalog_request(request: &RequestSessionCatalog) -> bool {
    use prost::Message as _;
    request.encoded_len() <= MAX_SESSION_CATALOG_REPLY_BYTES
        && matches!(request.harness.as_str(), "codex" | "pi" | "opencode")
        && request.execution_generation != 0
        && canonical_uuid(&request.request_id)
        && canonical_uuid(&request.conversation_id)
        && canonical_uuid(&request.execution_id)
}

/// Полная проверка ответа до отправки хабу: статус, снимок, строки и размер.
/// Эхо запроса сверяет вызывающий: здесь его формы достаточно.
pub(crate) fn valid_session_catalog_reply(reply: &SessionCatalogReply) -> bool {
    use prost::Message as _;
    if reply.encoded_len() > MAX_SESSION_CATALOG_REPLY_BYTES {
        return false;
    }
    let Some(request) = reply.request.as_ref() else {
        return false;
    };
    if !valid_session_catalog_request(request) {
        return false;
    }
    match reply.status {
        x if x == SessionCatalogStatus::Ready as i32 => {
            if !canonical_uuid(&reply.snapshot_id)
                || reply.entries.len() > MAX_SESSION_CATALOG_ENTRIES
            {
                return false;
            }
            let expected_kind = match request.harness.as_str() {
                "codex" => SessionCatalogEntryKind::CodexProjectSkill as i32,
                "pi" => SessionCatalogEntryKind::PiProjectSkill as i32,
                "opencode" => SessionCatalogEntryKind::OpencodeProjectSkill as i32,
                _ => return false,
            };
            let mut selections = std::collections::HashSet::new();
            let mut names = std::collections::HashSet::new();
            reply.entries.iter().all(|entry| {
                canonical_uuid(&entry.selection_id)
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

/// Безопасный исход обработки команды исполнением. Не содержит квитанций,
/// содержимого и внутренних идентичностей; предназначен для будущей проводки хаба.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedGoOutcome {
    NotNamed,
    Admitted,
    Duplicate,
    Stale,
    Rejected { reason: &'static str },
    Collision,
    DroppedInvalidId,
}

pub struct SjRelay {
    pub journal_id: Uuid,
    pub records: Vec<JournalRecord>,
}

/// Входные данные сборщика спеки: то, что воркер берёт из конфигурации исполнения.
pub struct SupervisorSpecParams<'a> {
    pub execution_id: Uuid,
    pub generation: u64,
    pub conversation_id: Uuid,
    pub agent_nice: u32,
    pub timers: &'a SupervisorTimers,
    pub data_dir: &'a Path,
    pub runtime_dir: Option<&'a Path>,
    pub claude_code: Option<ClaudeCodeConfig>,
    pub codex: Option<CodexConfig>,
    pub opencode: Option<OpenCodeConfig>,
    pub pi: Option<crate::config::PiConfig>,
    pub delegate_mcp_servers: &'a [String],
    /// Учётные записи только для опроса: именованные запуски и ввод по ним
    /// отклоняются сопровождением до открытия ключа.
    pub usage_only_go_sources: &'a BTreeSet<String>,
}

/// Собирает spec.toml ровно тем путём, что и воркер при запуске сопровождения:
/// базовая часть из `spawn::base_spec_toml`, таблицы адаптеров и MCP из
/// `manager::insert_spec_tables`, сериализация `toml::to_string`. Этот же сборщик
/// вызывается в `manager::spawn_sequence` перед записью файла, поэтому проверка
/// формы не может разойтись с тем, что воркер реально пишет на диск.
pub fn supervisor_spec_toml(params: &SupervisorSpecParams<'_>) -> Result<String, ExecError> {
    let socket = spawn::socket_path(params.data_dir, params.execution_id, params.runtime_dir)?;
    let base = spawn::base_spec_toml(
        params.execution_id,
        params.generation,
        params.conversation_id,
        params.agent_nice,
        params.timers,
        &socket,
        &params.data_dir.join(".cli-versions.json"),
    );
    let mut spec: toml::Value = toml::from_str(&base).map_err(|_| ExecError::Verify("spec"))?;
    let adapters = AdapterConfig {
        claude_code: params.claude_code.clone(),
        codex: params.codex.clone(),
        opencode: params.opencode.clone(),
        pi: params.pi.clone(),
    };
    manager::insert_spec_tables(&mut spec, &adapters, params.delegate_mcp_servers)?;
    if !params.usage_only_go_sources.is_empty() {
        let table = spec.as_table_mut().ok_or(ExecError::Verify("spec"))?;
        let sources: Vec<&str> = params
            .usage_only_go_sources
            .iter()
            .map(String::as_str)
            .collect();
        table.insert(
            "usage_only_go_sources".into(),
            toml::Value::try_from(sources).map_err(|_| ExecError::Verify("spec"))?,
        );
    }
    toml::to_string(&spec).map_err(|_| ExecError::Verify("spec"))
}

/// Нативная спека закрепляет отдельное семейство до первого кадра IPC.
/// Обычный сборщик по-прежнему выдаёт прежнюю форму.
pub fn supervisor_spec_toml_with_native_go(
    params: &SupervisorSpecParams<'_>,
    native: &crate::supervisor::NativeGoSpec,
) -> Result<String, ExecError> {
    if native.machine_id.is_nil()
        || native.restore_generation.is_nil()
        || native.go_profiles.is_empty()
    {
        return Err(ExecError::Verify("native_go_spec"));
    }
    let base = supervisor_spec_toml(params)?;
    let mut spec: toml::Table = toml::from_str(&base).map_err(|_| ExecError::Verify("spec"))?;
    spec.insert(
        "native_go".into(),
        toml::Value::try_from(native).map_err(|_| ExecError::Verify("native_go_spec"))?,
    );
    toml::to_string(&spec).map_err(|_| ExecError::Verify("spec"))
}

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error(transparent)]
    Store(#[from] WorkerError),
    #[error("execution I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("supervisor ipc failed: {0}")]
    Ipc(#[from] IpcError),
    #[error("invalid command")]
    InvalidCommand,
    #[error("supervisor did not attach in time")]
    AttachTimeout,
    #[error("supervisor verification failed: {0}")]
    Verify(&'static str),
    #[error("execution manager is shut down")]
    Shutdown,
}

/// Вызов инструмента агента в хаб через канал данных; реализацию ставит сессия.
#[async_trait::async_trait]
pub trait AgentCaller: Send + Sync {
    async fn call(
        &self,
        request: AgentCallRequest,
    ) -> Result<canterlot_proto::worker::v1::AgentCallResponse, tonic::Status>;
}

/// Срок RPC вызова инструмента агента по каналу данных.
pub const AGENT_CALL_RPC_TIMEOUT: Duration = Duration::from_secs(15);
/// Срок управляющей службы: чуть дольше RPC, чтобы менеджер ответил первым.
pub const AGENT_CALL_TIMEOUT: Duration = Duration::from_secs(20);

const WAIT_TOOL: &str = "sessions.wait";
const WAIT_DEFAULT_SECONDS: u64 = 120;
const WAIT_MAX_SECONDS: u64 = 300;
/// Запас сверх ожидания: опрос хаба, сеть и разбор ответа.
const WAIT_RPC_SLACK: Duration = Duration::from_secs(10);
const WAIT_SUPERVISOR_SLACK: Duration = Duration::from_secs(15);

const JOB_RUN_TOOL: &str = "job.run";
const JOB_WAIT_DEFAULT_SECONDS: u64 = 20;
const JOB_WAIT_MAX_SECONDS: u64 = 60;
/// Запас сверх ожидания задачи: заявка, опрос и разбор ответа.
const JOB_RPC_SLACK: Duration = Duration::from_secs(15);
const JOB_SUPERVISOR_SLACK: Duration = Duration::from_secs(20);

/// Сроки одного вызова: у каждого уровня свой, управляющая служба всегда позже менеджера.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallDeadlines {
    pub supervisor: Duration,
    pub rpc: Duration,
}

/// Блокирующее ожидание сессии держится столько, сколько просила модель, плюс запас;
/// остальные инструменты отвечают быстро.
pub fn deadline_for(tool: &str, arguments: &serde_json::Value) -> CallDeadlines {
    if tool == JOB_RUN_TOOL {
        // Ждущий хаба держит вызов до `wait_seconds`: воркер заказчика обязан дать больше, иначе
        // итог ушёл бы в оборванный вызов.
        let seconds = arguments
            .get("wait_seconds")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(JOB_WAIT_DEFAULT_SECONDS)
            .min(JOB_WAIT_MAX_SECONDS);
        let wait = Duration::from_secs(seconds);
        return CallDeadlines {
            supervisor: wait + JOB_SUPERVISOR_SLACK,
            rpc: wait + JOB_RPC_SLACK,
        };
    }
    if tool != WAIT_TOOL {
        return CallDeadlines {
            supervisor: AGENT_CALL_TIMEOUT,
            rpc: AGENT_CALL_RPC_TIMEOUT,
        };
    }
    let seconds = arguments
        .get("timeout_seconds")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(WAIT_DEFAULT_SECONDS)
        .clamp(1, WAIT_MAX_SECONDS);
    let wait = Duration::from_secs(seconds);
    CallDeadlines {
        supervisor: wait + WAIT_SUPERVISOR_SLACK,
        rpc: wait + WAIT_RPC_SLACK,
    }
}

/// Выполняет вызов инструмента агента от имени исполнения: заполняет идентификатор
/// и поколение из состояния управляющей службы. Без сессии хаба — быстрый отказ;
/// `UNIMPLEMENTED` старшего хаба — отдельная ошибка. В журнал попадают только
/// инструмент, идентификатор вызова и код исхода, не аргументы и не результат.
pub async fn agent_call(
    caller: Option<Arc<dyn AgentCaller>>,
    execution_id: Uuid,
    generation: u64,
    call_id: Uuid,
    tool: String,
    arguments: serde_json::Value,
) -> crate::adapter::AgentCallResult {
    use crate::adapter::AgentCallResult;
    let outcome = |result: AgentCallResult| {
        let outcome = match &result {
            AgentCallResult::Ok(_) => "ok",
            AgentCallResult::Err { code, .. } => code.as_str(),
        };
        tracing::info!(
            kind = "agent_call",
            tool = %tool,
            call_id = %call_id,
            outcome = outcome,
            "agent call finished"
        );
        result
    };
    let Some(caller) = caller else {
        return outcome(AgentCallResult::Err {
            code: "hub_unreachable".into(),
            message: "нет связи с хабом".into(),
        });
    };
    let arguments_json = serde_json::to_string(&arguments).unwrap_or_default();
    let response = tokio::time::timeout(
        deadline_for(&tool, &arguments).rpc,
        caller.call(AgentCallRequest {
            execution_id: execution_id.to_string(),
            generation,
            call_id: call_id.to_string(),
            tool: tool.clone(),
            arguments_json,
        }),
    )
    .await;
    match response {
        Err(_) => outcome(AgentCallResult::Err {
            code: "hub_timeout".into(),
            message: "хаб не ответил вовремя".into(),
        }),
        Ok(Err(status)) => outcome(AgentCallResult::Err {
            code: if status.code() == tonic::Code::Unimplemented {
                "hub_unsupported"
            } else {
                "hub_error"
            }
            .into(),
            message: "хаб отклонил вызов".into(),
        }),
        Ok(Ok(response)) => {
            if response.error_code.is_empty() {
                match serde_json::from_str(&response.result_json) {
                    Ok(value) => outcome(AgentCallResult::Ok(value)),
                    Err(_) => outcome(AgentCallResult::Err {
                        code: "hub_error".into(),
                        message: "некорректный ответ хаба".into(),
                    }),
                }
            } else {
                outcome(AgentCallResult::Err {
                    code: response.error_code,
                    message: response.error_message,
                })
            }
        }
    }
}

pub(crate) struct ExecInfo {
    pub conversation_id: Uuid,
    pub generation: u64,
    pub state: String,
    pub outcome: String,
    pub attached: bool,
    /// Номер текущей привязки к живому сопровождению: растёт при каждой
    /// замене соединения, чтобы запоздавший запрос не ушёл новому.
    pub attachment_epoch: u64,
    pub sj_journal_id: Option<Uuid>,
    pub last_seq: u64,
    pub acked_seq: u64,
    pub retired: bool,
    pub cj_terminal_seq: Option<u64>,
    /// Беседа агента, которую ведёт исполнение: её историю не предлагают для продолжения.
    pub native_conversation_id: Option<String>,
    /// Журнал потерянного сопровождения: его точка продолжения нужна сессии, даже когда
    /// исполнение для наблюдений уже списано.
    pub lost_journal: bool,
}
#[cfg(test)]
pub(crate) struct TestActor(mpsc::UnboundedReceiver<Msg>);

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TestSignal {
    Ack(u64),
    Replay(u64),
}

#[cfg(test)]
impl TestActor {
    pub(crate) fn signals(&mut self) -> Vec<TestSignal> {
        let mut signals = Vec::new();
        while let Ok(message) = self.0.try_recv() {
            match message {
                Msg::SjAck(up_to) => signals.push(TestSignal::Ack(up_to)),
                Msg::Replay(committed) => signals.push(TestSignal::Replay(committed)),
                _ => panic!("unexpected actor message"),
            }
        }
        signals
    }
}

#[derive(Clone, Default)]
pub(crate) struct AdapterConfig {
    pub claude_code: Option<crate::config::ClaudeCodeConfig>,
    pub codex: Option<crate::config::CodexConfig>,
    pub opencode: Option<crate::config::OpenCodeConfig>,
    pub pi: Option<crate::config::PiConfig>,
}

#[cfg(test)]
type NativePreparationBarrier = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

#[cfg(feature = "test-seams")]
#[derive(Default)]
struct NativeTestGates {
    release: canterlot_proto::release::ReleaseGates,
    opt_in: Option<canterlot_proto::release::ReleaseGates>,
}

#[cfg(feature = "test-seams")]
pub(crate) fn supports_input_reconciliation(gates: canterlot_proto::release::ReleaseGates) -> bool {
    use canterlot_proto::release::ReleaseGates;
    gates == ReleaseGates::tests_with_go_native_execution()
        || gates == ReleaseGates::tests_with_native_input_and_catalog()
}

pub(crate) struct Shared {
    pub adapters: Mutex<AdapterConfig>,
    /// Вердикт пробы песочницы Codex из каталога машины (пусто — работает); ставит сеанс.
    /// Без него запуск не отказывает.
    pub codex_sandbox: OnceCell<watch::Receiver<&'static str>>,
    pub route_lock: tokio::sync::Mutex<()>,
    pub config: ExecutionConfig,
    pub attachment_config: WorkerAttachmentsConfig,
    pub attachment_source: watch::Sender<Option<Arc<dyn AttachmentSource>>>,
    pub media_sink: watch::Sender<Option<Arc<dyn MediaSink>>>,
    /// Клиент канала данных для вызовов инструментов агента; `None` без сессии хаба.
    pub agent_caller: watch::Sender<Option<Arc<dyn AgentCaller>>>,
    pub fetch_slots: Arc<tokio::sync::Semaphore>,
    pub store: StoreClient,
    pub relay: mpsc::Sender<SjRelay>,
    pub enabled: AtomicBool,
    /// Единый монотонный номер привязки исполнения к живому сопровождению.
    /// Не сбрасывается при пересоздании актора, поэтому старое поколение
    /// не совпадёт с новым даже после ABA.
    pub link_epoch: AtomicU64,
    pub cj_acked: AtomicU64,
    pub hub: watch::Sender<Option<Arc<HashMap<Uuid, u64>>>>,
    pub shutdown: watch::Receiver<bool>,
    pub infos: Mutex<HashMap<Uuid, ExecInfo>>,
    /// Журналы, запечатанные после потери хвоста: хаб уже видел записи выше точки
    /// обрезки, и сверка не считает расхождением его больший курсор.
    pub sealed_journals: Mutex<HashSet<Uuid>>,
    pub probes: Mutex<HashMap<Uuid, crate::machine::metrics::ExecutionProbe>>,
    pub actors: Mutex<HashMap<Uuid, mpsc::UnboundedSender<Msg>>>,
    /// Ожидания каталога исполнения: ключ — `request_id`, значение — исполнение.
    pub session_catalogs: Mutex<HashMap<String, PendingSessionCatalog>>,
    pub tasks: Mutex<Vec<JoinHandle<()>>>,
    worktrees: Mutex<worktree_queue::Queue>,
    forget_jobs: Mutex<HashSet<String>>,
    pub secret_slot: Arc<tokio::sync::Semaphore>,
    pub(crate) file_slots: Arc<tokio::sync::Semaphore>,
    pub runtime_dir: Option<PathBuf>,
    cleanup: mpsc::Sender<Uuid>,
    cleanup_rx: Mutex<Option<mpsc::Receiver<Uuid>>>,
    #[cfg(feature = "synthetic-adapter")]
    startup_swept: watch::Sender<bool>,
    /// Сроки уборки сборки: простаивающая живая копия и копия без живого исполнения.
    pub cache_ages: Mutex<CacheAges>,
    pub data_dir: OnceCell<PathBuf>,
    pub boot_id: OnceCell<String>,
    /// Файлы секретов: база и сроки. Ставит сеанс после создания менеджера.
    pub secrets: OnceCell<crate::config::SecretConfig>,
    /// Задачи на месте; ставит сеанс вместе с настройками. Без него команды задач отклоняются.
    pub jobs: OnceCell<Arc<crate::jobs::JobManager>>,
    /// Команды несущей (`runners_v1`); ставит сеанс несущей. Без него они отклоняются.
    pub carrier: OnceCell<Arc<crate::carrier::commands::CarrierCommands>>,
    #[cfg(feature = "fault-injection")]
    pub spawn_delay: Mutex<std::time::Duration>,
    #[cfg(feature = "fault-injection")]
    pub fail_sends: Mutex<usize>,
    #[cfg(feature = "fault-injection")]
    pub strip_caps: Mutex<bool>,
    /// Сколько раз актор исполнения уже поднимали заново после ошибки.
    pub actor_restarts: Mutex<HashMap<Uuid, u32>>,
    /// Машина выключается: новые старты ждут следующей загрузки (или отмены выключения).
    pub machine_shutdown: AtomicBool,
    /// Старты, пришедшие во время выключения. Команды остаются в хранилище
    /// неподтверждёнными, поэтому после загрузки их запускает обычная сверка.
    pub held_starts: Mutex<Vec<Command>>,
    /// Хаб последнего рукопожатия принимает `stopped(machine_shutdown)`.
    pub hub_shutdown_stop: AtomicBool,
    /// `[container]`; ставит сеанс. Без него остановка воркера процессы не трогает.
    pub container: OnceCell<crate::config::ContainerConfig>,
    /// Контейнер останавливается: новые задачи на месте ждут следующего запуска.
    pub container_stopping: AtomicBool,
    #[cfg(feature = "fault-injection")]
    pub fail_actor: Mutex<usize>,
    #[cfg(feature = "fault-injection")]
    pub fail_replay_reads: Mutex<usize>,
    /// Закрытый выпуск выдачи на время локального первого перехода барьера:
    /// новый старт берёт разделяемую аренду, переход — исключительную.
    pub issuance: Arc<tokio::sync::RwLock<()>>,
    /// Именованное исполнение Go открыто выпускным рубильником.
    pub go_execution: AtomicBool,
    /// Возможность именованного исполнения согласована текущим соединением с хабом.
    pub hub_go_execution: AtomicBool,
    /// Нативные команды Go открыты отдельным выпускным рубильником (сейчас выкл.).
    pub go_native_execution: AtomicBool,
    /// Нативная возможность согласована текущим соединением с хабом отдельно.
    pub hub_go_native_execution: AtomicBool,
    #[cfg(feature = "test-seams")]
    native_test_gates: Mutex<NativeTestGates>,
    native_dispatch: Mutex<Option<NativeDispatch>>,
    native_probe_routes: Mutex<HashMap<Uuid, manager::native_probe::ProbeRoute>>,
    #[cfg(test)]
    native_receipt_barrier: Mutex<Option<NativePreparationBarrier>>,
    #[cfg(feature = "test-seams")]
    pub(crate) native_cli_identity_checkpoint: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    #[cfg(test)]
    native_preparation_barrier: Mutex<Option<NativePreparationBarrier>>,
    #[cfg(test)]
    native_handoff_barrier: Mutex<Option<NativePreparationBarrier>>,
    native_config: OnceCell<(Arc<crate::config::WorkerConfig>, Option<PathBuf>)>,
    /// Учётные записи, назначенные секциями `[go_profiles.*]` только для опроса.
    /// Именованный запуск и ввод по ним отклоняются до открытия ключа.
    pub usage_only_go_sources: Mutex<Arc<BTreeSet<String>>>,
}

/// Сроки уборки сборки в рабочих копиях (`[machine].idle_cache_hours`,
/// `[machine].released_target_hours`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheAges {
    pub idle: std::time::Duration,
    pub released: std::time::Duration,
}

impl Default for CacheAges {
    fn default() -> Self {
        Self {
            idle: std::time::Duration::from_secs(3 * 3600),
            released: std::time::Duration::from_secs(6 * 3600),
        }
    }
}

pub(crate) fn open(store: &mut Option<WorkerStore>) -> Result<&mut WorkerStore, WorkerError> {
    store
        .as_mut()
        .ok_or(WorkerError::Store(StoreError::NeedsReopen))
}

pub(crate) const STORAGE_MIN_FREE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StorageRejection {
    DiskFull,
    Unavailable,
}

impl StorageRejection {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::DiskFull => "disk_full",
            Self::Unavailable => "storage_unavailable",
        }
    }
}

pub(crate) fn is_no_space(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(is_no_space_code)
}

fn is_no_space_code(code: i32) -> bool {
    code == rustix::io::Errno::NOSPC.raw_os_error()
        || code == rustix::io::Errno::DQUOT.raw_os_error()
}

pub(crate) fn storage_preflight(data_dir: &std::path::Path) -> Result<(), StorageRejection> {
    storage_preflight_with_min_free(data_dir, STORAGE_MIN_FREE_BYTES)
}

fn storage_preflight_with_min_free(
    data_dir: &std::path::Path,
    min_free: u64,
) -> Result<(), StorageRejection> {
    let stat = rustix::fs::statvfs(data_dir)
        .map_err(|error| rejection(is_no_space_code(error.raw_os_error())))?;
    if stat.f_bavail.saturating_mul(stat.f_frsize) < min_free {
        return Err(StorageRejection::DiskFull);
    }
    storage_probe(data_dir)
}

/// Проверяет, что каталог данных переживает запись: файл, fsync файла и каталога,
/// удаление и ещё один fsync каталога. Неудалённый пробник не считается успехом.
pub(crate) fn storage_probe(data_dir: &std::path::Path) -> Result<(), StorageRejection> {
    use std::{
        fs::{self, OpenOptions},
        io::Write,
        os::unix::fs::OpenOptionsExt,
    };

    let probe = data_dir.join(format!(".storage-probe-{}", Uuid::now_v7()));
    let written = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&probe)?;
        file.write_all(b"canterlot")?;
        file.sync_all()?;
        fs::File::open(data_dir)?.sync_all()
    })();
    let outcome = match written {
        Ok(()) => Ok(()),
        Err(error) => Err(rejection(is_no_space(&error))),
    };
    match fs::remove_file(&probe) {
        Ok(()) => {
            if let Err(error) = fs::File::open(data_dir).and_then(|dir| dir.sync_all()) {
                tracing::warn!(
                    kind = "storage_probe_cleanup_failed",
                    %error,
                    "cannot sync the data directory after removing the storage probe"
                );
                return Err(StorageRejection::Unavailable);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(
                kind = "storage_probe_cleanup_failed",
                %error,
                "cannot remove the storage probe"
            );
            return Err(StorageRejection::Unavailable);
        }
    }
    outcome
}

fn rejection(no_space: bool) -> StorageRejection {
    if no_space {
        StorageRejection::DiskFull
    } else {
        StorageRejection::Unavailable
    }
}

/// Выбрасывает завершённые задачи из списка ожидания.
fn retain_unfinished(tasks: &mut Vec<JoinHandle<()>>) {
    tasks.retain(|task| !task.is_finished());
}

impl Shared {
    /// Очередь лишь ускоряет уборку. Если она полна, доказательство остаётся в
    /// журнале владения, а следующий часовой проход подберёт пропущенное.
    fn request_cleanup(self: &Arc<Self>, id: Uuid) {
        self.start_maintenance();
        let _ = self.cleanup.try_send(id);
    }

    fn start_maintenance(self: &Arc<Self>) {
        let Some(mut pending) = self.cleanup_rx.lock().expect("cleanup lock").take() else {
            return;
        };
        let shared = self.clone();
        let mut shutdown = self.shutdown.clone();
        let mut tasks = self.tasks.lock().expect("tasks lock");
        if *shutdown.borrow() {
            return;
        }
        tasks.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(3600));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => break,
                    _ = tick.tick() => {
                        if let Err(error) = manager::sweep_runtime(&shared).await {
                            tracing::warn!(reason = %error, "runtime sweep failed");
                        }
                        if *shutdown.borrow() {
                            break;
                        }
                        if let Err(error) = manager::gc_worktrees(&shared).await {
                            tracing::warn!(reason = %error, "worktree build gc failed");
                        }
                        #[cfg(feature = "synthetic-adapter")]
                        shared.startup_swept.send_replace(true);
                    }
                    Some(id) = pending.recv() => {
                        if let Err(error) = manager::cleanup_requested(&shared, id).await {
                            tracing::warn!(execution_id = %id, reason = %error, "execution cleanup failed");
                        }
                    }
                }
            }
        }));
    }

    /// Держит только незавершённые задачи: законченную уже нечего ждать, а список
    /// иначе растёт на каждое исполнение и уборку.
    pub(crate) fn track_task(&self, task: JoinHandle<()>) {
        let mut tasks = self.tasks.lock().expect("tasks lock");
        retain_unfinished(&mut tasks);
        tasks.push(task);
    }

    pub(crate) fn remember_ownership(&self, record: &canterlot_proto::worker::ipc::Ownership) {
        let Ok(id) = Uuid::parse_str(&record.execution_id) else {
            return;
        };
        let mut probes = self.probes.lock().expect("probes lock");
        if record.phase == canterlot_proto::worker::ipc::OwnershipPhase::Released as i32 {
            probes.remove(&id);
            return;
        }
        let members = [
            (record.supervisor_pid, record.supervisor_start_ticks),
            (record.cli_pid, record.cli_start_ticks),
        ]
        .into_iter()
        .filter(|(pid, ticks)| *pid > 0 && *ticks > 0)
        .collect();
        probes.insert(
            id,
            crate::machine::metrics::ExecutionProbe {
                execution_id: id,
                members,
            },
        );
    }

    pub(crate) fn usage_only_sources(&self) -> Arc<BTreeSet<String>> {
        Arc::clone(
            &self
                .usage_only_go_sources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    pub(crate) fn is_usage_only_source(&self, account: &str) -> bool {
        self.usage_only_go_sources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(account)
    }

    pub(crate) async fn data_dir(&self) -> Result<&PathBuf, ExecError> {
        self.data_dir
            .get_or_try_init(|| async {
                self.store
                    .call(|store| Ok(open(store)?.data_dir().to_path_buf()))
                    .await
                    .map_err(ExecError::from)
            })
            .await
    }

    pub(crate) async fn boot_id(&self) -> Result<&String, ExecError> {
        self.boot_id
            .get_or_try_init(|| async {
                tokio::task::spawn_blocking(procfs::boot_id)
                    .await
                    .map_err(|_| ExecError::Shutdown)?
                    .map_err(ExecError::from)
            })
            .await
    }

    /// Факты управляющей службы пишутся в CJ; погашенные команды освобождают inbox.
    pub(crate) async fn cj(
        &self,
        facts: Vec<Body>,
        terminal: Vec<(String, u32)>,
    ) -> Result<(), ExecError> {
        let states = self
            .store
            .call(move |store| {
                let store = open(store)?;
                let mut states = Vec::new();
                for body in facts {
                    let state = match &body {
                        Body::ExecutionState(fact)
                            if matches!(
                                fact.state.as_str(),
                                "stopped" | "failed" | "owner_lost"
                            ) =>
                        {
                            Some(fact.clone())
                        }
                        _ => None,
                    };
                    let seq = store.append_cj_fact(body)?;
                    if let Some(state) = state {
                        states.push((seq, state));
                    }
                }
                for (command_id, attempt) in terminal {
                    store.mark_terminal(&command_id, attempt)?;
                }
                Ok(states)
            })
            .await?;
        self.remember_cj_states(states);
        Ok(())
    }

    pub(crate) fn remember_cj_states(
        &self,
        states: Vec<(u64, canterlot_proto::worker::v1::ExecutionState)>,
    ) {
        for (seq, state) in states {
            if let Ok(id) = Uuid::parse_str(&state.execution_id) {
                let mut infos = self.infos.lock().expect("infos lock");
                let info = infos.entry(id).or_insert_with(|| ExecInfo {
                    conversation_id: Uuid::nil(),
                    generation: state.generation,
                    state: state.state.clone(),
                    outcome: state.outcome.clone(),
                    attached: false,
                    attachment_epoch: 0,
                    sj_journal_id: None,
                    last_seq: 0,
                    acked_seq: 0,
                    retired: false,
                    cj_terminal_seq: None,
                    native_conversation_id: None,
                    lost_journal: false,
                });
                if !state.native_conversation_id.is_empty() {
                    info.native_conversation_id = Some(state.native_conversation_id.clone());
                }
                info.state = state.state;
                info.outcome = state.outcome;
                info.cj_terminal_seq = Some(seq);
                info.retired = seq <= self.cj_acked.load(Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn with_info(&self, id: Uuid, change: impl FnOnce(&mut ExecInfo)) {
        if let Some(info) = self.infos.lock().expect("infos lock").get_mut(&id) {
            change(info);
        }
    }
}

pub(crate) fn runtime_dir_from_env() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
}

#[derive(Clone)]
pub(crate) struct NativeDispatch {
    pub connection_id: Uuid,
    pub admission: crate::store::NativeGoAdmissionAuthorized,
    live: tokio_util::sync::CancellationToken,
    grants: Arc<Mutex<HashMap<String, NativeGrant>>>,
}

#[derive(Clone, Copy)]
struct NativeGrant {
    attempt: u32,
    inbox_seq: u64,
}

impl NativeDispatch {
    pub fn is_live(&self) -> bool {
        !self.live.is_cancelled()
    }

    fn same_link(&self, other: &Self) -> bool {
        self.connection_id == other.connection_id && Arc::ptr_eq(&self.grants, &other.grants)
    }

    fn grant(&self, command: &Command) -> Option<NativeGrant> {
        let grant = self
            .grants
            .lock()
            .expect("native grants lock")
            .get(&command.command_id)
            .copied()?;
        (self.is_live() && grant.attempt == command.dispatch_attempt).then_some(grant)
    }

    pub(crate) fn permits(&self, command: &Command) -> bool {
        self.grant(command).is_some()
    }

    fn permits_receipt(&self, store: &WorkerStore, command: &Command) -> bool {
        self.grant(command).is_some_and(|grant| {
            store.native_pending_inbox_seq(&command.command_id, grant.attempt)
                == Some(grant.inbox_seq)
        })
    }

    // Запись inbox закрепляет точное тело конверта. Допуск хранит её
    // номер и попытку, а перед выдачей сверяется и весь конверт.
    pub(crate) fn admit(
        &self,
        store: &mut WorkerStore,
        command: &Command,
        pilot: bool,
    ) -> Result<Accept, WorkerError> {
        if matches!(command.kind, Some(Kind::GoNativeInput(_))) {
            return Ok(Accept::NativeRetryBlocked {
                reason: "unsupported_command",
            });
        }
        if !self.is_live() {
            return Err(WorkerError::Transport);
        }
        let accept = store.accept_native_command_authorized(command, self.admission, pilot)?;
        if matches!(
            accept,
            Accept::Stored { .. } | Accept::Redelivered { .. } | Accept::Duplicate
        ) && let Some(inbox_seq) =
            store.native_pending_inbox_seq(&command.command_id, command.dispatch_attempt)
            && store.native_dispatch_allowed(command, self.admission)?
        {
            let mut grants = self.grants.lock().expect("native grants lock");
            if self.is_live() {
                grants.insert(
                    command.command_id.clone(),
                    NativeGrant {
                        attempt: command.dispatch_attempt,
                        inbox_seq,
                    },
                );
            }
        }
        Ok(accept)
    }

    fn for_input_offer(&self) -> Self {
        Self {
            connection_id: self.connection_id,
            admission: self.admission,
            live: self.live.child_token(),
            grants: Arc::default(),
        }
    }

    fn admit_input_offer(
        &self,
        store: &mut WorkerStore,
        command: &Command,
        journal: Uuid,
        pilot: bool,
    ) -> Result<bool, WorkerError> {
        if !self.is_live()
            || !store.admit_native_input_offer(command, journal, self.admission, pilot)?
        {
            return Ok(false);
        }
        let Some(inbox_seq) =
            store.native_pending_inbox_seq(&command.command_id, command.dispatch_attempt)
        else {
            return Ok(false);
        };
        let mut grants = self.grants.lock().expect("native grants lock");
        if !self.is_live() {
            return Ok(false);
        }
        grants.insert(
            command.command_id.clone(),
            NativeGrant {
                attempt: command.dispatch_attempt,
                inbox_seq,
            },
        );
        Ok(true)
    }

    pub(crate) fn prune(&self, store: &WorkerStore) {
        self.grants
            .lock()
            .expect("native grants lock")
            .retain(|id, grant| {
                store.native_pending_inbox_seq(id, grant.attempt) == Some(grant.inbox_seq)
            });
    }

    fn revoke(&self) {
        self.live.cancel();
        self.grants.lock().expect("native grants lock").clear();
    }
}

impl Shared {
    fn execution_replay_message(&self, command: Command) -> Option<Msg> {
        if matches!(command.kind, Some(Kind::GoNativeInput(_))) {
            return None;
        }
        if canterlot_proto::go_native_execution::is_native_command(&command) {
            let dispatch = self
                .native_dispatch
                .lock()
                .expect("native dispatch lock")
                .clone()?;
            return dispatch
                .permits(&command)
                .then_some(Msg::NativeCommand(command, dispatch));
        }
        Some(Msg::Command(command))
    }

    // Актор, созданный маршрутом, может вернуть ему невыданные команды.
    fn route_native(
        self: &Arc<Self>,
        command: Command,
        dispatch: NativeDispatch,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ExecError>> + Send + '_>>
    {
        Box::pin(async move {
            if matches!(command.kind, Some(Kind::GoNativeInput(_)))
                || !self.native_receipt_current(&command, &dispatch).await?
            {
                return Ok(());
            }
            let Ok(id) = Uuid::parse_str(&command.execution_id) else {
                return Ok(());
            };
            let sender = self.actors.lock().expect("actors lock").get(&id).cloned();
            if let Some(sender) = sender
                && sender
                    .send(Msg::NativeCommand(command.clone(), dispatch.clone()))
                    .is_ok()
            {
                return Ok(());
            }
            if let Kind::GoNativeStart(start) = command.kind.clone().expect("native receipt") {
                let config = match self.verify_native_profile(&command).await? {
                    Ok(config) => config,
                    Err(error)
                        if error == crate::go_execution::LocalNativeBindingError::Busy.code() =>
                    {
                        return Ok(());
                    }
                    Err(error) if dispatch.permits(&command) => {
                        return manager::reject_pending_native(self, &command, &dispatch, error)
                            .await;
                    }
                    Err(_) => return Ok(()),
                };
                if !dispatch.permits(&command) {
                    return Ok(());
                }
                return self.start_native(command, start, config, dispatch).await;
            }
            if !dispatch.permits(&command) {
                return Ok(());
            }
            manager::answer_without_execution(self, &command).await
        })
    }

    async fn start_native(
        self: &Arc<Self>,
        command: Command,
        operation: canterlot_proto::worker::v1::GoNativeStart,
        config: Arc<crate::config::WorkerConfig>,
        dispatch: NativeDispatch,
    ) -> Result<(), ExecError> {
        let shared = self;
        let (Some(binding), Some(start)) = (operation.binding, operation.start) else {
            return Ok(());
        };
        let (Ok(id), Ok(conversation_id)) = (
            Uuid::parse_str(&command.execution_id),
            Uuid::parse_str(&start.conversation_id),
        ) else {
            return Ok(());
        };
        if shared.machine_shutdown.load(Ordering::SeqCst) {
            return Ok(());
        }
        let existing = shared.actors.lock().expect("actors lock").get(&id).cloned();
        if let Some(sender) = existing {
            let _ = sender.send(Msg::NativeCommand(command, dispatch));
            return Ok(());
        }
        let execution_generation = command.execution_generation;
        let (known, cancelled) = shared
            .store
            .call(move |slot| {
                let store = open(slot)?;
                Ok((
                    store.ownership().get(id).is_some(),
                    store.native_start_cancelled(id, execution_generation),
                ))
            })
            .await?;
        if !dispatch.permits(&command) {
            return Ok(());
        }
        if cancelled {
            return shared
                .cj(vec![], vec![(command.command_id, command.dispatch_attempt)])
                .await;
        }
        if known {
            return manager::answer_without_execution(shared, &command).await;
        }
        let validated = match manager::validate_with_roots(
            shared,
            &command,
            &start,
            conversation_id,
            &config.execution.allowed_workdir_roots,
        )
        .await?
        {
            Ok(validated) => validated,
            Err(reason) => {
                return manager::reject_pending_native(shared, &command, &dispatch, reason).await;
            }
        };
        if !dispatch.permits(&command) {
            return Ok(());
        }
        if start.worktree.is_some()
            || validated.source.is_some()
            || validated.workdir.as_os_str() != std::ffi::OsStr::new(&start.workdir)
        {
            return manager::reject_pending_native(
                shared,
                &command,
                &dispatch,
                "workdir_not_canonical",
            )
            .await;
        }
        shared.infos.lock().expect("infos lock").insert(
            id,
            ExecInfo {
                conversation_id,
                generation: command.execution_generation,
                state: "starting".into(),
                outcome: String::new(),
                attached: false,
                attachment_epoch: 0,
                sj_journal_id: None,
                last_seq: 0,
                acked_seq: 0,
                retired: false,
                cj_terminal_seq: None,
                native_conversation_id: (!start.native_conversation_id.is_empty())
                    .then(|| start.native_conversation_id.clone()),
                lost_journal: false,
            },
        );
        manager::spawn_actor(
            shared,
            id,
            Start::Spawn(Box::new(manager::SpawnRequest {
                command,
                start,
                workdir: validated.workdir,
                source: None,
                conversation_id,
                named: None,
                native: Some(manager::NativeSpawn {
                    spec: crate::supervisor::NativeGoSpec {
                        machine_id: config.machine_id,
                        restore_generation: config.restore_generation,
                        go_profiles: config.go_profiles.clone(),
                    },
                    binding,
                    dispatch,
                }),
            })),
        );
        Ok(())
    }

    fn load_native_config(
        (initial, path): &(Arc<crate::config::WorkerConfig>, Option<PathBuf>),
    ) -> Option<Arc<crate::config::WorkerConfig>> {
        let Some(path) = path else {
            return Some(initial.clone());
        };
        let current = crate::config::load(path).ok()?;
        (current.machine_id == initial.machine_id
            && current.restore_generation == initial.restore_generation
            && current.installation_id == initial.installation_id
            && current.data_dir == initial.data_dir)
            .then(|| Arc::new(current))
    }

    async fn verify_native_profile(
        &self,
        command: &Command,
    ) -> Result<Result<Arc<crate::config::WorkerConfig>, &'static str>, ExecError> {
        use crate::go_execution::LocalNativeBindingError as Error;

        let Some(binding) = crate::go_execution::native_command_binding(command).cloned() else {
            return Ok(Err(Error::InvalidBinding.code()));
        };
        let workdir = match &command.kind {
            Some(Kind::GoNativeStart(operation)) => {
                operation.start.as_ref().map(|start| start.workdir.clone())
            }
            _ => None,
        };
        let source = self.native_config.get().cloned();
        tokio::task::spawn_blocking(move || {
            let config = source
                .as_ref()
                .and_then(Self::load_native_config)
                .ok_or(Error::ConfigMismatch.code())?;
            crate::go_execution::acquire_local_native_execution_profile(&config, &binding)
                .map(drop)
                .map_err(Error::code)?;
            if let Some(workdir) = workdir {
                let workdir = Path::new(&workdir);
                match manager::under_roots(&config.execution.allowed_workdir_roots, workdir) {
                    None => return Err("workdir_not_allowed"),
                    Some(canonical) if canonical != workdir => {
                        return Err("workdir_not_canonical");
                    }
                    Some(_) => {}
                }
            }
            Ok(config)
        })
        .await
        .map_err(|_| ExecError::Shutdown)
    }

    async fn native_receipt_current(
        &self,
        command: &Command,
        dispatch: &NativeDispatch,
    ) -> Result<bool, ExecError> {
        let command = command.clone();
        let dispatch = dispatch.clone();
        Ok(self
            .store
            .call(move |slot| {
                let store = open(slot)?;
                if !dispatch.permits_receipt(store, &command) {
                    return Ok(false);
                }
                Ok(store.native_dispatch_allowed(&command, dispatch.admission)?)
            })
            .await?)
    }
}

pub(crate) struct NativeHubLink {
    #[cfg(feature = "fault-injection")]
    pub(crate) probe_trace: Option<crate::fault_injection::NativeReadinessTrace>,
    #[cfg(feature = "test-seams")]
    pub(crate) original_data: Option<watch::Receiver<bool>>,
    shared: Arc<Shared>,
    pub dispatch: Option<NativeDispatch>,
}

impl Drop for NativeHubLink {
    fn drop(&mut self) {
        let Some(dispatch) = &self.dispatch else {
            return;
        };
        let mut current = self
            .shared
            .native_dispatch
            .lock()
            .expect("native dispatch lock");
        dispatch.revoke();
        if current
            .as_ref()
            .is_some_and(|current| current.same_link(dispatch))
        {
            *current = None;
            self.shared
                .hub_go_native_execution
                .store(false, Ordering::SeqCst);
        }
    }
}

pub struct ExecutionManager {
    shared: Arc<Shared>,
    shutdown: watch::Sender<bool>,
}

/// Сколько из срока остановки контейнера остаётся после принудительного конца сопровождения:
/// на запись итога в журнал и выход воркера.
const CONTAINER_RECORD_RESERVE: Duration = Duration::from_secs(5);
/// Повтор остановки: старт, бывший в полёте на момент сигнала, получает её после присоединения.
const CONTAINER_RESEND: Duration = Duration::from_secs(1);

/// Контейнер уходит вместе со всеми процессами. Приём новой работы закрыт, исполнения
/// останавливаются с итогом `machine_shutdown`, задачи на месте получают тот же код. Готово,
/// когда итоги записаны в локальные журналы: подтверждения хаба не ждём, факты уйдут после
/// перезапуска обычным повтором.
async fn drain_container(shared: Arc<Shared>) {
    let Some(config) = shared.container.get().cloned() else {
        return;
    };
    shared.container_stopping.store(true, Ordering::SeqCst);
    shared.machine_shutdown.store(true, Ordering::SeqCst);
    let budget = config.drain_timeout;
    let deadline = tokio::time::Instant::now() + budget;
    let stop_by = deadline
        .checked_sub(CONTAINER_RECORD_RESERVE.min(budget / 2))
        .unwrap_or(deadline);
    tracing::info!(
        kind = "container_drain",
        budget_ms = budget.as_millis() as u64,
        "worker is stopping; ending sessions and jobs"
    );
    let jobs = async {
        if let Some(jobs) = shared.jobs.get() {
            jobs.drain().await;
        }
    };
    let manager = ShutdownDrain {
        shared: shared.clone(),
    }
    .manager();
    let executions = async {
        let mut sent: Option<tokio::time::Instant> = None;
        while executions_open(&shared).await {
            if sent.is_none_or(|at| at.elapsed() >= CONTAINER_RESEND) {
                let left = stop_by.saturating_duration_since(tokio::time::Instant::now());
                manager.machine_shutdown(left).await;
                sent = Some(tokio::time::Instant::now());
            }
            tokio::time::sleep(SHUTDOWN_POLL).await;
        }
    };
    let drained = tokio::time::timeout_at(deadline, async { tokio::join!(jobs, executions) }).await;
    match drained {
        Ok(_) => tracing::info!(kind = "container_drained", "outcomes are recorded"),
        Err(_) => tracing::warn!(
            kind = "container_drain_overdue",
            "not every outcome was recorded before the deadline"
        ),
    }
}

/// Есть ли живое исполнение, журнал которого ещё не закрыт. Потерянные не в счёт: их
/// сопровождения уже нет.
async fn executions_open(shared: &Arc<Shared>) -> bool {
    let records = shared
        .store
        .call(|store| Ok(open(store)?.ownership().unreleased()))
        .await;
    let Ok(records) = records else {
        return false;
    };
    let live: Vec<PathBuf> = {
        let infos = shared.infos.lock().expect("infos lock");
        records
            .into_iter()
            .filter(|record| {
                Uuid::parse_str(&record.execution_id)
                    .ok()
                    .and_then(|id| infos.get(&id))
                    .is_none_or(|info| {
                        !info.retired && !info.lost_journal && info.state != "owner_lost"
                    })
            })
            .map(|record| PathBuf::from(record.exec_dir))
            .collect()
    };
    tokio::task::spawn_blocking(move || live.iter().any(|dir| lost::closed_reason(dir).is_none()))
        .await
        .unwrap_or(false)
}

/// Менеджер над тем же общим состоянием для стока выключения. Свой канал остановки у него
/// пустой: его `Drop` не останавливает акторов настоящего менеджера.
struct ShutdownDrain {
    shared: Arc<Shared>,
}

impl ShutdownDrain {
    fn manager(&self) -> ExecutionManager {
        ExecutionManager {
            shared: self.shared.clone(),
            shutdown: watch::channel(false).0,
        }
    }
}

#[async_trait::async_trait]
impl crate::shutdown::Drain for ShutdownDrain {
    fn hub_accepts(&self) -> bool {
        self.shared.hub_shutdown_stop.load(Ordering::SeqCst)
    }

    async fn begin(&self, deadline: Duration) -> Vec<Uuid> {
        self.manager().machine_shutdown(deadline).await
    }

    async fn settled(&self, stopping: &[Uuid]) {
        self.manager().wait_shutdown_settled(stopping).await
    }

    async fn cancelled(&self) {
        if let Err(error) = self.manager().release_held_starts().await {
            tracing::warn!(kind = "held_start_failed", reason = %error, "held start was not routed");
        }
    }
}

impl Drop for ExecutionManager {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
    }
}

/// Ожидание ответа актора на остановку перед выключением: всё вместе, не по очереди.
const SHUTDOWN_REPLY: Duration = Duration::from_millis(250);
/// Опрос итогов во время выключения: секунды на всё, событие на каждый итог не нужно.
const SHUTDOWN_POLL: Duration = Duration::from_millis(50);

impl ExecutionManager {
    /// Машина выключается: живым исполнениям уходит остановка со сроком `deadline`,
    /// новые старты придерживаются. Возвращает исполнения, которым остановка ушла;
    /// сопровождение без `shutdown_stop_v1` или без связи остаётся как есть.
    pub async fn machine_shutdown(&self, deadline: Duration) -> Vec<Uuid> {
        // Без замка маршрутизации: старт, уже миновавший проверку, всё равно что начатый
        // до сигнала, а замок может держать долгий запуск.
        self.shared.machine_shutdown.store(true, Ordering::SeqCst);
        let actors: Vec<_> = self
            .shared
            .actors
            .lock()
            .expect("actors lock")
            .iter()
            .map(|(id, sender)| (*id, sender.clone()))
            .collect();
        let mut replies = Vec::new();
        for (id, sender) in actors {
            let (reply, answer) = tokio::sync::oneshot::channel();
            if sender
                .send(Msg::MachineShutdown { deadline, reply })
                .is_ok()
            {
                replies.push((id, answer));
            }
        }
        let until = tokio::time::Instant::now() + SHUTDOWN_REPLY;
        let mut stopping = Vec::new();
        for (id, answer) in replies {
            if matches!(tokio::time::timeout_at(until, answer).await, Ok(Ok(true))) {
                stopping.push(id);
            }
        }
        stopping.sort();
        stopping
    }

    /// Хаб подтвердил итоги этих исполнений и каталоги убраны.
    pub async fn wait_shutdown_settled(&self, stopping: &[Uuid]) {
        loop {
            let settled = {
                let infos = self.shared.infos.lock().expect("infos lock");
                stopping
                    .iter()
                    .all(|id| infos.get(id).is_none_or(|info| info.retired))
            };
            if settled {
                return;
            }
            tokio::time::sleep(SHUTDOWN_POLL).await;
        }
    }

    /// Выключение отменено: придержанные старты идут обычным путём.
    pub async fn release_held_starts(&self) -> Result<(), ExecError> {
        let _route = self.shared.route_lock.lock().await;
        self.shared.machine_shutdown.store(false, Ordering::SeqCst);
        let held = std::mem::take(&mut *self.shared.held_starts.lock().expect("held starts lock"));
        for command in held {
            self.route(command).await?;
        }
        Ok(())
    }

    /// Вердикт пробы песочницы Codex: запуск, которому она нужна, при непустом вердикте
    /// отказывает `codex_sandbox_unavailable` ещё до сопровождения.
    pub fn set_codex_sandbox(&self, verdict: watch::Receiver<&'static str>) {
        let _ = self.shared.codex_sandbox.set(verdict);
    }

    pub fn set_container(&self, config: crate::config::ContainerConfig) {
        let _ = self.shared.container.set(config);
    }

    /// Остановка контейнера, не зависящая от хаба: см. [`drain_container`].
    pub fn container_drain(&self) -> impl Future<Output = ()> + Send + 'static {
        drain_container(self.shared.clone())
    }

    /// Возможность `shutdown_stop_v1` из ответа хаба на рукопожатие.
    pub fn set_hub_shutdown_stop(&self, accepted: bool) {
        self.shared
            .hub_shutdown_stop
            .store(accepted, Ordering::SeqCst);
    }

    /// Текущая привязка запроса к живому исполнению. Синхронная: вызывается
    /// сразу при приёме запроса, чтобы ленивое будущее не захватило уже
    /// заменённое соединение.
    pub(crate) fn session_catalog_binding(
        &self,
        request: &RequestSessionCatalog,
    ) -> Option<SessionCatalogBinding> {
        if !valid_session_catalog_request(request) {
            return None;
        }
        let execution_id = Uuid::parse_str(&request.execution_id).ok()?;
        let conversation_id = Uuid::parse_str(&request.conversation_id).ok()?;
        let infos = self.shared.infos.lock().expect("infos lock");
        let info = infos.get(&execution_id)?;
        (info.attached
            && !info.retired
            && info.conversation_id == conversation_id
            && info.generation == request.execution_generation
            && !matches!(info.state.as_str(), "stopped" | "failed" | "owner_lost"))
        .then_some(SessionCatalogBinding {
            execution_id,
            conversation_id,
            generation: request.execution_generation,
            attachment: info.attachment_epoch,
        })
    }

    /// Привязка всё ещё относится к тому же живому исполнению и соединению.
    /// Проверка синхронная и не держит замок дольше чтения состояния.
    pub(crate) fn session_catalog_binding_current(&self, binding: &SessionCatalogBinding) -> bool {
        let infos = self.shared.infos.lock().expect("infos lock");
        infos.get(&binding.execution_id).is_some_and(|info| {
            info.attached
                && !info.retired
                && info.conversation_id == binding.conversation_id
                && info.generation == binding.generation
                && info.attachment_epoch == binding.attachment
                && !matches!(info.state.as_str(), "stopped" | "failed" | "owner_lost")
        })
    }

    /// Запрос каталога активного исполнения через его актор и живое
    /// сопровождение. Привязка снята синхронно вызывающим; здесь она
    /// сверяется ещё раз до записи, до ответа и после ожидания. Отказ всегда
    /// приходит тем же запросом, эхо которого сверяет хаб.
    pub(crate) async fn request_session_catalog(
        &self,
        request: RequestSessionCatalog,
        binding: SessionCatalogBinding,
        deadline: Instant,
    ) -> SessionCatalogReply {
        use SessionCatalogStatus::{Busy, Unavailable};
        let refuse = |status| crate::adapter::session_catalog_refusal(request.clone(), status);
        if !valid_session_catalog_request(&request)
            || self.session_catalog_binding(&request) != Some(binding)
        {
            return refuse(Unavailable);
        }
        if Instant::now() >= deadline {
            return refuse(Busy);
        }
        let sender = self
            .shared
            .actors
            .lock()
            .expect("actors lock")
            .get(&binding.execution_id)
            .cloned();
        let Some(sender) = sender else {
            return refuse(Unavailable);
        };
        {
            let mut pending = self
                .shared
                .session_catalogs
                .lock()
                .expect("session catalog lock");
            if pending.len() >= MAX_SESSION_CATALOGS_PER_MACHINE
                || pending.contains_key(&request.request_id)
                || pending
                    .values()
                    .any(|pending| pending.execution_id == binding.execution_id)
            {
                return refuse(Busy);
            }
            pending.insert(
                request.request_id.clone(),
                PendingSessionCatalog {
                    execution_id: binding.execution_id,
                },
            );
        }
        let cancelled = Arc::new(Mutex::new(false));
        let _slot = SessionCatalogSlot {
            shared: self.shared.clone(),
            request_id: request.request_id.clone(),
            execution_id: binding.execution_id,
            cancelled: cancelled.clone(),
        };
        let (reply, answer) = tokio::sync::oneshot::channel();
        if sender
            .send(Msg::SessionCatalog {
                request: request.clone(),
                reply,
                deadline,
                epoch: binding.attachment,
                cancelled: cancelled.clone(),
            })
            .is_err()
        {
            return refuse(Unavailable);
        }
        let reply = match tokio::time::timeout_at(deadline, answer).await {
            Ok(Ok(reply))
                if reply.request.as_ref() == Some(&request)
                    && valid_session_catalog_reply(&reply) =>
            {
                reply
            }
            Ok(Ok(_)) | Ok(Err(_)) => return refuse(Unavailable),
            Err(_) => return refuse(Busy),
        };
        if Instant::now() >= deadline {
            return refuse(Busy);
        }
        if !self.session_catalog_binding_current(&binding) {
            return refuse(Unavailable);
        }
        reply
    }

    /// Сток выключения для [`crate::shutdown::run`]: живёт отдельно от менеджера.
    pub fn shutdown_drain(&self) -> Arc<dyn crate::shutdown::Drain> {
        Arc::new(ShutdownDrain {
            shared: self.shared.clone(),
        })
    }

    /// Общее состояние исполнений: уборке файлов секретов нужны живые
    /// разговоры и журнал управляющей службы.
    pub(crate) fn shared(&self) -> Arc<Shared> {
        self.shared.clone()
    }

    /// Запоминает настройки файлов секретов для команды отзыва.
    pub fn set_secrets(&self, config: crate::config::SecretConfig) {
        let _ = self.shared.secrets.set(config);
    }

    /// Учётные записи, назначенные только для опроса: их именованные запуски и
    /// ввод отклоняются до любой проверки или открытия локального ключа.
    pub(crate) fn set_usage_only_sources(&self, sources: BTreeSet<String>) {
        *self
            .shared
            .usage_only_go_sources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(sources);
    }

    /// Включает задачи на месте: факты идут в журнал управления, журнал попытки — на хаб
    /// через канал загрузки. Возможность на соединении включается отдельно.
    pub fn set_jobs(&self, runtime: crate::jobs::JobsRuntime) {
        let sink = Arc::new(JobsSink {
            shared: Arc::downgrade(&self.shared),
        });
        let jobs = crate::jobs::JobManager::new(runtime, sink, self.shared.shutdown.clone());
        let _ = self.shared.jobs.set(jobs);
    }

    pub fn jobs(&self) -> Option<Arc<crate::jobs::JobManager>> {
        self.shared.jobs.get().cloned()
    }

    pub fn carrier(&self) -> Option<Arc<crate::carrier::commands::CarrierCommands>> {
        self.shared.carrier.get().cloned()
    }

    /// Включает команды несущей: факты идут в журнал управления. Возможность на соединении
    /// включается отдельно (`CarrierCommands::set_enabled`).
    pub fn set_carrier(
        &self,
        stager: crate::carrier::stage::Stager,
        store: Arc<crate::owner_jobs::Store>,
        cloud: Arc<crate::carrier::cloud::CloudState>,
    ) -> Arc<crate::carrier::commands::CarrierCommands> {
        let sink = Arc::new(JobsSink {
            shared: Arc::downgrade(&self.shared),
        });
        let commands = crate::carrier::commands::CarrierCommands::new(
            stager,
            store,
            sink,
            cloud,
            self.shared.shutdown.clone(),
        );
        let _ = self.shared.carrier.set(commands.clone());
        commands
    }

    /// `jobs_inplace_v1` согласована на текущем соединении (или соединения больше нет).
    pub fn set_jobs_enabled(&self, enabled: bool) {
        if let Some(jobs) = self.shared.jobs.get() {
            jobs.set_enabled(enabled);
        }
    }

    pub fn new(
        config: ExecutionConfig,
        store: StoreClient,
        relay: mpsc::Sender<SjRelay>,
    ) -> ExecutionManager {
        Self::new_with_runtime_dir(config, store, relay, runtime_dir_from_env())
    }

    /// Тот же менеджер с явным каталогом сокетов: тесты не трогают общий `XDG_RUNTIME_DIR`.
    pub fn new_with_runtime_dir(
        config: ExecutionConfig,
        store: StoreClient,
        relay: mpsc::Sender<SjRelay>,
        runtime_dir: Option<PathBuf>,
    ) -> ExecutionManager {
        Self::new_with_attachments_and_runtime_dir(
            config,
            store,
            relay,
            WorkerAttachmentsConfig::default(),
            runtime_dir,
        )
    }

    pub fn new_with_attachments(
        config: ExecutionConfig,
        store: StoreClient,
        relay: mpsc::Sender<SjRelay>,
        attachment_config: WorkerAttachmentsConfig,
    ) -> Self {
        Self::new_with_attachments_and_runtime_dir(
            config,
            store,
            relay,
            attachment_config,
            runtime_dir_from_env(),
        )
    }

    pub fn new_with_attachments_and_runtime_dir(
        config: ExecutionConfig,
        store: StoreClient,
        relay: mpsc::Sender<SjRelay>,
        attachment_config: WorkerAttachmentsConfig,
        runtime_dir: Option<PathBuf>,
    ) -> Self {
        let (shutdown, shutdown_rx) = watch::channel(false);
        let (cleanup, cleanup_rx) = mpsc::channel(32);
        ExecutionManager {
            shared: Arc::new(Shared {
                route_lock: tokio::sync::Mutex::new(()),
                config,
                adapters: Mutex::default(),
                codex_sandbox: OnceCell::new(),
                fetch_slots: Arc::new(tokio::sync::Semaphore::new(
                    attachment_config.fetch_parallelism.clamp(1, 2),
                )),
                attachment_config,
                attachment_source: watch::channel(None).0,
                media_sink: watch::channel(None).0,
                agent_caller: watch::channel(None).0,
                store,
                relay,
                enabled: AtomicBool::new(true),
                link_epoch: AtomicU64::new(0),
                cj_acked: AtomicU64::new(0),
                hub: watch::channel(None).0,
                shutdown: shutdown_rx,
                infos: Mutex::default(),
                sealed_journals: Mutex::default(),
                probes: Mutex::default(),
                actors: Mutex::default(),
                session_catalogs: Mutex::default(),
                tasks: Mutex::default(),
                worktrees: Mutex::default(),
                forget_jobs: Mutex::default(),
                secret_slot: Arc::new(tokio::sync::Semaphore::new(1)),
                file_slots: Arc::new(tokio::sync::Semaphore::new(4)),
                runtime_dir,
                cleanup,
                cleanup_rx: Mutex::new(Some(cleanup_rx)),
                #[cfg(feature = "synthetic-adapter")]
                startup_swept: watch::channel(false).0,
                cache_ages: Mutex::new(CacheAges::default()),
                data_dir: OnceCell::new(),
                boot_id: OnceCell::new(),
                secrets: OnceCell::new(),
                jobs: OnceCell::new(),
                carrier: OnceCell::new(),
                #[cfg(feature = "fault-injection")]
                spawn_delay: Mutex::new(std::time::Duration::ZERO),
                #[cfg(feature = "fault-injection")]
                fail_sends: Mutex::new(0),
                #[cfg(feature = "fault-injection")]
                strip_caps: Mutex::new(false),
                actor_restarts: Mutex::default(),
                machine_shutdown: AtomicBool::new(false),
                held_starts: Mutex::default(),
                hub_shutdown_stop: AtomicBool::new(false),
                container: OnceCell::new(),
                container_stopping: AtomicBool::new(false),
                #[cfg(feature = "fault-injection")]
                fail_actor: Mutex::new(0),
                #[cfg(feature = "fault-injection")]
                fail_replay_reads: Mutex::new(0),
                issuance: Arc::new(tokio::sync::RwLock::new(())),
                go_execution: AtomicBool::new(false),
                hub_go_execution: AtomicBool::new(false),
                go_native_execution: AtomicBool::new(false),
                hub_go_native_execution: AtomicBool::new(false),
                native_config: OnceCell::new(),
                #[cfg(feature = "test-seams")]
                native_test_gates: Mutex::default(),
                native_dispatch: Mutex::default(),
                native_probe_routes: Mutex::default(),
                #[cfg(test)]
                native_receipt_barrier: Mutex::default(),
                #[cfg(feature = "test-seams")]
                native_cli_identity_checkpoint: Mutex::default(),
                #[cfg(test)]
                native_preparation_barrier: Mutex::default(),
                #[cfg(test)]
                native_handoff_barrier: Mutex::default(),
                usage_only_go_sources: Mutex::new(Arc::new(BTreeSet::new())),
            }),
            shutdown,
        }
    }

    /// Тестовый шов: включает именованное исполнение Go и передаёт тот же
    /// режим новым сопровождениям через тестовое согласование.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn set_release_gates(&self, gates: canterlot_proto::release::ReleaseGates) {
        #[cfg(feature = "test-seams")]
        {
            self.shared
                .native_test_gates
                .lock()
                .expect("native gates")
                .release = gates;
        }
        self.shared
            .go_execution
            .store(gates.go_execution(), Ordering::SeqCst);
        self.shared
            .go_native_execution
            .store(gates.go_native_execution(), Ordering::SeqCst);
    }

    /// Отдельный выбор для синтетического запуска до первого Attach.
    #[cfg(feature = "test-seams")]
    #[doc(hidden)]
    pub fn set_input_reconciliation_for_tests(
        &self,
        gates: canterlot_proto::release::ReleaseGates,
    ) {
        self.shared
            .native_test_gates
            .lock()
            .expect("native gates")
            .opt_in = supports_input_reconciliation(gates).then_some(gates);
    }

    #[cfg(feature = "test-seams")]
    pub(crate) fn input_reconciliation_enabled(&self) -> bool {
        self.shared.input_reconciliation_gates(true)
            == canterlot_proto::release::ReleaseGates::tests_with_go_native_execution()
    }

    /// Согласование именованного Go текущим соединением с хабом: без него ни
    /// новая команда, ни доигрывание сохранённой не доходят до сопровождения.
    pub fn set_hub_go_execution(&self, enabled: bool) {
        self.shared
            .hub_go_execution
            .store(enabled, Ordering::SeqCst);
    }

    /// Согласование нативной возможности текущим соединением с хабом; без него
    /// получатель отказывает до inbox, а прежние возможности его не заменяют.
    pub fn set_hub_go_native_execution(&self, enabled: bool) {
        self.shared
            .hub_go_native_execution
            .store(enabled, Ordering::SeqCst);
    }

    pub(crate) fn native_hub_link(
        &self,
        connection_id: Uuid,
        admission: Option<crate::store::NativeGoAdmissionAuthorized>,
    ) -> NativeHubLink {
        let dispatch = admission.map(|admission| NativeDispatch {
            connection_id,
            admission,
            live: tokio_util::sync::CancellationToken::new(),
            grants: Arc::default(),
        });
        let mut current = self
            .shared
            .native_dispatch
            .lock()
            .expect("native dispatch lock");
        if let Some(previous) = current.take() {
            previous.revoke();
        }
        *current = dispatch.clone();
        self.set_hub_go_native_execution(dispatch.is_some());
        NativeHubLink {
            #[cfg(feature = "fault-injection")]
            probe_trace: None,
            #[cfg(feature = "test-seams")]
            original_data: None,
            shared: self.shared.clone(),
            dispatch,
        }
    }

    pub(crate) async fn route_durable_native(
        &self,
        command: Command,
        dispatch: NativeDispatch,
    ) -> Result<(), ExecError> {
        let _route = self.shared.route_lock.lock().await;
        self.shared.route_native(command, dispatch).await
    }

    pub(crate) fn set_native_config(
        &self,
        config: Arc<crate::config::WorkerConfig>,
        path: Option<PathBuf>,
    ) {
        let _ = self.shared.native_config.set((config, path));
    }

    pub(crate) async fn activate_local_native_go(
        &self,
        release: canterlot_proto::release::ReleaseGates,
    ) -> Result<Option<crate::store::NativeGoAdmissionAuthorized>, ExecError> {
        #[cfg(feature = "test-seams")]
        {
            self.shared
                .native_test_gates
                .lock()
                .expect("native gates")
                .release = release;
        }
        if !release.go_native_execution() {
            return Ok(None);
        }
        let closed = self.shared.issuance.clone().write_owned().await;
        let source = self.shared.native_config.get().cloned();
        let verified = tokio::task::spawn_blocking(move || {
            source
                .as_ref()
                .and_then(Shared::load_native_config)
                .is_some_and(|config| crate::go_execution::has_verified_native_identity(&config))
        })
        .await
        .map_err(|_| ExecError::Shutdown)?;
        if !verified {
            return Ok(None);
        }
        let authorization = crate::store::NativeGoLocalOptInAuthorized::new(closed);
        let admission = self
            .shared
            .store
            .call(move |slot| {
                Ok(open(slot)?
                    .activate_native_go_local_opt_in(authorization)?
                    .admission())
            })
            .await?;
        self.shared
            .go_native_execution
            .store(admission.is_some(), Ordering::SeqCst);
        Ok(admission)
    }

    /// Локальное первое включение именованного Go под закрытым выпуском
    /// выдачи: пока исключительная аренда удерживается, новый супервизор не
    /// стартует между проверкой владения/журналов и записью третьего барьера.
    #[doc(hidden)]
    pub async fn activate_local_named_go(
        &self,
        authorization: NamedGoLocalOptInAuthorized,
    ) -> Result<NamedGoLocalOptIn, ExecError> {
        let data_dir = self.shared.data_dir().await?.clone();
        let usage_only = self.shared.usage_only_sources();
        let _closed = self.shared.issuance.clone().write_owned().await;
        let profile = tokio::task::spawn_blocking(move || {
            crate::go_profiles::GoProfiles::new(data_dir)
                .verified_local_profile_nonblocking(usage_only.as_ref())
        })
        .await
        .map_err(|_| ExecError::Shutdown)?;
        let _profile = match profile {
            Ok(Some(profile)) => profile,
            Ok(None) => {
                return Ok(NamedGoLocalOptIn::deferred(
                    crate::store::NamedGoLocalOptInDeferral::LocalProfileRequired,
                ));
            }
            Err(_) => {
                return Ok(NamedGoLocalOptIn::deferred(
                    crate::store::NamedGoLocalOptInDeferral::LocalProfileUnavailable,
                ));
            }
        };
        let result = self
            .shared
            .store
            .call(move |slot| Ok(open(slot)?.activate_named_go_local_opt_in(authorization)?))
            .await?;
        Ok(result)
    }

    #[cfg(feature = "fault-injection")]
    pub fn set_spawn_delay(&self, delay: std::time::Duration) {
        *self.shared.spawn_delay.lock().expect("delay lock") = delay;
    }

    /// Сопровождение отвечает на подключение как 1.0.0: без списка возможностей IPC.
    #[cfg(feature = "fault-injection")]
    pub fn strip_ipc_capabilities(&self) {
        *self.shared.strip_caps.lock().expect("caps fault lock") = true;
    }

    #[cfg(feature = "fault-injection")]
    pub fn fail_next_ipc_send(&self) {
        *self.shared.fail_sends.lock().expect("send fault lock") += 1;
    }

    /// Следующие `count` команд актор исполнения обрывает ошибкой ввода-вывода: так выглядит
    /// отказ вне журналов, например каталог вложений, который не создался.
    #[cfg(feature = "fault-injection")]
    pub fn fail_actor_commands(&self, count: usize) {
        *self.shared.fail_actor.lock().expect("actor fault lock") = count;
    }

    /// Следующие `count` чтений сохранённых команд при перезапуске актора отказывают.
    #[cfg(feature = "fault-injection")]
    pub fn fail_replay_reads(&self, count: usize) {
        *self
            .shared
            .fail_replay_reads
            .lock()
            .expect("replay fault lock") = count;
    }

    pub fn configure_adapters(
        &self,
        claude_code: Option<crate::config::ClaudeCodeConfig>,
        codex: Option<crate::config::CodexConfig>,
        opencode: Option<crate::config::OpenCodeConfig>,
        pi: Option<crate::config::PiConfig>,
    ) {
        *self.shared.adapters.lock().expect("adapter config lock") = AdapterConfig {
            claude_code,
            codex,
            opencode,
            pi,
        };
    }

    /// Клиент вызовов инструментов агента; `None` на время разрыва.
    pub fn set_agent_caller(&self, caller: Option<Arc<dyn AgentCaller>>) {
        self.shared.agent_caller.send_replace(caller);
    }

    pub fn set_attachment_source(&self, source: Option<Arc<dyn AttachmentSource>>) {
        self.shared.attachment_source.send_replace(source);
    }

    /// Канал загрузки картинок агента; `None` на время разрыва.
    pub fn set_media_sink(&self, sink: Option<Arc<dyn MediaSink>>) {
        self.shared.media_sink.send_replace(sink);
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.shared.enabled.store(enabled, Ordering::Relaxed);
    }

    /// Останавливает только акторов; процессы исполнений не затрагиваются.
    pub async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        // Диспетчер мог передать последний слот актору одновременно с остановкой.
        loop {
            let tasks = std::mem::take(&mut *self.shared.tasks.lock().expect("tasks lock"));
            if tasks.is_empty() {
                break;
            }
            for task in tasks {
                let _ = task.await;
            }
        }
    }

    pub fn set_cache_ages(&self, ages: CacheAges) {
        *self.shared.cache_ages.lock().expect("cache ages lock") = ages;
    }

    /// Отпущенные записи принадлежности и живые участники исполнений для сторожа.
    pub async fn watch_records(&self) -> Result<crate::machine::watch::WatchRecords, ExecError> {
        let released = self
            .shared
            .store
            .call(|store| Ok(open(store)?.ownership().released()))
            .await?
            .into_iter()
            .map(|record| record.execution_id)
            .collect();
        let live = self
            .probes()
            .into_iter()
            .flat_map(|probe| probe.members)
            .collect();
        Ok(crate::machine::watch::WatchRecords { released, live })
    }

    pub fn probes(&self) -> Vec<crate::machine::metrics::ExecutionProbe> {
        let mut probes: Vec<_> = self
            .shared
            .probes
            .lock()
            .expect("probes lock")
            .values()
            .cloned()
            .collect();
        probes.sort_by_key(|p| p.execution_id);
        probes
    }

    pub(crate) async fn permitted_cursors(
        &self,
        pilot: bool,
    ) -> Result<Vec<JournalCursor>, WorkerError> {
        let cursors = self.journal_cursors();
        if pilot {
            return Ok(cursors);
        }
        self.shared
            .store
            .call(move |slot| {
                let store = open(slot)?;
                let mut permitted = Vec::new();
                for cursor in cursors {
                    let id =
                        Uuid::parse_str(&cursor.journal_id).map_err(|_| WorkerError::Protocol)?;
                    if !store.journal_next_requires_pilot(id)? {
                        permitted.push(cursor);
                    }
                }
                Ok(permitted)
            })
            .await
    }

    pub fn observations(&self) -> Vec<ExecutionObservation> {
        let infos = self.shared.infos.lock().expect("infos lock");
        let mut list: Vec<_> = infos
            .iter()
            .filter(|(_, info)| !info.retired)
            .map(|(id, info)| ExecutionObservation {
                execution_id: id.to_string(),
                generation: info.generation,
                state: info.state.clone(),
                outcome: info.outcome.clone(),
                supervisor_attached: info.attached,
                sj_journal_id: info
                    .sj_journal_id
                    .map(|id| id.to_string())
                    .unwrap_or_default(),
            })
            .collect();
        list.sort_by(|a, b| a.execution_id.cmp(&b.execution_id));
        list
    }

    /// Живые исполнения для `canterlot-worker status`. Замыкание держит общее состояние и
    /// вызывается из задачи сокета аренды; блокировки берутся по одной, не вложенно.
    pub fn status_source(
        &self,
    ) -> impl Fn() -> Vec<crate::status::ExecutionStatusView> + Send + Sync + 'static {
        let shared = self.shared.clone();
        move || {
            let probes = shared.probes.lock().expect("probes lock").clone();
            let infos = shared.infos.lock().expect("infos lock");
            let mut list: Vec<_> = infos
                .iter()
                .filter(|(_, info)| {
                    !info.retired
                        && !matches!(info.state.as_str(), "stopped" | "failed" | "owner_lost")
                })
                .map(|(id, info)| crate::status::ExecutionStatusView {
                    id: id.to_string(),
                    attached: info.attached,
                    // Первый член пробы — сопровождение (pid и время старта из владения).
                    supervisor_exe: probes
                        .get(id)
                        .and_then(|probe| probe.members.first())
                        .and_then(|(pid, ticks)| crate::status::process_exe(*pid, *ticks)),
                })
                .collect();
            list.sort_by(|a, b| a.id.cmp(&b.id));
            list
        }
    }

    /// Беседы живых исполнений: предлагать их же для продолжения нельзя.
    pub fn live_native_ids(&self) -> Vec<String> {
        let infos = self.shared.infos.lock().expect("infos lock");
        let mut list: Vec<String> = infos
            .values()
            .filter(|info| {
                !info.retired && !matches!(info.state.as_str(), "stopped" | "failed" | "owner_lost")
            })
            .filter_map(|info| info.native_conversation_id.clone())
            .collect();
        list.sort();
        list.dedup();
        list
    }

    /// Журнал запечатан после потери хвоста: сверка с хабом не считает его больший
    /// курсор расхождением и не переигрывает записи.
    pub fn mark_sealed(&self, journal: Uuid) {
        self.shared
            .sealed_journals
            .lock()
            .expect("sealed journals lock")
            .insert(journal);
    }

    pub fn sealed_journals(&self) -> HashSet<Uuid> {
        self.shared
            .sealed_journals
            .lock()
            .expect("sealed journals lock")
            .clone()
    }

    pub fn journal_cursors(&self) -> Vec<JournalCursor> {
        let infos = self.shared.infos.lock().expect("infos lock");
        let mut list: Vec<_> = infos
            .values()
            .filter(|info| (!info.retired && info.attached) || info.lost_journal)
            .filter_map(|info| {
                info.sj_journal_id.map(|journal| JournalCursor {
                    journal_id: journal.to_string(),
                    first_stored_seq: info.acked_seq + 1,
                    last_seq: info.last_seq,
                    acked_seq_known_to_worker: info.acked_seq,
                })
            })
            .collect();
        list.sort_by(|a, b| a.journal_id.cmp(&b.journal_id));
        list
    }

    /// Перед публикацией курсоров убираем пакеты прежнего потока. Наблюдатели
    /// заново соберут всё, что не подтверждено к моменту перепривязки.
    pub(crate) fn reset_data_relay(
        &self,
        relay: &mut mpsc::Receiver<SjRelay>,
        committed: &HashMap<Uuid, u64>,
        active: bool,
    ) {
        while relay.try_recv().is_ok() {}
        if active {
            self.on_hub_session(committed.clone());
        }
    }

    pub(crate) fn lost_acknowledged(&self, journal_id: Uuid) -> Option<u64> {
        self.shared
            .infos
            .lock()
            .expect("infos lock")
            .values()
            .find(|info| info.lost_journal && info.sj_journal_id == Some(journal_id))
            .map(|info| info.acked_seq)
    }

    pub fn on_hub_session(&self, committed: HashMap<Uuid, u64>) {
        self.shared.hub.send_replace(Some(Arc::new(committed)));
    }

    pub fn on_cj_ack(&self, up_to: u64) {
        self.shared.cj_acked.fetch_max(up_to, Ordering::Relaxed);
        for info in self.shared.infos.lock().expect("infos lock").values_mut() {
            if info.cj_terminal_seq.is_some_and(|seq| seq <= up_to) {
                info.retired = true;
            }
        }
    }

    pub fn on_sj_ack(&self, journal_id: Uuid, up_to: u64) {
        self.send_journal(journal_id, Msg::SjAck(up_to));
    }

    /// Сопровождение умерло, не сохранив подтверждение: наблюдатель перечитал с диска то, что
    /// хаб уже зафиксировал, и без ответа ждал бы вечно. Живому журналу повтор не нужен: его
    /// актор слышал ответ сам, а лишний дошёл бы до сопровождения.
    pub fn on_sj_resend_committed(&self, journal_id: Uuid, up_to: u64) {
        if self.lost_acknowledged(journal_id).is_some() {
            self.send_journal(journal_id, Msg::SjAck(up_to));
        }
    }

    /// Тестовый адресат журнала: запоминает, что до него дошло.
    #[cfg(test)]
    pub(crate) fn test_actor(&self, journal: Uuid, lost: bool) -> TestActor {
        let id = Uuid::now_v7();
        let (sender, rx) = mpsc::unbounded_channel();
        self.shared.infos.lock().expect("infos lock").insert(
            id,
            ExecInfo {
                conversation_id: Uuid::nil(),
                generation: 1,
                state: "owner_lost".into(),
                outcome: String::new(),
                attached: !lost,
                attachment_epoch: 0,
                sj_journal_id: Some(journal),
                last_seq: 0,
                acked_seq: 0,
                retired: false,
                cj_terminal_seq: None,
                native_conversation_id: None,
                lost_journal: lost,
            },
        );
        self.shared
            .actors
            .lock()
            .expect("actors lock")
            .insert(id, sender);
        TestActor(rx)
    }

    pub(crate) fn replay_sj(&self, journal_id: Uuid, committed: u64) {
        self.send_journal(journal_id, Msg::Replay(committed));
    }

    fn send_journal(&self, journal_id: Uuid, message: Msg) {
        let execution = self
            .shared
            .infos
            .lock()
            .expect("infos lock")
            .iter()
            .find(|(_, info)| info.sj_journal_id == Some(journal_id))
            .map(|(id, _)| *id);
        if let Some(sender) = execution.and_then(|id| {
            self.shared
                .actors
                .lock()
                .expect("actors lock")
                .get(&id)
                .cloned()
        }) {
            let _ = sender.send(message);
        }
    }

    /// В тесте ждём весь первый проход, даже если его сигнал пришёл до подписки.
    #[cfg(feature = "synthetic-adapter")]
    #[doc(hidden)]
    pub async fn wait_startup_sweep(&self) {
        let mut done = self.shared.startup_swept.subscribe();
        done.wait_for(|done| *done).await.expect("manager is alive");
    }

    pub async fn startup_verify(&self) -> Result<Vec<Uuid>, ExecError> {
        self.shared.start_maintenance();
        let _route = self.shared.route_lock.lock().await;
        let records = self
            .shared
            .store
            .call(|store| Ok(open(store)?.ownership().unreleased()))
            .await?;
        let mut states: Vec<(u64, canterlot_proto::worker::v1::ExecutionState)> = self
            .shared
            .store
            .call(|store| {
                let store = open(store)?;
                store.recover_native_start_cancellations()?;
                let cursor = store.cj_cursor()?;
                Ok(store
                    .cj_records_from(cursor.acked_seq_known_to_worker + 1, usize::MAX)?
                    .into_iter()
                    .filter_map(|record| match record.body.and_then(|body| body.body) {
                        Some(Body::ExecutionState(state))
                            if matches!(
                                state.state.as_str(),
                                "stopped" | "failed" | "owner_lost"
                            ) =>
                        {
                            Some((record.seq, state))
                        }
                        _ => None,
                    })
                    .collect())
            })
            .await?;
        // Команды старта, на которые хаб ещё ждёт ответа: нужны записям, оставшимся в `Spawning`.
        let mut pending_starts: HashMap<(Uuid, u64), Command> = self
            .shared
            .store
            .call(|store| Ok(open(store)?.stored_commands()?))
            .await?
            .into_iter()
            .filter(|command| {
                matches!(
                    command.kind,
                    Some(Kind::StartExecution(_) | Kind::GoStart(_) | Kind::GoNativeStart(_))
                )
            })
            .filter_map(|command| {
                let execution = Uuid::parse_str(&command.execution_id).ok()?;
                Some(((execution, command.execution_generation), command))
            })
            .collect();
        let mut attached = Vec::new();
        let mut reclaimed = HashMap::new();
        for record in records {
            let Ok(id) = Uuid::parse_str(&record.execution_id) else {
                continue;
            };
            let record = if manager::has_owner_lost_intent(&record) {
                // Прошлый запуск умер посреди сообщения `owner_lost`: факт дописывается
                // заново (хаб повтор отклонит), и исполнение идёт как потерянное.
                tracing::warn!(execution_id = %id, kind = "owner_lost_resumed", "unfinished owner_lost report is completed");
                manager::report_owner_lost(&self.shared, id, record.generation).await?;
                self.shared
                    .store
                    .call(move |store| Ok(open(store)?.ownership().get(id).cloned()))
                    .await?
                    .unwrap_or(record)
            } else {
                record
            };
            let reported = manager::is_reported(&record);
            let lost = reported || manager::is_orphaned(&record);
            let rebooted =
                !record.boot_id.is_empty() && record.boot_id != *self.shared.boot_id().await?;
            let started = tokio::time::Instant::now();
            let verified = if rebooted {
                Err(ExecError::Verify("boot_id"))
            } else {
                manager::verify(&self.shared, &record).await
            };
            tracing::debug!(
                execution_id = %id,
                verified = verified.is_ok(),
                lost,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "startup verify of ownership"
            );
            self.shared.remember_ownership(&record);
            let conversation_id = Uuid::parse_str(&record.conversation_id).unwrap_or_default();
            self.shared.infos.lock().expect("infos lock").insert(
                id,
                ExecInfo {
                    conversation_id,
                    generation: record.generation,
                    state: if lost {
                        "owner_lost".into()
                    } else {
                        "starting".into()
                    },
                    outcome: String::new(),
                    attached: false,
                    attachment_epoch: 0,
                    sj_journal_id: Uuid::parse_str(&record.sj_journal_id).ok(),
                    last_seq: 0,
                    acked_seq: 0,
                    retired: reported && verified.is_err(),
                    cj_terminal_seq: None,
                    native_conversation_id: (!record.native_conversation_id.is_empty())
                        .then(|| record.native_conversation_id.clone()),
                    lost_journal: false,
                },
            );
            if record.phase == canterlot_proto::worker::ipc::OwnershipPhase::Spawning as i32 {
                tracing::warn!(execution_id = %id, kind = "start_unfinished", "ownership was left before the supervisor attached");
                let start = pending_starts.remove(&(id, record.generation));
                manager::close_never_started(&self.shared, record, lost, start, rebooted).await?;
                continue;
            }
            // Контейнер остановили вместе с сопровождением, уже закрывшим журнал: это не
            // его гибель, итог известен. Перезагрузка хоста после остановки ничего не меняет.
            let stopped_with_container = verified.is_err()
                && !lost
                && self.shared.container.get().is_some_and(|c| c.enabled)
                && lost::closed_reason(std::path::Path::new(&record.exec_dir)).as_deref()
                    == Some(lost::MACHINE_SHUTDOWN.outcome());
            match verified {
                Err(_) if stopped_with_container => {
                    tracing::info!(execution_id = %id, kind = "machine_shutdown_recovered", "execution ended with the previous container");
                    lost::watch(&self.shared, record, Some(lost::MACHINE_SHUTDOWN));
                }
                Ok(linked) => {
                    if lost {
                        let seq =
                            manager::reclaim_owner(&self.shared, id, record.generation).await?;
                        reclaimed.insert(id, seq);
                        tracing::info!(execution_id = %id, kind = "owner_reclaimed", "lost ownership reclaimed");
                    }
                    let running = record.cli_pid != 0;
                    self.shared.with_info(id, |info| {
                        info.attached = true;
                        info.sj_journal_id = Uuid::parse_str(&linked.attached.sj_journal_id).ok();
                        info.last_seq = linked.attached.last_sj_seq;
                        info.acked_seq = linked.attached.acked_sj_seq;
                        info.state = if running {
                            "running".into()
                        } else {
                            "starting".into()
                        };
                    });
                    self.spawn_actor(id, Start::Reattach(Box::new((linked, record))));
                    attached.push(id);
                }
                Err(_) if rebooted => {
                    tracing::info!(execution_id = %id, kind = "boot_changed", "ownership belongs to a previous boot");
                    lost::watch(&self.shared, record, Some(lost::MACHINE_REBOOTED));
                }
                Err(error) if lost => {
                    tracing::info!(execution_id = %id, reason = %error, "lost ownership not reclaimed");
                    lost::watch(&self.shared, record, None);
                }
                Err(error) => {
                    tracing::warn!(execution_id = %id, reason = %error, "ownership not verified");
                    manager::report_owner_lost(&self.shared, id, record.generation).await?;
                    lost::watch(&self.shared, record, None);
                }
            }
        }
        // Факт `owner_lost` раньше доказательства уже не описывает исполнение.
        states.retain(|(seq, state)| {
            Uuid::parse_str(&state.execution_id)
                .ok()
                .and_then(|id| reclaimed.get(&id))
                .is_none_or(|reclaimed| seq > reclaimed)
        });
        let commands = self
            .shared
            .store
            .call(|store| Ok(open(store)?.stored_commands()?))
            .await?;
        let mut files = Vec::new();
        let mut closed_go = HashSet::new();
        for command in commands {
            if (lost::go_operation(&command)
                || matches!(command.kind, Some(Kind::GoNativeStart(_))))
                && let Ok(id) = Uuid::parse_str(&command.execution_id)
                && closed_go.insert((id, command.execution_generation))
            {
                // Команда могла попасть в inbox между закрытием владения и падением воркера.
                let generation = command.execution_generation;
                self.shared
                    .store
                    .call(move |slot| {
                        let store = open(slot)?;
                        if store.ownership().get(id).is_some_and(|record| {
                            record.phase
                                == canterlot_proto::worker::ipc::OwnershipPhase::Released as i32
                                && record.generation == generation
                        }) {
                            manager::settle_go_commands(
                                store,
                                id,
                                generation,
                                true,
                                "generation_closed",
                            )?;
                        }
                        Ok(())
                    })
                    .await?;
            }
            // Команды Go ждут рукопожатия с хабом.
            if crate::go_execution::named_kind(&command).is_some()
                || canterlot_proto::go_native_execution::is_native_command(&command)
            {
                continue;
            }
            // Команды задач ждут согласованного соединения: без него `route` отклонил бы
            // годную команду. Сеанс доиграет их при подключении.
            if matches!(
                command.kind,
                Some(
                    Kind::StartInPlaceJob(_)
                        | Kind::CancelInPlaceJob(_)
                        | Kind::StageSource(_)
                        | Kind::CollectOutputs(_)
                        | Kind::CleanupSource(_)
                        | Kind::OwnerJobFinished(_)
                        | Kind::AttachRunner(_)
                )
            ) {
                continue;
            }
            if Self::is_file_command(&command) {
                files.push(command);
                continue;
            }
            let Ok(id) = Uuid::parse_str(&command.execution_id) else {
                continue;
            };
            let known = self
                .shared
                .infos
                .lock()
                .expect("infos lock")
                .contains_key(&id);
            // Непривязанные записи 1.2a остаются у сеанса до согласования exec_v1.
            if known
                || matches!(
                    command.kind,
                    Some(Kind::StartExecution(_) | Kind::StopExecution(_))
                )
            {
                self.route(command).await?;
            }
        }
        self.shared.remember_cj_states(states);
        drop(_route);
        for command in files {
            self.file_command(command).await?;
        }
        Ok(attached)
    }

    pub async fn handle(&self, command: Command, accept: Accept) -> Result<(), ExecError> {
        self.handle_with_outcome(command, accept).await.map(|_| ())
    }

    /// Тот же путь команды с явным безопасным исходом для будущей проводки хаба:
    /// наружу выходит только класс и стабильный код, без квитанций и содержимого.
    pub async fn handle_with_outcome(
        &self,
        command: Command,
        accept: Accept,
    ) -> Result<NamedGoOutcome, ExecError> {
        let named = crate::go_execution::named_kind(&command).is_some();
        let native = canterlot_proto::go_native_execution::is_native_command(&command);
        let _route = self.shared.route_lock.lock().await;
        // Нативная команда не проходит повторный маршрут и не терминализирует
        // чужую запись по уже существующей квитанции/коллизии.
        if native && !matches!(&accept, Accept::Stored { .. } | Accept::Redelivered { .. }) {
            return Ok(NamedGoOutcome::NotNamed);
        }
        let outcome = match accept {
            Accept::Stored { .. } | Accept::Redelivered { .. } => NamedGoOutcome::Admitted,
            Accept::Duplicate => {
                let id = command.command_id.clone();
                let state = self
                    .shared
                    .store
                    .call(move |store| Ok(open(store)?.command_state(&id)?))
                    .await?;
                if state.is_none_or(|state| state.terminal) {
                    return Ok(if named {
                        NamedGoOutcome::Duplicate
                    } else {
                        NamedGoOutcome::NotNamed
                    });
                }
                NamedGoOutcome::Duplicate
            }
            Accept::Stale => {
                return Ok(if named {
                    NamedGoOutcome::Stale
                } else {
                    NamedGoOutcome::NotNamed
                });
            }
            Accept::DroppedInvalidId => {
                return Ok(if named {
                    NamedGoOutcome::DroppedInvalidId
                } else {
                    NamedGoOutcome::NotNamed
                });
            }
            Accept::Rejected { reason, .. } => {
                return Ok(if named {
                    NamedGoOutcome::Rejected { reason }
                } else {
                    NamedGoOutcome::NotNamed
                });
            }
            Accept::NativeRetryBlocked { .. } => return Ok(NamedGoOutcome::NotNamed),
            Accept::Collision => {
                return Ok(if named {
                    NamedGoOutcome::Collision
                } else {
                    NamedGoOutcome::NotNamed
                });
            }
        };
        if crate::go_execution::named_kind(&command).is_some()
            && let Some(binding) = crate::go_execution::command_binding(&command)
            && self.shared.is_usage_only_source(&binding.account)
        {
            manager::reject(&self.shared, &command, "unsupported_command").await?;
            return Ok(NamedGoOutcome::Rejected {
                reason: "unsupported_command",
            });
        }
        if Self::is_file_command(&command) {
            drop(_route);
            self.file_command(command).await?;
        } else {
            self.route(command).await?;
        }
        Ok(if named {
            outcome
        } else {
            NamedGoOutcome::NotNamed
        })
    }

    async fn route(&self, command: Command) -> Result<(), ExecError> {
        let Some(kind) = &command.kind else {
            return Ok(());
        };
        // Нативные команды Go в этом срезе не исполняются и не отправляются
        // сопровождению: только явный отказ до актора и IPC.
        if canterlot_proto::go_native_execution::is_native_command(&command) {
            let reason = if !self.shared.go_native_execution.load(Ordering::SeqCst)
                || !self.shared.hub_go_native_execution.load(Ordering::SeqCst)
            {
                "capability_missing"
            } else {
                "unsupported_command"
            };
            return manager::reject(&self.shared, &command, reason).await;
        }
        // Защищённые команды сейчас не поддерживаются: сохранённую
        // или повторную копию нельзя пустить прежним путём запуска или ввода.
        if matches!(kind, Kind::GuardedStart(_) | Kind::GuardedInput(_)) {
            return manager::reject_invalid(&self.shared, &command).await;
        }
        if crate::go_execution::named_kind(&command).is_some()
            && self.shared.go_execution.load(Ordering::SeqCst)
            && !self.shared.hub_go_execution.load(Ordering::SeqCst)
        {
            // Без согласования с текущим хабом сохранённая команда остаётся
            // непогашенной: её доиграет сеанс с подходящим хабом.
            return Ok(());
        }
        if crate::go_execution::named_kind(&command).is_some()
            && let Some(binding) = crate::go_execution::command_binding(&command)
            && self.shared.is_usage_only_source(&binding.account)
        {
            return manager::reject(&self.shared, &command, "unsupported_command").await;
        }
        if let Kind::GoStart(go) = kind {
            if !self.shared.go_execution.load(Ordering::SeqCst) {
                return manager::reject_invalid(&self.shared, &command).await;
            }
            if self.shared.machine_shutdown.load(Ordering::SeqCst) {
                tracing::info!(
                    execution_id = %command.execution_id,
                    kind = "start_held",
                    "machine is shutting down; start waits for the next boot"
                );
                let mut held = self.shared.held_starts.lock().expect("held starts lock");
                if !held
                    .iter()
                    .any(|known| known.command_id == command.command_id)
                {
                    held.push(command);
                }
                return Ok(());
            }
            let go = go.clone();
            return self.start_named(command, go).await;
        }
        if let Kind::StartExecution(start) = kind {
            let start = start.clone();
            let permit = if start.worktree.is_some() {
                let Some(permit) = self.shared.reserve_worktree(&command).await? else {
                    return Ok(());
                };
                Some(permit)
            } else {
                None
            };
            return Self::start(&self.shared, command, start, permit).await;
        }
        // Команда остаётся в хранилище неподтверждённой: сеанс доиграет её после перезапуска.
        if matches!(kind, Kind::StartInPlaceJob(_))
            && self.shared.container_stopping.load(Ordering::SeqCst)
        {
            return Ok(());
        }
        if matches!(kind, Kind::StartInPlaceJob(_) | Kind::CancelInPlaceJob(_)) {
            return self.in_place_job(command).await;
        }
        if matches!(
            kind,
            Kind::StageSource(_)
                | Kind::CollectOutputs(_)
                | Kind::CleanupSource(_)
                | Kind::OwnerJobFinished(_)
                | Kind::AttachRunner(_)
        ) {
            return self.carrier_command(command).await;
        }
        let Ok(id) = Uuid::parse_str(&command.execution_id) else {
            return manager::reject_invalid(&self.shared, &command).await;
        };
        let sender = self
            .shared
            .actors
            .lock()
            .expect("actors lock")
            .get(&id)
            .cloned();
        if let Some(sender) = sender
            && sender.send(Msg::Command(command.clone())).is_ok()
        {
            return Ok(());
        }
        manager::answer_without_execution(&self.shared, &command).await
    }

    /// Команды несущей уровня машины: исполнения у них нет, ответ — факты журнала. Пока
    /// `runners_v1` не согласована на соединении, команда остаётся непогашенной и доигрывается
    /// сеансом, где она согласована.
    async fn carrier_command(&self, command: Command) -> Result<(), ExecError> {
        use crate::carrier::commands::CommandError;
        let Some(carrier) = self.shared.carrier.get().cloned() else {
            return manager::reject(&self.shared, &command, "capability_missing").await;
        };
        match carrier.handle(&command).await {
            Ok(()) | Err(CommandError::NotNegotiated) => Ok(()),
            Err(CommandError::Invalid) => {
                manager::reject(&self.shared, &command, "unsupported_command").await
            }
            Err(CommandError::Io) => {
                tracing::warn!(
                    kind = "carrier_command_failed",
                    "carrier command was not applied"
                );
                Ok(())
            }
        }
    }

    /// Команды задач на месте уровня машины: исполнения у них нет, ответ — факты задач.
    /// Без согласованной возможности команда отклоняется, а не теряется молча.
    async fn in_place_job(&self, command: Command) -> Result<(), ExecError> {
        use crate::jobs::JobError;
        let Some(jobs) = self.shared.jobs.get().cloned() else {
            return manager::reject(&self.shared, &command, "capability_missing").await;
        };
        let result = match &command.kind {
            Some(Kind::StartInPlaceJob(_)) => jobs.start(&command).await,
            Some(Kind::CancelInPlaceJob(_)) => jobs.cancel(&command).await,
            _ => Err(JobError::Invalid),
        };
        match result {
            Ok(()) => Ok(()),
            Err(JobError::NotNegotiated) => {
                manager::reject(&self.shared, &command, "capability_missing").await
            }
            Err(JobError::Invalid) => {
                manager::reject(&self.shared, &command, "unsupported_command").await
            }
            // Хранилище или диск не ответили: команда остаётся непогашенной и доиграется
            // при следующем подключении; занятый каталог попытки второй запуск не допустит.
            Err(JobError::Io | JobError::Sink) => {
                tracing::warn!(
                    kind = "job_command_failed",
                    "in-place job command was not applied"
                );
                Ok(())
            }
        }
    }

    async fn start(
        shared: &Arc<Shared>,
        command: Command,
        start: StartExecution,
        permit: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> Result<(), ExecError> {
        if permit.is_some() {
            let check = command.clone();
            if !shared
                .store
                .call(move |slot| {
                    Ok(open(slot)?
                        .inbox_command(&check.command_id, check.dispatch_attempt)?
                        .as_ref()
                        == Some(&check))
                })
                .await?
            {
                return Ok(());
            }
        }
        if shared.machine_shutdown.load(Ordering::SeqCst) {
            tracing::info!(
                execution_id = %command.execution_id,
                kind = "start_held",
                "machine is shutting down; start waits for the next boot"
            );
            let mut held = shared.held_starts.lock().expect("held starts lock");
            if !held
                .iter()
                .any(|known| known.command_id == command.command_id)
            {
                held.push(command);
            }
            return Ok(());
        }
        let (Ok(id), Ok(conversation_id)) = (
            Uuid::parse_str(&command.execution_id),
            Uuid::parse_str(&start.conversation_id),
        ) else {
            return manager::reject(shared, &command, "unsupported_command").await;
        };
        let existing = shared.actors.lock().expect("actors lock").get(&id).cloned();
        if let Some(sender) = existing {
            let _ = sender.send(Msg::Command(command));
            return Ok(());
        }
        let (known, cancelled) = shared
            .store
            .call(move |store| {
                let store = open(store)?;
                Ok((
                    store.ownership().get(id).is_some(),
                    store.start_cancelled(id),
                ))
            })
            .await?;
        if known || cancelled {
            return shared
                .cj(
                    vec![],
                    vec![(command.command_id.clone(), command.dispatch_attempt)],
                )
                .await;
        }
        let validated = match manager::validate(shared, &command, &start, conversation_id).await? {
            Ok(validated) => validated,
            Err(reason) => {
                tracing::warn!(
                    execution_id = %command.execution_id,
                    kind = "start_rejected",
                    reason,
                    "execution start rejected"
                );
                return manager::reject(shared, &command, reason).await;
            }
        };
        {
            let mut infos = shared.infos.lock().expect("infos lock");
            infos.insert(
                id,
                ExecInfo {
                    conversation_id,
                    generation: command.execution_generation,
                    state: "starting".into(),
                    outcome: String::new(),
                    attached: false,
                    attachment_epoch: 0,
                    sj_journal_id: None,
                    last_seq: 0,
                    acked_seq: 0,
                    retired: false,
                    cj_terminal_seq: None,
                    native_conversation_id: (!start.native_conversation_id.is_empty())
                        .then(|| start.native_conversation_id.clone()),
                    lost_journal: false,
                },
            );
        }
        manager::spawn_with_permit(
            shared,
            id,
            Start::Spawn(Box::new(manager::SpawnRequest {
                command,
                start,
                workdir: validated.workdir,
                source: validated.source,
                conversation_id,
                named: None,
                native: None,
            })),
            permit,
        );
        Ok(())
    }

    async fn start_named(
        &self,
        command: Command,
        go: canterlot_proto::worker::v1::GoStart,
    ) -> Result<(), ExecError> {
        let shared = &self.shared;
        let (Some(binding), Some(start)) = (go.binding.clone(), go.start.clone()) else {
            return manager::reject(shared, &command, "unsupported_command").await;
        };
        if !crate::go_execution::valid_binding_shape(&binding)
            || !canterlot_proto::limits::valid_go_start(&go)
            || !crate::go_execution::canonical_uuid(&command.command_id)
            || !crate::go_execution::canonical_uuid(&command.execution_id)
            || command.execution_generation == 0
            || command.execution_generation > i64::MAX as u64
            || !crate::go_execution::canonical_uuid(&start.conversation_id)
            || !start.fork_from_native.is_empty()
            || start.fork_recipe.is_some()
        {
            return manager::reject(shared, &command, "unsupported_command").await;
        }
        if shared.is_usage_only_source(&binding.account) {
            return manager::reject(shared, &command, "unsupported_command").await;
        }
        let (Ok(id), Ok(conversation_id)) = (
            Uuid::parse_str(&command.execution_id),
            Uuid::parse_str(&start.conversation_id),
        ) else {
            return manager::reject(shared, &command, "unsupported_command").await;
        };
        let existing = shared.actors.lock().expect("actors lock").get(&id).cloned();
        if let Some(sender) = existing {
            let _ = sender.send(Msg::Command(command));
            return Ok(());
        }
        let (known, cancelled) = shared
            .store
            .call(move |store| {
                let store = open(store)?;
                Ok((
                    store.ownership().get(id).is_some(),
                    store.start_cancelled(id),
                ))
            })
            .await?;
        if known || cancelled {
            return shared
                .cj(
                    vec![],
                    vec![(command.command_id.clone(), command.dispatch_attempt)],
                )
                .await;
        }
        let validated = match manager::validate(shared, &command, &start, conversation_id).await? {
            Ok(validated) => validated,
            Err(reason) => {
                tracing::warn!(
                    execution_id = %command.execution_id,
                    kind = "start_rejected",
                    reason,
                    "execution start rejected"
                );
                return manager::reject(shared, &command, reason).await;
            }
        };
        let data_dir = shared.data_dir().await?.clone();
        let verify_binding = binding.clone();
        let verified = {
            let usage_only = shared.usage_only_sources();
            tokio::task::spawn_blocking(move || {
                crate::go_execution::verify_registry_binding(
                    &data_dir,
                    &verify_binding,
                    usage_only.as_ref(),
                )
            })
            .await
            .map_err(|_| ExecError::Shutdown)?
        };
        if let Err(reason) = verified {
            return manager::reject(shared, &command, reason).await;
        }
        {
            let mut infos = shared.infos.lock().expect("infos lock");
            infos.insert(
                id,
                ExecInfo {
                    conversation_id,
                    generation: command.execution_generation,
                    state: "starting".into(),
                    outcome: String::new(),
                    attached: false,
                    attachment_epoch: 0,
                    sj_journal_id: None,
                    last_seq: 0,
                    acked_seq: 0,
                    retired: false,
                    cj_terminal_seq: None,
                    native_conversation_id: (!start.native_conversation_id.is_empty())
                        .then(|| start.native_conversation_id.clone()),
                    lost_journal: false,
                },
            );
        }
        self.spawn_actor(
            id,
            Start::Spawn(Box::new(manager::SpawnRequest {
                command,
                start,
                workdir: validated.workdir,
                source: validated.source,
                conversation_id,
                named: Some(binding),
                native: None,
            })),
        );
        Ok(())
    }

    fn is_file_command(command: &Command) -> bool {
        matches!(
            command.kind,
            Some(Kind::RemoveWorktree(_) | Kind::RevokeSecret(_) | Kind::ForgetConversation(_))
        )
    }

    /// Отзыв остаётся в порядке команд и доставок. Удаление рабочей копии
    /// при занятых слотах не задерживает следующие команды сеанса.
    async fn file_command(&self, command: Command) -> Result<(), ExecError> {
        if let Some(Kind::RevokeSecret(request)) = &command.kind {
            return manager::revoke_secret(&self.shared, &command, request).await;
        }
        if matches!(command.kind, Some(Kind::RemoveWorktree(_))) {
            if let Some(permit) = self.shared.reserve_worktree(&command).await? {
                self.shared.launch_removal(&command, permit);
            }
            return Ok(());
        }
        let shared = self.shared.clone();
        let permit = shared
            .file_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ExecError::Shutdown)?;
        let key = command.command_id.clone();
        if !shared
            .forget_jobs
            .lock()
            .expect("forget jobs lock")
            .insert(key.clone())
        {
            return Ok(());
        }
        let task = tokio::spawn(async move {
            let _permit = permit;
            let result = match &command.kind {
                Some(Kind::ForgetConversation(request)) => {
                    manager::forget_conversation(&shared, &command, request).await
                }
                _ => unreachable!(),
            };
            if let Err(error) = result {
                tracing::warn!(error_kind = ?std::mem::discriminant(&error), "file operation failed");
            }
            shared
                .forget_jobs
                .lock()
                .expect("forget jobs lock")
                .remove(&key);
        });
        self.shared.track_task(task);
        Ok(())
    }

    fn spawn_actor(&self, id: Uuid, start: Start) {
        manager::spawn_actor(&self.shared, id, start);
    }
}

/// Приёмник задач на месте: факты уходят в журнал управления, журнал попытки — через общий
/// канал загрузки медиа. Слабая ссылка не даёт менеджеру и общему состоянию держать друг друга.
struct JobsSink {
    shared: std::sync::Weak<Shared>,
}

#[async_trait::async_trait]
impl crate::jobs::JobSink for JobsSink {
    async fn facts(
        &self,
        facts: Vec<Body>,
        terminal: Vec<(String, u32)>,
    ) -> Result<(), crate::jobs::JobError> {
        let shared = self.shared.upgrade().ok_or(crate::jobs::JobError::Sink)?;
        shared
            .cj(facts, terminal)
            .await
            .map_err(|_| crate::jobs::JobError::Sink)
    }

    async fn upload_log(
        &self,
        header: canterlot_proto::worker::v1::MediaHeader,
        path: PathBuf,
    ) -> Result<(), crate::jobs::JobError> {
        let shared = self.shared.upgrade().ok_or(crate::jobs::JobError::Sink)?;
        let slot = shared.media_sink.subscribe();
        let backoff_cap = shared.attachment_config.fetch_backoff_cap;
        drop(shared);
        crate::media::upload(slot, &path, header, backoff_cap)
            .await
            .map_err(|_| crate::jobs::JobError::Sink)
    }
}

#[async_trait::async_trait]
impl crate::carrier::commands::FactSink for JobsSink {
    async fn facts(&self, facts: Vec<Body>, terminal: Vec<(String, u32)>) -> Result<(), ()> {
        let shared = self.shared.upgrade().ok_or(())?;
        shared.cj(facts, terminal).await.map_err(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probes(path: &std::path::Path) -> Vec<std::ffi::OsString> {
        std::fs::read_dir(path)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".storage-probe-")
            })
            .map(|entry| entry.file_name())
            .collect()
    }

    #[tokio::test]
    async fn finished_tasks_do_not_accumulate_in_the_shared_list() {
        let mut tasks: Vec<JoinHandle<()>> = Vec::new();
        for _ in 0..3 {
            tasks.push(tokio::spawn(async {}));
        }
        for _ in 0..10 {
            if tasks.iter().all(JoinHandle::is_finished) {
                break;
            }
            tokio::task::yield_now().await;
        }
        let (release, pending) = tokio::sync::oneshot::channel::<()>();
        tasks.push(tokio::spawn(async move {
            let _ = pending.await;
        }));
        retain_unfinished(&mut tasks);
        assert_eq!(tasks.len(), 1);
        assert!(!tasks[0].is_finished());
        let _ = release.send(());
    }

    #[test]
    fn storage_preflight_rejects_full_and_unwritable_and_removes_the_probe() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        assert_eq!(storage_preflight(&data), Ok(()));
        assert!(probes(&data).is_empty(), "the probe must be removed");

        assert_eq!(
            storage_preflight_with_min_free(&data, u64::MAX),
            Err(StorageRejection::DiskFull)
        );
        assert!(probes(&data).is_empty());

        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o500)).unwrap();
        let rejection = storage_preflight(&data);
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(rejection, Err(StorageRejection::Unavailable));
        assert!(probes(&data).is_empty(), "a failed probe must not remain");
    }
}
