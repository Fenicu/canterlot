//! Сверка внешней записи обслуживания при запуске установленного установщиком хаба.
//! Модуль только читает базу и внешнюю запись: он не создаёт, не меняет и не снимает
//! запрет, не выдаёт передачу и не пишет квитанции.
//!
//! Файловый замок записи удерживается на время одного согласованного чтения записи и
//! снимка базы, поэтому независимый писатель не может вклиниться между ними; файловый
//! ввод-вывод при этом не выполняется под блокировками SQL.

use std::{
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
            Self::InstallationOwnerMismatch => "maintenance_startup_installation_owner_mismatch",
            Self::HeldFenceConflict => "maintenance_startup_held_fence_conflict",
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
    terminal_outcome: Option<String>,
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
    terminal_outcome: Option<String>,
    members: Vec<BoundMember>,
}

pub(crate) struct StartupSnapshot {
    installation_id: Uuid,
    restore_generation: Uuid,
    owner_id: Uuid,
    latest: Option<StartupFence>,
    latest_aborted: Option<StartupFence>,
    latest_reconciled: Option<StartupFence>,
    local_blocked_rounds: Vec<i64>,
    foreign_held: bool,
    current_members: Option<Vec<BoundMember>>,
}

impl StartupSnapshot {
    pub(crate) fn max_round(&self) -> i64 {
        self.latest.as_ref().map(|fence| fence.round).unwrap_or(0)
    }
}

/// Единый путь каталога внешней записи для текущей раскладки установщика:
/// родитель абсолютного `/.../attachments` из `[attachments].blob_dir`.
pub fn installer_record_store_dir(config: &HubConfig) -> Result<PathBuf, StartupReconcileError> {
    installer_record_store_dir_for(config.deployment.kind, &config.attachments.blob_dir)
}

/// Общая раскладка каталога записи для полного конфига и раннего клиента:
/// клиент разбирает только `[deployment]` и `[attachments]`, не читая секретов.
pub(crate) fn installer_record_store_dir_for(
    kind: DeploymentKind,
    blobs: &Path,
) -> Result<PathBuf, StartupReconcileError> {
    if kind != DeploymentKind::Installer {
        return Err(StartupReconcileError::LayoutInvalid);
    }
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
    installation: &Installation,
) -> Result<(), StartupReconcileError> {
    if config.deployment.kind != DeploymentKind::Installer {
        return Ok(());
    }
    let store_dir = installer_record_store_dir(config)?;
    reconcile_installer_store(pool, &store_dir, installation).await
}

/// Сверка записи в уже выведенном каталоге установщика. Общий путь для запуска
/// хаба и внутреннего координатора обслуживания.
pub(crate) async fn reconcile_installer_store(
    pool: &PgPool,
    store_dir: &Path,
    installation: &Installation,
) -> Result<(), StartupReconcileError> {
    checked_installer_store_view(pool, store_dir, installation)
        .await
        .map(|_| ())
}

/// Сверить запись и вернуть её проверенное представление под тем же замком и с
/// прежней семантикой ошибок; замок отпускается до возврата, без повторного чтения.
pub(crate) async fn checked_installer_store_view(
    pool: &PgPool,
    store_dir: &Path,
    installation: &Installation,
) -> Result<Option<ExternalOperationView>, StartupReconcileError> {
    let store = ExternalStore::open(store_dir)
        .await
        .map_err(map_store_error)?;
    let locked = store.lock_and_inspect().await.map_err(map_store_error)?;
    // Замок записи удерживается до конца сверки; файловый ввод-вывод уже завершён
    // до начала снимка базы, под блокировками SQL файлы не читаются.
    validate_locked_view(pool, installation, locked.view()).await?;
    Ok(locked.view().cloned())
}

