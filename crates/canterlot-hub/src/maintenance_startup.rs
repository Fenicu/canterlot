//! Сверка внешней записи обслуживания при запуске установленного установщиком хаба.
//! Модуль только читает базу и внешнюю запись: он не создаёт, не меняет и не снимает
//! запрет, не выдаёт передачу и не пишет квитанции.
//!
//! Файловый замок записи удерживается на время одного согласованного чтения записи и
//! снимка базы, поэтому независимый писатель не может вклиниться между ними; файловый
//! ввод-вывод при этом не выполняется под блокировками SQL.

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fmt,
    path::{Component, Path, PathBuf},
};

use canterlot_proto::job_quiet;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    config::{DeploymentKind, HubConfig},
    db,
    installation::Installation,
    maintenance::{self, MaintenanceMember, MaintenanceOwner},
    maintenance_external::{
        BoundMember, ExternalError, ExternalOperationView, ExternalPhase, ExternalStore,
        OperationBinding,
    },
};

const READ_SNAPSHOT: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";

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
    InstallationOwnerMismatch,
    HeldFenceConflict,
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

#[derive(sqlx::FromRow)]
struct FenceRow {
    installation_id: Uuid,
    round: i64,
    operation_id: Uuid,
    coordinator_id: Uuid,
    coordinator_generation: Uuid,
    restore_generation: Uuid,
    carrier_id: Uuid,
    scope_digest: Vec<u8>,
    state: String,
    handoff: String,
}

#[derive(sqlx::FromRow)]
struct MemberRow {
    round: i64,
    machine_id: Uuid,
    role: String,
    admission_generation: i64,
}

struct StartupFence {
    installation_id: Uuid,
    round: i64,
    operation_id: Uuid,
    coordinator_id: Uuid,
    coordinator_generation: Uuid,
    restore_generation: Uuid,
    carrier_id: Uuid,
    scope_digest: Vec<u8>,
    state: String,
    handoff: String,
    members: Vec<BoundMember>,
}

struct StartupSnapshot {
    installation_id: Uuid,
    restore_generation: Uuid,
    fences: Vec<StartupFence>,
    current_members: Option<Vec<BoundMember>>,
}

/// Единый путь каталога внешней записи для текущей раскладки установщика:
/// родитель абсолютного `/.../attachments` из `[attachments].blob_dir`.
pub fn installer_record_store_dir(config: &HubConfig) -> Result<PathBuf, StartupReconcileError> {
    if config.deployment.kind != DeploymentKind::Installer {
        return Err(StartupReconcileError::LayoutInvalid);
    }
    let blobs = &config.attachments.blob_dir;
    if !blobs.is_absolute()
        || blobs.file_name() != Some(OsStr::new("attachments"))
        || blobs
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err(StartupReconcileError::LayoutInvalid);
    }
    let parent = blobs.parent().ok_or(StartupReconcileError::LayoutInvalid)?;
    if parent.as_os_str().is_empty() || parent == Path::new("/") {
        return Err(StartupReconcileError::LayoutInvalid);
    }
    Ok(parent.to_path_buf())
}

/// Сверить внешнюю запись с согласованным снимком базы до запуска обслуживания,
/// фоновых задач, посева пресетов и отметки готовности.
pub async fn reconcile_installer_startup(
    pool: &PgPool,
    config: &HubConfig,
) -> Result<(), StartupReconcileError> {
    if config.deployment.kind != DeploymentKind::Installer {
        return Ok(());
    }
    let store_dir = installer_record_store_dir(config)?;
    let store = ExternalStore::open(&store_dir)
        .await
        .map_err(map_store_error)?;
    let locked = store.lock_and_inspect().await.map_err(map_store_error)?;
    // Замок записи удерживается до конца сверки; файловый ввод-вывод уже завершён
    // до начала снимка базы, под блокировками SQL файлы не читаются.
    let snapshot = load_startup_snapshot(pool).await?;
    reconcile_view(locked.view(), &snapshot)
}

fn map_store_error(error: ExternalError) -> StartupReconcileError {
    match error {
        ExternalError::Busy => StartupReconcileError::RecordBusy,
        ExternalError::Corrupt(_) | ExternalError::Contradiction(_) => {
            StartupReconcileError::RecordCorrupt
        }
        ExternalError::UnsafeStore(_) | ExternalError::InvalidInput(_) => {
            StartupReconcileError::StoreUnsafe
        }
        ExternalError::Io(_) | ExternalError::TaskFailed => StartupReconcileError::StoreIo,
        ExternalError::MissingRecord => StartupReconcileError::RecordMissing,
        _ => StartupReconcileError::RecordCorrupt,
    }
}

