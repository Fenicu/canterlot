use std::{future::Future, net::SocketAddr, pin::Pin, sync::Arc};

use canterlot_proto::{
    enroll::v1::worker_enroll_server::WorkerEnrollServer,
    go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1,
    limits::MAX_MESSAGE_BYTES,
    worker::v1::{
        worker_control_server::WorkerControlServer, worker_data_server::WorkerDataServer, *,
    },
};
use prost::Message;
use sqlx::PgPool;
use tokio::{net::TcpListener, sync::mpsc};
use tokio_stream::{Stream, wrappers::TcpListenerStream};
use tokio_util::sync::{CancellationToken, DropGuard};
use tonic::{
    Status,
    transport::{
        Identity, Server, ServerTlsConfig,
        server::{Router, TcpIncoming},
    },
};
use uuid::Uuid;

use crate::{
    config::HubTimers,
    installation::Installation,
    session::{
        CAPABILITY_ALARMS_V1, CAPABILITY_BACKGROUND_V1, CAPABILITY_CLAUDE_HISTORIES_V1,
        CAPABILITY_CLI_VERSIONS_V1, CAPABILITY_CODEX_MULTIPLE_CHOICE_V1, CAPABILITY_COMPACT_V1,
        CAPABILITY_CREDENTIAL_EXPIRY_V1, CAPABILITY_EXEC_V1, CAPABILITY_GUARDED_INTERRUPT_V1,
        CAPABILITY_INLINE_NEXT_V1, CAPABILITY_INSTRUCTIONS_V1, CAPABILITY_LIMITS_FABLE_V1,
        CAPABILITY_NUDGE_V1, CAPABILITY_OWNER_EXIT_V1, CAPABILITY_OWNER_INSTRUCTIONS_V1,
        CAPABILITY_PATH_PROBE_V1, CAPABILITY_PILOT_V1, CAPABILITY_PROMPT_SUGGESTIONS_V1,
        CAPABILITY_PROVIDER_CREDITS_V1, CAPABILITY_RESOURCE_LEASE_V1, CAPABILITY_RUN_OUTCOME_V1,
        CAPABILITY_RUNNERS_V1, CAPABILITY_SCHEDULE_PRECHECK_V1, CAPABILITY_SECRET_REQUESTS_V2,
        CAPABILITY_SEND_NOW_V1, CAPABILITY_SESSION_TOOLS_V1, CAPABILITY_SIDE_CHAT_V1,
        CAPABILITY_SLASH_CATALOG_V1, CAPABILITY_TODO_V1, CAPABILITY_WATCHDOG_V1,
        CAPABILITY_WORKDIR_SUGGEST_V1, Registry,
    },
};

mod agent;
mod attachments;
mod auth;
mod control;
mod data;
mod diagnostics;
mod enroll;
mod media;
mod revocation;
mod runners;

use canterlot_proto::go_native_execution::{self, CAPABILITY_DATA_INCARNATION_V1};

pub const PROTOCOL_VERSION: u32 = canterlot_proto::limits::PROTOCOL_VERSION;
/// Одновременных вызовов инструментов агента на машину: ожидание держит слот,
/// поэтому без предела один воркер может занять пул базы сотнями `sessions.wait`.
pub const AGENT_CALLS_PER_MACHINE: usize = 32;
pub const KNOWN_CAPABILITIES: &[&str] = &[];
pub const KNOWN_OPTIONAL_CAPABILITIES: &[&str] = &[
    CAPABILITY_EXEC_V1,
    CAPABILITY_PILOT_V1,
    crate::session::CAPABILITY_GO_EXECUTION_V1,
    CAPABILITY_LIMITS_FABLE_V1,
    CAPABILITY_INSTRUCTIONS_V1,
    CAPABILITY_TODO_V1,
    CAPABILITY_COMPACT_V1,
    CAPABILITY_BACKGROUND_V1,
    CAPABILITY_SESSION_TOOLS_V1,
    crate::session::CAPABILITY_REMOTE_SPAWN_V1,
    crate::session::CAPABILITY_JOBS_INPLACE_V1,
    CAPABILITY_SEND_NOW_V1,
    CAPABILITY_GUARDED_INTERRUPT_V1,
    CAPABILITY_OWNER_EXIT_V1,
    CAPABILITY_WORKDIR_SUGGEST_V1,
    CAPABILITY_OWNER_INSTRUCTIONS_V1,
    crate::session::CAPABILITY_INSTRUCTIONS_WRITE_V1,
    CAPABILITY_CLAUDE_HISTORIES_V1,
    CAPABILITY_ALARMS_V1,
    CAPABILITY_NUDGE_V1,
    CAPABILITY_PATH_PROBE_V1,
    crate::session::CAPABILITY_GIT_MERGE_PROBE_V1,
    CAPABILITY_WATCHDOG_V1,
    CAPABILITY_PROMPT_SUGGESTIONS_V1,
    CAPABILITY_INLINE_NEXT_V1,
    CAPABILITY_CODEX_MULTIPLE_CHOICE_V1,
    CAPABILITY_RESOURCE_LEASE_V1,
    CAPABILITY_SIDE_CHAT_V1,
    CAPABILITY_RUN_OUTCOME_V1,
    CAPABILITY_SECRET_REQUESTS_V2,
    CAPABILITY_CREDENTIAL_EXPIRY_V1,
    CAPABILITY_PROVIDER_CREDITS_V1,
    CAPABILITY_CLI_VERSIONS_V1,
    CAPABILITY_SLASH_CATALOG_V1,
    crate::session::CAPABILITY_CLI_MISSING_V1,
    CAPABILITY_SCHEDULE_PRECHECK_V1,
    CAPABILITY_RUNNERS_V1,
    crate::session::CAPABILITY_SHUTDOWN_STOP_V1,
    crate::session::CAPABILITY_FORGET_CONVERSATION_V1,
    crate::session::CAPABILITY_JOURNAL_SEAL_V1,
    crate::session::CAPABILITY_GOALS_V1,
    crate::session::CAPABILITY_GO_DECLARATIONS_V1,
    crate::session::CAPABILITY_GO_NATIVE_CATALOG_V1,
    crate::session::CAPABILITY_GO_NATIVE_EXECUTION_V1,
    CAPABILITY_DATA_INCARNATION_V1,
    crate::memory::CAPABILITY_MEMORY_SCOPE_V1,
    crate::session::CAPABILITY_MCP_SERVERS_V1,
    crate::session::CAPABILITY_MCP_CONFIG_V1,
    crate::session::CAPABILITY_SESSION_CATALOG_CODEX_V1,
    crate::session::CAPABILITY_SESSION_CATALOG_PI_V1,
    crate::session::CAPABILITY_SESSION_CATALOG_OPENCODE_V1,
    crate::session::CAPABILITY_OPENCODE_CATALOG_V1,
    crate::session::CAPABILITY_OPENCODE_LOGIN_V1,
    crate::session::CAPABILITY_FORK_AT_V1_CLAUDE_CODE,
    crate::session::CAPABILITY_FORK_AT_V1_CODEX,
    crate::session::CAPABILITY_JOB_QUIET_V1,
    canterlot_proto::diagnostics::CAPABILITY,
];

