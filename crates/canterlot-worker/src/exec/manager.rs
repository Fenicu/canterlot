use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, SystemTime},
};

use canterlot_proto::{
    limits::{
        IPC_CAP_COMPACT, IPC_CAP_GO_EXECUTION_V1, IPC_CAP_GO_NATIVE_EXECUTION_V1, IPC_CAP_GOALS,
        IPC_CAP_GUARDED_INTERRUPT, IPC_CAP_SESSION_CATALOG_CODEX_V1,
        IPC_CAP_SESSION_CATALOG_OPENCODE_V1, IPC_CAP_SESSION_CATALOG_PI_V1, IPC_CAP_SHUTDOWN_STOP,
        IPC_CAP_STEER, IPC_MAX_MESSAGE_BYTES, IPC_PROTOCOL_VERSION,
    },
    worker::{
        ipc::{
            CliStarted, CompactRequest, ControlToSupervisor, Deliver, DeliverAck, InterruptRequest,
            LocalFile, MediaResult, MediaUpload, Ownership, OwnershipPhase, ShipFrom, SjAck,
            SjBatch, StartCli, StopRequest, SupervisorToControl, control_to_supervisor as down,
            supervisor_to_control as up,
        },
        v1::{
            AttachmentFailed, AttachmentReady, AttachmentRef, CancelInput, Command,
            CommandRejected, CompactionState, CompactionStatus, ContentBlock, DecisionNotApplied,
            ExecutionState, GoExecutionBinding, InputCancelLost, InputCancelWon,
            InputDispatchDeferred, InputWithdrawn, InterruptState, InterruptStatus, MediaHeader,
            RemoveWorktree, RequestSessionCatalog, SessionCatalogReply, StartExecution,
            WithdrawInput, WithdrawRefused, WorktreeRemoved, command::Kind, content_block,
            record_body::Body,
        },
    },
};
use sha2::{Digest, Sha256};
use tokio::{
    net::unix::{OwnedReadHalf, OwnedWriteHalf},
    sync::{mpsc, watch},
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    AdapterConfig, ExecError, Shared, SjRelay, SupervisorSpecParams, lost, maintenance, open,
    procfs, spawn, supervisor_spec_toml,
};
use crate::{
    adapter,
    attachments::{AttachmentStore, FetchError, RetryPolicy},
    media::{self, PutError},
    session::WorkerError,
    supervisor::ipc::{read_message, write_message},
};

pub(super) mod native_probe;

const ORPHANED: &str = "owner_lost";
const REPORTED: &str = "owner_lost_reported";
/// Намерение сообщить `owner_lost`: запись принадлежности получает его до факта в CJ.
/// Рестарт, который застал намерение, дописывает факт заново: иначе смерть воркера между
/// фактом и пометкой оставила бы сессию в `owner_lost` без наблюдателя.
const OWNER_LOST_INTENT: &str = "owner_lost_intent";
const RECONNECT_EVERY: Duration = Duration::from_millis(200);
/// Сколько раз актор одного исполнения поднимается заново после ошибки за жизнь воркера.
const MAX_ACTOR_RESTARTS: u32 = 3;

#[allow(clippy::large_enum_variant)]
pub(crate) enum Msg {
    #[cfg(feature = "test-seams")]
    InputBarrier {
        epoch: u64,
        permit: Arc<tokio::sync::OwnedSemaphorePermit>,
        reply: tokio::sync::oneshot::Sender<()>,
    },
    Command(Command),
    NativeCommand(Command, super::NativeDispatch),
    SjAck(u64),
    Replay(u64),
    AttachmentProgress {
        key: (Uuid, u32),
        native_link: Option<super::NativeDispatch>,
        attachment_id: String,
        result: Result<(), FetchError>,
        retryable: bool,
    },
    FetchFinished {
        key: (Uuid, u32),
        native_link: Option<super::NativeDispatch>,
        files: Result<Vec<LocalFile>, FetchError>,
    },
    MediaFinished {
        media_id: Uuid,
        result: Result<(), PutError>,
    },
    ShareFinished {
        share_id: Uuid,
        result: Result<(), PutError>,
    },
    AgentCallDone {
        call_id: Uuid,
        result: crate::adapter::AgentCallResult,
    },
    /// Машина выключается: остановить сопровождение со сроком. Ответ — ушла ли остановка.
    MachineShutdown {
        deadline: Duration,
        reply: tokio::sync::oneshot::Sender<bool>,
    },
    /// Запрос каталога активного исполнения: ответ уходит вызывающему, только
    /// если пришёл с этой привязки до срока и повторил запрос целиком.
    SessionCatalog {
        request: RequestSessionCatalog,
        reply: tokio::sync::oneshot::Sender<SessionCatalogReply>,
        deadline: Instant,
        epoch: u64,
        cancelled: Arc<Mutex<bool>>,
    },
    /// Ожидание снято вызывающим: его ответ уже никому не нужен.
    SessionCatalogCancel {
        request_id: String,
    },
}

/// Ожидание ответа сопровождения на запрос каталога: хранится вместе с
/// запросом, чтобы чужое или перепутанное эхо не закрыло ожидание.
struct PendingCatalogRequest {
    request: RequestSessionCatalog,
    reply: tokio::sync::oneshot::Sender<SessionCatalogReply>,
    deadline: Instant,
}

/// Загрузка картинки агента на хаб; прерывается вместе с актором.
struct MediaTask(tokio::task::JoinHandle<()>);
impl Drop for MediaTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct FetchTask {
    command: Command,
    references: Vec<AttachmentRef>,
    cancel: CancellationToken,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for FetchTask {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) struct NativeSpawn {
    pub spec: crate::supervisor::NativeGoSpec,
    pub binding: canterlot_proto::worker::v1::GoNativeExecutionBinding,
    pub dispatch: super::NativeDispatch,
}

pub(super) struct SpawnRequest {
    pub command: Command,
    pub start: StartExecution,
    pub workdir: PathBuf,
    /// Проверенный исходный каталог, если рабочую копию надо подготовить перед запуском.
    pub source: Option<PathBuf>,
    pub conversation_id: Uuid,
    /// Неизменяемая именованная привязка Go; `None` — прежний путь запуска.
    pub named: Option<GoExecutionBinding>,
    pub native: Option<NativeSpawn>,
}

pub(super) enum Start {
    Spawn(Box<SpawnRequest>),
    Reattach(Box<(spawn::Linked, Ownership)>),
}

// Размер варианта растёт с аддитивными полями IPC: форму не меняем.
#[allow(clippy::large_enum_variant)]
enum Up {
    Msg(up::Msg),
    ProbeReply(
        Arc<native_probe::Probe>,
        canterlot_proto::worker::v1::GoNativeInputReadinessReply,
        tokio::sync::OwnedSemaphorePermit,
    ),
    #[cfg(feature = "test-seams")]
    Observation(Box<native_probe::transport::Response>),
    Eof,
}
struct Link {
    write: OwnedWriteHalf,
    up_rx: mpsc::UnboundedReceiver<Up>,
}

/// Пробная запись одного кадра каталога без ожидания сокета: насос исполнения
/// не блокируется заполненным буфером. `Ok(false)` — ни одного байта не
/// записано, запрос можно потерять. Частичный кадр или ошибка означают, что
/// связь закрывается: недописанный кадр не должен пережить её.
fn try_send_session_catalog(link: &mut Link, request: RequestSessionCatalog) -> Result<bool, ()> {
    try_send_frame(link, down::Msg::RequestSessionCatalog(request))
}

fn try_send_frame(link: &mut Link, msg: down::Msg) -> Result<bool, ()> {
    use prost::Message as _;
    let message = ControlToSupervisor { msg: Some(msg) };
    let length = message.encoded_len();
    if length > IPC_MAX_MESSAGE_BYTES {
        return Ok(false);
    }
    let mut frame = Vec::with_capacity(4 + length);
    frame.extend_from_slice(&u32::try_from(length).map_err(|_| ())?.to_be_bytes());
    message.encode(&mut frame).map_err(|_| ())?;
    match link.write.try_write(&frame) {
        Ok(written) if written == frame.len() => Ok(true),
        Ok(_) => Err(()),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(_) => Err(()),
    }
}

pub(super) fn is_orphaned(record: &Ownership) -> bool {
    record.released_reason == ORPHANED && record.phase != OwnershipPhase::Released as i32
}

pub(super) fn has_owner_lost_intent(record: &Ownership) -> bool {
    record.released_reason == OWNER_LOST_INTENT && record.phase != OwnershipPhase::Released as i32
}

pub(super) fn is_reported(record: &Ownership) -> bool {
    record.released_reason == REPORTED
}

fn sha256(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}

fn start_reader(
    mut read: OwnedReadHalf,
    probes: Option<native_probe::ReplyGate>,
) -> mpsc::UnboundedReceiver<Up> {
    let (sender, receiver) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let probes = probes.map(|gate| (gate, Arc::new(tokio::sync::Semaphore::new(1))));
        loop {
            tokio::select! {
                () = sender.closed() => break,
                message = read_message::<SupervisorToControl, _>(&mut read) => match message {
                    Ok(message) => {
                        let event = match message.msg {
                            #[cfg(not(feature = "test-seams"))]
                            Some(up::Msg::GoNativeInputReconcileReply(_)) => continue,
                            #[cfg(feature = "test-seams")]
                            Some(up::Msg::GoNativeInputReconcileReply(reply)) => {
                                let Some(response) = probes.as_ref()
                                    .and_then(|(gate, _)| gate.socket.as_ref())
                                    .and_then(|socket| socket.take(reply)) else { continue };
                                Up::Observation(response)
                            }
                            Some(up::Msg::GoNativeInputReadinessReply(reply)) => {
                                let Some((gate, budget)) = &probes else { continue };
                                let Some(original) = native_probe::take_for_reply(gate, &reply) else {
                                    continue;
                                };
                                let Ok(permit) = budget.clone().try_acquire_owned() else {
                                    continue;
                                };
                                Up::ProbeReply(original, reply, permit)
                            }
                            Some(message) => Up::Msg(message),
                            None => continue,
                        };
                        if sender.send(event).is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        #[cfg(feature = "test-seams")]
                        if let Some(socket) = probes.as_ref().and_then(|(gate, _)| gate.socket.as_ref()) {
                            socket.close();
                        }
                        let _ = sender.send(Up::Eof);
                        break;
                    }
                },
            }
        }
    });
    receiver
}

async fn ownership_update(
    shared: &Shared,
    id: Uuid,
    change: impl FnOnce(&mut Ownership) + Send + 'static,
) -> Result<(), ExecError> {
    let record = shared
        .store
        .call(move |store| {
            let store = open(store)?;
            let Some(mut record) = store.ownership().get(id).cloned() else {
                return Ok(None);
            };
            change(&mut record);
            store.update_ownership(record.clone())?;
            Ok(Some(record))
        })
        .await?;
    if let Some(record) = record {
        shared.remember_ownership(&record);
    }
    Ok(())
}

/// Что из отправленных записей журнала касается команд, лежащих у управляющей службы.
#[derive(Default)]
struct Relayed {
    terminal: Vec<(String, u32)>,
    transmitted: Vec<(String, u32)>,
    decisions: Vec<(String, String)>,
    input_controls: Vec<Body>,
}

impl Relayed {
    fn note(&mut self, body: &Body) {
        if matches!(
            body,
            Body::CancelLost(_)
                | Body::CancelWon(_)
                | Body::InputWithdrawn(_)
                | Body::WithdrawRefused(_)
                | Body::InputRejected(_)
        ) {
            self.input_controls.push(body.clone());
        }
        match body {
            Body::DecisionApplied(f) => self
                .decisions
                .push((f.request_id.clone(), f.decision_id.clone())),
            Body::DecisionNotApplied(f) => self
                .decisions
                .push((f.request_id.clone(), f.decision_id.clone())),
            Body::DecisionUnconfirmed(f) => self
                .decisions
                .push((f.request_id.clone(), f.decision_id.clone())),
            Body::InputAccepted(f) => self
                .terminal
                .push((f.command_id.clone(), f.dispatch_attempt)),
            Body::InputRejected(f) => self
                .terminal
                .push((f.command_id.clone(), f.dispatch_attempt)),
            Body::AcceptanceUnconfirmed(f) => self
                .terminal
                .push((f.command_id.clone(), f.dispatch_attempt)),
            Body::CancelWon(f) => self
                .terminal
                .push((f.command_id.clone(), f.dispatch_attempt)),
            Body::InputWithdrawn(f) => self
                .terminal
                .push((f.command_id.clone(), f.dispatch_attempt)),
            Body::DispatchDeferred(f) => self
                .terminal
                .push((f.command_id.clone(), f.dispatch_attempt)),
            Body::CompactionStatus(f) if crate::store::compaction_terminal(f.state) => self
                .terminal
                .push((f.command_id.clone(), f.dispatch_attempt)),
            Body::TransmissionStarted(f) => self
                .transmitted
                .push((f.command_id.clone(), f.dispatch_attempt)),
            _ => {}
        }
    }

    async fn store(
        self,
        shared: &Shared,
        execution: Uuid,
        generation: u64,
    ) -> Result<(), ExecError> {
        let Relayed {
            mut terminal,
            transmitted,
            decisions,
            input_controls,
        } = self;
        if terminal.is_empty()
            && transmitted.is_empty()
            && decisions.is_empty()
            && input_controls.is_empty()
        {
            return Ok(());
        }
        let execution = execution.to_string();
        shared
            .store
            .call(move |store| {
                let store = open(store)?;
                if !decisions.is_empty() {
                    for command in store.stored_commands()? {
                        if command.execution_id == execution
                            && let Some(Kind::DeliverDecision(decision)) = &command.kind
                            && decisions.iter().any(|(request, id)| {
                                request == &decision.request_id && id == &decision.decision_id
                            })
                        {
                            terminal.push((command.command_id.clone(), command.dispatch_attempt));
                        }
                    }
                }
                for (command_id, attempt) in transmitted {
                    if store.native_input_receipt_matches(
                        &command_id,
                        attempt,
                        &execution,
                        generation,
                    ) {
                        store.note_transmitted(&command_id)?;
                    }
                }
                // Отказ в отмене не закрывает нативный ввод без его собственного итога.
                for body in &input_controls {
                    if let Body::CancelLost(fact) = body
                        && store.native_input_receipt(&fact.command_id).is_none()
                    {
                        terminal.push((fact.command_id.clone(), fact.dispatch_attempt));
                    }
                }
                store.settle_native_input_controls(&execution, generation, input_controls)?;
                for (command_id, attempt) in terminal {
                    if store.native_input_receipt_matches(
                        &command_id,
                        attempt,
                        &execution,
                        generation,
                    ) {
                        store.mark_terminal(&command_id, attempt)?;
                    }
                }
                Ok(())
            })
            .await?;
        Ok(())
    }
}

/// Записи умершего сопровождения обновляют команды так же, как живые.
pub(super) async fn store_relayed(
    shared: &Shared,
    execution: Uuid,
    generation: u64,
    records: &[canterlot_proto::worker::v1::JournalRecord],
) -> Result<(), ExecError> {
    let mut relayed = Relayed::default();
    for body in records
        .iter()
        .filter_map(|record| record.body.as_ref().and_then(|body| body.body.as_ref()))
    {
        relayed.note(body);
    }
    relayed.store(shared, execution, generation).await
}

/// Регистрирует актор исполнения; новый отправитель заменяет прежний.
pub(super) fn spawn_actor(shared: &Arc<Shared>, id: Uuid, start: Start) {
    let generation = shared
        .infos
        .lock()
        .expect("infos lock")
        .get(&id)
        .map_or(0, |info| info.generation);
    let (sender, receiver) = mpsc::unbounded_channel();
    let mut actor = Actor::new(shared.clone(), id, generation, receiver);
    actor.registration = Some(sender.downgrade());
    shared
        .actors
        .lock()
        .expect("actors lock")
        .insert(id, sender);
    let task = tokio::spawn(actor.run(start));
    shared.track_task(task);
}

/// Сокеты и каталоги прерванных запусков: только то, на что нет записи принадлежности.
pub(super) async fn sweep_runtime(shared: &Shared) -> Result<(), ExecError> {
    let data_dir = shared.data_dir().await?.clone();
    let runtime_dir = shared.runtime_dir.clone();
    let spawn_timeout = shared.config.spawn_timeout;
    maintenance::ensure_test_runtime_allowed(runtime_dir.as_deref())?;
    let executions_dir = data_dir.join("executions");
    let now = SystemTime::now();
    let (executions, sockets) = tokio::task::spawn_blocking({
        let data_dir = data_dir.clone();
        let runtime_dir = runtime_dir.clone();
        move || {
            Ok::<_, io::Error>((
                maintenance::stale_executions(
                    &data_dir,
                    runtime_dir.as_deref(),
                    spawn_timeout,
                    now,
                )?,
                maintenance::stale_sockets(&data_dir, runtime_dir.as_deref())?,
            ))
        }
    })
    .await
    .map_err(|_| ExecError::Shutdown)??;
    for execution in executions {
        before_recheck(&execution.id.to_string()).await;
        // Актор регистрируется до создания каталога: если он есть, это запуск
        // в подготовке, и уборка не имеет права забрать его каталог.
        if shared
            .actors
            .lock()
            .expect("actors lock")
            .contains_key(&execution.id)
        {
            continue;
        }
        shared
            .store
            .call(move |slot| {
                if open(slot)?.ownership().get(execution.id).is_some() {
                    return Ok(());
                }
                if let Err(error) = maintenance::remove_stale_execution(
                    &execution,
                    spawn_timeout,
                    SystemTime::now(),
                ) {
                    tracing::warn!(
                        path = %execution.dir.display(),
                        reason = %error,
                        "stale execution removal failed"
                    );
                }
                Ok(())
            })
            .await?;
    }
    for (id, path) in sockets {
        before_recheck(&id.to_string()).await;
        let executions_dir = executions_dir.clone();
        shared
            .store
            .call(move |slot| {
                let store = open(slot)?;
                let unreleased = store
                    .ownership()
                    .unreleased()
                    .iter()
                    .any(|record| Path::new(&record.ipc_socket) == path.as_path());
                if unreleased {
                    return Ok(());
                }
                if let Err(error) = maintenance::remove_stale_socket(id, &path, &executions_dir) {
                    tracing::warn!(
                        path = %path.display(),
                        reason = %error,
                        "stale socket removal failed"
                    );
                }
                Ok(())
            })
            .await?;
    }
    Ok(())
}

/// Тестовый барьер между перечислением и удалением: проверяет, что решение перечитывается.
#[cfg(test)]
pub(super) type BeforeRecheck = std::sync::Arc<
    dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

#[cfg(test)]
pub(super) static BEFORE_RECHECK: std::sync::Mutex<Option<BeforeRecheck>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
async fn before_recheck(key: &str) {
    let hook = BEFORE_RECHECK
        .lock()
        .expect("maintenance hook lock")
        .clone();
    if let Some(hook) = hook {
        hook(key.to_owned()).await;
    }
}

#[cfg(not(test))]
async fn before_recheck(_: &str) {}

/// Уборка сборки в рабочих копиях. Простаивающая живая копия (`idle_cache_hours`)
/// теряет `incremental`, `target/lint` и старые тестовые бинарники, копия без живого
/// исполнения (`released_target_hours`) — весь `target` и `node_modules/.cache`.
/// Занятая сборка (замок cargo, процесс с каталогом, файлом или дескриптором под
/// `target`) не трогается. Решение перепроверяется в потоке хранилища, там же убираемое
/// переименовывается в корзину; удаление идёт потом, вне потока хранилища.
pub(super) async fn gc_worktrees(shared: &Shared) -> Result<(), ExecError> {
    let data_dir = shared.data_dir().await?.clone();
    let ages = *shared.cache_ages.lock().expect("cache ages lock");
    let trash = maintenance::trash_root(&data_dir);
    let listing_trash = trash.clone();
    let candidates = tokio::task::spawn_blocking(move || {
        if let Err(error) = maintenance::purge_trash(&listing_trash) {
            tracing::warn!(reason = %error, "gc trash purge failed");
        }
        maintenance::build_candidates(&data_dir, SystemTime::now(), ages.idle.min(ages.released))
    })
    .await
    .map_err(|_| ExecError::Shutdown)??;
    for candidate in candidates {
        before_recheck(&candidate.conversation_id).await;
        let conversation_id = candidate.conversation_id.clone();
        let path = candidate.path.clone();
        let trash = trash.clone();
        let staged = shared
            .store
            .call(move |slot| {
                let store = open(slot)?;
                let live = store
                    .ownership()
                    .unreleased()
                    .iter()
                    .any(|record| record.conversation_id == conversation_id);
                let (grade, age) = if live {
                    (maintenance::Grade::Idle, ages.idle)
                } else {
                    (maintenance::Grade::Released, ages.released)
                };
                let target = path.join("target");
                let idle = maintenance::build_newest(&target)
                    .and_then(|newest| SystemTime::now().duration_since(newest).ok())
                    .is_some_and(|elapsed| elapsed > age);
                if !idle {
                    return Ok(None);
                }
                // Замки cargo держатся до конца переименования: новая сборка ждёт их.
                let Some(locks) = maintenance::lock_build(&target) else {
                    return Ok(None);
                };
                if maintenance::target_in_use(&target, Path::new("/proc"), std::process::id()) {
                    return Ok(None);
                }
                let staged = match maintenance::stage_build(&path, grade, &trash) {
                    Ok(staged) => staged,
                    Err(error) => {
                        tracing::warn!(
                            path = %path.display(),
                            reason = %error,
                            "worktree build staging failed"
                        );
                        return Ok(None);
                    }
                };
                drop(locks);
                Ok(staged)
            })
            .await?;
        if let Some(batch) = staged {
            let path = batch.clone();
            let removed = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&batch))
                .await
                .map_err(|_| ExecError::Shutdown)?;
            if let Err(error) = removed
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    path = %path.display(),
                    reason = %error,
                    "gc trash batch removal failed"
                );
            }
        }
    }
    Ok(())
}

pub(super) async fn cleanup_released(shared: &Shared) -> Result<(), ExecError> {
    let records = shared
        .store
        .call(|store| Ok(open(store)?.ownership().released()))
        .await?;
    let root = shared.data_dir().await?.join("executions");
    for record in records {
        let Ok(id) = Uuid::parse_str(&record.execution_id) else {
            continue;
        };
        let dir = root.join(id.to_string());
        if Path::new(&record.exec_dir) != dir {
            continue;
        }
        if procfs::is_same_process(record.supervisor_pid, record.supervisor_start_ticks) {
            continue;
        }
        if dir.exists() {
            let spec = fs::read_to_string(dir.join("spec.toml"))
                .ok()
                .and_then(|text| toml::from_str::<crate::supervisor::PersistedSpec>(&text).ok());
            if let Some(spec) = spec {
                let socket = spec.ipc_socket.unwrap_or_else(|| dir.join("ipc.sock"));
                if socket == Path::new(&record.ipc_socket) {
                    match fs::remove_file(&socket) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            tracing::warn!(
                                path = %socket.display(),
                                reason = %error,
                                "released exec socket removal failed"
                            );
                        }
                    }
                }
            }
            if let Err(error) = fs::remove_dir_all(&dir)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    path = %dir.display(),
                    reason = %error,
                    "released exec dir removal failed"
                );
            }
        }
    }
    Ok(())
}

pub(super) async fn report_owner_lost(
    shared: &Shared,
    id: Uuid,
    generation: u64,
) -> Result<(), ExecError> {
    ownership_update(shared, id, |record| {
        if !is_reported(record) && !is_orphaned(record) {
            record.released_reason = OWNER_LOST_INTENT.into();
        }
    })
    .await?;
    shared
        .cj(
            vec![Body::ExecutionState(ExecutionState {
                execution_id: id.to_string(),
                generation,
                state: "owner_lost".into(),
                outcome: String::new(),
                native_conversation_id: String::new(),
                fresh_fork: false,
                canonical_workdir: String::new(),
                canonical_source: String::new(),
                interrupted_git: None,
            })],
            vec![],
        )
        .await?;
    ownership_update(shared, id, |record| {
        if record.released_reason == OWNER_LOST_INTENT {
            record.released_reason = ORPHANED.into();
        }
    })
    .await?;
    shared.with_info(id, |info| {
        info.state = "owner_lost".into();
        info.attached = false;
    });
    Ok(())
}

/// Запись `Spawning` текущей загрузки: воркер умер между записью принадлежности и
/// подтверждением сопровождения. `StartCli` уходит только после фазы `Attached`, поэтому
/// CLI при такой записи не запускался, и ждать решения владельца в `owner_lost` незачем.
/// Сопровождение, которое успело подняться, останавливается; запуск закрывается как
/// неудавшийся. `reported` — хаб уже знает исполнение как `owner_lost`.
pub(super) async fn close_never_started(
    shared: &Arc<Shared>,
    record: Ownership,
    reported: bool,
    start: Option<Command>,
    rebooted: bool,
) -> Result<(), ExecError> {
    let id = Uuid::parse_str(&record.execution_id).map_err(|_| ExecError::Verify("id"))?;
    let stray = if rebooted || record.exec_dir.is_empty() {
        None
    } else {
        match stray_supervisor(&record).await {
            Some(stray) => Some(stray),
            // Сокет пропал или attach задержался: это ещё не доказывает, что процесса нет.
            None => spawned_supervisor_alive(&record),
        }
    };
    if let Some(stray) = stray {
        tracing::warn!(
            execution_id = %id,
            supervisor_pid = stray.supervisor_pid,
            kind = "stray_supervisor",
            "supervisor of an unfinished start is stopped"
        );
        let grace = shared.config.supervisor.stop_grace;
        let group = super::group::terminate(&stray, grace).await;
        // CLI при записи `Spawning` не запускался: без снимка группы остановку доказывает
        // уход самого сопровождения.
        let stopped = group == super::group::Group::Empty
            || (group == super::group::Group::Unverifiable
                && !procfs::is_same_process(stray.supervisor_pid, stray.supervisor_start_ticks));
        if !stopped {
            // Остановить не вышло: дальше как с любым потерянным исполнением.
            if !reported {
                report_owner_lost(shared, id, record.generation).await?;
            }
            lost::watch(shared, stray, None);
            return Ok(());
        }
    }
    match start {
        // Хаб ещё ждёт ответа на команду старта: отказ запуска, как при неудавшемся `spawn`.
        Some(command) if !reported => {
            reject(shared, &command, "supervisor_start_failed").await?;
            let generation = record.generation;
            let released = shared
                .store
                .call(move |slot| {
                    let store = open(slot)?;
                    settle_go_commands(store, id, generation, false, "spawn_failed")?;
                    let mut record = store
                        .ownership()
                        .get(id)
                        .cloned()
                        .ok_or(WorkerError::Execution)?;
                    record.phase = OwnershipPhase::Released as i32;
                    record.released_reason = "spawn_failed".into();
                    store.update_ownership(record.clone())?;
                    Ok(record)
                })
                .await?;
            shared.remember_ownership(&released);
            let path = |text: &String| (!text.is_empty()).then(|| PathBuf::from(text));
            remove_failed_spawn(path(&record.ipc_socket), path(&record.exec_dir)).await;
        }
        // Команда старта уже погашена: исполнение выходит через `owner_lost`.
        _ => {
            if !reported {
                report_owner_lost(shared, id, record.generation).await?;
            }
            lost::watch(shared, record, Some(lost::SUPERVISOR_DIED));
        }
    }
    Ok(())
}

/// Живое сопровождение записи `Spawning`: оно отвечает на сокете из записи тем же секретом.
/// Возвращает запись с его PID и временем старта.
async fn stray_supervisor(record: &Ownership) -> Option<Ownership> {
    if record.exec_dir.is_empty() || record.ipc_socket.is_empty() {
        return None;
    }
    let id = Uuid::parse_str(&record.execution_id).ok()?;
    let secret = fs::read(Path::new(&record.exec_dir).join("secret")).ok()?;
    if sha256(&secret) != record.secret_sha256 {
        return None;
    }
    let linked = spawn::connect_attach(
        Path::new(&record.ipc_socket),
        &secret,
        id,
        record.generation,
        None,
        None,
    )
    .await
    .ok()?;
    let mut found = record.clone();
    found.supervisor_pid = linked.attached.pid;
    found.supervisor_start_ticks = linked.attached.start_ticks;
    Some(found)
}

/// Живое сопровождение записи `Spawning`, которое не ответило по IPC: по личности из записи
/// (pid и время старта; загрузку сверил вызывающий), а если запись не успела её получить,
/// по командной строке `supervise --exec-dir <каталог записи>`.
fn spawned_supervisor_alive(record: &Ownership) -> Option<Ownership> {
    let (pid, ticks) = if record.supervisor_pid != 0 {
        (record.supervisor_pid, record.supervisor_start_ticks)
    } else {
        procfs::find_supervisor(Path::new(&record.exec_dir))?
    };
    procfs::is_same_process(pid, ticks).then(|| {
        let mut found = record.clone();
        found.supervisor_pid = pid;
        found.supervisor_start_ticks = ticks;
        found
    })
}

/// Неудачный запуск не оставляет каталог и сокет до следующего старта воркера: уборка
/// находит их только по записи без владельца.
async fn remove_failed_spawn(socket: Option<PathBuf>, dir: Option<PathBuf>) {
    if let Some(socket) = socket
        && let Err(error) = tokio::fs::remove_file(&socket).await
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(
            path = %socket.display(),
            reason = %error,
            "failed spawn socket removal failed"
        );
    }
    if let Some(dir) = dir
        && let Err(error) = tokio::fs::remove_dir_all(&dir).await
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(
            path = %dir.display(),
            reason = %error,
            "failed spawn directory removal failed"
        );
    }
}

/// `verify` снова доказал то же живое сопровождение: хаб получает факт раньше записей `SJ`,
/// потому что `CJ` доигрывается до сверки. Сбой между записями только повторит доказательство.
pub(super) async fn reclaim_owner(
    shared: &Shared,
    id: Uuid,
    generation: u64,
) -> Result<u64, ExecError> {
    let (seq, record) = shared
        .store
        .call(move |store| {
            let store = open(store)?;
            let seq = store.append_cj_fact(Body::ExecutionState(ExecutionState {
                execution_id: id.to_string(),
                generation,
                state: "running".into(),
                outcome: canterlot_proto::OWNER_RECLAIMED.into(),
                native_conversation_id: String::new(),
                fresh_fork: false,
                canonical_workdir: String::new(),
                canonical_source: String::new(),
                interrupted_git: None,
            }))?;
            let mut record = store
                .ownership()
                .get(id)
                .cloned()
                .ok_or(WorkerError::Execution)?;
            record.released_reason.clear();
            record.reclaimed_cj_seq = seq;
            store.update_ownership(record.clone())?;
            Ok((seq, record))
        })
        .await?;
    shared.remember_ownership(&record);
    Ok(seq)
}

pub(super) async fn verify(
    shared: &Shared,
    record: &Ownership,
) -> Result<spawn::Linked, ExecError> {
    let id = Uuid::parse_str(&record.execution_id).map_err(|_| ExecError::Verify("id"))?;
    if record.phase != OwnershipPhase::Attached as i32 {
        return Err(ExecError::Verify("phase"));
    }
    if record.boot_id != *shared.boot_id().await? {
        return Err(ExecError::Verify("boot_id"));
    }
    let dir = shared
        .data_dir()
        .await?
        .join("executions")
        .join(id.to_string());
    if Path::new(&record.exec_dir) != dir {
        return Err(ExecError::Verify("exec_dir"));
    }
    if !procfs::is_same_process(record.supervisor_pid, record.supervisor_start_ticks) {
        tracing::debug!(
            execution_id = %id,
            supervisor_pid = record.supervisor_pid,
            expected_ticks = record.supervisor_start_ticks,
            proc = %procfs::describe(record.supervisor_pid),
            "verify: supervisor is not the recorded process"
        );
        return Err(ExecError::Verify("supervisor_process"));
    }
    tracing::debug!(
        execution_id = %id,
        supervisor_pid = record.supervisor_pid,
        proc = %procfs::describe(record.supervisor_pid),
        "verify: supervisor looks alive, attaching"
    );
    let secret = fs::read(dir.join("secret"))?;
    let spec: crate::supervisor::PersistedSpec =
        toml::from_str(&fs::read_to_string(dir.join("spec.toml"))?)
            .map_err(|_| ExecError::Verify("spec"))?;
    if spec.execution_id != id || spec.generation != record.generation {
        return Err(ExecError::Verify("spec"));
    }
    if Path::new(&record.ipc_socket) != spec.ipc_socket.unwrap_or_else(|| dir.join("ipc.sock")) {
        return Err(ExecError::Verify("ipc_socket"));
    }
    if sha256(&secret) != record.secret_sha256 {
        return Err(ExecError::Verify("secret"));
    }
    let started = Instant::now();
    let deadline = started + shared.config.supervisor.attach_wait;
    let linked = loop {
        let attempt = spawn::connect_attach(
            Path::new(&record.ipc_socket),
            &secret,
            id,
            record.generation,
            Some(record.supervisor_pid),
            None,
        );
        let result = tokio::time::timeout_at(deadline, attempt)
            .await
            .unwrap_or(Err(ExecError::AttachTimeout));
        match result {
            Ok(linked) => break linked,
            Err(error) => {
                tracing::debug!(
                    execution_id = %id,
                    reason = %error,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    proc = %procfs::describe(record.supervisor_pid),
                    "verify: attach attempt failed"
                );
                if Instant::now() >= deadline
                    || !procfs::is_same_process(
                        record.supervisor_pid,
                        record.supervisor_start_ticks,
                    )
                {
                    return Err(error);
                }
                sleep_until(deadline.min(Instant::now() + RECONNECT_EVERY)).await;
            }
        }
    };
    let attached = &linked.attached;
    if attached.pid != record.supervisor_pid
        || attached.start_ticks != record.supervisor_start_ticks
        || attached.sj_journal_id != record.sj_journal_id
    {
        return Err(ExecError::Verify("attached"));
    }
    Ok(linked)
}

/// Каталоги проверенного запуска: `source` задан только для изолированной рабочей копии.
pub(super) struct Validated {
    pub workdir: PathBuf,
    pub source: Option<PathBuf>,
}

pub(super) fn under_roots(roots: &[PathBuf], path: &Path) -> Option<PathBuf> {
    let path = fs::canonicalize(path).ok()?;
    roots
        .iter()
        .filter_map(|root| fs::canonicalize(root).ok())
        .any(|root| path.starts_with(root))
        .then_some(path)
}

/// Присланные пути равны своему каноническому виду: каталог запуска и, у рабочей копии,
/// источник. Сравнение строгое, по тексту, без нормализации.
fn validated_matches_request(start: &StartExecution, validated: &Validated) -> bool {
    let same = |given: &str, canonical: &Path| canonical.as_os_str() == std::ffi::OsStr::new(given);
    same(&start.workdir, &validated.workdir)
        && match (&start.worktree, &validated.source) {
            (Some(spec), Some(source)) => same(&spec.source_workdir, source),
            (None, None) => true,
            _ => false,
        }
}

/// Отказ запуска Codex, которому нужна песочница, когда её на машине нет. Нужна она в
/// `read_only` и любой боковой копии: адаптер форкает копию в `read_only` при любом режиме
/// разговора. `verdict` — `sandbox_unavailable` каталога; непустым считается и ответ «не знаю»
/// (срок или сбой пробы): хаб при нём тоже не предлагает `read_only` и отказывает запуску, а
/// воркер повторяет пробу и на следующем запуске вердикт уже будет ясным. Код тот же, что у
/// отказа хаба: хаб запись об отказе воркера принимает как есть.
pub(super) fn sandbox_refusal(start: &StartExecution, verdict: &str) -> Option<&'static str> {
    let needs = start.harness == "codex"
        && (start.permission_mode == "read_only" || !start.fork_from_native.is_empty());
    (needs && !verdict.is_empty()).then_some("codex_sandbox_unavailable")
}

pub(super) async fn validate(
    shared: &Shared,
    command: &Command,
    start: &StartExecution,
    conversation_id: Uuid,
) -> Result<Result<Validated, &'static str>, ExecError> {
    validate_with_roots(
        shared,
        command,
        start,
        conversation_id,
        &shared.config.allowed_workdir_roots,
    )
    .await
}

pub(super) async fn validate_with_roots(
    shared: &Shared,
    command: &Command,
    start: &StartExecution,
    conversation_id: Uuid,
    roots: &[PathBuf],
) -> Result<Result<Validated, &'static str>, ExecError> {
    let native = canterlot_proto::go_native_execution::is_native_command(command);
    if !native && !shared.enabled.load(Ordering::Relaxed) {
        return Ok(Err("hub_capability_missing"));
    }
    if !adapter::known_harness(&start.harness)
        || (start.harness == "claude_code"
            && shared
                .adapters
                .lock()
                .expect("adapter config lock")
                .claude_code
                .is_none())
        || (start.harness == "codex"
            && shared
                .adapters
                .lock()
                .expect("adapter config lock")
                .codex
                .is_none())
        || (start.harness == "opencode"
            && shared
                .adapters
                .lock()
                .expect("adapter config lock")
                .opencode
                .is_none())
    {
        return Ok(Err("harness_unavailable"));
    }
    // Команда могла встать в очередь хаба, пока песочница была в отчёте машины, и дойти уже без
    // неё: хаб решает по последнему отчёту, а воркер знает вердикт сейчас.
    let verdict = shared
        .codex_sandbox
        .get()
        .map(|verdict| *verdict.borrow())
        .unwrap_or_default();
    if let Some(reason) = sandbox_refusal(start, verdict) {
        return Ok(Err(reason));
    }
    let workdir = start.workdir.clone();
    let roots = roots.to_vec();
    let source = start
        .worktree
        .as_ref()
        .map(|spec| spec.source_workdir.clone());
    let data_dir = match source {
        Some(_) => Some(shared.data_dir().await?.clone()),
        None => None,
    };
    let canonical = tokio::task::spawn_blocking(move || match (source, data_dir) {
        (Some(source), Some(data_dir)) => {
            let source = under_roots(&roots, Path::new(&source))?;
            let root = PathBuf::from(crate::machine::worktree_root(&data_dir));
            let target = crate::worktree::resolve_target(&root, Path::new(&workdir))?;
            Some(Validated {
                workdir: target,
                source: Some(source),
            })
        }
        _ => Some(Validated {
            workdir: under_roots(&roots, Path::new(&workdir))?,
            source: None,
        }),
    })
    .await
    .map_err(|_| ExecError::Shutdown)?;
    let Some(validated) = canonical else {
        return Ok(Err("workdir_not_allowed"));
    };
    // Запуск по просьбе другой машины: хаб отнёс каталог к области памяти по тексту пути.
    // Путь, который воркер разрешает иначе (ссылка, `..`), мог бы лежать в другой области.
    if start.remote && !validated_matches_request(start, &validated) {
        return Ok(Err("workdir_not_canonical"));
    }
    let conversation = conversation_id.to_string();
    let stored = shared
        .store
        .call(move |store| Ok(open(store)?.ownership().max_generation(&conversation)))
        .await?;
    let known = shared
        .infos
        .lock()
        .expect("infos lock")
        .values()
        .filter(|info| info.conversation_id == conversation_id)
        .map(|info| info.generation)
        .max()
        .unwrap_or(0);
    if command.execution_generation <= stored.max(known) {
        return Ok(Err("generation_mismatch"));
    }
    Ok(Ok(validated))
}

/// Удаление файла секрета до названного поколения не привязано к исполнению:
/// команда гасится вместе с фактом, а подтверждение выдаётся только проверкой.
pub(super) async fn revoke_secret(
    shared: &Shared,
    command: &Command,
    request: &canterlot_proto::worker::v1::RevokeSecret,
) -> Result<(), ExecError> {
    let request_id = Uuid::parse_str(&request.request_id).ok();
    let conversation_id = Uuid::parse_str(&request.conversation_id).ok();
    // Без установленной конфигурации не трогаем файлы: молчаливый переход к
    // каталогу по умолчанию удалял бы не тот файл.
    let body = match (shared.secrets.get(), request_id, conversation_id) {
        (Some(config), Some(request_id), Some(conversation_id)) => {
            match crate::secret::revoke(
                config,
                conversation_id,
                request_id,
                request.up_to,
                request.max_expires_at_ms,
                &request.reason,
            ) {
                crate::secret::Removal::Removed => {
                    Body::SecretRemoved(crate::secret::removed_fact(
                        conversation_id,
                        request_id,
                        request.up_to,
                        &request.reason,
                    ))
                }
                crate::secret::Removal::Failed => {
                    Body::SecretRemoveFailed(crate::secret::remove_failed_fact(
                        conversation_id,
                        request_id,
                        request.up_to,
                        "io",
                    ))
                }
            }
        }
        // Некорректная команда или не установленная конфигурация: файл не тронут,
        // но команда не должна висеть. Хаб повторит отзыв.
        _ => Body::SecretRemoveFailed(crate::secret::remove_failed_fact(
            conversation_id.unwrap_or_default(),
            request_id.unwrap_or_default(),
            request.up_to,
            "invalid",
        )),
    };
    shared.cj(vec![body], terminal_self(command)).await
}

/// Записи тредов Codex удалённого разговора убираются вне исполнения: итог идёт фактом в CJ,
/// команда гасится вместе с ним. Повтор команды даёт тот же итог (нет файла — не ошибка).
pub(super) async fn forget_conversation(
    shared: &Shared,
    command: &Command,
    request: &canterlot_proto::worker::v1::ForgetConversation,
) -> Result<(), ExecError> {
    use crate::adapter::codex::{
        multiple_choice::RegistrationStore,
        seen::{Forgotten, SeenStore},
    };
    // Квитанции команд разговора убираются первыми: если это не удалось, записи тредов
    // остаются нетронутыми и повтор команды начнёт с того же места.
    let execution_ids = request.execution_ids.clone();
    let keep_command_id = command.command_id.clone();
    let receipts_removed = shared
        .store
        .call(move |slot| {
            let store = open(slot)?;
            Ok(store.forget_receipts(&execution_ids, &keep_command_id)?)
        })
        .await?;
    if receipts_removed > 0 {
        tracing::info!(
            kind = "conversation_receipts_forgotten",
            receipts_removed,
            "receipts of a forgotten conversation removed"
        );
    }
    let data_dir = shared.data_dir().await?.clone();
    let codex = shared
        .adapters
        .lock()
        .expect("adapter config lock")
        .codex
        .clone();
    let thread_ids = request.thread_ids.clone();
    let done = tokio::task::spawn_blocking(move || {
        let mut done = Forgotten::default();
        if let Some(store) = SeenStore::for_worker(codex.as_ref(), &data_dir) {
            let part = store.forget(&thread_ids);
            done.removed += part.removed;
            done.skipped += part.skipped;
            done.failed += part.failed;
        }
        if let Some(store) = RegistrationStore::for_worker(codex.as_ref(), &data_dir) {
            let part = store.forget(&thread_ids);
            done.removed += part.removed;
            done.skipped += part.skipped;
            done.failed += part.failed;
        }
        done
    })
    .await
    .map_err(|_| ExecError::Shutdown)?;
    let Forgotten {
        removed,
        skipped,
        failed,
    } = done;
    if failed > 0 {
        tracing::warn!(
            kind = "forget_conversation_failed",
            failed,
            "thread records not removed"
        );
    }
    shared
        .cj(
            vec![Body::ConversationForgotten(
                canterlot_proto::worker::v1::ConversationForgotten {
                    command_id: command.command_id.clone(),
                    dispatch_attempt: command.dispatch_attempt,
                    outcome: if failed > 0 { "failed" } else { "forgotten" }.into(),
                    removed,
                    skipped,
                },
            )],
            terminal_self(command),
        )
        .await
}

/// Источник для `StartCli`: канонический путь, который менеджер проверил и из которого
/// готовил копию. Без проверенного пути (команда пришла повторно после перезапуска актора)
/// остаётся записанный в команде: пусто лишь у неизолированного запуска.
pub(super) fn start_cli_source(start: &StartExecution, validated: Option<&Path>) -> String {
    match (&start.worktree, validated) {
        (None, _) => String::new(),
        (Some(_), Some(source)) => source.to_string_lossy().into_owned(),
        (Some(spec), None) => spec.source_workdir.clone(),
    }
}

/// Уборка рабочей копии не привязана к исполнению: итог идёт в CJ, команда гасится вместе с ним.
pub(super) async fn remove_worktree(
    shared: &Shared,
    command: &Command,
    request: &RemoveWorktree,
) -> Result<(), ExecError> {
    let data_dir = shared.data_dir().await?.clone();
    let roots = shared.config.allowed_workdir_roots.clone();
    let source = request.source_workdir.clone();
    let (root, source) = tokio::task::spawn_blocking(move || {
        (
            PathBuf::from(crate::machine::worktree_root(&data_dir)),
            under_roots(&roots, Path::new(&source)),
        )
    })
    .await
    .map_err(|_| ExecError::Shutdown)?;
    let done = match source {
        Some(source) => crate::worktree::remove(&root, &source, request).await,
        None => crate::worktree::Removed::failed("source_not_allowed"),
    };
    shared
        .cj(
            vec![Body::WorktreeRemoved(WorktreeRemoved {
                command_id: command.command_id.clone(),
                dispatch_attempt: command.dispatch_attempt,
                outcome: done.outcome.into(),
                detail: done.detail.into(),
                branch_kept: done.branch_kept,
            })],
            terminal_self(command),
        )
        .await
}

/// Отказ запуска виден в журнале воркера: `supervisor.log` удаляется вместе с каталогом
/// исполнения, а `start_failed` без причины владелец не разберёт.
fn log_start_failure(execution_id: Uuid, reason: &str) {
    tracing::warn!(
        execution_id = %execution_id,
        kind = "start_failed",
        reason,
        "execution start failed"
    );
}

pub(super) async fn reject(
    shared: &Shared,
    command: &Command,
    reason: &str,
) -> Result<(), ExecError> {
    let id = Uuid::parse_str(&command.execution_id).ok();
    let reason = if crate::go_execution::named_kind(command).is_some() {
        crate::store::normalize_named_rejection_reason(reason)
    } else if canterlot_proto::go_native_execution::is_native_command(command) {
        canterlot_proto::go_native_execution::normalize_native_rejection_reason(reason)
    } else {
        reason
    };
    let fact = Body::CommandRejected(CommandRejected {
        command_id: command.command_id.clone(),
        dispatch_attempt: command.dispatch_attempt,
        reason: reason.into(),
    });
    let (command_id, attempt) = (command.command_id.clone(), command.dispatch_attempt);
    let native_input = matches!(command.kind, Some(Kind::GoNativeInput(_)));
    let protect_delivery = reason == "attachment_unavailable"
        || crate::go_execution::named_kind(command).is_some()
        || canterlot_proto::go_native_execution::is_native_command(command);
    let seq = shared
        .store
        .call(move |store| {
            let store = open(store)?;
            if native_input && store.native_handoff_reserved(&command_id, attempt) {
                return Ok(None);
            }
            if protect_delivery
                && store.command_state(&command_id)?.is_some_and(|state| {
                    state.attempt != attempt || state.terminal || state.transmitted
                })
            {
                return Ok(None);
            }
            let seq = store.append_cj_fact(fact)?;
            store.mark_terminal(&command_id, attempt)?;
            Ok(Some(seq))
        })
        .await?;
    if let (Some(id), Some(seq)) = (id, seq)
        && matches!(
            command.kind,
            Some(Kind::StartExecution(_) | Kind::GoNativeStart(_))
        )
    {
        log_start_failure(id, reason);
        shared.with_info(id, |info| {
            info.state = "failed".into();
            info.outcome = "start_rejected".into();
            info.cj_terminal_seq = Some(seq);
            info.retired = seq <= shared.cj_acked.load(Ordering::Relaxed);
        });
    }
    Ok(())
}

/// Сопровождение этого исполнения не объявило нужную возможность IPC.
const CAPABILITY_MISSING: &str = "capability_missing";

pub(super) async fn reject_pending_native(
    shared: &Shared,
    command: &Command,
    dispatch: &super::NativeDispatch,
    reason: &str,
) -> Result<(), ExecError> {
    reject_native_before_write(shared, command, dispatch, reason, false, false)
        .await
        .map(|_| ())
}

async fn reject_native_before_write(
    shared: &Shared,
    command: &Command,
    dispatch: &super::NativeDispatch,
    reason: &str,
    proven_unwritten: bool,
    actor_start: bool,
) -> Result<bool, ExecError> {
    let command = command.clone();
    let dispatch = dispatch.clone();
    let reason = canterlot_proto::go_native_execution::normalize_native_rejection_reason(reason);
    let id = Uuid::parse_str(&command.execution_id).ok();
    let start = matches!(command.kind, Some(Kind::GoNativeStart(_)));
    let rejected = shared
        .store
        .call(move |slot| {
            let store = open(slot)?;
            let owns_start = actor_start && store.owns_reserved_native_start(&command);
            let unissued = owns_start && store.native_start_preparation_only(&command);
            if !dispatch.permits_receipt(store, &command)
                || !store.native_dispatch_allowed(&command, dispatch.admission)?
                || (!proven_unwritten
                    && !unissued
                    && !store.native_start_without_ownership(&command)
                    && store.native_handoff_reserved(&command.command_id, command.dispatch_attempt))
            {
                return Ok(None);
            }
            let seq = store.append_cj_fact(Body::CommandRejected(CommandRejected {
                command_id: command.command_id,
                dispatch_attempt: command.dispatch_attempt,
                reason: reason.into(),
            }))?;
            Ok(Some((seq, owns_start)))
        })
        .await?;
    if let (true, Some(id), Some((seq, owns_start))) = (start, id, rejected) {
        shared.with_info(id, |info| {
            info.state = "failed".into();
            info.outcome = "start_rejected".into();
            if !owns_start {
                info.cj_terminal_seq = Some(seq);
                info.retired = seq <= shared.cj_acked.load(Ordering::Relaxed);
            }
        });
    }
    Ok(rejected.is_some_and(|(_, owns_start)| owns_start))
}

pub(super) async fn reject_invalid(shared: &Shared, command: &Command) -> Result<(), ExecError> {
    reject(shared, command, "unsupported_command").await
}

async fn known_generation(shared: &Shared, id: Uuid) -> Result<Option<u64>, ExecError> {
    if let Some(info) = shared.infos.lock().expect("infos lock").get(&id) {
        return Ok(Some(info.generation));
    }
    Ok(shared
        .store
        .call(move |store| {
            Ok(open(store)?
                .ownership()
                .get(id)
                .map(|record| record.generation))
        })
        .await?)
}

fn compaction_status(command: &Command, state: CompactionState) -> Body {
    Body::CompactionStatus(CompactionStatus {
        command_id: command.command_id.clone(),
        dispatch_attempt: command.dispatch_attempt,
        state: state.into(),
    })
}

fn native_key(command: &Command) -> Result<(Uuid, u32), ExecError> {
    let id = Uuid::parse_str(&command.command_id).map_err(|_| ExecError::InvalidCommand)?;
    Ok((id, command.dispatch_attempt))
}

fn terminal_self(command: &Command) -> Vec<(String, u32)> {
    vec![(command.command_id.clone(), command.dispatch_attempt)]
}

/// Отложенный итог по свежему состоянию хранилища в той же записи: повторные вызовы
/// (освобождение, хвост актора, повторная выдача после рестарта) не плодят второй CJ,
/// а переданная или уже погашенная попытка не возвращается в очередь второй раз.
async fn defer_unhanded(shared: &Shared, command: &Command) -> Result<(), ExecError> {
    let (command_id, attempt) = (command.command_id.clone(), command.dispatch_attempt);
    let fact = Body::DispatchDeferred(InputDispatchDeferred {
        command_id: command_id.clone(),
        dispatch_attempt: attempt,
        reason: "generation_closed".into(),
    });
    shared
        .store
        .call(move |store| {
            let store = open(store)?;
            if let Some(state) = store.command_state(&command_id)?
                && (state.terminal || state.transmitted || state.attempt != attempt)
            {
                return Ok(());
            }
            if store.delivery_is_closed(&command_id, attempt)? {
                return Ok(store.mark_terminal(&command_id, attempt)?);
            }
            store.append_cj_fact(fact)?;
            Ok(store.mark_terminal(&command_id, attempt)?)
        })
        .await?;
    Ok(())
}

enum ControlResolution {
    Complete,
    PreventDelivery,
    Supervisor { await_outcome: bool },
}

#[derive(Default)]
struct InputHandoffObservation {
    ordinary: bool,
    exact: bool,
}

/// Результат отмены относится к конкретной попытке. После обрыва между CJ
/// и квитанциями достаточно погасить запрос отмены по уже записанному исходу.
async fn cancel_locally(
    shared: &Shared,
    command: &Command,
    target: &str,
    target_attempt: u32,
    cancel: bool,
    handed: InputHandoffObservation,
    has_supervisor: bool,
) -> Result<ControlResolution, ExecError> {
    let (cid, attempt) = (command.command_id.clone(), command.dispatch_attempt);
    let execution = command.execution_id.clone();
    let generation = command.execution_generation;
    let target = target.to_owned();
    let control = command.clone();
    Ok(shared
        .store
        .call(move |slot| {
            let store = open(slot)?;
            if store
                .command_state(&cid)?
                .is_some_and(|state| state.terminal || state.attempt != attempt)
            {
                return Ok(ControlResolution::Complete);
            }
            let state = store.command_state(&target)?;
            let native = store.native_input_receipt(&target);
            if native.as_ref().is_some_and(|receipt| {
                receipt.execution_id != execution
                    || receipt.generation != generation
                    || receipt.attempt != target_attempt
            }) || state
                .as_ref()
                .is_some_and(|state| state.attempt > target_attempt)
                || store
                    .inbox_command(&target, target_attempt)?
                    .is_some_and(|input| {
                        input.execution_id != execution || input.execution_generation != generation
                    })
            {
                store.mark_terminal(&cid, attempt)?;
                return Ok(ControlResolution::Complete);
            }
            if native.is_some()
                && store
                    .inbox_command(&cid, attempt)?
                    .is_some_and(|stored| stored != control)
            {
                return Ok(ControlResolution::Complete);
            }
            let reserved = native.as_ref().is_some_and(|receipt| receipt.handoff);
            let native_outcome = native
                .as_ref()
                .and_then(|receipt| receipt.control_outcome(cancel));
            let exact = native.is_some() && handed.exact;
            let ordinary = native.is_none() && handed.ordinary;
            if exact && !reserved {
                store.remember_native_input_handoff(&target)?;
            }
            let outcome = match native_outcome {
                Some(outcome) => Some(outcome),
                None => store.input_control_outcome(&target, target_attempt, cancel)?,
            };
            if let Some(prevents_delivery) = outcome {
                if prevents_delivery {
                    store.mark_terminal(&target, target_attempt)?;
                }
                store.mark_terminal(&cid, attempt)?;
                return Ok(if prevents_delivery {
                    ControlResolution::PreventDelivery
                } else {
                    ControlResolution::Complete
                });
            }
            // Отсутствие ввода в Attached не доказывает, что кадр не дошёл.
            let reserved = reserved || exact;
            if reserved || ordinary || state.as_ref().is_some_and(|state| state.transmitted) {
                let closed_native = reserved && state.is_some_and(|state| state.terminal);
                if has_supervisor && !closed_native {
                    return Ok(ControlResolution::Supervisor {
                        await_outcome: reserved,
                    });
                }
                // Без нового ответа по попытке нельзя утверждать, что ввод не дошёл.
                let fact = if cancel {
                    Body::CancelLost(InputCancelLost {
                        command_id: target,
                        dispatch_attempt: target_attempt,
                        reason: "too_late".into(),
                    })
                } else {
                    Body::WithdrawRefused(WithdrawRefused {
                        command_id: target,
                        dispatch_attempt: target_attempt,
                        reason: "too_late".into(),
                    })
                };
                store.append_cj_fact(fact)?;
                store.mark_terminal(&cid, attempt)?;
                return Ok(ControlResolution::Complete);
            }
            let fact = if cancel {
                Body::CancelWon(InputCancelWon {
                    command_id: target.clone(),
                    dispatch_attempt: target_attempt,
                })
            } else {
                Body::InputWithdrawn(InputWithdrawn {
                    command_id: target.clone(),
                    dispatch_attempt: target_attempt,
                })
            };
            store.append_cj_fact(fact)?;
            store.mark_terminal(&target, target_attempt)?;
            store.mark_terminal(&cid, attempt)?;
            Ok(ControlResolution::PreventDelivery)
        })
        .await?)
}

pub(super) fn settle_go_commands(
    store: &mut crate::store::WorkerStore,
    execution: Uuid,
    generation: u64,
    incomplete: bool,
    reason: &str,
) -> Result<(), crate::store::StoreError> {
    store.settle_native_owner_start(execution, generation)?;
    let execution = execution.to_string();
    let stored: Vec<_> = store
        .stored_commands()?
        .into_iter()
        .filter(|command| {
            command.execution_id == execution && command.execution_generation == generation
        })
        .collect();
    let operations: HashSet<_> = stored
        .iter()
        .filter(|command| lost::go_operation(command))
        .map(|command| (command.command_id.as_str(), command.dispatch_attempt))
        .collect();
    if operations.is_empty() {
        return Ok(());
    }
    let commands = stored
        .iter()
        .filter(|command| {
            let target = match &command.kind {
                Some(Kind::CancelInput(CancelInput {
                    target_command_id,
                    target_dispatch_attempt,
                }))
                | Some(Kind::WithdrawInput(WithdrawInput {
                    target_command_id,
                    target_dispatch_attempt,
                })) => (target_command_id.as_str(), *target_dispatch_attempt),
                _ => return lost::go_operation(command),
            };
            operations.contains(&target)
        })
        .cloned()
        .collect::<Vec<_>>();
    lost::settle_commands(store, &commands, incomplete, reason, "generation_closed")
}

/// Остановка остаётся ожидающей, пока её можно передать сопровождению.
async fn stop_has_owner(
    shared: &Shared,
    id: Option<Uuid>,
    generation: u64,
) -> Result<bool, ExecError> {
    let Some(id) = id else {
        return Ok(false);
    };
    Ok(shared
        .store
        .call(move |store| {
            Ok(open(store)?.ownership().get(id).is_some_and(|record| {
                record.phase == OwnershipPhase::Attached as i32
                    && if record.go_native_binding.is_some() {
                        // Наблюдатель ещё может вернуть то же сопровождение.
                        record.generation == generation
                    } else {
                        !is_reported(record) && !is_orphaned(record)
                    }
            }))
        })
        .await?)
}

async fn answer_native_start_without_actor(
    shared: &Shared,
    command: &Command,
) -> Result<(), ExecError> {
    let checked = command.clone();
    let foreign = shared
        .store
        .call(move |slot| {
            let store = open(slot)?;
            let Ok(id) = Uuid::parse_str(&checked.execution_id) else {
                return Ok(None);
            };
            let generation = checked.execution_generation;
            if store
                .inbox_command(&checked.command_id, checked.dispatch_attempt)?
                .as_ref()
                != Some(&checked)
            {
                return Ok(None);
            }
            if let Some(owner) = store.ownership().get(id) {
                if store.native_start_matches_owner(&checked, owner) {
                    if owner.phase == OwnershipPhase::Released as i32 {
                        store.settle_native_owner_start(id, generation)?;
                    }
                    return Ok(None);
                }
                if !store.native_handoff_reserved(&checked.command_id, checked.dispatch_attempt) {
                    return Ok(Some(if owner.generation != generation {
                        "generation_mismatch"
                    } else {
                        "unsupported_command"
                    }));
                }
            } else if store.native_start_cancelled(id, generation) {
                store.mark_terminal(&checked.command_id, checked.dispatch_attempt)?;
            }
            Ok(None)
        })
        .await?;
    if let Some(reason) = foreign {
        reject(shared, command, reason).await?;
    }
    Ok(())
}

pub(super) async fn answer_without_execution(
    shared: &Shared,
    command: &Command,
) -> Result<(), ExecError> {
    if matches!(command.kind, Some(Kind::GoNativeStart(_))) {
        return answer_native_start_without_actor(shared, command).await;
    }
    let id = Uuid::parse_str(&command.execution_id).ok();
    if let Some(id) = id
        && matches!(command.kind, Some(Kind::StopExecution(_)))
    {
        let stop = command.clone();
        let states = shared
            .store
            .call(move |slot| Ok(open(slot)?.stop_unowned_native_start(id, &stop)?))
            .await?;
        if let Some(states) = states {
            shared.remember_cj_states(states);
            return Ok(());
        }
    }
    let known = match id {
        Some(id) => known_generation(shared, id).await?,
        None => None,
    };
    let (cid, attempt) = (command.command_id.clone(), command.dispatch_attempt);
    if matches!(
        command.kind,
        Some(
            Kind::DeliverInput(_)
                | Kind::SteerInput(_)
                | Kind::GoInput(_)
                | Kind::GoSteer(_)
                | Kind::GoNativeInput(_)
                | Kind::GoNativeSteer(_)
                | Kind::GoNativeCompact(_)
                | Kind::CancelInput(_)
                | Kind::WithdrawInput(_)
        )
    ) {
        let owned = match id {
            Some(id) => {
                shared
                    .store
                    .call(move |store| {
                        Ok(open(store)?
                            .ownership()
                            .get(id)
                            .is_some_and(|record| record.phase != OwnershipPhase::Released as i32))
                    })
                    .await?
            }
            None => false,
        };
        if owned {
            return Ok(());
        }
    }
    if lost::go_operation(command)
        && let Some(id) = id
        && known == Some(command.execution_generation)
    {
        let generation = command.execution_generation;
        let settled = shared
            .store
            .call(move |slot| {
                let store = open(slot)?;
                if store
                    .ownership()
                    .get(id)
                    .is_some_and(|owner| owner.phase == OwnershipPhase::Released as i32)
                {
                    settle_go_commands(store, id, generation, true, "generation_closed")?;
                    return Ok(true);
                }
                Ok(false)
            })
            .await?;
        if settled {
            return Ok(());
        }
    }
    if let Some(target) = match &command.kind {
        Some(Kind::CancelInput(control)) => Some(&control.target_command_id),
        Some(Kind::WithdrawInput(control)) => Some(&control.target_command_id),
        _ => None,
    } && known.is_some()
    {
        let target = target.clone();
        let native = shared
            .store
            .call(move |slot| Ok(open(slot)?.native_input_receipt(&target).is_some()))
            .await?;
        if native {
            return answer_input_control_without_execution(shared, command).await;
        }
    }
    match &command.kind {
        Some(Kind::DeliverDecision(decision)) => {
            decision_rejected(
                shared,
                command,
                decision,
                if known.is_some_and(|generation| generation != command.execution_generation)
                    || decision.generation != command.execution_generation
                {
                    "stale_generation"
                } else {
                    "request_closed"
                },
            )
            .await
        }
        Some(Kind::DeliverInput(_)) | Some(Kind::SteerInput(_)) => {
            defer_unhanded(shared, command).await
        }
        Some(Kind::CancelInput(_) | Kind::WithdrawInput(_)) if known.is_none() => {
            answer_input_control_without_execution(shared, command).await
        }
        Some(Kind::Interrupt(_)) => {
            let state = match known {
                Some(generation) if generation != command.execution_generation => {
                    InterruptState::RejectedStale
                }
                _ => InterruptState::Superseded,
            };
            shared
                .cj(
                    vec![Body::InterruptStatus(InterruptStatus {
                        command_id: cid,
                        dispatch_attempt: attempt,
                        state: state as i32,
                    })],
                    terminal_self(command),
                )
                .await
        }
        Some(Kind::CompactSession(_)) => {
            let state = match known {
                Some(generation) if generation != command.execution_generation => {
                    CompactionState::RejectedStale
                }
                _ => CompactionState::Superseded,
            };
            shared
                .cj(
                    vec![compaction_status(command, state)],
                    terminal_self(command),
                )
                .await
        }
        // Актор успел смениться наблюдателем между выбором адресата и отправкой.
        Some(Kind::ResolveOwnerLost(_)) => {
            let watcher =
                id.and_then(|id| shared.actors.lock().expect("actors lock").get(&id).cloned());
            if let Some(sender) = watcher {
                let _ = sender.send(Msg::Command(command.clone()));
                return Ok(());
            }
            shared.cj(vec![], terminal_self(command)).await
        }
        // Сопровождение живо, а актора нет: остановку ему никто не передал. Погасить её
        // значило бы потерять: команда остаётся в хранилище и доигрывается новым актором.
        Some(Kind::StopExecution(_))
            if stop_has_owner(shared, id, command.execution_generation).await? =>
        {
            Ok(())
        }
        Some(Kind::StopExecution(_)) if known.is_none() => {
            shared
                .cj(
                    vec![Body::ExecutionState(ExecutionState {
                        execution_id: command.execution_id.clone(),
                        generation: command.execution_generation,
                        state: "stopped".into(),
                        outcome: "start_cancelled".into(),
                        native_conversation_id: String::new(),
                        fresh_fork: false,
                        canonical_workdir: String::new(),
                        canonical_source: String::new(),
                        interrupted_git: None,
                    })],
                    terminal_self(command),
                )
                .await
        }
        Some(Kind::GoalCommand(_)) => {
            let reason = match known {
                Some(generation) if generation != command.execution_generation => {
                    "stale_generation"
                }
                _ => "execution_closed",
            };
            goal_rejected(shared, command, reason).await
        }
        // Защищённые и именованные команды пока не поддерживаются: прямой ответ
        // без исполнения, а не молчаливое погашение общим путём ниже.
        Some(
            Kind::GuardedStart(_)
            | Kind::GuardedInput(_)
            | Kind::GoStart(_)
            | Kind::GoInput(_)
            | Kind::GoSteer(_)
            | Kind::GoNativeStart(_)
            | Kind::GoNativeInput(_)
            | Kind::GoNativeSteer(_)
            | Kind::GoNativeCompact(_),
        ) => reject_invalid(shared, command).await,
        _ => shared.cj(vec![], terminal_self(command)).await,
    }
}

async fn answer_input_control_without_execution(
    shared: &Shared,
    command: &Command,
) -> Result<(), ExecError> {
    let (target, attempt, cancel) = match &command.kind {
        Some(Kind::CancelInput(control)) => (
            &control.target_command_id,
            control.target_dispatch_attempt,
            true,
        ),
        Some(Kind::WithdrawInput(control)) => (
            &control.target_command_id,
            control.target_dispatch_attempt,
            false,
        ),
        _ => unreachable!("expected input control command"),
    };
    cancel_locally(
        shared,
        command,
        target,
        attempt,
        cancel,
        InputHandoffObservation::default(),
        false,
    )
    .await?;
    Ok(())
}

/// Команда цели, не дошедшая до адаптера, закрывается у хаба отказом: иначе она
/// пропала бы молча, а цель осталась бы прежней.
async fn goal_rejected(shared: &Shared, command: &Command, reason: &str) -> Result<(), ExecError> {
    shared
        .cj(
            vec![Body::CommandRejected(CommandRejected {
                command_id: command.command_id.clone(),
                dispatch_attempt: command.dispatch_attempt,
                reason: reason.into(),
            })],
            terminal_self(command),
        )
        .await
}

async fn decision_rejected(
    shared: &Shared,
    command: &Command,
    decision: &canterlot_proto::worker::v1::DeliverDecision,
    reason: &str,
) -> Result<(), ExecError> {
    shared
        .cj(
            vec![Body::DecisionNotApplied(DecisionNotApplied {
                request_id: decision.request_id.clone(),
                decision_id: decision.decision_id.clone(),
                reason: reason.into(),
            })],
            terminal_self(command),
        )
        .await
}

/// Добавляет к базовой спеке таблицы включённых адаптеров и серверы MCP для делегата.
/// Именно эта функция наполняет spec.toml в воркере; проверка формы вызывает её же.
pub(crate) fn insert_spec_tables(
    spec: &mut toml::Value,
    adapters: &AdapterConfig,
    delegate_mcp_servers: &[String],
) -> Result<(), ExecError> {
    let table = spec.as_table_mut().ok_or(ExecError::Verify("spec"))?;
    if let Some(cfg) = &adapters.claude_code {
        let cfg = toml::Value::try_from(cfg).map_err(|_| ExecError::Verify("claude_code"))?;
        table.insert("claude_code".into(), cfg);
    }
    if let Some(cfg) = &adapters.codex {
        let cfg = toml::Value::try_from(cfg).map_err(|_| ExecError::Verify("codex"))?;
        table.insert("codex".into(), cfg);
    }
    if let Some(cfg) = &adapters.opencode {
        let cfg = toml::Value::try_from(cfg).map_err(|_| ExecError::Verify("opencode"))?;
        table.insert("opencode".into(), cfg);
    }
    if let Some(cfg) = &adapters.pi {
        let cfg = toml::Value::try_from(cfg).map_err(|_| ExecError::Verify("pi"))?;
        table.insert("pi".into(), cfg);
    }
    if !delegate_mcp_servers.is_empty() {
        table.insert(
            "delegate_mcp_servers".into(),
            toml::Value::try_from(delegate_mcp_servers).map_err(|_| ExecError::Verify("spec"))?,
        );
    }
    Ok(())
}

pub(super) struct Actor {
    shared: Arc<Shared>,
    id: Uuid,
    generation: u64,
    rx: mpsc::UnboundedReceiver<Msg>,
    pending: VecDeque<Msg>,
    waiting: VecDeque<Command>,
    link: Option<Link>,
    /// Возможности IPC сопровождения: из последнего `Attached`, у 1.0.0 и старше — по выпуску.
    ipc_caps: HashSet<String>,
    exec_dir: Option<PathBuf>,
    ipc_socket: Option<PathBuf>,
    supervisor: Option<(u32, u64)>,
    journal_id: Option<Uuid>,
    /// Команда старта: по ней же пишется отказ `fork_failed`, если форк не создался.
    start_command: Option<Command>,
    start: Option<StartExecution>,
    start_cli_sent: bool,
    /// Канонический репозиторий-источник, прошедший проверку при запуске: из него собрана
    /// копия, и его же supervisor сообщает хабу, без второго разбора исходной записи.
    validated_source: Option<PathBuf>,
    cli_started: bool,
    handed: HashSet<(Uuid, u32)>,
    cancelled_local: HashSet<(Uuid, u32)>,
    fetching: HashMap<(Uuid, u32), FetchTask>,
    attachments: Option<Arc<AttachmentStore>>,
    uploads: HashMap<Uuid, MediaTask>,
    outbox: VecDeque<SjRelay>,
    last_seq: u64,
    acked_seq: u64,
    closed_seq: Option<u64>,
    /// Настоящий `JournalClosed` из SJ получен актором; запасной `closed_seq` из `Exited`
    /// без него не доказывает, что все факты предшествующих записей учтены.
    journal_closed: bool,
    finished: bool,
    orphaned: bool,
    released: bool,
    hub_rx: watch::Receiver<Option<Arc<std::collections::HashMap<Uuid, u64>>>>,
    shutdown: watch::Receiver<bool>,
    reconnect_at: Option<Instant>,
    pending_catalogs: HashMap<String, PendingCatalogRequest>,
    native_probe: Option<native_probe::ProbeAttachment>,
    /// Номер текущей живой привязки: запрос с другим номером не уходит в IPC.
    attachment_epoch: u64,
    /// Именованная привязка Go этого исполнения; у прежних исполнений нет.
    go_binding: Option<GoExecutionBinding>,
    native_binding: Option<canterlot_proto::worker::v1::GoNativeExecutionBinding>,
    native_frames: HashMap<(Uuid, u32), (down::Msg, Option<u64>)>,
    native_fetch_dispatch: HashMap<(Uuid, u32), super::NativeDispatch>,
    native_received: HashSet<(Uuid, u32)>,
    native_unwritten: HashSet<(Uuid, u32)>,
    registration: Option<mpsc::WeakUnboundedSender<Msg>>,
    retry_unprepared_native: bool,
    native_start_aborted: bool,
    native_stops_sent: HashSet<(Uuid, u32)>,
}

impl Actor {
    pub(super) fn new(
        shared: Arc<Shared>,
        id: Uuid,
        generation: u64,
        rx: mpsc::UnboundedReceiver<Msg>,
    ) -> Actor {
        let hub_rx = shared.hub.subscribe();
        let shutdown = shared.shutdown.clone();
        let attachment_epoch = shared
            .infos
            .lock()
            .expect("infos lock")
            .get(&id)
            .map_or(0, |info| info.attachment_epoch);
        Actor {
            shared,
            id,
            generation,
            rx,
            pending: VecDeque::new(),
            waiting: VecDeque::new(),
            link: None,
            ipc_caps: HashSet::new(),
            exec_dir: None,
            ipc_socket: None,
            supervisor: None,
            journal_id: None,
            start_command: None,
            start: None,
            start_cli_sent: false,
            validated_source: None,
            cli_started: false,
            handed: HashSet::new(),
            cancelled_local: HashSet::new(),
            fetching: HashMap::new(),
            attachments: None,
            uploads: HashMap::new(),
            outbox: VecDeque::new(),
            last_seq: 0,
            acked_seq: 0,
            closed_seq: None,
            journal_closed: false,
            finished: false,
            orphaned: false,
            released: false,
            hub_rx,
            shutdown,
            reconnect_at: None,
            pending_catalogs: HashMap::new(),
            native_probe: None,
            attachment_epoch,
            go_binding: None,
            native_binding: None,
            native_frames: HashMap::new(),
            native_fetch_dispatch: HashMap::new(),
            native_received: HashSet::new(),
            native_unwritten: HashSet::new(),
            registration: None,
            retry_unprepared_native: false,
            native_start_aborted: false,
            native_stops_sent: HashSet::new(),
        }
    }

    pub(super) async fn run(mut self, start: Start) {
        let result = self.run_inner(start).await;
        for (_, mut fetch) in self.fetching.drain() {
            fetch.shutdown.cancel();
            let _ = (&mut fetch.task).await;
        }
        if let Err(error) = &result {
            tracing::warn!(execution_id = %self.id, error_kind = ?std::mem::discriminant(error), "execution actor stopped");
        }
        if self.retry_unprepared_native {
            if let Err(error) = self.retry_unprepared_start().await {
                tracing::warn!(execution_id = %self.id, error = %error, "could not retry unprepared native start");
            }
            return;
        }
        let id = self.id;
        if result.is_err()
            && !self.orphaned
            && !self.released
            && !*self.shutdown.borrow()
            && self.restart().await
        {
            // Новый актор уже занял место в `actors`.
            return;
        }
        if result.is_err()
            && !self.orphaned
            && !self.released
            && !*self.shutdown.borrow()
            && matches!(
                self.shared
                    .store
                    .call(move |slot| {
                        Ok(open(slot)?
                            .ownership()
                            .get(id)
                            .is_some_and(|owner| owner.phase == OwnershipPhase::Attached as i32))
                    })
                    .await,
                Ok(true)
            )
            && let Err(error) = self.finish_orphan().await
        {
            tracing::warn!(execution_id = %id, reason = %error, "could not report lost execution after actor failure");
        }
        // Наблюдатель занимает место актора в `actors` без промежутка: команда, пришедшая
        // между ними, иначе получила бы итог без исполнителя, и решение владельца терялось.
        let mut watched = false;
        if self.orphaned && !*self.shutdown.borrow() {
            let record = self
                .shared
                .store
                .call(move |store| Ok(open(store)?.ownership().get(id).cloned()))
                .await;
            if let Ok(Some(record)) = record {
                watched = lost::watch(&self.shared, record, None);
            }
        }
        if !watched {
            self.shared.actors.lock().expect("actors lock").remove(&id);
        }
        if self.orphaned || self.released {
            self.retire_commands().await;
        }
    }

    async fn retry_unprepared_start(&mut self) -> Result<(), ExecError> {
        let _route = self.shared.route_lock.lock().await;
        self.rx.close();
        // Закрытый приёмник принадлежит старому актору. Если регистрация
        // уже сменилась, сохраняем и нового актора, и его снимок.
        {
            let mut actors = self.shared.actors.lock().expect("actors lock");
            if actors.get(&self.id).is_none_or(|sender| {
                self.registration
                    .as_ref()
                    .and_then(mpsc::WeakUnboundedSender::upgrade)
                    .is_some_and(|registration| sender.same_channel(&registration))
            }) {
                actors.remove(&self.id);
                let mut infos = self.shared.infos.lock().expect("infos lock");
                if infos.get(&self.id).is_some_and(|info| {
                    info.generation == self.generation && info.state == "starting" && !info.attached
                }) {
                    infos.remove(&self.id);
                }
            }
        }
        if *self.shutdown.borrow() {
            return Ok(());
        }
        // Пока старый актор выходил, маршрут мог уже записать новую выдачу
        // или Stop и поставить их в его очередь. Источник истины — inbox.
        let execution = self.id.to_string();
        let commands = self
            .shared
            .store
            .call(move |slot| {
                Ok(open(slot)?
                    .stored_commands()?
                    .into_iter()
                    .filter(|command| command.execution_id == execution)
                    .collect::<Vec<_>>())
            })
            .await?;
        for stop in commands
            .iter()
            .filter(|command| matches!(command.kind, Some(Kind::StopExecution(_))))
        {
            let actor = self
                .shared
                .actors
                .lock()
                .expect("actors lock")
                .get(&self.id)
                .cloned();
            if actor.is_none_or(|sender| sender.send(Msg::Command(stop.clone())).is_err()) {
                answer_without_execution(&self.shared, stop).await?;
            }
        }
        for command in commands {
            if canterlot_proto::go_native_execution::is_native_command(&command)
                && let Some(Msg::NativeCommand(command, dispatch)) =
                    self.shared.execution_replay_message(command)
            {
                self.shared.route_native(command, dispatch).await?;
            }
        }
        Ok(())
    }

    async fn retire_commands(&mut self) {
        self.rx.close();
        let mut rest: VecDeque<Msg> = self.waiting.drain(..).map(Msg::Command).collect();
        rest.append(&mut self.pending);
        while let Ok(message) = self.rx.try_recv() {
            rest.push_back(message);
        }
        for message in rest {
            let watcher = self
                .shared
                .actors
                .lock()
                .expect("actors lock")
                .get(&self.id)
                .cloned();
            let message = if let Some(sender) = watcher {
                match sender.send(message) {
                    Ok(()) => continue,
                    Err(error) => error.0,
                }
            } else {
                message
            };
            let command = match message {
                Msg::Command(command) => command,
                Msg::NativeCommand(command, dispatch) => {
                    if !self
                        .shared
                        .native_receipt_current(&command, &dispatch)
                        .await
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    command
                }
                _ => continue,
            };
            let _ = answer_without_execution(&self.shared, &command).await;
        }
    }

    /// Актор упал на ошибке, которая не касается сопровождения (отказ ввода-вывода вне
    /// журналов), а сопровождение и CLI живы. Без актора `SJ` не уходит хабу и команды не
    /// доходят до сопровождения, поэтому актор поднимается заново на том же сопровождении,
    /// как при рестарте воркера, и получает непогашенные команды исполнения. Число
    /// перезапусков ограничено: ошибка, которая повторяется на каждой команде, не должна
    /// крутить цикл. `false` — перезапуска не было.
    async fn restart(&mut self) -> bool {
        let id = self.id;
        {
            let mut restarts = self.shared.actor_restarts.lock().expect("restarts lock");
            let count = restarts.entry(id).or_default();
            if *count >= MAX_ACTOR_RESTARTS {
                tracing::error!(execution_id = %id, kind = "actor_restart_limit", "execution actor is not restarted again");
                return false;
            }
            *count += 1;
        }
        let record = self
            .shared
            .store
            .call(move |store| Ok(open(store)?.ownership().get(id).cloned()))
            .await;
        let Ok(Some(record)) = record else {
            return false;
        };
        let Ok(linked) = verify(&self.shared, &record).await else {
            return false;
        };
        tracing::warn!(execution_id = %id, kind = "actor_restarted", "execution actor is restarted on the same supervisor");
        spawn_actor(
            &self.shared,
            id,
            Start::Reattach(Box::new((linked, record))),
        );
        // Команды читаются после смены актора: всё, что пришло раньше, уже в хранилище, а
        // повтор той же команды актор и сопровождение различают, как при рестарте воркера.
        // Отказ чтения не равен пустому списку: сохранённая остановка иначе не дошла бы до
        // CLI до следующего рестарта службы. Чтение повторяется, пока хранилище не ответит
        // или служба не остановится.
        let mut delay = Duration::from_millis(250);
        let mut shutdown = self.shutdown.clone();
        let commands = loop {
            match self.read_replay().await {
                Ok(commands) => break commands,
                Err(error) => {
                    tracing::warn!(execution_id = %id, kind = "actor_replay_failed", reason = %error, "stored commands are read again");
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        _ = shutdown.wait_for(|stopping| *stopping) => return true,
                    }
                    delay = (delay * 2).min(Duration::from_secs(30));
                }
            }
        };
        let sender = self
            .shared
            .actors
            .lock()
            .expect("actors lock")
            .get(&id)
            .cloned();
        if let Some(sender) = sender {
            let execution = id.to_string();
            for command in commands {
                if command.execution_id == execution
                    && let Some(message) = self.shared.execution_replay_message(command)
                {
                    let _ = sender.send(message);
                }
            }
        }
        true
    }

    async fn read_replay(&self) -> Result<Vec<Command>, ExecError> {
        #[cfg(feature = "fault-injection")]
        {
            let mut left = self
                .shared
                .fail_replay_reads
                .lock()
                .expect("replay fault lock");
            if *left > 0 {
                *left -= 1;
                return Err(io::Error::other("injected replay read failure").into());
            }
        }
        Ok(self
            .shared
            .store
            .call(|store| Ok(open(store)?.stored_commands()?))
            .await?)
    }

    async fn run_inner(&mut self, start: Start) -> Result<(), ExecError> {
        match start {
            Start::Spawn(request) => {
                let command = request.command.clone();
                match self.spawn_sequence(*request).await {
                    Ok(true) => {}
                    Ok(false) => return Ok(()),
                    Err(error) if self.supervisor.is_none() => {
                        tracing::debug!(execution_id = %self.id, error = %error, "supervisor start failed");
                        self.spawn_failed(&command, true, "supervisor_start_failed")
                            .await?;
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                }
            }
            Start::Reattach(adopt) => {
                let (linked, record) = *adopt;
                self.exec_dir = Some(PathBuf::from(&record.exec_dir));
                self.ipc_socket = Some(PathBuf::from(&record.ipc_socket));
                self.supervisor = Some((record.supervisor_pid, record.supervisor_start_ticks));
                self.cli_started = record.cli_pid != 0;
                self.start_cli_sent = self.cli_started;
                self.go_binding = record.go_binding.clone();
                self.native_binding = record.go_native_binding.clone();
                if self.native_binding.is_some() {
                    self.native_start_aborted = self
                        .shared
                        .store
                        .call(move |slot| Ok(open(slot)?.native_start_abort_pending(&record)))
                        .await?;
                }
                self.relink(linked);
                self.stop_aborted_native_start().await;
            }
        }
        self.apply_hub().await?;
        self.main_loop().await
    }

    fn relink(&mut self, linked: spawn::Linked) {
        self.relink_negotiated(linked, None);
    }

    fn relink_negotiated(&mut self, linked: spawn::Linked, attach: Option<bool>) {
        // Ответы прежнего соединения этому не принадлежат: ожидания снимаются
        // до замены набора возможностей, а не наследуют его.
        self.fail_pending_catalogs();
        self.native_probe = None;
        #[allow(unused_mut)]
        let mut attached = linked.attached;
        #[cfg(feature = "fault-injection")]
        if *self.shared.strip_caps.lock().expect("caps fault lock") {
            attached.ipc_capabilities.clear();
        }
        self.ipc_caps = if attached.ipc_capabilities.is_empty() {
            // Сборка без списка: возможности по выпуску, из которого запущено сопровождение.
            let mut caps = super::ipc_caps::supervisor_exe(attached.pid, attached.start_ticks)
                .map(|exe| super::ipc_caps::of_release_exe(&exe))
                .unwrap_or_default();
            // Каталог навыков не выводится ни из выпуска, ни из пути: его доказывает
            // только явный список `Attached` живого сопровождения.
            caps.remove(IPC_CAP_SESSION_CATALOG_CODEX_V1);
            caps.remove(IPC_CAP_SESSION_CATALOG_PI_V1);
            caps.remove(IPC_CAP_SESSION_CATALOG_OPENCODE_V1);
            caps.remove(IPC_CAP_GO_NATIVE_EXECUTION_V1);
            tracing::info!(
                execution_id = %self.id,
                kind = "supervisor_ipc_legacy",
                capabilities = caps.len(),
                "supervisor does not advertise ipc capabilities"
            );
            caps
        } else {
            attached.ipc_capabilities.iter().cloned().collect()
        };
        self.journal_id = Uuid::parse_str(&attached.sj_journal_id).ok();
        self.last_seq = attached.last_sj_seq;
        self.acked_seq = attached.acked_sj_seq;
        self.native_stops_sent.clear();
        self.native_received.clear();
        for input in &attached.received {
            if let Ok(id) = Uuid::parse_str(&input.command_id) {
                let key = (id, input.dispatch_attempt);
                if self.native_binding.is_none()
                    && matches!(input.state.as_str(), "cancelled" | "withdrawn")
                {
                    self.handed.remove(&key);
                    self.cancelled_local.insert(key);
                } else {
                    self.handed.insert(key);
                    if self.native_binding.is_some() {
                        // Нативный снимок подтверждает вручение. Исход отмены или
                        // отзыва подтверждает типизированная запись SJ.
                        self.native_received.insert(key);
                    }
                }
            }
        }
        let probes = (self.native_binding.is_some()
            && native_probe::attached_capable(&attached.ipc_capabilities))
        .then(|| native_probe::reply_gate(attach, &attached.ipc_capabilities));
        self.link = Some(Link {
            write: linked.write,
            up_rx: start_reader(linked.read, probes.clone()),
        });
        self.reconnect_at = None;
        let (journal, last, acked, cli) = (
            self.journal_id,
            self.last_seq,
            self.acked_seq,
            self.cli_started,
        );
        self.shared.with_info(self.id, |info| {
            info.attached = true;
            info.sj_journal_id = journal;
            info.last_seq = last;
            info.acked_seq = acked;
            if cli && info.state == "starting" {
                info.state = "running".into();
            }
        });
        // Номер растёт только после того, как новое соединение и его
        // возможности уже на месте: снимок до этого не пройдёт проверку.
        self.bump_attachment_epoch();
        if let Some(probes) = probes {
            self.native_probe = native_probe::ProbeAttachment::attach(self, probes);
        }
    }

    async fn spawn_sequence(&mut self, request: SpawnRequest) -> Result<bool, ExecError> {
        let SpawnRequest {
            command,
            start,
            workdir,
            source,
            conversation_id,
            named,
            native,
        } = request;
        self.go_binding = named.clone();
        self.native_binding = native.as_ref().map(|native| native.binding.clone());
        self.start_command = Some(command.clone());
        self.start = Some(start.clone());
        self.validated_source = source.clone();
        #[cfg(feature = "fault-injection")]
        {
            let delay = *self.shared.spawn_delay.lock().expect("delay lock");
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }
        self.drain_mailbox();
        if *self.shutdown.borrow() {
            return Ok(false);
        }
        if self.stop_pending() {
            self.cancel_start().await?;
            return Ok(false);
        }
        #[cfg(test)]
        if native.is_some() {
            let barrier = self.shared.native_receipt_barrier.lock().unwrap().take();
            if let Some((reached, resume)) = barrier {
                let _ = reached.send(());
                let _ = resume.await;
            }
        }
        if let Some(native) = &native
            && !self
                .shared
                .native_receipt_current(&command, &native.dispatch)
                .await?
        {
            self.retry_unprepared_native = true;
            return Ok(false);
        }
        let data_dir = self.shared.data_dir().await?.clone();
        if let Err(rejection) = super::storage_preflight(&data_dir) {
            return self
                .preparation_failed(&command, native.as_ref(), rejection.reason())
                .await;
        }
        // Продолжать можно только записанную беседу этого рабочего каталога: хаб
        // присылает идентификатор, а не путь, и файл ищется в каталоге проекта CLI.
        // Боковой чат при пропавшей записи не падает, а форкается заново от родителя:
        // решение принимает адаптер, сюда отказ не возвращается.
        if start.harness == "claude_code"
            && !start.native_conversation_id.is_empty()
            && start.fork_from_native.is_empty()
        {
            let home = std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"));
            let config_dir = crate::config::claude_config_dir(
                &home,
                std::env::var_os("CLAUDE_CONFIG_DIR").as_deref(),
            );
            if crate::machine::claude_history::transcript(
                &workdir.to_string_lossy(),
                &config_dir,
                &start.native_conversation_id,
            )
            .is_none()
            {
                return self
                    .spawn_failed(&command, false, "resume_transcript_missing")
                    .await;
            }
        }
        if let (Some(spec), Some(source)) = (&start.worktree, &source) {
            // Подготовка идёт в акторе: медленная распаковка не задерживает остальные команды.
            if let Err(reason) = crate::worktree::prepare(&workdir, source, spec).await {
                return self.spawn_failed(&command, false, reason).await;
            }
            self.drain_mailbox();
            if *self.shutdown.borrow() {
                return Ok(false);
            }
            if self.stop_pending() {
                self.cancel_start().await?;
                return Ok(false);
            }
        }
        let id = self.id;
        let agent_nice = self.shared.config.agent_nice;
        let timers = self.shared.config.supervisor.clone();
        let generation = self.generation;
        let runtime_dir = self.shared.runtime_dir.clone();
        let adapters = self
            .shared
            .adapters
            .lock()
            .expect("adapter config lock")
            .clone();
        let delegate_mcp_servers = start
            .delegate_mcp
            .as_ref()
            .map(|delegation| delegation.names.clone())
            .unwrap_or_else(|| self.shared.config.delegate_mcp_servers.clone());
        let usage_only_go_sources = self.shared.usage_only_sources();
        let native_spec = native.as_ref().map(|native| native.spec.clone());
        let prepared = tokio::task::spawn_blocking(move || {
            let params = SupervisorSpecParams {
                execution_id: id,
                generation,
                conversation_id,
                agent_nice,
                timers: &timers,
                data_dir: &data_dir,
                runtime_dir: runtime_dir.as_deref(),
                claude_code: adapters.claude_code,
                codex: adapters.codex,
                opencode: adapters.opencode,
                pi: adapters.pi,
                delegate_mcp_servers: &delegate_mcp_servers,
                usage_only_go_sources: usage_only_go_sources.as_ref(),
            };
            let spec = match native_spec {
                Some(native) => super::supervisor_spec_toml_with_native_go(&params, &native)?,
                None => supervisor_spec_toml(&params)?,
            };
            let prepared = spawn::prepare(&data_dir, id, runtime_dir.as_deref(), &spec)?;
            fs::File::open(prepared.dir.join("spec.toml"))?.sync_all()?;
            Ok::<_, ExecError>(prepared)
        })
        .await
        .map_err(|_| ExecError::Shutdown)?;
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                let reason = if matches!(
                    error,
                    ExecError::Ipc(crate::supervisor::ipc::IpcError::PathTooLong)
                ) {
                    "ipc_path_too_long"
                } else {
                    "supervisor_start_failed"
                };
                return self
                    .preparation_failed(&command, native.as_ref(), reason)
                    .await;
            }
        };
        #[cfg(test)]
        if native.is_some() {
            let barrier = self
                .shared
                .native_preparation_barrier
                .lock()
                .unwrap()
                .take();
            if let Some((reached, resume)) = barrier {
                let _ = reached.send(());
                let _ = resume.await;
            }
        }
        let dir = prepared.dir.clone();
        self.exec_dir = Some(dir.clone());
        self.ipc_socket = Some(prepared.socket.clone());
        let boot_id = self.shared.boot_id().await?.clone();
        // Последняя точка, где остановка воркера ещё отменяет запуск без следа: команда
        // старта остаётся в хранилище и доиграется после рестарта. После записи
        // принадлежности запуск идёт до конца, иначе на диске осталась бы запись `Spawning`
        // без процесса.
        if *self.shutdown.borrow() {
            return Ok(false);
        }
        let record = Ownership {
            execution_id: id.to_string(),
            generation,
            conversation_id: conversation_id.to_string(),
            boot_id,
            exec_dir: dir.to_string_lossy().into_owned(),
            ipc_socket: prepared.socket.to_string_lossy().into_owned(),
            secret_sha256: sha256(&prepared.secret),
            ipc_protocol_version: IPC_PROTOCOL_VERSION,
            phase: OwnershipPhase::Spawning as i32,
            native_conversation_id: start.native_conversation_id.clone(),
            go_binding: named.clone(),
            go_native_binding: self.native_binding.clone(),
            ..Default::default()
        };
        let issuance_guard = self.shared.issuance.clone().read_owned().await;
        let native_dispatch = native.as_ref().map(|native| native.dispatch.clone());
        let checked_start = command.clone();
        let (owned, matching_stops) = self
            .shared
            .store
            .call(move |slot| {
                let store = open(slot)?;
                if let Some(dispatch) = native_dispatch {
                    let stops = store.pending_start_stops(&checked_start)?;
                    if !stops.is_empty() {
                        return Ok((false, stops));
                    }
                    if !dispatch.permits_receipt(store, &checked_start)
                        || !store
                            .reserve_native_start_preparation(&checked_start, dispatch.admission)?
                    {
                        return Ok((false, Vec::new()));
                    }
                    store.append_native_ownership_authorized(record, dispatch.admission)?;
                } else {
                    store.ownership_mut()?.append(record)?;
                }
                Ok((true, Vec::new()))
            })
            .await?;
        if !matching_stops.is_empty() {
            self.pending
                .extend(matching_stops.into_iter().map(Msg::Command));
            self.cancel_start().await?;
            return Ok(false);
        }
        if !owned {
            self.retry_unprepared_native = true;
            return Ok(false);
        }
        // Сопровождение идёт из того же бинарника, что воркер; детям для аренды отдаётся
        // путь, который переживёт выкатку (`current/bin`, если воркер запущен по нему).
        let (exe, worker_bin) = match &self.shared.config.supervisor_exe {
            Some(exe) => (exe.clone(), exe.clone()),
            None => {
                let exe = std::env::current_exe()?;
                let bin = crate::containment::worker_bin(std::env::args_os().next(), &exe);
                (exe, bin)
            }
        };
        self.drain_mailbox();
        if self.stop_pending() {
            self.cancel_start().await?;
            return Ok(false);
        }
        let lease_socket = self.shared.data_dir().await.ok().map(|data_dir| {
            crate::lease::socket_path(self.shared.runtime_dir.as_deref(), data_dir)
        });
        let mut child = match spawn::spawn_supervisor(
            &exe,
            &dir,
            self.shared.config.build_jobs,
            lease_socket.as_deref(),
            &worker_bin,
            self.shared.go_execution.load(Ordering::SeqCst),
            native.is_some() && self.shared.go_native_execution.load(Ordering::SeqCst),
        ) {
            Ok(child) => child,
            Err(_) => {
                return self
                    .spawn_failed(&command, true, "supervisor_start_failed")
                    .await;
            }
        };
        drop(issuance_guard);
        let pid = child.id().ok_or(ExecError::Verify("child_pid"))?;
        // Личность процесса ложится в запись до подключения: сбой IPC при рестарте
        // не выдаст живое сопровождение за пропавшее. Загрузку запись уже несёт.
        let ticks = procfs::stat(pid).map_or(0, |stat| stat.start_ticks);
        ownership_update(&self.shared, id, move |record| {
            record.supervisor_pid = pid;
            record.supervisor_start_ticks = ticks;
        })
        .await?;
        let (linked, attach) = match spawn::connect_attach_negotiated(
            &prepared.socket,
            &prepared.secret,
            id,
            generation,
            Some(pid),
            Some(self.shared.config.spawn_timeout),
            self.shared.input_reconciliation_gates(native.is_some()),
        )
        .await
        {
            Ok(linked) => linked,
            Err(_) => {
                child.kill().await?;
                return self
                    .spawn_failed(&command, true, "supervisor_start_failed")
                    .await;
            }
        };
        let required_go_cap = if native.is_some() {
            Some(IPC_CAP_GO_NATIVE_EXECUTION_V1)
        } else if named.is_some() {
            Some(IPC_CAP_GO_EXECUTION_V1)
        } else {
            None
        };
        if let Some(required) = required_go_cap
            && !linked
                .attached
                .ipc_capabilities
                .iter()
                .any(|cap| cap == required)
        {
            child.kill().await?;
            return self.spawn_failed(&command, true, CAPABILITY_MISSING).await;
        }
        let (supervisor_pid, ticks, journal) = (
            linked.attached.pid,
            linked.attached.start_ticks,
            linked.attached.sj_journal_id.clone(),
        );
        ownership_update(&self.shared, id, move |record| {
            record.phase = OwnershipPhase::Attached as i32;
            record.supervisor_pid = supervisor_pid;
            record.supervisor_start_ticks = ticks;
            record.sj_journal_id = journal;
        })
        .await?;
        self.supervisor = Some((supervisor_pid, ticks));
        child.detach();
        self.relink_negotiated(linked, attach);
        self.drain_mailbox();
        if self.stop_pending() {
            if native.is_none() {
                self.mark_start_terminal().await?;
            }
        } else if let Some(native) = native {
            self.send_native_start(command, start, &workdir, native.dispatch)
                .await?;
        } else if named.is_some() {
            self.send_go_start(&command, &start, &workdir).await?;
        } else {
            self.send_start_cli(&start, &workdir).await?;
        }
        Ok(true)
    }

    fn start_cli_message(&self, start: &StartExecution, workdir: &Path) -> StartCli {
        StartCli {
            profile: start.harness.clone(),
            workdir: workdir.to_string_lossy().into_owned(),
            native_conversation_id: start.native_conversation_id.clone(),
            model: start.model.clone(),
            effort: start.effort.clone(),
            permission_mode: start.permission_mode.clone(),
            instructions: start.instructions.clone(),
            pilot_v1: start.capabilities.iter().any(|c| c == "pilot_v1"),
            todo_v1: start.capabilities.iter().any(|c| c == "todo_v1"),
            compact_v1: start.capabilities.iter().any(|c| c == "compact_v1"),
            background_v1: start.capabilities.iter().any(|c| c == "background_v1"),
            session_tools_v1: start.capabilities.iter().any(|c| c == "session_tools_v1"),
            isolate_mcp: start.isolate_mcp,
            mcp_servers_v1: start.capabilities.iter().any(|c| c == "mcp_servers_v1"),
            send_now_v1: start.capabilities.iter().any(|c| c == "send_now_v1"),
            prompt_suggestions: prompt_suggestions_enabled(start),
            inline_suggestion_revision: inline_suggestion_revision(start),
            multiple_choice_root: multiple_choice_root(start),
            fork_from_native: start.fork_from_native.clone(),
            fork_recipe: start.fork_recipe.clone(),
            fork_at_v1: start.fork_at,
            canterlot_mcp: start.canterlot_mcp.clone(),
            disable_claude_auto_memory: start.disable_claude_auto_memory,
            source_workdir: start_cli_source(start, self.validated_source.as_deref()),
        }
    }

    async fn send_start_cli(
        &mut self,
        start: &StartExecution,
        workdir: &Path,
    ) -> Result<(), ExecError> {
        let message = self.start_cli_message(start, workdir);
        self.start_cli_sent = self.send(down::Msg::StartCli(message)).await;
        Ok(())
    }

    async fn send_go_start(
        &mut self,
        command: &Command,
        start: &StartExecution,
        workdir: &Path,
    ) -> Result<(), ExecError> {
        let Some(binding) = self.go_binding.clone() else {
            return reject(&self.shared, command, "unsupported_command").await;
        };
        if !self.ipc_caps.contains(IPC_CAP_GO_EXECUTION_V1) {
            return reject(&self.shared, command, CAPABILITY_MISSING).await;
        }
        let start_cli = self.start_cli_message(start, workdir);
        self.start_cli_sent = self
            .send(down::Msg::GoStart(canterlot_proto::worker::ipc::GoStart {
                binding: Some(binding),
                start: Some(start_cli),
                command: Some(command.clone()),
            }))
            .await;
        Ok(())
    }

    async fn preparation_failed(
        &mut self,
        command: &Command,
        native: Option<&NativeSpawn>,
        reason: &str,
    ) -> Result<bool, ExecError> {
        if let Some(native) = native {
            reject_pending_native(&self.shared, command, &native.dispatch, reason).await?;
            self.retry_unprepared_native = true;
            return Ok(false);
        }
        self.spawn_failed(command, false, reason).await
    }

    async fn spawn_failed(
        &mut self,
        command: &Command,
        owned: bool,
        reason: &str,
    ) -> Result<bool, ExecError> {
        // Причина отказа — короткий код; строку журнала пишет `reject` вместе с CJ.
        let reason = if canterlot_proto::go_native_execution::is_native_command(command)
            && !canterlot_proto::go_native_execution::valid_native_rejection_reason(reason)
        {
            tracing::warn!(execution_id = %self.id, reason, "native supervisor launch failed");
            "supervisor_start_failed"
        } else {
            reason
        };
        reject(&self.shared, command, reason).await?;
        if owned {
            ownership_update(&self.shared, self.id, |record| {
                record.phase = OwnershipPhase::Released as i32;
                record.released_reason = "spawn_failed".into();
            })
            .await?;
            remove_failed_spawn(self.ipc_socket.clone(), self.exec_dir.clone()).await;
        }
        self.released = true;
        Ok(false)
    }

    fn drain_mailbox(&mut self) {
        while let Ok(message) = self.rx.try_recv() {
            self.pending.push_back(message);
        }
    }

    fn stop_pending(&self) -> bool {
        self.pending.iter().any(|message| matches!(message,
            Msg::Command(command)
                if matches!(command.kind, Some(Kind::StopExecution(_)))
                    && (self.native_binding.is_none() || command.execution_generation == self.generation)
        ))
    }

    async fn cancel_start(&mut self) -> Result<(), ExecError> {
        ownership_update(&self.shared, self.id, |record| {
            record.phase = OwnershipPhase::Released as i32;
            record.released_reason = "start_cancelled".into();
        })
        .await?;
        let generation = self.generation;
        if self.native_binding.is_some() {
            let execution = self.id;
            let states = self
                .shared
                .store
                .call(move |slot| Ok(open(slot)?.cancel_native_start(execution, generation)?))
                .await?;
            self.shared.remember_cj_states(states);
            self.pending.retain(|message| {
                !matches!(message, Msg::Command(command)
                    if matches!(command.kind, Some(Kind::StopExecution(_)))
                        && command.execution_generation == generation)
            });
        } else {
            let mut terminal: Vec<_> = self.start_command.iter().flat_map(terminal_self).collect();
            self.pending.retain(|message| {
                if let Msg::Command(command) = message
                    && matches!(command.kind, Some(Kind::StopExecution(_)))
                {
                    terminal.push((command.command_id.clone(), command.dispatch_attempt));
                    return false;
                }
                true
            });
            self.shared
                .cj(
                    vec![Body::ExecutionState(ExecutionState {
                        execution_id: self.id.to_string(),
                        generation,
                        state: "stopped".into(),
                        outcome: "start_cancelled".into(),
                        ..Default::default()
                    })],
                    terminal,
                )
                .await?;
        }
        self.shared.with_info(self.id, |info| {
            info.state = "stopped".into();
            info.outcome = "start_cancelled".into();
        });
        self.released = true;
        Ok(())
    }

    async fn finish_orphan(&mut self) -> Result<(), ExecError> {
        tracing::debug!(execution_id = %self.id, "supervisor gone, reporting owner_lost");
        report_owner_lost(&self.shared, self.id, self.generation).await?;
        self.link = None;
        self.native_probe = None;
        self.fail_pending_catalogs();
        self.orphaned = true;
        Ok(())
    }

    async fn mark_start_terminal(&mut self) -> Result<(), ExecError> {
        if let Some(start) = self.start_command.take() {
            if let Ok(key) = native_key(&start) {
                self.native_frames.remove(&key);
            }
            self.shared
                .cj(vec![], vec![(start.command_id, start.dispatch_attempt)])
                .await?;
        }
        Ok(())
    }

    async fn main_loop(&mut self) -> Result<(), ExecError> {
        loop {
            if *self.shutdown.borrow() {
                return Ok(());
            }
            let revoked: Vec<_> = self
                .fetching
                .iter()
                .filter_map(|(key, fetch)| {
                    (matches!(fetch.command.kind, Some(Kind::GoNativeInput(_)))
                        && self
                            .native_fetch_dispatch
                            .get(key)
                            .is_none_or(|dispatch| !dispatch.is_live()))
                    .then_some(*key)
                })
                .collect();
            for key in revoked {
                self.cancel_fetch(key).await;
            }
            while let Some(message) = self.pending.pop_front() {
                self.on_msg(message).await?;
            }
            if self.orphaned || self.released {
                return Ok(());
            }
            let relay = self.shared.relay.clone();
            let probe_dispatch = self
                .native_probe
                .as_ref()
                .and_then(native_probe::ProbeAttachment::pending_dispatch);
            tokio::select! {
                biased;
                _ = self.shutdown.changed() => return Ok(()),
                _ = self.hub_rx.changed() => self.apply_hub().await?,
                message = self.rx.recv() => match message {
                    Some(message) => self.on_msg(message).await?,
                    None => return Ok(()),
                },
                () = native_probe::control_closed(probe_dispatch) => self.clear_revoked_probe(),
                ingress = native_probe::next_ingress(&mut self.native_probe) => match ingress {
                    #[cfg(feature = "test-seams")]
                    native_probe::Ingress::Observe(fence) => self.observe_input(*fence),
                    native_probe::Ingress::Probe(probe) => self.on_native_probe(probe),
                    native_probe::Ingress::Delivery(delivery) => self.on_offered_input(*delivery).await?,
                },
                up = recv_up(&mut self.link) => match up {
                    #[cfg(feature = "test-seams")]
                    Some(Up::Observation(response)) => self.finish_observation(*response),
                    Some(Up::Msg(message)) => self.on_up(message).await?,
                    Some(Up::ProbeReply(original, reply, _permit)) => self.on_native_probe_reply(original, reply),
                    Some(Up::Eof) | None => self.link_lost(),
                },
                permit = relay.reserve(), if !self.outbox.is_empty() => {
                    let permit = permit.map_err(|_| ExecError::Shutdown)?;
                    if let Some(batch) = self.outbox.pop_front() {
                        permit.send(batch);
                    }
                }
                () = reconnect_timer(self.reconnect_at) => self.check_link().await?,
            }
        }
    }

    /// Ответы каталога принадлежат только тому соединению, которому ушёл
    /// запрос: при потере связи ожидания снимаются, чтобы поздний ответ не
    /// достался новому соединению или заменённому сопровождению.
    fn fail_pending_catalogs(&mut self) {
        if self.pending_catalogs.is_empty() {
            return;
        }
        tracing::debug!(
            execution_id = %self.id,
            count = self.pending_catalogs.len(),
            "session catalog waits dropped with their connection"
        );
        self.pending_catalogs.clear();
    }

    /// Номер привязки растёт на каждой замене соединения или его потере:
    /// запрос, отправленный старому поколению, не должен уйти новому.
    fn bump_attachment_epoch(&mut self) {
        let epoch = self
            .shared
            .link_epoch
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        self.attachment_epoch = epoch;
        self.shared
            .with_info(self.id, |info| info.attachment_epoch = epoch);
    }

    fn link_lost(&mut self) {
        tracing::debug!(
            execution_id = %self.id,
            supervisor = ?self.supervisor,
            proc = %self.supervisor.map(|(pid, _)| procfs::describe(pid)).unwrap_or_default(),
            finished = self.finished,
            "supervisor link lost"
        );
        self.link = None;
        self.native_probe = None;
        self.fail_pending_catalogs();
        self.bump_attachment_epoch();
        if !self.finished {
            self.reconnect_at = Some(Instant::now());
        }
    }

    async fn check_link(&mut self) -> Result<(), ExecError> {
        self.reconnect_at = None;
        let Some((pid, ticks)) = self.supervisor else {
            return self.finish_orphan().await;
        };
        let same = procfs::is_same_process(pid, ticks);
        tracing::debug!(
            execution_id = %self.id,
            supervisor_pid = pid,
            expected_ticks = ticks,
            same,
            proc = %procfs::describe(pid),
            "check link: supervisor process"
        );
        if !same {
            return self.finish_orphan().await;
        }
        let Some(dir) = self.exec_dir.clone() else {
            return self.finish_orphan().await;
        };
        let secret = fs::read(dir.join("secret")).unwrap_or_default();
        let socket = self
            .ipc_socket
            .clone()
            .unwrap_or_else(|| dir.join("ipc.sock"));
        match spawn::connect_attach(&socket, &secret, self.id, self.generation, Some(pid), None)
            .await
        {
            Ok(linked) => {
                self.relink(linked);
                self.apply_hub().await?;
                self.stop_aborted_native_start().await;
                let id = self.id.to_string();
                let stored = self
                    .shared
                    .store
                    .call(move |store| {
                        Ok(open(store)?
                            .stored_commands()?
                            .into_iter()
                            .filter(|command| command.execution_id == id)
                            .collect::<Vec<_>>())
                    })
                    .await?;
                self.pending.extend(
                    stored
                        .into_iter()
                        .filter_map(|command| self.shared.execution_replay_message(command)),
                );
                let waiting: Vec<Command> = self.waiting.drain(..).collect();
                self.pending.extend(waiting.into_iter().map(Msg::Command));
            }
            Err(error) => {
                tracing::debug!(execution_id = %self.id, reason = %error, "check link: reattach failed");
                self.reconnect_at = Some(Instant::now() + RECONNECT_EVERY);
            }
        }
        Ok(())
    }

    async fn send(&mut self, message: down::Msg) -> bool {
        #[cfg(feature = "fault-injection")]
        {
            let fail = matches!(
                message,
                down::Msg::Deliver(_)
                    | down::Msg::Cancel(_)
                    | down::Msg::Withdraw(_)
                    | down::Msg::Interrupt(_)
                    | down::Msg::Compact(_)
                    | down::Msg::Stop(_)
                    | down::Msg::DeliverDecision(_)
            ) && {
                let mut count = self.shared.fail_sends.lock().expect("send fault lock");
                if *count > 0 {
                    *count -= 1;
                    true
                } else {
                    false
                }
            };
            if fail {
                self.link_lost();
                return false;
            }
        }
        let Some(link) = &mut self.link else {
            return false;
        };
        let message = ControlToSupervisor { msg: Some(message) };
        if write_message(&mut link.write, &message).await.is_ok() {
            return true;
        }
        self.link_lost();
        false
    }

    async fn apply_hub(&mut self) -> Result<(), ExecError> {
        let committed = {
            let Some(map) = self.hub_rx.borrow_and_update().clone() else {
                return Ok(());
            };
            let Some(journal) = self.journal_id else {
                return Ok(());
            };
            map.get(&journal).copied().unwrap_or(self.acked_seq)
        };
        self.outbox.clear();
        if self.link.is_some() {
            self.send(down::Msg::ShipFrom(ShipFrom {
                committed_seq: committed,
            }))
            .await;
        }
        if committed > 0 {
            self.on_ack(committed).await?;
        }
        Ok(())
    }

    async fn on_ack(&mut self, up_to: u64) -> Result<(), ExecError> {
        if up_to > self.acked_seq {
            self.acked_seq = up_to;
            let acked = self.acked_seq;
            self.shared
                .with_info(self.id, |info| info.acked_seq = acked);
        }
        let delivered = self
            .send(down::Msg::SjAck(SjAck { up_to_seq: up_to }))
            .await;
        if delivered
            && self
                .closed_seq
                .is_some_and(|closed| self.acked_seq >= closed)
        {
            self.release().await?;
        }
        Ok(())
    }

    async fn release(&mut self) -> Result<(), ExecError> {
        // Каталог исполнения удаляется ниже: незавершённые загрузки возвращают ввод хабу.
        self.cancel_fetches().await?;
        // Ввод, вручённый сопровождению в IPC, но не подтверждённый им до закрытия
        // журнала, больше никто не подберёт: сопровождение вышло, не прочитав сообщение.
        // Доказательство «передачи не было» — только настоящий `JournalClosed` в SJ,
        // где все исходы ввода записаны раньше закрытия: по нему отсутствие передачи
        // не вывод, а факт журнала. Кандидаты — ровно вручённые ключи этого актора,
        // сверенные с inbox по текущей попытке, исполнению и поколению; переданное,
        // погашенное и устаревшее отсекает свежая проверка в `defer_unhanded`.
        if self.journal_closed {
            let execution = self.id.to_string();
            let generation = self.generation;
            let mut handed: Vec<(Uuid, u32)> = self.handed.iter().copied().collect();
            handed.sort_unstable();
            for (command_id, attempt) in handed {
                let execution = execution.clone();
                let command = self
                    .shared
                    .store
                    .call(move |store| {
                        let store = open(store)?;
                        let command = store.inbox_command(&command_id.to_string(), attempt)?;
                        Ok(command.filter(|command| {
                            command.execution_id == execution
                                && command.execution_generation == generation
                                && matches!(command.kind, Some(Kind::DeliverInput(_)))
                        }))
                    })
                    .await?;
                if let Some(command) = command {
                    defer_unhanded(&self.shared, &command).await?;
                }
            }
        }
        let id = self.id;
        let generation = self.generation;
        let incomplete = !self.journal_closed;
        let reason = if incomplete {
            "supervisor_died"
        } else {
            "generation_closed"
        };
        self.uploads.clear();
        let outcome = self
            .shared
            .infos
            .lock()
            .expect("infos lock")
            .get(&self.id)
            .map(|info| info.outcome.clone())
            .unwrap_or_default();
        let record = self
            .shared
            .store
            .call(move |slot| {
                let store = open(slot)?;
                settle_go_commands(store, id, generation, incomplete, reason)?;
                let Some(mut record) = store.ownership().get(id).cloned() else {
                    return Ok(None);
                };
                if record.generation == generation && record.go_native_binding.is_some() {
                    for command in store.stored_commands()?.into_iter().filter(|command| {
                        command.execution_id == record.execution_id
                            && command.execution_generation == generation
                            && matches!(command.kind, Some(Kind::StopExecution(_)))
                    }) {
                        store.mark_terminal(&command.command_id, command.dispatch_attempt)?;
                    }
                }
                record.phase = OwnershipPhase::Released as i32;
                record.released_reason = outcome;
                store.update_ownership(record.clone())?;
                Ok(Some(record))
            })
            .await?;
        if let Some(record) = record {
            self.shared.remember_ownership(&record);
        }
        if let Some((pid, ticks)) = self.supervisor {
            while procfs::is_same_process(pid, ticks) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        if let Some(socket) = &self.ipc_socket {
            match fs::remove_file(socket) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(dir) = &self.exec_dir {
            match fs::remove_dir_all(dir) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        self.shared.with_info(self.id, |info| {
            info.retired = true;
            info.attached = false;
        });
        self.released = true;
        Ok(())
    }

    async fn on_msg(&mut self, message: Msg) -> Result<(), ExecError> {
        match message {
            #[cfg(feature = "test-seams")]
            Msg::InputBarrier {
                epoch,
                permit,
                reply,
            } => {
                drop(permit);
                if self.attachment_epoch == epoch && self.link.is_some() && self.waiting.is_empty()
                {
                    let _ = reply.send(());
                }
                Ok(())
            }
            Msg::MachineShutdown { deadline, reply } => {
                // Отзываем право загрузки сразу, не ждём её завершения перед Stop.
                self.invalidate_input_offer(None);
                let live = self.link.is_some() && !self.finished;
                let sent = live
                    && self.ipc_caps.contains(IPC_CAP_SHUTDOWN_STOP)
                    && self
                        .send(down::Msg::Stop(StopRequest {
                            machine_shutdown: true,
                            deadline_ms: u32::try_from(deadline.as_millis()).unwrap_or(u32::MAX),
                            ..Default::default()
                        }))
                        .await;
                if live && !sent {
                    tracing::info!(execution_id = %self.id, kind = "machine_shutdown_skipped", "supervisor cannot stop for shutdown; left to systemd");
                }
                let _ = reply.send(sent);
                Ok(())
            }
            Msg::SessionCatalog {
                request,
                reply,
                deadline,
                epoch,
                cancelled,
            } => {
                // Отмена держит тот же замок до конца пробной записи: либо
                // вызывающий снял ожидание до кадра, либо кадр уже ушёл.
                let cancel_guard = cancelled.lock().expect("session catalog cancel lock");
                // Возможность согласована отдельно на харнесс: сопровождение
                // без именно этого списка кадр каталога не получает.
                let catalog_cap = match request.harness.as_str() {
                    "codex" => Some(IPC_CAP_SESSION_CATALOG_CODEX_V1),
                    "pi" => Some(IPC_CAP_SESSION_CATALOG_PI_V1),
                    "opencode" => Some(IPC_CAP_SESSION_CATALOG_OPENCODE_V1),
                    _ => None,
                };
                let live = self.link.is_some()
                    && !self.finished
                    && request.execution_generation == self.generation
                    && epoch == self.attachment_epoch
                    && !*cancel_guard
                    && Instant::now() < deadline
                    && catalog_cap.is_some_and(|cap| self.ipc_caps.contains(cap));
                if !live {
                    return Ok(());
                }
                // Одно ожидание на исполнение: чужой запрос не вытесняет уже
                // отправленный и не получает ответа от его имени.
                if self
                    .pending_catalogs
                    .values()
                    .any(|pending| pending.request.execution_id == request.execution_id)
                {
                    return Ok(());
                }
                let request_id = request.request_id.clone();
                match try_send_session_catalog(
                    self.link.as_mut().expect("live request has a link"),
                    request.clone(),
                ) {
                    // Кадр ушёл целиком и без ожидания сокета.
                    Ok(true) => {
                        self.pending_catalogs.insert(
                            request_id,
                            PendingCatalogRequest {
                                request,
                                reply,
                                deadline,
                            },
                        );
                    }
                    // Буфер полон: ни байта не записано, запрос просто потерян.
                    Ok(false) => {
                        tracing::debug!(
                            execution_id = %self.id,
                            kind = "session_catalog_ipc_busy",
                            "catalog frame dropped without waiting for the ipc socket"
                        );
                    }
                    // Частичный кадр или ошибка: эта связь больше не годится.
                    Err(()) => {
                        tracing::debug!(
                            execution_id = %self.id,
                            kind = "session_catalog_ipc_broken",
                            "catalog frame could not be written completely"
                        );
                        self.link_lost();
                    }
                }
                Ok(())
            }
            Msg::SessionCatalogCancel { request_id } => {
                self.pending_catalogs.remove(&request_id);
                Ok(())
            }
            Msg::Command(command) => self.on_command(command).await,
            Msg::NativeCommand(command, dispatch) => {
                self.on_native_command(command, dispatch).await
            }
            Msg::SjAck(up_to) => self.on_ack(up_to).await,
            Msg::Replay(committed) => {
                self.outbox.clear();
                self.send(down::Msg::ShipFrom(ShipFrom {
                    committed_seq: committed,
                }))
                .await;
                Ok(())
            }
            Msg::AttachmentProgress {
                key,
                native_link,
                attachment_id,
                result,
                retryable,
            } => {
                if !self.fetch_authority_current(key, native_link) {
                    return Ok(());
                }
                let discarded = self.discard_inactive_fetch(key).await?;
                tracing::debug!(
                    execution_id = %self.id,
                    command_id = %key.0,
                    dispatch_attempt = key.1,
                    %attachment_id,
                    ok = result.is_ok(),
                    discarded,
                    tracked = self.fetching.contains_key(&key),
                    "attachment progress"
                );
                if discarded {
                    return Ok(());
                }
                if let Some(fetch) = self.fetching.get(&key) {
                    let command_id = fetch.command.command_id.clone();
                    let dispatch_attempt = fetch.command.dispatch_attempt;
                    let fact = match result {
                        Ok(()) => Body::AttachmentReady(AttachmentReady {
                            command_id,
                            dispatch_attempt,
                            attachment_id,
                        }),
                        Err(error) => Body::AttachmentFailed(AttachmentFailed {
                            command_id,
                            dispatch_attempt,
                            attachment_id,
                            reason: error.reason().into(),
                            retryable,
                        }),
                    };
                    if let Some(dispatch) = self.native_fetch_dispatch.get(&key).cloned() {
                        let command = fetch.command.clone();
                        self.shared
                            .store
                            .call(move |slot| {
                                let store = open(slot)?;
                                if dispatch.permits_receipt(store, &command)
                                    && store
                                        .native_dispatch_allowed(&command, dispatch.admission)?
                                {
                                    store.append_cj_fact(fact)?;
                                }
                                Ok(())
                            })
                            .await?;
                    } else {
                        self.shared.cj(vec![fact], vec![]).await?;
                    }
                }
                Ok(())
            }
            Msg::MediaFinished { media_id, result } => {
                self.uploads.remove(&media_id);
                if let Err(error) = result {
                    tracing::warn!(kind = "media_upload_failed", execution_id = %self.id, media_id = %media_id, reason = error.reason(), "media upload failed");
                }
                // Без связи сопровождение повторит запрос после нового Attach.
                self.send(down::Msg::MediaResult(MediaResult {
                    media_id: media_id.to_string(),
                    stored: result.is_ok(),
                    reason: result
                        .err()
                        .map(PutError::reason)
                        .unwrap_or_default()
                        .into(),
                }))
                .await;
                Ok(())
            }
            Msg::ShareFinished { share_id, result } => {
                self.uploads.remove(&share_id);
                if let Err(error) = result {
                    tracing::warn!(kind = "share_upload_failed", execution_id = %self.id, share_id = %share_id, reason = error.reason(), "share upload failed");
                }
                self.send(down::Msg::ShareResult(
                    canterlot_proto::worker::ipc::ShareResult {
                        share_id: share_id.to_string(),
                        stored: result.is_ok(),
                        reason: result
                            .err()
                            .map(PutError::reason)
                            .unwrap_or_default()
                            .into(),
                    },
                ))
                .await;
                Ok(())
            }
            Msg::FetchFinished {
                key,
                files,
                native_link,
            } => {
                if !self.fetch_authority_current(key, native_link)
                    || self.discard_inactive_fetch(key).await?
                {
                    return Ok(());
                }
                let Some(fetch) = self.fetching.remove(&key) else {
                    return Ok(());
                };
                if self.finished || self.journal_closed {
                    if !lost::go_operation(&fetch.command) {
                        defer_unhanded(&self.shared, &fetch.command).await?;
                    }
                    return Ok(());
                }
                if self
                    .native_fetch_dispatch
                    .get(&key)
                    .is_some_and(|dispatch| !dispatch.permits(&fetch.command))
                {
                    self.native_fetch_dispatch.remove(&key);
                    return Ok(());
                }
                match files {
                    Ok(files) => self.deliver(fetch.command.clone(), files).await,
                    Err(_) if matches!(fetch.command.kind, Some(Kind::GoNativeInput(_))) => {
                        self.native_fetch_dispatch.remove(&key);
                        self.invalidate_input_offer(Some(key));
                        Ok(())
                    }
                    Err(_) => {
                        if let Some(dispatch) = self.native_fetch_dispatch.remove(&key) {
                            reject_pending_native(
                                &self.shared,
                                &fetch.command,
                                &dispatch,
                                "attachment_unavailable",
                            )
                            .await
                        } else {
                            reject(&self.shared, &fetch.command, "attachment_unavailable").await
                        }
                    }
                }
            }
            Msg::AgentCallDone { call_id, result } => {
                let (result_json, error_code, error_message) = match result {
                    crate::adapter::AgentCallResult::Ok(value) => (
                        serde_json::to_string(&value).unwrap_or_default(),
                        String::new(),
                        String::new(),
                    ),
                    crate::adapter::AgentCallResult::Err { code, message } => {
                        (String::new(), code, message)
                    }
                };
                self.send(down::Msg::AgentCallResult(
                    canterlot_proto::worker::ipc::AgentCallResult {
                        call_id: call_id.to_string(),
                        result_json,
                        error_code,
                        error_message,
                    },
                ))
                .await;
                Ok(())
            }
        }
    }

    /// Ответ сопровождения закрывает только своё ожидание и только при
    /// точном повторе запроса и допустимой форме: чужое, битое или
    /// запоздавшее эхо не публикуется и не ждёт второго шанса.
    fn on_session_catalog(&mut self, reply: SessionCatalogReply) {
        let Some(request_id) = reply
            .request
            .as_ref()
            .map(|request| request.request_id.clone())
        else {
            return;
        };
        let Some(pending) = self.pending_catalogs.remove(&request_id) else {
            return;
        };
        if Instant::now() >= pending.deadline {
            // Поздний ответ уже никому не нужен и не возвращается в ожидание.
            return;
        }
        if reply.request.as_ref() != Some(&pending.request)
            || !super::valid_session_catalog_reply(&reply)
        {
            // Чужое или битое эхо не закрывает ожидание: верный ответ ещё
            // может прийти в срок, а вызывающий сам снимет его по таймеру.
            self.pending_catalogs.insert(request_id, pending);
            tracing::debug!(
                execution_id = %self.id,
                kind = "session_catalog_reply_rejected",
                "supervisor session catalog reply rejected"
            );
            return;
        }
        let _ = pending.reply.send(reply);
    }

    async fn on_up(&mut self, message: up::Msg) -> Result<(), ExecError> {
        match message {
            // После JournalClosed отказ пишется в CJ; остальные исходы приходят из SJ.
            up::Msg::DecisionAck(ack) => {
                if ack.result == "execution_closed" {
                    let execution = self.id.to_string();
                    let commands = self
                        .shared
                        .store
                        .call(move |slot| {
                            Ok(open(slot)?
                                .stored_commands()?
                                .into_iter()
                                .filter(|cmd| cmd.execution_id == execution)
                                .collect::<Vec<_>>())
                        })
                        .await?;
                    for command in commands {
                        if let Some(Kind::DeliverDecision(decision)) = &command.kind
                            && decision.request_id == ack.request_id
                            && decision.decision_id == ack.decision_id
                        {
                            decision_rejected(&self.shared, &command, decision, "request_closed")
                                .await?;
                        }
                    }
                }
            }
            up::Msg::DecisionOutcome(_) => {}
            // Каталог исполнения приходит только от согласованного соединения
            // и публикуется лишь после точного повтора запроса.
            up::Msg::SessionCatalog(reply) => self.on_session_catalog(reply),
            up::Msg::Attached(_)
            | up::Msg::GoNativeInputReadinessReply(_)
            | up::Msg::GoNativeInputReconcileReply(_) => {}
            up::Msg::CliStarted(started) => self.on_cli_started(started).await?,
            up::Msg::AgentCall(call) => {
                let shared = self.shared.clone();
                let (id, generation) = (self.id, self.generation);
                if let Ok(call_id) = Uuid::parse_str(&call.call_id) {
                    let tool = call.tool.clone();
                    let arguments: serde_json::Value = serde_json::from_str(&call.arguments_json)
                        .unwrap_or(serde_json::Value::Null);
                    tokio::spawn(async move {
                        let caller = shared.agent_caller.borrow().clone();
                        let result =
                            super::agent_call(caller, id, generation, call_id, tool, arguments)
                                .await;
                        let sender = shared.actors.lock().expect("actors lock").get(&id).cloned();
                        if let Some(sender) = sender {
                            let _ = sender.send(Msg::AgentCallDone { call_id, result });
                        }
                    });
                }
            }
            up::Msg::DeliverAck(ack) => self.on_deliver_ack(ack).await?,
            up::Msg::SjBatch(batch) => self.on_batch(batch).await?,
            up::Msg::MediaUpload(request) => self.start_upload(request),
            up::Msg::ShareUpload(request) => self.start_share(request),
            up::Msg::ShareCancel(cancel) => {
                if let Ok(share_id) = Uuid::parse_str(&cancel.share_id) {
                    self.uploads.remove(&share_id);
                }
            }
            up::Msg::Exited(exited) => {
                self.cancel_fetches().await?;
                self.uploads.clear();
                self.finished = true;
                self.reconnect_at = None;
                let outcome = exited.reason;
                let fork_failed = outcome == "fork_failed";
                // Итог сопровождения виден в журнале воркера: отказ запуска не должен
                // оставаться только в `supervisor.log`, который удаляется с каталогом.
                if matches!(
                    outcome.as_str(),
                    "start_failed" | "crashed" | "protocol_incompatible" | "fork_failed"
                ) {
                    tracing::warn!(
                        execution_id = %self.id,
                        kind = "execution_exited",
                        outcome = %outcome,
                        "execution failed"
                    );
                } else {
                    tracing::info!(
                        execution_id = %self.id,
                        kind = "execution_exited",
                        outcome = %outcome,
                        "execution exited"
                    );
                }
                self.shared.with_info(self.id, |info| {
                    if info.state != "stopped" && info.state != "failed" {
                        info.state = match outcome.as_str() {
                            "start_failed"
                            | "crashed"
                            | "protocol_incompatible"
                            | "fork_failed" => "failed",
                            _ => "stopped",
                        }
                        .into();
                        info.outcome = outcome;
                    }
                });
                // Форк не создался до передачи: отказ старта несёт `fork_failed`, по нему
                // хаб повторяет ветку текстом. Прочие итоги закрывают команду молча.
                if fork_failed && let Some(command) = self.start_command.clone() {
                    self.start_command = None;
                    reject(&self.shared, &command, "fork_failed").await?;
                } else {
                    self.mark_start_terminal().await?;
                }
                if self.closed_seq.is_none() {
                    self.closed_seq = Some(self.last_seq);
                }
                if self
                    .closed_seq
                    .is_some_and(|closed| self.acked_seq >= closed)
                {
                    self.release().await?;
                }
            }
        }
        Ok(())
    }

    async fn on_cli_started(&mut self, started: CliStarted) -> Result<(), ExecError> {
        let first = !self.cli_started;
        let (pid, ticks) = (started.pid, started.start_ticks);
        if self.native_binding.is_some() && !first && (pid == 0 || ticks == 0) {
            return Ok(());
        }
        self.cli_started = true;
        ownership_update(&self.shared, self.id, move |record| {
            record.cli_pid = pid;
            record.cli_start_ticks = ticks;
        })
        .await?;
        #[cfg(feature = "test-seams")]
        if self.native_binding.is_some() {
            let checkpoint = self
                .shared
                .native_cli_identity_checkpoint
                .lock()
                .unwrap()
                .take();
            if let Some(reached) = checkpoint {
                let _ = reached.send(());
                if !*self.shutdown.borrow() {
                    let _ = self.shutdown.changed().await;
                }
                return Ok(());
            }
        }
        self.shared.with_info(self.id, |info| {
            if info.state == "starting" {
                info.state = "running".into();
            }
        });
        self.mark_start_terminal().await?;
        if self.native_binding.is_some() {
            let execution = self.id;
            let id = execution.to_string();
            let generation = self.generation;
            let stored = self
                .shared
                .store
                .call(move |slot| {
                    let store = open(slot)?;
                    store.settle_native_owner_start(execution, generation)?;
                    if !first {
                        return Ok(Vec::new());
                    }
                    Ok(store
                        .stored_commands()?
                        .into_iter()
                        .filter(|command| {
                            command.execution_id == id && command.execution_generation == generation
                        })
                        .collect::<Vec<_>>())
                })
                .await?;
            // Сначала обычная остановка этого поколения, если она уже принята
            // за время восстановления IPC. Прочие обычные команды идут старым путём.
            if let Some(stop) = stored
                .iter()
                .find(|command| matches!(command.kind, Some(Kind::StopExecution(_))))
            {
                self.pending.push_front(Msg::Command(stop.clone()));
            } else {
                self.pending.extend(
                    stored
                        .into_iter()
                        .filter(canterlot_proto::go_native_execution::is_native_command)
                        .filter_map(|command| self.shared.execution_replay_message(command)),
                );
            }
        }
        Ok(())
    }

    async fn on_deliver_ack(&mut self, ack: DeliverAck) -> Result<(), ExecError> {
        if self.native_binding.is_some()
            && matches!(
                ack.result.as_str(),
                "generation_mismatch" | "execution_stopped" | "execution_closed" | "invalid"
            )
            && let Ok(id) = Uuid::parse_str(&ack.command_id)
        {
            self.native_frames.remove(&(id, ack.dispatch_attempt));
        }
        let terminal = vec![(ack.command_id.clone(), ack.dispatch_attempt)];
        let fact = match ack.result.as_str() {
            "generation_mismatch" | "execution_stopped" | "execution_closed" => {
                if let Ok(id) = Uuid::parse_str(&ack.command_id) {
                    let key = (id, ack.dispatch_attempt);
                    if self.handed.contains(&key) {
                        let command_id = ack.command_id.clone();
                        let ordinary_delivery = self
                            .shared
                            .store
                            .call(move |slot| {
                                Ok(open(slot)?.inbox_command(&command_id, key.1)?.is_some_and(
                                    |command| matches!(command.kind, Some(Kind::DeliverInput(_))),
                                ))
                            })
                            .await?;
                        // Обычная доставка получает этот ответ только до приёма в очередь.
                        if ordinary_delivery {
                            self.handed.remove(&key);
                        }
                    }
                }
                Body::DispatchDeferred(InputDispatchDeferred {
                    command_id: ack.command_id,
                    dispatch_attempt: ack.dispatch_attempt,
                    reason: "generation_closed".into(),
                })
            }
            "invalid" => Body::CommandRejected(CommandRejected {
                command_id: ack.command_id,
                dispatch_attempt: ack.dispatch_attempt,
                reason: "unsupported_command".into(),
            }),
            "cancel_won" => Body::CancelWon(InputCancelWon {
                command_id: ack.command_id,
                dispatch_attempt: ack.dispatch_attempt,
            }),
            "input_withdrawn" => Body::InputWithdrawn(InputWithdrawn {
                command_id: ack.command_id,
                dispatch_attempt: ack.dispatch_attempt,
            }),
            "not_applicable" => Body::CancelLost(InputCancelLost {
                command_id: ack.command_id,
                dispatch_attempt: ack.dispatch_attempt,
                reason: "transmission_started".into(),
            }),
            _ => return Ok(()),
        };
        if matches!(
            fact,
            Body::CancelWon(_) | Body::InputWithdrawn(_) | Body::CancelLost(_)
        ) {
            let execution = self.id.to_string();
            let generation = self.generation;
            self.shared
                .store
                .call(move |slot| {
                    let store = open(slot)?;
                    let (command_id, attempt) = &terminal[0];
                    if !store
                        .native_input_receipt_matches(command_id, *attempt, &execution, generation)
                    {
                        return Ok(());
                    }
                    // not_applicable не различает отказ в отмене и отказ в отзыве.
                    // Для нативного ввода ждём типизированный итог или закрытие SJ.
                    if store.native_input_receipt(command_id).is_some()
                        && matches!(fact, Body::CancelLost(_))
                    {
                        return Ok(());
                    }
                    store.append_cj_fact(fact.clone())?;
                    store.settle_native_input_controls(&execution, generation, vec![fact])?;
                    store.mark_terminal(command_id, *attempt)?;
                    Ok(())
                })
                .await?;
            return Ok(());
        }
        self.shared.cj(vec![fact], terminal).await
    }

    async fn on_batch(&mut self, batch: SjBatch) -> Result<(), ExecError> {
        if Uuid::parse_str(&batch.journal_id).ok() != self.journal_id || batch.records.is_empty() {
            return Ok(());
        }
        let mut relayed = Relayed::default();
        for record in &batch.records {
            self.last_seq = self.last_seq.max(record.seq);
            let Some(body) = record.body.as_ref().and_then(|body| body.body.as_ref()) else {
                continue;
            };
            relayed.note(body);
            match body {
                Body::CancelWon(fact) => {
                    if let Ok(id) = fact.command_id.parse() {
                        self.handed.remove(&(id, fact.dispatch_attempt));
                    }
                }
                Body::InputWithdrawn(fact) => {
                    if let Ok(id) = fact.command_id.parse() {
                        self.handed.remove(&(id, fact.dispatch_attempt));
                    }
                }
                Body::ExecutionState(fact) => {
                    let (state, outcome) = (fact.state.clone(), fact.outcome.clone());
                    self.shared.with_info(self.id, |info| {
                        info.state = state;
                        info.outcome = outcome;
                    });
                }
                Body::JournalClosed(fact) => {
                    self.closed_seq = Some(record.seq);
                    // Доказательство отсутствия передачи — закрытие только своего
                    // исполнения и поколения, не любая запись журнала.
                    if fact.execution_id == self.id.to_string()
                        && fact.generation == self.generation
                    {
                        self.journal_closed = true;
                    }
                }
                // Причина отказа запуска приходит из журнала сопровождения с коротким кодом.
                Body::AdapterDiagnostic(fact) if fact.kind == "start_failed" => {
                    log_start_failure(self.id, &fact.event_type);
                }
                _ => {}
            }
        }
        let last = self.last_seq;
        self.shared.with_info(self.id, |info| info.last_seq = last);
        for (command_id, attempt) in &relayed.terminal {
            if let Ok(id) = Uuid::parse_str(command_id) {
                self.native_frames.remove(&(id, *attempt));
                self.native_received.remove(&(id, *attempt));
            }
        }
        let input_controls = !relayed.input_controls.is_empty();
        relayed
            .store(&self.shared, self.id, self.generation)
            .await?;
        if input_controls && !self.waiting.is_empty() {
            let waiting = std::mem::take(&mut self.waiting);
            self.waiting = self
                .shared
                .store
                .call(move |slot| {
                    let store = open(slot)?;
                    let mut pending = VecDeque::new();
                    for command in waiting {
                        if !store
                            .command_state(&command.command_id)?
                            .is_some_and(|state| {
                                state.terminal || state.attempt != command.dispatch_attempt
                            })
                        {
                            pending.push_back(command);
                        }
                    }
                    Ok(pending)
                })
                .await?;
        }
        if let Some(journal_id) = self.journal_id {
            self.outbox.push_back(SjRelay {
                journal_id,
                records: batch.records,
            });
        }
        Ok(())
    }

    async fn reject_native_before_write(
        &mut self,
        command: &Command,
        dispatch: &super::NativeDispatch,
        reason: &str,
    ) -> Result<(), ExecError> {
        let key = native_key(command)?;
        let owns_unstarted = self.supervisor.is_some()
            && !self.cli_started
            && matches!(command.kind, Some(Kind::GoNativeStart(_)));
        if reject_native_before_write(
            &self.shared,
            command,
            dispatch,
            reason,
            self.native_unwritten.contains(&key),
            owns_unstarted,
        )
        .await?
        {
            self.native_start_aborted = true;
            self.stop_aborted_native_start().await;
        }
        Ok(())
    }

    async fn stop_aborted_native_start(&mut self) {
        if self.native_start_aborted && self.link.is_some() && !self.finished {
            self.send(down::Msg::Stop(StopRequest {
                force: true,
                ..Default::default()
            }))
            .await;
        }
    }

    async fn check_native_dispatch(
        &mut self,
        command: &Command,
        dispatch: &super::NativeDispatch,
    ) -> Result<bool, ExecError> {
        use canterlot_proto::go_native_execution as native;

        if !self
            .shared
            .native_receipt_current(command, dispatch)
            .await?
        {
            return Ok(false);
        }
        let binding = crate::go_execution::native_command_binding(command);
        let reason =
            if !self.ipc_caps.contains(IPC_CAP_GO_NATIVE_EXECUTION_V1) {
                Some(CAPABILITY_MISSING)
            } else if command.execution_id != self.id.to_string()
                || command.execution_generation != self.generation
            {
                Some("generation_mismatch")
            } else if !native::valid_command(command) {
                Some("unsupported_command")
            } else if !binding.zip(self.native_binding.as_ref()).is_some_and(
                |(incoming, approved)| native::same_native_execution_identity(approved, incoming),
            ) {
                Some("local_native_binding_invalid")
            } else {
                None
            };
        if let Some(reason) = reason {
            if dispatch.is_live() {
                self.reject_native_before_write(command, dispatch, reason)
                    .await?;
            }
            return Ok(false);
        }
        let checked = self.shared.verify_native_profile(command).await?;
        if !dispatch.permits(command) {
            return Ok(false);
        }
        if let Err(error) = checked {
            if error != crate::go_execution::LocalNativeBindingError::Busy.code() {
                self.reject_native_before_write(command, dispatch, error)
                    .await?;
            }
            return Ok(false);
        }
        Ok(true)
    }

    async fn on_native_command(
        &mut self,
        command: Command,
        dispatch: super::NativeDispatch,
    ) -> Result<(), ExecError> {
        if matches!(command.kind, Some(Kind::GoNativeInput(_)))
            || !dispatch.permits(&command)
            || !self.native_stops_sent.is_empty()
        {
            return Ok(());
        }
        if self.finished || self.journal_closed {
            if self
                .shared
                .native_receipt_current(&command, &dispatch)
                .await?
            {
                return answer_without_execution(&self.shared, &command).await;
            }
            return Ok(());
        }
        let key = native_key(&command)?;
        // Сопровождение уже приняло этот ввод. Ждём итог SJ даже после потери
        // локальных файлов или смены закрепления.
        if self.native_received.contains(&key)
            || self.link.is_none()
            || !self.check_native_dispatch(&command, &dispatch).await?
        {
            return Ok(());
        }
        if self.cli_started && matches!(command.kind, Some(Kind::GoNativeStart(_))) {
            return Ok(());
        }
        if let Some((frame, epoch)) = self.native_frames.get(&key).cloned() {
            if epoch != Some(self.attachment_epoch) {
                self.send_native_frame(&dispatch, &command, key, frame)
                    .await?;
            }
            return Ok(());
        }
        let conversation = self
            .shared
            .infos
            .lock()
            .expect("infos lock")
            .get(&self.id)
            .map(|info| info.conversation_id.to_string());
        match command.kind.clone() {
            Some(Kind::GoNativeStart(operation)) => {
                if self.native_binding != operation.binding {
                    return reject_pending_native(
                        &self.shared,
                        &command,
                        &dispatch,
                        "unsupported_command",
                    )
                    .await;
                }
                let owned_start = if let Some(known) = &self.start_command {
                    known == &command
                } else {
                    let checked = command.clone();
                    self.shared
                        .store
                        .call(move |slot| Ok(open(slot)?.owns_reserved_native_start(&checked)))
                        .await?
                };
                if !owned_start {
                    return self
                        .reject_native_before_write(&command, &dispatch, "execution_closed")
                        .await;
                }
                let Some(start) = operation.start else {
                    return Ok(());
                };
                if conversation.as_ref() != Some(&start.conversation_id)
                    || self
                        .start_command
                        .as_ref()
                        .is_some_and(|known| known != &command)
                {
                    return reject_pending_native(
                        &self.shared,
                        &command,
                        &dispatch,
                        "unsupported_command",
                    )
                    .await;
                }
                self.start_command = Some(command.clone());
                let workdir = PathBuf::from(&start.workdir);
                self.send_native_start(command, start, &workdir, dispatch)
                    .await?;
            }
            Some(Kind::GoNativeSteer(operation)) => {
                let Some(steer) = operation.steer else {
                    return Ok(());
                };
                if !self.cli_started {
                    return Ok(());
                }
                if conversation.as_ref() != Some(&steer.conversation_id) {
                    return reject_pending_native(
                        &self.shared,
                        &command,
                        &dispatch,
                        "execution_closed",
                    )
                    .await;
                }
                self.deliver_native_input(command, steer.content, key, dispatch)
                    .await?;
            }
            Some(Kind::GoNativeCompact(operation)) => {
                if !self.cli_started {
                    return Ok(());
                }
                let frame = canterlot_proto::worker::ipc::GoNativeCompact {
                    binding: operation.binding,
                    compact: Some(CompactRequest {
                        command_id: command.command_id.clone(),
                        dispatch_attempt: command.dispatch_attempt,
                    }),
                    command: Some(command.clone()),
                };
                if !canterlot_proto::go_native_execution::valid_ipc_compact(&frame) {
                    return reject_pending_native(
                        &self.shared,
                        &command,
                        &dispatch,
                        "unsupported_command",
                    )
                    .await;
                }
                self.send_native_frame(&dispatch, &command, key, down::Msg::GoNativeCompact(frame))
                    .await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn send_native_start(
        &mut self,
        command: Command,
        start: StartExecution,
        workdir: &Path,
        dispatch: super::NativeDispatch,
    ) -> Result<(), ExecError> {
        if !self.check_native_dispatch(&command, &dispatch).await? {
            return Ok(());
        }
        let frame = canterlot_proto::worker::ipc::GoNativeStart {
            binding: self.native_binding.clone(),
            start: Some(self.start_cli_message(&start, workdir)),
            command: Some(command.clone()),
        };
        if !canterlot_proto::go_native_execution::valid_ipc_start(&frame) {
            return self
                .reject_native_before_write(&command, &dispatch, "unsupported_command")
                .await;
        }
        self.start_cli_sent = self
            .send_native_frame(
                &dispatch,
                &command,
                native_key(&command)?,
                down::Msg::GoNativeStart(frame),
            )
            .await?;
        Ok(())
    }

    async fn deliver_native_input(
        &mut self,
        command: Command,
        content: Vec<ContentBlock>,
        key: (Uuid, u32),
        dispatch: super::NativeDispatch,
    ) -> Result<(), ExecError> {
        if self.cancelled_local.contains(&key) {
            return Ok(());
        }
        if let Some(previous) = self.native_fetch_dispatch.get(&key) {
            if previous.permits(&command) && previous.same_link(&dispatch) {
                return Ok(());
            }
            self.cancel_fetch(key).await;
        }
        if !dispatch.permits(&command) {
            return Ok(());
        }
        self.native_fetch_dispatch.insert(key, dispatch);
        self.deliver_input_like(command, content, true).await?;
        if !self.fetching.contains_key(&key) {
            self.native_fetch_dispatch.remove(&key);
        }
        Ok(())
    }

    async fn send_native_deliver(
        &mut self,
        command: Command,
        files: Vec<LocalFile>,
        dispatch: super::NativeDispatch,
    ) -> Result<(), ExecError> {
        if matches!(command.kind, Some(Kind::GoNativeInput(_))) {
            return Ok(());
        }
        if !self.check_native_dispatch(&command, &dispatch).await? {
            return Ok(());
        }
        let frame = canterlot_proto::worker::ipc::GoNativeDeliver {
            binding: crate::go_execution::native_command_binding(&command).cloned(),
            deliver: Some(Deliver {
                command: Some(command.clone()),
                files,
            }),
        };
        if !canterlot_proto::go_native_execution::valid_ipc_deliver(&frame) {
            return reject_pending_native(
                &self.shared,
                &command,
                &dispatch,
                "attachment_unavailable",
            )
            .await;
        }
        self.send_native_frame(
            &dispatch,
            &command,
            native_key(&command)?,
            down::Msg::GoNativeDeliver(frame),
        )
        .await?;
        Ok(())
    }

    async fn send_native_frame(
        &mut self,
        dispatch: &super::NativeDispatch,
        command: &Command,
        key: (Uuid, u32),
        msg: down::Msg,
    ) -> Result<bool, ExecError> {
        if !dispatch.permits(command) || self.link.is_none() {
            return Ok(false);
        }
        let start = matches!(msg, down::Msg::GoNativeStart(_));
        if start && !self.check_native_dispatch(command, dispatch).await? {
            return Ok(false);
        }
        let checked = command.clone();
        let authority = dispatch.clone();
        let (reservation, stops) = self
            .shared
            .store
            .call(move |slot| {
                let store = open(slot)?;
                if start {
                    let stops = store.pending_start_stops(&checked)?;
                    if !stops.is_empty() {
                        return Ok((None, stops));
                    }
                }
                if !authority.permits_receipt(store, &checked) {
                    return Ok((None, Vec::new()));
                }
                Ok((
                    store.reserve_native_handoff(&checked, authority.admission)?,
                    Vec::new(),
                ))
            })
            .await?;
        if !stops.is_empty() {
            for stop in stops.into_iter().rev() {
                self.pending.push_front(Msg::Command(stop));
            }
            return Ok(false);
        }
        let Some(reservation) = reservation else {
            return Ok(false);
        };
        #[cfg(test)]
        if start {
            let barrier = self.shared.native_handoff_barrier.lock().unwrap().take();
            if let Some((committed, resume)) = barrier {
                let _ = committed.send(());
                let _ = resume.await;
            }
        }
        let unwritten_start = match reservation {
            crate::store::NativeHandoffReservation::FirstStart(proof) => Some(proof),
            crate::store::NativeHandoffReservation::New => {
                self.native_unwritten.insert(key);
                None
            }
            crate::store::NativeHandoffReservation::Existing => None,
            crate::store::NativeHandoffReservation::PendingInputControls(controls) => {
                for control in controls.into_iter().rev() {
                    self.pending.push_front(Msg::Command(control));
                }
                return Ok(false);
            }
        };
        if !start && !self.check_native_dispatch(command, dispatch).await? {
            return Ok(false);
        }
        let current = self.shared.native_receipt_current(command, dispatch).await;
        let mut polled = false;
        let sent = if matches!(current, Ok(true)) {
            tokio::select! {
                biased;
                () = dispatch.live.cancelled() => false,
                sent = async {
                    if !dispatch.permits(command) {
                        return false;
                    }
                    polled = true;
                    self.native_unwritten.remove(&key);
                    self.native_frames.insert(key, (msg.clone(), None));
                    self.handed.insert(key);
                    self.send(msg).await
                } => sent,
            }
        } else {
            false
        };
        if !polled {
            if let Some(proof) = unwritten_start {
                let restored = self
                    .shared
                    .store
                    .call(move |slot| Ok(open(slot)?.restore_unwritten_native_start(proof)?))
                    .await?;
                if !restored {
                    self.native_unwritten.insert(key);
                }
            }
            return current.map(|_| false);
        }
        if sent {
            if let Some((_, epoch)) = self.native_frames.get_mut(&key) {
                *epoch = Some(self.attachment_epoch);
            }
        } else if self.link.is_some() {
            // Отмена могла прервать запись посреди кадра.
            self.link_lost();
        }
        Ok(sent)
    }

    async fn reject_native(&self, command: &Command) -> Result<(), ExecError> {
        let reason = if !self.shared.go_native_execution.load(Ordering::SeqCst)
            || !self.shared.hub_go_native_execution.load(Ordering::SeqCst)
            || !self.ipc_caps.contains(IPC_CAP_GO_NATIVE_EXECUTION_V1)
        {
            CAPABILITY_MISSING
        } else {
            "unsupported_command"
        };
        reject(&self.shared, command, reason).await
    }

    async fn on_command(&mut self, command: Command) -> Result<(), ExecError> {
        tracing::debug!(
            execution_id = %self.id,
            command_id = %command.command_id,
            dispatch_attempt = command.dispatch_attempt,
            linked = self.link.is_some(),
            finished = self.finished,
            "execution actor command"
        );
        #[cfg(feature = "fault-injection")]
        {
            let mut left = self.shared.fail_actor.lock().expect("actor fault lock");
            if *left > 0 {
                *left -= 1;
                return Err(io::Error::other("injected actor failure").into());
            }
        }
        if (self.finished || self.journal_closed) && lost::go_operation(&command) {
            return answer_without_execution(&self.shared, &command).await;
        }
        if canterlot_proto::go_native_execution::is_native_command(&command) {
            return self.reject_native(&command).await;
        }
        if self.native_binding.is_some()
            && matches!(
                command.kind,
                Some(
                    Kind::StartExecution(_)
                        | Kind::GoStart(_)
                        | Kind::DeliverInput(_)
                        | Kind::SteerInput(_)
                        | Kind::GoInput(_)
                        | Kind::GoSteer(_)
                        | Kind::CompactSession(_)
                )
            )
        {
            return reject(&self.shared, &command, "unsupported_command").await;
        }
        if matches!(
            command.kind,
            Some(Kind::GoStart(_) | Kind::GoInput(_) | Kind::GoSteer(_))
        ) {
            if !self.shared.go_execution.load(Ordering::SeqCst) {
                return reject(&self.shared, &command, "unsupported_command").await;
            }
            if !self.shared.hub_go_execution.load(Ordering::SeqCst) {
                // Доигрывание сохранённой именованной команды без согласованной
                // возможности оставляет её в хранилище и ничего не меняет.
                return Ok(());
            }
            if let Some(binding) = crate::go_execution::command_binding(&command)
                && self.shared.is_usage_only_source(&binding.account)
            {
                return reject(&self.shared, &command, "unsupported_command").await;
            }
        }
        if self.link.is_none()
            && !self.finished
            && !matches!(
                command.kind,
                Some(
                    Kind::CancelInput(_)
                        | Kind::WithdrawInput(_)
                        | Kind::StopExecution(_)
                        // Защищённые команды не ждут связи: отклоняются ниже.
                        | Kind::GuardedStart(_)
                        | Kind::GuardedInput(_)
                )
            )
        {
            self.waiting.push_back(command);
            return Ok(());
        }
        let live = self.link.is_some() && !self.finished;
        let (cid_text, attempt) = (command.command_id.clone(), command.dispatch_attempt);
        let self_terminal = vec![(cid_text.clone(), attempt)];
        match command.kind.clone() {
            Some(Kind::StartExecution(start)) => {
                if self.start_command.is_none() {
                    self.start_command = Some(command.clone());
                }
                if self.cli_started || self.finished {
                    return self.mark_start_terminal().await;
                }
                if live && !self.start_cli_sent {
                    let workdir = PathBuf::from(&start.workdir);
                    self.start = Some(start.clone());
                    self.send_start_cli(&start, &workdir).await?;
                }
                Ok(())
            }
            Some(Kind::GoStart(go)) => {
                if !self.shared.go_execution.load(Ordering::SeqCst)
                    || go
                        .binding
                        .as_ref()
                        .is_none_or(|binding| !crate::go_execution::valid_binding_shape(binding))
                    || go.binding.as_ref() != self.go_binding.as_ref()
                {
                    return reject(&self.shared, &command, "unsupported_command").await;
                }
                if self.start_command.is_none() {
                    self.start_command = Some(command.clone());
                }
                if self.cli_started || self.finished {
                    return self.mark_start_terminal().await;
                }
                if live && !self.start_cli_sent {
                    let Some(start) = go.start.as_ref() else {
                        return reject(&self.shared, &command, "unsupported_command").await;
                    };
                    let workdir = PathBuf::from(&start.workdir);
                    self.start = Some(start.clone());
                    self.send_go_start(&command, start, &workdir).await?;
                }
                Ok(())
            }
            Some(Kind::DeliverInput(input)) => {
                self.deliver_input_like(command, input.content, live)
                    .await
            }
            Some(Kind::SteerInput(steer)) => {
                if live && !self.ipc_caps.contains(IPC_CAP_STEER) {
                    return reject(&self.shared, &command, CAPABILITY_MISSING).await;
                }
                self.deliver_input_like(command, steer.content, live)
                    .await
            }
            Some(Kind::GoInput(go)) => {
                let Some(start) = self.go_binding.as_ref() else {
                    return reject(&self.shared, &command, "unsupported_command").await;
                };
                let Some(binding) = go.binding.as_ref() else {
                    return reject(&self.shared, &command, "unsupported_command").await;
                };
                if !self.shared.go_execution.load(Ordering::SeqCst)
                    || !crate::go_execution::same_go_identity(start, binding)
                    || !crate::go_execution::valid_binding_shape(binding)
                    || !canterlot_proto::limits::valid_go_input(&go)
                {
                    return reject(&self.shared, &command, "unsupported_command").await;
                }
                let content = go
                    .input
                    .as_ref()
                    .map(|input| input.content.clone())
                    .unwrap_or_default();
                self.deliver_input_like(command, content, live)
                    .await
            }
            Some(Kind::GoSteer(go)) => {
                let Some(start) = self.go_binding.as_ref() else {
                    return reject(&self.shared, &command, "unsupported_command").await;
                };
                let Some(binding) = go.binding.as_ref() else {
                    return reject(&self.shared, &command, "unsupported_command").await;
                };
                let settings = go.steer.as_ref().and_then(|steer| steer.settings.as_ref());
                if !self.shared.go_execution.load(Ordering::SeqCst)
                    || !crate::go_execution::same_go_identity(start, binding)
                    || !crate::go_execution::valid_binding_shape(binding)
                    || !canterlot_proto::limits::valid_go_steer(&go)
                    || settings.is_some_and(|settings| {
                        !settings.model.is_empty()
                            || !settings.effort.is_empty()
                            || !settings.permission_mode.is_empty()
                            || settings.instructions.is_some()
                    })
                {
                    return reject(&self.shared, &command, "unsupported_command").await;
                }
                if live
                    && (!self.ipc_caps.contains(IPC_CAP_GO_EXECUTION_V1)
                        || !self.ipc_caps.contains(IPC_CAP_STEER))
                {
                    return reject(&self.shared, &command, CAPABILITY_MISSING).await;
                }
                let content = go
                    .steer
                    .as_ref()
                    .map(|steer| steer.content.clone())
                    .unwrap_or_default();
                self.deliver_input_like(command, content, live)
                    .await
            }
            Some(Kind::CancelInput(CancelInput {
                target_command_id,
                target_dispatch_attempt,
            })) => {
                self.cancel_or_withdraw(
                    &command,
                    &target_command_id,
                    target_dispatch_attempt,
                    live,
                    true,
                )
                .await
            }
            Some(Kind::WithdrawInput(WithdrawInput {
                target_command_id,
                target_dispatch_attempt,
            })) => {
                self.cancel_or_withdraw(
                    &command,
                    &target_command_id,
                    target_dispatch_attempt,
                    live,
                    false,
                )
                .await
            }
            Some(Kind::Interrupt(interrupt)) => {
                if live && command.execution_generation == self.generation {
                    // Сопровождение, пережившее обновление воркера, поля охраны игнорирует и
                    // прервало бы любой ход: охранный interrupt ему не пересылаем.
                    if !interrupt.expected_turn_id.is_empty()
                        && !self.ipc_caps.contains(IPC_CAP_GUARDED_INTERRUPT)
                    {
                        return self
                            .interrupt_status(&command, InterruptState::GuardUnsupported)
                            .await;
                    }
                    if !self
                        .send(down::Msg::Interrupt(InterruptRequest {
                            command_id: cid_text,
                            dispatch_attempt: attempt,
                            expected_turn_id: interrupt.expected_turn_id,
                            progress_checkpoint: interrupt.progress_checkpoint,
                        }))
                        .await
                    {
                        self.waiting.push_back(command);
                        return Ok(());
                    }
                    self.shared.cj(vec![], self_terminal).await
                } else if command.execution_generation != self.generation {
                    self.interrupt_status(&command, InterruptState::RejectedStale)
                        .await
                } else {
                    self.interrupt_status(&command, InterruptState::Superseded)
                        .await
                }
            }
            Some(Kind::GoalCommand(goal)) => {
                if live && command.execution_generation == self.generation {
                    if !self.ipc_caps.contains(IPC_CAP_GOALS) {
                        return reject(&self.shared, &command, CAPABILITY_MISSING).await;
                    }
                    // Ключ команды едет в IPC: новое сопровождение передаст её адаптеру
                    // один раз, даже если сменившийся актор пришлёт её снова.
                    let request = canterlot_proto::worker::ipc::GoalRequest {
                        action: goal.action,
                        objective: goal.objective,
                        token_budget: goal.token_budget,
                        command_id: cid_text,
                        dispatch_attempt: attempt,
                    };
                    if !self.send(down::Msg::Goal(request)).await {
                        self.waiting.push_back(command);
                        return Ok(());
                    }
                    // Итог адаптера сопровождение пишет в SJ: неприменённая команда
                    // получает там отказ.
                    self.shared.cj(vec![], self_terminal).await
                } else if command.execution_generation != self.generation {
                    goal_rejected(&self.shared, &command, "stale_generation").await
                } else {
                    goal_rejected(&self.shared, &command, "execution_closed").await
                }
            }
            Some(
                Kind::RemoveWorktree(_)
                | Kind::RevokeSecret(_)
                | Kind::ForgetConversation(_)
                | Kind::StartInPlaceJob(_)
                | Kind::CancelInPlaceJob(_)
                // Команды несущей (`runners_v1`) идут мимо исполнений (`Executions::route`) и
                // сюда попасть не могут; на случай ошибки маршрута они отклоняются.
                | Kind::StageSource(_)
                | Kind::CollectOutputs(_)
                | Kind::CleanupSource(_)
                | Kind::OwnerJobFinished(_)
                | Kind::AttachRunner(_),
            ) => reject_invalid(&self.shared, &command).await,
            // Хаб считает исполнение потерянным, а связь с ним цела: это и есть доказательство.
            Some(Kind::ResolveOwnerLost(_)) => {
                if live && command.execution_generation == self.generation {
                    reclaim_owner(&self.shared, self.id, self.generation).await?;
                }
                self.shared.cj(vec![], self_terminal).await
            }
            Some(Kind::CompactSession(_)) => {
                if live && command.execution_generation == self.generation {
                    // Сборка без сжатия порвала бы связь на незнакомом сообщении.
                    if !self.ipc_caps.contains(IPC_CAP_COMPACT) {
                        return reject(&self.shared, &command, CAPABILITY_MISSING).await;
                    }
                    if !self
                        .send(down::Msg::Compact(CompactRequest {
                            command_id: cid_text,
                            dispatch_attempt: attempt,
                        }))
                        .await
                    {
                        self.waiting.push_back(command);
                        return Ok(());
                    }
                    self.shared.cj(vec![], self_terminal).await
                } else {
                    let state = if command.execution_generation == self.generation {
                        CompactionState::Superseded
                    } else {
                        CompactionState::RejectedStale
                    };
                    self.shared
                        .cj(
                            vec![compaction_status(&command, state)],
                            terminal_self(&command),
                        )
                        .await
                }
            }
            Some(Kind::StopExecution(stop)) => {
                if self.native_binding.is_some() {
                    return self.stop_native_execution(command, stop.force, live).await;
                }
                self.cancel_fetches().await?;
                if !live && !self.finished {
                    self.waiting.push_back(command);
                    return Ok(());
                }
                if live
                    && !self
                        .send(down::Msg::Stop(StopRequest {
                            command_id: cid_text,
                            dispatch_attempt: attempt,
                            force: stop.force,
                            ..Default::default()
                        }))
                        .await
                {
                    self.waiting.push_back(command);
                    return Ok(());
                }
                self.shared.cj(vec![], self_terminal).await
            }
            Some(Kind::DeliverDecision(decision)) => {
                if command.execution_generation != self.generation
                    || decision.generation != self.generation
                {
                    return decision_rejected(
                        &self.shared,
                        &command,
                        &decision,
                        "stale_generation",
                    )
                    .await;
                }
                if !live {
                    return decision_rejected(&self.shared, &command, &decision, "request_closed")
                        .await;
                }
                if !self.send(down::Msg::DeliverDecision(decision)).await {
                    self.waiting.push_back(command);
                }
                Ok(())
            }
            // Защищённые и нативные команды пока не поддерживаются: отказ без
            // запуска, передачи или молчаливого успеха.
            Some(Kind::GoNativeInput(_)) => Ok(()),
            Some(
                Kind::GuardedStart(_)
                | Kind::GuardedInput(_)
                | Kind::GoNativeStart(_)
                | Kind::GoNativeSteer(_)
                | Kind::GoNativeCompact(_),
            ) => reject_invalid(&self.shared, &command).await,
            None => Ok(()),
        }
    }

    async fn interrupt_status(
        &mut self,
        command: &Command,
        state: InterruptState,
    ) -> Result<(), ExecError> {
        self.shared
            .cj(
                vec![Body::InterruptStatus(InterruptStatus {
                    command_id: command.command_id.clone(),
                    dispatch_attempt: command.dispatch_attempt,
                    state: state as i32,
                })],
                terminal_self(command),
            )
            .await
    }

    async fn cancel_or_withdraw(
        &mut self,
        command: &Command,
        target: &str,
        target_attempt: u32,
        live: bool,
        cancel: bool,
    ) -> Result<(), ExecError> {
        let Ok(target_id) = Uuid::parse_str(target) else {
            return self.shared.cj(vec![], terminal_self(command)).await;
        };
        if command.execution_generation != self.generation
            || self.cancelled_local.contains(&(target_id, target_attempt))
        {
            return self.shared.cj(vec![], terminal_self(command)).await;
        }
        let key = (target_id, target_attempt);
        let handed = InputHandoffObservation {
            ordinary: self.handed.iter().any(|(id, _)| *id == target_id),
            exact: command.execution_id == self.id.to_string() && self.handed.contains(&key),
        };
        let await_outcome = match cancel_locally(
            &self.shared,
            command,
            target,
            target_attempt,
            cancel,
            handed,
            !self.finished && !self.journal_closed,
        )
        .await?
        {
            ControlResolution::Complete => return Ok(()),
            ControlResolution::PreventDelivery => {
                self.invalidate_input_offer(Some(key));
                self.cancel_fetch(key).await;
                self.cancelled_local.insert(key);
                return Ok(());
            }
            ControlResolution::Supervisor { await_outcome } => await_outcome,
        };
        self.invalidate_input_offer(Some(key));
        self.cancel_fetch(key).await;
        if await_outcome && self.waiting.contains(command) {
            return Ok(());
        }
        if live {
            let message = if cancel {
                down::Msg::Cancel(CancelInput {
                    target_command_id: target.to_owned(),
                    target_dispatch_attempt: target_attempt,
                })
            } else {
                down::Msg::Withdraw(WithdrawInput {
                    target_command_id: target.to_owned(),
                    target_dispatch_attempt: target_attempt,
                })
            };
            if self.send(message).await && !await_outcome {
                return self.shared.cj(vec![], terminal_self(command)).await;
            }
        }
        self.waiting.push_back(command.clone());
        Ok(())
    }

    /// Общий путь ввода и steer: вложения, пилот, доставка сопровождению.
    /// Вид команды (`deliver_input`/`steer_input`) едет дальше как есть:
    async fn stop_native_execution(
        &mut self,
        command: Command,
        force: bool,
        live: bool,
    ) -> Result<(), ExecError> {
        if command.execution_generation != self.generation {
            return self.shared.cj(vec![], terminal_self(&command)).await;
        }
        let key = native_key(&command)?;
        if self.native_stops_sent.contains(&key) || self.finished {
            return Ok(());
        }
        let checked = command.clone();
        let current = self
            .shared
            .store
            .call(move |slot| {
                Ok(open(slot)?
                    .inbox_command(&checked.command_id, checked.dispatch_attempt)?
                    .as_ref()
                    == Some(&checked))
            })
            .await?;
        if !current {
            return Ok(());
        }
        self.invalidate_input_offer(None);
        self.cancel_fetches().await?;
        if live
            && self
                .send(down::Msg::Stop(StopRequest {
                    command_id: command.command_id,
                    dispatch_attempt: command.dispatch_attempt,
                    force,
                    ..Default::default()
                }))
                .await
        {
            // До подтверждённого закрытия Stop остаётся барьером запуска
            // при переподключении. Один кадр на привязку IPC.
            self.native_stops_sent.insert(key);
        }
        Ok(())
    }

    /// сопровождение решает, открывать ход или вливать в идущий.
    async fn deliver_input_like(
        &mut self,
        command: Command,
        content: Vec<ContentBlock>,
        live: bool,
    ) -> Result<(), ExecError> {
        let native_dispatch = if canterlot_proto::go_native_execution::is_native_command(&command) {
            let Some(dispatch) = self
                .native_fetch_dispatch
                .get(&native_key(&command)?)
                .cloned()
            else {
                return Ok(());
            };
            if !dispatch.permits(&command) {
                return Ok(());
            }
            Some(dispatch)
        } else {
            None
        };
        let (cid_text, attempt) = (command.command_id.clone(), command.dispatch_attempt);
        if matches!(command.kind, Some(Kind::GoInput(_) | Kind::GoSteer(_))) {
            let Some(binding) = crate::go_execution::command_binding(&command).cloned() else {
                return reject(&self.shared, &command, "unsupported_command").await;
            };
            if self.shared.is_usage_only_source(&binding.account) {
                return reject(&self.shared, &command, "unsupported_command").await;
            }
            let already_handed = Uuid::parse_str(&cid_text)
                .ok()
                .is_some_and(|id| self.handed.contains(&(id, attempt)));
            if !already_handed {
                if !self.ipc_caps.contains(IPC_CAP_GO_EXECUTION_V1) && live {
                    return reject(&self.shared, &command, CAPABILITY_MISSING).await;
                }
                let data_dir = self.shared.data_dir().await?.clone();
                let usage_only = self.shared.usage_only_sources();
                let checked = tokio::task::spawn_blocking(move || {
                    crate::go_execution::verify_registry_binding(
                        &data_dir,
                        &binding,
                        usage_only.as_ref(),
                    )
                })
                .await
                .map_err(|_| ExecError::Shutdown)?;
                if let Err(reason) = checked {
                    return reject(&self.shared, &command, reason).await;
                }
            }
        }
        let self_terminal = vec![(cid_text.clone(), attempt)];
        let Ok(cid) = Uuid::parse_str(&cid_text) else {
            return Ok(());
        };
        if self.cancelled_local.contains(&(cid, attempt)) {
            return self.shared.cj(vec![], self_terminal).await;
        }
        if !live || command.execution_generation != self.generation {
            if live && !self.handed.iter().any(|(id, _)| *id == cid) {
                return defer_unhanded(&self.shared, &command).await;
            }
            return answer_without_execution(&self.shared, &command).await;
        }
        if self.fetching.contains_key(&(cid, attempt)) {
            return Ok(());
        }
        let references: Vec<_> = content
            .into_iter()
            .filter_map(|b| match b.block {
                Some(content_block::Block::Attachment(r)) => Some(r),
                _ => None,
            })
            .collect();
        if references.is_empty() {
            return self.deliver(command, vec![]).await;
        }
        if self.discard_inactive_fetch((cid, attempt)).await? {
            return Ok(());
        }
        let obsolete: Vec<_> = self
            .fetching
            .keys()
            .copied()
            .filter(|(id, old_attempt)| *id == cid && *old_attempt != attempt)
            .collect();
        for key in obsolete {
            self.cancel_fetch(key).await;
        }
        let stored = command.clone();
        let allowed = self
            .shared
            .store
            .call(move |slot| Ok(open(slot)?.attachment_delivery_allowed(&stored)?))
            .await?;
        if let Some(dispatch) = &native_dispatch {
            if !dispatch.permits(&command) || self.shared.attachment_source.borrow().is_none() {
                return Ok(());
            }
            if !allowed {
                if matches!(command.kind, Some(Kind::GoNativeInput(_))) {
                    self.invalidate_input_offer(Some((cid, attempt)));
                    return Ok(());
                }
                return reject_pending_native(
                    &self.shared,
                    &command,
                    dispatch,
                    "attachment_unavailable",
                )
                .await;
            }
        } else if !allowed {
            return reject(&self.shared, &command, "attachment_unavailable").await;
        }
        if self.attachments.is_none() {
            let dir = self
                .exec_dir
                .as_ref()
                .ok_or(ExecError::Verify("exec_dir"))?;
            self.attachments = Some(Arc::new(AttachmentStore::with_slots(
                dir,
                self.shared.fetch_slots.clone(),
            )?));
        }
        self.start_fetch(command, references);
        Ok(())
    }

    async fn deliver(&mut self, command: Command, files: Vec<LocalFile>) -> Result<(), ExecError> {
        let id = Uuid::parse_str(&command.command_id).map_err(|_| ExecError::InvalidCommand)?;
        if canterlot_proto::go_native_execution::is_native_command(&command) {
            let Some(dispatch) = self
                .native_fetch_dispatch
                .remove(&(id, command.dispatch_attempt))
            else {
                return Ok(());
            };
            if matches!(command.kind, Some(Kind::GoNativeInput(_))) {
                return self.send_offered_input(command, files, dispatch).await;
            }
            return self.send_native_deliver(command, files, dispatch).await;
        }
        let message = if matches!(command.kind, Some(Kind::GoInput(_) | Kind::GoSteer(_))) {
            if self.link.is_some() && !self.ipc_caps.contains(IPC_CAP_GO_EXECUTION_V1) {
                return reject(&self.shared, &command, CAPABILITY_MISSING).await;
            }
            let Some(binding) = crate::go_execution::command_binding(&command).cloned() else {
                return reject(&self.shared, &command, "unsupported_command").await;
            };
            down::Msg::GoDeliver(canterlot_proto::worker::ipc::GoDeliver {
                binding: Some(binding),
                deliver: Some(Deliver {
                    command: Some(command.clone()),
                    files,
                }),
            })
        } else {
            down::Msg::Deliver(Deliver {
                command: Some(command.clone()),
                files,
            })
        };
        self.handed.insert((id, command.dispatch_attempt));
        if !self.send(message).await {
            self.waiting.push_back(command);
        }
        Ok(())
    }

    /// Одна загрузка на картинку; повторный запрос той же картинки ждёт уже идущую.
    fn start_upload(&mut self, request: MediaUpload) {
        let (Ok(media_id), Some(exec_dir)) =
            (Uuid::parse_str(&request.media_id), self.exec_dir.clone())
        else {
            return;
        };
        if self.uploads.contains_key(&media_id) {
            return;
        }
        let sender = self
            .shared
            .actors
            .lock()
            .expect("actors lock")
            .get(&self.id)
            .expect("actor sender")
            .clone();
        let sink = self.shared.media_sink.subscribe();
        let backoff_cap = self.shared.attachment_config.fetch_backoff_cap;
        let header = MediaHeader {
            media_id: request.media_id,
            execution_id: self.id.to_string(),
            block_id: request.block_id,
            mime: request.mime,
            size: request.size,
            sha256: request.sha256,
            ..Default::default()
        };
        let task = tokio::spawn(async move {
            let path = media::media_path(&exec_dir, media_id);
            let result = media::upload(sink, &path, header, backoff_cap).await;
            let _ = sender.send(Msg::MediaFinished { media_id, result });
        });
        self.uploads.insert(media_id, MediaTask(task));
    }

    fn start_share(&mut self, request: canterlot_proto::worker::ipc::ShareUpload) {
        let (Ok(share_id), Some(exec_dir)) =
            (Uuid::parse_str(&request.share_id), self.exec_dir.clone())
        else {
            return;
        };
        if self.uploads.contains_key(&share_id) {
            return;
        }
        let sender = self
            .shared
            .actors
            .lock()
            .expect("actors lock")
            .get(&self.id)
            .expect("actor sender")
            .clone();
        let sink = self.shared.media_sink.subscribe();
        let backoff_cap = self.shared.attachment_config.fetch_backoff_cap;
        // Тот же блок, что в записи BlockFile: без него хаб молча не свяжет файл,
        // поэтому угадывать нельзя — отказ возвращается агенту.
        let block_id = match Uuid::parse_str(&request.block_id) {
            Ok(id) if !id.is_nil() => id,
            _ => {
                let _ = sender.send(Msg::ShareFinished {
                    share_id,
                    result: Err(PutError::NoBlock),
                });
                return;
            }
        };
        let header = MediaHeader {
            media_id: request.share_id,
            execution_id: self.id.to_string(),
            block_id: block_id.to_string(),
            mime: request.mime,
            size: request.size,
            sha256: request.sha256,
            name: request.name,
            title: request.title,
            note: request.note,
            share: true,
            width: request.width,
            height: request.height,
            job_id: String::new(),
            job_attempt: 0,
        };
        let task = tokio::spawn(async move {
            let path = media::media_path(&exec_dir, share_id);
            let result = media::upload(sink, &path, header, backoff_cap).await;
            let _ = sender.send(Msg::ShareFinished { share_id, result });
        });
        self.uploads.insert(share_id, MediaTask(task));
    }

    fn start_fetch(&mut self, command: Command, references: Vec<AttachmentRef>) {
        let key = (
            Uuid::parse_str(&command.command_id).expect("validated command"),
            command.dispatch_attempt,
        );
        tracing::debug!(
            execution_id = %self.id,
            command_id = %key.0,
            dispatch_attempt = key.1,
            attachments = references.len(),
            "attachment fetch task starts"
        );
        let store = self.attachments.as_ref().expect("attachment store").clone();
        let dispatch = self.native_fetch_dispatch.get(&key);
        let native_link = dispatch.cloned();
        let (pinned_source, source) = if dispatch.is_some() {
            let current = self.shared.attachment_source.borrow().clone();
            let (sender, receiver) = watch::channel(current);
            (Some(sender), receiver)
        } else {
            (None, self.shared.attachment_source.subscribe())
        };
        let config = &self.shared.attachment_config;
        let policy = RetryPolicy {
            content_attempts: config.fetch_attempts,
            retry: config.fetch_retry,
            backoff_cap: config.fetch_backoff_cap,
        };
        let sender = self
            .shared
            .actors
            .lock()
            .expect("actors lock")
            .get(&self.id)
            .expect("actor sender")
            .clone();
        let cancel = dispatch.map_or_else(CancellationToken::new, |dispatch| {
            dispatch.live.child_token()
        });
        let token = cancel.clone();
        let shutdown = dispatch.map_or_else(CancellationToken::new, |dispatch| {
            dispatch.live.child_token()
        });
        let shutdown_rx = shutdown.clone();
        let refs = references.clone();
        let task = tokio::spawn(async move {
            let _pinned_source = pinned_source;
            let mut tasks = tokio::task::JoinSet::new();
            for (position, reference) in refs.into_iter().enumerate() {
                let native_link = native_link.clone();
                let (store, source, policy, cancel, sender) = (
                    store.clone(),
                    source.clone(),
                    policy.clone(),
                    token.clone(),
                    sender.clone(),
                );
                tasks.spawn(async move {
                    let attachment_id = reference.attachment_id.clone();
                    let report = |error, retryable| {
                        let _ = sender.send(Msg::AttachmentProgress {
                            key,
                            native_link: native_link.clone(),
                            attachment_id: attachment_id.clone(),
                            result: Err(error),
                            retryable,
                        });
                    };
                    let result = store
                        .ensure_reporting(source, &reference, &policy, cancel.clone(), report)
                        .await;
                    if cancel.is_cancelled() {
                        return Err(FetchError::Transport);
                    }
                    let message = Msg::AttachmentProgress {
                        key,
                        native_link,
                        attachment_id,
                        result: result.as_ref().map(|_| ()).map_err(|e| *e),
                        retryable: false,
                    };
                    let _ = sender.send(message);
                    result.map(|p| {
                        (
                            position,
                            LocalFile {
                                path: p.path.to_string_lossy().into_owned(),
                                name: p.name,
                                mime: p.mime,
                                size: p.size,
                                image: p.image,
                            },
                        )
                    })
                });
            }
            let mut files = Vec::new();
            let mut failure = None;
            loop {
                let result = tokio::select! {
                    biased;
                    _=shutdown_rx.cancelled()=>{tasks.shutdown().await;return;}
                    result=tasks.join_next()=>result,
                };
                let Some(result) = result else {
                    break;
                };
                match result.unwrap_or(Err(FetchError::Io)) {
                    Ok(file) => files.push(file),
                    Err(error) => {
                        if failure.is_none() {
                            failure = Some(error);
                        }
                        token.cancel();
                    }
                }
            }
            files.sort_by_key(|(position, _)| *position);
            let result = failure.map_or_else(
                || Ok(files.into_iter().map(|(_, file)| file).collect()),
                Err,
            );
            let _ = sender.send(Msg::FetchFinished {
                key,
                files: result,
                native_link,
            });
        });
        self.fetching.insert(
            key,
            FetchTask {
                command,
                references,
                cancel,
                shutdown,
                task,
            },
        );
    }

    fn fetch_authority_current(
        &self,
        key: (Uuid, u32),
        native_link: Option<super::NativeDispatch>,
    ) -> bool {
        match (self.native_fetch_dispatch.get(&key), native_link) {
            (None, None) => true,
            (Some(dispatch), Some(link)) => dispatch.is_live() && dispatch.same_link(&link),
            _ => false,
        }
    }

    async fn cancel_fetch(&mut self, key: (Uuid, u32)) {
        self.native_fetch_dispatch.remove(&key);
        if let Some(mut fetch) = self.fetching.remove(&key) {
            fetch.cancel.cancel();
            let _ = (&mut fetch.task).await;
            if let Some(store) = &self.attachments {
                for r in &fetch.references {
                    if let Ok(id) = r.attachment_id.parse() {
                        store.remove_temp(id);
                    }
                }
            }
        }
    }

    async fn discard_inactive_fetch(&mut self, key: (Uuid, u32)) -> Result<bool, ExecError> {
        let closed = self
            .shared
            .store
            .call(move |slot| {
                let store = open(slot)?;
                let id = key.0.to_string();
                let closed = store.delivery_is_closed(&id, key.1)?;
                if closed {
                    store.mark_terminal(&id, key.1)?;
                }
                // Передача уже началась, но итог по-прежнему должен прийти из SJ.
                Ok(closed
                    || store
                        .command_state(&id)?
                        .is_some_and(|state| state.attempt == key.1 && state.transmitted))
            })
            .await?;
        if closed {
            self.cancel_fetch(key).await;
        }
        Ok(closed)
    }
    async fn cancel_fetches(&mut self) -> Result<(), ExecError> {
        let keys: Vec<_> = self.fetching.keys().copied().collect();
        for key in keys {
            let command = self.fetching.get(&key).map(|fetch| fetch.command.clone());
            self.cancel_fetch(key).await;
            if let Some(command) = command
                && !lost::go_operation(&command)
            {
                defer_unhanded(&self.shared, &command).await?;
            }
        }
        Ok(())
    }
}

async fn recv_up(link: &mut Option<Link>) -> Option<Up> {
    match link {
        Some(link) => link.up_rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn reconnect_timer(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Ревизию подсказки в основном ответе получает только согласованная возможность,
/// обычный небоковой запуск и не делегат. Хаб уже проверил согласие; воркер не доверяет
/// одному числу в команде и не ставит инструкцию без возможности.
pub fn inline_suggestion_revision(start: &StartExecution) -> u64 {
    if start.inline_suggestion_revision > 0
        && !start.isolate_mcp
        && start.canterlot_mcp != "side"
        && start
            .capabilities
            .iter()
            .any(|c| c == crate::session::CAPABILITY_INLINE_NEXT_V1)
    {
        start.inline_suggestion_revision
    } else {
        0
    }
}

/// Подсказки включает только хаб, знающий запись `PromptSuggested`; делегат их не получает никогда.
pub fn prompt_suggestions_enabled(start: &StartExecution) -> bool {
    start.prompt_suggestions
        && !start.isolate_mcp
        && start
            .capabilities
            .iter()
            .any(|c| c == crate::session::CAPABILITY_PROMPT_SUGGESTIONS_V1)
}

/// Происхождение корня Codex multiple-choice передаётся только на согласованном
/// соединении и только обычному небоковому запуску Codex.
pub fn multiple_choice_root(start: &StartExecution) -> bool {
    start.multiple_choice_root
        && start.harness == "codex"
        && !start.isolate_mcp
        && start.canterlot_mcp != "side"
        && start.fork_from_native.is_empty()
        && start.fork_recipe.is_none()
        && start
            .capabilities
            .iter()
            .any(|c| c == crate::session::CAPABILITY_CODEX_MULTIPLE_CHOICE_V1)
}

#[cfg(all(test, feature = "test-seams"))]
pub(crate) fn install_probe_test_actor(
    manager: &super::ExecutionManager,
    start: Command,
    socket: tokio::net::UnixStream,
    caps: Vec<String>,
    started: Option<Uuid>,
) -> crate::session_store::StoreClient {
    let (read, write) = socket.into_split();
    let linked = spawn::Linked {
        read,
        write,
        attached: canterlot_proto::worker::ipc::Attached {
            sj_journal_id: started
                .map(|journal| journal.to_string())
                .unwrap_or_default(),
            ipc_capabilities: caps,
            ..Default::default()
        },
    };
    install_attached_actor(manager.shared(), start, started.is_some(), linked, None)
}

#[cfg(all(test, feature = "test-seams"))]
pub(crate) async fn install_paired_actor(
    shared: Arc<Shared>,
    start: Command,
    socket: &Path,
    secret: &[u8],
) {
    let (linked, attach) = spawn::connect_attach_negotiated(
        socket,
        secret,
        start.execution_id.parse().unwrap(),
        start.execution_generation,
        Some(std::process::id()),
        None,
        shared.input_reconciliation_gates(true),
    )
    .await
    .unwrap();
    linked.write.writable().await.unwrap();
    install_attached_actor(shared, start, true, linked, attach);
}

#[cfg(all(test, feature = "test-seams"))]
fn install_attached_actor(
    shared: Arc<Shared>,
    start: Command,
    started: bool,
    linked: spawn::Linked,
    attach: Option<bool>,
) -> crate::session_store::StoreClient {
    let Some(Kind::GoNativeStart(operation)) = start.kind else {
        panic!("probe fixture requires native start");
    };
    let id = Uuid::parse_str(&start.execution_id).unwrap();
    let (sender, receiver) = mpsc::unbounded_channel();
    let mut actor = Actor::new(shared.clone(), id, start.execution_generation, receiver);
    actor.native_binding = operation.binding;
    if started {
        let conversation = operation.start.unwrap().conversation_id.parse().unwrap();
        tests::catalog_execution(&shared, id, conversation, start.execution_generation);
        actor.cli_started = true;
    }
    actor.registration = Some(sender.downgrade());
    shared.actors.lock().unwrap().insert(id, sender);
    actor.relink_negotiated(linked, attach);
    shared.tasks.lock().unwrap().push(tokio::spawn(async move {
        if attach.is_some() {
            actor.apply_hub().await.unwrap();
        }
        actor.main_loop().await.unwrap();
    }));
    shared.store.clone()
}

#[cfg(test)]
mod tests {
    mod cleanup;
    mod native_input_control;
    mod native_input_readiness;
    mod native_stop_relink;

    use super::*;
    use crate::{
        config::ExecutionConfig,
        exec::{ExecInfo, ExecutionManager, SessionCatalogBinding},
        session_store::StoreThread,
        store::WorkerStore,
    };
    use canterlot_proto::worker::v1::{
        AdapterDiagnostic, DeliverInput, InputCancelLost, JournalRecord, RecordBody,
    };

    /// Песочница нужна Codex в `read_only` и любой боковой копии (её адаптер форкает в
    /// `read_only` при любом режиме разговора); остальным запускам вердикт не мешает.
    #[test]
    fn only_a_codex_start_that_needs_the_sandbox_is_refused_without_it() {
        let start = |harness: &str, mode: &str, fork: &str| StartExecution {
            harness: harness.into(),
            permission_mode: mode.into(),
            fork_from_native: fork.into(),
            ..Default::default()
        };
        let broken = "bwrap_namespace_denied";
        let refused = |start: &StartExecution, verdict| sandbox_refusal(start, verdict);
        assert_eq!(
            refused(&start("codex", "read_only", ""), broken),
            Some("codex_sandbox_unavailable")
        );
        // Возобновление несёт нативный id, но режим тот же.
        let mut resume = start("codex", "read_only", "");
        resume.native_conversation_id = "thread-1".into();
        assert_eq!(refused(&resume, broken), Some("codex_sandbox_unavailable"));
        for mode in ["ask", "bypass", "owner", ""] {
            assert_eq!(refused(&start("codex", mode, ""), broken), None, "{mode}");
        }
        for mode in ["read_only", "ask", "bypass"] {
            assert_eq!(
                refused(&start("codex", mode, "parent-thread"), broken),
                Some("codex_sandbox_unavailable"),
                "side copy in {mode}"
            );
        }
        // Работающая песочница и другие харнессы запуск не задерживают.
        assert_eq!(refused(&start("codex", "read_only", ""), ""), None);
        assert_eq!(refused(&start("codex", "read_only", "p"), ""), None);
        assert_eq!(
            refused(&start("claude_code", "read_only", "p"), broken),
            None
        );
        assert_eq!(refused(&start("opencode", "read_only", ""), broken), None);
    }

    /// Ответ «не знаю» (срок или сбой пробы) хаб тоже считает отсутствием песочницы и не
    /// предлагает `read_only`; воркер с ним согласен и не пускает запуск, который это
    /// решение обошёл через очередь.
    #[test]
    fn a_transient_probe_verdict_also_refuses() {
        let start = StartExecution {
            harness: "codex".into(),
            permission_mode: "read_only".into(),
            ..Default::default()
        };
        for verdict in ["sandbox_probe_timeout", "sandbox_probe_failed"] {
            assert_eq!(
                sandbox_refusal(&start, verdict),
                Some("codex_sandbox_unavailable"),
                "{verdict}"
            );
        }
    }

    /// Рабочий каталог запуска — символическая ссылка: в `StartCli` уходит канонический
    /// путь, из которого менеджер готовил копию, а не записанная в команде ссылка.
    #[test]
    fn start_cli_reports_the_validated_canonical_source_not_the_alias() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(base.join("work/repo")).unwrap();
        fs::create_dir_all(base.join("play")).unwrap();
        std::os::unix::fs::symlink(base.join("work/repo"), base.join("play/alias")).unwrap();
        let alias = base.join("play/alias");
        let validated = under_roots(std::slice::from_ref(&base), &alias).unwrap();
        assert_eq!(validated, base.join("work/repo"));
        let start = StartExecution {
            worktree: Some(canterlot_proto::worker::v1::WorktreeSpec {
                source_workdir: alias.to_string_lossy().into_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            start_cli_source(&start, Some(&validated)),
            validated.to_string_lossy()
        );
        // Ссылку после проверки перенацелили: сообщается всё равно проверенный путь.
        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(base.join("play"), &alias).unwrap();
        assert_eq!(
            start_cli_source(&start, Some(&validated)),
            validated.to_string_lossy()
        );
        // Неизолированный запуск источника не шлёт.
        assert_eq!(start_cli_source(&StartExecution::default(), None), "");
    }

    #[test]
    fn prompt_suggestions_need_the_flag_the_capability_and_an_owner_session() {
        let start = |flag: bool, capability: bool, isolate: bool| StartExecution {
            prompt_suggestions: flag,
            isolate_mcp: isolate,
            capabilities: if capability {
                vec!["pilot_v1".into(), "prompt_suggestions_v1".into()]
            } else {
                vec!["pilot_v1".into()]
            },
            ..Default::default()
        };
        assert!(prompt_suggestions_enabled(&start(true, true, false)));
        assert!(!prompt_suggestions_enabled(&start(false, true, false)));
        assert!(!prompt_suggestions_enabled(&start(true, false, false)));
        assert!(!prompt_suggestions_enabled(&start(true, true, true)));
    }

    #[test]
    fn multiple_choice_root_needs_the_capability_and_an_ordinary_codex_start() {
        let start = |flag: bool, capability: bool, isolate: bool, side: bool| StartExecution {
            harness: "codex".into(),
            multiple_choice_root: flag,
            isolate_mcp: isolate,
            canterlot_mcp: if side { "side".into() } else { String::new() },
            capabilities: if capability {
                vec!["pilot_v1".into(), "codex_multiple_choice_v1".into()]
            } else {
                vec!["pilot_v1".into()]
            },
            ..Default::default()
        };
        assert!(multiple_choice_root(&start(true, true, false, false)));
        assert!(!multiple_choice_root(&start(false, true, false, false)));
        assert!(!multiple_choice_root(&start(true, false, false, false)));
        assert!(!multiple_choice_root(&start(true, true, true, false)));
        assert!(!multiple_choice_root(&start(true, true, false, true)));
        let mut fork = start(true, true, false, false);
        fork.fork_recipe = Some(canterlot_proto::worker::v1::ForkRecipe::default());
        assert!(!multiple_choice_root(&fork));
        let mut other = start(true, true, false, false);
        other.harness = "claude_code".into();
        assert!(!multiple_choice_root(&other));
    }

    #[test]
    fn inline_suggestion_revision_needs_the_capability_and_an_ordinary_start() {
        let start = |revision: u64, capability: bool, isolate: bool, side: bool| StartExecution {
            inline_suggestion_revision: revision,
            isolate_mcp: isolate,
            canterlot_mcp: if side { "side".into() } else { String::new() },
            capabilities: if capability {
                vec!["pilot_v1".into(), "inline_next_v1".into()]
            } else {
                vec!["pilot_v1".into()]
            },
            ..Default::default()
        };
        assert_eq!(inline_suggestion_revision(&start(4, true, false, false)), 4);
        assert_eq!(inline_suggestion_revision(&start(0, true, false, false)), 0);
        assert_eq!(
            inline_suggestion_revision(&start(4, false, false, false)),
            0
        );
        assert_eq!(inline_suggestion_revision(&start(4, true, true, false)), 0);
        assert_eq!(inline_suggestion_revision(&start(4, true, false, true)), 0);
    }

    #[test]
    fn a_start_failure_reason_reaches_the_worker_log() {
        #[derive(Clone, Default)]
        struct Output(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for Output {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let output = Output::default();
        let writer = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_target(false)
            .with_writer(move || writer.clone())
            .finish();
        let id = Uuid::now_v7();
        tracing::subscriber::with_default(subscriber, || log_start_failure(id, "unknown_profile"));
        let log = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("start_failed"), "{log}");
        assert!(log.contains("unknown_profile"), "{log}");
        assert!(log.contains(&id.to_string()), "{log}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_start_failed_diagnostic_is_logged_with_its_reason() {
        #[derive(Clone, Default)]
        struct Output(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for Output {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let id = Uuid::now_v7();
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), id, 1, rx);
        let journal = Uuid::now_v7();
        actor.journal_id = Some(journal);
        let output = Output::default();
        let writer = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_target(false)
            .with_writer(move || writer.clone())
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        actor
            .on_batch(SjBatch {
                journal_id: journal.to_string(),
                records: vec![JournalRecord {
                    seq: 1,
                    body: Some(RecordBody {
                        body: Some(Body::AdapterDiagnostic(AdapterDiagnostic {
                            execution_id: id.to_string(),
                            kind: "start_failed".into(),
                            event_type: "session_create_failed".into(),
                            ..Default::default()
                        })),
                    }),
                }],
            })
            .await
            .unwrap();
        drop(guard);
        let log = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("start_failed"), "{log}");
        assert!(log.contains("session_create_failed"), "{log}");
        assert!(log.contains(&id.to_string()), "{log}");
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_spawn_removes_its_exec_dir_and_socket() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let store = WorkerStore::open(&data).unwrap();
        let id = Uuid::now_v7();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let runtime = root.path().join("runtime");
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(runtime.clone()),
        );
        let exec_dir = data.join("executions").join(id.to_string());
        fs::create_dir_all(&exec_dir).unwrap();
        let socket = runtime.join("canterlot").join(format!("{id}.sock"));
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        let command = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: id.to_string(),
            execution_generation: 1,
            kind: Some(Kind::StartExecution(StartExecution::default())),
        };
        let dir_text = exec_dir.to_string_lossy().into_owned();
        let socket_text = socket.to_string_lossy().into_owned();
        manager
            .shared
            .store
            .call(move |slot| {
                open(slot)?.ownership_mut()?.append(Ownership {
                    execution_id: id.to_string(),
                    exec_dir: dir_text,
                    ipc_socket: socket_text,
                    phase: OwnershipPhase::Spawning as i32,
                    ..Default::default()
                })?;
                Ok(())
            })
            .await
            .unwrap();
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), id, 1, rx);
        actor.exec_dir = Some(exec_dir.clone());
        actor.ipc_socket = Some(socket.clone());
        actor
            .spawn_failed(&command, true, "supervisor_start_failed")
            .await
            .unwrap();
        assert!(!exec_dir.exists(), "a failed spawn leaves no exec dir");
        assert!(!socket.exists(), "a failed spawn leaves no socket");
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn closed_journal_decision_ack_is_persisted_in_cj() {
        let root = tempfile::tempdir().unwrap();
        let mut store = WorkerStore::open(&root.path().join("store")).unwrap();
        let id = Uuid::now_v7();
        let command_id = Uuid::now_v7().to_string();
        let decision = canterlot_proto::worker::v1::DeliverDecision {
            request_id: Uuid::now_v7().to_string(),
            decision_id: Uuid::now_v7().to_string(),
            generation: 1,
            kind: "permission".into(),
            decision_payload_json: br#"{"kind":"permission","behavior":"allow"}"#.to_vec(),
        };
        store
            .accept_command(&Command {
                command_id: command_id.clone(),
                dispatch_attempt: 1,
                execution_id: id.to_string(),
                execution_generation: 1,
                kind: Some(Kind::DeliverDecision(decision.clone())),
            })
            .unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), id, 1, rx);
        actor
            .on_up(up::Msg::DecisionAck(
                canterlot_proto::worker::ipc::DecisionAck {
                    request_id: decision.request_id,
                    decision_id: decision.decision_id,
                    result: "execution_closed".into(),
                },
            ))
            .await
            .unwrap();
        thread.client().call(move |slot| {
            let store = open(slot)?;
            assert!(store.command_state(&command_id)?.unwrap().terminal);
            assert!(store.cj_records_from(1, usize::MAX)?.iter().any(|record|
                matches!(record.body.as_ref().and_then(|b| b.body.as_ref()), Some(Body::DecisionNotApplied(f)) if f.reason == "request_closed")));
            Ok(())
        }).await.unwrap();
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_stored_revoke_uses_the_installed_secret_config_and_never_a_default_dir() {
        use canterlot_proto::worker::v1::{RevokeSecret, SecretDeliver};

        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let conversation = Uuid::now_v7();
        let request = Uuid::now_v7();
        let command = |id: Uuid| Command {
            command_id: id.to_string(),
            dispatch_attempt: 1,
            execution_id: String::new(),
            kind: Some(Kind::RevokeSecret(RevokeSecret {
                request_id: request.to_string(),
                conversation_id: conversation.to_string(),
                up_to: 1,
                reason: "revoked".into(),
                max_expires_at_ms: 1,
            })),
            ..Default::default()
        };
        let revoke = match command(Uuid::now_v7()).kind {
            Some(Kind::RevokeSecret(revoke)) => revoke,
            _ => unreachable!(),
        };
        // Без установленной конфигурации отзыв не трогает файлы и не уходит в
        // каталог по умолчанию: хаб повторит его после установки конфигурации.
        revoke_secret(&manager.shared, &command(Uuid::now_v7()), &revoke)
            .await
            .unwrap();
        thread
            .client()
            .call(|slot| {
                let store = open(slot)?;
                assert!(
                    store.cj_records_from(1, usize::MAX)?.iter().any(|record| {
                        matches!(
                            record.body.as_ref().and_then(|body| body.body.as_ref()),
                            Some(Body::SecretRemoveFailed(fact)) if fact.reason == "invalid"
                        )
                    }),
                    "a missing config is an explicit failure"
                );
                Ok(())
            })
            .await
            .unwrap();

        // С конфигурацией файл создаётся и удаляется именно в названном каталоге.
        let shared_base =
            PathBuf::from("/dev/shm").join(format!("canterlot-revoke-{}", Uuid::now_v7()));
        let config = crate::config::SecretConfig {
            base_dir: Some(shared_base.clone()),
        };
        let written = crate::secret::deliver(
            &config,
            &SecretDeliver {
                request_id: request.to_string(),
                conversation_id: conversation.to_string(),
                value: b"value".to_vec(),
                generation: 1,
                expires_at_ms: crate::secret::FILE_TTL.as_millis() as u64
                    + u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0),
            },
            &HashSet::from([conversation]),
        )
        .unwrap();
        manager.set_secrets(config);
        revoke_secret(&manager.shared, &command(Uuid::now_v7()), &revoke)
            .await
            .unwrap();
        assert!(!written.path.exists(), "the configured file is removed");
        let _ = std::fs::remove_dir_all(&shared_base);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn forget_conversation_removes_only_the_named_records_and_acknowledges() {
        use crate::adapter::{
            InstructionMode,
            codex::{
                multiple_choice::{CONTRACT_VERSION, Registration, RegistrationStore},
                seen::{Seen, SeenStore},
            },
        };
        use canterlot_proto::worker::v1::ForgetConversation;

        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let home = root.path().join("codex-home");
        manager.configure_adapters(
            None,
            Some(crate::config::CodexConfig {
                home_dir: Some(home.clone()),
                ..Default::default()
            }),
            None,
            None,
        );
        let seen = SeenStore::beside_home(&home).unwrap();
        let record = Seen {
            mode: InstructionMode::Owner,
            preset_id: None,
            revision: 1,
            dil_seen: false,
            inline_revision: 0,
        };
        let registrations = RegistrationStore::beside_home(&home).unwrap();
        for id in ["thread-a", "thread-b", "thread-keep"] {
            seen.write(id, &record).unwrap();
            registrations
                .write(&Registration {
                    contract_version: CONTRACT_VERSION,
                    conversation_id: Uuid::now_v7(),
                    thread_id: id.into(),
                    rollout_path_sha256: "a".repeat(64),
                    rollout_store_sha256: "b".repeat(64),
                    rollout_store_dev: 1,
                    rollout_store_ino: 2,
                })
                .unwrap();
        }
        let outside = root.path().join("outside.json");
        std::fs::write(&outside, b"{}").unwrap();
        let request = ForgetConversation {
            thread_ids: vec![
                "thread-a".into(),
                "thread-b".into(),
                "thread-missing".into(),
                "../outside".into(),
            ],
            execution_ids: Vec::new(),
        };
        let command = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 3,
            execution_id: String::new(),
            kind: Some(Kind::ForgetConversation(request.clone())),
            ..Default::default()
        };
        forget_conversation(&manager.shared, &command, &request)
            .await
            .unwrap();
        assert!(seen.read("thread-a").is_none());
        assert!(seen.read("thread-b").is_none());
        assert!(seen.read("thread-keep").is_some(), "unnamed records stay");
        assert!(registrations.read("thread-a").is_none());
        assert!(registrations.read("thread-b").is_none());
        assert!(
            registrations.read("thread-keep").is_some(),
            "unnamed registration records stay"
        );
        assert!(
            outside.exists(),
            "a path-like id never leaves the directory"
        );

        // Повтор той же команды идемпотентен и тоже подтверждается.
        forget_conversation(&manager.shared, &command, &request)
            .await
            .unwrap();
        let id = command.command_id.clone();
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                assert!(store.command_state(&id)?.is_none_or(|state| state.terminal));
                let acks: Vec<_> = store
                    .cj_records_from(1, usize::MAX)?
                    .into_iter()
                    .filter_map(|record| match record.body?.body? {
                        Body::ConversationForgotten(fact) => Some(fact),
                        _ => None,
                    })
                    .collect();
                assert_eq!(acks.len(), 2, "{acks:?}");
                assert_eq!(acks[0].command_id, id);
                assert_eq!(acks[0].dispatch_attempt, 3);
                assert_eq!(acks[0].outcome, "forgotten");
                assert_eq!((acks[0].removed, acks[0].skipped), (4, 2));
                assert_eq!((acks[1].removed, acks[1].skipped), (0, 2));
                Ok(())
            })
            .await
            .unwrap();
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn forget_conversation_drops_only_that_conversations_receipts() {
        use crate::exec::open;
        use canterlot_proto::worker::v1::ForgetConversation;

        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let command = |execution_id: &str| Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: execution_id.into(),
            kind: Some(Kind::CancelInput(CancelInput::default())),
            ..Default::default()
        };
        let forgotten = command("exec-a");
        let kept = command("exec-b");
        let request = ForgetConversation {
            thread_ids: Vec::new(),
            execution_ids: vec!["exec-a".into()],
        };
        let forget = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            kind: Some(Kind::ForgetConversation(request.clone())),
            ..Default::default()
        };
        let commands = vec![forgotten.clone(), kept.clone(), forget.clone()];
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                for command in &commands {
                    store.accept_command(command)?;
                }
                Ok(())
            })
            .await
            .unwrap();

        forget_conversation(&manager.shared, &forget, &request)
            .await
            .unwrap();

        let ids = (
            forgotten.command_id.clone(),
            kept.command_id.clone(),
            forget.command_id.clone(),
        );
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                assert!(store.command_state(&ids.0)?.is_none());
                assert!(store.command_state(&ids.1)?.is_some());
                assert!(store.command_state(&ids.2)?.is_some());
                Ok(())
            })
            .await
            .unwrap();
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_sweeper_removes_an_expired_file_without_a_hub_session() {
        use canterlot_proto::worker::v1::SecretDeliver;

        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let base = PathBuf::from("/dev/shm").join(format!("canterlot-sweep-{}", Uuid::now_v7()));
        let config = crate::config::SecretConfig {
            base_dir: Some(base.clone()),
        };
        let conversation = Uuid::now_v7();
        let request = Uuid::now_v7();
        let written = crate::secret::deliver(
            &config,
            &SecretDeliver {
                request_id: request.to_string(),
                conversation_id: conversation.to_string(),
                value: b"old".to_vec(),
                generation: 1,
                expires_at_ms: u64::try_from(chrono::Utc::now().timestamp_millis())
                    .unwrap_or(0)
                    .saturating_add(60_000),
            },
            &HashSet::from([conversation]),
        )
        .unwrap();
        let manifest = written
            .path
            .parent()
            .unwrap()
            .join(format!("{request}.json"));
        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        raw["expires_at_ms"] = serde_json::json!(1);
        std::fs::write(&manifest, serde_json::to_vec(&raw).unwrap()).unwrap();

        let shared = manager.shared.clone();
        let task = tokio::spawn(crate::secret::run_sweeper(
            config,
            shared.clone(),
            shared.shutdown.clone(),
        ));
        for _ in 0..100 {
            if !written.path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !written.path.exists(),
            "expiry does not wait for the first hub session"
        );
        manager.shutdown().await;
        let _ = task.await;
        drop(shared);
        let _ = std::fs::remove_dir_all(&base);
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn cancel_and_withdraw_of_a_redispatched_fetch_are_local() {
        for cancel_input in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let mut store = WorkerStore::open(&root.path().join("store")).unwrap();
            let id = Uuid::now_v7();
            let cid = Uuid::now_v7();
            let input = Command {
                command_id: cid.to_string(),
                dispatch_attempt: 2,
                execution_id: id.to_string(),
                execution_generation: 1,
                kind: Some(Kind::DeliverInput(DeliverInput::default())),
            };
            let kind = if cancel_input {
                Kind::CancelInput(CancelInput {
                    target_command_id: cid.to_string(),
                    target_dispatch_attempt: 2,
                })
            } else {
                Kind::WithdrawInput(WithdrawInput {
                    target_command_id: cid.to_string(),
                    target_dispatch_attempt: 2,
                })
            };
            let command = Command {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                execution_id: id.to_string(),
                execution_generation: 1,
                kind: Some(kind),
            };
            store.accept_command(&input).unwrap();
            store.accept_command(&command).unwrap();
            let thread = StoreThread::new(store);
            let (relay, _rx) = mpsc::channel(1);
            let manager = ExecutionManager::new_with_runtime_dir(
                ExecutionConfig::default(),
                thread.client(),
                relay,
                Some(root.path().join("runtime")),
            );
            let (_tx, rx) = mpsc::unbounded_channel();
            let mut actor = Actor::new(manager.shared.clone(), id, 1, rx);
            actor.handed.insert((cid, 1));
            let journal = Uuid::now_v7();
            actor.journal_id = Some(journal);
            actor
                .on_batch(SjBatch {
                    journal_id: journal.to_string(),
                    records: vec![JournalRecord {
                        seq: 1,
                        body: Some(RecordBody {
                            body: Some(Body::InputWithdrawn(InputWithdrawn {
                                command_id: cid.to_string(),
                                dispatch_attempt: 1,
                            })),
                        }),
                    }],
                })
                .await
                .unwrap();
            let cancel = CancellationToken::new();
            let token = cancel.clone();
            actor.fetching.insert(
                (cid, 2),
                FetchTask {
                    command: input,
                    references: vec![],
                    cancel,
                    shutdown: CancellationToken::new(),
                    task: tokio::spawn(async move {
                        token.cancelled().await;
                    }),
                },
            );
            actor.on_command(command).await.unwrap();
            assert!(actor.fetching.is_empty());
            assert!(actor.waiting.is_empty());
            thread
                .client()
                .call(move |slot| {
                    let store = open(slot)?;
                    assert!(store.command_state(&cid.to_string())?.unwrap().terminal);
                    assert!(store.cj_records_from(1, usize::MAX)?.iter().any(|r| {
                        match r.body.as_ref().and_then(|b| b.body.as_ref()) {
                            Some(Body::CancelWon(f)) => cancel_input && f.dispatch_attempt == 2,
                            Some(Body::InputWithdrawn(f)) => {
                                !cancel_input && f.dispatch_attempt == 2
                            }
                            _ => false,
                        }
                    }));
                    Ok(())
                })
                .await
                .unwrap();
            drop(actor);
            manager.shutdown().await;
            thread.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn stop_during_ipc_reconnect_cancels_fetch_but_waits_for_delivery() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let mut store = WorkerStore::open(&data).unwrap();
        let id = Uuid::now_v7();
        let cid = Uuid::now_v7();
        let input = Command {
            command_id: cid.to_string(),
            dispatch_attempt: 1,
            execution_id: id.to_string(),
            execution_generation: 1,
            kind: Some(Kind::DeliverInput(DeliverInput::default())),
        };
        let stop = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: id.to_string(),
            execution_generation: 1,
            kind: Some(Kind::StopExecution(Default::default())),
        };
        store.accept_command(&input).unwrap();
        store.accept_command(&stop).unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), id, 1, rx);
        let attachment = Uuid::now_v7();
        let files = Arc::new(AttachmentStore::new(root.path(), 2).unwrap());
        let temporary = root
            .path()
            .join("attachments/.tmp")
            .join(format!("{attachment}.part"));
        fs::write(&temporary, b"partial").unwrap();
        actor.attachments = Some(files);
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        actor.fetching.insert(
            (cid, 1),
            FetchTask {
                command: input,
                references: vec![AttachmentRef {
                    attachment_id: attachment.to_string(),
                    ..Default::default()
                }],
                cancel,
                shutdown: CancellationToken::new(),
                task: tokio::spawn(async move {
                    token.cancelled().await;
                }),
            },
        );
        actor.on_command(stop.clone()).await.unwrap();
        assert!(actor.fetching.is_empty());
        assert!(!temporary.exists());
        assert_eq!(actor.waiting.len(), 1);
        let stop_id = stop.command_id;
        thread
            .client()
            .call(move |slot| {
                assert!(!open(slot)?.command_state(&stop_id)?.unwrap().terminal);
                Ok(())
            })
            .await
            .unwrap();
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn not_found_after_durable_cancel_receipt_is_silent() {
        let root = tempfile::tempdir().unwrap();
        let mut store = WorkerStore::open(&root.path().join("store")).unwrap();
        let id = Uuid::now_v7();
        let cid = Uuid::now_v7();
        let command = Command {
            command_id: cid.to_string(),
            dispatch_attempt: 1,
            execution_id: id.to_string(),
            execution_generation: 1,
            kind: Some(Kind::DeliverInput(DeliverInput::default())),
        };
        store.accept_command_with_pilot(&command, true).unwrap();
        store
            .append_cj_fact(Body::CancelWon(InputCancelWon {
                command_id: cid.to_string(),
                dispatch_attempt: 1,
            }))
            .unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), id, 1, rx);
        actor.fetching.insert(
            (cid, 1),
            FetchTask {
                command,
                references: vec![],
                cancel: CancellationToken::new(),
                shutdown: CancellationToken::new(),
                task: tokio::spawn(async {}),
            },
        );
        actor
            .on_msg(Msg::FetchFinished {
                key: (cid, 1),
                native_link: None,
                files: Err(FetchError::NotFound),
            })
            .await
            .unwrap();
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                assert!(store.command_state(&cid.to_string())?.unwrap().terminal);
                assert!(
                    !store
                        .cj_records_from(1, usize::MAX)?
                        .iter()
                        .any(|r| matches!(
                            r.body.as_ref().and_then(|b| b.body.as_ref()),
                            Some(Body::CommandRejected(_))
                        ))
                );
                Ok(())
            })
            .await
            .unwrap();
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn release_defers_inputs_still_fetching() {
        let root = tempfile::tempdir().unwrap();
        let mut store = WorkerStore::open(&root.path().join("store")).unwrap();
        let id = Uuid::now_v7();
        let cid = Uuid::now_v7();
        let input = Command {
            command_id: cid.to_string(),
            dispatch_attempt: 1,
            execution_id: id.to_string(),
            execution_generation: 1,
            kind: Some(Kind::DeliverInput(DeliverInput::default())),
        };
        store.accept_command_with_pilot(&input, true).unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), id, 1, rx);
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        actor.fetching.insert(
            (cid, 1),
            FetchTask {
                command: input,
                references: vec![],
                cancel,
                shutdown: CancellationToken::new(),
                task: tokio::spawn(async move {
                    token.cancelled().await;
                }),
            },
        );
        actor.release().await.unwrap();
        assert!(actor.fetching.is_empty());
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                assert!(store.command_state(&cid.to_string())?.unwrap().terminal);
                assert!(
                    store
                        .cj_records_from(1, usize::MAX)?
                        .iter()
                        .any(|r| matches!(
                            r.body.as_ref().and_then(|b| b.body.as_ref()),
                            Some(Body::DispatchDeferred(f)) if f.command_id == cid.to_string()
                        ))
                );
                Ok(())
            })
            .await
            .unwrap();
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    /// Сквозной путь освобождения: вручённый в IPC ввод, который сопровождение так и
    /// не подтвердило до настоящего `JournalClosed`, возвращается хабу ровно одним
    /// CJ-фактом, даже если тот же ввод дублируется в waiting, pending и канале;
    /// переданный, погашенный, устаревший/чужой и невручённый факты не получают.
    #[tokio::test]
    async fn release_after_journal_close_defers_only_the_unacknowledged_handed_input() {
        use canterlot_proto::worker::{
            ipc::{Attached, Exited, ReceivedInput},
            v1::{InputAccepted, InputTransmissionStarted, JournalClosed},
        };

        let root = tempfile::tempdir().unwrap();
        let mut store = WorkerStore::open(&root.path().join("store")).unwrap();
        let id = Uuid::now_v7();
        let other = Uuid::now_v7();
        let eligible = Uuid::now_v7();
        let sent = Uuid::now_v7();
        let settled = Uuid::now_v7();
        let stale = Uuid::now_v7();
        let wrong_execution = Uuid::now_v7();
        let wrong_generation = Uuid::now_v7();
        let steer = Uuid::now_v7();
        let unhanded = Uuid::now_v7();
        let deliver = |cid: Uuid, execution: Uuid, generation: u64, attempt: u32| Command {
            command_id: cid.to_string(),
            dispatch_attempt: attempt,
            execution_id: execution.to_string(),
            execution_generation: generation,
            kind: Some(Kind::DeliverInput(DeliverInput::default())),
        };
        for command in [
            deliver(eligible, id, 1, 1),
            deliver(sent, id, 1, 1),
            deliver(settled, id, 1, 1),
            deliver(stale, id, 1, 2),
            deliver(wrong_execution, other, 1, 1),
            deliver(wrong_generation, id, 2, 1),
            deliver(unhanded, id, 1, 1),
            Command {
                command_id: steer.to_string(),
                dispatch_attempt: 1,
                execution_id: id.to_string(),
                execution_generation: 1,
                kind: Some(Kind::SteerInput(Default::default())),
            },
        ] {
            store.accept_command(&command).unwrap();
        }
        let thread = StoreThread::new(store);
        let (relay, _relay_rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let (tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), id, 1, rx);
        for (cid, attempt) in [
            (sent, 1),
            (settled, 1),
            (stale, 1),
            (wrong_execution, 1),
            (wrong_generation, 1),
            (steer, 1),
        ] {
            actor.handed.insert((cid, attempt));
        }
        let eligible_command = deliver(eligible, id, 1, 1);
        actor.waiting.push_back(eligible_command.clone());
        actor
            .pending
            .push_back(Msg::Command(eligible_command.clone()));
        tx.send(Msg::Command(eligible_command)).unwrap();
        let journal = Uuid::now_v7();
        let (actor_end, mut supervisor_end) = tokio::net::UnixStream::pair().unwrap();
        let (read, write) = actor_end.into_split();
        let linked = spawn::Linked {
            read,
            write,
            attached: Attached {
                pid: 0,
                start_ticks: 0,
                sj_journal_id: journal.to_string(),
                last_sj_seq: 0,
                acked_sj_seq: 0,
                received: vec![ReceivedInput {
                    command_id: eligible.to_string(),
                    dispatch_attempt: 1,
                    state: "queued".into(),
                }],
                ipc_capabilities: vec![],
                ..Default::default()
            },
        };
        let execution_dir = root.path().join("exec");
        let record = Ownership {
            execution_id: id.to_string(),
            exec_dir: execution_dir.to_string_lossy().into_owned(),
            ipc_socket: execution_dir
                .join("ipc.sock")
                .to_string_lossy()
                .into_owned(),
            ..Default::default()
        };
        let task = tokio::spawn(actor.run(Start::Reattach(Box::new((linked, record)))));
        let record_body = |body: Body| JournalRecord {
            seq: 0,
            body: Some(RecordBody { body: Some(body) }),
        };
        let mut records = vec![
            record_body(Body::TransmissionStarted(InputTransmissionStarted {
                command_id: sent.to_string(),
                dispatch_attempt: 1,
                machine_time_ms: 1,
            })),
            record_body(Body::InputAccepted(InputAccepted {
                command_id: settled.to_string(),
                dispatch_attempt: 1,
                machine_time_ms: 1,
                fork_cut: None,
            })),
            record_body(Body::JournalClosed(JournalClosed {
                execution_id: id.to_string(),
                generation: 1,
                reason: "user_stop".into(),
            })),
        ];
        for (index, record) in records.iter_mut().enumerate() {
            record.seq = index as u64 + 1;
        }
        write_message(
            &mut supervisor_end,
            &SupervisorToControl {
                msg: Some(up::Msg::SjBatch(SjBatch {
                    journal_id: journal.to_string(),
                    records,
                })),
            },
        )
        .await
        .unwrap();
        tx.send(Msg::SjAck(3)).unwrap();
        write_message(
            &mut supervisor_end,
            &SupervisorToControl {
                msg: Some(up::Msg::Exited(Exited {
                    reason: "user_stop".into(),
                })),
            },
        )
        .await
        .unwrap();
        task.await.unwrap();
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                let records = store.cj_records_from(1, usize::MAX)?;
                let deferred = |cid: Uuid| {
                    records
                        .iter()
                        .filter(|r| {
                            matches!(
                                r.body.as_ref().and_then(|b| b.body.as_ref()),
                                Some(Body::DispatchDeferred(f)) if f.command_id == cid.to_string() && f.dispatch_attempt == 1
                            )
                        })
                        .count()
                };
                assert_eq!(deferred(eligible), 1, "unacknowledged handed input once");
                assert!(
                    store
                        .command_state(&eligible.to_string())?
                        .expect("eligible state")
                        .terminal
                );
                for cid in [sent, settled, wrong_execution, wrong_generation, steer, unhanded] {
                    assert_eq!(deferred(cid), 0, "no defer for {cid}");
                }
                assert_eq!(deferred(stale), 0, "no defer for a stale attempt");
                let sent_state = store
                    .command_state(&sent.to_string())?
                    .expect("sent state");
                assert!(sent_state.transmitted && !sent_state.terminal);
                assert!(
                    store
                        .command_state(&settled.to_string())?
                        .expect("settled state")
                        .terminal
                );
                assert!(
                    !store
                        .command_state(&steer.to_string())?
                        .expect("steer state")
                        .terminal,
                    "steer keeps its own outcome path"
                );
                assert!(
                    !store
                        .command_state(&unhanded.to_string())?
                        .expect("unhanded state")
                        .terminal,
                    "never-handed input is not swept"
                );
                Ok(())
            })
            .await
            .unwrap();
        drop(supervisor_end);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    struct ReattachRig {
        _root: tempfile::TempDir,
        manager: ExecutionManager,
        thread: StoreThread,
        task: tokio::task::JoinHandle<()>,
        tx: mpsc::UnboundedSender<Msg>,
        end: tokio::net::UnixStream,
        relay_rx: mpsc::Receiver<SjRelay>,
        journal: Uuid,
    }

    async fn reattach_rig(command: Command, execution: Uuid) -> ReattachRig {
        use canterlot_proto::worker::ipc::Attached;

        let root = tempfile::tempdir().unwrap();
        let mut store = WorkerStore::open(&root.path().join("store")).unwrap();
        store.accept_command(&command).unwrap();
        let thread = StoreThread::new(store);
        let (relay, relay_rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let (tx, rx) = mpsc::unbounded_channel();
        let actor = Actor::new(manager.shared.clone(), execution, 1, rx);
        let journal = Uuid::now_v7();
        let (actor_end, end) = tokio::net::UnixStream::pair().unwrap();
        let (read, write) = actor_end.into_split();
        let linked = spawn::Linked {
            read,
            write,
            attached: Attached {
                pid: 0,
                start_ticks: 0,
                sj_journal_id: journal.to_string(),
                last_sj_seq: 0,
                acked_sj_seq: 0,
                received: vec![],
                ipc_capabilities: vec![],
                ..Default::default()
            },
        };
        let exec_dir = root.path().join("exec");
        let record = Ownership {
            execution_id: execution.to_string(),
            exec_dir: exec_dir.to_string_lossy().into_owned(),
            ipc_socket: exec_dir.join("ipc.sock").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let task = tokio::spawn(actor.run(Start::Reattach(Box::new((linked, record)))));
        ReattachRig {
            _root: root,
            manager,
            thread,
            task,
            tx,
            end,
            relay_rx,
            journal,
        }
    }

    /// Реальная выдача актора в IPC: читаем сообщение из сокета, ответа не шлём.
    /// После этого ввод только в `handed` актора: waiting/pending/rx пусты,
    /// в `Attached.received` его не было.
    async fn deliver_and_read(
        end: &mut tokio::net::UnixStream,
        tx: &mpsc::UnboundedSender<Msg>,
        command: Command,
    ) {
        use tokio::time::timeout;

        tx.send(Msg::Command(command.clone())).unwrap();
        timeout(Duration::from_secs(30), async {
            loop {
                let message = read_message::<ControlToSupervisor, _>(&mut *end)
                    .await
                    .expect("deliver read");
                if let Some(down::Msg::Deliver(delivered)) = message.msg
                    && delivered
                        .command
                        .as_ref()
                        .is_some_and(|c| c.command_id == command.command_id)
                {
                    return;
                }
            }
        })
        .await
        .expect("actor handed the input over IPC");
    }

    async fn write_batch(end: &mut tokio::net::UnixStream, journal: Uuid, bodies: Vec<Body>) {
        let records = bodies
            .into_iter()
            .enumerate()
            .map(|(index, body)| JournalRecord {
                seq: index as u64 + 1,
                body: Some(RecordBody { body: Some(body) }),
            })
            .collect();
        write_message(
            &mut *end,
            &SupervisorToControl {
                msg: Some(up::Msg::SjBatch(SjBatch {
                    journal_id: journal.to_string(),
                    records,
                })),
            },
        )
        .await
        .unwrap();
    }

    async fn write_exited(end: &mut tokio::net::UnixStream) {
        use canterlot_proto::worker::ipc::Exited;

        write_message(
            &mut *end,
            &SupervisorToControl {
                msg: Some(up::Msg::Exited(Exited {
                    reason: "user_stop".into(),
                })),
            },
        )
        .await
        .unwrap();
    }

    async fn deferred_count(thread: &StoreThread, cid: Uuid) -> usize {
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                Ok(store
                    .cj_records_from(1, usize::MAX)?
                    .iter()
                    .filter(|r| {
                        matches!(
                            r.body.as_ref().and_then(|b| b.body.as_ref()),
                            Some(Body::DispatchDeferred(f)) if f.command_id == cid.to_string() && f.dispatch_attempt == 1
                        )
                    })
                    .count())
            })
            .await
            .unwrap()
    }

    /// Положительный случай именно застрявшего ввода: только `handed`, без дублей
    /// в очередях актора и без восстановления из `Attached`. Подтверждение SJ
    /// шлётся лишь после того, как актор реально переслал пачку (сигнал relay).
    #[tokio::test]
    async fn handed_only_input_is_deferred_after_real_journal_close() {
        use canterlot_proto::worker::v1::JournalClosed;

        let execution = Uuid::now_v7();
        let cid = Uuid::now_v7();
        let command = Command {
            command_id: cid.to_string(),
            dispatch_attempt: 1,
            execution_id: execution.to_string(),
            execution_generation: 1,
            kind: Some(Kind::DeliverInput(DeliverInput::default())),
        };
        let mut rig = reattach_rig(command.clone(), execution).await;
        deliver_and_read(&mut rig.end, &rig.tx, command).await;
        write_batch(
            &mut rig.end,
            rig.journal,
            vec![Body::JournalClosed(JournalClosed {
                execution_id: execution.to_string(),
                generation: 1,
                reason: "user_stop".into(),
            })],
        )
        .await;
        rig.relay_rx.recv().await.expect("batch relayed");
        rig.tx.send(Msg::SjAck(1)).unwrap();
        write_exited(&mut rig.end).await;
        rig.task.await.unwrap();
        assert_eq!(deferred_count(&rig.thread, cid).await, 1);
        rig.manager.shutdown().await;
        rig.thread.close().await.unwrap();
    }

    /// Без настоящего закрытия своего журнала (нет `JournalClosed` или закрытие
    /// чужого исполнения/поколения) тот же вручённый ввод не возвращается:
    /// запасной `closed_seq` из `Exited` доказательством отсутствия передачи не служит.
    #[tokio::test]
    async fn handed_only_input_without_bound_journal_close_is_not_deferred() {
        use canterlot_proto::worker::v1::{ExecutionState, JournalClosed};

        for wrong_binding in [false, true] {
            let execution = Uuid::now_v7();
            let cid = Uuid::now_v7();
            let command = Command {
                command_id: cid.to_string(),
                dispatch_attempt: 1,
                execution_id: execution.to_string(),
                execution_generation: 1,
                kind: Some(Kind::DeliverInput(DeliverInput::default())),
            };
            let mut rig = reattach_rig(command.clone(), execution).await;
            deliver_and_read(&mut rig.end, &rig.tx, command).await;
            let body = if wrong_binding {
                Body::JournalClosed(JournalClosed {
                    execution_id: Uuid::now_v7().to_string(),
                    generation: 1,
                    reason: "user_stop".into(),
                })
            } else {
                Body::ExecutionState(ExecutionState {
                    execution_id: execution.to_string(),
                    generation: 1,
                    state: "stopped".into(),
                    outcome: "user_stop".into(),
                    ..Default::default()
                })
            };
            write_batch(&mut rig.end, rig.journal, vec![body]).await;
            rig.relay_rx.recv().await.expect("batch relayed");
            rig.tx.send(Msg::SjAck(1)).unwrap();
            write_exited(&mut rig.end).await;
            rig.task.await.unwrap();
            assert_eq!(
                deferred_count(&rig.thread, cid).await,
                0,
                "wrong_binding={wrong_binding}"
            );
            rig.manager.shutdown().await;
            rig.thread.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn cancel_lost_releases_pending_delivery() {
        let root = tempfile::tempdir().unwrap();
        let mut store = WorkerStore::open(&root.path().join("store")).unwrap();
        let id = Uuid::now_v7();
        let cid = Uuid::now_v7().to_string();
        store
            .accept_command(&Command {
                command_id: cid.clone(),
                dispatch_attempt: 1,
                execution_id: id.to_string(),
                execution_generation: 1,
                kind: Some(Kind::DeliverInput(DeliverInput::default())),
            })
            .unwrap();
        assert!(!store.command_state(&cid).unwrap().unwrap().terminal);
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), id, 1, rx);
        let journal = Uuid::now_v7();
        actor.journal_id = Some(journal);
        actor
            .on_batch(SjBatch {
                journal_id: journal.to_string(),
                records: vec![JournalRecord {
                    seq: 1,
                    body: Some(RecordBody {
                        body: Some(Body::CancelLost(InputCancelLost {
                            command_id: cid.clone(),
                            dispatch_attempt: 1,
                            reason: "transmission_started".into(),
                        })),
                    }),
                }],
            })
            .await
            .unwrap();
        assert!(
            thread
                .call(move |store| Ok(open(store)?.command_state(&cid)?.unwrap().terminal))
                .await
                .unwrap()
        );
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    fn age_tree(path: &Path) {
        let old = SystemTime::now() - Duration::from_secs(8 * 3600);
        fs::File::open(path).unwrap().set_modified(old).unwrap();
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                age_tree(&entry.path());
            }
        }
    }

    #[tokio::test]
    async fn gc_keeps_build_when_ownership_appears_after_listing() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let store = WorkerStore::open(&data).unwrap();
        let conversation = Uuid::now_v7();
        let worktree = data.join("worktrees").join(conversation.to_string());
        fs::create_dir_all(worktree.join("target/debug")).unwrap();
        fs::write(
            worktree.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        fs::write(worktree.join("target/debug/old"), "old").unwrap();
        age_tree(&worktree.join("target"));

        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let client = thread.client();
        *BEFORE_RECHECK.lock().unwrap() = Some(std::sync::Arc::new(move |_| {
            let client = client.clone();
            Box::pin(async move {
                client
                    .call(move |slot| {
                        open(slot)?.ownership_mut()?.append(Ownership {
                            execution_id: Uuid::now_v7().to_string(),
                            conversation_id: conversation.to_string(),
                            phase: OwnershipPhase::Attached as i32,
                            ..Default::default()
                        })?;
                        Ok(())
                    })
                    .await
                    .unwrap();
            })
        }));
        super::gc_worktrees(&manager.shared).await.unwrap();
        *BEFORE_RECHECK.lock().unwrap() = None;
        assert!(worktree.join("target/debug/old").exists());
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    fn gc_manager(root: &Path, thread: &StoreThread) -> ExecutionManager {
        let (relay, _rx) = mpsc::channel(1);
        ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.join("runtime")),
        )
    }

    fn gc_tree(data: &Path, conversation: Uuid) -> std::path::PathBuf {
        let worktree = data.join("worktrees").join(conversation.to_string());
        let target = worktree.join("target");
        fs::create_dir_all(target.join("debug/deps")).unwrap();
        fs::write(
            target.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        fs::create_dir_all(target.join("debug/incremental/crate-1")).unwrap();
        fs::create_dir_all(target.join("lint/debug")).unwrap();
        fs::write(target.join("debug/.cargo-lock"), "").unwrap();
        fs::write(target.join("debug/deps/libkeep.rlib"), "keep").unwrap();
        fs::write(target.join("debug/incremental/crate-1/q"), "q").unwrap();
        age_tree(&target);
        worktree
    }

    async fn attach(thread: &StoreThread, conversation: Uuid) {
        thread
            .client()
            .call(move |slot| {
                open(slot)?.ownership_mut()?.append(Ownership {
                    execution_id: Uuid::now_v7().to_string(),
                    conversation_id: conversation.to_string(),
                    phase: OwnershipPhase::Attached as i32,
                    ..Default::default()
                })?;
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn gc_grades_live_idle_and_released_worktrees() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let store = WorkerStore::open(&data).unwrap();
        let live = Uuid::now_v7();
        let released = Uuid::now_v7();
        let live_tree = gc_tree(&data, live);
        let released_tree = gc_tree(&data, released);
        // Остаток прерванной уборки исчезает на следующем проходе.
        let leftover = data.join("worktrees/.gc/old-batch");
        fs::create_dir_all(&leftover).unwrap();
        let thread = StoreThread::new(store);
        attach(&thread, live).await;
        let manager = gc_manager(root.path(), &thread);
        super::gc_worktrees(&manager.shared).await.unwrap();

        assert!(live_tree.join("target/debug/deps/libkeep.rlib").exists());
        assert!(!live_tree.join("target/debug/incremental").exists());
        assert!(!live_tree.join("target/lint").exists());
        assert!(!released_tree.join("target").exists());
        assert!(!leftover.exists());
        assert_eq!(fs::read_dir(data.join("worktrees/.gc")).unwrap().count(), 0);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn gc_skips_a_build_that_starts_during_the_pass() {
        use rustix::fs::{FlockOperation, flock};
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let store = WorkerStore::open(&data).unwrap();
        let conversation = Uuid::now_v7();
        let worktree = gc_tree(&data, conversation);
        let thread = StoreThread::new(store);
        let manager = gc_manager(root.path(), &thread);
        // Между перечислением и перепроверкой cargo взял замок сборки.
        let held: std::sync::Arc<std::sync::Mutex<Option<fs::File>>> = Default::default();
        let slot = held.clone();
        let lock = worktree.join("target/debug/.cargo-lock");
        *BEFORE_RECHECK.lock().unwrap() = Some(std::sync::Arc::new(move |_| {
            let file = fs::File::open(&lock).unwrap();
            flock(&file, FlockOperation::LockExclusive).unwrap();
            *slot.lock().unwrap() = Some(file);
            Box::pin(async {})
        }));
        super::gc_worktrees(&manager.shared).await.unwrap();
        *BEFORE_RECHECK.lock().unwrap() = None;
        assert!(worktree.join("target/debug/incremental/crate-1/q").exists());
        assert!(worktree.join("target/lint").exists());
        drop(held.lock().unwrap().take());
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn gc_continues_when_one_candidate_cannot_be_staged() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let store = WorkerStore::open(&data).unwrap();
        let first = Uuid::now_v7();
        let second = Uuid::now_v7();
        let first_tree = gc_tree(&data, first);
        let second_tree = gc_tree(&data, second);
        let thread = StoreThread::new(store);
        let manager = gc_manager(root.path(), &thread);

        // Первый же кандидат получает родителя без права записи: переименование
        // `target` в корзину падает с EACCES, как у сборки, созданной root.
        let failed: std::sync::Arc<std::sync::Mutex<Option<std::path::PathBuf>>> =
            Default::default();
        let slot = failed.clone();
        let worktrees = data.join("worktrees");
        *BEFORE_RECHECK.lock().unwrap() = Some(std::sync::Arc::new(move |key| {
            let worktree = worktrees.join(key);
            let slot = slot.clone();
            Box::pin(async move {
                if slot.lock().unwrap().is_none() {
                    fs::set_permissions(&worktree, fs::Permissions::from_mode(0o555)).unwrap();
                    *slot.lock().unwrap() = Some(worktree);
                }
            })
        }));
        super::gc_worktrees(&manager.shared).await.unwrap();
        *BEFORE_RECHECK.lock().unwrap() = None;
        let failed_tree = failed.lock().unwrap().take().unwrap();
        fs::set_permissions(&failed_tree, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            failed_tree.join("target").exists(),
            "the candidate that could not be staged stays"
        );
        let other = if failed_tree == first_tree {
            &second_tree
        } else {
            &first_tree
        };
        assert!(
            !other.join("target").exists(),
            "the pass still collects the next candidate"
        );
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn startup_verify_survives_a_gc_filesystem_error() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let store = WorkerStore::open(&data).unwrap();
        let worktree = gc_tree(&data, Uuid::now_v7());
        let thread = StoreThread::new(store);
        let manager = gc_manager(root.path(), &thread);
        fs::set_permissions(&worktree, fs::Permissions::from_mode(0o555)).unwrap();

        manager.startup_verify().await.unwrap();

        fs::set_permissions(&worktree, fs::Permissions::from_mode(0o755)).unwrap();
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn sweep_keeps_socket_when_ownership_appears_after_listing() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let store = WorkerStore::open(&data).unwrap();
        let id = Uuid::now_v7();
        let runtime = root.path().join("runtime");
        let sockets = runtime.join("canterlot");
        fs::create_dir_all(&sockets).unwrap();
        let socket = sockets.join(format!("{id}.sock"));
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());

        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(runtime.clone()),
        );
        let client = thread.client();
        let hook_socket = socket.clone();
        *BEFORE_RECHECK.lock().unwrap() = Some(std::sync::Arc::new(move |_| {
            let client = client.clone();
            let socket = hook_socket.clone();
            Box::pin(async move {
                client
                    .call(move |slot| {
                        open(slot)?.ownership_mut()?.append(Ownership {
                            execution_id: id.to_string(),
                            ipc_socket: socket.to_string_lossy().into_owned(),
                            phase: OwnershipPhase::Attached as i32,
                            ..Default::default()
                        })?;
                        Ok(())
                    })
                    .await
                    .unwrap();
            })
        }));
        super::sweep_runtime(&manager.shared).await.unwrap();
        *BEFORE_RECHECK.lock().unwrap() = None;
        assert!(socket.exists());
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn sweep_keeps_execution_when_ownership_appears_after_listing() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let store = WorkerStore::open(&data).unwrap();
        let id = Uuid::now_v7();
        let exec_dir = data.join("executions").join(id.to_string());
        fs::create_dir_all(&exec_dir).unwrap();
        age_tree(&exec_dir);

        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let client = thread.client();
        *BEFORE_RECHECK.lock().unwrap() = Some(std::sync::Arc::new(move |_| {
            let client = client.clone();
            Box::pin(async move {
                client
                    .call(move |slot| {
                        open(slot)?.ownership_mut()?.append(Ownership {
                            execution_id: id.to_string(),
                            phase: OwnershipPhase::Attached as i32,
                            ..Default::default()
                        })?;
                        Ok(())
                    })
                    .await
                    .unwrap();
            })
        }));
        super::sweep_runtime(&manager.shared).await.unwrap();
        *BEFORE_RECHECK.lock().unwrap() = None;
        assert!(exec_dir.exists());
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn sweep_keeps_execution_that_has_a_starting_actor() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let store = WorkerStore::open(&data).unwrap();
        let id = Uuid::now_v7();
        let exec_dir = data.join("executions").join(id.to_string());
        fs::create_dir_all(&exec_dir).unwrap();
        age_tree(&exec_dir);
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        // Актор уже зарегистрирован, а запись о владении ещё не успела появиться:
        // это запуск в процессе подготовки, а не брошенный каталог.
        let (tx, _rx) = mpsc::unbounded_channel();
        manager.shared.actors.lock().unwrap().insert(id, tx);
        super::sweep_runtime(&manager.shared).await.unwrap();
        assert!(exec_dir.exists(), "a starting actor keeps its exec dir");
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn share_without_block_id_is_refused_to_the_agent() {
        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        let id = Uuid::now_v7();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), id, 1, rx);
        actor.exec_dir = Some(root.path().to_owned());
        let (self_tx, mut self_rx) = mpsc::unbounded_channel();
        manager.shared.actors.lock().unwrap().insert(id, self_tx);
        for block_id in [String::new(), Uuid::nil().to_string()] {
            let share_id = Uuid::now_v7();
            actor
                .on_up(up::Msg::ShareUpload(
                    canterlot_proto::worker::ipc::ShareUpload {
                        share_id: share_id.to_string(),
                        call_id: Uuid::now_v7().to_string(),
                        name: "doc.txt".into(),
                        title: String::new(),
                        note: String::new(),
                        mime: "text/plain".into(),
                        size: 6,
                        sha256: "e".repeat(64),
                        width: 0,
                        height: 0,
                        block_id,
                    },
                ))
                .await
                .unwrap();
            assert!(actor.uploads.is_empty(), "nothing is uploaded");
            match self_rx.try_recv().expect("refusal") {
                Msg::ShareFinished {
                    share_id: refused,
                    result: Err(error),
                } => {
                    assert_eq!(refused, share_id);
                    assert_eq!(error.reason(), "share_block_missing");
                }
                _ => panic!("a share without a block id must be refused"),
            }
        }
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn share_cancel_aborts_the_upload_task() {
        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        let id = Uuid::now_v7();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), id, 1, rx);
        let share_id = Uuid::now_v7();
        actor.uploads.insert(
            share_id,
            MediaTask(tokio::spawn(std::future::pending::<()>())),
        );
        actor
            .on_up(up::Msg::ShareCancel(
                canterlot_proto::worker::ipc::ShareCancel {
                    share_id: share_id.to_string(),
                },
            ))
            .await
            .unwrap();
        assert!(
            actor.uploads.is_empty(),
            "the worker upload task is cancelled"
        );
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_start_on_an_unwritable_data_dir_is_rejected_before_creating_anything() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let data = root.path().join("data");
        fs::create_dir(&data).unwrap();
        manager.shared.data_dir.set(data.clone()).unwrap();
        fs::set_permissions(&data, fs::Permissions::from_mode(0o500)).unwrap();
        let id = Uuid::now_v7();
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), id, 1, rx);
        let start = StartExecution::default();
        let spawned = actor
            .spawn_sequence(SpawnRequest {
                command: Command {
                    command_id: Uuid::now_v7().to_string(),
                    dispatch_attempt: 1,
                    execution_id: id.to_string(),
                    execution_generation: 1,
                    kind: Some(Kind::StartExecution(start.clone())),
                },
                start,
                workdir: root.path().join("workdir"),
                source: None,
                conversation_id: Uuid::now_v7(),
                named: None,
                native: None,
            })
            .await
            .unwrap();
        fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!spawned);
        assert!(!data.join("executions").exists());
        assert!(fs::read_dir(&data).unwrap().flatten().all(|entry| {
            !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".storage-probe-")
        }));
        let rejected = thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                Ok(store.cj_records_from(1, usize::MAX)?.into_iter().find_map(
                    |record| match record.body.and_then(|body| body.body) {
                        Some(Body::CommandRejected(fact)) => Some(fact.reason),
                        _ => None,
                    },
                ))
            })
            .await
            .unwrap();
        assert_eq!(rejected.as_deref(), Some("storage_unavailable"));
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn guarded_commands_are_refused_by_route_without_reaching_an_actor() {
        use canterlot_proto::worker::v1::{GuardedInput, GuardedStart, NativeChildBinding};
        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let execution = Uuid::now_v7();
        let binding = || NativeChildBinding {
            child_conversation_id: Uuid::now_v7().to_string(),
            recipe_sha256: vec![1; 32],
            payload_sha256: vec![2; 32],
        };
        for kind in [
            Kind::GuardedStart(GuardedStart {
                binding: Some(binding()),
                start: Some(StartExecution::default()),
            }),
            Kind::GuardedInput(GuardedInput {
                binding: Some(binding()),
                input: Some(DeliverInput::default()),
            }),
        ] {
            let command = Command {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                execution_id: execution.to_string(),
                execution_generation: 1,
                kind: Some(kind),
            };
            manager
                .handle(command.clone(), crate::store::Accept::Stored { cj_seq: 0 })
                .await
                .unwrap();
            assert!(
                !manager
                    .shared
                    .actors
                    .lock()
                    .expect("actors lock")
                    .contains_key(&execution),
                "no actor is created for a guarded command"
            );
            let command_id = command.command_id.clone();
            let (rejected, last_seq) = thread
                .client()
                .call(move |slot| {
                    let store = open(slot)?;
                    let rejected = store.cj_records_from(1, usize::MAX)?.iter().any(|record| {
                        matches!(
                            record.body.as_ref().and_then(|b| b.body.as_ref()),
                            Some(Body::CommandRejected(fact))
                                if fact.command_id == command_id
                                    && fact.dispatch_attempt == 1
                                    && fact.reason == "unsupported_command"
                        )
                    });
                    Ok((rejected, store.cj_cursor()?.last_seq))
                })
                .await
                .unwrap();
            assert!(rejected, "route answers a guarded command as unsupported");
            // Дубликат уже погашенной команды маршрут не трогает вовсе.
            manager
                .handle(command, crate::store::Accept::Duplicate)
                .await
                .unwrap();
            let after = thread
                .client()
                .call(move |slot| Ok(open(slot)?.cj_cursor()?.last_seq))
                .await
                .unwrap();
            assert_eq!(after, last_seq);
        }
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    async fn catalog_environment() -> (
        tempfile::TempDir,
        StoreThread,
        ExecutionManager,
        mpsc::Receiver<SjRelay>,
    ) {
        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        let thread = StoreThread::new(store);
        let (relay, relay_rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        (root, thread, manager, relay_rx)
    }

    pub(super) fn catalog_execution(
        shared: &Arc<Shared>,
        id: Uuid,
        conversation: Uuid,
        generation: u64,
    ) {
        shared.infos.lock().expect("infos lock").insert(
            id,
            ExecInfo {
                conversation_id: conversation,
                generation,
                state: "running".into(),
                outcome: String::new(),
                attached: true,
                attachment_epoch: 0,
                sj_journal_id: None,
                last_seq: 0,
                acked_seq: 0,
                retired: false,
                cj_terminal_seq: None,
                native_conversation_id: None,
                lost_journal: false,
            },
        );
    }

    fn spawn_catalog_actor(
        shared: Arc<Shared>,
        id: Uuid,
        generation: u64,
        advertised: bool,
    ) -> (tokio::net::UnixStream, tokio::task::JoinHandle<()>) {
        let caps: &[&str] = if advertised {
            &[IPC_CAP_SESSION_CATALOG_CODEX_V1]
        } else {
            &[]
        };
        spawn_catalog_actor_caps(shared, id, generation, caps)
    }

    fn spawn_catalog_actor_caps(
        shared: Arc<Shared>,
        id: Uuid,
        generation: u64,
        caps: &[&str],
    ) -> (tokio::net::UnixStream, tokio::task::JoinHandle<()>) {
        let (local, peer) = tokio::net::UnixStream::pair().unwrap();
        let (read, write) = local.into_split();
        let (sender, receiver) = mpsc::unbounded_channel();
        let mut actor = Actor::new(shared.clone(), id, generation, receiver);
        actor.link = Some(Link {
            write,
            up_rx: start_reader(read, None),
        });
        for cap in caps {
            actor.ipc_caps.insert((*cap).to_owned());
        }
        shared
            .actors
            .lock()
            .expect("actors lock")
            .insert(id, sender);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    message = actor.rx.recv() => match message {
                        Some(message) => {
                            if actor.on_msg(message).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    },
                    up = recv_up(&mut actor.link) => match up {
                        #[cfg(feature = "test-seams")]
                        Some(Up::Observation(response)) => actor.finish_observation(*response),
                        Some(Up::Msg(message)) => {
                            if actor.on_up(message).await.is_err() {
                                break;
                            }
                        }
                        Some(Up::ProbeReply(original, reply, _permit)) => actor.on_native_probe_reply(original, reply),
                        Some(Up::Eof) | None => actor.link_lost(),
                    },
                }
            }
        });
        (peer, task)
    }

    fn catalog_request(
        execution: Uuid,
        conversation: Uuid,
        generation: u64,
    ) -> RequestSessionCatalog {
        RequestSessionCatalog {
            request_id: Uuid::now_v7().to_string(),
            conversation_id: conversation.to_string(),
            execution_id: execution.to_string(),
            execution_generation: generation,
            harness: "codex".into(),
        }
    }

    fn catalog_binding(
        manager: &ExecutionManager,
        request: &RequestSessionCatalog,
    ) -> SessionCatalogBinding {
        manager
            .session_catalog_binding(request)
            .expect("catalog execution is live")
    }

    fn catalog_entry(name: &str) -> canterlot_proto::worker::v1::SessionCatalogEntry {
        canterlot_proto::worker::v1::SessionCatalogEntry {
            selection_id: Uuid::now_v7().to_string(),
            kind: canterlot_proto::worker::v1::SessionCatalogEntryKind::CodexProjectSkill as i32,
            name: name.into(),
        }
    }

    fn catalog_reply(
        request: &RequestSessionCatalog,
        entries: Vec<canterlot_proto::worker::v1::SessionCatalogEntry>,
    ) -> SessionCatalogReply {
        SessionCatalogReply {
            request: Some(request.clone()),
            status: canterlot_proto::worker::v1::SessionCatalogStatus::Ready as i32,
            snapshot_id: Uuid::now_v7().to_string(),
            entries,
        }
    }

    async fn read_catalog_down(peer: &mut tokio::net::UnixStream) -> down::Msg {
        let message: ControlToSupervisor = tokio::time::timeout(
            Duration::from_secs(5),
            read_message::<ControlToSupervisor, _>(peer),
        )
        .await
        .expect("session catalog request deadline")
        .expect("session catalog request frame");
        message.msg.expect("session catalog request message")
    }

    async fn write_catalog_up(peer: &mut tokio::net::UnixStream, message: up::Msg) {
        write_message(peer, &SupervisorToControl { msg: Some(message) })
            .await
            .expect("session catalog reply frame");
    }

    #[tokio::test]
    async fn session_catalog_goes_through_the_actor_and_leaves_journals_untouched() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        let generation = 4;
        catalog_execution(&manager.shared, id, conversation, generation);
        let (mut peer, actor) = spawn_catalog_actor(manager.shared.clone(), id, generation, true);
        let request = catalog_request(id, conversation, generation);
        let binding = catalog_binding(&manager, &request);
        let call = tokio::spawn({
            let request = request.clone();
            async move {
                manager
                    .request_session_catalog(
                        request,
                        binding,
                        crate::exec::session_catalog_deadline(Duration::from_secs(5)),
                    )
                    .await
            }
        });
        let down::Msg::RequestSessionCatalog(sent) = read_catalog_down(&mut peer).await else {
            panic!("session catalog request is not forwarded");
        };
        assert_eq!(sent, request);
        write_catalog_up(
            &mut peer,
            up::Msg::SessionCatalog(catalog_reply(&request, vec![catalog_entry("review")])),
        )
        .await;
        let reply = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("session catalog reply deadline")
            .expect("session catalog task");
        assert_eq!(reply.request, Some(request));
        assert_eq!(
            reply.status,
            canterlot_proto::worker::v1::SessionCatalogStatus::Ready as i32
        );
        assert_eq!(reply.entries.len(), 1);
        assert_eq!(reply.entries[0].name, "review");
        // Каталог не является командой и не оставляет следов ни в одном журнале.
        thread
            .client()
            .call(|slot| {
                let store = open(slot)?;
                assert!(store.cj_records_from(1, usize::MAX)?.is_empty());
                assert!(store.stored_commands()?.is_empty());
                Ok(())
            })
            .await
            .unwrap();
        actor.abort();
        drop(peer);
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_keeps_waiting_after_foreign_or_malformed_replies() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        let generation = 2;
        catalog_execution(&manager.shared, id, conversation, generation);
        let (mut peer, actor) = spawn_catalog_actor(manager.shared.clone(), id, generation, true);
        let request = catalog_request(id, conversation, generation);
        let binding = catalog_binding(&manager, &request);
        let call = tokio::spawn({
            let request = request.clone();
            async move {
                manager
                    .request_session_catalog(
                        request,
                        binding,
                        crate::exec::session_catalog_deadline(Duration::from_secs(5)),
                    )
                    .await
            }
        });
        let down::Msg::RequestSessionCatalog(_) = read_catalog_down(&mut peer).await else {
            panic!("session catalog request is not forwarded");
        };
        write_catalog_up(
            &mut peer,
            up::Msg::GoNativeInputReadinessReply(Default::default()),
        )
        .await;
        let mut foreign = catalog_reply(&request, vec![catalog_entry("alpha")]);
        foreign.request.as_mut().unwrap().request_id = Uuid::now_v7().to_string();
        write_catalog_up(&mut peer, up::Msg::SessionCatalog(foreign)).await;
        let mut broken = catalog_reply(&request, vec![catalog_entry("alpha")]);
        broken.snapshot_id = Uuid::nil().to_string();
        write_catalog_up(&mut peer, up::Msg::SessionCatalog(broken)).await;
        let many = catalog_reply(&request, (0..257).map(|_| catalog_entry("alpha")).collect());
        write_catalog_up(&mut peer, up::Msg::SessionCatalog(many)).await;
        let mut wrong_harness = catalog_reply(&request, vec![catalog_entry("alpha")]);
        wrong_harness.request.as_mut().unwrap().harness = "claude_code".into();
        write_catalog_up(&mut peer, up::Msg::SessionCatalog(wrong_harness)).await;
        let good = catalog_reply(&request, vec![catalog_entry("review")]);
        write_catalog_up(&mut peer, up::Msg::SessionCatalog(good.clone())).await;
        // Повтор верного ответа ничего не закрывает и не паникует: ожидание уже снято.
        write_catalog_up(&mut peer, up::Msg::SessionCatalog(good)).await;
        let reply = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("session catalog reply deadline")
            .expect("session catalog task");
        assert_eq!(reply.entries.len(), 1);
        assert_eq!(reply.entries[0].name, "review");
        actor.abort();
        drop(peer);
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_without_supervisor_capability_never_reaches_ipc() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        let generation = 3;
        catalog_execution(&manager.shared, id, conversation, generation);
        // Старое сопровождение без списка возможностей: путь по выпуску для
        // каталога ничего не доказывает, поэтому запрос не уходит.
        let (mut peer, actor) = spawn_catalog_actor(manager.shared.clone(), id, generation, false);
        let request = catalog_request(id, conversation, generation);
        let binding = catalog_binding(&manager, &request);
        let reply = manager
            .request_session_catalog(
                request,
                binding,
                crate::exec::session_catalog_deadline(Duration::from_secs(1)),
            )
            .await;
        assert_eq!(
            reply.status,
            canterlot_proto::worker::v1::SessionCatalogStatus::Unavailable as i32
        );
        let silence = tokio::time::timeout(
            Duration::from_millis(50),
            read_message::<ControlToSupervisor, _>(&mut peer),
        )
        .await;
        assert!(
            silence.is_err(),
            "legacy supervisor receives no catalog frame"
        );
        actor.abort();
        drop(peer);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_pi_never_reaches_codex_only_supervisor() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        let generation = 3;
        catalog_execution(&manager.shared, id, conversation, generation);
        // Сопровождение объявило только возможность Codex: запрос Pi не уходит,
        // а старому читателю кадр с новым видом строки не достаётся вовсе.
        let (mut peer, actor) = spawn_catalog_actor_caps(
            manager.shared.clone(),
            id,
            generation,
            &[IPC_CAP_SESSION_CATALOG_CODEX_V1],
        );
        let mut request = catalog_request(id, conversation, generation);
        request.harness = "pi".into();
        let binding = catalog_binding(&manager, &request);
        let reply = manager
            .request_session_catalog(
                request,
                binding,
                crate::exec::session_catalog_deadline(Duration::from_secs(1)),
            )
            .await;
        assert_eq!(
            reply.status,
            canterlot_proto::worker::v1::SessionCatalogStatus::Unavailable as i32
        );
        let silence = tokio::time::timeout(
            Duration::from_millis(50),
            read_message::<ControlToSupervisor, _>(&mut peer),
        )
        .await;
        assert!(
            silence.is_err(),
            "pi frame must not reach a codex-only supervisor"
        );
        actor.abort();
        drop(peer);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_pi_capability_forwards_but_codex_kind_is_refused() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        let generation = 4;
        catalog_execution(&manager.shared, id, conversation, generation);
        let (mut peer, actor) = spawn_catalog_actor_caps(
            manager.shared.clone(),
            id,
            generation,
            &[IPC_CAP_SESSION_CATALOG_PI_V1],
        );
        let mut request = catalog_request(id, conversation, generation);
        request.harness = "pi".into();
        let binding = catalog_binding(&manager, &request);
        let call = tokio::spawn({
            let request = request.clone();
            async move {
                manager
                    .request_session_catalog(
                        request,
                        binding,
                        crate::exec::session_catalog_deadline(Duration::from_secs(5)),
                    )
                    .await
            }
        });
        let down::Msg::RequestSessionCatalog(sent) = read_catalog_down(&mut peer).await else {
            panic!("pi catalog request is not forwarded");
        };
        assert_eq!(sent, request);
        // Вид строки Codex в ответе Pi не принимается: ожидание продолжается,
        // и проходит только ответ с видом Pi.
        write_catalog_up(
            &mut peer,
            up::Msg::SessionCatalog(catalog_reply(&request, vec![catalog_entry("review")])),
        )
        .await;
        let pi_entry = canterlot_proto::worker::v1::SessionCatalogEntry {
            selection_id: Uuid::now_v7().to_string(),
            kind: canterlot_proto::worker::v1::SessionCatalogEntryKind::PiProjectSkill as i32,
            name: "triage".into(),
        };
        write_catalog_up(
            &mut peer,
            up::Msg::SessionCatalog(catalog_reply(&request, vec![pi_entry])),
        )
        .await;
        let reply = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("session catalog reply deadline")
            .expect("session catalog task");
        assert_eq!(
            reply.status,
            canterlot_proto::worker::v1::SessionCatalogStatus::Ready as i32
        );
        assert_eq!(reply.entries.len(), 1);
        assert_eq!(reply.entries[0].name, "triage");
        actor.abort();
        drop(peer);
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_opencode_capability_forwards_but_codex_kind_is_refused() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        let generation = 4;
        catalog_execution(&manager.shared, id, conversation, generation);
        let (mut peer, actor) = spawn_catalog_actor_caps(
            manager.shared.clone(),
            id,
            generation,
            &[IPC_CAP_SESSION_CATALOG_OPENCODE_V1],
        );
        let mut request = catalog_request(id, conversation, generation);
        request.harness = "opencode".into();
        let binding = catalog_binding(&manager, &request);
        let call = tokio::spawn({
            let request = request.clone();
            async move {
                manager
                    .request_session_catalog(
                        request,
                        binding,
                        crate::exec::session_catalog_deadline(Duration::from_secs(5)),
                    )
                    .await
            }
        });
        let down::Msg::RequestSessionCatalog(sent) = read_catalog_down(&mut peer).await else {
            panic!("opencode catalog request is not forwarded");
        };
        assert_eq!(sent, request);
        write_catalog_up(
            &mut peer,
            up::Msg::SessionCatalog(catalog_reply(&request, vec![catalog_entry("review")])),
        )
        .await;
        let opencode_entry = canterlot_proto::worker::v1::SessionCatalogEntry {
            selection_id: Uuid::now_v7().to_string(),
            kind: canterlot_proto::worker::v1::SessionCatalogEntryKind::OpencodeProjectSkill as i32,
            name: "deploy".into(),
        };
        write_catalog_up(
            &mut peer,
            up::Msg::SessionCatalog(catalog_reply(&request, vec![opencode_entry])),
        )
        .await;
        let reply = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("session catalog reply deadline")
            .expect("session catalog task");
        assert_eq!(
            reply.status,
            canterlot_proto::worker::v1::SessionCatalogStatus::Ready as i32
        );
        assert_eq!(reply.entries.len(), 1);
        assert_eq!(reply.entries[0].name, "deploy");
        actor.abort();
        drop(peer);
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_opencode_never_reaches_non_opencode_supervisor() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        let generation = 3;
        catalog_execution(&manager.shared, id, conversation, generation);
        let (mut peer, actor) = spawn_catalog_actor_caps(
            manager.shared.clone(),
            id,
            generation,
            &[
                IPC_CAP_SESSION_CATALOG_CODEX_V1,
                IPC_CAP_SESSION_CATALOG_PI_V1,
            ],
        );
        let mut request = catalog_request(id, conversation, generation);
        request.harness = "opencode".into();
        let binding = catalog_binding(&manager, &request);
        let reply = manager
            .request_session_catalog(
                request,
                binding,
                crate::exec::session_catalog_deadline(Duration::from_secs(1)),
            )
            .await;
        assert_eq!(
            reply.status,
            canterlot_proto::worker::v1::SessionCatalogStatus::Unavailable as i32
        );
        let silence = tokio::time::timeout(
            Duration::from_millis(50),
            read_message::<ControlToSupervisor, _>(&mut peer),
        )
        .await;
        assert!(
            silence.is_err(),
            "opencode frame must not reach old supervisor"
        );
        actor.abort();
        drop(peer);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_binding_mismatches_are_refused_before_ipc() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        let generation = 3;
        catalog_execution(&manager.shared, id, conversation, generation);
        let (mut peer, actor) = spawn_catalog_actor(manager.shared.clone(), id, generation, true);
        let valid = catalog_request(id, conversation, generation);
        let binding = catalog_binding(&manager, &valid);
        let mut harness = valid.clone();
        harness.harness = "claude_code".into();
        let mut generation_mismatch = valid.clone();
        generation_mismatch.execution_generation += 1;
        generation_mismatch.request_id = Uuid::now_v7().to_string();
        let mut conversation_mismatch = valid.clone();
        conversation_mismatch.conversation_id = Uuid::now_v7().to_string();
        conversation_mismatch.request_id = Uuid::now_v7().to_string();
        let unknown = catalog_request(Uuid::now_v7(), conversation, generation);
        for request in [
            &harness,
            &generation_mismatch,
            &conversation_mismatch,
            &unknown,
        ] {
            assert!(
                manager.session_catalog_binding(request).is_none(),
                "a mismatched request has no live binding"
            );
        }
        // Даже если вызывающий пронесёт старую привязку, изменённые поля
        // запроса не дадут начать ожидание.
        for request in [harness, generation_mismatch, conversation_mismatch] {
            let reply = manager
                .request_session_catalog(
                    request,
                    binding,
                    crate::exec::session_catalog_deadline(Duration::from_secs(1)),
                )
                .await;
            assert_eq!(
                reply.status,
                canterlot_proto::worker::v1::SessionCatalogStatus::Unavailable as i32
            );
        }
        let silence = tokio::time::timeout(
            Duration::from_millis(50),
            read_message::<ControlToSupervisor, _>(&mut peer),
        )
        .await;
        assert!(silence.is_err(), "refused requests send no IPC frame");
        actor.abort();
        drop(peer);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_capacity_and_duplicate_execution_are_busy() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let conversation = Uuid::now_v7();
        {
            let mut pending = manager
                .shared
                .session_catalogs
                .lock()
                .expect("session catalog lock");
            for _ in 0..crate::exec::MAX_SESSION_CATALOGS_PER_MACHINE {
                let execution = Uuid::now_v7();
                catalog_execution(&manager.shared, execution, conversation, 1);
                let (sender, _receiver) = mpsc::unbounded_channel();
                manager
                    .shared
                    .actors
                    .lock()
                    .expect("actors lock")
                    .insert(execution, sender);
                pending.insert(
                    Uuid::now_v7().to_string(),
                    crate::exec::PendingSessionCatalog {
                        execution_id: execution,
                    },
                );
            }
        }
        let extra = Uuid::now_v7();
        catalog_execution(&manager.shared, extra, conversation, 1);
        let (sender, _receiver) = mpsc::unbounded_channel();
        manager
            .shared
            .actors
            .lock()
            .expect("actors lock")
            .insert(extra, sender);
        let extra_request = catalog_request(extra, conversation, 1);
        let extra_binding = catalog_binding(&manager, &extra_request);
        let reply = manager
            .request_session_catalog(
                extra_request,
                extra_binding,
                crate::exec::session_catalog_deadline(Duration::from_secs(1)),
            )
            .await;
        assert_eq!(
            reply.status,
            canterlot_proto::worker::v1::SessionCatalogStatus::Busy as i32
        );
        let duplicate = manager
            .shared
            .session_catalogs
            .lock()
            .expect("session catalog lock")
            .values()
            .next()
            .unwrap()
            .execution_id;
        let duplicate_request = catalog_request(duplicate, conversation, 1);
        let duplicate_binding = catalog_binding(&manager, &duplicate_request);
        let reply = manager
            .request_session_catalog(
                duplicate_request,
                duplicate_binding,
                crate::exec::session_catalog_deadline(Duration::from_secs(1)),
            )
            .await;
        assert_eq!(
            reply.status,
            canterlot_proto::worker::v1::SessionCatalogStatus::Busy as i32
        );
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_link_loss_releases_the_wait_and_the_slot() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let shared = manager.shared.clone();
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        let generation = 2;
        catalog_execution(&shared, id, conversation, generation);
        let (mut peer, actor) = spawn_catalog_actor(shared.clone(), id, generation, true);
        let request = catalog_request(id, conversation, generation);
        let binding = catalog_binding(&manager, &request);
        let call = tokio::spawn({
            let request = request.clone();
            async move {
                manager
                    .request_session_catalog(
                        request,
                        binding,
                        crate::exec::session_catalog_deadline(Duration::from_secs(5)),
                    )
                    .await
            }
        });
        let down::Msg::RequestSessionCatalog(_) = read_catalog_down(&mut peer).await else {
            panic!("session catalog request is not forwarded");
        };
        drop(peer);
        let reply = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("link loss releases the wait")
            .expect("session catalog task");
        assert_eq!(
            reply.status,
            canterlot_proto::worker::v1::SessionCatalogStatus::Unavailable as i32
        );
        assert!(
            shared
                .session_catalogs
                .lock()
                .expect("session catalog lock")
                .is_empty(),
            "the slot is released after a lost connection"
        );
        actor.abort();
        let _ = actor.await;
        drop(shared);
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_timeout_frees_the_execution_for_the_next_request() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let shared = manager.shared.clone();
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        let generation = 2;
        catalog_execution(&shared, id, conversation, generation);
        let (mut peer, actor) = spawn_catalog_actor(shared.clone(), id, generation, true);
        let first = catalog_request(id, conversation, generation);
        let first_binding = catalog_binding(&manager, &first);
        let reply = manager
            .request_session_catalog(
                first.clone(),
                first_binding,
                crate::exec::session_catalog_deadline(Duration::from_millis(50)),
            )
            .await;
        assert_eq!(
            reply.status,
            canterlot_proto::worker::v1::SessionCatalogStatus::Busy as i32
        );
        assert!(
            shared
                .session_catalogs
                .lock()
                .expect("session catalog lock")
                .is_empty()
        );
        let first_down = read_catalog_down(&mut peer).await;
        let down::Msg::RequestSessionCatalog(sent) = first_down else {
            panic!("first catalog request is forwarded");
        };
        assert_eq!(sent, first);
        let second = catalog_request(id, conversation, generation);
        let second_binding = catalog_binding(&manager, &second);
        let call = tokio::spawn({
            let request = second.clone();
            async move {
                manager
                    .request_session_catalog(
                        request,
                        second_binding,
                        crate::exec::session_catalog_deadline(Duration::from_secs(5)),
                    )
                    .await
            }
        });
        let down::Msg::RequestSessionCatalog(sent) = read_catalog_down(&mut peer).await else {
            panic!("the next catalog request is forwarded");
        };
        assert_eq!(sent, second);
        write_catalog_up(
            &mut peer,
            up::Msg::SessionCatalog(catalog_reply(&second, vec![catalog_entry("review")])),
        )
        .await;
        let reply = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("second catalog reply deadline")
            .expect("second catalog task");
        assert_eq!(reply.entries.len(), 1);
        actor.abort();
        let _ = actor.await;
        drop(peer);
        drop(shared);
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_duplicate_request_id_does_not_replace_another_execution() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let conversation = Uuid::now_v7();
        let first = Uuid::now_v7();
        let second = Uuid::now_v7();
        catalog_execution(&manager.shared, first, conversation, 1);
        catalog_execution(&manager.shared, second, conversation, 1);
        let (_first_sender, _first_receiver) = mpsc::unbounded_channel();
        manager
            .shared
            .actors
            .lock()
            .expect("actors lock")
            .insert(first, _first_sender);
        let (second_sender, _second_receiver) = mpsc::unbounded_channel();
        manager
            .shared
            .actors
            .lock()
            .expect("actors lock")
            .insert(second, second_sender);
        let request_id = Uuid::now_v7().to_string();
        manager
            .shared
            .session_catalogs
            .lock()
            .expect("session catalog lock")
            .insert(
                request_id.clone(),
                crate::exec::PendingSessionCatalog {
                    execution_id: first,
                },
            );
        let mut request = catalog_request(second, conversation, 1);
        request.request_id = request_id.clone();
        let binding = catalog_binding(&manager, &request);
        let reply = manager
            .request_session_catalog(
                request,
                binding,
                crate::exec::session_catalog_deadline(Duration::from_secs(1)),
            )
            .await;
        assert_eq!(
            reply.status,
            canterlot_proto::worker::v1::SessionCatalogStatus::Busy as i32
        );
        assert_eq!(
            manager
                .shared
                .session_catalogs
                .lock()
                .expect("session catalog lock")
                .get(&request_id)
                .expect("the first slot is untouched")
                .execution_id,
            first
        );
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_reply_is_refused_after_the_attachment_epoch_changes() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let shared = manager.shared.clone();
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        let generation = 3;
        catalog_execution(&shared, id, conversation, generation);
        let (mut peer, actor) = spawn_catalog_actor(shared.clone(), id, generation, true);
        let request = catalog_request(id, conversation, generation);
        let binding = catalog_binding(&manager, &request);
        let call = tokio::spawn({
            let request = request.clone();
            async move {
                manager
                    .request_session_catalog(
                        request,
                        binding,
                        crate::exec::session_catalog_deadline(Duration::from_secs(5)),
                    )
                    .await
            }
        });
        let down::Msg::RequestSessionCatalog(_) = read_catalog_down(&mut peer).await else {
            panic!("session catalog request is not forwarded");
        };
        // Замена привязки произошла, пока ответ ещё шёл: хаб не должен
        // получить снимок старого сопровождения.
        shared
            .infos
            .lock()
            .expect("infos lock")
            .get_mut(&id)
            .expect("live execution")
            .attachment_epoch += 1;
        write_catalog_up(
            &mut peer,
            up::Msg::SessionCatalog(catalog_reply(&request, vec![catalog_entry("review")])),
        )
        .await;
        let reply = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("stale catalog reply deadline")
            .expect("session catalog task");
        assert_eq!(
            reply.status,
            canterlot_proto::worker::v1::SessionCatalogStatus::Unavailable as i32
        );
        assert!(reply.entries.is_empty());
        actor.abort();
        let _ = actor.await;
        drop(peer);
        drop(shared);
        thread.close().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn session_catalog_deadline_is_fixed_before_the_first_poll() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        catalog_execution(&manager.shared, id, conversation, 1);
        let (sender, mut receiver) = mpsc::unbounded_channel();
        manager
            .shared
            .actors
            .lock()
            .expect("actors lock")
            .insert(id, sender);
        let request = catalog_request(id, conversation, 1);
        let binding = catalog_binding(&manager, &request);
        let deadline = crate::exec::session_catalog_deadline(Duration::from_secs(10));
        let call = manager.request_session_catalog(request, binding, deadline);
        tokio::time::advance(Duration::from_secs(11)).await;
        let reply = call.await;
        assert_eq!(
            reply.status,
            canterlot_proto::worker::v1::SessionCatalogStatus::Busy as i32
        );
        assert!(
            receiver.try_recv().is_err(),
            "an already expired request is never put into the actor mailbox"
        );
        assert!(
            manager
                .shared
                .session_catalogs
                .lock()
                .expect("session catalog lock")
                .is_empty()
        );
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn session_catalog_stalled_actor_times_out_without_a_slot() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let shared = manager.shared.clone();
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        catalog_execution(&shared, id, conversation, 1);
        let (sender, _receiver) = mpsc::unbounded_channel();
        shared
            .actors
            .lock()
            .expect("actors lock")
            .insert(id, sender);
        let request = catalog_request(id, conversation, 1);
        let binding = catalog_binding(&manager, &request);
        let deadline = crate::exec::session_catalog_deadline(Duration::from_secs(10));
        let call = tokio::spawn({
            let request = request.clone();
            async move {
                manager
                    .request_session_catalog(request, binding, deadline)
                    .await
            }
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(11)).await;
        let reply = call.await.unwrap();
        assert_eq!(
            reply.status,
            canterlot_proto::worker::v1::SessionCatalogStatus::Busy as i32
        );
        assert!(
            shared
                .session_catalogs
                .lock()
                .expect("session catalog lock")
                .is_empty()
        );
        drop(shared);
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_binding_refuses_retired_and_terminal_executions() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        catalog_execution(&manager.shared, id, conversation, 1);
        let request = catalog_request(id, conversation, 1);
        assert!(manager.session_catalog_binding(&request).is_some());
        manager
            .shared
            .infos
            .lock()
            .expect("infos lock")
            .get_mut(&id)
            .expect("live execution")
            .retired = true;
        assert!(manager.session_catalog_binding(&request).is_none());
        {
            let mut infos = manager.shared.infos.lock().expect("infos lock");
            let info = infos.get_mut(&id).expect("live execution");
            info.retired = false;
            info.state = "stopped".into();
        }
        assert!(manager.session_catalog_binding(&request).is_none());
        manager
            .shared
            .infos
            .lock()
            .expect("infos lock")
            .get_mut(&id)
            .expect("live execution")
            .state = "running".into();
        manager
            .shared
            .infos
            .lock()
            .expect("infos lock")
            .get_mut(&id)
            .expect("live execution")
            .attached = false;
        assert!(manager.session_catalog_binding(&request).is_none());
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_binding_is_snapshotted_before_the_first_poll() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        catalog_execution(&manager.shared, id, conversation, 1);
        let (sender, mut receiver) = mpsc::unbounded_channel();
        manager
            .shared
            .actors
            .lock()
            .expect("actors lock")
            .insert(id, sender);
        let request = catalog_request(id, conversation, 1);
        // Снимок делается синхронно при приёме, до первого опроса будущего.
        let binding = catalog_binding(&manager, &request);
        manager
            .shared
            .infos
            .lock()
            .expect("infos lock")
            .get_mut(&id)
            .expect("live execution")
            .attachment_epoch += 1;
        let reply = manager
            .request_session_catalog(
                request,
                binding,
                crate::exec::session_catalog_deadline(Duration::from_secs(5)),
            )
            .await;
        assert_eq!(
            reply.status,
            canterlot_proto::worker::v1::SessionCatalogStatus::Unavailable as i32
        );
        assert!(
            receiver.try_recv().is_err(),
            "a request bound before the link change never reaches the actor"
        );
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_link_identity_survives_actor_recreation() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        catalog_execution(&manager.shared, id, conversation, 1);
        let (_sender, receiver) = mpsc::unbounded_channel();
        let mut first = Actor::new(manager.shared.clone(), id, 1, receiver);
        assert_eq!(first.attachment_epoch, 0);
        first.bump_attachment_epoch();
        assert_eq!(first.attachment_epoch, 1);
        drop(first);
        let request = catalog_request(id, conversation, 1);
        let binding = catalog_binding(&manager, &request);
        // Пересозданный актор наследует номер, а не начинает счёт с нуля.
        let (_sender, receiver) = mpsc::unbounded_channel();
        let mut second = Actor::new(manager.shared.clone(), id, 1, receiver);
        assert_eq!(second.attachment_epoch, 1);
        second.bump_attachment_epoch();
        assert_eq!(second.attachment_epoch, 2);
        assert!(!manager.session_catalog_binding_current(&binding));
        drop(second);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_catalog_ipc_write_does_not_block_on_a_full_socket() {
        let (local, peer) = tokio::net::UnixStream::pair().unwrap();
        let (_read, write) = local.into_split();
        let (_sender, up_rx) = mpsc::unbounded_channel();
        let mut link = Link { write, up_rx };
        let chunk = vec![0_u8; 64 * 1024];
        loop {
            match link.write.try_write(&chunk) {
                Ok(written) if written > 0 => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                other => panic!("socket did not fill: {other:?}"),
            }
        }
        let request = catalog_request(Uuid::now_v7(), Uuid::now_v7(), 1);
        assert_eq!(
            try_send_session_catalog(&mut link, request),
            Ok(false),
            "a full socket drops the catalog frame instead of blocking the actor"
        );
        drop(peer);
    }

    #[tokio::test]
    async fn go_named_commands_are_refused_by_route_without_reaching_an_actor() {
        use canterlot_proto::worker::v1::{GoInput, GoStart, GoSteer};
        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let execution = Uuid::now_v7();
        for kind in [
            Kind::GoStart(GoStart::default()),
            Kind::GoInput(GoInput::default()),
            Kind::GoSteer(GoSteer::default()),
        ] {
            let command = Command {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                execution_id: execution.to_string(),
                execution_generation: 1,
                kind: Some(kind),
            };
            manager
                .handle(command.clone(), crate::store::Accept::Stored { cj_seq: 0 })
                .await
                .unwrap();
            assert!(
                !manager
                    .shared
                    .actors
                    .lock()
                    .expect("actors lock")
                    .contains_key(&execution),
                "no actor is created for a named go command"
            );
            let command_id = command.command_id.clone();
            let (rejected, last_seq) = thread
                .client()
                .call(move |slot| {
                    let store = open(slot)?;
                    let rejected = store.cj_records_from(1, usize::MAX)?.iter().any(|record| {
                        matches!(
                            record.body.as_ref().and_then(|b| b.body.as_ref()),
                            Some(Body::CommandRejected(fact))
                                if fact.command_id == command_id
                                    && fact.dispatch_attempt == 1
                                    && fact.reason == "unsupported_command"
                        )
                    });
                    Ok((rejected, store.cj_cursor()?.last_seq))
                })
                .await
                .unwrap();
            assert!(rejected, "route answers a named go command as unsupported");
            manager
                .handle(command, crate::store::Accept::Collision)
                .await
                .unwrap();
            let after = thread
                .client()
                .call(move |slot| Ok(open(slot)?.cj_cursor()?.last_seq))
                .await
                .unwrap();
            assert_eq!(after, last_seq);
        }
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn usage_only_source_rejects_named_go_commands_before_any_key_lookup() {
        use canterlot_proto::release::ReleaseGates;
        use canterlot_proto::worker::v1::{
            GoExecutionBinding, GoInput, GoPricing, GoStart, GoSteer, StartExecution,
        };
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("store");
        let store = WorkerStore::open(&data_dir).unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        manager.set_release_gates(ReleaseGates::tests_with_go_execution());
        manager.set_hub_go_execution(true);
        manager.set_usage_only_sources(std::collections::BTreeSet::from(["alpha".to_owned()]));
        let binding = GoExecutionBinding {
            account: "alpha".into(),
            profile_id: "00000000-0000-0000-0000-000000000005".into(),
            binding_revision: "00000000-0000-0000-0000-000000000006".into(),
            harness: "pi".into(),
            model: "opencode-go/fixture".into(),
            pricing: GoPricing::Paid as i32,
        };
        let execution = Uuid::now_v7();
        let start = GoStart {
            binding: Some(binding.clone()),
            start: Some(StartExecution {
                conversation_id: Uuid::now_v7().to_string(),
                harness: "pi".into(),
                model: "opencode-go/fixture".into(),
                ..Default::default()
            }),
        };
        for kind in [
            Kind::GoStart(start),
            Kind::GoInput(GoInput {
                binding: Some(binding.clone()),
                input: Some(canterlot_proto::worker::v1::DeliverInput {
                    conversation_id: Uuid::now_v7().to_string(),
                    ..Default::default()
                }),
            }),
            Kind::GoSteer(GoSteer {
                binding: Some(binding.clone()),
                steer: Some(canterlot_proto::worker::v1::SteerInput {
                    conversation_id: Uuid::now_v7().to_string(),
                    ..Default::default()
                }),
            }),
        ] {
            let command = Command {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                execution_id: execution.to_string(),
                execution_generation: 1,
                kind: Some(kind),
            };
            manager
                .handle(command.clone(), crate::store::Accept::Stored { cj_seq: 0 })
                .await
                .unwrap();
            assert!(
                !manager
                    .shared
                    .actors
                    .lock()
                    .expect("actors lock")
                    .contains_key(&execution),
                "usage-only source must not reach an execution actor"
            );
            let command_id = command.command_id.clone();
            let rejected = thread
                .client()
                .call(move |slot| {
                    let store = open(slot)?;
                    Ok(store.cj_records_from(1, usize::MAX)?.iter().any(|record| {
                        matches!(
                            record.body.as_ref().and_then(|b| b.body.as_ref()),
                            Some(Body::CommandRejected(fact))
                                if fact.command_id == command_id
                                    && fact.dispatch_attempt == 1
                                    && fact.reason == "unsupported_command"
                        )
                    }))
                })
                .await
                .unwrap();
            assert!(
                rejected,
                "usage-only source must reject named command before key lookup"
            );
        }
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    fn create_manager_go_profile(data_dir: &std::path::Path) {
        crate::go_profiles::GoProfiles::new(data_dir)
            .create(
                "alpha",
                &["pi".to_owned()],
                true,
                true,
                b"synthetic-manager-profile-key-000000000000",
            )
            .expect("create synthetic local Go profile");
    }

    fn write_private_profile_file(path: &std::path::Path, bytes: &[u8]) {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .unwrap();
        use std::io::Write as _;
        let mut file = file;
        file.write_all(bytes).unwrap();
        drop(file);
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn write_manager_empty_registry(data_dir: &std::path::Path) {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let registry = data_dir.join("go-profiles");
        std::fs::create_dir(&registry).unwrap();
        std::fs::set_permissions(&registry, std::fs::Permissions::from_mode(0o700)).unwrap();
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(registry.join("registry.lock"))
            .unwrap();
        drop(lock);
        write_private_profile_file(
            &registry.join("manifest.json"),
            b"{\"version\":1,\"profiles\":{}}",
        );
    }

    #[tokio::test]
    async fn named_go_activation_requires_verified_local_profile_and_preserves_legacy_metadata() {
        use canterlot_proto::release::ReleaseGates;
        use rustix::fs::{FlockOperation, flock};
        use std::time::Duration;

        for case in [
            "absent",
            "empty",
            "malformed",
            "unavailable",
            "contended",
            "registry_contended",
        ] {
            let root = tempfile::tempdir().unwrap();
            let data_dir = root.path().join("store");
            let mut store = WorkerStore::open(&data_dir).unwrap();
            let generation = Uuid::now_v7();
            store.set_restore_generation(generation).unwrap();
            store.ensure_bound_reader_floor().unwrap();
            let mut held = None;
            match case {
                "absent" => {}
                "empty" => write_manager_empty_registry(&data_dir),
                "malformed" => {
                    write_manager_empty_registry(&data_dir);
                    write_private_profile_file(
                        &data_dir.join("go-profiles/manifest.json"),
                        b"{\"version\":1,\"profiles\":",
                    );
                }
                "unavailable" => {
                    create_manager_go_profile(&data_dir);
                    let profiles = crate::go_profiles::GoProfiles::new(data_dir.clone());
                    let lease = profiles.acquire("alpha").unwrap();
                    let key_file = lease.key_file().to_path_buf();
                    drop(lease);
                    std::fs::remove_file(key_file).unwrap();
                }
                "contended" => {
                    create_manager_go_profile(&data_dir);
                    let profiles = crate::go_profiles::GoProfiles::new(data_dir.clone());
                    let lease = profiles.acquire("alpha").unwrap();
                    let lock_path = lease.profile_root().join("lock");
                    drop(lease);
                    let file = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(lock_path)
                        .unwrap();
                    flock(&file, FlockOperation::NonBlockingLockExclusive).unwrap();
                    held = Some(file);
                }
                "registry_contended" => {
                    create_manager_go_profile(&data_dir);
                    let file = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(data_dir.join("go-profiles/registry.lock"))
                        .unwrap();
                    flock(&file, FlockOperation::NonBlockingLockExclusive).unwrap();
                    held = Some(file);
                }
                _ => unreachable!(),
            }
            let hub_before = std::fs::read(data_dir.join("hub.toml")).unwrap();
            let witness_before = std::fs::read(data_dir.join(".bound-reader-floor.toml")).unwrap();
            let thread = StoreThread::new(store);
            let (relay, _rx) = mpsc::channel(1);
            let manager = ExecutionManager::new_with_runtime_dir(
                ExecutionConfig::default(),
                thread.client(),
                relay,
                Some(root.path().join("runtime")),
            );
            manager.set_release_gates(ReleaseGates::tests_with_go_execution());
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                manager
                    .activate_local_named_go(crate::store::NamedGoLocalOptInAuthorized::for_test()),
            )
            .await
            .expect("activation must not block on local profile state")
            .unwrap();
            assert!(
                result.admission().is_none(),
                "{case}: activation admitted a named command without a verified local profile"
            );
            assert_eq!(
                std::fs::read(data_dir.join("hub.toml")).unwrap(),
                hub_before,
                "{case}: activation changed hub metadata"
            );
            assert_eq!(
                std::fs::read(data_dir.join(".bound-reader-floor.toml")).unwrap(),
                witness_before,
                "{case}: activation changed reader floor witness"
            );
            if case == "absent" {
                assert!(
                    !data_dir.join("go-profiles").exists(),
                    "profile check created the registry"
                );
            }
            drop(held);
            manager.shutdown().await;
            thread.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn named_go_activation_with_verified_profile_promotes_floor_three() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("store");
        let mut store = WorkerStore::open(&data_dir).unwrap();
        let generation = Uuid::now_v7();
        store.set_restore_generation(generation).unwrap();
        store.ensure_bound_reader_floor().unwrap();
        create_manager_go_profile(&data_dir);
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let result = manager
            .activate_local_named_go(crate::store::NamedGoLocalOptInAuthorized::for_test())
            .await
            .unwrap();
        assert_eq!(
            result.outcome,
            crate::store::NamedGoLocalOptInOutcome::Activated
        );
        assert!(result.admission().is_some());
        assert!(
            std::fs::read_to_string(data_dir.join("hub.toml"))
                .unwrap()
                .contains("version = 3")
        );
        assert_eq!(
            std::fs::read(data_dir.join(".bound-reader-floor.toml")).unwrap(),
            b"version = 3\n"
        );
        assert_eq!(generation.to_string().len(), 36);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn named_go_activation_waits_for_closed_issuance_and_defers_for_old_spawn() {
        use canterlot_proto::worker::ipc::{Ownership, OwnershipPhase};
        use std::time::Duration;

        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("store");
        let mut store = WorkerStore::open(&data_dir).unwrap();
        store.set_restore_generation(Uuid::now_v7()).unwrap();
        store.ensure_bound_reader_floor().unwrap();
        create_manager_go_profile(&data_dir);
        let hub_before = std::fs::read(data_dir.join("hub.toml")).unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let shared = manager.shared();
        let read = shared.issuance.clone().read_owned().await;
        let authorization = crate::store::NamedGoLocalOptInAuthorized::for_test();
        let mut activation = Box::pin(manager.activate_local_named_go(authorization));
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut activation)
                .await
                .is_err(),
            "activation promoted while issuance remained open"
        );
        assert_eq!(
            std::fs::read(data_dir.join("hub.toml")).unwrap(),
            hub_before,
            "activation wrote metadata while issuance remained open"
        );
        // Старый запуск успел записать владение до закрытия выдачи.
        thread
            .client()
            .call(|slot| {
                open(slot)?.ownership_mut()?.append(Ownership {
                    execution_id: Uuid::now_v7().to_string(),
                    generation: 1,
                    conversation_id: Uuid::now_v7().to_string(),
                    phase: OwnershipPhase::Spawning as i32,
                    ..Default::default()
                })?;
                Ok(())
            })
            .await
            .unwrap();
        drop(read);
        let result = tokio::time::timeout(Duration::from_secs(10), activation)
            .await
            .expect("activation resumes after issuance closes")
            .unwrap();
        assert_eq!(
            result.outcome,
            crate::store::NamedGoLocalOptInOutcome::Deferred(
                crate::store::NamedGoLocalOptInDeferral::ActiveOwnership
            )
        );
        assert_eq!(
            std::fs::read(data_dir.join("hub.toml")).unwrap(),
            hub_before
        );
        drop(shared);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn named_command_recovery_keeps_pending_without_hub_negotiation() {
        use canterlot_proto::worker::v1::{
            Command, ContentBlock, DeliverInput, GoExecutionBinding, GoInput, GoPricing,
            SettingsOverride, TextBlock, command, content_block,
        };
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("store");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let generation = Uuid::now_v7();
        std::fs::write(
            data_dir.join("hub.toml"),
            format!("restore_generation = {{ version = 3, uuid = \"{generation}\" }}\n"),
        )
        .unwrap();
        std::fs::write(data_dir.join(".bound-reader-floor.toml"), b"version = 3\n").unwrap();
        let mut store = WorkerStore::open(&data_dir).unwrap();
        store.ensure_bound_reader_floor().unwrap();
        let authorization = crate::store::NamedGoLocalOptInAuthorized::from_release_gate(
            canterlot_proto::release::ReleaseGates::tests_with_go_execution(),
        )
        .unwrap();
        let admission = store
            .activate_named_go_local_opt_in(authorization)
            .unwrap()
            .admission()
            .unwrap();
        let id = |last: u32| format!("00000000-0000-0000-0000-{last:012}");
        let command = Command {
            command_id: id(870),
            dispatch_attempt: 1,
            execution_id: id(871),
            execution_generation: 1,
            kind: Some(command::Kind::GoInput(GoInput {
                binding: Some(GoExecutionBinding {
                    account: "go-primary".into(),
                    profile_id: id(872),
                    binding_revision: id(873),
                    harness: "opencode".into(),
                    model: "opencode-go/deepseek-v4.1-flash".into(),
                    pricing: GoPricing::Paid as i32,
                }),
                input: Some(DeliverInput {
                    input_id: id(874),
                    conversation_id: id(875),
                    content: vec![ContentBlock {
                        block: Some(content_block::Block::Text(TextBlock {
                            text: "synthetic pending".into(),
                        })),
                    }],
                    settings: Some(SettingsOverride::default()),
                    ..Default::default()
                }),
            })),
        };
        assert!(matches!(
            store
                .accept_named_command_authorized(&command, admission)
                .unwrap(),
            crate::store::Accept::Stored { .. }
        ));
        let before = store.cj_cursor().unwrap().last_seq;
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        manager
            .set_release_gates(canterlot_proto::release::ReleaseGates::tests_with_go_execution());
        manager.set_hub_go_execution(false);
        manager
            .handle(command.clone(), crate::store::Accept::Stored { cj_seq: 0 })
            .await
            .unwrap();
        let after = thread
            .client()
            .call(move |slot| Ok(open(slot)?.cj_cursor()?.last_seq))
            .await
            .unwrap();
        assert_eq!(after, before, "recovery changed the command outcome");
        manager.set_hub_go_execution(true);
        manager
            .handle(command, crate::store::Accept::Duplicate)
            .await
            .unwrap();
        let resumed = thread
            .client()
            .call(move |slot| Ok(open(slot)?.cj_cursor()?.last_seq))
            .await
            .unwrap();
        assert!(
            resumed > after,
            "negotiated recovery must resume the pending named command"
        );
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    fn native_route_command(command_id: &str, execution: Uuid, attempt: u32) -> Command {
        use canterlot_proto::worker::v1::{GoNativeExecutionBinding, GoPricing, StartExecution};
        let id = |slot: u8| format!("00000000-0000-0000-0000-{slot:012x}");
        Command {
            command_id: command_id.into(),
            dispatch_attempt: attempt,
            execution_id: execution.to_string(),
            execution_generation: 1,
            kind: Some(Kind::GoNativeStart(
                canterlot_proto::worker::v1::GoNativeStart {
                    binding: Some(GoNativeExecutionBinding {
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
                    }),
                    start: Some(StartExecution {
                        conversation_id: id(0x03),
                        harness: "opencode".into(),
                        model: "opencode-go/mock-paid".into(),
                        ..Default::default()
                    }),
                },
            )),
        }
    }

    async fn admit_test_input_offer(
        thread: &StoreThread,
        dispatch: &super::super::NativeDispatch,
        command: &Command,
        journal: Uuid,
    ) {
        let issued = command.clone();
        let authority = dispatch.clone();
        thread
            .client()
            .call(move |slot| {
                assert!(authority.admit_input_offer(open(slot)?, &issued, journal, true)?);
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn explicitly_reissue_native(
        thread: &StoreThread,
        dispatch: &super::super::NativeDispatch,
        command: &Command,
    ) {
        let issued = command.clone();
        let authority = dispatch.clone();
        thread
            .client()
            .call(move |slot| {
                assert_eq!(
                    authority.admit(open(slot)?, &issued, true)?,
                    crate::store::Accept::Duplicate
                );
                Ok(())
            })
            .await
            .unwrap();
        assert!(dispatch.permits(command));
    }

    #[tokio::test]
    async fn g2_396_actor_replay_cannot_authorize_pending_or_ambiguous_compact() {
        use canterlot_proto::worker::v1::{CompactSession, GoNativeCompact};

        let (_root, thread, manager, _relay) = catalog_environment().await;
        let mut compact = native_route_command(&Uuid::now_v7().to_string(), Uuid::now_v7(), 1);
        let Some(Kind::GoNativeStart(start)) = compact.kind.take() else {
            unreachable!()
        };
        let binding = start.binding.unwrap();
        let generation = binding.restore_generation.parse().unwrap();
        compact.kind = Some(Kind::GoNativeCompact(GoNativeCompact {
            binding: Some(binding),
            compact: Some(CompactSession {}),
        }));
        let command = compact.clone();
        let (admission, pending) = thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                store.set_restore_generation(generation)?;
                let admission = store
                    .activate_native_go_local_opt_in(
                        crate::store::NativeGoLocalOptInAuthorized::for_test(),
                    )?
                    .admission()
                    .unwrap();
                assert!(matches!(
                    store.accept_native_command_authorized(&command, admission, false)?,
                    crate::store::Accept::Stored { .. }
                ));
                Ok((
                    admission,
                    store.inbox_command(&command.command_id, 1)?.unwrap(),
                ))
            })
            .await
            .unwrap();
        let connection = Uuid::now_v7();
        let original = manager.native_hub_link(connection, Some(admission));
        let ordinary_pending = manager
            .shared
            .execution_replay_message(pending.clone())
            .is_some();
        let original_dispatch = original.dispatch.as_ref().unwrap();
        explicitly_reissue_native(&thread, original_dispatch, &compact).await;
        assert!(
            manager
                .shared
                .execution_replay_message(pending.clone())
                .is_some()
        );
        let command = compact.clone();
        thread
            .client()
            .call(move |slot| {
                assert!(matches!(
                    open(slot)?.reserve_native_handoff(&command, admission)?,
                    Some(crate::store::NativeHandoffReservation::New)
                ));
                Ok(())
            })
            .await
            .unwrap();
        let replacement = manager.native_hub_link(connection, Some(admission));
        let ambiguous_pending = manager
            .shared
            .execution_replay_message(pending.clone())
            .is_some();
        assert!(!original_dispatch.permits(&compact));
        let current = replacement.dispatch.as_ref().unwrap();
        explicitly_reissue_native(&thread, current, &compact).await;
        drop(original);
        assert!(current.permits(&compact));
        assert!(manager.shared.execution_replay_message(pending).is_some());
        let command = compact.clone();
        let remaining = thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                assert!(
                    store.native_handoff_reserved(&command.command_id, command.dispatch_attempt)
                );
                Ok(store.inbox_command(&command.command_id, command.dispatch_attempt)?)
            })
            .await
            .unwrap();
        drop(replacement);
        manager.shutdown().await;
        thread.close().await.unwrap();

        assert_eq!(remaining, Some(compact));
        assert_eq!((ordinary_pending, ambiguous_pending), (false, false));
    }

    #[tokio::test]
    async fn g2_313_startup_settles_spawning_and_leaves_other_native_starts_for_handshake() {
        use crate::store::NativeGoLocalOptInAuthorized;

        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let mut store = WorkerStore::open(&data).unwrap();
        let execution = Uuid::now_v7();
        let spawning = native_route_command(&Uuid::now_v7().to_string(), execution, 1);
        let pending = native_route_command(&Uuid::now_v7().to_string(), Uuid::now_v7(), 1);
        let Some(Kind::GoNativeStart(start)) = &spawning.kind else {
            unreachable!()
        };
        let binding = start.binding.clone().unwrap();
        store
            .set_restore_generation(binding.restore_generation.parse().unwrap())
            .unwrap();
        let admission = store
            .activate_native_go_local_opt_in(NativeGoLocalOptInAuthorized::for_test())
            .unwrap()
            .admission()
            .unwrap();
        for command in [&spawning, &pending] {
            assert!(matches!(
                store
                    .accept_native_command_authorized(command, admission, false)
                    .unwrap(),
                crate::store::Accept::Stored { .. }
            ));
        }
        store
            .append_native_ownership_authorized(
                Ownership {
                    execution_id: spawning.execution_id.clone(),
                    conversation_id: start.start.as_ref().unwrap().conversation_id.clone(),
                    generation: 1,
                    phase: OwnershipPhase::Spawning as i32,
                    go_native_binding: Some(binding),
                    ..Default::default()
                },
                admission,
            )
            .unwrap();
        drop(store);

        let thread = StoreThread::new(WorkerStore::open(&data).unwrap());
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        manager.startup_verify().await.unwrap();
        let observed = thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                Ok((
                    store.ownership().get(execution).unwrap().phase,
                    store.command_state(&pending.command_id)?.unwrap().terminal,
                    store
                        .cj_records_from(1, usize::MAX)?
                        .iter()
                        .filter(|record| {
                            matches!(record.body.as_ref().and_then(|b| b.body.as_ref()),
                        Some(Body::CommandRejected(f)) if f.command_id == spawning.command_id
                            && f.reason == "supervisor_start_failed")
                        })
                        .count(),
                ))
            })
            .await
            .unwrap();
        manager.shutdown().await;
        thread.close().await.unwrap();
        assert_eq!(observed, (OwnershipPhase::Released as i32, false, 1));
    }

    #[tokio::test]
    async fn g2_313_fetch_completion_preserves_named_delivery() {
        use canterlot_proto::worker::v1::GoInput;

        let root = tempfile::tempdir().unwrap();
        let thread = StoreThread::new(WorkerStore::open(&root.path().join("store")).unwrap());
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let execution = Uuid::now_v7();
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), execution, 1, rx);
        let (actor_end, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let (_read, write) = actor_end.into_split();
        let (_up, up_rx) = mpsc::unbounded_channel();
        actor.link = Some(Link { write, up_rx });
        actor.ipc_caps.insert(IPC_CAP_GO_EXECUTION_V1.into());
        let binding = GoExecutionBinding::default();
        for (named, kind) in [
            (false, Kind::DeliverInput(DeliverInput::default())),
            (
                true,
                Kind::GoInput(GoInput {
                    binding: Some(binding.clone()),
                    input: Some(DeliverInput::default()),
                }),
            ),
        ] {
            let id = Uuid::now_v7();
            let command = Command {
                command_id: id.to_string(),
                dispatch_attempt: 1,
                execution_id: execution.to_string(),
                execution_generation: 1,
                kind: Some(kind),
            };
            actor.fetching.insert(
                (id, 1),
                FetchTask {
                    command: command.clone(),
                    references: vec![],
                    cancel: CancellationToken::new(),
                    shutdown: CancellationToken::new(),
                    task: tokio::spawn(async {}),
                },
            );
            let file = LocalFile {
                path: "synthetic.txt".into(),
                ..Default::default()
            };
            actor
                .on_msg(Msg::FetchFinished {
                    key: (id, 1),
                    native_link: None,
                    files: Ok(vec![file.clone()]),
                })
                .await
                .unwrap();
            let message = read_catalog_down(&mut peer).await;
            let delivered = match (named, message) {
                (false, down::Msg::Deliver(deliver)) => deliver,
                (true, down::Msg::GoDeliver(go)) => {
                    assert_eq!(go.binding, Some(binding.clone()));
                    go.deliver.unwrap()
                }
                (_, other) => panic!("unexpected delivery envelope: {other:?}"),
            };
            assert_eq!(delivered.command, Some(command));
            assert_eq!(delivered.files, vec![file]);
        }
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn g2_313_release_settles_native_input_and_refuses_delayed_delivery() {
        use crate::store::NativeGoLocalOptInAuthorized;
        use canterlot_proto::worker::v1::GoNativeInput;

        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let mut store = WorkerStore::open(&data).unwrap();
        let execution = Uuid::now_v7();
        let mut input = native_route_command(&Uuid::now_v7().to_string(), execution, 1);
        let Some(Kind::GoNativeStart(start)) = input.kind.take() else {
            unreachable!()
        };
        let binding = start.binding.unwrap();
        store
            .set_restore_generation(binding.restore_generation.parse().unwrap())
            .unwrap();
        let admission = store
            .activate_native_go_local_opt_in(NativeGoLocalOptInAuthorized::for_test())
            .unwrap()
            .admission()
            .unwrap();
        input.kind = Some(Kind::GoNativeInput(GoNativeInput {
            binding: Some(binding),
            input: Some(DeliverInput {
                conversation_id: start.start.unwrap().conversation_id,
                input_id: Uuid::now_v7().to_string(),
                ..Default::default()
            }),
        }));
        let mut delayed = input.clone();
        delayed.command_id = Uuid::now_v7().to_string();
        for command in [&input, &delayed] {
            assert!(matches!(
                store
                    .accept_native_command_authorized(command, admission, true)
                    .unwrap(),
                crate::store::Accept::Stored { .. }
            ));
        }
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), execution, 1, rx);
        let (actor_end, peer) = tokio::net::UnixStream::pair().unwrap();
        let (_read, write) = actor_end.into_split();
        let (_up, up_rx) = mpsc::unbounded_channel();
        actor.link = Some(Link { write, up_rx });
        let input_key = (input.command_id.parse().unwrap(), 1);
        let delayed_key = (delayed.command_id.parse().unwrap(), 1);
        actor.handed.insert(input_key);
        actor.fetching.insert(
            delayed_key,
            FetchTask {
                command: delayed.clone(),
                references: vec![],
                cancel: CancellationToken::new(),
                shutdown: CancellationToken::new(),
                task: tokio::spawn(async {}),
            },
        );
        actor
            .on_msg(Msg::FetchFinished {
                key: delayed_key,
                native_link: None,
                files: Ok(vec![]),
            })
            .await
            .unwrap();
        let mut buffer = [0; 1];
        assert_eq!(
            peer.try_read(&mut buffer).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(!actor.handed.contains(&delayed_key));
        let pending = delayed.clone();
        thread
            .client()
            .call(move |slot| {
                assert_eq!(
                    open(slot)?.inbox_command(&pending.command_id, pending.dispatch_attempt)?,
                    Some(pending)
                );
                Ok(())
            })
            .await
            .unwrap();
        actor.journal_closed = true;
        actor.release().await.unwrap();
        actor.release().await.unwrap();
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                assert!(store.stored_commands()?.is_empty());
                let outcomes: Vec<_> = store
                    .cj_records_from(1, usize::MAX)?
                    .into_iter()
                    .filter_map(|record| record.body.and_then(|body| body.body))
                    .filter(|body| !matches!(body, Body::CommandStored(_)))
                    .collect();
                assert_eq!(outcomes.len(), 2);
                for command in [&input, &delayed] {
                    assert!(outcomes.iter().any(|outcome| matches!(outcome,
                        Body::DispatchDeferred(f) if f.command_id == command.command_id
                            && f.dispatch_attempt == command.dispatch_attempt
                            && f.reason == "generation_closed")));
                }
                Ok(())
            })
            .await
            .unwrap();
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    fn review_326_attachment() -> ContentBlock {
        ContentBlock {
            block: Some(content_block::Block::Attachment(AttachmentRef {
                attachment_id: Uuid::now_v7().to_string(),
                name: "fixture.txt".into(),
                mime: "text/plain".into(),
                size: 1,
                sha256: "a".repeat(64),
                image: false,
            })),
        }
    }

    async fn review_326_replay(manager: &ExecutionManager, actor: &mut Actor, command: &Command) {
        manager
            .handle(command.clone(), crate::store::Accept::Duplicate)
            .await
            .unwrap();
        let message = actor
            .rx
            .try_recv()
            .expect("stored command routed to fresh actor");
        actor.on_msg(message).await.unwrap();
    }

    async fn review_326_ordinary_attachment(transmitted: bool) {
        use crate::attachments::{AttachmentSource, ChunkStream};
        use canterlot_proto::worker::v1::{InputAccepted, InputTransmissionStarted};
        use std::sync::atomic::AtomicUsize;

        #[derive(Default)]
        struct MissingAttachment(AtomicUsize);

        #[async_trait::async_trait]
        impl AttachmentSource for MissingAttachment {
            async fn open(&self, _id: Uuid, _offset: u64) -> Result<ChunkStream, FetchError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(FetchError::NotFound)
            }
        }

        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let mut store = WorkerStore::open(&data).unwrap();
        let execution = Uuid::now_v7();
        let input = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: execution.to_string(),
            execution_generation: 1,
            kind: Some(Kind::DeliverInput(DeliverInput {
                conversation_id: Uuid::now_v7().to_string(),
                input_id: Uuid::now_v7().to_string(),
                content: vec![review_326_attachment()],
                ..Default::default()
            })),
        };
        assert!(matches!(
            store.accept_command_with_pilot(&input, true).unwrap(),
            crate::store::Accept::Stored { .. }
        ));
        if transmitted {
            store
                .append_cj_fact(Body::TransmissionStarted(InputTransmissionStarted {
                    command_id: input.command_id.clone(),
                    dispatch_attempt: 1,
                    ..Default::default()
                }))
                .unwrap();
        }
        drop(store);
        let thread = StoreThread::new(WorkerStore::open(&data).unwrap());
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let source = Arc::new(MissingAttachment::default());
        manager.set_attachment_source(Some(source.clone()));
        let (tx, rx) = mpsc::unbounded_channel();
        manager.shared.actors.lock().unwrap().insert(execution, tx);
        let mut actor = Actor::new(manager.shared.clone(), execution, 1, rx);
        let (actor_end, peer) = tokio::net::UnixStream::pair().unwrap();
        let (_read, write) = actor_end.into_split();
        let (_up, up_rx) = mpsc::unbounded_channel();
        actor.link = Some(Link { write, up_rx });
        actor.exec_dir = Some(root.path().join("exec"));
        fs::create_dir(actor.exec_dir.as_ref().unwrap()).unwrap();
        review_326_replay(&manager, &mut actor, &input).await;
        if !transmitted {
            loop {
                let message = tokio::time::timeout(Duration::from_secs(5), actor.rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                let finished = matches!(&message, Msg::FetchFinished { .. });
                actor.on_msg(message).await.unwrap();
                if finished {
                    break;
                }
            }
        }
        let input_id = input.command_id.clone();
        let before_outcome = thread.client().call(move |slot| {
            let store = open(slot)?;
            Ok((
                store.command_state(&input_id)?.unwrap().terminal,
                store.cj_records_from(1, usize::MAX)?.iter().filter(|record|
                    matches!(record.body.as_ref().and_then(|b| b.body.as_ref()),
                        Some(Body::CommandRejected(f)) if f.command_id == input_id && f.reason == "attachment_unavailable")
                ).count(),
            ))
        }).await.unwrap();
        assert_eq!(
            peer.try_read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(actor.fetching.is_empty());
        if transmitted {
            assert_eq!(source.0.load(Ordering::SeqCst), 0);
            let journal = Uuid::now_v7();
            actor.journal_id = Some(journal);
            actor
                .on_batch(SjBatch {
                    journal_id: journal.to_string(),
                    records: vec![JournalRecord {
                        seq: 2,
                        body: Some(RecordBody {
                            body: Some(Body::InputAccepted(InputAccepted {
                                command_id: input.command_id.clone(),
                                dispatch_attempt: 1,
                                ..Default::default()
                            })),
                        }),
                    }],
                })
                .await
                .unwrap();
            thread
                .client()
                .call(move |slot| {
                    assert!(
                        open(slot)?
                            .command_state(&input.command_id)?
                            .unwrap()
                            .terminal
                    );
                    Ok(())
                })
                .await
                .unwrap();
        } else {
            assert_eq!(source.0.load(Ordering::SeqCst), 1);
        }
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
        assert_eq!(
            before_outcome,
            if transmitted { (false, 0) } else { (true, 1) }
        );
    }

    #[tokio::test]
    async fn review_326_transmitted_ordinary_attachment_waits_for_supervisor_outcome() {
        review_326_ordinary_attachment(true).await;
    }

    #[tokio::test]
    async fn review_326_missing_ordinary_attachment_still_rejects() {
        review_326_ordinary_attachment(false).await;
    }

    fn input_control_test_commands(execution: Uuid, cancel: bool) -> (Command, Command) {
        let input = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: execution.to_string(),
            execution_generation: 1,
            kind: Some(Kind::DeliverInput(DeliverInput::default())),
        };
        let request = Command {
            command_id: Uuid::now_v7().to_string(),
            kind: Some(if cancel {
                Kind::CancelInput(CancelInput {
                    target_command_id: input.command_id.clone(),
                    target_dispatch_attempt: input.dispatch_attempt,
                })
            } else {
                Kind::WithdrawInput(WithdrawInput {
                    target_command_id: input.command_id.clone(),
                    target_dispatch_attempt: input.dispatch_attempt,
                })
            }),
            ..input.clone()
        };
        (input, request)
    }

    async fn g2_334_terminal_delivery_control(transmitted: bool, closed_ack: bool) {
        for cancel in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let mut store = WorkerStore::open(&root.path().join("store")).unwrap();
            let execution = Uuid::now_v7();
            let (input, request) = input_control_test_commands(execution, cancel);
            store.accept_command(&input).unwrap();
            store.accept_command(&request).unwrap();
            if transmitted {
                store.note_transmitted(&input.command_id).unwrap();
            } else if !closed_ack {
                store
                    .append_cj_fact(Body::DispatchDeferred(InputDispatchDeferred {
                        command_id: input.command_id.clone(),
                        dispatch_attempt: 1,
                        reason: "generation_closed".into(),
                    }))
                    .unwrap();
            }
            if !closed_ack {
                store.mark_terminal(&input.command_id, 1).unwrap();
            }
            let thread = StoreThread::new(store);
            let (relay, _rx) = mpsc::channel(1);
            let manager = ExecutionManager::new_with_runtime_dir(
                ExecutionConfig::default(),
                thread.client(),
                relay,
                Some(root.path().join("runtime")),
            );
            let (_tx, rx) = mpsc::unbounded_channel();
            let mut actor = Actor::new(manager.shared.clone(), execution, 1, rx);
            actor.finished = !transmitted && !closed_ack;
            if closed_ack {
                actor.journal_closed = true;
                actor
                    .handed
                    .insert((Uuid::parse_str(&input.command_id).unwrap(), 1));
                actor
                    .on_deliver_ack(DeliverAck {
                        command_id: input.command_id.clone(),
                        dispatch_attempt: 1,
                        result: "execution_closed".into(),
                    })
                    .await
                    .unwrap();
            }
            actor.on_command(request.clone()).await.unwrap();
            let queued = actor.waiting.pop_front();
            drop(actor);
            let (terminal, facts) = thread
                .client()
                .call(move |slot| {
                    let store = open(slot)?;
                    let terminal = store.command_state(&request.command_id)?.unwrap().terminal;
                    let facts = store
                        .cj_records_from(1, usize::MAX)?
                        .into_iter()
                        .filter_map(|record| record.body.and_then(|body| body.body))
                        .filter(|body| match body {
                            Body::CancelWon(fact) => {
                                cancel
                                    && fact.command_id == input.command_id
                                    && fact.dispatch_attempt == 1
                            }
                            Body::InputWithdrawn(fact) => {
                                !cancel
                                    && fact.command_id == input.command_id
                                    && fact.dispatch_attempt == 1
                            }
                            _ => false,
                        })
                        .count();
                    Ok((terminal, facts))
                })
                .await
                .unwrap();
            manager.shutdown().await;
            thread.close().await.unwrap();
            assert_eq!(queued.is_some(), transmitted);
            assert_ne!(terminal, transmitted);
            assert_eq!(facts, usize::from(!transmitted));
        }
    }

    #[tokio::test]
    async fn g2_334_deferred_delivery_still_owes_control_outcome() {
        g2_334_terminal_delivery_control(false, false).await;
    }

    #[tokio::test]
    async fn g2_334_transmitted_delivery_still_needs_supervisor_control() {
        g2_334_terminal_delivery_control(true, false).await;
    }

    #[tokio::test]
    async fn g2_334_supervisor_closed_delivery_still_owes_control_outcome() {
        g2_334_terminal_delivery_control(false, true).await;
    }

    async fn g2_335_torn_control_compaction(cancel: bool) {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let execution = Uuid::now_v7();
        let (input, request) = input_control_test_commands(execution, cancel);
        let (_, unrelated) = input_control_test_commands(execution, !cancel);
        let mut store = WorkerStore::open(&data).unwrap();
        for command in [&input, &request, &unrelated] {
            store.accept_command(command).unwrap();
        }
        let outcome = if cancel {
            Body::CancelWon(InputCancelWon {
                command_id: input.command_id.clone(),
                dispatch_attempt: 1,
            })
        } else {
            Body::InputWithdrawn(InputWithdrawn {
                command_id: input.command_id.clone(),
                dispatch_attempt: 1,
            })
        };
        let seq = store.append_cj_fact(outcome).unwrap();
        store.mark_terminal(&input.command_id, 1).unwrap();
        assert!(
            !store
                .command_state(&request.command_id)
                .unwrap()
                .unwrap()
                .terminal
        );
        drop(store);

        let mut store = WorkerStore::open(&data).unwrap();
        store.on_cj_ack(seq).unwrap();
        assert_eq!(store.cj_cursor().unwrap().first_stored_seq, seq + 1);
        drop(store);
        let store = WorkerStore::open(&data).unwrap();
        assert_eq!(store.cj_cursor().unwrap().first_stored_seq, seq + 1);
        assert!(
            store
                .cj_records_from(seq + 1, usize::MAX)
                .unwrap()
                .is_empty()
        );
        drop(store);

        let store = WorkerStore::open(&data).unwrap();
        let replay = store.inbox_command(&request.command_id, 1).unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), execution, 1, rx);
        if let Some(replay) = replay {
            actor.on_command(replay).await.unwrap();
        }
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();

        let store = WorkerStore::open(&data).unwrap();
        assert!(
            store
                .command_state(&request.command_id)
                .unwrap()
                .unwrap()
                .terminal
        );
        assert!(
            !store
                .command_state(&unrelated.command_id)
                .unwrap()
                .unwrap()
                .terminal
        );
        assert_eq!(
            store.cj_last_seq(),
            seq,
            "replay repeated the compacted control outcome"
        );
    }

    #[tokio::test]
    async fn g2_335_torn_cancel_replay_after_cj_compaction() {
        g2_335_torn_control_compaction(true).await;
    }

    #[tokio::test]
    async fn g2_335_torn_withdraw_replay_after_cj_compaction() {
        g2_335_torn_control_compaction(false).await;
    }

    async fn review_326_managed_cancellation(cancel: bool, torn: bool, newer: bool) {
        use crate::store::NamedGoLocalOptInAuthorized;
        use canterlot_proto::worker::v1::{GoInput, GoPricing};
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let mut store = WorkerStore::open(&data).unwrap();
        store.set_restore_generation(Uuid::now_v7()).unwrap();
        let release = canterlot_proto::release::ReleaseGates::tests_with_go_execution();
        let admission = store
            .activate_named_go_local_opt_in(
                NamedGoLocalOptInAuthorized::from_release_gate(release).unwrap(),
            )
            .unwrap()
            .admission()
            .unwrap();
        let execution = Uuid::now_v7();
        let mut input = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: execution.to_string(),
            execution_generation: 1,
            kind: Some(Kind::GoInput(GoInput {
                binding: Some(GoExecutionBinding {
                    account: "go-primary".into(),
                    profile_id: Uuid::now_v7().to_string(),
                    binding_revision: Uuid::now_v7().to_string(),
                    harness: "opencode".into(),
                    model: "opencode-go/deepseek-v4.1-flash".into(),
                    pricing: GoPricing::Paid as i32,
                }),
                input: Some(DeliverInput {
                    conversation_id: Uuid::now_v7().to_string(),
                    input_id: Uuid::now_v7().to_string(),
                    content: vec![review_326_attachment()],
                    ..Default::default()
                }),
            })),
        };
        assert!(matches!(
            store
                .accept_named_command_authorized(&input, admission)
                .unwrap(),
            crate::store::Accept::Stored { .. }
        ));
        let target = input.command_id.clone();
        let (kind, outcome) = if cancel {
            (
                Kind::CancelInput(CancelInput {
                    target_command_id: target.clone(),
                    target_dispatch_attempt: 1,
                }),
                Body::CancelWon(InputCancelWon {
                    command_id: target.clone(),
                    dispatch_attempt: 1,
                }),
            )
        } else {
            (
                Kind::WithdrawInput(WithdrawInput {
                    target_command_id: target.clone(),
                    target_dispatch_attempt: 1,
                }),
                Body::InputWithdrawn(InputWithdrawn {
                    command_id: target.clone(),
                    dispatch_attempt: 1,
                }),
            )
        };
        let request = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: execution.to_string(),
            execution_generation: 1,
            kind: Some(kind),
        };
        let unrelated = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: execution.to_string(),
            execution_generation: 1,
            kind: Some(Kind::StopExecution(Default::default())),
        };
        for command in [&request, &unrelated] {
            assert!(matches!(
                store.accept_command(command).unwrap(),
                crate::store::Accept::Stored { .. }
            ));
        }
        if torn {
            // На этой границе результат уже пережил сбой, а квитанции ещё нет.
            store.append_cj_fact(outcome.clone()).unwrap();
        }
        if newer {
            input.dispatch_attempt = 2;
            assert!(matches!(
                store
                    .accept_named_command_authorized(&input, admission)
                    .unwrap(),
                crate::store::Accept::Redelivered { .. }
            ));
        }
        drop(store);
        let thread = StoreThread::new(WorkerStore::open(&data).unwrap());
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let (tx, rx) = mpsc::unbounded_channel();
        manager.shared.actors.lock().unwrap().insert(execution, tx);
        let mut actor = Actor::new(manager.shared.clone(), execution, 1, rx);
        review_326_replay(&manager, &mut actor, &request).await;
        let count = thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                assert!(store.command_state(&request.command_id)?.unwrap().terminal);
                assert!(
                    !store
                        .command_state(&unrelated.command_id)?
                        .unwrap()
                        .terminal
                );
                assert_eq!(store.command_state(&target)?.unwrap().terminal, !newer);
                Ok(store
                    .cj_records_from(1, usize::MAX)?
                    .into_iter()
                    .filter(|record| {
                        record.body.as_ref().and_then(|b| b.body.as_ref()) == Some(&outcome)
                    })
                    .count())
            })
            .await
            .unwrap();
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn review_326_torn_managed_cancel_replays_without_duplicate() {
        review_326_managed_cancellation(true, true, false).await;
    }

    #[tokio::test]
    async fn review_326_torn_managed_withdraw_replays_without_duplicate() {
        review_326_managed_cancellation(false, true, false).await;
    }

    #[tokio::test]
    async fn review_326_first_cancellation_and_withdrawal_still_close_the_target() {
        for cancel in [true, false] {
            review_326_managed_cancellation(cancel, false, false).await;
        }
    }

    #[tokio::test]
    async fn review_326_torn_cancellations_do_not_touch_newer_attempts() {
        for cancel in [true, false] {
            review_326_managed_cancellation(cancel, true, true).await;
        }
    }

    #[tokio::test]
    async fn g2_347_native_spawn_failure_leaves_shared_store_writable() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let execution = Uuid::now_v7();
        let start = native_route_command(&Uuid::now_v7().to_string(), execution, 1);
        let binding = crate::go_execution::native_command_binding(&start).unwrap();
        let generation = binding.restore_generation.parse().unwrap();
        let Some(Kind::GoNativeStart(operation)) = &start.kind else {
            unreachable!()
        };
        let conversation = operation
            .start
            .as_ref()
            .unwrap()
            .conversation_id
            .parse()
            .unwrap();
        let admitted = start.clone();
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                store.set_restore_generation(generation)?;
                let admission = store
                    .activate_native_go_local_opt_in(
                        crate::store::NativeGoLocalOptInAuthorized::for_test(),
                    )?
                    .admission()
                    .unwrap();
                assert!(matches!(
                    store.accept_native_command_authorized(&admitted, admission, false)?,
                    crate::store::Accept::Stored { .. }
                ));
                Ok(())
            })
            .await
            .unwrap();
        catalog_execution(&manager.shared, execution, conversation, 1);
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), execution, 1, rx);
        let failure = actor.spawn_failed(&start, false, "ipc_path_too_long").await;
        let ordinary = thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                let command = Command {
                    command_id: Uuid::now_v7().to_string(),
                    dispatch_attempt: 1,
                    execution_id: Uuid::now_v7().to_string(),
                    execution_generation: 1,
                    kind: Some(Kind::CancelInput(CancelInput::default())),
                };
                Ok(store.accept_command(&command)?)
            })
            .await;
        drop(actor);
        let state = manager.shared.infos.lock().unwrap()[&execution]
            .state
            .clone();
        manager.shutdown().await;
        thread.close().await.unwrap();
        assert!(!failure.expect("native spawn refusal must be durable"));
        assert!(matches!(
            ordinary.unwrap(),
            crate::store::Accept::Stored { .. }
        ));
        assert_eq!(state, "failed");
    }

    #[tokio::test]
    async fn g2_425_interrupted_initial_route_clears_phantom_start() {
        for (superseded, stop_queued) in [(false, false), (true, false), (true, true)] {
            let (root, thread, manager, _relay) = catalog_environment().await;
            manager.configure_adapters(
                None,
                None,
                Some(crate::config::OpenCodeConfig::default()),
                None,
            );
            let execution = Uuid::now_v7();
            let mut first = native_route_command(&Uuid::now_v7().to_string(), execution, 1);
            configure_watch_native_start(root.path(), &manager, &mut first);
            let Some(Kind::GoNativeStart(operation)) = first.kind.clone() else {
                unreachable!()
            };
            let binding = operation.binding.unwrap();
            let profile = crate::machine::go_native::acquire_profile_lease(
                &root.path().join("store"),
                &binding.native_profile_id,
            )
            .unwrap();
            let start = operation.start.unwrap();
            let generation = binding.restore_generation.parse().unwrap();
            let conversation = start.conversation_id.parse().unwrap();
            let roots = [root.path().to_path_buf()];
            if let Err(reason) =
                validate_with_roots(&manager.shared, &first, &start, conversation, &roots)
                    .await
                    .unwrap()
            {
                panic!("initial Start fixture failed validation: {reason}");
            }
            let admission = thread
                .client()
                .call(move |slot| {
                    let store = open(slot)?;
                    store.set_restore_generation(generation)?;
                    Ok(store
                        .activate_native_go_local_opt_in(
                            crate::store::NativeGoLocalOptInAuthorized::for_test(),
                        )?
                        .admission()
                        .unwrap())
                })
                .await
                .unwrap();
            let connection = Uuid::now_v7();
            let original = manager.native_hub_link(connection, Some(admission));
            let dispatch = original.dispatch.clone().unwrap();
            let issued = first.clone();
            thread
                .client()
                .call(move |slot| {
                    assert!(matches!(
                        dispatch.admit(open(slot)?, &issued, true)?,
                        crate::store::Accept::Stored { .. }
                    ));
                    Ok(())
                })
                .await
                .unwrap();
            let (reached, entered) = tokio::sync::oneshot::channel();
            let (resume, wait) = tokio::sync::oneshot::channel();
            *manager.shared.native_receipt_barrier.lock().unwrap() = Some((reached, wait));
            catalog_execution(&manager.shared, execution, conversation, 1);
            manager.shared.with_info(execution, |info| {
                info.state = "starting".into();
                info.attached = false;
            });
            let actor_shared = manager.shared.clone();
            let request = SpawnRequest {
                command: first.clone(),
                start: start.clone(),
                workdir: root.path().to_path_buf(),
                source: None,
                conversation_id: conversation,
                named: None,
                native: Some(NativeSpawn {
                    spec: crate::supervisor::NativeGoSpec {
                        machine_id: binding.target_machine_id.parse().unwrap(),
                        restore_generation: generation,
                        go_profiles: Default::default(),
                    },
                    binding,
                    dispatch: original.dispatch.clone().unwrap(),
                }),
            };
            let (tx, rx) = mpsc::unbounded_channel();
            let mut actor = Actor::new(actor_shared, execution, 1, rx);
            actor.registration = Some(tx.downgrade());
            manager.shared.actors.lock().unwrap().insert(execution, tx);
            let task = tokio::spawn(actor.run(Start::Spawn(Box::new(request))));
            tokio::time::timeout(Duration::from_secs(5), entered)
                .await
                .unwrap()
                .unwrap();
            let mut reissue = first.clone();
            let replacement = if superseded {
                reissue.dispatch_attempt += 1;
                None
            } else {
                Some(manager.native_hub_link(connection, Some(admission)))
            };
            let current = replacement
                .as_ref()
                .unwrap_or(&original)
                .dispatch
                .clone()
                .unwrap();
            let received = reissue.clone();
            let authority = current.clone();
            thread
                .client()
                .call(move |slot| {
                    let accept = authority.admit(open(slot)?, &received, true)?;
                    if superseded {
                        assert!(matches!(accept, crate::store::Accept::Redelivered { .. }));
                    } else {
                        assert_eq!(accept, crate::store::Accept::Duplicate);
                    }
                    Ok(())
                })
                .await
                .unwrap();
            let mut stop_ids = Vec::new();
            if stop_queued {
                for execution_generation in [2, 1] {
                    let stop = Command {
                        command_id: Uuid::now_v7().to_string(),
                        dispatch_attempt: 1,
                        execution_id: execution.to_string(),
                        execution_generation,
                        kind: Some(Kind::StopExecution(Default::default())),
                    };
                    let stored = stop.clone();
                    let accept = thread
                        .client()
                        .call(move |slot| Ok(open(slot)?.accept_command(&stored)?))
                        .await
                        .unwrap();
                    stop_ids.push(stop.command_id.clone());
                    manager.handle(stop, accept).await.unwrap();
                }
            }
            resume.send(()).unwrap();
            task.await.unwrap();
            drop(profile);
            assert_eq!(
                manager
                    .shared
                    .native_receipt_current(&reissue, &current)
                    .await
                    .unwrap(),
                !stop_queued
            );
            if stop_queued {
                drop(replacement);
                drop(original);
                manager.shutdown().await;
                thread.close().await.unwrap();
                let reopened = WorkerStore::open(&root.path().join("store")).unwrap();
                assert!(reopened.native_start_cancelled(execution, 1));
                assert!(!reopened.native_start_cancelled(execution, 2));
                assert!(
                    reopened
                        .command_state(&reissue.command_id)
                        .unwrap()
                        .unwrap()
                        .terminal
                );
                for id in stop_ids {
                    assert!(reopened.command_state(&id).unwrap().unwrap().terminal);
                }
                assert!(reopened.ownership().get(execution).is_none());
                continue;
            }
            let validation = validate_with_roots(
                &manager.shared,
                &reissue,
                &start,
                conversation,
                &[root.path().to_path_buf()],
            )
            .await
            .unwrap();
            drop(replacement);
            drop(original);
            manager.shutdown().await;
            thread.close().await.unwrap();
            let reopened = WorkerStore::open(&root.path().join("store")).unwrap();
            assert_eq!(
                reopened
                    .inbox_command(&reissue.command_id, reissue.dispatch_attempt)
                    .unwrap(),
                Some(reissue)
            );
            assert!(reopened.ownership().get(execution).is_none());
            if let Err(reason) = validation {
                panic!("interrupted Start failed reissue validation: {reason}");
            }
        }
    }

    #[tokio::test]
    async fn g2_425_retry_preserves_replacement_actor_and_forwards_stop() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let execution = Uuid::now_v7();
        let conversation = Uuid::now_v7();
        catalog_execution(&manager.shared, execution, conversation, 1);
        let (old_tx, old_rx) = mpsc::unbounded_channel();
        let mut old = Actor::new(manager.shared.clone(), execution, 1, old_rx);
        old.registration = Some(old_tx.downgrade());
        let (replacement, mut incoming) = mpsc::unbounded_channel();
        manager
            .shared
            .actors
            .lock()
            .unwrap()
            .insert(execution, replacement.clone());
        manager.shared.with_info(execution, |info| {
            info.state = "starting".into();
            info.attached = false;
        });
        let stop = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: execution.to_string(),
            execution_generation: 1,
            kind: Some(Kind::StopExecution(Default::default())),
        };
        let stored = stop.clone();
        thread
            .client()
            .call(move |slot| {
                assert!(matches!(
                    open(slot)?.accept_command(&stored)?,
                    crate::store::Accept::Stored { .. }
                ));
                Ok(())
            })
            .await
            .unwrap();
        old.retry_unprepared_start().await.unwrap();
        let kept = manager
            .shared
            .actors
            .lock()
            .unwrap()
            .get(&execution)
            .is_some_and(|sender| sender.same_channel(&replacement));
        let snapshot = manager
            .shared
            .infos
            .lock()
            .unwrap()
            .contains_key(&execution);
        let forwarded = matches!(incoming.try_recv(), Ok(Msg::Command(command)) if command == stop);
        drop(old);
        manager.shared.actors.lock().unwrap().remove(&execution);
        manager.shutdown().await;
        thread.close().await.unwrap();
        assert!(kept && snapshot && forwarded);
    }

    #[tokio::test]
    async fn g2_425_unowned_start_settles_only_on_matching_stop() {
        let (root, thread, manager, _relay) = catalog_environment().await;
        let execution = Uuid::now_v7();
        let start = native_route_command(&Uuid::now_v7().to_string(), execution, 1);
        let generation = crate::go_execution::native_command_binding(&start)
            .unwrap()
            .restore_generation
            .parse()
            .unwrap();
        let admitted = start.clone();
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                store.set_restore_generation(generation)?;
                let admission = store
                    .activate_native_go_local_opt_in(
                        crate::store::NativeGoLocalOptInAuthorized::for_test(),
                    )?
                    .admission()
                    .unwrap();
                assert!(matches!(
                    store.accept_native_command_authorized(&admitted, admission, false)?,
                    crate::store::Accept::Stored { .. }
                ));
                Ok(())
            })
            .await
            .unwrap();
        let mut stops = Vec::new();
        for execution_generation in [2, 1] {
            let stop = Command {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                execution_id: start.execution_id.clone(),
                execution_generation,
                kind: Some(Kind::StopExecution(Default::default())),
            };
            let stored = stop.clone();
            let accept = thread
                .client()
                .call(move |slot| Ok(open(slot)?.accept_command(&stored)?))
                .await
                .unwrap();
            manager.handle(stop.clone(), accept).await.unwrap();
            stops.push(stop);
            if execution_generation == 2 {
                let pending = start.clone();
                thread
                    .client()
                    .call(move |slot| {
                        let store = open(slot)?;
                        assert_eq!(
                            store.inbox_command(&pending.command_id, pending.dispatch_attempt)?,
                            Some(pending)
                        );
                        assert!(!store.native_start_cancelled(execution, 1));
                        Ok(())
                    })
                    .await
                    .unwrap();
            }
        }
        manager.shutdown().await;
        thread.close().await.unwrap();
        let reopened = WorkerStore::open(&root.path().join("store")).unwrap();
        assert!(reopened.ownership().get(execution).is_none());
        for stop in stops {
            assert!(
                reopened
                    .command_state(&stop.command_id)
                    .unwrap()
                    .unwrap()
                    .terminal
            );
        }
        assert!(reopened.native_start_cancelled(execution, 1));
        assert!(!reopened.native_start_cancelled(execution, 2));
        assert!(
            reopened
                .command_state(&start.command_id)
                .unwrap()
                .unwrap()
                .terminal,
            "matching Stop left unowned Start pending"
        );
    }

    #[tokio::test]
    async fn g2_452_released_start_recovers_missing_cancellation_fact() {
        exercise_interrupted_native_cancellation(true, false).await;
    }

    #[tokio::test]
    async fn g2_452_terminal_stop_recovers_superseding_start() {
        exercise_interrupted_native_cancellation(false, false).await;
    }

    #[tokio::test]
    async fn g2_452_acknowledged_cancellation_recovers_without_duplicate() {
        exercise_interrupted_native_cancellation(true, true).await;
        exercise_interrupted_native_cancellation(false, true).await;
    }

    async fn exercise_interrupted_native_cancellation(owned: bool, fact_acked: bool) {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let execution = Uuid::now_v7();
        let mut start = native_route_command(&Uuid::now_v7().to_string(), execution, 1);
        let mut stop = Command {
            command_id: Uuid::now_v7().to_string(),
            kind: Some(Kind::StopExecution(Default::default())),
            ..start.clone()
        };
        let stale_stop = Command {
            command_id: Uuid::now_v7().to_string(),
            execution_generation: 2,
            ..stop.clone()
        };
        let before = {
            let mut store = WorkerStore::open(&data).unwrap();
            let binding = crate::go_execution::native_command_binding(&start)
                .unwrap()
                .clone();
            store
                .set_restore_generation(binding.restore_generation.parse().unwrap())
                .unwrap();
            let admission = store
                .activate_native_go_local_opt_in(
                    crate::store::NativeGoLocalOptInAuthorized::for_test(),
                )
                .unwrap()
                .admission()
                .unwrap();
            assert!(matches!(
                store
                    .accept_native_command_authorized(&start, admission, false)
                    .unwrap(),
                crate::store::Accept::Stored { .. }
            ));
            if owned {
                let Some(Kind::GoNativeStart(operation)) = &start.kind else {
                    unreachable!()
                };
                let mut owner = Ownership {
                    execution_id: start.execution_id.clone(),
                    generation: start.execution_generation,
                    conversation_id: operation.start.as_ref().unwrap().conversation_id.clone(),
                    phase: OwnershipPhase::Spawning as i32,
                    go_native_binding: Some(binding),
                    ..Default::default()
                };
                assert!(
                    store
                        .reserve_native_start_preparation(&start, admission)
                        .unwrap()
                );
                store
                    .append_native_ownership_authorized(owner.clone(), admission)
                    .unwrap();
                owner.phase = OwnershipPhase::Released as i32;
                owner.released_reason = "start_cancelled".into();
                store.update_ownership(owner).unwrap();
            } else {
                start.dispatch_attempt += 1;
                assert!(matches!(
                    store
                        .accept_native_command_authorized(&start, admission, false)
                        .unwrap(),
                    crate::store::Accept::Redelivered { .. }
                ));
            }
            assert!(matches!(
                store.accept_command(&stop).unwrap(),
                crate::store::Accept::Stored { .. }
            ));
            stop.dispatch_attempt += 1;
            assert!(matches!(
                store.accept_command(&stop).unwrap(),
                crate::store::Accept::Redelivered { .. }
            ));
            store.mark_terminal(&stop.command_id, 1).unwrap();
            assert!(matches!(
                store.inbox_command(&stop.command_id, stop.dispatch_attempt),
                Ok(Some(ref pending)) if pending == &stop
            ));
            assert!(matches!(
                store.accept_command(&stale_stop).unwrap(),
                crate::store::Accept::Stored { .. }
            ));
            if !owned || fact_acked {
                store
                    .append_cj_fact(Body::ExecutionState(ExecutionState {
                        execution_id: execution.to_string(),
                        generation: 1,
                        state: "stopped".into(),
                        outcome: "start_cancelled".into(),
                        ..Default::default()
                    }))
                    .unwrap();
            }
            if !owned {
                // Старый актор погасил Stop между попытками погасить первую и вторую выдачи.
                store.mark_terminal(&start.command_id, 1).unwrap();
                store
                    .mark_terminal(&stop.command_id, stop.dispatch_attempt)
                    .unwrap();
            }
            let before = store.cj_last_seq();
            if fact_acked {
                store.on_cj_ack(before).unwrap();
            }
            before
        };
        for replay in 0..3 {
            let thread = StoreThread::new(WorkerStore::open(&data).unwrap());
            let (relay, _rx) = mpsc::channel(1);
            let manager = ExecutionManager::new_with_runtime_dir(
                ExecutionConfig::default(),
                thread.client(),
                relay,
                Some(root.path().join("runtime")),
            );
            assert!(manager.startup_verify().await.unwrap().is_empty());
            manager.shutdown().await;
            thread.close().await.unwrap();
            let mut store = WorkerStore::open(&data).unwrap();
            assert!(
                store.native_start_cancelled(execution, 1),
                "released Start lost its cancellation fact"
            );
            let current = store.command_state(&start.command_id).unwrap().unwrap();
            assert_eq!(current.attempt, start.dispatch_attempt);
            assert!(
                current.terminal,
                "superseding Start was left pending after Stop"
            );
            assert!(!current.transmitted);
            let stop_receipt = store.command_state(&stop.command_id).unwrap().unwrap();
            assert_eq!(stop_receipt.attempt, stop.dispatch_attempt);
            assert!(stop_receipt.terminal);
            assert!(
                store
                    .command_state(&stale_stop.command_id)
                    .unwrap()
                    .unwrap()
                    .terminal
            );
            assert!(!store.native_start_cancelled(execution, 2));
            let last = before + u64::from(owned && !fact_acked);
            assert_eq!(store.cj_last_seq(), last);
            let acked = store.cj_cursor().unwrap().acked_seq_known_to_worker;
            let facts = store
                .cj_records_from(acked + 1, usize::MAX)
                .unwrap()
                .into_iter()
                .filter_map(|record| match record.body.and_then(|body| body.body) {
                    Some(Body::ExecutionState(fact)) => Some(fact),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if fact_acked || replay == 2 {
                assert!(facts.is_empty());
            } else {
                assert_eq!(facts.len(), 1);
                assert_eq!(facts[0].execution_id, execution.to_string());
                assert_eq!(facts[0].generation, 1);
                assert_eq!(facts[0].state, "stopped");
                assert_eq!(facts[0].outcome, "start_cancelled");
            }
            if replay == 1 {
                store.on_cj_ack(last).unwrap();
            }
            assert!(!data.join("executions").join(execution.to_string()).exists());
        }
    }

    #[tokio::test]
    async fn g2_349_durable_stop_fences_replacement_start_during_preparation() {
        let (root, thread, manager, _relay) = catalog_environment().await;
        let execution = Uuid::now_v7();
        let command = native_route_command(&Uuid::now_v7().to_string(), execution, 1);
        let Some(Kind::GoNativeStart(operation)) = command.kind.clone() else {
            unreachable!()
        };
        let binding = operation.binding.unwrap();
        let start = operation.start.unwrap();
        let generation = binding.restore_generation.parse().unwrap();
        let admitted = command.clone();
        let admission = thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                store.set_restore_generation(generation)?;
                let admission = store
                    .activate_native_go_local_opt_in(
                        crate::store::NativeGoLocalOptInAuthorized::for_test(),
                    )?
                    .admission()
                    .unwrap();
                assert!(matches!(
                    store.accept_native_command_authorized(&admitted, admission, false)?,
                    crate::store::Accept::Stored { .. }
                ));
                Ok(admission)
            })
            .await
            .unwrap();
        let link = manager.native_hub_link(Uuid::now_v7(), Some(admission));
        let (reached, prepared) = tokio::sync::oneshot::channel();
        let (resume, wait) = tokio::sync::oneshot::channel();
        *manager.shared.native_preparation_barrier.lock().unwrap() = Some((reached, wait));
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), execution, 1, rx);
        let first = command.clone();
        let dispatch = link.dispatch.clone().unwrap();
        explicitly_reissue_native(&thread, &dispatch, &command).await;
        let workdir = root.path().to_path_buf();
        let task = tokio::spawn(async move {
            actor
                .spawn_sequence(SpawnRequest {
                    command: first,
                    conversation_id: start.conversation_id.parse().unwrap(),
                    start,
                    named: None,
                    source: None,
                    native: Some(NativeSpawn {
                        spec: crate::supervisor::NativeGoSpec {
                            machine_id: binding.target_machine_id.parse().unwrap(),
                            restore_generation: generation,
                            go_profiles: std::collections::BTreeMap::from([(
                                binding.profile_name.clone(),
                                crate::config::NativeGoProfileConfig {
                                    opencode_worker_data: false,
                                    opencode_home: Some(workdir.clone()),
                                    pi_home: None,
                                    revision: binding.native_revision.clone(),
                                    usage_source: binding.usage_source.clone(),
                                },
                            )]),
                        },
                        binding,
                        dispatch,
                    }),
                    workdir,
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), prepared)
            .await
            .unwrap()
            .unwrap();
        let start_id = command.command_id.clone();
        let matching_stop = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            kind: Some(Kind::StopExecution(Default::default())),
            ..command.clone()
        };
        let foreign_stop = Command {
            command_id: Uuid::now_v7().to_string(),
            execution_generation: 2,
            ..matching_stop.clone()
        };
        let stop_ids = [
            matching_stop.command_id.clone(),
            foreign_stop.command_id.clone(),
        ];
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                let mut replacement = command;
                replacement.dispatch_attempt = 2;
                assert!(matches!(
                    store.accept_native_command_authorized(&replacement, admission, false)?,
                    crate::store::Accept::Redelivered { .. }
                ));
                assert!(matches!(
                    store.accept_command(&foreign_stop)?,
                    crate::store::Accept::Stored { .. }
                ));
                assert!(matches!(
                    store.accept_command(&matching_stop)?,
                    crate::store::Accept::Stored { .. }
                ));
                Ok(())
            })
            .await
            .unwrap();
        resume.send(()).unwrap();
        assert!(!task.await.unwrap().unwrap());
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                let current = store.command_state(&start_id)?.unwrap();
                assert_eq!(current.attempt, 2);
                assert!(current.terminal);
                assert!(store.command_state(&stop_ids[0])?.unwrap().terminal);
                assert!(!store.command_state(&stop_ids[1])?.unwrap().terminal);
                assert!(store.native_start_cancelled(execution, 1));
                assert!(!store.native_start_cancelled(execution, 2));
                assert!(store.ownership().get(execution).is_none());
                Ok(())
            })
            .await
            .unwrap();
        assert!(
            !root
                .path()
                .join("store/executions")
                .join(execution.to_string())
                .join("supervisor.log")
                .exists()
        );
        drop(link);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn g2_349_reopened_primary_start_reservation_settles_without_owner() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let execution = Uuid::now_v7();
        let command = native_route_command(&Uuid::now_v7().to_string(), execution, 1);
        let mut store = WorkerStore::open(&data).unwrap();
        let generation = crate::go_execution::native_command_binding(&command)
            .unwrap()
            .restore_generation
            .parse()
            .unwrap();
        store.set_restore_generation(generation).unwrap();
        let admission = store
            .activate_native_go_local_opt_in(crate::store::NativeGoLocalOptInAuthorized::for_test())
            .unwrap()
            .admission()
            .unwrap();
        assert!(matches!(
            store
                .accept_native_command_authorized(&command, admission, false)
                .unwrap(),
            crate::store::Accept::Stored { .. }
        ));
        assert!(
            store
                .reserve_native_start_preparation(&command, admission)
                .unwrap()
        );
        assert!(store.ownership().get(execution).is_none());
        drop(store);

        let mut store = WorkerStore::open(&data).unwrap();
        let admission = store
            .activate_native_go_local_opt_in(crate::store::NativeGoLocalOptInAuthorized::for_test())
            .unwrap()
            .admission()
            .unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new(ExecutionConfig::default(), thread.client(), relay);
        let link = manager.native_hub_link(Uuid::now_v7(), Some(admission));
        explicitly_reissue_native(&thread, link.dispatch.as_ref().unwrap(), &command).await;
        reject_pending_native(
            &manager.shared,
            &command,
            link.dispatch.as_ref().unwrap(),
            "local_native_identity_unavailable",
        )
        .await
        .unwrap();
        let id = command.command_id;
        let terminal = thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                Ok(store.command_state(&id)?.unwrap().terminal)
            })
            .await
            .unwrap();
        drop(link);
        manager.shutdown().await;
        thread.close().await.unwrap();
        assert!(
            terminal,
            "exact start reservation before ownership must settle on permanent drift"
        );
    }

    #[tokio::test]
    async fn g2_347_slow_fetch_respects_authority_across_retry_and_reconnect() {
        use crate::attachments::{AttachmentSource, ChunkStream};
        use canterlot_proto::worker::v1::GoNativeInput;
        use std::sync::atomic::AtomicUsize;

        #[derive(Default)]
        struct PausedSource {
            opened: AtomicUsize,
            entered: tokio::sync::Notify,
        }
        #[async_trait::async_trait]
        impl AttachmentSource for PausedSource {
            async fn open(&self, _id: Uuid, _offset: u64) -> Result<ChunkStream, FetchError> {
                self.opened.fetch_add(1, Ordering::SeqCst);
                self.entered.notify_one();
                std::future::pending().await
            }
        }

        let (root, thread, manager, _relay) = catalog_environment().await;
        let execution = Uuid::now_v7();
        let launch = native_route_command(&Uuid::now_v7().to_string(), execution, 1);
        let journal = Uuid::now_v7();
        let (admission, owner) = g2_352_attached_start(&thread, &launch, journal, true).await;
        let block = review_326_attachment();
        let Some(content_block::Block::Attachment(reference)) = block.block.clone() else {
            unreachable!()
        };
        let command = Command {
            command_id: Uuid::now_v7().to_string(),
            kind: Some(Kind::GoNativeInput(GoNativeInput {
                binding: owner.go_native_binding,
                input: Some(DeliverInput {
                    conversation_id: owner.conversation_id,
                    input_id: Uuid::now_v7().to_string(),
                    content: vec![block.clone()],
                    ..Default::default()
                }),
            })),
            ..launch
        };
        let stored = command.clone();
        let before = thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                assert!(matches!(
                    store.accept_native_command_authorized(&stored, admission, true)?,
                    crate::store::Accept::Stored { .. }
                ));
                Ok(store.cj_cursor()?.last_seq)
            })
            .await
            .unwrap();
        let key = native_key(&command).unwrap();
        let (sender, receiver) = mpsc::unbounded_channel();
        manager
            .shared
            .actors
            .lock()
            .unwrap()
            .insert(execution, sender);
        let mut actor = Actor::new(manager.shared.clone(), execution, 1, receiver);
        actor.attachments = Some(Arc::new(
            AttachmentStore::with_slots(root.path(), manager.shared.fetch_slots.clone()).unwrap(),
        ));

        let first = Arc::new(PausedSource::default());
        let next = Arc::new(PausedSource::default());
        manager.set_attachment_source(Some(first.clone()));
        let connection = Uuid::now_v7();
        let link = manager.native_hub_link(connection, Some(admission));
        let dispatch = link.dispatch.as_ref().unwrap().for_input_offer();
        admit_test_input_offer(&thread, &dispatch, &command, journal).await;
        actor.native_fetch_dispatch.insert(key, dispatch.clone());
        actor.start_fetch(command.clone(), vec![reference.clone()]);
        tokio::time::timeout(Duration::from_secs(5), first.entered.notified())
            .await
            .unwrap();
        actor
            .deliver_native_input(command.clone(), vec![block.clone()], key, dispatch.clone())
            .await
            .unwrap();
        assert_eq!(first.opened.load(Ordering::SeqCst), 1);

        drop(link);
        manager.set_attachment_source(Some(next.clone()));
        let task = &mut actor.fetching.get_mut(&key).unwrap().task;
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.opened.load(Ordering::SeqCst), 0);
        actor.fetching.remove(&key);
        let reconnected = manager.native_hub_link(connection, Some(admission));
        let replacement = reconnected.dispatch.as_ref().unwrap().for_input_offer();
        admit_test_input_offer(&thread, &replacement, &command, journal).await;
        actor.native_fetch_dispatch.insert(key, replacement);
        actor.start_fetch(command, vec![reference.clone()]);
        tokio::time::timeout(Duration::from_secs(5), next.entered.notified())
            .await
            .unwrap();
        actor
            .on_msg(Msg::AttachmentProgress {
                key,
                native_link: Some(dispatch.clone()),
                attachment_id: reference.attachment_id,
                result: Ok(()),
                retryable: false,
            })
            .await
            .unwrap();
        actor
            .on_msg(Msg::FetchFinished {
                key,
                native_link: Some(dispatch.clone()),
                files: Err(FetchError::NotFound),
            })
            .await
            .unwrap();
        assert!(actor.fetching.contains_key(&key));
        assert_eq!(next.opened.load(Ordering::SeqCst), 1);
        let after = thread
            .client()
            .call(move |slot| Ok(open(slot)?.cj_cursor()?.last_seq))
            .await
            .unwrap();
        assert_eq!(before, after);
        actor.cancel_fetch(key).await;
        drop(actor);
        drop(reconnected);
        manager.shared.actors.lock().unwrap().remove(&execution);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    async fn g2_352_attached_start(
        thread: &StoreThread,
        command: &Command,
        journal: Uuid,
        issued: bool,
    ) -> (crate::store::NativeGoAdmissionAuthorized, Ownership) {
        let Some(Kind::GoNativeStart(operation)) = command.kind.clone() else {
            unreachable!()
        };
        let binding = operation.binding.unwrap();
        let generation = binding.restore_generation.parse().unwrap();
        let command = command.clone();
        let owner = Ownership {
            execution_id: command.execution_id.clone(),
            generation: command.execution_generation,
            conversation_id: operation.start.unwrap().conversation_id,
            phase: OwnershipPhase::Spawning as i32,
            go_native_binding: Some(binding),
            ..Default::default()
        };
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                store.set_restore_generation(generation)?;
                let admission = store
                    .activate_native_go_local_opt_in(
                        crate::store::NativeGoLocalOptInAuthorized::for_test(),
                    )?
                    .admission()
                    .unwrap();
                assert!(matches!(
                    store.accept_native_command_authorized(&command, admission, false)?,
                    crate::store::Accept::Stored { .. }
                ));
                assert!(store.reserve_native_start_preparation(&command, admission)?);
                store.append_native_ownership_authorized(owner.clone(), admission)?;
                let attached = Ownership {
                    phase: OwnershipPhase::Attached as i32,
                    sj_journal_id: journal.to_string(),
                    ..owner
                };
                store.update_ownership(attached.clone())?;
                if issued {
                    assert!(store.reserve_native_handoff(&command, admission)?.is_some());
                }
                Ok((admission, attached))
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn g2_353_lost_watcher_keeps_stop_through_reclamation() {
        for reported in [false, true] {
            exercise_native_watch_handover(reported, true, true).await;
        }
    }

    #[tokio::test]
    async fn g2_353_reclaimed_native_start_launches_once_without_stop() {
        exercise_native_watch_handover(true, true, false).await;
    }

    #[tokio::test]
    async fn g2_353_confirmed_lost_exit_settles_unissued_start_and_stop() {
        exercise_native_watch_handover(true, false, true).await;
    }

    fn configure_watch_native_start(root: &Path, manager: &ExecutionManager, start: &mut Command) {
        use std::os::unix::fs::DirBuilderExt;

        let Some(Kind::GoNativeStart(operation)) = &mut start.kind else {
            unreachable!()
        };
        let binding = operation.binding.as_mut().unwrap();
        operation.start.as_mut().unwrap().workdir = root.to_str().unwrap().to_owned();
        let prepared = root.join("prepared");
        fs::DirBuilder::new().mode(0o700).create(&prepared).unwrap();
        let directory = root.join("store");
        let config: crate::config::WorkerConfig = toml::from_str(&format!(
            r#"
hub_url = "https://hub.example.invalid"
ca_cert = "/srv/ca.pem"
token_file = "/srv/token"
machine_id = "{}"
installation_id = "{}"
restore_generation = "{}"
data_dir = "{}"
[execution]
allowed_workdir_roots = ["{}"]
[go_profiles.open-launch]
opencode_home = "{}"
revision = "{}"
usage_source = "reader-open"
"#,
            binding.target_machine_id,
            Uuid::now_v7(),
            binding.restore_generation,
            directory.display(),
            root.display(),
            prepared.display(),
            binding.native_revision,
        ))
        .unwrap();
        let mut identities = crate::machine::go_native::reconcile_profiles(&config);
        binding.native_profile_id = identities.pop().unwrap().native_profile_id;
        let quota = crate::go_profiles::GoProfiles::new(&directory)
            .create(
                "reader-open",
                &["opencode".into()],
                true,
                true,
                b"synthetic-quota-key",
            )
            .unwrap();
        binding.source_profile_id = quota.profile_id;
        binding.source_binding_revision = quota.binding_revision;
        manager.set_native_config(Arc::new(config), None);
    }

    async fn exercise_native_watch_handover(reported: bool, reclaim: bool, with_stop: bool) {
        use tokio::io::AsyncReadExt;

        let (root, thread, manager, mut relay) = catalog_environment().await;
        let execution = Uuid::now_v7();
        let mut start = native_route_command(&Uuid::now_v7().to_string(), execution, 1);
        configure_watch_native_start(root.path(), &manager, &mut start);
        let directory = root.path().join("store");
        let journal = Uuid::now_v7();
        let (admission, owner) = g2_352_attached_start(&thread, &start, journal, false).await;
        let link = manager.native_hub_link(Uuid::now_v7(), Some(admission));
        if reclaim && !with_stop {
            explicitly_reissue_native(&thread, link.dispatch.as_ref().unwrap(), &start).await;
        }
        catalog_execution(
            &manager.shared,
            execution,
            owner.conversation_id.parse().unwrap(),
            1,
        );
        report_owner_lost(&manager.shared, execution, 1)
            .await
            .unwrap();
        let stop = with_stop.then(|| Command {
            command_id: Uuid::now_v7().to_string(),
            kind: Some(Kind::StopExecution(Default::default())),
            ..start.clone()
        });
        let store_stop = stop.clone();
        let owner = thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                if reported {
                    store.on_cj_ack(store.cj_cursor()?.last_seq)?;
                }
                if let Some(stop) = store_stop {
                    assert!(matches!(
                        store.accept_command(&stop)?,
                        crate::store::Accept::Stored { .. }
                    ));
                }
                Ok(store.ownership().get(execution).unwrap().clone())
            })
            .await
            .unwrap();
        assert_eq!(is_reported(&owner), reported);
        assert_eq!(is_orphaned(&owner), !reported);
        let mut peer = None;
        let linked = if reclaim {
            let socket = root.path().join("test-supervisor.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let secret = b"synthetic-attach";
            let (attached, remote) = tokio::join!(
                spawn::connect_attach(
                    &socket,
                    secret,
                    execution,
                    1,
                    Some(std::process::id()),
                    None
                ),
                async {
                    let (mut client, _) = listener.accept().await.unwrap();
                    assert!(
                        matches!(read_catalog_down(&mut client).await, down::Msg::Attach(attach)
                        if attach.execution_id == execution.to_string() && attach.secret == secret)
                    );
                    write_catalog_up(
                        &mut client,
                        up::Msg::Attached(canterlot_proto::worker::ipc::Attached {
                            sj_journal_id: journal.to_string(),
                            ipc_capabilities: vec![IPC_CAP_GO_NATIVE_EXECUTION_V1.into()],
                            ..Default::default()
                        }),
                    )
                    .await;
                    client
                },
            );
            peer = Some(remote);
            Some(attached.unwrap())
        } else {
            None
        };
        lost::drive_watch_handover(&manager.shared, owner, stop.clone(), linked)
            .await
            .unwrap();
        let mut closure_stop = stop.clone();
        if let Some(peer) = &mut peer {
            let frame = read_catalog_down(peer).await;
            if let Some(stop) = stop.as_ref() {
                assert!(
                    matches!(frame, down::Msg::Stop(request) if request.command_id == stop.command_id),
                    "matching durable Stop must reach the reclaimed supervisor before Start"
                );
            } else {
                assert!(
                    matches!(frame, down::Msg::GoNativeStart(frame) if frame.command.as_ref() == Some(&start))
                );
                let dispatch = link.dispatch.clone().unwrap();
                manager
                    .route_durable_native(start.clone(), dispatch)
                    .await
                    .unwrap();
                let control = Command {
                    command_id: Uuid::now_v7().to_string(),
                    kind: Some(Kind::StopExecution(Default::default())),
                    ..start.clone()
                };
                let durable = control.clone();
                let accepted = thread
                    .client()
                    .call(move |slot| Ok(open(slot)?.accept_command(&durable)?))
                    .await
                    .unwrap();
                manager.handle(control.clone(), accepted).await.unwrap();
                closure_stop = Some(control.clone());
                assert!(
                    matches!(read_catalog_down(peer).await, down::Msg::Stop(request)
                    if request.command_id == control.command_id)
                );
            }
            write_catalog_up(
                peer,
                up::Msg::SjBatch(SjBatch {
                    journal_id: journal.to_string(),
                    records: vec![canterlot_proto::worker::v1::JournalRecord {
                        seq: 1,
                        body: Some(canterlot_proto::worker::v1::RecordBody {
                            body: Some(Body::JournalClosed(
                                canterlot_proto::worker::v1::JournalClosed {
                                    execution_id: execution.to_string(),
                                    generation: 1,
                                    reason: "stopped".into(),
                                },
                            )),
                        }),
                    }],
                }),
            )
            .await;
            let relayed = tokio::time::timeout(Duration::from_secs(5), relay.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(relayed.journal_id, journal);
            manager.on_sj_ack(journal, 1);
            assert!(
                matches!(read_catalog_down(peer).await, down::Msg::SjAck(ack) if ack.up_to_seq == 1)
            );
            let closed = tokio::time::timeout(Duration::from_secs(5), peer.read(&mut [0]))
                .await
                .expect("IPC closes after the acknowledged journal")
                .unwrap();
            assert_eq!(
                closed, 0,
                "no additional Start or Stop frame through closure"
            );
        }
        let start_id = start.command_id;
        drop(link);
        manager.shutdown().await;
        thread.close().await.unwrap();
        let store = WorkerStore::open(&directory).unwrap();
        assert_eq!(
            store.ownership().get(execution).unwrap().phase,
            OwnershipPhase::Released as i32
        );
        assert!(store.command_state(&start_id).unwrap().unwrap().terminal);
        assert!(
            store
                .command_state(&closure_stop.unwrap().command_id)
                .unwrap()
                .unwrap()
                .terminal
        );
    }

    #[tokio::test]
    async fn g2_352_lost_owner_keeps_issued_start_for_reclamation() {
        let (_root, thread, manager, _relay) = catalog_environment().await;
        let execution = Uuid::now_v7();
        let command = native_route_command(&Uuid::now_v7().to_string(), execution, 1);
        let (admission, _) = g2_352_attached_start(&thread, &command, Uuid::now_v7(), true).await;
        report_owner_lost(&manager.shared, execution, 1)
            .await
            .unwrap();
        // Это тот же ответ, которым пользуется наблюдатель при повторе Start.
        answer_without_execution(&manager.shared, &command)
            .await
            .unwrap();
        let original = command.clone();
        let pending = thread
            .client()
            .call(move |slot| {
                Ok(open(slot)?.inbox_command(&original.command_id, original.dispatch_attempt)?)
            })
            .await
            .unwrap();
        let original = pending
            .as_ref()
            .expect("recoverable start remains pending")
            .clone();
        reclaim_owner(&manager.shared, execution, 1).await.unwrap();
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                assert!(matches!(
                    store.reserve_native_handoff(&original, admission)?,
                    Some(crate::store::NativeHandoffReservation::Existing)
                ));
                assert!(!store.native_start_preparation_only(&original));
                Ok(())
            })
            .await
            .unwrap();
        manager.shutdown().await;
        thread.close().await.unwrap();
        assert_eq!(pending, Some(command));
    }

    #[tokio::test]
    async fn g2_353_restored_start_loses_unwritten_proof_on_uncertain_retry() {
        let (root, thread, manager, _relay) = catalog_environment().await;
        let command = native_route_command(&Uuid::now_v7().to_string(), Uuid::now_v7(), 1);
        let (admission, _) = g2_352_attached_start(&thread, &command, Uuid::now_v7(), false).await;
        let checked = command.clone();
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                let Some(crate::store::NativeHandoffReservation::FirstStart(proof)) =
                    store.reserve_native_handoff(&checked, admission)?
                else {
                    panic!("first dispatch reservation")
                };
                assert!(store.restore_unwritten_native_start(proof)?);
                store.on_cj_ack(store.cj_cursor()?.last_seq)?;
                Ok(())
            })
            .await
            .unwrap();
        manager.shutdown().await;
        thread.close().await.unwrap();

        let directory = root.path().join("store");
        let mut reopened = WorkerStore::open(&directory).unwrap();
        assert!(reopened.native_start_preparation_only(&command));
        let admission = reopened
            .activate_native_go_local_opt_in(crate::store::NativeGoLocalOptInAuthorized::for_test())
            .unwrap()
            .admission()
            .unwrap();
        assert!(matches!(
            reopened
                .reserve_native_handoff(&command, admission)
                .unwrap(),
            Some(crate::store::NativeHandoffReservation::FirstStart(_))
        ));
        // Потеря процесса после начала выдачи лишает следующий процесс доказательства.
        drop(reopened);
        let mut after_loss = WorkerStore::open(&directory).unwrap();
        assert!(!after_loss.native_start_preparation_only(&command));
        let admission = after_loss
            .activate_native_go_local_opt_in(crate::store::NativeGoLocalOptInAuthorized::for_test())
            .unwrap()
            .admission()
            .unwrap();
        assert!(matches!(
            after_loss
                .reserve_native_handoff(&command, admission)
                .unwrap(),
            Some(crate::store::NativeHandoffReservation::Existing)
        ));
    }

    #[tokio::test]
    async fn g2_352_ordinary_stop_settles_native_start_without_negotiation() {
        let (root, thread, manager, _relay) = catalog_environment().await;
        let execution = Uuid::now_v7();
        let start = native_route_command(&Uuid::now_v7().to_string(), execution, 1);
        let journal = Uuid::now_v7();
        let (_, owner) = g2_352_attached_start(&thread, &start, journal, false).await;
        let stop = Command {
            command_id: Uuid::now_v7().to_string(),
            kind: Some(Kind::StopExecution(Default::default())),
            ..start.clone()
        };
        let admitted_stop = stop.clone();
        thread
            .client()
            .call(move |slot| {
                assert!(matches!(
                    open(slot)?.accept_command(&admitted_stop)?,
                    crate::store::Accept::Stored { .. }
                ));
                Ok(())
            })
            .await
            .unwrap();
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), execution, 1, rx);
        let (local, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let (read, write) = local.into_split();
        actor.native_binding = owner.go_native_binding;
        actor.relink(spawn::Linked {
            read,
            write,
            attached: canterlot_proto::worker::ipc::Attached {
                sj_journal_id: journal.to_string(),
                ipc_capabilities: vec![IPC_CAP_GO_NATIVE_EXECUTION_V1.into()],
                ..Default::default()
            },
        });
        actor.on_command(stop.clone()).await.unwrap();
        assert!(
            matches!(read_catalog_down(&mut peer).await, down::Msg::Stop(request)
            if request.command_id == stop.command_id)
        );
        write_catalog_up(
            &mut peer,
            up::Msg::SjBatch(SjBatch {
                journal_id: journal.to_string(),
                records: vec![canterlot_proto::worker::v1::JournalRecord {
                    seq: 1,
                    body: Some(canterlot_proto::worker::v1::RecordBody {
                        body: Some(Body::JournalClosed(
                            canterlot_proto::worker::v1::JournalClosed {
                                execution_id: execution.to_string(),
                                generation: 1,
                                ..Default::default()
                            },
                        )),
                    }),
                }],
            }),
        )
        .await;
        let Some(Up::Msg(batch)) = recv_up(&mut actor.link).await else {
            panic!("missing SJ close")
        };
        actor.on_up(batch).await.unwrap();
        actor.on_ack(1).await.unwrap();
        assert!(matches!(
            read_catalog_down(&mut peer).await,
            down::Msg::SjAck(_)
        ));
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        assert_eq!(
            store.ownership().get(execution).unwrap().phase,
            OwnershipPhase::Released as i32
        );
        assert!(
            store
                .command_state(&start.command_id)
                .unwrap()
                .unwrap()
                .terminal
        );
    }

    #[tokio::test]
    async fn g2_314_actor_native_frames_are_pinned_to_receipts_and_live_links() {
        exercise_native_actor_after_cancelled_reservation(NativeActorCase::LegacyFrames).await;
    }

    #[tokio::test]
    async fn g2_352_unwritten_start_can_stop_on_drift_after_cancellation() {
        exercise_native_actor_after_cancelled_reservation(NativeActorCase::DriftedStart).await;
    }

    #[tokio::test]
    async fn g2_498_bare_native_input_never_writes_after_cli_start_or_replacement() {
        exercise_native_actor_after_cancelled_reservation(NativeActorCase::BareInputRecovery).await;
    }

    #[derive(PartialEq)]
    enum NativeActorCase {
        LegacyFrames,
        DriftedStart,
        BareInputRecovery,
    }

    async fn exercise_native_actor_after_cancelled_reservation(case: NativeActorCase) {
        use canterlot_proto::worker::v1::{
            CompactSession, GoNativeCompact, GoNativeInput, GoNativeSteer, SteerInput,
        };
        use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
        use std::{mem::MaybeUninit, os::unix::fs::DirBuilderExt};

        let (root, thread, manager, _relay) = catalog_environment().await;
        let execution = Uuid::now_v7();
        let mut start = native_route_command(&Uuid::now_v7().to_string(), execution, 1);
        let Some(Kind::GoNativeStart(operation)) = &mut start.kind else {
            unreachable!();
        };
        let binding = operation.binding.as_mut().unwrap();
        let prepared = root.path().join("prepared");
        fs::DirBuilder::new().mode(0o700).create(&prepared).unwrap();
        let directory = root.path().join("store");
        let text = format!(
            r#"
hub_url = "https://hub.example.invalid"
ca_cert = "/srv/ca.pem"
token_file = "/srv/token"
machine_id = "{}"
installation_id = "{}"
restore_generation = "{}"
data_dir = "{}"
[execution]
allowed_workdir_roots = ["{}"]
[go_profiles.open-launch]
opencode_home = "{}"
revision = "{}"
usage_source = "reader-open"
"#,
            binding.target_machine_id,
            Uuid::now_v7(),
            binding.restore_generation,
            directory.display(),
            root.path().display(),
            prepared.display(),
            binding.native_revision,
        );
        let config_path = root.path().join("worker.toml");
        fs::write(&config_path, &text).unwrap();
        let config = crate::config::load(&config_path).unwrap();
        let mut prepared_profiles = crate::machine::go_native::reconcile_profiles(&config);
        binding.native_profile_id = prepared_profiles.pop().unwrap().native_profile_id;
        let profiles = crate::go_profiles::GoProfiles::new(&directory);
        let source = profiles
            .create(
                "reader-open",
                &["opencode".into()],
                true,
                true,
                b"synthetic-quota-key",
            )
            .unwrap();
        binding.source_profile_id = source.profile_id;
        binding.source_binding_revision = source.binding_revision;
        let key_file = profiles
            .acquire("reader-open")
            .unwrap()
            .key_file()
            .to_owned();
        let watcher = inotify::init(CreateFlags::NONBLOCK).unwrap();
        inotify::add_watch(&watcher, &key_file, WatchFlags::OPEN).unwrap();
        let start_body = operation.start.as_mut().unwrap();
        start_body.workdir = root.path().to_str().unwrap().into();
        let conversation_id = start_body.conversation_id.clone();
        let binding = binding.clone();
        let generation = config.restore_generation;
        thread
            .client()
            .call(move |slot| Ok(open(slot)?.set_restore_generation(generation)?))
            .await
            .unwrap();
        manager.set_native_config(Arc::new(config), Some(config_path.clone()));
        let admission = manager
            .activate_local_native_go(
                canterlot_proto::release::ReleaseGates::tests_with_go_native_execution(),
            )
            .await
            .unwrap()
            .unwrap();
        let first = manager.native_hub_link(Uuid::now_v7(), Some(admission));
        let stale = first.dispatch.clone().unwrap();
        drop(first);
        let link = manager.native_hub_link(Uuid::now_v7(), Some(admission));
        let live = link.dispatch.clone().unwrap();
        catalog_execution(
            &manager.shared,
            execution,
            conversation_id.parse().unwrap(),
            1,
        );
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), execution, 1, rx);
        actor.native_binding = Some(binding.clone());
        actor.start_command = Some(start.clone());
        let (local, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let (read, write) = local.into_split();
        let journal = Uuid::now_v7();
        actor.relink(spawn::Linked {
            read,
            write,
            attached: canterlot_proto::worker::ipc::Attached {
                sj_journal_id: journal.to_string(),
                ipc_capabilities: vec![IPC_CAP_GO_NATIVE_EXECUTION_V1.into()],
                ..Default::default()
            },
        });

        let input = |kind| Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            kind: Some(kind),
            ..start.clone()
        };
        let prompt = input(Kind::GoNativeInput(GoNativeInput {
            binding: Some(binding.clone()),
            input: Some(DeliverInput {
                conversation_id: conversation_id.clone(),
                input_id: Uuid::now_v7().to_string(),
                ..Default::default()
            }),
        }));
        let steer = input(Kind::GoNativeSteer(GoNativeSteer {
            binding: Some(binding.clone()),
            steer: Some(SteerInput {
                conversation_id: conversation_id.clone(),
                input_id: Uuid::now_v7().to_string(),
                expected_running_command_id: prompt.command_id.clone(),
                ..Default::default()
            }),
        }));
        let compact = input(Kind::GoNativeCompact(GoNativeCompact {
            binding: Some(binding.clone()),
            compact: Some(CompactSession {}),
        }));
        let old_peer = input(steer.kind.clone().unwrap());
        let drifted = input(steer.kind.clone().unwrap());
        let ambiguous = input(prompt.kind.clone().unwrap());
        let mut queued = input(prompt.kind.clone().unwrap());
        let Some(Kind::GoNativeInput(operation)) = &mut queued.kind else {
            unreachable!()
        };
        operation
            .input
            .as_mut()
            .unwrap()
            .content
            .push(review_326_attachment());
        let queued_key = native_key(&queued).unwrap();

        let owned_start = start.clone();
        let owner = Ownership {
            execution_id: start.execution_id.clone(),
            generation: start.execution_generation,
            conversation_id: conversation_id.clone(),
            phase: OwnershipPhase::Spawning as i32,
            go_native_binding: Some(binding.clone()),
            ..Default::default()
        };
        let attached_owner = Ownership {
            phase: OwnershipPhase::Attached as i32,
            sj_journal_id: journal.to_string(),
            ..owner.clone()
        };
        let check = [
            start.clone(),
            prompt.clone(),
            steer.clone(),
            compact.clone(),
            old_peer.clone(),
            drifted.clone(),
            ambiguous.clone(),
            queued.clone(),
        ];
        let authority = live.clone();
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                for command in check {
                    let acceptance = if matches!(command.kind, Some(Kind::GoNativeInput(_))) {
                        // Исторические записи, созданные до обязательного предложения.
                        store.accept_native_command_authorized(&command, admission, true)?
                    } else {
                        authority.admit(store, &command, true)?
                    };
                    assert!(matches!(acceptance, crate::store::Accept::Stored { .. }));
                }
                assert!(store.reserve_native_start_preparation(&owned_start, admission)?);
                store.append_native_ownership_authorized(owner, admission)?;
                store.update_ownership(attached_owner)?;
                Ok(())
            })
            .await
            .unwrap();

        actor.on_native_command(start.clone(), stale).await.unwrap();
        assert_eq!(
            peer.try_read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let (committed, reservation_ready) = tokio::sync::oneshot::channel();
        let (resume, wait) = tokio::sync::oneshot::channel();
        *manager.shared.native_handoff_barrier.lock().unwrap() = Some((committed, wait));
        let (attempted, ()) = tokio::join!(
            actor.on_native_command(start.clone(), live.clone()),
            async {
                tokio::time::timeout(Duration::from_secs(5), reservation_ready)
                    .await
                    .unwrap()
                    .unwrap();
                drop(link);
                resume.send(()).unwrap();
            },
        );
        attempted.unwrap();
        let command = start.clone();
        assert!(
            thread
                .client()
                .call(move |slot| { Ok(open(slot)?.native_start_preparation_only(&command)) })
                .await
                .unwrap(),
            "cancellation before polling IPC must preserve the durable unwritten proof"
        );
        assert_eq!(
            peer.try_read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let link = manager.native_hub_link(Uuid::now_v7(), Some(admission));
        let live = link.dispatch.clone().unwrap();
        actor
            .on_native_command(start.clone(), live.clone())
            .await
            .unwrap();
        actor
            .on_native_command(compact.clone(), live.clone())
            .await
            .unwrap();
        assert_eq!(
            peer.try_read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        for command in [&start, &steer, &compact, &old_peer, &drifted] {
            explicitly_reissue_native(&thread, &live, command).await;
        }
        if case == NativeActorCase::DriftedStart {
            let changed = Uuid::now_v7().to_string();
            fs::write(
                &config_path,
                text.replace(&binding.native_revision, &changed),
            )
            .unwrap();
            actor.supervisor = Some((0, 0));
            actor.on_native_command(start.clone(), live).await.unwrap();
            assert!(matches!(
                read_catalog_down(&mut peer).await,
                down::Msg::Stop(_)
            ));
            thread
                .client()
                .call(|slot| {
                    let store = open(slot)?;
                    let up_to = store.cj_cursor()?.last_seq;
                    Ok(store.on_cj_ack(up_to)?)
                })
                .await
                .unwrap();
            drop(actor);
            drop(link);
            manager.shutdown().await;
            thread.close().await.unwrap();
            let reopened = WorkerStore::open(&directory).unwrap();
            assert!(
                reopened
                    .command_state(&start.command_id)
                    .unwrap()
                    .unwrap()
                    .terminal
            );
            let owner = reopened.ownership().get(execution).unwrap().clone();
            assert_eq!(owner.phase, OwnershipPhase::Attached as i32);
            assert!(reopened.native_start_abort_pending(&owner));

            let thread = StoreThread::new(reopened);
            let (relay, mut records) = mpsc::channel(1);
            let manager = ExecutionManager::new(ExecutionConfig::default(), thread.client(), relay);
            catalog_execution(
                &manager.shared,
                execution,
                conversation_id.parse().unwrap(),
                1,
            );
            let (local, mut peer) = tokio::net::UnixStream::pair().unwrap();
            let (read, write) = local.into_split();
            let linked = spawn::Linked {
                read,
                write,
                attached: canterlot_proto::worker::ipc::Attached {
                    sj_journal_id: journal.to_string(),
                    ipc_capabilities: vec![IPC_CAP_GO_NATIVE_EXECUTION_V1.into()],
                    ..Default::default()
                },
            };
            spawn_actor(
                &manager.shared,
                execution,
                Start::Reattach(Box::new((linked, owner))),
            );
            assert!(matches!(
                read_catalog_down(&mut peer).await,
                down::Msg::Stop(_)
            ));
            write_catalog_up(
                &mut peer,
                up::Msg::SjBatch(SjBatch {
                    journal_id: journal.to_string(),
                    records: vec![canterlot_proto::worker::v1::JournalRecord {
                        seq: 1,
                        body: Some(canterlot_proto::worker::v1::RecordBody {
                            body: Some(Body::JournalClosed(
                                canterlot_proto::worker::v1::JournalClosed {
                                    execution_id: start.execution_id.clone(),
                                    generation: start.execution_generation,
                                    reason: "stopped".into(),
                                },
                            )),
                        }),
                    }],
                }),
            )
            .await;
            let batch = tokio::time::timeout(Duration::from_secs(5), records.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(batch.journal_id, journal);
            manager.on_sj_ack(journal, 1);
            assert!(
                matches!(read_catalog_down(&mut peer).await, down::Msg::SjAck(ack) if ack.up_to_seq == 1)
            );
            use tokio::io::AsyncReadExt;
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), peer.read(&mut [0]))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
            manager.shutdown().await;
            thread.close().await.unwrap();
            let cleaned = WorkerStore::open(&directory).unwrap();
            assert_eq!(
                cleaned.ownership().get(execution).unwrap().phase,
                OwnershipPhase::Released as i32
            );
            return;
        }
        actor
            .on_native_command(start.clone(), live.clone())
            .await
            .unwrap();
        assert!(
            matches!(read_catalog_down(&mut peer).await, down::Msg::GoNativeStart(frame)
            if frame.command == Some(start))
        );
        actor.ipc_caps.remove(IPC_CAP_GO_NATIVE_EXECUTION_V1);
        actor
            .on_native_command(old_peer.clone(), live.clone())
            .await
            .unwrap();
        assert_eq!(
            peer.try_read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let (reconnected, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let (read, write) = reconnected.into_split();
        actor.relink(spawn::Linked {
            read,
            write,
            attached: canterlot_proto::worker::ipc::Attached {
                sj_journal_id: journal.to_string(),
                ipc_capabilities: vec![IPC_CAP_GO_NATIVE_EXECUTION_V1.into()],
                ..Default::default()
            },
        });
        actor
            .on_native_command(prompt.clone(), live.clone())
            .await
            .unwrap();
        for command in [&steer, &compact] {
            actor
                .on_native_command(command.clone(), live.clone())
                .await
                .unwrap();
        }
        let pending = [&prompt, &steer, &compact].map(|command| command.command_id.clone());
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                for id in pending {
                    assert!(
                        !store.command_state(&id)?.unwrap().terminal,
                        "attach before the CliStarted reply must keep the operation pending"
                    );
                }
                Ok(())
            })
            .await
            .unwrap();
        write_catalog_up(&mut peer, up::Msg::CliStarted(CliStarted::default())).await;
        let Some(Up::Msg(ack)) = recv_up(&mut actor.link).await else {
            panic!("missing CliStarted reply")
        };
        actor.on_up(ack).await.unwrap();
        if case == NativeActorCase::BareInputRecovery {
            let pending = std::mem::take(&mut actor.pending);
            for message in pending {
                if matches!(&message, Msg::NativeCommand(command, _) if command == &prompt) {
                    actor.on_msg(message).await.unwrap();
                }
            }
            // Вливание служит границей чтения после обработки старого ввода.
            actor
                .on_native_command(steer.clone(), live.clone())
                .await
                .unwrap();
            let first = read_catalog_down(&mut peer).await;
            let (after_started, boundary) = match &first {
                down::Msg::GoNativeDeliver(frame)
                    if frame
                        .deliver
                        .as_ref()
                        .and_then(|item| item.command.as_ref())
                        == Some(&prompt) =>
                {
                    (true, read_catalog_down(&mut peer).await)
                }
                _ => (false, first),
            };
            assert!(matches!(boundary, down::Msg::GoNativeDeliver(frame)
                if frame.deliver.as_ref().and_then(|item| item.command.as_ref()) == Some(&steer)));

            let replacement = manager.native_hub_link(live.connection_id, Some(admission));
            let dispatch = replacement.dispatch.as_ref().unwrap();
            let (local, peer) = tokio::net::UnixStream::pair().unwrap();
            let (read, write) = local.into_split();
            actor.relink(spawn::Linked {
                read,
                write,
                attached: canterlot_proto::worker::ipc::Attached {
                    sj_journal_id: journal.to_string(),
                    ipc_capabilities: vec![IPC_CAP_GO_NATIVE_EXECUTION_V1.into()],
                    ..Default::default()
                },
            });
            let command = prompt.clone();
            let authority = dispatch.clone();
            let granted = thread
                .client()
                .call(move |slot| {
                    let _outcome = authority.admit(open(slot)?, &command, true)?;
                    Ok(authority.permits(&command))
                })
                .await
                .unwrap();
            actor
                .on_native_command(prompt.clone(), dispatch.clone())
                .await
                .unwrap();
            let mut peer = peer.into_std().unwrap();
            let after_replacement = match std::io::Read::read(&mut peer, &mut [0]) {
                Ok(1) => true,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => false,
                result => panic!("unexpected IPC state after replay: {result:?}"),
            };
            let reserved = thread
                .client()
                .call(move |slot| {
                    Ok(open(slot)?
                        .native_handoff_reserved(&prompt.command_id, prompt.dispatch_attempt))
                })
                .await
                .unwrap();
            drop(actor);
            drop(link);
            drop(replacement);
            manager.shutdown().await;
            thread.close().await.unwrap();

            assert_eq!(
                (after_started, granted, after_replacement, reserved),
                (false, false, false, false),
                "bare pending Input acquired authority (CliStarted, grant, replacement, handoff)"
            );
            return;
        }
        assert!(
            !actor.pending.iter().any(|message| {
                matches!(message, Msg::NativeCommand(command, _) if command == &prompt)
            }),
            "CliStarted cannot wake historical bare Input"
        );
        let mut byte = [0];
        assert_eq!(
            peer.try_read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        actor
            .on_native_command(steer.clone(), live.clone())
            .await
            .unwrap();
        assert!(
            matches!(read_catalog_down(&mut peer).await, down::Msg::GoNativeDeliver(frame)
            if frame.deliver.as_ref().and_then(|delivery| delivery.command.as_ref()) == Some(&steer))
        );
        actor
            .on_native_command(compact.clone(), live.clone())
            .await
            .unwrap();
        assert!(
            matches!(read_catalog_down(&mut peer).await, down::Msg::GoNativeCompact(frame)
            if frame.command == Some(compact.clone()))
        );

        let compact_id = compact.command_id.clone();
        let prompt_id = prompt.command_id.clone();
        let rejection_id = old_peer.command_id;
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                assert!(!store.command_state(&compact_id)?.unwrap().terminal);
                let mut conflicting = prompt.clone();
                let Some(Kind::GoNativeInput(native)) = &mut conflicting.kind else {
                    unreachable!()
                };
                native.input.as_mut().unwrap().content.push(ContentBlock {
                    block: Some(content_block::Block::Text(
                        canterlot_proto::worker::v1::TextBlock {
                            text: "Conflicting synthetic replay".into(),
                        },
                    )),
                });
                assert_eq!(
                    store.accept_native_command_authorized(&conflicting, admission, true)?,
                    crate::store::Accept::Collision
                );
                assert!(store.reserve_native_handoff(&prompt, admission)?.is_some());
                let mut advanced = prompt;
                advanced.dispatch_attempt += 1;
                assert_eq!(
                    store.accept_native_command_authorized(&advanced, admission, true)?,
                    crate::store::Accept::NativeRetryBlocked {
                        reason: "local_native_busy"
                    }
                );
                assert!(store.command_state(&rejection_id)?.unwrap().terminal);
                assert!(!store.command_state(&prompt_id)?.unwrap().transmitted);
                Ok(())
            })
            .await
            .unwrap();
        actor
            .on_batch(SjBatch {
                journal_id: journal.to_string(),
                records: vec![canterlot_proto::worker::v1::JournalRecord {
                    seq: 1,
                    body: Some(canterlot_proto::worker::v1::RecordBody {
                        body: Some(compaction_status(&compact, CompactionState::Completed)),
                    }),
                }],
            })
            .await
            .unwrap();
        let compact_id = compact.command_id;
        thread
            .client()
            .call(move |slot| {
                assert!(open(slot)?.command_state(&compact_id)?.unwrap().terminal);
                Ok(())
            })
            .await
            .unwrap();

        let reserved = [drifted.clone(), ambiguous.clone(), queued.clone()];
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                for command in reserved {
                    assert!(matches!(
                        store.reserve_native_handoff(&command, admission)?,
                        Some(crate::store::NativeHandoffReservation::New)
                    ));
                }
                Ok(())
            })
            .await
            .unwrap();
        actor.native_unwritten.insert(native_key(&drifted).unwrap());
        let (local, peer) = tokio::net::UnixStream::pair().unwrap();
        let (read, write) = local.into_split();
        actor.relink(spawn::Linked {
            read,
            write,
            attached: canterlot_proto::worker::ipc::Attached {
                sj_journal_id: journal.to_string(),
                ipc_capabilities: vec![IPC_CAP_GO_NATIVE_EXECUTION_V1.into()],
                received: vec![canterlot_proto::worker::ipc::ReceivedInput {
                    command_id: queued.command_id.clone(),
                    dispatch_attempt: 1,
                    state: "queued".into(),
                }],
                ..Default::default()
            },
        });
        let changed = Uuid::now_v7().to_string();
        fs::write(
            &config_path,
            text.replace(&binding.native_revision, &changed),
        )
        .unwrap();
        let [drifted_id, ambiguous_id, queued_id] =
            [&drifted, &ambiguous, &queued].map(|command| command.command_id.clone());
        actor
            .on_native_command(drifted, live.clone())
            .await
            .unwrap();
        actor
            .on_native_command(ambiguous, live.clone())
            .await
            .unwrap();
        actor.on_native_command(queued, live).await.unwrap();
        assert_eq!(
            peer.try_read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(actor.native_received.contains(&queued_key));
        assert!(!actor.fetching.contains_key(&queued_key));
        thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                assert!(store.command_state(&drifted_id)?.unwrap().terminal);
                for id in [ambiguous_id, queued_id] {
                    assert!(!store.command_state(&id)?.unwrap().terminal);
                }
                Ok(())
            })
            .await
            .unwrap();
        let mut buffer = [MaybeUninit::uninit(); 1024];
        let mut reader = inotify::Reader::new(&watcher, &mut buffer);
        assert!(matches!(reader.next(), Err(rustix::io::Errno::AGAIN)));
        let opened = fs::File::open(key_file).unwrap();
        assert!(
            reader
                .next()
                .unwrap()
                .events()
                .contains(inotify::ReadFlags::OPEN)
        );
        drop(opened);

        drop(actor);
        drop(link);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn go_native_commands_are_refused_by_route_and_actor_without_ipc_effects() {
        use canterlot_proto::release::ReleaseGates;
        use canterlot_proto::worker::v1::CommandRejected;
        use canterlot_proto::worker::v1::record_body::Body;
        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let execution = Uuid::now_v7();
        let id = |slot: u8| format!("00000000-0000-0000-0000-{slot:012x}");
        for (index, (release, hub, expected)) in [
            (
                ReleaseGates::tests_without_go_native_execution(),
                false,
                "capability_missing",
            ),
            (ReleaseGates::RELEASE, false, "capability_missing"),
            (
                ReleaseGates::tests_with_go_native_execution(),
                false,
                "capability_missing",
            ),
            (
                ReleaseGates::tests_with_go_native_execution(),
                true,
                "unsupported_command",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            manager.set_release_gates(release);
            manager.set_hub_go_native_execution(hub);
            let command = native_route_command(&id(0x61 + index as u8), execution, 1);
            let command_id = command.command_id.clone();
            manager
                .handle(command.clone(), crate::store::Accept::Stored { cj_seq: 0 })
                .await
                .unwrap();
            assert!(
                !manager
                    .shared
                    .actors
                    .lock()
                    .expect("actors lock")
                    .contains_key(&execution),
                "no actor is created for a native command"
            );
            let (reason, last_seq) = thread
                .client()
                .call(move |slot| {
                    let store = open(slot)?;
                    let reason =
                        store.cj_records_from(1, usize::MAX)?.iter().find_map(
                            |record| match record.body.as_ref().and_then(|b| b.body.as_ref()) {
                                Some(Body::CommandRejected(CommandRejected {
                                    command_id: found,
                                    dispatch_attempt,
                                    reason,
                                })) if found == &command_id && *dispatch_attempt == 1 => {
                                    Some(reason.clone())
                                }
                                _ => None,
                            },
                        );
                    Ok((reason, store.cj_cursor()?.last_seq))
                })
                .await
                .unwrap();
            assert_eq!(reason.as_deref(), Some(expected));
            // Повтор уже погашенной команды не создаёт нового факта.
            manager
                .handle(command, crate::store::Accept::Collision)
                .await
                .unwrap();
            let after = thread
                .client()
                .call(move |slot| Ok(open(slot)?.cj_cursor()?.last_seq))
                .await
                .unwrap();
            assert_eq!(after, last_seq);
        }

        // Тот же нативный отказ на акторе: отдельно проверяет согласование
        // сопровождения, не полагаясь на маршрут.
        manager.set_release_gates(ReleaseGates::tests_with_go_native_execution());
        manager.set_hub_go_native_execution(true);
        let (sender, receiver) = mpsc::unbounded_channel();
        let actor_id = Uuid::now_v7();
        let mut actor = Actor::new(manager.shared.clone(), actor_id, 1, receiver);
        drop(sender);
        let command = native_route_command(&id(0x52), actor_id, 1);
        let command_id = command.command_id.clone();
        actor.on_command(command).await.unwrap();
        let reason = thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                Ok(store
                    .cj_records_from(1, usize::MAX)?
                    .iter()
                    .find_map(
                        |record| match record.body.as_ref().and_then(|b| b.body.as_ref()) {
                            Some(Body::CommandRejected(CommandRejected {
                                command_id: found,
                                reason,
                                ..
                            })) if found == &command_id => Some(reason.clone()),
                            _ => None,
                        },
                    ))
            })
            .await
            .unwrap();
        assert_eq!(reason.as_deref(), Some("capability_missing"));
        actor.ipc_caps.insert(IPC_CAP_GO_NATIVE_EXECUTION_V1.into());
        let command = native_route_command(&id(0x53), actor_id, 1);
        let command_id = command.command_id.clone();
        actor.on_command(command).await.unwrap();
        let reason = thread
            .client()
            .call(move |slot| {
                let store = open(slot)?;
                Ok(store
                    .cj_records_from(1, usize::MAX)?
                    .iter()
                    .find_map(
                        |record| match record.body.as_ref().and_then(|b| b.body.as_ref()) {
                            Some(Body::CommandRejected(CommandRejected {
                                command_id: found,
                                reason,
                                ..
                            })) if found == &command_id => Some(reason.clone()),
                            _ => None,
                        },
                    ))
            })
            .await
            .unwrap();
        assert_eq!(reason.as_deref(), Some("unsupported_command"));
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }
}