/// Проверить уже прочитанное под замком записи представление с одним согласованным
/// снимком базы и точной тройкой установки. Возвращает этот же снимок для сводки.
pub(crate) async fn validate_locked_view(
    pool: &PgPool,
    installation: &Installation,
    view: Option<&ExternalOperationView>,
) -> Result<StartupSnapshot, StartupReconcileError> {
    let snapshot = load_startup_snapshot(pool).await?;
    if snapshot.installation_id != installation.installation_id {
        return Err(StartupReconcileError::InstallationMismatch);
    }
    if snapshot.restore_generation != installation.restore_generation {
        return Err(StartupReconcileError::RestoreGenerationMismatch);
    }
    if snapshot.owner_id != installation.owner_id {
        return Err(StartupReconcileError::InstallationOwnerMismatch);
    }
    reconcile_view(view, &snapshot)?;
    Ok(snapshot)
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
    let installation: Option<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "select installation_id, restore_generation, owner_id
           from installation where singleton",
    )
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| StartupReconcileError::DbError)?;
    let Some((installation_id, restore_generation, owner_id)) = installation else {
        return Err(StartupReconcileError::DbError);
    };
    let latest_row: Option<FenceRow> = sqlx::query_as(
        "select installation_id, round, operation_id, coordinator_id,
                coordinator_generation, restore_generation, carrier_id, scope_digest,
                state, handoff, terminal_outcome
           from maintenance_fences
          where installation_id=$1
          order by round desc
          limit 1",
    )
    .bind(installation_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| StartupReconcileError::DbError)?;
    let latest_aborted_row: Option<FenceRow> = sqlx::query_as(
        "select installation_id, round, operation_id, coordinator_id,
                coordinator_generation, restore_generation, carrier_id, scope_digest,
                state, handoff, terminal_outcome
           from maintenance_fences
          where installation_id=$1 and state='aborted'
          order by round desc
          limit 1",
    )
    .bind(installation_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| StartupReconcileError::DbError)?;
    let latest_reconciled_row: Option<FenceRow> = sqlx::query_as(
        "select installation_id, round, operation_id, coordinator_id,
                coordinator_generation, restore_generation, carrier_id, scope_digest,
                state, handoff, terminal_outcome
           from maintenance_fences
          where installation_id=$1 and state='reconciled'
          order by round desc
          limit 1",
    )
    .bind(installation_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| StartupReconcileError::DbError)?;
    let foreign_held: bool = sqlx::query_scalar(
        "select exists(
           select 1 from maintenance_fences
            where dispatch_blocked and installation_id<>$1
         )",
    )
    .bind(installation_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|_| StartupReconcileError::DbError)?;
    let local_blocked_rounds: Vec<i64> = sqlx::query_scalar(
        "select round from maintenance_fences
          where installation_id=$1 and dispatch_blocked
          order by round",
    )
    .bind(installation_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|_| StartupReconcileError::DbError)?;
    let latest_members = match &latest_row {
        Some(row) => load_members(tx, installation_id, row.round).await?,
        None => Vec::new(),
    };
    let aborted_members = match &latest_aborted_row {
        Some(row)
            if latest_row
                .as_ref()
                .is_some_and(|latest| latest.round == row.round) =>
        {
            latest_members.clone()
        }
        Some(row) => load_members(tx, installation_id, row.round).await?,
        None => Vec::new(),
    };
    let reconciled_members = match &latest_reconciled_row {
        Some(row)
            if latest_aborted_row
                .as_ref()
                .is_some_and(|aborted| aborted.round == row.round) =>
        {
            aborted_members.clone()
        }
        Some(row)
            if latest_row
                .as_ref()
                .is_some_and(|latest| latest.round == row.round) =>
        {
            latest_members.clone()
        }
        Some(row) => load_members(tx, installation_id, row.round).await?,
        None => Vec::new(),
    };
    let latest = latest_row.map(|row| startup_fence(row, latest_members));
    let latest_aborted = latest_aborted_row.map(|row| startup_fence(row, aborted_members));
    let latest_reconciled = latest_reconciled_row.map(|row| startup_fence(row, reconciled_members));
    let current_members = if let Some(latest) = latest.as_ref() {
        let mut current = maintenance::membership_in_tx(tx, latest.carrier_id)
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
        owner_id,
        latest,
        latest_aborted,
        latest_reconciled,
        local_blocked_rounds,
        foreign_held,
        current_members,
    })
}

fn startup_fence(row: FenceRow, members: Vec<BoundMember>) -> StartupFence {
    StartupFence {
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
        terminal_outcome: row.terminal_outcome,
        members,
    }
}

async fn load_members(
    conn: &mut sqlx::PgConnection,
    installation_id: Uuid,
    round: i64,
) -> Result<Vec<BoundMember>, StartupReconcileError> {
    let rows = maintenance::member_rows_in_tx(conn, installation_id, round)
        .await
        .map_err(|_| StartupReconcileError::DbError)?;
    Ok(rows
        .into_iter()
        .map(|member| BoundMember {
            machine_id: member.machine_id,
            role: member.role,
            admission_generation: member.admission_generation,
        })
        .collect())
}