#[tonic::async_trait]
/// ACK возвращается только после commit всех записей диапазона.
pub trait Ingest: Send + Sync {
    async fn reconcile(&self, machine_id: Uuid, report: ReconcileReport) -> Result<(), Status>;
    async fn machine_report(
        &self,
        _machine_id: Uuid,
        _connection_id: Uuid,
        _report: MachineReport,
    ) -> Result<(), Status> {
        Ok(())
    }
    /// Фиксация отчёта машины в порядке очереди CJ, без загрузки начальных снимков.
    async fn machine_report_commit(
        &self,
        machine_id: Uuid,
        link: crate::session::ReportLink,
        report: MachineReport,
    ) -> Result<(), Status> {
        self.machine_report(machine_id, link.connection_id, report)
            .await
    }
    /// Начальная выдача снимков после зафиксированного отчёта: может ждать базу
    /// отдельно от приёма CJ и команд.
    async fn machine_report_snapshot(
        &self,
        _machine_id: Uuid,
        _link: crate::session::ReportLink,
    ) -> Result<(), Status> {
        Ok(())
    }
    /// Повтор потерянного под давлением снимка без выбора и без нового опроса.
    async fn machine_report_snapshot_retry(
        &self,
        _machine_id: Uuid,
        _link: crate::session::ReportLink,
    ) -> Result<(), Status> {
        Ok(())
    }
    /// Есть ли для этой пары машина-соединение потерянный снимок к повтору.
    fn machine_report_snapshot_retry_pending(
        &self,
        _machine_id: Uuid,
        _link: crate::session::ReportLink,
    ) -> bool {
        false
    }
    /// Ожидает ли живое соединение завершения начальной синхронизации отчёта.
    fn machine_report_snapshot_pending(
        &self,
        _machine_id: Uuid,
        _link: crate::session::ReportLink,
    ) -> bool {
        false
    }
    async fn machine_metrics(
        &self,
        _machine_id: Uuid,
        _metrics: MachineMetrics,
        _sample: crate::machine_info::SampleTime,
    ) -> Result<(), Status> {
        Ok(())
    }
    async fn limits_report(&self, _machine_id: Uuid, _report: LimitsReport) -> Result<(), Status> {
        Ok(())
    }
    async fn limits_report_on_connection(
        &self,
        machine_id: Uuid,
        _connection_id: Uuid,
        report: LimitsReport,
    ) -> Result<(), Status> {
        self.limits_report(machine_id, report).await
    }
    /// Применяет отчёт, уже замороженный на управляющем входе до очереди.
    async fn limits_report_intake_on_connection(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        intake: crate::ingest::LimitsIntake,
    ) -> Result<(), Status> {
        let report = intake.report;
        self.limits_report_on_connection(machine_id, connection_id, report)
            .await
    }
    async fn machine_watch(&self, _machine_id: Uuid, _watch: MachineWatch) -> Result<(), Status> {
        Ok(())
    }
    async fn lease_state(&self, _machine_id: Uuid, _state: LeaseState) -> Result<(), Status> {
        Ok(())
    }
    /// Все задачи на месте, которые знает воркер (`jobs_inplace_v1`); применяется вперёд.
    async fn jobs_report(&self, _machine_id: Uuid, _report: JobsReport) -> Result<(), Status> {
        Ok(())
    }
    /// Живой кусок вывода задачи: непостоянный.
    async fn job_log_chunk(&self, _machine_id: Uuid, _chunk: JobLogChunk) -> Result<(), Status> {
        Ok(())
    }
    async fn cj_records(
        &self,
        machine_id: uuid::Uuid,
        credential: &[u8],
        records: JournalRecords,
    ) -> Result<JournalRangeAck, Status>;
    async fn sj_records(
        &self,
        machine_id: uuid::Uuid,
        credential: &[u8],
        records: JournalRecords,
    ) -> Result<JournalRangeAck, Status>;
}

#[derive(Clone)]
pub struct HubGrpc {
    pub pool: PgPool,
    pub registry: Registry,
    pub installation: Installation,
    pub timers: HubTimers,
    pub ingest: Arc<dyn Ingest>,
    pub session_tools: Arc<crate::config::SessionToolsConfig>,
    pub memory: Arc<crate::config::MemoryConfig>,
    pub limits: Arc<crate::config::LimitsConfig>,
    pub alarms_enabled: bool,
    pub nudge_enabled: bool,
    pub routing_enabled: bool,
    pub routing_stale: std::time::Duration,
    pub routing_queue_horizon: std::time::Duration,
    pub spawn_queue: Arc<crate::config::SpawnQueueConfig>,
    pub guards: Arc<crate::config::GuardsConfig>,
    pub settle: crate::session_tools::settle::SettleConfig,
    pub dispatcher: Option<crate::dispatcher::Dispatcher>,
    /// Служба облачных окон: нужна инструментам цены и карточек; `None` без `[runners.cloud]`.
    pub cloud: Option<Arc<crate::cloud::service::CloudService>>,
    blobs: Option<Arc<dyn crate::attachments::BlobStore>>,
    /// Общий предел медиа одной машины; `0` выключает проверку.
    pub media_quota_bytes: u64,
    /// Коды привязки: CA и адрес для `WorkerEnroll`.
    pub enroll: Arc<crate::enroll::EnrollSettings>,
    join_limiter: Arc<crate::enroll::JoinLimiter>,
    fetch_slots: attachments::FetchSlots,
    media_slots: media::UploadSlots,
    agent_slots: agent::AgentSlots,
    #[cfg(feature = "fault-injection")]
    pub faults: crate::fault_injection::Faults,
    /// Явное включение возможности именованного опроса Go; `serve` передаёт
    /// планировщик выпускного рубильника, голый конструктор оставляет `None`.
    pub(crate) go_usage_poll: Option<crate::go_usage::GoUsageSchedulerConfig>,
    /// Возможность протокола не даёт разрешения на запуск конкретной пары.
    pub(crate) go_native_execution: bool,
    pub(crate) go_direct_poll: bool,
    #[cfg(feature = "testkit")]
    test_input_reconciliation: bool,
    shutdown: CancellationToken,
}

const INGEST_BACKLOG: usize = 32;
const LIMITS_BACKLOG: usize = 32;

#[derive(Clone, Copy)]
enum LaneKind {
    Cj(crate::session::ReportLink),
    Sj,
}

// Добавочное поле 15 увеличило MachineReport до порога lint'а; вариант остаётся
// тем же значением без бокса, чтобы не менять маршрутизацию очереди приёма.
#[allow(clippy::large_enum_variant)]
enum IngestJob {
    Records(JournalRecords),
    Reconcile(ReconcileReport),
    MachineReport(MachineReport),
    MachineMetrics(MachineMetrics, crate::machine_info::SampleTime),
    MachineWatch(MachineWatch),
    LeaseState(LeaseState),
    JobsReport(JobsReport),
    JobLogChunk(JobLogChunk),
}

impl IngestJob {
    fn site(&self, lane: LaneKind) -> &'static str {
        match self {
            Self::Records(_) => match lane {
                LaneKind::Cj(_) => "control_cj_ingest",
                LaneKind::Sj => "data_sj_ingest",
            },
            Self::Reconcile(_) => "control_reconcile",
            Self::MachineReport(_) => "control_machine_report_commit",
            Self::MachineMetrics(..) => "control_metrics",
            Self::MachineWatch(_) => "control_watch",
            Self::LeaseState(_) => "control_lease",
            Self::JobsReport(_) => "control_jobs_report",
            Self::JobLogChunk(_) => "control_job_chunk",
        }
    }
}

