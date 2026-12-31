//! Долговечная внешняя запись операции обслуживания хаба: привязка точного
//! удерживаемого раунда, подготовка PBS, квитанция проверки снимка и одноразовый
//! переход к передаче. Запись лежит вне заменяемой базы и переживает её дамп.
//!
//! Файловый замок сериализует конкурентные дескрипторы и процессы и не держит
//! транзакцию или блокировку PostgreSQL во время файловых операций и опросов
//! воркеров. Блокирующая запись сама удерживает тот же замок до синхронизации
//! файла и каталога, поэтому отмена вызывающей задачи не открывает гонку.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read as _, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use canterlot_proto::job_quiet;
use chrono::Utc;
use rustix::fs::{FlockOperation, OFlags, flock};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::task;
use uuid::Uuid;

use crate::{
    db,
    maintenance::{
        self, HandoffState, MaintenanceError, MaintenanceMember, MaintenanceOwner,
        MaintenanceState, MaintenanceView, TerminalOutcome,
    },
    maintenance_quiet::{self, HandoffDecision, HandoffError, QuietBlocker, VerifiedQuiet},
    session::Registry,
};

const RECORD_FORMAT: u32 = 1;
const RECORD_FILE: &str = "maintenance-external-operation.json";
const TEMP_FILE: &str = ".maintenance-external-operation.tmp";
const LOCK_FILE: &str = ".maintenance-external-operation.lock";
const MAX_RECORD_BYTES: u64 = 64 * 1024;
const MAX_VOLID_BYTES: usize = 512;
const MAX_NOTES_BYTES: usize = 256;
const READ_SNAPSHOT: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";
const PHASE_BOUND: &str = "bound";
const PHASE_PENDING: &str = "pbs_pending";
const PHASE_VERIFIED: &str = "pbs_verified";
const PHASE_INTENT: &str = "handoff_intent";