async fn load_startup_snapshot(pool: &PgPool) -> Result<StartupSnapshot, StartupReconcileError> {
    let mut tx = db::begin_with(pool, READ_SNAPSHOT)
        .await
        .map_err(|_| StartupReconcileError::DbError)?;
    let result = load_snapshot_in_tx(&mut tx).await;
    match result {
        Ok(snapshot) => {
            tx.commit()
                .await
                .map_err(|_| StartupReconcileError::DbError)?;
            Ok(snapshot)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

async fn load_snapshot_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<StartupSnapshot, StartupReconcileError> {
    let installation: Option<(Uuid, Uuid)> = sqlx::query_as(
        "select installation_id, restore_generation from installation where singleton",
    )
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| StartupReconcileError::DbError)?;
    let Some((installation_id, restore_generation)) = installation else {
        return Err(StartupReconcileError::DbError);
    };
    let rows: Vec<FenceRow> = sqlx::query_as(
        "select installation_id, round, operation_id, coordinator_id,
                coordinator_generation, restore_generation, carrier_id, scope_digest,
                state, handoff
           from maintenance_fences
          where installation_id=$1
          order by round",
    )
    .bind(installation_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|_| StartupReconcileError::DbError)?;
    let member_rows: Vec<MemberRow> = sqlx::query_as(
        "select round, machine_id, role, admission_generation
           from maintenance_fence_members
          where installation_id=$1
          order by round, machine_id, role",
    )
    .bind(installation_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|_| StartupReconcileError::DbError)?;
    let mut members_by_round: BTreeMap<i64, Vec<BoundMember>> = BTreeMap::new();
    for row in member_rows {
        members_by_round
            .entry(row.round)
            .or_default()
            .push(BoundMember {
                machine_id: row.machine_id,
                role: row.role,
                admission_generation: row.admission_generation,
            });
    }
    let mut fences = Vec::with_capacity(rows.len());
    for row in rows {
        let members = members_by_round.remove(&row.round).unwrap_or_default();
        fences.push(StartupFence {
            installation_id: row.installation_id,
            round: row.round,
            operation_id: row.operation_id,
            coordinator_id: row.coordinator_id,
            coordinator_generation: row.coordinator_generation,
            restore_generation: row.restore_generation,
            carrier_id: row.carrier_id,
            scope_digest: row.scope_digest,
            state: row.state,
            handoff: row.handoff,
            members,
        });
    }
    if !members_by_round.is_empty() {
        return Err(StartupReconcileError::DbError);
    }
    let current_members = if let Some(latest) = fences.last() {
        let mut current = maintenance::membership_in_tx(&mut **tx, latest.carrier_id)
            .await
            .map_err(|_| StartupReconcileError::DbError)?;
        current.sort_by_key(|member| (member.machine_id, member.role.clone()));
        Some(
            current
                .into_iter()
                .map(|member| BoundMember {
                    machine_id: member.machine_id,
                    role: member.role,
                    admission_generation: member.admission_generation,
                })
                .collect(),
        )
    } else {
        None
    };
    Ok(StartupSnapshot {
        installation_id,
        restore_generation,
        fences,
        current_members,
    })
}

fn reconcile_view(
    view: Option<&ExternalOperationView>,
    snapshot: &StartupSnapshot,
) -> Result<(), StartupReconcileError> {
    let Some(view) = view else {
        if snapshot.fences.is_empty() {
            return Ok(());
        }
        return Err(StartupReconcileError::RecordMissing);
    };
    if view.installation_id != snapshot.installation_id {
        return Err(StartupReconcileError::InstallationMismatch);
    }
    if let Some(binding) = view.binding.as_ref() {
        let phase = view.phase.ok_or(StartupReconcileError::StateMismatch)?;
        let Some(latest) = snapshot.fences.last() else {
            return Err(StartupReconcileError::RecordOrphan);
        };
        if latest.round != binding.round {
            return Err(if latest.round > binding.round {
                StartupReconcileError::RecordSuperseded
            } else {
                StartupReconcileError::RecordOrphan
            });
        }
        validate_fence_binding(latest, binding, snapshot, true)?;
        match phase {
            ExternalPhase::Bound | ExternalPhase::PbsPending | ExternalPhase::PbsVerified => {
                if latest.state != "held" || latest.handoff != "none" {
                    return Err(StartupReconcileError::StateMismatch);
                }
            }
            ExternalPhase::HandoffIntent => {
                if latest.state != "held" {
                    return Err(StartupReconcileError::StateMismatch);
                }
                match latest.handoff.as_str() {
                    "unknown" => {}
                    "none" => return Err(StartupReconcileError::HandoffIntentHeldNone),
                    _ => return Err(StartupReconcileError::StateMismatch),
                }
            }
        }
        let Some(current) = snapshot.current_members.as_ref() else {
            return Err(StartupReconcileError::MembershipMismatch);
        };
        if current != &binding.members {
            return Err(StartupReconcileError::MembershipMismatch);
        }
        validate_history(view, snapshot)?;
        return Ok(());
    }
    let Some(last) = view.last_aborted.as_ref() else {
        return Err(StartupReconcileError::StateMismatch);
    };
    if last.installation_id != snapshot.installation_id {
        return Err(StartupReconcileError::InstallationMismatch);
    }
    if last.restore_generation != snapshot.restore_generation {
        return Err(StartupReconcileError::RestoreGenerationMismatch);
    }
    let Some(latest) = snapshot.fences.last() else {
        return Err(StartupReconcileError::RecordOrphan);
    };
    if latest.round != last.round {
        return Err(if latest.round > last.round {
            StartupReconcileError::RecordSuperseded
        } else {
            StartupReconcileError::RoundMismatch
        });
    }
    if latest.state != "aborted" || latest.handoff != "none" {
        return Err(StartupReconcileError::StateMismatch);
    }
    validate_fence_binding(latest, last, snapshot, false)?;
    validate_history(view, snapshot)?;
    Ok(())
}

fn validate_history(
    view: &ExternalOperationView,
    snapshot: &StartupSnapshot,
) -> Result<(), StartupReconcileError> {
    let latest_aborted = snapshot
        .fences
        .iter()
        .rev()
        .find(|fence| fence.state == "aborted");
    match (view.last_aborted.as_ref(), latest_aborted) {
        (None, None) => Ok(()),
        (Some(binding), Some(fence)) => {
            if binding.installation_id != snapshot.installation_id {
                return Err(StartupReconcileError::InstallationMismatch);
            }
            if fence.round != binding.round {
                return Err(if fence.round > binding.round {
                    StartupReconcileError::RecordSuperseded
                } else {
                    StartupReconcileError::HistoryMismatch
                });
            }
            if fence.state != "aborted" || fence.handoff != "none" {
                return Err(StartupReconcileError::HistoryMismatch);
            }
            validate_fence_binding(fence, binding, snapshot, false)?;
            Ok(())
        }
        (Some(_), None) | (None, Some(_)) => Err(StartupReconcileError::HistoryMismatch),
    }
}

fn validate_fence_binding(
    fence: &StartupFence,
    binding: &OperationBinding,
    snapshot: &StartupSnapshot,
    active: bool,
) -> Result<(), StartupReconcileError> {
    if fence.installation_id != snapshot.installation_id
        || binding.installation_id != snapshot.installation_id
    {
        return Err(StartupReconcileError::InstallationMismatch);
    }
    if fence.round != binding.round {
        return Err(StartupReconcileError::RoundMismatch);
    }
    let owner = MaintenanceOwner {
        installation_id: fence.installation_id,
        operation_id: fence.operation_id,
        round: fence.round,
        coordinator_id: fence.coordinator_id,
        coordinator_generation: fence.coordinator_generation,
        carrier_id: fence.carrier_id,
    };
    if !binding.matches_owner(&owner) {
        return Err(StartupReconcileError::OwnerMismatch);
    }
    if binding.restore_generation != fence.restore_generation {
        return Err(StartupReconcileError::RestoreGenerationMismatch);
    }
    if active && binding.restore_generation != snapshot.restore_generation {
        return Err(StartupReconcileError::RestoreGenerationMismatch);
    }
    if fence.members != binding.members {
        return Err(StartupReconcileError::MembershipMismatch);
    }
    if job_quiet::scope_digest_hex(&fence.scope_digest) != binding.scope_digest {
        return Err(StartupReconcileError::ScopeMismatch);
    }
    let members: Vec<MaintenanceMember> = fence
        .members
        .iter()
        .map(|member| MaintenanceMember {
            machine_id: member.machine_id,
            role: member.role.clone(),
            admission_generation: member.admission_generation,
        })
        .collect();
    let recomputed = job_quiet::scope_digest_hex(&maintenance::scope_digest(&members));
    if recomputed != binding.scope_digest {
        return Err(StartupReconcileError::ScopeMismatch);
    }
    Ok(())
}