type IngestReply = Result<Option<JournalRangeAck>, (&'static str, Status)>;

type LimitsReportKey = Vec<(String, String, String, i32)>;

fn limits_report_key(report: &LimitsReport) -> LimitsReportKey {
    let mut keys = std::collections::BTreeSet::new();
    for observation in &report.observations {
        keys.insert((
            "observation".to_owned(),
            observation.provider.clone(),
            observation.account.clone(),
            observation.window,
        ));
    }
    for absence in &report.absent {
        keys.insert((
            "absent".to_owned(),
            absence.provider.clone(),
            absence.account.clone(),
            absence.window,
        ));
    }
    for plan in &report.plans {
        keys.insert((
            "plan".to_owned(),
            plan.provider.clone(),
            plan.account.clone(),
            0,
        ));
    }
    for credential in &report.credentials {
        keys.insert((
            "credential".to_owned(),
            credential.provider.clone(),
            String::new(),
            0,
        ));
    }
    for credits in &report.provider_credits {
        keys.insert((
            "credits".to_owned(),
            credits.provider.clone(),
            String::new(),
            0,
        ));
    }
    keys.into_iter().collect()
}

/// Ограниченная очередь отчётов о лимитах: заменяется только отчёт с тем же
/// набором пар, независимые провайдеры не перезаписывают друг друга.
struct LimitsSlot {
    pending: std::sync::Mutex<
        std::collections::VecDeque<(LimitsReportKey, crate::ingest::LimitsIntake)>,
    >,
    wake: mpsc::Sender<()>,
}

impl LimitsSlot {
    fn new(wake: mpsc::Sender<()>) -> Self {
        Self {
            pending: std::sync::Mutex::new(std::collections::VecDeque::new()),
            wake,
        }
    }

    fn submit(&self, intake: crate::ingest::LimitsIntake) {
        let key = limits_report_key(&intake.report);
        {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((_, existing)) = pending
                .iter_mut()
                .find(|(known, existing)| *known == key && existing.binding_compatible(&intake))
            {
                *existing = intake;
            } else if pending.len() < LIMITS_BACKLOG {
                pending.push_back((key, intake));
            } else {
                tracing::warn!(
                    kind = "limits_backlog_full",
                    "control lane limits backlog is full; replaceable report dropped"
                );
                return;
            }
        }
        let _ = self.wake.try_send(());
    }

    fn pop(&self) -> Option<crate::ingest::LimitsIntake> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
            .map(|(_, intake)| intake)
    }
}

/// Приём журнала потока в отдельной задаче: подтверждения уходят строго по порядку,
/// а цикл потока продолжает обслуживать heartbeat и команды.
struct IngestLane {
    batches: mpsc::Sender<IngestJob>,
    acks: mpsc::Receiver<IngestReply>,
    _stop: DropGuard,
    limits: Arc<LimitsSlot>,
    leases: tokio::sync::watch::Sender<Option<LeaseState>>,
}

impl IngestLane {
    fn start_control(
        ingest: Arc<dyn Ingest>,
        lease: &crate::session::ControlLease,
        credential: Vec<u8>,
    ) -> Self {
        let link = lease.report_link();
        Self::start(
            ingest,
            lease.machine_id,
            link.connection_id,
            credential,
            LaneKind::Cj(link),
        )
    }

    fn start(
        ingest: Arc<dyn Ingest>,
        machine_id: Uuid,
        connection_id: Uuid,
        credential: Vec<u8>,
        kind: LaneKind,
    ) -> Self {
        let (batches, mut queue) = mpsc::channel::<IngestJob>(INGEST_BACKLOG);
        let (reply, acks) = mpsc::channel(INGEST_BACKLOG);
        let (wake, mut wake_rx) = mpsc::channel::<()>(1);
        let limits = Arc::new(LimitsSlot::new(wake));
        let worker_limits = Arc::clone(&limits);
        let limits_ingest = Arc::clone(&ingest);
        let (report_sync, mut report_sync_rx) = mpsc::channel::<()>(1);
        let snapshot_ingest = Arc::clone(&ingest);
        // Очередь машины — полное состояние: важен только последний снимок.
        let (leases, mut lease_latest) = tokio::sync::watch::channel(None);
        let stop = CancellationToken::new();
        let snapshot_cancel = stop.clone();
        let cancelled = stop.clone();
        let limits_cancel = stop.clone();
        tokio::spawn(async move {
            loop {
                if let Some(intake) = worker_limits.pop() {
                    let applied = limits_ingest.limits_report_intake_on_connection(
                        machine_id,
                        connection_id,
                        intake,
                    );
                    tokio::select! {
                        biased;
                        _ = limits_cancel.cancelled() => break,
                        _ = applied => {}
                    }
                    continue;
                }
                tokio::select! {
                    biased;
                    _ = limits_cancel.cancelled() => break,
                    _ = wake_rx.recv() => {}
                }
            }
        });
        tokio::spawn(async move {
            let LaneKind::Cj(link) = kind else { return };
            let mut retry_tick = tokio::time::interval(std::time::Duration::from_millis(100));
            retry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut next_sync_retry: Option<tokio::time::Instant> = None;
            let mut sync_backoff = std::time::Duration::from_millis(100);
            loop {
                let retry_at = next_sync_retry;
                tokio::select! {
                    biased;
                    _ = snapshot_cancel.cancelled() => break,
                    request = report_sync_rx.recv() => {
                        if request.is_none() {
                            break;
                        }
                        while report_sync_rx.try_recv().is_ok() {}
                        sync_backoff = std::time::Duration::from_millis(100);
                    }
                    _ = async move {
                        match retry_at {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending().await,
                        }
                    } => {}
                    _ = retry_tick.tick() => {
                        if snapshot_ingest.machine_report_snapshot_retry_pending(machine_id, link) {
                            let result = tokio::select! {
                                biased;
                                _ = snapshot_cancel.cancelled() => break,
                                result = snapshot_ingest.machine_report_snapshot_retry(machine_id, link) => result,
                            };
                            if let Err(error) = result {
                                tracing::warn!(
                                    kind = "machine_report_snapshot_retry_failed",
                                    machine_id = %machine_id,
                                    site = "snapshot_retry", %connection_id, error = ?error.code(),
                                    "machine report snapshot retry failed"
                                );
                            }
                        }
                        continue;
                    }
                }
                let result = tokio::select! {
                    biased;
                    _ = snapshot_cancel.cancelled() => break,
                    result = snapshot_ingest.machine_report_snapshot(machine_id, link) => result,
                };
                match result {
                    Ok(()) => {
                        next_sync_retry = None;
                        sync_backoff = std::time::Duration::from_millis(100);
                    }
                    Err(error) => {
                        tracing::warn!(
                            kind = "machine_report_snapshot_failed",
                            machine_id = %machine_id,
                            site = "snapshot_sync", %connection_id, error = ?error.code(),
                            "machine report snapshot sync failed"
                        );
                        if snapshot_ingest.machine_report_snapshot_pending(machine_id, link) {
                            next_sync_retry = Some(tokio::time::Instant::now() + sync_backoff);
                            sync_backoff =
                                (sync_backoff * 2).min(std::time::Duration::from_secs(2));
                        } else {
                            next_sync_retry = None;
                        }
                    }
                }
            }
        });
        tokio::spawn(async move {
            loop {
                let job = tokio::select! {
                    biased;
                    _ = cancelled.cancelled() => None,
                    records = queue.recv() => records,
                    changed = lease_latest.changed() => if changed.is_ok() { lease_latest.borrow_and_update().clone().map(IngestJob::LeaseState) } else { None },
                };
                let Some(job) = job else {
                    break;
                };
                let site = job.site(kind);
                // Сбой непостоянного сообщения не завершает поток.
                let volatile = |result: Result<(), Status>| {
                    if let Err(error) = result {
                        tracing::warn!(kind = "volatile_ingest_failed", site, %machine_id,
                            %connection_id, code = ?error.code(), "volatile ingest failed");
                    }
                };
                let applied = async {
                    match job {
                        IngestJob::Records(records) => Some(
                            match kind {
                                LaneKind::Cj(_) => {
                                    ingest.cj_records(machine_id, &credential, records).await
                                }
                                LaneKind::Sj => {
                                    ingest.sj_records(machine_id, &credential, records).await
                                }
                            }
                            .map(Some),
                        ),
                        IngestJob::Reconcile(report) => {
                            Some(ingest.reconcile(machine_id, report).await.map(|()| None))
                        }
                        // Отчёт машины фиксируется по порядку CJ; загрузка начальных
                        // снимков идёт отдельной ограниченной задачей и не держит приём.
                        IngestJob::MachineReport(report) => {
                            let LaneKind::Cj(link) = kind else {
                                return Some(Err(Status::internal(
                                    "machine report requires Control",
                                )));
                            };
                            match ingest.machine_report_commit(machine_id, link, report).await {
                                Ok(()) => {
                                    let _ = report_sync.try_send(());
                                    None
                                }
                                Err(error) => Some(Err(error)),
                            }
                        }
                        IngestJob::MachineMetrics(metrics, sample) => {
                            volatile(ingest.machine_metrics(machine_id, metrics, sample).await);
                            None
                        }
                        IngestJob::MachineWatch(watch) => {
                            volatile(ingest.machine_watch(machine_id, watch).await);
                            None
                        }
                        IngestJob::LeaseState(state) => {
                            volatile(ingest.lease_state(machine_id, state).await);
                            None
                        }
                        // Отчёт задач идёт в очереди после журнала, который воркер доиграл раньше.
                        // Он применяется вперёд, и потерянный отчёт воркер пришлёт заново.
                        IngestJob::JobsReport(report) => {
                            volatile(ingest.jobs_report(machine_id, report).await);
                            None
                        }
                        IngestJob::JobLogChunk(chunk) => {
                            volatile(ingest.job_log_chunk(machine_id, chunk).await);
                            None
                        }
                    }
                };
                let (result, database) = tokio::select! {
                    biased;
                    _ = cancelled.cancelled() => break,
                    result = crate::ingest::with_database_diagnostic(applied) => result,
                };
                let Some(result) = result else {
                    continue;
                };
                let result = result.map_err(|mut status| {
                    if let Some(error) = database {
                        let correlation_id = diagnostics::correlate(&mut status);
                        tracing::warn!(site, %connection_id, %machine_id, %correlation_id,
                            %error, "ingest database operation failed");
                    }
                    (site, status)
                });
                let failed = result.is_err();
                if reply.send(result).await.is_err() || failed {
                    break;
                }
            }
        });
        Self {
            batches,
            acks,
            _stop: stop.drop_guard(),
            limits,
            leases,
        }
    }

