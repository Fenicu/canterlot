//! Внутренний координатор обслуживания хаба для будущего транспорта установщика.
//!
//! Слой вызывает только доверенный локальный установщик. Он не открывает сокет,
//! не запускает фоновые задачи и не держит сетевые запросы или файловый ввод-вывод
//! под блокировками PostgreSQL. Входные данные — только проверенная установка,
//! личность операции и точная цель сборки; доказательства тишины и одноразовые
//! решения координатор получает сам и наружу не отдаёт.
//!
//! Между файлом внешней записи, базой и памятью нет атомарности. После сбоя или
//! потери ответа состояние закрыто до явной сверки при запуске; координатор не
//! чинит и не усыновляет запрет только из базы, не отменяет операцию сам и не
//! переписывает историю.

use std::path::PathBuf;

use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    config::{DeploymentKind, HubConfig},
    installation::Installation,
    maintenance::{
        self, AttemptKind, HandoffState, MaintenanceError, MaintenanceOwner, MaintenanceStart,
        MaintenanceState,
    },
    maintenance_external::{
        self, DeploymentTarget, ExternalError, ExternalPhase, ExternalStore, LockedRecordView,
        OperationBinding, PbsSnapshotReceipt, PinnedSnapshot, SnapshotAttempt,
    },
    maintenance_quiet::{self, HandoffDecision, HandoffError, QuietBlocker},
    maintenance_startup::{self, StartupReconcileError, StartupSnapshot},
    session::Registry,
};

const OPEN_REASON: &str = "installer_operation";
const ABORT_REASON: &str = "installer_abort";
const PARK_REASON: &str = "installer_park_undelivered";
const MAX_WAIT_BLOCKERS: usize = 32;

#[cfg(feature = "testkit")]
struct CoordinatorPause {
    reached: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(feature = "testkit")]
#[derive(Default)]
struct CoordinatorPauses {
    open_before_begin: Option<CoordinatorPause>,
    continuity_before_final_check: Option<CoordinatorPause>,
}

/// Постоянный запрос установщика на точную операцию и цель обновления.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperationRequest {
    pub installation_id: Uuid,
    pub restore_generation: Uuid,
    pub operation_id: Uuid,
    pub round: i64,
    pub coordinator_id: Uuid,
    pub coordinator_generation: Uuid,
    pub carrier_id: Uuid,
    pub target: DeploymentTarget,
}

/// Безопасная граница ожидания: только фиксированные коды без текста воркера,
/// путей, команд или содержимого базы.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoordinatorBlocker {
    PendingStartParked,
    PendingStarts,
    UnresolvedAttempts,
    MissingSession,
    MissingCapability,
    MissingAnnouncement,
    RequestFailed,
    WorkerReplyRejected,
    WorkerNotQuiet,
    GenerationMismatch,
    JournalNotCommitted,
    JournalStopped,
    JournalInvalid,
    JournalNotCurrent,
    EvidenceChanged,
    ScopeChanged,
    FenceNotHeld,
    HandoffUnknown,
    HandoffNotUnknown,
    NotAborted,
    NoActiveFence,
    QuietNotReady,
}

/// Безопасный код ошибки координатора. Сырые ошибки базы, файловой системы и
/// воркеров сюда не попадают.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoordinatorError {
    InvalidInput,
    UnsupportedDeployment,
    IdentityMismatch,
    RestoreGenerationMismatch,
    TargetMismatch,
    BindingMismatch,
    RoundNotNewer,
    ReleaseNotMatched,
    NoActiveOperation,
    AlreadyVerified,
    HandoffIntentRecorded,
    PendingAttempt,
    NotOwner,
    StoreMissingRecord,
    StoreBusy,
    StoreUnsafe,
    StoreCorrupt,
    StoreContradiction,
    StoreIo,
    StoreTaskFailed,
    QuietBlocked,
    HandoffStaleProof,
    HandoffBlocked,
    HandoffAlreadyConsumed,
    HandoffPostCommitInvalidated,
    ReceiptRejected,
    Reconcile(StartupReconcileError),
    Maintenance(MaintenanceFailure),
    InvalidState,
}

