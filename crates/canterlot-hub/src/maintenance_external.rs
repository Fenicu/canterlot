//! Долговечная внешняя запись операции обслуживания хаба: привязка точного
//! удерживаемого раунда, подготовка PBS, квитанция проверки снимка и одноразовый
//! переход к передаче. Запись лежит вне заменяемой базы и переживает её дамп.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    maintenance::{MaintenanceError, MaintenanceOwner},
    maintenance_quiet::{HandoffDecision, HandoffError, QuietBlocker, VerifiedQuiet},
    session::Registry,
};

/// Проверенная цель обновления: версия и точная идентичность сборки.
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
    pub receipt: PbsSnapshotReceipt,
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
    #[error("PBS receipt rejected: {0}")]
    ReceiptRejected(&'static str),
    #[error("handoff intent already recorded; no retry or pre-handoff abort is allowed")]
    HandoffIntentRecorded,
    #[error("external maintenance record I/O failed: {0}")]
    Io(#[from] std::io::Error),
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

#[derive(Clone, Debug)]
pub struct ExternalStore {
    dir: PathBuf,
    #[cfg(feature = "testkit")]
    fail_next_write: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ExternalStore {
    pub async fn open(dir: &Path) -> Result<Self, ExternalError> {
        Ok(Self {
            dir: dir.to_path_buf(),
            #[cfg(feature = "testkit")]
            fail_next_write: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    #[cfg(feature = "testkit")]
    pub fn fail_next_write(&self) {
        self.fail_next_write
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub async fn inspect(&self) -> Result<Option<ExternalOperationView>, ExternalError> {
        Err(ExternalError::MissingRecord)
    }

    pub async fn bind_operation(
        &self,
        _pool: &PgPool,
        _owner: &MaintenanceOwner,
        _target: &DeploymentTarget,
    ) -> Result<OperationBinding, ExternalError> {
        Err(ExternalError::MissingRecord)
    }

    pub async fn prepare_pbs_snapshot(
        &self,
        _pool: &PgPool,
        _registry: &Registry,
        _owner: &MaintenanceOwner,
        _proof: &VerifiedQuiet,
    ) -> Result<SnapshotAttempt, ExternalError> {
        Err(ExternalError::MissingRecord)
    }

    pub async fn record_pbs_receipt(
        &self,
        _pool: &PgPool,
        _registry: &Registry,
        _owner: &MaintenanceOwner,
        _receipt: &PbsSnapshotReceipt,
        _proof: &VerifiedQuiet,
    ) -> Result<PinnedSnapshot, ExternalError> {
        Err(ExternalError::MissingRecord)
    }

    pub async fn consume_handoff(
        &self,
        _pool: &PgPool,
        _registry: &Registry,
        _owner: &MaintenanceOwner,
        _proof: &VerifiedQuiet,
    ) -> Result<HandoffDecision, ExternalError> {
        Err(ExternalError::MissingRecord)
    }

    pub async fn abort_operation(
        &self,
        _pool: &PgPool,
        _owner: &MaintenanceOwner,
        _reason: &str,
    ) -> Result<OperationBinding, ExternalError> {
        Err(ExternalError::MissingRecord)
    }
}