    #[allow(clippy::result_large_err)]
    fn submit(&self, records: JournalRecords) -> Result<(), Status> {
        self.batches
            .try_send(IngestJob::Records(records))
            .map_err(|_| Status::resource_exhausted("ingest_backlog"))
    }

    #[allow(clippy::result_large_err)]
    fn submit_reconcile(&self, report: ReconcileReport) -> Result<(), Status> {
        self.batches
            .try_send(IngestJob::Reconcile(report))
            .map_err(|_| Status::resource_exhausted("ingest_backlog"))
    }

    #[allow(clippy::result_large_err)]
    fn submit_report(&self, report: MachineReport) -> Result<(), Status> {
        self.batches
            .try_send(IngestJob::MachineReport(report))
            .map_err(|_| Status::resource_exhausted("ingest_backlog"))
    }
    fn submit_metrics(&self, metrics: MachineMetrics, sample: crate::machine_info::SampleTime) {
        let _ = self
            .batches
            .try_send(IngestJob::MachineMetrics(metrics, sample));
    }
    #[allow(clippy::result_large_err)]
    fn submit_jobs_report(&self, report: JobsReport) -> Result<(), Status> {
        self.batches
            .try_send(IngestJob::JobsReport(report))
            .map_err(|_| Status::resource_exhausted("ingest_backlog"))
    }
    fn submit_job_chunk(&self, chunk: JobLogChunk) {
        let _ = self.batches.try_send(IngestJob::JobLogChunk(chunk));
    }
    fn submit_lease(&self, state: LeaseState) {
        self.leases.send_replace(Some(state));
    }
    fn submit_watch(&self, watch: MachineWatch) {
        let _ = self.batches.try_send(IngestJob::MachineWatch(watch));
    }
    fn submit_limits(&self, intake: crate::ingest::LimitsIntake) {
        self.limits.submit(intake);
    }

    async fn next_ack(&mut self) -> Option<IngestReply> {
        self.acks.recv().await
    }
}

type ReplyStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

fn rejection_kind(reason: i32) -> &'static str {
    match RejectReason::try_from(reason).unwrap_or(RejectReason::Unspecified) {
        RejectReason::CredentialRevoked => "credential_revoked",
        RejectReason::InstallationMismatch => "installation_mismatch",
        RejectReason::ProtocolIncompatible => "protocol_incompatible",
        RejectReason::UnknownRequiredCapability => "unknown_required_capability",
        RejectReason::IdentityInUse => "identity_in_use",
        RejectReason::ConnectionBindingMismatch => "connection_binding_mismatch",
        RejectReason::HubNotOperational => "hub_not_operational",
        RejectReason::LocalStateReset => "local_state_reset",
        RejectReason::Unspecified => "unspecified",
    }
}

fn rejection(reason: RejectReason) -> Rejected {
    Rejected {
        reason: reason as i32,
        detail: String::new(),
        retryable: matches!(
            reason,
            RejectReason::IdentityInUse
                | RejectReason::ConnectionBindingMismatch
                | RejectReason::HubNotOperational
        ),
    }
}

#[allow(clippy::result_large_err)]
fn checked<T: Message>(message: T) -> Result<T, Status> {
    if message.encoded_len() > MAX_MESSAGE_BYTES {
        Err(Status::resource_exhausted("outgoing message exceeds limit"))
    } else {
        Ok(message)
    }
}

impl HubGrpc {
    pub fn new(
        pool: PgPool,
        registry: Registry,
        installation: Installation,
        timers: HubTimers,
    ) -> Self {
        let ingest =
            Arc::new(crate::ingest::Ingest::new(pool.clone()).with_registry(registry.clone()));
        Self {
            pool,
            registry,
            installation,
            timers,
            ingest,
            session_tools: Default::default(),
            memory: Default::default(),
            limits: Default::default(),
            alarms_enabled: true,
            nudge_enabled: true,
            routing_enabled: true,
            routing_stale: std::time::Duration::from_secs(1800),
            routing_queue_horizon: std::time::Duration::from_secs(6 * 3600),
            spawn_queue: Default::default(),
            guards: Default::default(),
            settle: (&crate::config::ActivityConfig::default()).into(),
            dispatcher: None,
            cloud: None,
            blobs: None,
            media_quota_bytes: crate::config::AttachmentsConfig::default()
                .max_media_bytes_per_machine,
            enroll: Default::default(),
            join_limiter: Default::default(),
            fetch_slots: Default::default(),
            media_slots: Default::default(),
            agent_slots: Default::default(),
            #[cfg(feature = "fault-injection")]
            faults: Default::default(),
            go_usage_poll: None,
            #[cfg(feature = "testkit")]
            test_input_reconciliation: false,
            go_native_execution: canterlot_proto::release::ReleaseGates::RELEASE
                .go_native_execution(),
            go_direct_poll: canterlot_proto::release::ReleaseGates::RELEASE.go_direct_poll(),
            shutdown: CancellationToken::new(),
        }
    }

    /// Включить согласование `go_usage_poll_v1` и обработку адресных ответов.
    /// Выкл. по умолчанию до совместной приёмки.
    pub fn with_go_usage_poll(
        mut self,
        config: Option<crate::go_usage::GoUsageSchedulerConfig>,
    ) -> Self {
        self.go_usage_poll = config;
        self
    }

    /// Явный шов согласования для стенда. Выпускной хаб читает рубильник в new.
    #[cfg(any(test, feature = "testkit"))]
    #[doc(hidden)]
    pub fn with_test_go_native_execution(mut self, enabled: bool) -> Self {
        self.go_native_execution = enabled;
        #[cfg(feature = "testkit")]
        {
            self.test_input_reconciliation = enabled;
        }
        self
    }

    pub fn with_enroll(mut self, settings: crate::enroll::EnrollSettings) -> Self {
        self.enroll = Arc::new(settings);
        self
    }

    pub fn with_cloud(mut self, cloud: Option<Arc<crate::cloud::service::CloudService>>) -> Self {
        self.cloud = cloud;
        self
    }

    pub fn with_session_tools(mut self, config: crate::config::SessionToolsConfig) -> Self {
        self.session_tools = Arc::new(config);
        self
    }

    pub fn with_memory(mut self, config: crate::config::MemoryConfig) -> Self {
        self.memory = Arc::new(config);
        self
    }