/// Проверенная цель обновления: версия и полная идентичность сборки (40 hex).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentTarget {
    pub version: String,
    pub build_identity: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundMember {
    pub machine_id: Uuid,
    pub role: String,
    pub admission_generation: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationBinding {
    pub installation_id: Uuid,
    pub operation_id: Uuid,
    pub round: i64,
    pub coordinator_id: Uuid,
    pub coordinator_generation: Uuid,
    pub carrier_id: Uuid,
    pub restore_generation: Uuid,
    pub members: Vec<BoundMember>,
    pub scope_digest: String,
    pub target: DeploymentTarget,
}

impl OperationBinding {
    pub fn owner(&self) -> MaintenanceOwner {
        MaintenanceOwner {
            installation_id: self.installation_id,
            operation_id: self.operation_id,
            round: self.round,
            coordinator_id: self.coordinator_id,
            coordinator_generation: self.coordinator_generation,
            carrier_id: self.carrier_id,
        }
    }

    pub fn matches_owner(&self, owner: &MaintenanceOwner) -> bool {
        self.owner() == *owner
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotIdentity {
    pub volid: String,
    pub notes: String,
    pub started_unix: i64,
    pub verified_unix: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PbsSnapshotReceipt {
    pub attempt_id: Uuid,
    pub snapshot_record_sha256: String,
    pub identity: SnapshotIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotAttempt {
    pub attempt_id: Uuid,
    pub binding: OperationBinding,
    pub issued_unix: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedSnapshot {
    pub binding: OperationBinding,
    pub attempt_id: Uuid,
    pub issued_unix: i64,
    pub receipt: PbsSnapshotReceipt,
}

/// Неконфиденциальные факты записи операции установщика о подтверждённом локальном
/// откате: идентификатор записи, её цель и прежняя версия, терминальные результат и
/// фаза, а также OID восстановленной базы. Сам файл записи и дамп хаб не читает; их
/// подлинность и целостность проверяет носитель до вызова сверки.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RollbackEvidence {
    pub record_id: Uuid,
    pub record_target: String,
    pub record_previous: String,
    pub record_result: String,
    pub record_phase: String,
    pub database_oid: u32,
}

/// Аргумент явной сверки после намерения передачи.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconciliationEvidence {
    Updated,
    RolledBack(RollbackEvidence),
}

impl ReconciliationEvidence {
    pub fn outcome(&self) -> TerminalOutcome {
        match self {
            Self::Updated => TerminalOutcome::Updated,
            Self::RolledBack(_) => TerminalOutcome::RolledBack,
        }
    }

    pub fn rollback(&self) -> Option<&RollbackEvidence> {
        match self {
            Self::Updated => None,
            Self::RolledBack(evidence) => Some(evidence),
        }
    }
}

/// Долговечный терминальный исход сверки в записи вне заменяемой базы.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconciledRecord {
    pub outcome: TerminalOutcome,
    pub binding: OperationBinding,
    pub attempt_id: Uuid,
    pub issued_unix: i64,
    pub receipt: PbsSnapshotReceipt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback: Option<RollbackEvidence>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalPhase {
    Bound,
    PbsPending,
    PbsVerified,
    HandoffIntent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalOperationView {
    pub installation_id: Uuid,
    pub phase: Option<ExternalPhase>,
    pub binding: Option<OperationBinding>,
    pub attempt_id: Option<Uuid>,
    pub attempt_issued_unix: Option<i64>,
    pub receipt: Option<PbsSnapshotReceipt>,
    pub last_aborted: Option<OperationBinding>,
    pub last_reconciled: Option<ReconciledRecord>,
}

#[derive(Debug, thiserror::Error)]
pub enum ExternalError {
    #[error("invalid external maintenance input: {0}")]
    InvalidInput(&'static str),
    #[error("external maintenance record is missing")]
    MissingRecord,
    #[error("unsafe external maintenance store: {0}")]
    UnsafeStore(&'static str),
    #[error("corrupt external maintenance record: {0}")]
    Corrupt(&'static str),
    #[error("external maintenance contradiction: {0}")]
    Contradiction(&'static str),
    #[error("maintenance operation is not owned by this binding")]
    NotOwner,
    #[error("maintenance binding does not match the current fence state")]
    BindingMismatch,
    #[error("maintenance quiet boundary is not satisfied: {0:?}")]
    QuietBlocked(Vec<QuietBlocker>),
    #[error("pending snapshot attempt {0} requires reconciliation")]
    PendingAttempt(Uuid),
    #[error("reconciliation is not allowed from the recorded operation state")]
    ReconcileNotAllowed,
    #[error("reconciliation conflicts with the recorded terminal outcome")]
    ReconcileConflict,
    #[error("external maintenance store is busy")]
    Busy,
    #[error("PBS receipt rejected: {0}")]
    ReceiptRejected(&'static str),
    #[error("handoff intent already recorded; no retry or pre-handoff abort is allowed")]
    HandoffIntentRecorded,
    #[error("external maintenance record I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("external maintenance record task failed")]
    TaskFailed,
    #[error("maintenance error: {0}")]
    Maintenance(#[from] MaintenanceError),
    #[error("handoff error: {0}")]
    Handoff(#[from] HandoffError),
}

impl From<sqlx::Error> for ExternalError {
    fn from(error: sqlx::Error) -> Self {
        Self::Maintenance(MaintenanceError::Db(error))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRecord {
    format: u32,
    installation_id: Uuid,
    current: Option<StoredCurrent>,
    last_aborted: Option<OperationBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_reconciled: Option<ReconciledRecord>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCurrent {
    phase: String,
    binding: OperationBinding,
    attempt_id: Option<Uuid>,
    attempt_issued_unix: Option<i64>,
    receipt: Option<PbsSnapshotReceipt>,
}

#[cfg(feature = "testkit")]
#[derive(Debug)]
struct TestPause {
    reached: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

struct WriterPause {
    #[cfg(feature = "testkit")]
    point: Option<TestPause>,
}

impl WriterPause {
    fn wait_before_publish(self) {
        #[cfg(feature = "testkit")]
        if let Some(point) = self.point {
            let _ = point.reached.send(());
            let _ = point.release.recv();
        }
    }
}

#[derive(Clone, Debug)]
pub struct ExternalStore {
    dir: PathBuf,
    #[cfg(feature = "testkit")]
    fail_next_write: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(feature = "testkit")]
    write_pause: Arc<std::sync::Mutex<Option<TestPause>>>,
}

struct StoreLock {
    file: File,
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}

pub(crate) struct LockedRecordView {
    view: Option<ExternalOperationView>,
    _lock: Arc<StoreLock>,
}

impl LockedRecordView {
    pub(crate) fn view(&self) -> Option<&ExternalOperationView> {
        self.view.as_ref()
    }
}

struct PreparedTransition {
    record: StoredRecord,
    binding: OperationBinding,
    attempt_id: Option<Uuid>,
    attempt_issued_unix: Option<i64>,
    receipt: Option<PbsSnapshotReceipt>,
}

impl ExternalStore {
    pub async fn open(dir: &Path) -> Result<Self, ExternalError> {
        let path = dir.to_path_buf();
        let work = path.clone();
        task::spawn_blocking(move || validate_store_dir(&work))
            .await
            .map_err(|_| ExternalError::TaskFailed)??;
        Ok(Self {
            dir: path,
            #[cfg(feature = "testkit")]
            fail_next_write: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(feature = "testkit")]
            write_pause: Arc::new(std::sync::Mutex::new(None)),
        })
    }

    #[cfg(feature = "testkit")]
    pub fn fail_next_write(&self) {
        self.fail_next_write
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(feature = "testkit")]
    pub fn pause_next_write_before_publish(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *self
            .write_pause
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(TestPause {
            reached: reached_tx,
            release: release_rx,
        });
        (reached_rx, release_tx)
    }

    async fn lock(&self) -> Result<Arc<StoreLock>, ExternalError> {
        let dir = self.dir.clone();
        task::spawn_blocking(move || lock_store(&dir))
            .await
            .map_err(|_| ExternalError::TaskFailed)?
    }

    async fn read_record(&self) -> Result<Option<StoredRecord>, ExternalError> {
        let dir = self.dir.clone();
        let bytes = task::spawn_blocking(move || read_record_bytes(&dir))
            .await
            .map_err(|_| ExternalError::TaskFailed)??;
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        let record: StoredRecord =
            serde_json::from_slice(&bytes).map_err(|_| ExternalError::Corrupt("malformed_json"))?;
        validate_record(&record).map_err(ExternalError::Corrupt)?;
        Ok(Some(record))
    }

    async fn write_record(
        &self,
        record: &StoredRecord,
        lock: &Arc<StoreLock>,
    ) -> Result<(), ExternalError> {
        validate_record(record).map_err(ExternalError::Corrupt)?;
        let bytes = serde_json::to_vec(record).map_err(|_| ExternalError::Corrupt("encode"))?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(ExternalError::Corrupt("record_too_large"));
        }
        #[cfg(feature = "testkit")]
        if self
            .fail_next_write
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(ExternalError::Io(io::Error::other(
                "injected external record write failure",
            )));
        }
        let pause = WriterPause {
            #[cfg(feature = "testkit")]
            point: self
                .write_pause
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take(),
        };
        let dir = self.dir.clone();
        let writer_lock = Arc::clone(lock);
        task::spawn_blocking(move || {
            let _writer_lock = writer_lock;
            write_record_bytes(&dir, &bytes, pause)
        })
        .await
        .map_err(|_| ExternalError::TaskFailed)?
    }

    pub async fn inspect(&self) -> Result<Option<ExternalOperationView>, ExternalError> {
        let lock = self.lock().await?;
        let record = self.read_record().await?;
        drop(lock);
        Ok(record.map(view_from_record))
    }

    pub(crate) async fn lock_and_inspect(&self) -> Result<LockedRecordView, ExternalError> {
        let lock = self.lock().await?;
        let record = self.read_record().await?;
        Ok(LockedRecordView {
            view: record.map(view_from_record),
            _lock: lock,
        })
    }

    pub async fn bind_operation(
        &self,
        pool: &PgPool,
        owner: &MaintenanceOwner,
        target: &DeploymentTarget,
    ) -> Result<OperationBinding, ExternalError> {
        maintenance::validate_owner(owner)?;
        validate_target(target).map_err(ExternalError::InvalidInput)?;
        let view = load_db_view(pool).await?;
        let Some(view) = view else {
            return Err(ExternalError::BindingMismatch);
        };
        if view.owner != *owner {
            return Err(ExternalError::NotOwner);
        }
        let binding = binding_from_view(owner, target, &view)?;
        let lock = self.lock().await?;
        let existing = self.read_record().await?;
        let Some(record) = existing else {
            let next = StoredRecord {
                format: RECORD_FORMAT,
                installation_id: owner.installation_id,
                current: Some(StoredCurrent {
                    phase: PHASE_BOUND.into(),
                    binding: binding.clone(),
                    attempt_id: None,
                    attempt_issued_unix: None,
                    receipt: None,
                }),
                last_aborted: None,
                last_reconciled: None,
            };
            self.write_record(&next, &lock).await?;
            return Ok(binding);
        };
        if record.installation_id != owner.installation_id {
            return Err(ExternalError::Contradiction("installation_mismatch"));
        }
        if let Some(current) = record.current.as_ref() {
            let phase = current_phase(current).map_err(ExternalError::Corrupt)?;
            if phase == ExternalPhase::Bound && current.binding == binding {
                return Ok(current.binding.clone());
            }
            return Err(ExternalError::Contradiction("operation_already_recorded"));
        }
        let mut last_aborted = None;
        let mut last_reconciled = None;
        if let Some(last) = record.last_aborted.as_ref() {
            if binding.round <= last.round {
                return Err(ExternalError::Contradiction("aborted_round_not_newer"));
            }
            last_aborted = Some(last.clone());
        }
        if let Some(last) = record.last_reconciled.as_ref() {
            if binding.round <= last.binding.round {
                return Err(ExternalError::Contradiction("aborted_round_not_newer"));
            }
            last_reconciled = Some(last.clone());
        }
        if last_aborted.is_none() && last_reconciled.is_none() {
            return Err(ExternalError::Corrupt("empty_record"));
        }
        let next = StoredRecord {
            format: record.format,
            installation_id: record.installation_id,
            current: Some(StoredCurrent {
                phase: PHASE_BOUND.into(),
                binding: binding.clone(),
                attempt_id: None,
                attempt_issued_unix: None,
                receipt: None,
            }),
            last_aborted,
            last_reconciled,
        };
        self.write_record(&next, &lock).await?;
        Ok(binding)
    }

    pub async fn prepare_pbs_snapshot(
        &self,
        pool: &PgPool,
        registry: &Registry,
        owner: &MaintenanceOwner,
        expected_target: &DeploymentTarget,
        proof: &VerifiedQuiet,
    ) -> Result<SnapshotAttempt, ExternalError> {
        maintenance::validate_owner(owner)?;
        validate_target(expected_target).map_err(ExternalError::InvalidInput)?;
        let lock = self.lock().await?;
        let record = self
            .read_record()
            .await?
            .ok_or(ExternalError::MissingRecord)?;
        let current = record
            .current
            .as_ref()
            .ok_or(ExternalError::Contradiction("no_active_operation"))?;
        let binding = current.binding.clone();
        require_owner(&binding, owner)?;
        if binding.target != *expected_target {
            return Err(ExternalError::Contradiction("expected_target_mismatch"));
        }
        match current_phase(current).map_err(ExternalError::Corrupt)? {
            ExternalPhase::HandoffIntent => return Err(ExternalError::HandoffIntentRecorded),
            ExternalPhase::PbsPending => {
                return Err(ExternalError::PendingAttempt(
                    current
                        .attempt_id
                        .ok_or(ExternalError::Corrupt("attempt_id"))?,
                ));
            }
            ExternalPhase::PbsVerified => {
                return Err(ExternalError::Contradiction("pbs_already_verified"));
            }
            ExternalPhase::Bound => {}
        }
        drop(lock);

        check_binding_against_db(pool, &binding).await?;
        verify_live_proof(pool, registry, owner, proof).await?;
        check_binding_against_db(pool, &binding).await?;

        let lock = self.lock().await?;
        let record = self
            .read_record()
            .await?
            .ok_or(ExternalError::MissingRecord)?;
        let current = record
            .current
            .as_ref()
            .ok_or(ExternalError::Contradiction("no_active_operation"))?;
        require_owner(&current.binding, owner)?;
        match current_phase(current).map_err(ExternalError::Corrupt)? {
            ExternalPhase::HandoffIntent => return Err(ExternalError::HandoffIntentRecorded),
            ExternalPhase::PbsPending => {
                return Err(ExternalError::PendingAttempt(
                    current
                        .attempt_id
                        .ok_or(ExternalError::Corrupt("attempt_id"))?,
                ));
            }
            ExternalPhase::PbsVerified => {
                return Err(ExternalError::Contradiction("pbs_already_verified"));
            }
            ExternalPhase::Bound => {}
        }
        if current.binding != binding {
            return Err(ExternalError::Contradiction("expected_target_mismatch"));
        }
        let attempt_id = Uuid::now_v7();
        let issued_unix = Utc::now().timestamp();
        if issued_unix <= 0 {
            return Err(ExternalError::InvalidInput("clock"));
        }
        let next = StoredRecord {
            format: record.format,
            installation_id: record.installation_id,
            current: Some(StoredCurrent {
                phase: PHASE_PENDING.into(),
                binding: binding.clone(),
                attempt_id: Some(attempt_id),
                attempt_issued_unix: Some(issued_unix),
                receipt: None,
            }),
            last_aborted: record.last_aborted,
            last_reconciled: record.last_reconciled,
        };
        self.write_record(&next, &lock).await?;
        drop(lock);

        check_binding_against_db(pool, &binding).await?;
        verify_live_proof(pool, registry, owner, proof).await?;
        Ok(SnapshotAttempt {
            attempt_id,
            binding,
            issued_unix,
        })
    }

    pub async fn record_pbs_receipt(
        &self,
        pool: &PgPool,
        registry: &Registry,
        owner: &MaintenanceOwner,
        expected_attempt: &SnapshotAttempt,
        receipt: &PbsSnapshotReceipt,
        proof: &VerifiedQuiet,
    ) -> Result<PinnedSnapshot, ExternalError> {
        maintenance::validate_owner(owner)?;
        validate_binding(&expected_attempt.binding).map_err(ExternalError::InvalidInput)?;
        if expected_attempt.attempt_id.is_nil() || expected_attempt.issued_unix <= 0 {
            return Err(ExternalError::InvalidInput("attempt"));
        }
        let transition = self
            .read_receipt_transition(owner, expected_attempt, receipt)
            .await?;
        let PreparedTransition {
            record,
            binding,
            attempt_id,
            attempt_issued_unix,
            receipt: stored_receipt,
        } = transition;
        let attempt_id = attempt_id.ok_or(ExternalError::Corrupt("attempt_id"))?;
        let issued_unix = attempt_issued_unix.ok_or(ExternalError::Corrupt("attempt_issued"))?;
        let already_verified = current_phase(
            record
                .current
                .as_ref()
                .ok_or(ExternalError::Contradiction("no_active_operation"))?,
        )
        .map_err(ExternalError::Corrupt)?
            == ExternalPhase::PbsVerified;

        if already_verified {
            let lock = self.lock().await?;
            let record = self
                .read_record()
                .await?
                .ok_or(ExternalError::MissingRecord)?;
            let current = record
                .current
                .as_ref()
                .ok_or(ExternalError::Contradiction("no_active_operation"))?;
            require_owner(&current.binding, owner)?;
            match current_phase(current).map_err(ExternalError::Corrupt)? {
                ExternalPhase::HandoffIntent => {
                    return Err(ExternalError::HandoffIntentRecorded);
                }
                ExternalPhase::Bound | ExternalPhase::PbsPending => {
                    return Err(ExternalError::Contradiction("attempt_state_changed"));
                }
                ExternalPhase::PbsVerified => {}
            }
            if current.binding != binding
                || current.attempt_id != Some(attempt_id)
                || current.attempt_issued_unix != Some(issued_unix)
                || current.receipt.as_ref() != stored_receipt.as_ref()
            {
                return Err(ExternalError::Contradiction("attempt_state_changed"));
            }
            drop(lock);
            check_binding_against_db(pool, &binding).await?;
            verify_live_proof(pool, registry, owner, proof).await?;
            return Ok(PinnedSnapshot {
                binding,
                attempt_id,
                issued_unix,
                receipt: stored_receipt.ok_or(ExternalError::Corrupt("receipt"))?,
            });
        }
        check_binding_against_db(pool, &binding).await?;
        verify_live_proof(pool, registry, owner, proof).await?;
        check_binding_against_db(pool, &binding).await?;

        let lock = self.lock().await?;
        let record = self
            .read_record()
            .await?
            .ok_or(ExternalError::MissingRecord)?;
        let current = record
            .current
            .as_ref()
            .ok_or(ExternalError::Contradiction("no_active_operation"))?;
        require_owner(&current.binding, owner)?;
        match current_phase(current).map_err(ExternalError::Corrupt)? {
            ExternalPhase::HandoffIntent => return Err(ExternalError::HandoffIntentRecorded),
            ExternalPhase::Bound => {
                return Err(ExternalError::Contradiction("attempt_required"));
            }
            ExternalPhase::PbsVerified => {
                return Err(ExternalError::Contradiction("attempt_state_changed"));
            }
            ExternalPhase::PbsPending => {}
        }
        if current.binding != binding
            || current.attempt_id != Some(attempt_id)
            || current.attempt_issued_unix != Some(issued_unix)
        {
            return Err(ExternalError::Contradiction("expected_attempt_mismatch"));
        }
        let next = StoredRecord {
            format: record.format,
            installation_id: record.installation_id,
            current: Some(StoredCurrent {
                phase: PHASE_VERIFIED.into(),
                binding: binding.clone(),
                attempt_id: Some(attempt_id),
                attempt_issued_unix: Some(issued_unix),
                receipt: Some(receipt.clone()),
            }),
            last_aborted: record.last_aborted,
            last_reconciled: record.last_reconciled,
        };
        self.write_record(&next, &lock).await?;
        drop(lock);

        check_binding_against_db(pool, &binding).await?;
        verify_live_proof(pool, registry, owner, proof).await?;
        Ok(PinnedSnapshot {
            binding,
            attempt_id,
            issued_unix,
            receipt: receipt.clone(),
        })
    }

    async fn read_receipt_transition(
        &self,
        owner: &MaintenanceOwner,
        expected_attempt: &SnapshotAttempt,
        receipt: &PbsSnapshotReceipt,
    ) -> Result<PreparedTransition, ExternalError> {
        let lock = self.lock().await?;
        let record = self
            .read_record()
            .await?
            .ok_or(ExternalError::MissingRecord)?;
        let result = (|| {
            let current = record
                .current
                .as_ref()
                .ok_or(ExternalError::Contradiction("no_active_operation"))?;
            require_owner(&current.binding, owner)?;
            let phase = current_phase(current).map_err(ExternalError::Corrupt)?;
            match phase {
                ExternalPhase::HandoffIntent => {
                    return Err(ExternalError::HandoffIntentRecorded);
                }
                ExternalPhase::Bound => {
                    return Err(ExternalError::Contradiction("attempt_required"));
                }
                ExternalPhase::PbsPending | ExternalPhase::PbsVerified => {}
            }
            if current.binding != expected_attempt.binding
                || current.attempt_id != Some(expected_attempt.attempt_id)
                || current.attempt_issued_unix != Some(expected_attempt.issued_unix)
            {
                return Err(ExternalError::Contradiction("expected_attempt_mismatch"));
            }
            check_receipt_for_attempt(
                receipt,
                &current.binding,
                expected_attempt.attempt_id,
                expected_attempt.issued_unix,
            )
            .map_err(ExternalError::ReceiptRejected)?;
            if phase == ExternalPhase::PbsVerified {
                let stored = current
                    .receipt
                    .as_ref()
                    .ok_or(ExternalError::Corrupt("receipt"))?;
                if stored != receipt {
                    return Err(ExternalError::ReceiptRejected("receipt_conflict"));
                }
            }
            Ok(PreparedTransition {
                record: record.clone(),
                binding: current.binding.clone(),
                attempt_id: current.attempt_id,
                attempt_issued_unix: current.attempt_issued_unix,
                receipt: current.receipt.clone(),
            })
        })();
        drop(lock);
        result
    }

    pub async fn consume_handoff(
        &self,
        pool: &PgPool,
        registry: &Registry,
        owner: &MaintenanceOwner,
        expected: &PinnedSnapshot,
        proof: &VerifiedQuiet,
    ) -> Result<HandoffDecision, ExternalError> {
        maintenance::validate_owner(owner)?;
        validate_binding(&expected.binding).map_err(ExternalError::InvalidInput)?;
        if expected.attempt_id.is_nil() || expected.issued_unix <= 0 {
            return Err(ExternalError::InvalidInput("attempt"));
        }
        if !expected.binding.matches_owner(owner) {
            return Err(ExternalError::NotOwner);
        }
        check_receipt_for_attempt(
            &expected.receipt,
            &expected.binding,
            expected.attempt_id,
            expected.issued_unix,
        )
        .map_err(ExternalError::ReceiptRejected)?;
        self.read_expected_verified(owner, expected).await?;

        check_binding_against_db(pool, &expected.binding).await?;
        verify_live_proof(pool, registry, owner, proof).await?;
        check_binding_against_db(pool, &expected.binding).await?;

        let lock = self.lock().await?;
        let record = self
            .read_record()
            .await?
            .ok_or(ExternalError::MissingRecord)?;
        let current = record
            .current
            .as_ref()
            .ok_or(ExternalError::Contradiction("no_active_operation"))?;
        require_owner(&current.binding, owner)?;
        match current_phase(current).map_err(ExternalError::Corrupt)? {
            ExternalPhase::HandoffIntent => return Err(ExternalError::HandoffIntentRecorded),
            ExternalPhase::Bound | ExternalPhase::PbsPending => {
                return Err(ExternalError::Contradiction("receipt_required"));
            }
            ExternalPhase::PbsVerified => {}
        }
        if current.binding != expected.binding
            || current.attempt_id != Some(expected.attempt_id)
            || current.attempt_issued_unix != Some(expected.issued_unix)
            || current.receipt.as_ref() != Some(&expected.receipt)
        {
            return Err(ExternalError::Contradiction("expected_pin_mismatch"));
        }
        let next = StoredRecord {
            format: record.format,
            installation_id: record.installation_id,
            current: Some(StoredCurrent {
                phase: PHASE_INTENT.into(),
                binding: current.binding.clone(),
                attempt_id: current.attempt_id,
                attempt_issued_unix: current.attempt_issued_unix,
                receipt: current.receipt.clone(),
            }),
            last_aborted: record.last_aborted,
            last_reconciled: record.last_reconciled,
        };
        self.write_record(&next, &lock).await?;
        drop(lock);
        let decision =
            maintenance_quiet::consume_handoff_decision(pool, registry, owner, proof).await?;
        Ok(decision)
    }

    async fn read_expected_verified(
        &self,
        owner: &MaintenanceOwner,
        expected: &PinnedSnapshot,
    ) -> Result<(), ExternalError> {
        let lock = self.lock().await?;
        let record = self
            .read_record()
            .await?
            .ok_or(ExternalError::MissingRecord)?;
        let result = (|| {
            let current = record
                .current
                .as_ref()
                .ok_or(ExternalError::Contradiction("no_active_operation"))?;
            require_owner(&current.binding, owner)?;
            match current_phase(current).map_err(ExternalError::Corrupt)? {
                ExternalPhase::HandoffIntent => Err(ExternalError::HandoffIntentRecorded),
                ExternalPhase::Bound | ExternalPhase::PbsPending => {
                    Err(ExternalError::Contradiction("receipt_required"))
                }
                ExternalPhase::PbsVerified => {
                    if current.binding != expected.binding
                        || current.attempt_id != Some(expected.attempt_id)
                        || current.attempt_issued_unix != Some(expected.issued_unix)
                        || current.receipt.as_ref() != Some(&expected.receipt)
                    {
                        return Err(ExternalError::Contradiction("expected_pin_mismatch"));
                    }
                    Ok(())
                }
            }
        })();
        drop(lock);
        result
    }

    /// Статическая часть непотребляющей проверки закреплённого снимка: точная
    /// форма, запись под замком и текущая привязка в базе, без живого доказательства.
    pub(crate) async fn check_pinned_snapshot_state(
        &self,
        pool: &PgPool,
        owner: &MaintenanceOwner,
        expected: &PinnedSnapshot,
    ) -> Result<(), ExternalError> {
        maintenance::validate_owner(owner)?;
        validate_binding(&expected.binding).map_err(ExternalError::InvalidInput)?;
        if expected.attempt_id.is_nil() || expected.issued_unix <= 0 {
            return Err(ExternalError::InvalidInput("attempt"));
        }
        if !expected.binding.matches_owner(owner) {
            return Err(ExternalError::NotOwner);
        }
        check_receipt_for_attempt(
            &expected.receipt,
            &expected.binding,
            expected.attempt_id,
            expected.issued_unix,
        )
        .map_err(ExternalError::ReceiptRejected)?;
        self.read_expected_verified(owner, expected).await?;
        check_binding_against_db(pool, &expected.binding).await
    }

    /// Финальная живая проверка доказательства без последующих ожиданий: общая
    /// граница базы, журналов и синхронного захвата реестра остаётся последней.
    pub(crate) async fn verify_pinned_snapshot_live_proof(
        &self,
        pool: &PgPool,
        registry: &Registry,
        owner: &MaintenanceOwner,
        proof: &VerifiedQuiet,
    ) -> Result<(), ExternalError> {
        verify_live_proof(pool, registry, owner, proof).await
    }

    /// Записать новую привязку в уже удерживаемом замке записи, без повторного
    /// захвата flock. Сохраняет терминальную историю отмены.
    pub(crate) async fn bind_new_in_locked(
        &self,
        locked: &LockedRecordView,
        owner: &MaintenanceOwner,
        target: &DeploymentTarget,
        binding: OperationBinding,
    ) -> Result<OperationBinding, ExternalError> {
        maintenance::validate_owner(owner)?;
        validate_target(target).map_err(ExternalError::InvalidInput)?;
        validate_binding(&binding).map_err(ExternalError::InvalidInput)?;
        if !binding.matches_owner(owner) {
            return Err(ExternalError::NotOwner);
        }
        if binding.target != *target || binding.installation_id != owner.installation_id {
            return Err(ExternalError::Contradiction("binding_target"));
        }
        let (last_aborted, last_reconciled) = match locked.view() {
            None => (None, None),
            Some(view) => {
                if view.installation_id != owner.installation_id {
                    return Err(ExternalError::Contradiction("installation_mismatch"));
                }
                if view.binding.is_some() {
                    return Err(ExternalError::Contradiction("operation_already_recorded"));
                }
                let mut last_aborted = None;
                let mut last_reconciled = None;
                if let Some(last) = view.last_aborted.as_ref() {
                    if binding.round <= last.round {
                        return Err(ExternalError::Contradiction("aborted_round_not_newer"));
                    }
                    last_aborted = Some(last.clone());
                }
                if let Some(last) = view.last_reconciled.as_ref() {
                    if binding.round <= last.binding.round {
                        return Err(ExternalError::Contradiction("aborted_round_not_newer"));
                    }
                    last_reconciled = Some(last.clone());
                }
                if last_aborted.is_none() && last_reconciled.is_none() {
                    return Err(ExternalError::Corrupt("empty_record"));
                }
                (last_aborted, last_reconciled)
            }
        };
        let next = StoredRecord {
            format: RECORD_FORMAT,
            installation_id: owner.installation_id,
            current: Some(StoredCurrent {
                phase: PHASE_BOUND.into(),
                binding: binding.clone(),
                attempt_id: None,
                attempt_issued_unix: None,
                receipt: None,
            }),
            last_aborted,
            last_reconciled,
        };
        self.write_record(&next, &locked._lock).await?;
        Ok(binding)
    }

    pub async fn abort_operation(
        &self,
        pool: &PgPool,
        owner: &MaintenanceOwner,
        reason: &str,
    ) -> Result<OperationBinding, ExternalError> {
        maintenance::validate_owner(owner)?;
        let locked = self.lock_and_inspect().await?;
        self.abort_operation_locked(&locked, pool, owner, reason)
            .await
    }

    /// Отмена в уже удерживаемом замке записи: точная запись и владелец
    /// проверяются до изменения базы, затем запись отмены фиксируется тем же замком.
    pub(crate) async fn abort_operation_locked(
        &self,
        locked: &LockedRecordView,
        pool: &PgPool,
        owner: &MaintenanceOwner,
        reason: &str,
    ) -> Result<OperationBinding, ExternalError> {
        maintenance::validate_owner(owner)?;
        let (record_installation, binding) = {
            let view = locked.view().ok_or(ExternalError::MissingRecord)?;
            let binding = view
                .binding
                .as_ref()
                .ok_or(ExternalError::Contradiction("no_active_operation"))?;
            require_owner(binding, owner)?;
            let phase = view.phase.ok_or(ExternalError::Corrupt("phase"))?;
            if phase == ExternalPhase::HandoffIntent {
                return Err(ExternalError::HandoffIntentRecorded);
            }
            (view.installation_id, binding.clone())
        };
        let aborted = maintenance::abort_pre_handoff(pool, owner, reason).await?;
        check_aborted_view(&aborted, &binding)?;
        let next = StoredRecord {
            format: RECORD_FORMAT,
            installation_id: record_installation,
            current: None,
            last_aborted: Some(binding.clone()),
            last_reconciled: locked.view().and_then(|view| view.last_reconciled.clone()),
        };
        self.write_record(&next, &locked._lock).await?;
        Ok(binding)
    }

    /// Зафиксировать терминальный исход после намерения передачи под замком записи.
    /// Точная активная привязка и пин заменяются durable-исходом; повтор того же
    /// исхода идемпотентен, даже если уже открыт следующий раунд.
    pub(crate) async fn commit_reconciled(
        &self,
        owner: &MaintenanceOwner,
        expected_pin: &PinnedSnapshot,
        evidence: &ReconciliationEvidence,
    ) -> Result<ReconciledRecord, ExternalError> {
        maintenance::validate_owner(owner)?;
        validate_binding(&expected_pin.binding).map_err(ExternalError::InvalidInput)?;
        if expected_pin.attempt_id.is_nil()
            || expected_pin.issued_unix <= 0
            || expected_pin.issued_unix > 9_999_999_999
        {
            return Err(ExternalError::InvalidInput("attempt"));
        }
        if !expected_pin.binding.matches_owner(owner) {
            return Err(ExternalError::NotOwner);
        }
        check_receipt_for_attempt(
            &expected_pin.receipt,
            &expected_pin.binding,
            expected_pin.attempt_id,
            expected_pin.issued_unix,
        )
        .map_err(ExternalError::InvalidInput)?;
        validate_evidence_for_binding(evidence, &expected_pin.binding)
            .map_err(ExternalError::InvalidInput)?;
        let lock = self.lock().await?;
        let record = self
            .read_record()
            .await?
            .ok_or(ExternalError::MissingRecord)?;
        if record.installation_id != owner.installation_id {
            return Err(ExternalError::Contradiction("installation_mismatch"));
        }
        if let Some(existing) = record.last_reconciled.as_ref()
            && reconciled_matches(existing, expected_pin, evidence)
        {
            return Ok(existing.clone());
        }
        let Some(current) = record.current.as_ref() else {
            return Err(ExternalError::ReconcileConflict);
        };
        require_owner(&current.binding, owner)?;
        if current.binding != expected_pin.binding
            || current.attempt_id != Some(expected_pin.attempt_id)
            || current.attempt_issued_unix != Some(expected_pin.issued_unix)
            || current.receipt.as_ref() != Some(&expected_pin.receipt)
        {
            return Err(ExternalError::Contradiction("expected_pin_mismatch"));
        }
        if current_phase(current).map_err(ExternalError::Corrupt)? != ExternalPhase::HandoffIntent {
            return Err(ExternalError::ReconcileNotAllowed);
        }
        let reconciled = ReconciledRecord {
            outcome: evidence.outcome(),
            binding: current.binding.clone(),
            attempt_id: expected_pin.attempt_id,
            issued_unix: expected_pin.issued_unix,
            receipt: expected_pin.receipt.clone(),
            rollback: evidence.rollback().cloned(),
        };
        validate_reconciled(&reconciled, record.installation_id)
            .map_err(ExternalError::Contradiction)?;
        let next = StoredRecord {
            format: record.format,
            installation_id: record.installation_id,
            current: None,
            last_aborted: record.last_aborted,
            last_reconciled: Some(reconciled.clone()),
        };
        self.write_record(&next, &lock).await?;
        Ok(reconciled)
    }
}

pub(crate) fn reconciled_matches(
    record: &ReconciledRecord,
    expected_pin: &PinnedSnapshot,
    evidence: &ReconciliationEvidence,
) -> bool {
    record.outcome == evidence.outcome()
        && record.binding == expected_pin.binding
        && record.attempt_id == expected_pin.attempt_id
        && record.issued_unix == expected_pin.issued_unix
        && record.receipt == expected_pin.receipt
        && record.rollback == evidence.rollback().cloned()
}

pub(crate) fn validate_evidence_for_binding(
    evidence: &ReconciliationEvidence,
    binding: &OperationBinding,
) -> Result<(), &'static str> {
    let ReconciliationEvidence::RolledBack(rollback) = evidence else {
        return Ok(());
    };
    if rollback.record_id.is_nil()
        || !validate_version(&rollback.record_target)
        || !validate_version(&rollback.record_previous)
        || rollback.record_result != "RolledBack"
        || rollback.record_phase != "done"
        || rollback.database_oid == 0
    {
        return Err("rollback_evidence");
    }
    if rollback.record_target != binding.target.version
        || rollback.record_previous == rollback.record_target
    {
        return Err("rollback_evidence_target");
    }
    Ok(())
}

pub(crate) fn validate_reconciled(
    record: &ReconciledRecord,
    installation_id: Uuid,
) -> Result<(), &'static str> {
    validate_binding(&record.binding)?;
    if record.binding.installation_id != installation_id {
        return Err("installation_mismatch");
    }
    if record.attempt_id.is_nil() || record.issued_unix <= 0 || record.issued_unix > 9_999_999_999 {
        return Err("reconciled_attempt");
    }
    check_receipt_for_attempt(
        &record.receipt,
        &record.binding,
        record.attempt_id,
        record.issued_unix,
    )?;
    match record.outcome {
        TerminalOutcome::Updated => {
            if record.rollback.is_some() {
                return Err("reconciled_rollback");
            }
        }
        TerminalOutcome::RolledBack => {
            let Some(rollback) = record.rollback.as_ref() else {
                return Err("reconciled_rollback");
            };
            validate_evidence_for_binding(
                &ReconciliationEvidence::RolledBack(rollback.clone()),
                &record.binding,
            )?;
        }
    }
    Ok(())
}

fn validate_store_dir(dir: &Path) -> Result<(), ExternalError> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(ExternalError::UnsafeStore("store_directory_missing"));
        }
        Err(error) => return Err(error.into()),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(ExternalError::UnsafeStore("store_directory"));
    }
    Ok(())
}

fn lock_store(dir: &Path) -> Result<Arc<StoreLock>, ExternalError> {
    validate_store_dir(dir)?;
    let path = dir.join(LOCK_FILE);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() || meta.nlink() != 1 => {
            return Err(ExternalError::UnsafeStore("lock_file"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(&path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.nlink() != 1 {
        return Err(ExternalError::UnsafeStore("lock_file"));
    }
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Arc::new(StoreLock { file })),
        Err(error) => {
            let error: io::Error = error.into();
            if error.kind() == io::ErrorKind::WouldBlock {
                Err(ExternalError::Busy)
            } else {
                Err(error.into())
            }
        }
    }
}

fn read_record_bytes(dir: &Path) -> Result<Option<Vec<u8>>, ExternalError> {
    validate_store_dir(dir)?;
    let path = dir.join(RECORD_FILE);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.nlink() != 1 {
        return Err(ExternalError::UnsafeStore("record_file"));
    }
    if meta.len() > MAX_RECORD_BYTES {
        return Err(ExternalError::Corrupt("record_too_large"));
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(&path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.nlink() != 1 {
        return Err(ExternalError::UnsafeStore("record_file"));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(ExternalError::Corrupt("record_too_large"));
    }
    Ok(Some(bytes))
}

fn write_record_bytes(dir: &Path, bytes: &[u8], pause: WriterPause) -> Result<(), ExternalError> {
    validate_store_dir(dir)?;
    let path = dir.join(RECORD_FILE);
    let temp = dir.join(TEMP_FILE);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() || meta.nlink() != 1 => {
            return Err(ExternalError::UnsafeStore("record_file"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    match fs::symlink_metadata(&temp) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() || meta.nlink() != 1 => {
            return Err(ExternalError::UnsafeStore("record_temp"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(&temp)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.nlink() != 1 {
        return Err(ExternalError::UnsafeStore("record_temp"));
    }
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    pause.wait_before_publish();
    fs::rename(&temp, &path)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

pub(crate) fn validate_version(text: &str) -> bool {
    let mut parts = text.split('.');
    let numbers = [
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default(),
    ];
    parts.next().is_none()
        && numbers.iter().all(|part| {
            !part.is_empty()
                && part.len() <= 6
                && part.bytes().all(|byte| byte.is_ascii_digit())
                && (part.len() == 1 || !part.starts_with('0'))
        })
}

fn valid_hex(text: &str, bytes: usize) -> bool {
    text.len() == bytes * 2
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn validate_target(target: &DeploymentTarget) -> Result<(), &'static str> {
    if !validate_version(&target.version) {
        return Err("target_version");
    }
    if !valid_hex(&target.build_identity, 20) {
        return Err("target_build_identity");
    }
    Ok(())
}

pub(crate) fn validate_binding(binding: &OperationBinding) -> Result<(), &'static str> {
    validate_target(&binding.target).map_err(|_| "binding_target")?;
    if binding.installation_id.is_nil()
        || binding.operation_id.is_nil()
        || binding.coordinator_id.is_nil()
        || binding.coordinator_generation.is_nil()
        || binding.carrier_id.is_nil()
        || binding.restore_generation.is_nil()
        || binding.round <= 0
    {
        return Err("binding_owner");
    }
    if binding.members.is_empty() {
        return Err("binding_members");
    }
    let mut previous_machine: Option<Uuid> = None;
    let mut carrier_count = 0usize;
    for member in &binding.members {
        if member.machine_id.is_nil() || member.admission_generation < 0 {
            return Err("binding_members");
        }
        if !matches!(member.role.as_str(), "carrier" | "runner") {
            return Err("binding_members_role");
        }
        if previous_machine == Some(member.machine_id) {
            return Err("binding_members_order");
        }
        if let Some(previous) = previous_machine
            && member.machine_id < previous
        {
            return Err("binding_members_order");
        }
        previous_machine = Some(member.machine_id);
        if member.role == "carrier" {
            carrier_count += 1;
            if member.machine_id != binding.carrier_id {
                return Err("binding_carrier");
            }
        }
    }
    if carrier_count != 1 {
        return Err("binding_carrier");
    }
    if !valid_hex(&binding.scope_digest, 32) {
        return Err("binding_scope_digest");
    }
    let members: Vec<MaintenanceMember> = binding
        .members
        .iter()
        .map(|member| MaintenanceMember {
            machine_id: member.machine_id,
            role: member.role.clone(),
            admission_generation: member.admission_generation,
        })
        .collect();
    let expected = job_quiet::scope_digest_hex(&maintenance::scope_digest(&members));
    if expected != binding.scope_digest {
        return Err("binding_scope_digest_mismatch");
    }
    Ok(())
}

fn current_phase(current: &StoredCurrent) -> Result<ExternalPhase, &'static str> {
    match current.phase.as_str() {
        PHASE_BOUND => Ok(ExternalPhase::Bound),
        PHASE_PENDING => Ok(ExternalPhase::PbsPending),
        PHASE_VERIFIED => Ok(ExternalPhase::PbsVerified),
        PHASE_INTENT => Ok(ExternalPhase::HandoffIntent),
        _ => Err("phase"),
    }
}

fn check_receipt_shape(receipt: &PbsSnapshotReceipt) -> Result<(), &'static str> {
    if receipt.attempt_id.is_nil() {
        return Err("receipt_attempt");
    }
    if !valid_hex(&receipt.snapshot_record_sha256, 32) {
        return Err("snapshot_digest");
    }
    let identity = &receipt.identity;
    if identity.volid.is_empty()
        || identity.volid.len() > MAX_VOLID_BYTES
        || !identity.volid.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'.' | b'_' | b'-')
        })
    {
        return Err("snapshot_volid");
    }
    if identity.notes.is_empty()
        || identity.notes.len() > MAX_NOTES_BYTES
        || !identity.notes.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'+')
        })
    {
        return Err("snapshot_notes");
    }
    if identity.started_unix <= 0
        || identity.started_unix > 9_999_999_999
        || identity.verified_unix < identity.started_unix
        || identity.verified_unix > 9_999_999_999
    {
        return Err("snapshot_timing");
    }
    Ok(())
}

pub(crate) fn check_receipt_for_attempt(
    receipt: &PbsSnapshotReceipt,
    binding: &OperationBinding,
    attempt_id: Uuid,
    issued_unix: i64,
) -> Result<(), &'static str> {
    if receipt.attempt_id != attempt_id {
        return Err("attempt_mismatch");
    }
    check_receipt_shape(receipt)?;
    let sha12 = &binding.target.build_identity[..12];
    let expected_notes = format!("pre-{sha12}-{attempt_id}");
    if receipt.identity.notes != expected_notes {
        return Err("snapshot_notes");
    }
    if receipt.identity.started_unix < issued_unix {
        return Err("snapshot_before_attempt");
    }
    Ok(())
}

fn validate_current(current: &StoredCurrent) -> Result<(), &'static str> {
    validate_binding(&current.binding)?;
    let phase = current_phase(current)?;
    match phase {
        ExternalPhase::Bound => {
            if current.attempt_id.is_some()
                || current.attempt_issued_unix.is_some()
                || current.receipt.is_some()
            {
                return Err("bound_fields");
            }
        }
        ExternalPhase::PbsPending => {
            let Some(attempt_id) = current.attempt_id else {
                return Err("attempt_id");
            };
            if attempt_id.is_nil() {
                return Err("attempt_id");
            }
            let Some(issued) = current.attempt_issued_unix else {
                return Err("attempt_issued");
            };
            if issued <= 0 {
                return Err("attempt_issued");
            }
            if current.receipt.is_some() {
                return Err("pending_receipt");
            }
        }
        ExternalPhase::PbsVerified | ExternalPhase::HandoffIntent => {
            let Some(attempt_id) = current.attempt_id else {
                return Err("attempt_id");
            };
            let Some(issued) = current.attempt_issued_unix else {
                return Err("attempt_issued");
            };
            if issued <= 0 {
                return Err("attempt_issued");
            }
            let Some(receipt) = current.receipt.as_ref() else {
                return Err("receipt");
            };
            check_receipt_for_attempt(receipt, &current.binding, attempt_id, issued)?;
        }
    }
    Ok(())
}

fn validate_record(record: &StoredRecord) -> Result<(), &'static str> {
    if record.format != RECORD_FORMAT {
        return Err("format");
    }
    if record.installation_id.is_nil() {
        return Err("installation_id");
    }
    if record.current.is_none() && record.last_aborted.is_none() && record.last_reconciled.is_none()
    {
        return Err("empty_record");
    }
    if let Some(current) = record.current.as_ref() {
        validate_current(current)?;
        if current.binding.installation_id != record.installation_id {
            return Err("installation_mismatch");
        }
        if let Some(last) = record.last_aborted.as_ref() {
            validate_binding(last)?;
            if last.installation_id != record.installation_id {
                return Err("installation_mismatch");
            }
            if current.binding.round <= last.round {
                return Err("aborted_round_order");
            }
        }
        if let Some(last) = record.last_reconciled.as_ref() {
            validate_reconciled(last, record.installation_id)?;
            if current.binding.round <= last.binding.round {
                return Err("aborted_round_order");
            }
        }
    }
    if let Some(last) = record.last_aborted.as_ref() {
        validate_binding(last)?;
        if last.installation_id != record.installation_id {
            return Err("installation_mismatch");
        }
    }
    if let Some(last) = record.last_reconciled.as_ref() {
        validate_reconciled(last, record.installation_id)?;
    }
    Ok(())
}

fn view_from_record(record: StoredRecord) -> ExternalOperationView {
    let mut view = ExternalOperationView {
        installation_id: record.installation_id,
        phase: None,
        binding: None,
        attempt_id: None,
        attempt_issued_unix: None,
        receipt: None,
        last_aborted: record.last_aborted,
        last_reconciled: record.last_reconciled,
    };
    if let Some(current) = record.current {
        view.phase = current_phase(&current).ok();
        view.binding = Some(current.binding);
        view.attempt_id = current.attempt_id;
        view.attempt_issued_unix = current.attempt_issued_unix;
        view.receipt = current.receipt;
    }
    view
}

async fn load_db_view(pool: &PgPool) -> Result<Option<MaintenanceView>, ExternalError> {
    let mut tx = db::begin_with(pool, READ_SNAPSHOT).await?;
    match maintenance::inspect_in_tx(&mut tx).await {
        Ok(view) => {
            tx.commit().await?;
            Ok(view)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(ExternalError::Maintenance(MaintenanceError::Db(error)))
        }
    }
}

pub(crate) fn binding_from_view(
    owner: &MaintenanceOwner,
    target: &DeploymentTarget,
    view: &MaintenanceView,
) -> Result<OperationBinding, ExternalError> {
    if view.owner != *owner {
        return Err(ExternalError::NotOwner);
    }
    if view.state != MaintenanceState::Held || view.handoff != HandoffState::None {
        return Err(ExternalError::BindingMismatch);
    }
    if view.scope_changed || view.scope_reason.is_some() {
        return Err(ExternalError::BindingMismatch);
    }
    let mut members: Vec<BoundMember> = view
        .members
        .iter()
        .map(|member| BoundMember {
            machine_id: member.machine_id,
            role: member.role.clone(),
            admission_generation: member.admission_generation,
        })
        .collect();
    members.sort_by_key(|member| (member.machine_id, member.role.clone()));
    if members.is_empty()
        || !members
            .iter()
            .any(|member| member.role == "carrier" && member.machine_id == owner.carrier_id)
    {
        return Err(ExternalError::BindingMismatch);
    }
    let binding = OperationBinding {
        installation_id: owner.installation_id,
        operation_id: owner.operation_id,
        round: owner.round,
        coordinator_id: owner.coordinator_id,
        coordinator_generation: owner.coordinator_generation,
        carrier_id: owner.carrier_id,
        restore_generation: view.restore_generation,
        members,
        scope_digest: job_quiet::scope_digest_hex(&view.scope_digest),
        target: target.clone(),
    };
    validate_binding(&binding).map_err(|_| ExternalError::BindingMismatch)?;
    Ok(binding)
}

async fn check_binding_against_db(
    pool: &PgPool,
    binding: &OperationBinding,
) -> Result<(), ExternalError> {
    let Some(view) = load_db_view(pool).await? else {
        return Err(ExternalError::BindingMismatch);
    };
    if view.owner != binding.owner()
        || view.restore_generation != binding.restore_generation
        || view.state != MaintenanceState::Held
        || view.handoff != HandoffState::None
        || view.scope_changed
        || view.scope_reason.is_some()
        || job_quiet::scope_digest_hex(&view.scope_digest) != binding.scope_digest
    {
        return Err(ExternalError::BindingMismatch);
    }
    let mut members: Vec<BoundMember> = view
        .members
        .iter()
        .map(|member| BoundMember {
            machine_id: member.machine_id,
            role: member.role.clone(),
            admission_generation: member.admission_generation,
        })
        .collect();
    members.sort_by_key(|member| (member.machine_id, member.role.clone()));
    if members != binding.members {
        return Err(ExternalError::BindingMismatch);
    }
    Ok(())
}

pub(crate) fn check_aborted_view(
    view: &MaintenanceView,
    binding: &OperationBinding,
) -> Result<(), ExternalError> {
    if view.owner != binding.owner()
        || view.restore_generation != binding.restore_generation
        || view.state != MaintenanceState::Aborted
        || view.handoff != HandoffState::None
        || view.scope_changed
        || view.scope_reason.is_some()
        || job_quiet::scope_digest_hex(&view.scope_digest) != binding.scope_digest
    {
        return Err(ExternalError::BindingMismatch);
    }
    let mut members: Vec<BoundMember> = view
        .members
        .iter()
        .map(|member| BoundMember {
            machine_id: member.machine_id,
            role: member.role.clone(),
            admission_generation: member.admission_generation,
        })
        .collect();
    members.sort_by_key(|member| (member.machine_id, member.role.clone()));
    if members != binding.members {
        return Err(ExternalError::BindingMismatch);
    }
    Ok(())
}

fn require_owner(
    binding: &OperationBinding,
    owner: &MaintenanceOwner,
) -> Result<(), ExternalError> {
    if binding.matches_owner(owner) {
        Ok(())
    } else {
        Err(ExternalError::NotOwner)
    }
}

async fn verify_live_proof(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
    proof: &VerifiedQuiet,
) -> Result<(), ExternalError> {
    let blockers =
        maintenance_quiet::verify_quiet_proof_for_owner(pool, registry, owner, proof).await?;
    if blockers.is_empty() {
        Ok(())
    } else {
        Err(ExternalError::QuietBlocked(blockers))
    }
}
