//! Сверка внешней записи обслуживания при запуске установленного установщиком хаба.
//! Модуль только читает базу и внешнюю запись: он не создаёт, не меняет и не снимает
//! запрет, не выдаёт передачу и не пишет квитанции.

use std::{fmt, path::PathBuf};

use sqlx::PgPool;

use crate::{
    config::{DeploymentKind, HubConfig},
    maintenance_external::ExternalStore,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupReconcileError {
    LayoutInvalid,
    StoreUnsafe,
    StoreIo,
    RecordBusy,
    RecordCorrupt,
    RecordMissing,
    RecordOrphan,
    DbError,
    InstallationMismatch,
    RestoreGenerationMismatch,
    OwnerMismatch,
    RoundMismatch,
    RecordSuperseded,
    MembershipMismatch,
    ScopeMismatch,
    HistoryMismatch,
    StateMismatch,
    HandoffIntentHeldNone,
}

impl StartupReconcileError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::LayoutInvalid => "maintenance_startup_layout_invalid",
            Self::StoreUnsafe => "maintenance_startup_store_unsafe",
            Self::StoreIo => "maintenance_startup_store_io",
            Self::RecordBusy => "maintenance_startup_record_busy",
            Self::RecordCorrupt => "maintenance_startup_record_corrupt",
            Self::RecordMissing => "maintenance_startup_record_missing",
            Self::RecordOrphan => "maintenance_startup_record_orphan",
            Self::DbError => "maintenance_startup_db_error",
            Self::InstallationMismatch => "maintenance_startup_installation_mismatch",
            Self::RestoreGenerationMismatch => "maintenance_startup_restore_generation_mismatch",
            Self::OwnerMismatch => "maintenance_startup_owner_mismatch",
            Self::RoundMismatch => "maintenance_startup_round_mismatch",
            Self::RecordSuperseded => "maintenance_startup_record_superseded",
            Self::MembershipMismatch => "maintenance_startup_membership_mismatch",
            Self::ScopeMismatch => "maintenance_startup_scope_mismatch",
            Self::HistoryMismatch => "maintenance_startup_history_mismatch",
            Self::StateMismatch => "maintenance_startup_state_mismatch",
            Self::HandoffIntentHeldNone => "maintenance_startup_intent_held_none",
        }
    }
}

impl fmt::Display for StartupReconcileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for StartupReconcileError {}

/// Единый путь каталога внешней записи для текущей раскладки установщика.
pub fn installer_record_store_dir(config: &HubConfig) -> Result<PathBuf, StartupReconcileError> {
    let _ = config;
    Err(StartupReconcileError::LayoutInvalid)
}

/// Сверить внешнюю запись с базой до запуска обслуживания и фоновых задач.
pub async fn reconcile_installer_startup(
    _pool: &PgPool,
    config: &HubConfig,
) -> Result<(), StartupReconcileError> {
    let _ = ExternalStore::open;
    match config.deployment.kind {
        DeploymentKind::Installer => Err(StartupReconcileError::RecordMissing),
        DeploymentKind::Compose | DeploymentKind::Manual => Ok(()),
    }
}