    pub fn with_limits(mut self, config: crate::config::LimitsConfig) -> Self {
        self.limits = Arc::new(config);
        self
    }

    pub fn with_orchestrator(mut self, config: &crate::config::OrchestratorConfig) -> Self {
        self.alarms_enabled = config.alarms.enabled;
        self.nudge_enabled = config.nudge.enabled;
        self.routing_enabled = config.routing.enabled;
        self.routing_stale = config.routing.stale_limits;
        self.routing_queue_horizon = config.routing.queue_horizon;
        self.spawn_queue = Arc::new(config.spawn_queue.clone());
        self.guards = Arc::new(config.guards.clone());
        self
    }

    pub fn with_activity(mut self, config: &crate::config::ActivityConfig) -> Self {
        self.settle = crate::session_tools::settle::SettleConfig {
            nudge_enabled: self.nudge_enabled,
            ..config.into()
        };
        self
    }

    pub fn with_dispatcher(mut self, dispatcher: crate::dispatcher::Dispatcher) -> Self {
        self.dispatcher = Some(dispatcher);
        self
    }

    pub fn with_blob_store(mut self, blobs: Arc<dyn crate::attachments::BlobStore>) -> Self {
        self.blobs = Some(blobs);
        self
    }

    /// Общий предел медиа одной машины из `[attachments]`.
    pub fn with_media_quota(mut self, bytes: u64) -> Self {
        self.media_quota_bytes = bytes;
        self
    }

    /// Приём заметил отзыв раньше слушателя: сессия помечается отозванной до закрытия потока,
    /// иначе парный поток закончится без `Unauthenticated`.
    async fn revoked_by_ingest(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        control_key: Uuid,
        status: Status,
    ) -> Status {
        if status.code() == tonic::Code::Unauthenticated && status.message() == "credential_revoked"
        {
            self.registry
                .revoke_control_serialized(machine_id, connection_id, control_key)
                .await;
        }
        status
    }

    async fn admit_control(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        journal_id: Uuid,
        credential: Vec<u8>,
        unsuppressible_legacy: bool,
        shutdown_capable: bool,
    ) -> Result<
        Result<
            (
                Uuid,
                crate::session::ControlLease,
                mpsc::Receiver<ControlDown>,
            ),
            Rejected,
        >,
        Status,
    > {
        let mut tx = crate::db::begin(&self.pool).await.map_err(|error| {
            diagnostics::database("control_begin", Some(connection_id), &error, "database")
        })?;
        let (owner_id, previous): (Uuid, Option<Uuid>) = match sqlx::query_as(
            "select owner_id, cj_journal_id from machines where id = $1 for no key update",
        )
        .bind(machine_id)
        .fetch_one(&mut *tx)
        .await
        {
            Ok(row) => row,
            Err(error) => {
                let _ = tx.rollback().await;
                return Err(diagnostics::database(
                    "control_lock_machine",
                    Some(connection_id),
                    &error,
                    "database",
                ));
            }
        };
        let credential_active =
            match crate::machines::credential_active(&mut tx, machine_id, &credential).await {
                Ok(active) => active,
                Err(error) => {
                    let _ = tx.rollback().await;
                    return Err(diagnostics::database(
                        "control_credential",
                        Some(connection_id),
                        &error,
                        "database",
                    ));
                }
            };
        if !credential_active {
            let _ = tx.rollback().await;
            return Err(Status::unauthenticated("credential_revoked"));
        }
        if let Some(previous) = previous.filter(|previous| *previous != journal_id) {
            tracing::warn!(kind = "local_state_reset", machine_id = %machine_id,
                old_journal_id = %previous, new_journal_id = %journal_id, "local state reset");
            match crate::events::append(&mut tx, crate::events::NewEvent {
                scope: crate::events::Scope::Conversations { owner_id },
                kind: "local_state_reset",
                conversation_id: None,
                execution_id: None,
                payload: serde_json::json!({"machine_id": machine_id, "old_journal_id": previous, "new_journal_id": journal_id}),
                correlation_id: Uuid::now_v7(),
            }).await {
                Ok(_) => {},
                Err(error) => {
                    let _ = tx.rollback().await;
                    return Err(diagnostics::database("control_reset_event", Some(connection_id), &error, "database"));
                }
            }
            tx.commit().await.map_err(|error| {
                diagnostics::database(
                    "control_reset_commit",
                    Some(connection_id),
                    &error,
                    "database",
                )
            })?;
            return Ok(Err(rejection(RejectReason::LocalStateReset)));
        }
        if !shutdown_capable
            && crate::go_usage::legacy_drain::shutdown::closed(&mut tx, machine_id)
                .await
                .map_err(|error| {
                    diagnostics::database(
                        "control_shutdown",
                        Some(connection_id),
                        &error,
                        "legacy shutdown store failed",
                    )
                })?
        {
            let mut denied = rejection(RejectReason::ProtocolIncompatible);
            denied.detail = "This machine requires persistent OpenCode polling shutdown".into();
            return Ok(Err(denied));
        }
        if unsuppressible_legacy
            && !crate::go_usage::legacy_drain::admit_unsuppressible_in_tx(
                &mut tx, owner_id, machine_id,
            )
            .await
            .map_err(|error| {
                diagnostics::database(
                    "control_legacy_admission",
                    Some(connection_id),
                    &error,
                    "legacy Go admission store failed",
                )
            })?
        {
            tx.rollback().await.map_err(|error| {
                diagnostics::database(
                    "control_legacy_rollback",
                    Some(connection_id),
                    &error,
                    "database",
                )
            })?;
            let mut denied = rejection(RejectReason::ProtocolIncompatible);
            denied.detail = "Legacy Go polling requires a worker that supports suppression".into();
            return Ok(Err(denied));
        }
        // Замена управляющего соединения инвалидирует старые попытки опроса
        // этой машины до допуска нового потока; следующий опрос получит новый номер.
        if let Err(error) = crate::go_usage::replace_connection_invalidate_in_tx(
            &mut tx,
            machine_id,
            connection_id,
            chrono::Utc::now(),
        )
        .await
        {
            let _ = tx.rollback().await;
            return Err(diagnostics::database(
                "control_invalidate",
                Some(connection_id),
                &error,
                "database",
            ));
        }
        let Some(session) = self
            .registry
            .register_serialized(machine_id, connection_id, credential)
            .await
        else {
            let _ = tx.rollback().await;
            return Ok(Err(rejection(RejectReason::IdentityInUse)));
        };
        // Первое принятое рукопожатие завершает привязку по коду.
        match sqlx::query(
            "update machines set cj_journal_id = $2, pending_enrollment = false where id = $1",
        )
        .bind(machine_id)
        .bind(journal_id)
        .execute(&mut *tx)
        .await
        {
            Ok(_) => {}
            Err(error) => {
                let _ = tx.rollback().await;
                return Err(diagnostics::database(
                    "control_bind_journal",
                    Some(connection_id),
                    &error,
                    "database",
                ));
            }
        }
        tx.commit().await.map_err(|error| {
            diagnostics::database("control_commit", Some(connection_id), &error, "database")
        })?;
        let (lease, commands) = session;
        Ok(Ok((owner_id, lease, commands)))
    }