impl CoordinatorError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidInput => "coordinator_invalid_input",
            Self::UnsupportedDeployment => "coordinator_unsupported_deployment",
            Self::IdentityMismatch => "coordinator_identity_mismatch",
            Self::RestoreGenerationMismatch => "coordinator_restore_generation_mismatch",
            Self::TargetMismatch => "coordinator_target_mismatch",
            Self::BindingMismatch => "coordinator_binding_mismatch",
            Self::RoundNotNewer => "coordinator_round_not_newer",
            Self::ReleaseNotMatched => "coordinator_release_not_matched",
            Self::NoActiveOperation => "coordinator_no_active_operation",
            Self::AlreadyVerified => "coordinator_already_verified",
            Self::HandoffIntentRecorded => "coordinator_handoff_intent_recorded",
            Self::PendingAttempt => "coordinator_pending_attempt",
            Self::NotOwner => "coordinator_not_owner",
            Self::StoreMissingRecord => "coordinator_store_missing",
            Self::StoreBusy => "coordinator_store_busy",
            Self::StoreUnsafe => "coordinator_store_unsafe",
            Self::StoreCorrupt => "coordinator_store_corrupt",
            Self::StoreContradiction => "coordinator_store_contradiction",
            Self::StoreIo => "coordinator_store_io",
            Self::StoreTaskFailed => "coordinator_store_task_failed",
            Self::QuietBlocked => "coordinator_quiet_blocked",
            Self::HandoffStaleProof => "coordinator_handoff_stale_proof",
            Self::HandoffBlocked => "coordinator_handoff_blocked",
            Self::HandoffAlreadyConsumed => "coordinator_handoff_already_consumed",
            Self::HandoffPostCommitInvalidated => "coordinator_handoff_post_commit_invalidated",
            Self::ReceiptRejected => "coordinator_receipt_rejected",
            Self::Reconcile(error) => error.code(),
            Self::Maintenance(error) => error.code(),
            Self::InvalidState => "coordinator_invalid_state",
        }
    }
}

impl std::fmt::Display for CoordinatorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for CoordinatorError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaintenanceFailure {
    InvalidRequest,
    InstallationMismatch,
    CoordinatorConflict,
    StaleRound,
    NotOwner,
    ScopeMismatch,
    GenerationChanged,
    MembershipChanged,
    ActiveHold,
    HandoffUnknown,
    CarrierNotCarrier,
    CarrierNotFound,
    NotFound,
    NotWithdrawable,
    WithdrawalConflict,
    Database,
}

impl MaintenanceFailure {
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidRequest => "maintenance_invalid_request",
            Self::InstallationMismatch => "maintenance_installation_mismatch",
            Self::CoordinatorConflict => "maintenance_coordinator_conflict",
            Self::StaleRound => "maintenance_stale_round",
            Self::NotOwner => "maintenance_not_owner",
            Self::ScopeMismatch => "maintenance_scope_mismatch",
            Self::GenerationChanged => "maintenance_generation_changed",
            Self::MembershipChanged => "maintenance_membership_changed",
            Self::ActiveHold => "maintenance_active_hold",
            Self::HandoffUnknown => "maintenance_handoff_unknown",
            Self::CarrierNotCarrier => "maintenance_carrier_not_carrier",
            Self::CarrierNotFound => "maintenance_carrier_not_found",
            Self::NotFound => "maintenance_not_found",
            Self::NotWithdrawable => "maintenance_not_withdrawable",
            Self::WithdrawalConflict => "maintenance_withdrawal_conflict",
            Self::Database => "maintenance_database",
        }
    }
}

impl From<MaintenanceError> for CoordinatorError {
    fn from(error: MaintenanceError) -> Self {
        let mapped = match error {
            MaintenanceError::InvalidRequest => MaintenanceFailure::InvalidRequest,
            MaintenanceError::InstallationMismatch => MaintenanceFailure::InstallationMismatch,
            MaintenanceError::CoordinatorConflict => MaintenanceFailure::CoordinatorConflict,
            MaintenanceError::StaleRound => MaintenanceFailure::StaleRound,
            MaintenanceError::NotOwner => MaintenanceFailure::NotOwner,
            MaintenanceError::ScopeMismatch => MaintenanceFailure::ScopeMismatch,
            MaintenanceError::GenerationChanged => MaintenanceFailure::GenerationChanged,
            MaintenanceError::MembershipChanged => MaintenanceFailure::MembershipChanged,
            MaintenanceError::ActiveHold => MaintenanceFailure::ActiveHold,
            MaintenanceError::HandoffUnknown => MaintenanceFailure::HandoffUnknown,
            MaintenanceError::CarrierNotCarrier => MaintenanceFailure::CarrierNotCarrier,
            MaintenanceError::CarrierNotFound => MaintenanceFailure::CarrierNotFound,
            MaintenanceError::NotFound => MaintenanceFailure::NotFound,
            MaintenanceError::NotWithdrawable => MaintenanceFailure::NotWithdrawable,
            MaintenanceError::WithdrawalConflict => MaintenanceFailure::WithdrawalConflict,
            MaintenanceError::Db(_) => MaintenanceFailure::Database,
        };
        Self::Maintenance(mapped)
    }
}