fn reconcile_view(
    view: Option<&ExternalOperationView>,
    snapshot: &StartupSnapshot,
) -> Result<(), StartupReconcileError> {
    let Some(view) = view else {
        if snapshot.foreign_held {
            return Err(StartupReconcileError::HeldFenceConflict);
        }
        if snapshot.latest.is_none() {
            return Ok(());
        }
        return Err(StartupReconcileError::RecordMissing);
    };
    if view.installation_id != snapshot.installation_id {
        return Err(StartupReconcileError::InstallationMismatch);
    }
    if snapshot.foreign_held {
        return Err(StartupReconcileError::HeldFenceConflict);
    }
    if let Some(binding) = view.binding.as_ref() {
        let phase = view.phase.ok_or(StartupReconcileError::StateMismatch)?;
        let Some(latest) = snapshot.latest.as_ref() else {
            return Err(StartupReconcileError::RecordOrphan);
        };
        if latest.round != binding.round {
            return Err(if latest.round > binding.round {
                StartupReconcileError::RecordSuperseded
            } else {
                StartupReconcileError::RecordOrphan
            });
        }
        if snapshot.local_blocked_rounds.len() != 1
            || snapshot.local_blocked_rounds[0] != binding.round
        {
            return Err(StartupReconcileError::HeldFenceConflict);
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
        validate_history(view, snapshot, false)?;
        return Ok(());
    }
    // Отмена новее возможной прошлой сверки. До снятия запретов нужен
    // прежний состав, а после него достаточно исторической привязки.
    if let Some(latest) = snapshot.latest.as_ref()
        && latest.state == "aborted"
        && !snapshot.local_blocked_rounds.is_empty()
    {
        if snapshot.local_blocked_rounds.as_slice() != [latest.round] {
            return Err(StartupReconcileError::HeldFenceConflict);
        }
        let last = view
            .last_aborted
            .as_ref()
            .ok_or(StartupReconcileError::HistoryMismatch)?;
        validate_fence_binding(latest, last, snapshot, true)?;
        if snapshot.current_members.as_ref() != Some(&last.members) {
            return Err(StartupReconcileError::MembershipMismatch);
        }
    }
    if let Some(last) = view.last_reconciled.as_ref() {
        if last.binding.installation_id != snapshot.installation_id {
            return Err(StartupReconcileError::InstallationMismatch);
        }
        if last.binding.restore_generation != snapshot.restore_generation {
            return Err(StartupReconcileError::RestoreGenerationMismatch);
        }
        let Some(latest) = snapshot.latest.as_ref() else {
            return Err(StartupReconcileError::RecordOrphan);
        };
        let pending = latest.round == last.binding.round
            && latest.state == "held"
            && latest.handoff == "unknown";
        if pending {
            if snapshot.local_blocked_rounds.len() != 1
                || snapshot.local_blocked_rounds[0] != latest.round
            {
                return Err(StartupReconcileError::HeldFenceConflict);
            }
            validate_fence_binding(latest, &last.binding, snapshot, true)?;
            let Some(current) = snapshot.current_members.as_ref() else {
                return Err(StartupReconcileError::MembershipMismatch);
            };
            if current != &last.binding.members {
                return Err(StartupReconcileError::MembershipMismatch);
            }
            validate_history(view, snapshot, true)?;
            return Ok(());
        }
        let Some(reconciled) = snapshot.latest_reconciled.as_ref() else {
            return Err(StartupReconcileError::HistoryMismatch);
        };
        if reconciled.round > last.binding.round {
            return Err(StartupReconcileError::RecordSuperseded);
        }
        if reconciled.round != last.binding.round {
            return Err(StartupReconcileError::HistoryMismatch);
        }
        if reconciled.state != "reconciled"
            || reconciled.handoff != "unknown"
            || reconciled.terminal_outcome.as_deref() != Some(last.outcome.as_str())
        {
            return Err(StartupReconcileError::StateMismatch);
        }
        if latest.round < last.binding.round {
            return Err(StartupReconcileError::RecordSuperseded);
        }
        if latest.round == reconciled.round {
            if !snapshot.local_blocked_rounds.is_empty() {
                return Err(StartupReconcileError::HeldFenceConflict);
            }
            validate_fence_binding(reconciled, &last.binding, snapshot, true)?;
        } else {
            validate_fence_binding(reconciled, &last.binding, snapshot, false)?;
        }
        validate_history(view, snapshot, false)?;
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
    let Some(latest) = snapshot.latest.as_ref() else {
        return Err(StartupReconcileError::RecordOrphan);
    };
    if latest.round != last.round {
        return Err(if latest.round > last.round {
            StartupReconcileError::RecordSuperseded
        } else {
            StartupReconcileError::RoundMismatch
        });
    }
    if !snapshot.local_blocked_rounds.is_empty() && latest.state != "aborted" {
        return Err(StartupReconcileError::HeldFenceConflict);
    }
    if latest.state != "aborted" || latest.handoff != "none" {
        return Err(StartupReconcileError::StateMismatch);
    }
    validate_fence_binding(latest, last, snapshot, false)?;
    validate_history(view, snapshot, false)?;
    Ok(())
}

fn validate_history(
    view: &ExternalOperationView,
    snapshot: &StartupSnapshot,
    pending_reconciled: bool,
) -> Result<(), StartupReconcileError> {
    match (view.last_aborted.as_ref(), snapshot.latest_aborted.as_ref()) {
        (None, None) => {}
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
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(StartupReconcileError::HistoryMismatch);
        }
    }
    match (
        view.last_reconciled.as_ref(),
        snapshot.latest_reconciled.as_ref(),
    ) {
        (None, None) => Ok(()),
        (Some(_), _) if pending_reconciled => Ok(()),
        (Some(binding), Some(fence)) => {
            if binding.binding.installation_id != snapshot.installation_id {
                return Err(StartupReconcileError::InstallationMismatch);
            }
            if fence.round > binding.binding.round {
                return Err(StartupReconcileError::RecordSuperseded);
            }
            if fence.round != binding.binding.round
                || fence.state != "reconciled"
                || fence.terminal_outcome.as_deref() != Some(binding.outcome.as_str())
            {
                return Err(StartupReconcileError::HistoryMismatch);
            }
            validate_fence_binding(fence, &binding.binding, snapshot, false)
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