    fn validate_hello(
        &self,
        hello: &Hello,
        machine_id: Uuid,
        kind: StreamKind,
    ) -> Result<Uuid, Rejected> {
        if Uuid::parse_str(&hello.installation_id).ok() != Some(self.installation.installation_id) {
            return Err(rejection(RejectReason::InstallationMismatch));
        }
        if Uuid::parse_str(&hello.restore_generation).ok()
            != Some(self.installation.restore_generation)
        {
            return Err(rejection(RejectReason::HubNotOperational));
        }
        if hello.protocol_version != PROTOCOL_VERSION {
            return Err(rejection(RejectReason::ProtocolIncompatible));
        }
        if hello
            .required_capabilities
            .iter()
            .any(|capability| !KNOWN_CAPABILITIES.contains(&capability.as_str()))
        {
            return Err(rejection(RejectReason::UnknownRequiredCapability));
        }
        let offers_quiet = hello
            .optional_capabilities
            .iter()
            .any(|capability| capability == crate::session::CAPABILITY_JOB_QUIET_V1);
        if kind == StreamKind::Control {
            if offers_quiet {
                let Some(announcement) = &hello.job_quiet else {
                    return Err(rejection(RejectReason::ProtocolIncompatible));
                };
                if !canterlot_proto::job_quiet::valid_announcement(announcement) {
                    return Err(rejection(RejectReason::ProtocolIncompatible));
                }
            } else if hello.job_quiet.is_some() {
                return Err(rejection(RejectReason::ProtocolIncompatible));
            }
        } else if hello.job_quiet.is_some() {
            return Err(rejection(RejectReason::ConnectionBindingMismatch));
        }
        if kind == StreamKind::Control && hello.data_incarnation.is_some() {
            return Err(rejection(RejectReason::ConnectionBindingMismatch));
        }
        if hello.stream_kind != kind as i32 {
            return Err(rejection(if kind == StreamKind::Data {
                RejectReason::ConnectionBindingMismatch
            } else {
                RejectReason::ProtocolIncompatible
            }));
        }
        if Uuid::parse_str(&hello.machine_id).ok() != Some(machine_id) {
            return Err(rejection(RejectReason::ConnectionBindingMismatch));
        }
        let connection_id = Uuid::parse_str(&hello.connection_id)
            .ok()
            .filter(|id| !id.is_nil())
            .ok_or_else(|| rejection(RejectReason::ConnectionBindingMismatch))?;
        if [&hello.cj_journal_id, &hello.boot_id]
            .into_iter()
            .chain(hello.cursors.iter().map(|cursor| &cursor.journal_id))
            .any(|id| Uuid::parse_str(id).ok().is_none_or(|id| id.is_nil()))
        {
            return Err(rejection(RejectReason::ProtocolIncompatible));
        }
        Ok(connection_id)
    }

    fn accepted_capabilities(&self, hello: &Hello) -> Vec<String> {
        let mut capabilities: Vec<String> = KNOWN_OPTIONAL_CAPABILITIES
            .iter()
            .filter(|known| {
                let offered = hello
                    .optional_capabilities
                    .iter()
                    .any(|capability| capability == **known);
                if **known == canterlot_proto::diagnostics::CAPABILITY
                    || **known == crate::session::CAPABILITY_JOB_QUIET_V1
                {
                    return offered && hello.stream_kind == StreamKind::Control as i32;
                }
                if [
                    crate::session::CAPABILITY_GO_NATIVE_EXECUTION_V1,
                    CAPABILITY_DATA_INCARNATION_V1,
                ]
                .contains(known)
                {
                    go_native_execution::hub_accepts_offer(
                        self.go_native_execution,
                        go_native_execution::offers_data_incarnation(&hello.optional_capabilities),
                    )
                } else {
                    offered
                }
            })
            .map(|capability| (*capability).to_owned())
            .collect();
        if go_native_execution::offers_data_incarnation(&capabilities)
            && hello
                .optional_capabilities
                .iter()
                .any(|capability| capability == CAPABILITY_GO_NATIVE_INPUT_READY_V1)
        {
            capabilities.push(CAPABILITY_GO_NATIVE_INPUT_READY_V1.to_owned());
            #[cfg(feature = "testkit")]
            {
                use canterlot_proto::go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1 as PROOF;
                if self.test_input_reconciliation
                    && hello.stream_kind == StreamKind::Control as i32
                    && hello.optional_capabilities.iter().any(|cap| cap == PROOF)
                {
                    capabilities.push(PROOF.to_owned());
                }
            }
        }
        if !capabilities
            .iter()
            .any(|capability| capability == crate::session::CAPABILITY_GO_DECLARATIONS_V1)
        {
            capabilities
                .retain(|capability| capability != crate::session::CAPABILITY_GO_NATIVE_CATALOG_V1);
        }
        if self.go_usage_poll.is_some() {
            for capability in [
                crate::session::CAPABILITY_GO_USAGE_POLL_V1,
                crate::session::CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
            ] {
                if hello
                    .optional_capabilities
                    .iter()
                    .any(|offered| offered == capability)
                {
                    capabilities.push(capability.to_owned());
                }
            }
        }
        if capabilities
            .iter()
            .any(|cap| cap == crate::session::CAPABILITY_GO_LEGACY_SUPPRESSION_V1)
            && hello
                .optional_capabilities
                .iter()
                .any(|cap| cap == canterlot_proto::limits::CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1)
        {
            capabilities
                .push(canterlot_proto::limits::CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1.into());
            let shutdown = canterlot_proto::limits::CAPABILITY_GO_LEGACY_SHUTDOWN_V1;
            if hello
                .optional_capabilities
                .iter()
                .any(|cap| cap == shutdown)
            {
                capabilities.push(shutdown.into());
            }
        }

        capabilities
    }

    async fn accepted(
        &self,
        machine_id: Uuid,
        hello: &Hello,
        capabilities: Vec<String>,
    ) -> Result<Accepted, Status> {
        let mut named = vec![Uuid::parse_str(&hello.cj_journal_id).expect("validated journal")];
        named.extend(
            hello
                .cursors
                .iter()
                .map(|cursor| Uuid::parse_str(&cursor.journal_id).expect("validated journal")),
        );
        named.sort_unstable();
        named.dedup();
        let cursors: Vec<(Uuid, i64)> = sqlx::query_as(
            "select named.journal_id, coalesce(c.committed_seq, 0) from unnest($2::uuid[]) as named(journal_id)
             left join journal_cursors c on c.journal_id = named.journal_id and c.machine_id = $1 order by named.journal_id",
        ).bind(machine_id).bind(&named).fetch_all(&self.pool).await.map_err(|error| diagnostics::database("hello_journal_cursors", Uuid::parse_str(&hello.connection_id).ok(), &error, "journal cursors unavailable"))?;
        let committed: Vec<_> = cursors
            .into_iter()
            .map(|(journal_id, seq)| {
                Ok(JournalCommitted {
                    journal_id: journal_id.to_string(),
                    committed_seq: u64::try_from(seq)
                        .map_err(|_| Status::internal("invalid journal cursor"))?,
                })
            })
            .collect::<Result<Vec<_>, Status>>()?;
        #[cfg(feature = "fault-injection")]
        self.faults.accepted(&committed);
        Ok(Accepted {
            capabilities,
            restore_generation: self.installation.restore_generation.to_string(),
            committed,
            hub_version: env!("CARGO_PKG_VERSION").to_owned(),
            data_incarnation: None,
        })
    }
}

fn router(state: HubGrpc, cert: &str, key: &str) -> Result<Router, tonic::transport::Error> {
    // Служба привязки без проверки токена машины: её удостоверяет код (см. grpc/enroll.rs).
    let enroll = enroll::EnrollService {
        pool: state.pool.clone(),
        installation: state.installation,
        settings: state.enroll.clone(),
        limiter: state.join_limiter.clone(),
    };
    Ok(Server::builder()
        .tls_config(ServerTlsConfig::new().identity(Identity::from_pem(cert, key)))?
        .http2_keepalive_interval(Some(state.timers.http2_keepalive_interval))
        .http2_keepalive_timeout(Some(state.timers.http2_keepalive_timeout))
        .add_service(
            WorkerControlServer::new(state.clone())
                .max_decoding_message_size(MAX_MESSAGE_BYTES)
                .max_encoding_message_size(MAX_MESSAGE_BYTES),
        )
        .add_service(
            WorkerDataServer::new(state)
                .max_decoding_message_size(MAX_MESSAGE_BYTES)
                .max_encoding_message_size(MAX_MESSAGE_BYTES),
        )
        // Без токена тело читает кто угодно: запрос обмена крошечный, предел маленький.
        .add_service(WorkerEnrollServer::new(enroll).max_decoding_message_size(16 * 1024)))
}