impl From<StartupReconcileError> for CoordinatorError {
    fn from(error: StartupReconcileError) -> Self {
        Self::Reconcile(error)
    }
}

impl From<ExternalError> for CoordinatorError {
    fn from(error: ExternalError) -> Self {
        match error {
            ExternalError::InvalidInput(_) => Self::InvalidInput,
            ExternalError::MissingRecord => Self::StoreMissingRecord,
            ExternalError::UnsafeStore(_) => Self::StoreUnsafe,
            ExternalError::Corrupt(_) => Self::StoreCorrupt,
            ExternalError::Contradiction(_) => Self::StoreContradiction,
            ExternalError::NotOwner => Self::NotOwner,
            ExternalError::BindingMismatch => Self::BindingMismatch,
            ExternalError::QuietBlocked(_) => Self::QuietBlocked,
            ExternalError::PendingAttempt(_) => Self::PendingAttempt,
            ExternalError::Busy => Self::StoreBusy,
            ExternalError::ReceiptRejected(_) => Self::ReceiptRejected,
            ExternalError::HandoffIntentRecorded => Self::HandoffIntentRecorded,
            ExternalError::Io(_) => Self::StoreIo,
            ExternalError::TaskFailed => Self::StoreTaskFailed,
            ExternalError::Maintenance(error) => Self::from(error),
            ExternalError::Handoff(error) => match error {
                HandoffError::Maintenance(error) => Self::from(error),
                HandoffError::StaleProof => Self::HandoffStaleProof,
                HandoffError::Blocked(_) => Self::HandoffBlocked,
                HandoffError::AlreadyConsumed => Self::HandoffAlreadyConsumed,
                HandoffError::PostCommitInvalidated(_) => Self::HandoffPostCommitInvalidated,
            },
        }
    }
}

/// Результат открытия или продолжения точной операции.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenOutcome {
    pub binding: OperationBinding,
    pub phase: ExternalPhase,
    pub attempt_id: Option<Uuid>,
    pub replayed: bool,
}