/// Сервер с разобранным TLS и занятым портом: всё, что может отказать до обслуживания,
/// уже прошло.
pub struct Bound {
    router: Router,
    incoming: TcpIncoming,
    pool: sqlx::PgPool,
    registry: Registry,
    cancel: tokio_util::sync::CancellationToken,
}

#[derive(Debug, thiserror::Error)]
pub enum BindError {
    #[error(transparent)]
    Tls(#[from] tonic::transport::Error),
    #[error(transparent)]
    Listen(#[from] std::io::Error),
}

pub fn bind(
    state: HubGrpc,
    listen: SocketAddr,
    tls_cert_pem: &str,
    tls_key_pem: &str,
) -> Result<Bound, BindError> {
    let (pool, registry, cancel) = (
        state.pool.clone(),
        state.registry.clone(),
        state.shutdown.clone(),
    );
    let router = router(state, tls_cert_pem, tls_key_pem)?;
    Ok(Bound {
        router,
        // `Server` не настраивает чужой поток соединений: `TCP_NODELAY` задаётся здесь.
        incoming: TcpIncoming::bind(listen)?.with_nodelay(Some(true)),
        pool,
        registry,
        cancel,
    })
}

impl Bound {
    pub async fn serve(
        self,
        shutdown: impl Future<Output = ()>,
    ) -> Result<(), tonic::transport::Error> {
        let _revocations = revocation::start(self.pool, self.registry.clone()).await;
        let cancel = self.cancel;
        let registry = self.registry;
        self.router
            .serve_with_incoming_shutdown(self.incoming, async move {
                shutdown.await;
                // Потоки сеансов закроются штатно, и опустевший реестр не обрыв.
                registry.begin_shutdown();
                cancel.cancel();
            })
            .await
    }
}

pub async fn serve_with_listener(
    state: HubGrpc,
    listener: TcpListener,
    tls_cert_pem: &str,
    tls_key_pem: &str,
    shutdown: impl Future<Output = ()>,
) -> Result<(), tonic::transport::Error> {
    let _revocations = revocation::start(state.pool.clone(), state.registry.clone()).await;
    let cancel = state.shutdown.clone();
    let registry = state.registry.clone();
    router(state, tls_cert_pem, tls_key_pem)?
        .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async move {
            shutdown.await;
            registry.begin_shutdown();
            cancel.cancel();
        })
        .await
}

#[cfg(all(feature = "fault-injection", feature = "testkit"))]
pub(crate) async fn serve_test_with_goaway(
    state: HubGrpc,
    listener: TcpListener,
    cert: &str,
    key: &str,
    shutdown: impl Future<Output = ()>,
) -> Result<(), tonic::transport::Error> {
    let _revocations = revocation::start(state.pool.clone(), state.registry.clone()).await;
    let cancel = state.shutdown.clone();
    let faults = state.faults.clone();
    let mut goaway = faults.goaway_signals();
    let (graceful, graceful_rx) = tokio::sync::oneshot::channel::<()>();
    let serving = router(state, cert, key)?.serve_with_incoming_shutdown(
        TcpListenerStream::new(listener),
        async {
            let _ = graceful_rx.await;
        },
    );
    tokio::pin!(serving, shutdown);
    tokio::select! {
        result = &mut serving => result,
        _ = &mut shutdown => {
            cancel.cancel();
            drop(graceful);
            serving.await
        }
        _ = goaway.recv() => {
            // Hyper закрывает приём новых потоков через GOAWAY, живые RPC остаются.
            drop(graceful);
            faults.goaway_started();
            tokio::select! {
                result = &mut serving => result,
                _ = &mut shutdown => { cancel.cancel(); serving.await }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::installation::Installation;
    use crate::session::{
        CAPABILITY_GO_EXECUTION_V1, CAPABILITY_GO_NATIVE_CATALOG_V1,
        CAPABILITY_GO_NATIVE_EXECUTION_V1, Registry,
    };
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

    #[tokio::test]
    async fn queued_control_report_keeps_lease_before_first_poll() {
        let pool = crate::testkit::db().await;
        let machine = crate::testkit::seed(&pool).await.machine_id;
        let registry = Registry::new(Default::default());
        let ingest =
            Arc::new(crate::ingest::Ingest::new(pool.clone()).with_registry(registry.clone()));
        let hello = Uuid::from_u128(42);
        let credential = b"fixture".to_vec();

        let (old, _old_commands) = registry
            .register(machine, hello, credential.clone())
            .unwrap();
        assert!(
            registry
                .accept_control(&old, &[CAPABILITY_PILOT_V1.to_owned()])
                .is_some()
        );
        let mut old_lane = IngestLane::start_control(ingest.clone(), &old, credential.clone());
        old_lane
            .submit_report(MachineReport {
                worker_version: "queued-a".into(),
                ..Default::default()
            })
            .unwrap();
        old_lane
            .submit_reconcile(ReconcileReport::default())
            .unwrap();

        // До первого await задача CJ ещё не могла прочитать очередь.
        let old_link = old.report_link();
        drop(old);
        let (fresh, _fresh_commands) = registry
            .register(machine, hello, credential.clone())
            .unwrap();
        assert_ne!(old_link, fresh.report_link());
        assert!(
            registry
                .accept_control(&fresh, &[CAPABILITY_PILOT_V1.to_owned()])
                .is_some()
        );

        // Ответ на Reconcile означает, что стоявший перед ним отчёт уже обработан.
        old_lane.acks.recv().await.unwrap().unwrap();
        let version: Option<String> =
            sqlx::query_scalar("select worker_version from machines where id=$1")
                .bind(machine)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(version, None);

        let mut fresh_lane = IngestLane::start_control(ingest, &fresh, credential);
        fresh_lane
            .submit_report(MachineReport {
                worker_version: "fresh-b".into(),
                ..Default::default()
            })
            .unwrap();
        fresh_lane
            .submit_reconcile(ReconcileReport::default())
            .unwrap();
        fresh_lane.acks.recv().await.unwrap().unwrap();
        let version: Option<String> =
            sqlx::query_scalar("select worker_version from machines where id=$1")
                .bind(machine)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(version.as_deref(), Some("fresh-b"));
    }

    fn release_grpc() -> HubGrpc {
        let options = PgConnectOptions::new()
            .host("127.0.0.1")
            .port(1)
            .database("native_protocol_test")
            .username("test")
            .password("test");
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy_with(options);
        let timers = HubTimers::default();
        HubGrpc::new(
            pool,
            Registry::new(timers.clone()),
            Installation {
                installation_id: Uuid::now_v7(),
                restore_generation: Uuid::now_v7(),
                owner_id: Uuid::now_v7(),
            },
            timers,
        )
    }

    fn grpc(native_supported: bool) -> HubGrpc {
        release_grpc().with_test_go_native_execution(native_supported)
    }

    fn offer(capabilities: &[&str]) -> Hello {
        Hello {
            optional_capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
            ..Default::default()
        }
    }

    const READY: &str =
        canterlot_proto::go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1;
    const NATIVE: &str = CAPABILITY_GO_NATIVE_EXECUTION_V1;
    const DATA: &str = CAPABILITY_DATA_INCARNATION_V1;

    fn accepted_control_offer(grpc: &HubGrpc, capabilities: &[&str]) -> Vec<String> {
        let machine = Uuid::from_u128(1);
        let connection = Uuid::from_u128(2);
        let hello = Hello {
            installation_id: grpc.installation.installation_id.to_string(),
            restore_generation: grpc.installation.restore_generation.to_string(),
            machine_id: machine.to_string(),
            connection_id: connection.to_string(),
            cj_journal_id: Uuid::from_u128(3).to_string(),
            boot_id: Uuid::from_u128(4).to_string(),
            protocol_version: PROTOCOL_VERSION,
            stream_kind: StreamKind::Control as i32,
            ..offer(capabilities)
        };
        assert_eq!(
            grpc.validate_hello(&hello, machine, StreamKind::Control)
                .unwrap(),
            connection
        );
        grpc.accepted_capabilities(&hello)
    }

    #[cfg(feature = "testkit")]
    #[tokio::test]
    async fn hub_reconciliation_requires_original_control_and_all_prerequisites() {
        use canterlot_proto::go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1 as PROOF;
        let enabled = grpc(true);
        for incomplete in [
            &[NATIVE, DATA, PROOF][..],
            &[READY, DATA, PROOF],
            &[READY, NATIVE, PROOF],
            &[READY, NATIVE, DATA],
        ] {
            assert!(
                !accepted_control_offer(&enabled, incomplete)
                    .iter()
                    .any(|s| s == PROOF)
            );
        }
        let full = [NATIVE, DATA, READY, PROOF];
        assert!(
            accepted_control_offer(&enabled, &full)
                .iter()
                .any(|s| s == PROOF)
        );
        assert!(
            !accepted_control_offer(&grpc(false), &full)
                .iter()
                .any(|s| s == PROOF)
        );
        assert!(
            !enabled
                .accepted_capabilities(&Hello {
                    stream_kind: StreamKind::Data as i32,
                    ..offer(&full)
                })
                .iter()
                .any(|s| s == PROOF)
        );
    }

    #[tokio::test]
    async fn release_negotiates_native_readiness_without_input_reconciliation() {
        use canterlot_proto::go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1 as PROOF;
        let hub = release_grpc();
        let accepted = accepted_control_offer(&hub, &[NATIVE, DATA, READY, PROOF]);
        for required in [NATIVE, DATA, READY] {
            assert!(accepted.iter().any(|cap| cap == required), "{required}");
        }
        assert!(!accepted.iter().any(|cap| cap == PROOF));
    }

    #[tokio::test]
    async fn hub_accepts_explicit_native_input_readiness_once() {
        let grpc = grpc(true);
        for offered in [
            &[NATIVE, DATA, READY][..],
            &[READY, DATA, NATIVE, READY, NATIVE, DATA],
        ] {
            let accepted = accepted_control_offer(&grpc, offered);
            assert!(accepted.iter().any(|cap| cap == NATIVE));
            assert!(accepted.iter().any(|cap| cap == DATA));
            assert_eq!(
                accepted.iter().filter(|cap| *cap == READY).count(),
                1,
                "explicit readiness with negotiated native execution and data incarnation"
            );
        }
    }

    #[tokio::test]
    async fn hub_native_input_readiness_requires_all_offers_and_test_gate() {
        let enabled = grpc(true);
        for incomplete in [
            &[READY][..],
            &[READY, NATIVE],
            &[READY, DATA],
            &[
                READY,
                CAPABILITY_GO_EXECUTION_V1,
                CAPABILITY_GO_NATIVE_CATALOG_V1,
            ],
        ] {
            let accepted = accepted_control_offer(&enabled, incomplete);
            assert!(
                !accepted
                    .iter()
                    .any(|cap| [READY, NATIVE, DATA].contains(&cap.as_str()))
            );
        }

        let accepted =
            accepted_control_offer(&enabled, &[NATIVE, DATA, "go_native_input_ready_v0"]);
        assert_eq!(accepted.len(), 2);
        assert!(accepted.iter().any(|cap| cap == NATIVE));
        assert!(accepted.iter().any(|cap| cap == DATA));

        assert_eq!(
            accepted_control_offer(&grpc(false), &[READY, NATIVE, DATA, CAPABILITY_EXEC_V1]),
            [CAPABILITY_EXEC_V1]
        );
    }

    #[tokio::test]
    async fn job_quiet_requires_worker_offer_hub_acceptance_and_control_announcement() {
        let hub = release_grpc();
        let quiet = crate::session::CAPABILITY_JOB_QUIET_V1;
        // Старый воркер не предлагает возможность — новый хаб её не согласует.
        assert!(
            !hub.accepted_capabilities(&offer(&[]))
                .contains(&quiet.to_owned())
        );
        let machine = Uuid::from_u128(1);
        let connection = Uuid::from_u128(2);
        let hello = Hello {
            installation_id: hub.installation.installation_id.to_string(),
            restore_generation: hub.installation.restore_generation.to_string(),
            machine_id: machine.to_string(),
            connection_id: connection.to_string(),
            cj_journal_id: Uuid::from_u128(3).to_string(),
            boot_id: Uuid::from_u128(4).to_string(),
            protocol_version: PROTOCOL_VERSION,
            stream_kind: StreamKind::Control as i32,
            optional_capabilities: vec![quiet.to_owned()],
            job_quiet: Some(JobQuietAnnouncement {
                process_generation: Uuid::now_v7().to_string(),
                lease_generation: Uuid::now_v7().to_string(),
            }),
            ..Default::default()
        };
        assert_eq!(
            hub.validate_hello(&hello, machine, StreamKind::Control)
                .unwrap(),
            connection
        );
        assert!(
            hub.accepted_capabilities(&hello)
                .contains(&quiet.to_owned())
        );

        // Предложение без объявления поколений отклоняется.
        let mut missing = hello.clone();
        missing.job_quiet = None;
        assert!(
            hub.validate_hello(&missing, machine, StreamKind::Control)
                .is_err()
        );

        // На Data возможность не согласуется и объявление запрещено.
        let mut data = hello.clone();
        data.stream_kind = StreamKind::Data as i32;
        assert!(
            hub.validate_hello(&data, machine, StreamKind::Data)
                .is_err()
        );
        data.job_quiet = None;
        assert_eq!(
            hub.validate_hello(&data, machine, StreamKind::Data)
                .unwrap(),
            connection
        );
        assert!(!hub.accepted_capabilities(&data).contains(&quiet.to_owned()));

        // Мусор в поколениях тоже отклоняется до согласования.
        let mut malformed = hello;
        malformed.job_quiet = Some(JobQuietAnnouncement {
            process_generation: "invalid".into(),
            lease_generation: Uuid::now_v7().to_string(),
        });
        assert!(
            hub.validate_hello(&malformed, machine, StreamKind::Control)
                .is_err()
        );
    }

    #[tokio::test]
    async fn hub_native_capability_requires_both_gates_and_is_not_implied_by_prior_go_caps() {
        assert!(KNOWN_OPTIONAL_CAPABILITIES.contains(&CAPABILITY_GO_NATIVE_EXECUTION_V1));
        let disabled = grpc(false);
        assert!(
            !disabled
                .accepted_capabilities(&offer(&[
                    CAPABILITY_GO_NATIVE_EXECUTION_V1,
                    CAPABILITY_DATA_INCARNATION_V1,
                    READY,
                ]))
                .iter()
                .any(|capability| [NATIVE, DATA, READY].contains(&capability.as_str()))
        );
        let old = release_grpc().accepted_capabilities(&offer(&[
            CAPABILITY_GO_EXECUTION_V1,
            CAPABILITY_GO_NATIVE_CATALOG_V1,
            "compact_v1",
            "steer_v1",
        ]));
        assert!(
            !old.iter()
                .any(|capability| capability == CAPABILITY_GO_NATIVE_EXECUTION_V1)
        );
        for incomplete in [
            CAPABILITY_GO_NATIVE_EXECUTION_V1,
            CAPABILITY_DATA_INCARNATION_V1,
        ] {
            let accepted =
                release_grpc().accepted_capabilities(&offer(&[incomplete, CAPABILITY_EXEC_V1]));
            assert_eq!(accepted, [CAPABILITY_EXEC_V1]);
        }
        let accepted = grpc(true).accepted_capabilities(&offer(&[
            CAPABILITY_GO_EXECUTION_V1,
            CAPABILITY_GO_NATIVE_CATALOG_V1,
            CAPABILITY_GO_NATIVE_EXECUTION_V1,
            CAPABILITY_DATA_INCARNATION_V1,
        ]));
        assert!(
            accepted
                .iter()
                .any(|capability| capability == CAPABILITY_GO_NATIVE_EXECUTION_V1)
        );
    }
}