/// Результат шага подготовки снимка PBS. Готовность к снимку не означает
/// разрешения на второй снимок или на передачу.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreparePbsOutcome {
    Prepared(Box<SnapshotAttempt>),
    Pending { attempt_id: Uuid },
    Waiting { blockers: Vec<CoordinatorBlocker> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbortOutcome {
    pub binding: OperationBinding,
    pub released: bool,
    pub blockers: Vec<CoordinatorBlocker>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseOutcome {
    pub released: bool,
    pub blockers: Vec<CoordinatorBlocker>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoordinatorActive {
    pub binding: OperationBinding,
    pub phase: ExternalPhase,
    pub attempt_id: Option<Uuid>,
}

/// Только наблюдаемая сводка для выбора следующего раунда. Здесь нет готовности,
/// доказательства тишины или одноразового решения.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoordinatorStatus {
    pub installation_id: Uuid,
    pub restore_generation: Uuid,
    pub maximum_round: i64,
    pub active: Option<CoordinatorActive>,
    pub last_aborted: Option<OperationBinding>,
}

#[derive(Clone)]
pub struct MaintenanceCoordinator {
    pool: PgPool,
    registry: Registry,
    store_dir: PathBuf,
    installation: Installation,
    store: ExternalStore,
    #[cfg(feature = "testkit")]
    pauses: std::sync::Arc<std::sync::Mutex<CoordinatorPauses>>,
}

fn owner_of(request: &OperationRequest) -> MaintenanceOwner {
    MaintenanceOwner {
        installation_id: request.installation_id,
        operation_id: request.operation_id,
        round: request.round,
        coordinator_id: request.coordinator_id,
        coordinator_generation: request.coordinator_generation,
        carrier_id: request.carrier_id,
    }
}

fn check_binding_for_request(
    binding: &OperationBinding,
    request: &OperationRequest,
) -> Result<(), CoordinatorError> {
    if binding.installation_id != request.installation_id {
        return Err(CoordinatorError::IdentityMismatch);
    }
    let owner = owner_of(request);
    if binding.owner() != owner {
        if binding.carrier_id != request.carrier_id
            && binding.operation_id == request.operation_id
            && binding.round == request.round
            && binding.coordinator_id == request.coordinator_id
            && binding.coordinator_generation == request.coordinator_generation
        {
            return Err(CoordinatorError::BindingMismatch);
        }
        return Err(CoordinatorError::NotOwner);
    }
    if binding.restore_generation != request.restore_generation {
        return Err(CoordinatorError::RestoreGenerationMismatch);
    }
    if binding.target != request.target {
        return Err(CoordinatorError::TargetMismatch);
    }
    Ok(())
}

fn push_blocker(out: &mut Vec<CoordinatorBlocker>, blocker: CoordinatorBlocker) {
    if out.len() < MAX_WAIT_BLOCKERS && !out.contains(&blocker) {
        out.push(blocker);
    }
}

fn map_quiet_blockers(blockers: Vec<QuietBlocker>) -> Vec<CoordinatorBlocker> {
    let mut mapped = Vec::new();
    for blocker in blockers {
        let code = match blocker {
            QuietBlocker::NoActiveFence => CoordinatorBlocker::NoActiveFence,
            QuietBlocker::FenceNotHeld => CoordinatorBlocker::FenceNotHeld,
            QuietBlocker::HandoffUnknown => CoordinatorBlocker::HandoffUnknown,
            QuietBlocker::HandoffNotUnknown => CoordinatorBlocker::HandoffNotUnknown,
            QuietBlocker::NotAborted => CoordinatorBlocker::NotAborted,
            QuietBlocker::ScopeChanged { .. } => CoordinatorBlocker::ScopeChanged,
            QuietBlocker::UnresolvedAttempts { .. } => CoordinatorBlocker::UnresolvedAttempts,
            QuietBlocker::PendingStarts { .. } => CoordinatorBlocker::PendingStarts,
            QuietBlocker::MissingCapability { .. } => CoordinatorBlocker::MissingCapability,
            QuietBlocker::MissingSession { .. } => CoordinatorBlocker::MissingSession,
            QuietBlocker::MissingAnnouncement { .. } => CoordinatorBlocker::MissingAnnouncement,
            QuietBlocker::RequestFailed { .. } => CoordinatorBlocker::RequestFailed,
            QuietBlocker::WorkerReplyRejected { .. } => CoordinatorBlocker::WorkerReplyRejected,
            QuietBlocker::WorkerNotQuiet { .. } => CoordinatorBlocker::WorkerNotQuiet,
            QuietBlocker::GenerationMismatch { .. } => CoordinatorBlocker::GenerationMismatch,
            QuietBlocker::JournalNotCommitted { .. } => CoordinatorBlocker::JournalNotCommitted,
            QuietBlocker::JournalStopped { .. } => CoordinatorBlocker::JournalStopped,
            QuietBlocker::JournalInvalid { .. } => CoordinatorBlocker::JournalInvalid,
            QuietBlocker::JournalNotCurrent { .. } => CoordinatorBlocker::JournalNotCurrent,
            QuietBlocker::EvidenceChanged { .. } => CoordinatorBlocker::EvidenceChanged,
        };
        push_blocker(&mut mapped, code);
    }
    mapped
}

impl MaintenanceCoordinator {
    pub async fn new(
        pool: PgPool,
        registry: Registry,
        config: &HubConfig,
        installation: Installation,
    ) -> Result<Self, CoordinatorError> {
        if config.deployment.kind != DeploymentKind::Installer {
            return Err(CoordinatorError::UnsupportedDeployment);
        }
        let store_dir = maintenance_startup::installer_record_store_dir(config)?;
        Self::new_for_installer(pool, registry, store_dir, installation).await
    }

    /// Тот же координатор для уже проверенной раскладки установщика: каталог
    /// записи получен общим путём `installer_record_store_dir` в `serve`.
    pub(crate) async fn new_for_installer(
        pool: PgPool,
        registry: Registry,
        store_dir: PathBuf,
        installation: Installation,
    ) -> Result<Self, CoordinatorError> {
        if installation.installation_id.is_nil()
            || installation.restore_generation.is_nil()
            || installation.owner_id.is_nil()
        {
            return Err(CoordinatorError::InvalidInput);
        }
        let store = ExternalStore::open(&store_dir).await?;
        Ok(Self {
            pool,
            registry,
            store_dir,
            installation,
            store,
            #[cfg(feature = "testkit")]
            pauses: std::sync::Arc::new(std::sync::Mutex::new(CoordinatorPauses::default())),
        })
    }

    #[cfg(feature = "testkit")]
    pub fn fail_next_write(&self) {
        self.store.fail_next_write();
    }

    #[cfg(feature = "testkit")]
    pub fn pause_next_write_before_publish(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        self.store.pause_next_write_before_publish()
    }

    #[cfg(feature = "testkit")]
    pub fn pause_next_open_before_begin(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        self.pauses
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .open_before_begin = Some(CoordinatorPause {
            reached: reached_tx,
            release: release_rx,
        });
        (reached_rx, release_tx)
    }

    #[cfg(feature = "testkit")]
    pub fn pause_next_continuity_before_final_check(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        self.pauses
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .continuity_before_final_check = Some(CoordinatorPause {
            reached: reached_tx,
            release: release_rx,
        });
        (reached_rx, release_tx)
    }

    #[cfg(feature = "testkit")]
    async fn open_before_begin_pause(&self) {
        let pause = self
            .pauses
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .open_before_begin
            .take();
        if let Some(pause) = pause {
            let _ = pause.reached.send(());
            let _ = pause.release.await;
        }
    }

    #[cfg(feature = "testkit")]
    async fn continuity_before_final_check_pause(&self) {
        let pause = self
            .pauses
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .continuity_before_final_check
            .take();
        if let Some(pause) = pause {
            let _ = pause.reached.send(());
            let _ = pause.release.await;
        }
    }

    fn validate_request(&self, request: &OperationRequest) -> Result<(), CoordinatorError> {
        if request.installation_id.is_nil()
            || request.restore_generation.is_nil()
            || request.operation_id.is_nil()
            || request.coordinator_id.is_nil()
            || request.coordinator_generation.is_nil()
            || request.carrier_id.is_nil()
            || request.round <= 0
        {
            return Err(CoordinatorError::InvalidInput);
        }
        if request.installation_id != self.installation.installation_id {
            return Err(CoordinatorError::IdentityMismatch);
        }
        if request.restore_generation != self.installation.restore_generation {
            return Err(CoordinatorError::RestoreGenerationMismatch);
        }
        maintenance_external::validate_target(&request.target)
            .map_err(|_| CoordinatorError::InvalidInput)?;
        Ok(())
    }

    async fn reconcile(&self) -> Result<(), CoordinatorError> {
        maintenance_startup::reconcile_installer_store(
            &self.pool,
            &self.store_dir,
            &self.installation,
        )
        .await
        .map_err(CoordinatorError::from)
    }

    async fn lock_checked(&self) -> Result<(LockedRecordView, StartupSnapshot), CoordinatorError> {
        let locked = self.store.lock_and_inspect().await?;
        let snapshot = maintenance_startup::validate_locked_view(
            &self.pool,
            &self.installation,
            locked.view(),
        )
        .await?;
        Ok((locked, snapshot))
    }

    async fn park_one_pending(
        &self,
        owner: &MaintenanceOwner,
        request: &OperationRequest,
    ) -> Result<bool, CoordinatorError> {
        let Some(view) = maintenance::inspect(&self.pool).await? else {
            return Ok(false);
        };
        if view.owner != *owner
            || view.restore_generation != self.installation.restore_generation
            || view.restore_generation != request.restore_generation
            || view.state != MaintenanceState::Held
            || view.handoff != HandoffState::None
            || view.scope_changed
            || view.scope_reason.is_some()
        {
            return Ok(false);
        }
        let Some(attempt) = view
            .attempts
            .iter()
            .filter(|attempt| {
                !attempt.resolved
                    && attempt.issue == AttemptKind::PendingUndeliveredStart
                    && attempt.job_state_snapshot == "dispatched"
                    && attempt.command_kind.as_deref() == Some("start_inplace_job")
                    && attempt.command_delivery_state.as_deref() == Some("pending")
                    && attempt.command_claimed_at.is_none()
            })
            .min_by_key(|attempt| (attempt.job_id, attempt.attempt))
        else {
            return Ok(false);
        };
        let (Some(command_id), Some(dispatch_attempt)) =
            (attempt.command_id, attempt.command_dispatch_attempt)
        else {
            return Ok(false);
        };
        let start = MaintenanceStart {
            job_id: attempt.job_id,
            attempt: attempt.attempt,
            machine_id: attempt.machine_id,
            command_id,
            dispatch_attempt,
        };
        maintenance::park_undelivered_start(&self.pool, owner, &start, PARK_REASON).await?;
        Ok(true)
    }

    pub async fn status(&self) -> Result<CoordinatorStatus, CoordinatorError> {
        let (locked, snapshot) = self.lock_checked().await?;
        let external = locked.view();
        let maximum_round = snapshot.max_round();
        let active = match external.and_then(|view| view.binding.as_ref()) {
            Some(binding) => {
                let view = external.ok_or(CoordinatorError::InvalidState)?;
                let phase = view.phase.ok_or(CoordinatorError::InvalidState)?;
                Some(CoordinatorActive {
                    binding: binding.clone(),
                    phase,
                    attempt_id: view.attempt_id,
                })
            }
            None => None,
        };
        let last_aborted = external.and_then(|view| view.last_aborted.clone());
        if let Some(last) = last_aborted.as_ref()
            && last.installation_id != self.installation.installation_id
        {
            return Err(CoordinatorError::IdentityMismatch);
        }
        drop(locked);
        Ok(CoordinatorStatus {
            installation_id: self.installation.installation_id,
            restore_generation: self.installation.restore_generation,
            maximum_round,
            active,
            last_aborted,
        })
    }

    pub async fn open(&self, request: &OperationRequest) -> Result<OpenOutcome, CoordinatorError> {
        self.validate_request(request)?;
        let (locked, snapshot) = self.lock_checked().await?;
        if let Some(view) = locked.view() {
            if let Some(binding) = view.binding.as_ref() {
                let phase = view.phase.ok_or(CoordinatorError::InvalidState)?;
                check_binding_for_request(binding, request)?;
                return Ok(OpenOutcome {
                    binding: binding.clone(),
                    phase,
                    attempt_id: view.attempt_id,
                    replayed: true,
                });
            }
            if view.installation_id != self.installation.installation_id {
                return Err(CoordinatorError::IdentityMismatch);
            }
            if let Some(last) = view.last_aborted.as_ref() {
                if last.installation_id != self.installation.installation_id {
                    return Err(CoordinatorError::IdentityMismatch);
                }
                if request.round <= last.round {
                    return Err(CoordinatorError::RoundNotNewer);
                }
            }
        }
        #[cfg(feature = "testkit")]
        self.open_before_begin_pause().await;
        let owner = owner_of(request);
        let db_view = maintenance::begin_strict(
            &self.pool,
            &owner,
            OPEN_REASON,
            self.installation,
            snapshot.max_round(),
        )
        .await?;
        if db_view.restore_generation != self.installation.restore_generation
            || db_view.restore_generation != request.restore_generation
        {
            return Err(CoordinatorError::RestoreGenerationMismatch);
        }
        if db_view.owner != owner {
            return Err(CoordinatorError::NotOwner);
        }
        if db_view.state != MaintenanceState::Held
            || db_view.handoff != HandoffState::None
            || db_view.scope_changed
            || db_view.scope_reason.is_some()
        {
            return Err(CoordinatorError::InvalidState);
        }
        let binding = maintenance_external::binding_from_view(&owner, &request.target, &db_view)?;
        check_binding_for_request(&binding, request)?;
        if binding.installation_id != self.installation.installation_id {
            return Err(CoordinatorError::IdentityMismatch);
        }
        if binding.restore_generation != self.installation.restore_generation {
            return Err(CoordinatorError::RestoreGenerationMismatch);
        }
        let written = self
            .store
            .bind_new_in_locked(&locked, &owner, &request.target, binding.clone())
            .await?;
        if written != binding {
            return Err(CoordinatorError::StoreContradiction);
        }
        drop(locked);
        Ok(OpenOutcome {
            binding,
            phase: ExternalPhase::Bound,
            attempt_id: None,
            replayed: false,
        })
    }

    pub async fn prepare_pbs_snapshot(
        &self,
        request: &OperationRequest,
    ) -> Result<PreparePbsOutcome, CoordinatorError> {
        self.validate_request(request)?;
        self.reconcile().await?;
        let external = self
            .store
            .inspect()
            .await?
            .ok_or(CoordinatorError::StoreMissingRecord)?;
        let binding = external
            .binding
            .as_ref()
            .ok_or(CoordinatorError::NoActiveOperation)?;
        check_binding_for_request(binding, request)?;
        match external.phase.ok_or(CoordinatorError::InvalidState)? {
            ExternalPhase::PbsPending => {
                return Ok(PreparePbsOutcome::Pending {
                    attempt_id: external.attempt_id.ok_or(CoordinatorError::InvalidState)?,
                });
            }
            ExternalPhase::PbsVerified => return Err(CoordinatorError::AlreadyVerified),
            ExternalPhase::HandoffIntent => return Err(CoordinatorError::HandoffIntentRecorded),
            ExternalPhase::Bound => {}
        }
        let owner = owner_of(request);
        let maintenance_quiet::QuietReadiness {
            ready,
            blockers,
            token,
        } = maintenance_quiet::begin_worker_quiet(&self.pool, &self.registry, &owner).await?;
        let mut token = token;
        if !ready || token.is_none() {
            if ready && token.is_none() {
                return Err(CoordinatorError::InvalidState);
            }
            let parked = self.park_one_pending(&owner, request).await?;
            if !parked {
                let mut wait = map_quiet_blockers(blockers);
                if wait.is_empty() {
                    wait.push(CoordinatorBlocker::QuietNotReady);
                }
                return Ok(PreparePbsOutcome::Waiting { blockers: wait });
            }
            let maintenance_quiet::QuietReadiness {
                ready,
                blockers,
                token: fresh_token,
            } = maintenance_quiet::check_worker_quiet(&self.pool, &self.registry, &owner).await?;
            if ready && fresh_token.is_some() {
                token = fresh_token;
            } else {
                if ready && fresh_token.is_none() {
                    return Err(CoordinatorError::InvalidState);
                }
                let mut wait = vec![CoordinatorBlocker::PendingStartParked];
                for blocker in map_quiet_blockers(blockers) {
                    push_blocker(&mut wait, blocker);
                }
                return Ok(PreparePbsOutcome::Waiting { blockers: wait });
            }
        }
        let proof = token.ok_or(CoordinatorError::InvalidState)?;
        self.reconcile().await?;
        match self
            .store
            .prepare_pbs_snapshot(&self.pool, &self.registry, &owner, &request.target, &proof)
            .await
        {
            Ok(attempt) => {
                check_binding_for_request(&attempt.binding, request)?;
                self.reconcile().await?;
                Ok(PreparePbsOutcome::Prepared(Box::new(attempt)))
            }
            Err(ExternalError::PendingAttempt(attempt_id)) => {
                Ok(PreparePbsOutcome::Pending { attempt_id })
            }
            Err(ExternalError::QuietBlocked(blockers)) => {
                let mut wait = map_quiet_blockers(blockers);
                if wait.is_empty() {
                    wait.push(CoordinatorBlocker::QuietNotReady);
                }
                Ok(PreparePbsOutcome::Waiting { blockers: wait })
            }
            Err(error) => Err(error.into()),
        }
    }

    pub async fn record_pbs_receipt(
        &self,
        request: &OperationRequest,
        expected_attempt: &SnapshotAttempt,
        receipt: &PbsSnapshotReceipt,
    ) -> Result<PinnedSnapshot, CoordinatorError> {
        self.validate_request(request)?;
        check_binding_for_request(&expected_attempt.binding, request)?;
        if expected_attempt.attempt_id.is_nil() || expected_attempt.issued_unix <= 0 {
            return Err(CoordinatorError::InvalidInput);
        }
        if receipt.attempt_id != expected_attempt.attempt_id {
            return Err(CoordinatorError::ReceiptRejected);
        }
        self.reconcile().await?;
        let owner = owner_of(request);
        let maintenance_quiet::QuietReadiness { ready, token, .. } =
            maintenance_quiet::check_worker_quiet(&self.pool, &self.registry, &owner).await?;
        let token = match (ready, token) {
            (true, Some(token)) => token,
            _ => return Err(CoordinatorError::QuietBlocked),
        };
        self.reconcile().await?;
        let pinned = self
            .store
            .record_pbs_receipt(
                &self.pool,
                &self.registry,
                &owner,
                expected_attempt,
                receipt,
                &token,
            )
            .await?;
        if pinned.binding != expected_attempt.binding
            || pinned.attempt_id != expected_attempt.attempt_id
            || pinned.issued_unix != expected_attempt.issued_unix
            || pinned.receipt != *receipt
        {
            return Err(CoordinatorError::StoreContradiction);
        }
        check_binding_for_request(&pinned.binding, request)?;
        self.reconcile().await?;
        Ok(pinned)
    }

    pub async fn verify_pbs_continuity(
        &self,
        request: &OperationRequest,
        expected_pin: &PinnedSnapshot,
    ) -> Result<(), CoordinatorError> {
        self.validate_request(request)?;
        check_binding_for_request(&expected_pin.binding, request)?;
        if expected_pin.attempt_id.is_nil() || expected_pin.issued_unix <= 0 {
            return Err(CoordinatorError::InvalidInput);
        }
        if expected_pin.receipt.attempt_id != expected_pin.attempt_id {
            return Err(CoordinatorError::ReceiptRejected);
        }
        self.reconcile().await?;
        let owner = owner_of(request);
        let maintenance_quiet::QuietReadiness { ready, token, .. } =
            maintenance_quiet::check_worker_quiet(&self.pool, &self.registry, &owner).await?;
        let token = match (ready, token) {
            (true, Some(token)) => token,
            _ => return Err(CoordinatorError::QuietBlocked),
        };
        self.reconcile().await?;
        #[cfg(feature = "testkit")]
        self.continuity_before_final_check_pause().await;
        self.reconcile().await?;
        self.store
            .check_pinned_snapshot_state(&self.pool, &owner, expected_pin)
            .await?;
        self.store
            .verify_pinned_snapshot_live_proof(&self.pool, &self.registry, &owner, &token)
            .await?;
        Ok(())
    }

    pub async fn dispatch_handoff(
        &self,
        request: &OperationRequest,
        expected_pin: &PinnedSnapshot,
    ) -> Result<HandoffDecision, CoordinatorError> {
        self.validate_request(request)?;
        check_binding_for_request(&expected_pin.binding, request)?;
        if expected_pin.attempt_id.is_nil() || expected_pin.issued_unix <= 0 {
            return Err(CoordinatorError::InvalidInput);
        }
        if expected_pin.receipt.attempt_id != expected_pin.attempt_id {
            return Err(CoordinatorError::ReceiptRejected);
        }
        let checked = maintenance_startup::checked_installer_store_view(
            &self.pool,
            &self.store_dir,
            &self.installation,
        )
        .await?;
        if let Some(view) = checked.as_ref()
            && let Some(binding) = view.binding.as_ref()
        {
            let phase = view.phase.ok_or(CoordinatorError::InvalidState)?;
            check_binding_for_request(binding, request)?;
            if phase == ExternalPhase::HandoffIntent {
                return Err(CoordinatorError::HandoffIntentRecorded);
            }
        }
        let owner = owner_of(request);
        let maintenance_quiet::QuietReadiness { ready, token, .. } =
            maintenance_quiet::check_worker_quiet(&self.pool, &self.registry, &owner).await?;
        let token = match (ready, token) {
            (true, Some(token)) => token,
            _ => return Err(CoordinatorError::QuietBlocked),
        };
        self.reconcile().await?;
        let decision = self
            .store
            .consume_handoff(&self.pool, &self.registry, &owner, expected_pin, &token)
            .await?;
        Ok(decision)
    }

    pub async fn abort(
        &self,
        request: &OperationRequest,
    ) -> Result<AbortOutcome, CoordinatorError> {
        self.validate_request(request)?;
        let (locked, _snapshot) = self.lock_checked().await?;
        let (binding, phase) = {
            let external = locked.view().ok_or(CoordinatorError::StoreMissingRecord)?;
            let binding = external
                .binding
                .as_ref()
                .ok_or(CoordinatorError::NoActiveOperation)?
                .clone();
            check_binding_for_request(&binding, request)?;
            (binding, external.phase)
        };
        if phase == Some(ExternalPhase::HandoffIntent) {
            return Err(CoordinatorError::HandoffIntentRecorded);
        }
        let owner = owner_of(request);
        let aborted = self
            .store
            .abort_operation_locked(&locked, &self.pool, &owner, ABORT_REASON)
            .await?;
        if aborted != binding {
            return Err(CoordinatorError::StoreContradiction);
        }
        drop(locked);
        let release =
            maintenance_quiet::release_worker_after_abort(&self.pool, &self.registry, &owner)
                .await?;
        self.reconcile().await?;
        Ok(AbortOutcome {
            binding: aborted,
            released: release.released,
            blockers: map_quiet_blockers(release.blockers),
        })
    }

    pub async fn release_after_abort(
        &self,
        request: &OperationRequest,
    ) -> Result<ReleaseOutcome, CoordinatorError> {
        self.validate_request(request)?;
        let (locked, _snapshot) = self.lock_checked().await?;
        {
            let external = locked.view().ok_or(CoordinatorError::StoreMissingRecord)?;
            if external.binding.is_some() || external.phase.is_some() {
                return Err(CoordinatorError::ReleaseNotMatched);
            }
            let last = external
                .last_aborted
                .as_ref()
                .ok_or(CoordinatorError::ReleaseNotMatched)?;
            check_binding_for_request(last, request)?;
        }
        drop(locked);
        let owner = owner_of(request);
        let release =
            maintenance_quiet::release_worker_after_abort(&self.pool, &self.registry, &owner)
                .await?;
        self.reconcile().await?;
        Ok(ReleaseOutcome {
            released: release.released,
            blockers: map_quiet_blockers(release.blockers),
        })
    }
}
