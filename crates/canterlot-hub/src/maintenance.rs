//! Устойчивый запрет обслуживания хаба (№11).
//!
//! Запись живёт в PostgreSQL и переживает рестарт процесса хаба. Она закрывает выдачу
//! новых стартов на точном составе несущей и её привязанных раннеров, фиксирует уже
//! выданные попытки и их команды и не даёт объявить тишину или успешную передачу по
//! одной базе. Тишину и барьер `job_quiet_v1` подтверждает отдельный слой воркера;
//! `inspect` — только наблюдаемое свидетельство, а не разрешение снять запрет.
//!
//! Снятие до передачи (`abort_pre_handoff`) — узкая внутренняя операция для своего
//! уже созданного раунда: только до `mark_handoff_unknown`, только при неизменном
//! составе и поколениях и идемпотентно. После неизвестной передачи запрет остаётся
//! закрытым; таймера, автоматического снятия и публичного способа возобновления нет.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{FromRow, PgConnection, PgPool};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::inplace_jobs::{Job, State, emit_changed, load, lock_admission, lock_machine, lock_row};
use crate::installation::Installation;

const MAX_REASON_CHARS: usize = 200;
const WITHDRAWN_START_STATUS: &str = "withdrawn_before_delivery";

type StagingCommandRow = (
    String,
    Uuid,
    i32,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);
type CapturedCommandRow = (Uuid, String, i32, String, Option<DateTime<Utc>>, i32);
type MachinePauseInterval = (Uuid, DateTime<Utc>, Option<DateTime<Utc>>);

/// Владелец раунда запрета: установка, операция, монотонный раунд, координатор и несущая.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaintenanceOwner {
    pub installation_id: Uuid,
    pub operation_id: Uuid,
    pub round: i64,
    pub coordinator_id: Uuid,
    pub coordinator_generation: Uuid,
    pub carrier_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaintenanceMember {
    pub machine_id: Uuid,
    pub role: String,
    pub admission_generation: i64,
}

/// Точная ссылка на захваченный невыданный старт задачи для явного отзыва до передачи.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaintenanceStart {
    pub job_id: Uuid,
    pub attempt: i32,
    pub machine_id: Uuid,
    pub command_id: Uuid,
    pub dispatch_attempt: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaintenanceState {
    Held,
    Aborted,
    Reconciled,
}

/// Подтверждённый терминальный исход сверки после намерения передачи.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalOutcome {
    Updated,
    RolledBack,
}

impl TerminalOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Updated => "updated",
            Self::RolledBack => "rolled_back",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "updated" => Some(Self::Updated),
            "rolled_back" => Some(Self::RolledBack),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandoffState {
    None,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptKind {
    PendingUndeliveredStart,
    ClaimedStart,
    DeliveredStart,
    InFlight,
    Unknown,
}

impl AttemptKind {
    fn parse(value: &str) -> Self {
        match value {
            "pending_undelivered_start" => Self::PendingUndeliveredStart,
            "claimed_start" => Self::ClaimedStart,
            "delivered_start" => Self::DeliveredStart,
            "in_flight" => Self::InFlight,
            _ => Self::Unknown,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::PendingUndeliveredStart => "pending_undelivered_start",
            Self::ClaimedStart => "claimed_start",
            Self::DeliveredStart => "delivered_start",
            Self::InFlight => "in_flight",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaintenanceAttempt {
    pub job_id: Uuid,
    pub attempt: i32,
    pub machine_id: Uuid,
    pub carrier_id: Option<Uuid>,
    pub job_state_snapshot: String,
    pub issue: AttemptKind,
    pub command_id: Option<Uuid>,
    pub command_dispatch_attempt: Option<i32>,
    pub command_kind: Option<String>,
    pub command_delivery_state: Option<String>,
    pub command_claimed_at: Option<DateTime<Utc>>,
    /// Задача этой попытки уже терминальна и строка задачи доступна. Иначе это
    /// неразрешённый барьер (в том числе пропавшая или подменённая строка).
    pub resolved: bool,
    pub current_job_state: Option<String>,
}

/// Наблюдаемое состояние запрета. Здесь намеренно нет полей «готово», «тихо» или
/// «передача успешна»: их нельзя получить из базы без доказательства воркера.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaintenanceView {
    pub owner: MaintenanceOwner,
    pub restore_generation: Uuid,
    pub state: MaintenanceState,
    pub handoff: HandoffState,
    pub reason: String,
    pub abort_reason: Option<String>,
    pub scope_digest: Vec<u8>,
    pub members: Vec<MaintenanceMember>,
    pub scope_changed: bool,
    pub scope_reason: Option<String>,
    pub attempts: Vec<MaintenanceAttempt>,
    pub pending_undelivered_starts: usize,
    pub unresolved_attempts: usize,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub aborted_at: Option<DateTime<Utc>>,
    pub handoff_unknown_at: Option<DateTime<Utc>>,
    pub terminal_outcome: Option<TerminalOutcome>,
    pub reconciled_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug)]
pub(crate) struct MaintenanceBlock {
    pub round: i64,
    pub operation_id: Uuid,
    pub reason: String,
}

#[derive(Debug, thiserror::Error)]
pub enum MaintenanceError {
    #[error("invalid maintenance request")]
    InvalidRequest,
    #[error("maintenance fence belongs to another installation")]
    InstallationMismatch,
    #[error("maintenance coordinator conflicts with the owning operation")]
    CoordinatorConflict,
    #[error("maintenance round is stale or already used")]
    StaleRound,
    #[error("maintenance operation is not owned by this request")]
    NotOwner,
    #[error("maintenance scope does not match the captured membership")]
    ScopeMismatch,
    #[error("maintenance generations changed")]
    GenerationChanged,
    #[error("maintenance membership changed; fence remains held")]
    MembershipChanged,
    #[error("another maintenance hold is already active")]
    ActiveHold,
    #[error("handoff outcome is unknown; fence remains held")]
    HandoffUnknown,
    #[error("maintenance carrier is not a worker machine")]
    CarrierNotCarrier,
    #[error("maintenance carrier was not found")]
    CarrierNotFound,
    #[error("maintenance fence was not found")]
    NotFound,
    #[error("maintenance start is not a provably undelivered pending command")]
    NotWithdrawable,
    #[error("maintenance withdrawal evidence conflicts with this request")]
    WithdrawalConflict,
    #[error("maintenance fence cannot be reconciled from this state")]
    NotReconcilable,
    #[error("maintenance fence was already reconciled with another outcome or binding")]
    ReconcileConflict,
    #[error("maintenance fence was already reconciled")]
    AlreadyReconciled,
    #[error("maintenance known work is not finished; fence remains held")]
    UnresolvedWork,
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

#[derive(Clone, Debug, FromRow)]
pub(crate) struct FenceRow {
    installation_id: Uuid,
    round: i64,
    operation_id: Uuid,
    coordinator_id: Uuid,
    coordinator_generation: Uuid,
    pub(crate) restore_generation: Uuid,
    pub(crate) carrier_id: Uuid,
    pub(crate) scope_digest: Vec<u8>,
    pub(crate) state: String,
    pub(crate) handoff: String,
    reason: String,
    abort_reason: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    aborted_at: Option<DateTime<Utc>>,
    handoff_unknown_at: Option<DateTime<Utc>>,
    terminal_outcome: Option<String>,
    reconciled_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, FromRow)]
struct AttemptRow {
    job_id: Uuid,
    attempt: i32,
    machine_id: Uuid,
    carrier_id: Option<Uuid>,
    job_state_snapshot: String,
    issue_kind: String,
    command_id: Option<Uuid>,
    command_dispatch_attempt: Option<i32>,
    command_kind: Option<String>,
    command_delivery_state: Option<String>,
    command_claimed_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, FromRow)]
struct WithdrawalRow {
    command_id: Uuid,
    installation_id: Uuid,
    round: i64,
    operation_id: Uuid,
    coordinator_id: Uuid,
    coordinator_generation: Uuid,
    job_id: Uuid,
    attempt: i32,
    machine_id: Uuid,
    command_dispatch_attempt: i32,
}

#[derive(Clone, Debug, FromRow)]
struct StartCommandRow {
    id: Uuid,
    machine_id: Uuid,
    conversation_id: Option<Uuid>,
    execution_id: Option<Uuid>,
    execution_generation: Option<i64>,
    target_command_id: Option<Uuid>,
    kind: String,
    payload: Value,
    delivery_state: String,
    dispatch_attempt: i32,
    proven_unsent_through: i32,
    dispatch_claimed_at: Option<DateTime<Utc>>,
    stored_at: Option<DateTime<Utc>>,
    machine_stored_at_ms: Option<i64>,
    completed_at: Option<DateTime<Utc>>,
    last_status: Option<String>,
    last_status_rank: i32,
    result: Option<Value>,
}

pub(crate) fn validate_owner(owner: &MaintenanceOwner) -> Result<(), MaintenanceError> {
    if owner.installation_id.is_nil()
        || owner.operation_id.is_nil()
        || owner.coordinator_id.is_nil()
        || owner.coordinator_generation.is_nil()
        || owner.carrier_id.is_nil()
        || owner.round <= 0
    {
        return Err(MaintenanceError::InvalidRequest);
    }
    Ok(())
}

fn validate_start(start: &MaintenanceStart) -> Result<(), MaintenanceError> {
    if start.job_id.is_nil()
        || start.machine_id.is_nil()
        || start.command_id.is_nil()
        || start.attempt <= 0
        || start.dispatch_attempt < 0
    {
        return Err(MaintenanceError::InvalidRequest);
    }
    Ok(())
}

fn clean_reason(reason: &str, fallback: &str) -> String {
    let cleaned: String = reason
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_REASON_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) async fn lock_maintenance(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    // Отдельный ключ от `canterlot:maintenance` фоновой службы-одиночки: иначе
    // begin/abort/unknown ждали бы её постоянный session-level замок.
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended('canterlot:job-maintenance:fence',0))",
    )
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(crate) async fn installation_in_tx(
    conn: &mut PgConnection,
) -> Result<Option<(Uuid, Uuid)>, sqlx::Error> {
    sqlx::query_as("select installation_id, restore_generation from installation where singleton")
        .fetch_optional(conn)
        .await
}

pub(crate) async fn membership_in_tx(
    conn: &mut PgConnection,
    carrier: Uuid,
) -> Result<Vec<MaintenanceMember>, sqlx::Error> {
    let rows: Vec<(Uuid, String, i64)> = sqlx::query_as(
        "select m.id, 'carrier'::text as role, m.remote_admission_generation
           from machines m
          where m.id = $1 and m.role = 'worker'
         union all
         select m.id, 'runner'::text as role, m.remote_admission_generation
           from machines m
          where m.role = 'runner'
            and (
              (m.parent_machine_id = $1 and (
                case when exists(select 1 from cloud_budget b where b.cloud_machine_id = m.id)
                     then exists(select 1 from cloud_windows w
                                  where w.state in ('identified', 'ready', 'draining'))
                     else exists(select 1 from machine_credentials c
                                  where c.machine_id = m.id and c.revoked_at is null)
                end
                or exists(select 1 from jobs j
                           where j.machine_id = m.id
                             and j.state in ('staging','dispatched','waiting_lease',
                                             'running','collecting','retry_pending'))
              ))
              or exists(select 1 from jobs j
                         where j.carrier_id = $1 and j.machine_id = m.id
                           and j.state in ('staging','dispatched','waiting_lease',
                                           'running','collecting','retry_pending'))
            )
         order by 1, 2",
    )
    .bind(carrier)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(machine_id, role, admission_generation)| MaintenanceMember {
                machine_id,
                role,
                admission_generation,
            },
        )
        .collect())
}

pub(crate) fn scope_digest(members: &[MaintenanceMember]) -> Vec<u8> {
    let mut sorted = members.to_vec();
    sorted.sort_by_key(|member| (member.machine_id, member.role.clone()));
    let mut hasher = Sha256::new();
    hasher.update(b"canterlot-maintenance-scope-v1\n");
    for member in sorted {
        hasher.update(member.role.as_bytes());
        hasher.update([0]);
        hasher.update(member.machine_id.as_bytes());
        hasher.update(member.admission_generation.to_be_bytes());
        hasher.update([0]);
    }
    hasher.finalize().to_vec()
}

async fn scope_changed_reason_in_tx(
    conn: &mut PgConnection,
    fence: &FenceRow,
) -> Result<Option<String>, sqlx::Error> {
    let Some((installation_id, restore_generation)) = installation_in_tx(conn).await? else {
        return Ok(Some("installation_changed".to_owned()));
    };
    if installation_id != fence.installation_id {
        return Ok(Some("installation_changed".to_owned()));
    }
    if restore_generation != fence.restore_generation {
        return Ok(Some("generation_changed".to_owned()));
    }
    let members = membership_in_tx(conn, fence.carrier_id).await?;
    if members.is_empty() || scope_digest(&members) != fence.scope_digest {
        return Ok(Some("membership_changed".to_owned()));
    }
    Ok(None)
}

fn scope_error(reason: &str) -> MaintenanceError {
    match reason {
        "installation_changed" => MaintenanceError::InstallationMismatch,
        "generation_changed" => MaintenanceError::GenerationChanged,
        _ => MaintenanceError::MembershipChanged,
    }
}

pub(crate) async fn fetch_fence_in_tx(
    conn: &mut PgConnection,
    installation_id: Uuid,
    round: i64,
) -> Result<Option<FenceRow>, sqlx::Error> {
    sqlx::query_as(
        "select installation_id, round, operation_id, coordinator_id,
                coordinator_generation, restore_generation, carrier_id, scope_digest,
                state, handoff, reason, abort_reason, created_at, updated_at,
                aborted_at, handoff_unknown_at, terminal_outcome, reconciled_at
           from maintenance_fences
          where installation_id=$1 and round=$2",
    )
    .bind(installation_id)
    .bind(round)
    .fetch_optional(conn)
    .await
}

pub(crate) async fn lock_fence_in_tx(
    conn: &mut PgConnection,
    installation_id: Uuid,
    round: i64,
) -> Result<Option<FenceRow>, sqlx::Error> {
    sqlx::query_as(
        "select installation_id, round, operation_id, coordinator_id,
                coordinator_generation, restore_generation, carrier_id, scope_digest,
                state, handoff, reason, abort_reason, created_at, updated_at,
                aborted_at, handoff_unknown_at, terminal_outcome, reconciled_at
           from maintenance_fences
          where installation_id=$1 and round=$2
          for update",
    )
    .bind(installation_id)
    .bind(round)
    .fetch_optional(conn)
    .await
}

async fn fetch_active_in_tx(
    conn: &mut PgConnection,
    installation_id: Uuid,
) -> Result<Option<FenceRow>, sqlx::Error> {
    sqlx::query_as(
        "select installation_id, round, operation_id, coordinator_id,
                coordinator_generation, restore_generation, carrier_id, scope_digest,
                state, handoff, reason, abort_reason, created_at, updated_at,
                aborted_at, handoff_unknown_at, terminal_outcome, reconciled_at
           from maintenance_fences
          where installation_id=$1 and dispatch_blocked
          order by round desc limit 1",
    )
    .bind(installation_id)
    .fetch_optional(conn)
    .await
}

pub(crate) async fn member_rows_in_tx(
    conn: &mut PgConnection,
    installation_id: Uuid,
    round: i64,
) -> Result<Vec<MaintenanceMember>, sqlx::Error> {
    let rows: Vec<(Uuid, String, i64)> = sqlx::query_as(
        "select machine_id, role, admission_generation
           from maintenance_fence_members
          where installation_id=$1 and round=$2
          order by machine_id, role",
    )
    .bind(installation_id)
    .bind(round)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(machine_id, role, admission_generation)| MaintenanceMember {
                machine_id,
                role,
                admission_generation,
            },
        )
        .collect())
}

fn parse_state(value: &str) -> MaintenanceState {
    match value {
        "aborted" => MaintenanceState::Aborted,
        "reconciled" => MaintenanceState::Reconciled,
        _ => MaintenanceState::Held,
    }
}

fn parse_handoff(value: &str) -> HandoffState {
    if value == "unknown" {
        HandoffState::Unknown
    } else {
        HandoffState::None
    }
}

async fn fetch_withdrawal_for_attempt_in_tx(
    conn: &mut PgConnection,
    installation_id: Uuid,
    round: i64,
    job_id: Uuid,
    attempt: i32,
) -> Result<Option<WithdrawalRow>, sqlx::Error> {
    sqlx::query_as(
        "select command_id, installation_id, round, operation_id, coordinator_id,
                coordinator_generation, job_id, attempt, machine_id,
                command_dispatch_attempt
           from maintenance_fence_withdrawals
          where installation_id=$1 and round=$2 and job_id=$3 and attempt=$4",
    )
    .bind(installation_id)
    .bind(round)
    .bind(job_id)
    .bind(attempt)
    .fetch_optional(conn)
    .await
}

async fn fetch_withdrawal_by_command_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<Option<WithdrawalRow>, sqlx::Error> {
    sqlx::query_as(
        "select command_id, installation_id, round, operation_id, coordinator_id,
                coordinator_generation, job_id, attempt, machine_id,
                command_dispatch_attempt
           from maintenance_fence_withdrawals
          where command_id=$1",
    )
    .bind(command_id)
    .fetch_optional(conn)
    .await
}

async fn fetch_start_command_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<Option<StartCommandRow>, sqlx::Error> {
    sqlx::query_as(
        "select id, machine_id, conversation_id, execution_id, execution_generation,
                target_command_id, kind, payload, delivery_state, dispatch_attempt,
                proven_unsent_through, dispatch_claimed_at, stored_at, machine_stored_at_ms,
                completed_at, last_status, last_status_rank, result
           from commands where id=$1",
    )
    .bind(command_id)
    .fetch_optional(conn)
    .await
}

async fn lock_start_command_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<Option<StartCommandRow>, sqlx::Error> {
    sqlx::query_as(
        "select id, machine_id, conversation_id, execution_id, execution_generation,
                target_command_id, kind, payload, delivery_state, dispatch_attempt,
                proven_unsent_through, dispatch_claimed_at, stored_at, machine_stored_at_ms,
                completed_at, last_status, last_status_rank, result
           from commands where id=$1 for update",
    )
    .bind(command_id)
    .fetch_optional(conn)
    .await
}

pub(crate) fn retired_start_sql() -> &'static str {
    "exists (
       select 1
         from maintenance_fence_withdrawals w
         join maintenance_fences f
           on f.installation_id = w.installation_id and f.round = w.round
         join maintenance_fence_attempts a
           on a.installation_id = w.installation_id and a.round = w.round
          and a.job_id = w.job_id and a.attempt = w.attempt
        where w.command_id = c.id
          and w.operation_id = f.operation_id
          and w.coordinator_id = f.coordinator_id
          and w.coordinator_generation = f.coordinator_generation
          and a.command_id = w.command_id
          and a.machine_id = w.machine_id
          and a.command_dispatch_attempt = w.command_dispatch_attempt
          and a.issue_kind = 'pending_undelivered_start'
          and a.job_state_snapshot = 'dispatched'
          and c.kind = 'start_inplace_job'
          and c.machine_id = w.machine_id
          and c.dispatch_attempt = w.command_dispatch_attempt
          and c.proven_unsent_through = w.command_dispatch_attempt
          and c.delivery_state = 'completed'
          and c.dispatch_claimed_at is null
          and c.stored_at is null
          and c.machine_stored_at_ms is null
          and c.completed_at is not null
          and c.last_status = 'withdrawn_before_delivery'
          and c.last_status_rank = 3
          and c.result->>'status' = 'withdrawn_before_delivery'
          and c.payload->>'job_id' = w.job_id::text
          and jsonb_typeof(c.payload->'attempt') = 'number'
          and c.payload->>'attempt' = w.attempt::text
     )"
}

fn parsed_start_attempt(value: Option<&str>) -> Option<i32> {
    value
        .and_then(|attempt| attempt.parse::<i32>().ok())
        .filter(|attempt| *attempt > 0)
}

fn payload_identity_matches(command: &StartCommandRow, job_id: Uuid, attempt: i32) -> bool {
    command.payload.get("job_id").and_then(Value::as_str) == Some(job_id.to_string().as_str())
        && command.payload.get("attempt").and_then(Value::as_i64) == Some(i64::from(attempt))
}

fn command_matches_job(command: &StartCommandRow, job: &Job) -> bool {
    command.kind == "start_inplace_job"
        && command.conversation_id.is_none()
        && command.execution_id.is_none()
        && command.execution_generation.is_none()
        && command.target_command_id.is_none()
        && job.machine_id == Some(command.machine_id)
        && payload_identity_matches(command, job.id, job.attempt)
        && command.payload.get("workdir").and_then(Value::as_str) == job.workdir.as_deref()
        && command.payload.get("shell").and_then(Value::as_str) == Some(job.shell.as_str())
        && command
            .payload
            .get("timeout_seconds")
            .and_then(Value::as_i64)
            == Some(i64::from(job.timeout_seconds))
        && command.payload.get("lease").and_then(Value::as_str) == Some(job.lease.as_str())
        && command.payload.get("env") == Some(&job.env)
}

fn command_identity_matches(
    command: &StartCommandRow,
    job: &Job,
    start: &MaintenanceStart,
    capture: &AttemptRow,
) -> bool {
    command.id == start.command_id
        && command.machine_id == start.machine_id
        && command.dispatch_attempt == start.dispatch_attempt
        && command.proven_unsent_through == start.dispatch_attempt
        && command_identity_matches_capture(capture, start)
        && job.id == start.job_id
        && job.attempt == start.attempt
        && job.machine_id == Some(start.machine_id)
        && job.carrier_id == capture.carrier_id
        && command_matches_job(command, job)
}

fn command_identity_matches_capture(capture: &AttemptRow, start: &MaintenanceStart) -> bool {
    capture.job_id == start.job_id
        && capture.attempt == start.attempt
        && capture.machine_id == start.machine_id
        && capture.job_state_snapshot == "dispatched"
        && capture.issue_kind == "pending_undelivered_start"
        && capture.command_id == Some(start.command_id)
        && capture.command_dispatch_attempt == Some(start.dispatch_attempt)
        && capture.command_kind.as_deref() == Some("start_inplace_job")
        && capture.command_delivery_state.as_deref() == Some("pending")
        && capture.command_claimed_at.is_none()
}

fn command_is_pristine_unsent(command: &StartCommandRow, start: &MaintenanceStart) -> bool {
    start.dispatch_attempt >= 0
        && command.dispatch_attempt == start.dispatch_attempt
        && command.proven_unsent_through == start.dispatch_attempt
        && command.delivery_state == "pending"
        && command.dispatch_claimed_at.is_none()
        && command.stored_at.is_none()
        && command.machine_stored_at_ms.is_none()
        && command.completed_at.is_none()
        && command.last_status.is_none()
        && command.last_status_rank == 0
        && command.result.is_none()
}

fn command_is_withdrawn_proof(command: &StartCommandRow, start: &MaintenanceStart) -> bool {
    command.dispatch_attempt == start.dispatch_attempt
        && command.proven_unsent_through == start.dispatch_attempt
        && command.delivery_state == "completed"
        && command.dispatch_claimed_at.is_none()
        && command.stored_at.is_none()
        && command.machine_stored_at_ms.is_none()
        && command.completed_at.is_some()
        && command.last_status.as_deref() == Some(WITHDRAWN_START_STATUS)
        && command.last_status_rank == 3
        && command
            .result
            .as_ref()
            .and_then(|value| value.get("status"))
            .and_then(Value::as_str)
            == Some(WITHDRAWN_START_STATUS)
}

fn job_has_no_worker_evidence(job: &Job) -> bool {
    job.cancel_requested_at.is_none()
        && job.cancel_reason.is_none()
        && job.started_at.is_none()
        && job.pid.is_none()
        && job.proc_start_time.is_none()
        && job.finished_at.is_none()
        && job.end_reason.is_none()
        && job.exit_code.is_none()
        && job.duration_ms.is_none()
        && job.output_bytes == 0
        && !job.truncated
        && job.tail.is_none()
        && job.live_tail.is_empty()
        && job.live_offset == 0
        && job.log_media_id.is_none()
        && job.log_size.is_none()
        && job.log_expired_at.is_none()
        && job.late_report.is_none()
        && job.finish_report.is_none()
        && job.finish_reported_at.is_none()
        && job.outcome_state.is_none()
        && job.outcome_reason.is_none()
        && job.collecting_at.is_none()
        && job.outputs_dir.is_none()
        && job.outputs_note.is_none()
        && job.outputs_files.is_none()
        && job.cleanup_attempts == 0
        && job.cleanup_sent_at.is_none()
        && job.cleaned_at.is_none()
        && job.result_input_id.is_none()
        && job.result_handled_at.is_none()
        && job.result_closed_at.is_none()
        && job.result_close_reason.is_none()
}

fn withdrawal_matches(
    fence: &FenceRow,
    start: &MaintenanceStart,
    withdrawal: &WithdrawalRow,
) -> bool {
    withdrawal.installation_id == fence.installation_id
        && withdrawal.round == fence.round
        && withdrawal.operation_id == fence.operation_id
        && withdrawal.coordinator_id == fence.coordinator_id
        && withdrawal.coordinator_generation == fence.coordinator_generation
        && withdrawal.job_id == start.job_id
        && withdrawal.attempt == start.attempt
        && withdrawal.machine_id == start.machine_id
        && withdrawal.command_id == start.command_id
        && withdrawal.command_dispatch_attempt == start.dispatch_attempt
}

async fn active_start_rows_in_tx(
    conn: &mut PgConnection,
    job_id: Uuid,
) -> Result<Vec<(Uuid, Uuid, Option<String>)>, sqlx::Error> {
    let retired = retired_start_sql();
    let sql = format!(
        "select c.id, c.machine_id, c.payload->>'attempt'
           from commands c
          where c.kind='start_inplace_job'
            and c.payload->>'job_id'=$1
            and not {retired}
          order by c.id"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(job_id.to_string())
        .fetch_all(conn)
        .await
}

async fn unique_live_start_matches_in_tx(
    conn: &mut PgConnection,
    job: &Job,
    command_id: Uuid,
    machine_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let mut matched = 0usize;
    for (id, machine, attempt) in active_start_rows_in_tx(conn, job.id).await? {
        let Some(attempt) = parsed_start_attempt(attempt.as_deref()) else {
            return Ok(false);
        };
        if attempt > job.attempt {
            return Ok(false);
        }
        if attempt == job.attempt {
            if id != command_id || machine != machine_id {
                return Ok(false);
            }
            matched += 1;
        }
    }
    Ok(matched == 1)
}

async fn active_starts_only_older_in_tx(
    conn: &mut PgConnection,
    job_id: Uuid,
    attempt: i32,
) -> Result<bool, sqlx::Error> {
    for (_, _, row_attempt) in active_start_rows_in_tx(conn, job_id).await? {
        let Some(row_attempt) = parsed_start_attempt(row_attempt.as_deref()) else {
            return Ok(false);
        };
        if row_attempt >= attempt {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn has_cancel_command_in_tx(
    conn: &mut PgConnection,
    job_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from commands
                        where kind='cancel_inplace_job'
                          and payload->>'job_id'=$1)",
    )
    .bind(job_id.to_string())
    .fetch_one(conn)
    .await
}

async fn parked_start_proof_in_tx(
    conn: &mut PgConnection,
    fence: &FenceRow,
    row: &AttemptRow,
    job: &Job,
) -> Result<bool, sqlx::Error> {
    if row.issue_kind != "pending_undelivered_start"
        || row.job_state_snapshot != "dispatched"
        || job.state != "queued"
        || !job_has_no_worker_evidence(job)
    {
        return Ok(false);
    }
    let Some(command_id) = row.command_id else {
        return Ok(false);
    };
    let Some(dispatch_attempt) = row.command_dispatch_attempt else {
        return Ok(false);
    };
    let by_key = fetch_withdrawal_for_attempt_in_tx(
        conn,
        fence.installation_id,
        fence.round,
        row.job_id,
        row.attempt,
    )
    .await?;
    let by_command = fetch_withdrawal_by_command_in_tx(conn, command_id).await?;
    if let (Some(a), Some(b)) = (&by_key, &by_command)
        && (a.command_id != b.command_id
            || a.installation_id != b.installation_id
            || a.round != b.round
            || a.job_id != b.job_id
            || a.attempt != b.attempt)
    {
        return Ok(false);
    }
    let Some(withdrawal) = by_key.or(by_command) else {
        return Ok(false);
    };
    let start = MaintenanceStart {
        job_id: row.job_id,
        attempt: row.attempt,
        machine_id: row.machine_id,
        command_id,
        dispatch_attempt,
    };
    if !withdrawal_matches(fence, &start, &withdrawal) {
        return Ok(false);
    }
    let Some(command) = fetch_start_command_in_tx(conn, command_id).await? else {
        return Ok(false);
    };
    Ok(command_identity_matches(&command, job, &start, row)
        && command_is_withdrawn_proof(&command, &start)
        && !has_cancel_command_in_tx(conn, row.job_id).await?
        && active_starts_only_older_in_tx(conn, row.job_id, row.attempt).await?)
}

pub(crate) async fn current_live_start_command_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    machine_id: Uuid,
    job: &Job,
) -> Result<bool, sqlx::Error> {
    if job.machine_id != Some(machine_id) {
        return Ok(false);
    }
    let Some(command) = lock_start_command_in_tx(conn, command_id).await? else {
        return Ok(false);
    };
    if command.machine_id != machine_id
        || command.dispatch_attempt < 0
        || command.proven_unsent_through != command.dispatch_attempt
        || !command_matches_job(&command, job)
        || !matches!(
            command.delivery_state.as_str(),
            "pending" | "stored_on_machine"
        )
        || command.completed_at.is_some()
        || command.last_status.is_some()
        || command.last_status_rank != 0
        || command.result.is_some()
    {
        return Ok(false);
    }
    unique_live_start_matches_in_tx(conn, job, command_id, machine_id).await
}

async fn staging_resolved(conn: &mut PgConnection, row: &AttemptRow) -> Result<bool, sqlx::Error> {
    let Some(command_id) = row.command_id else {
        return Ok(false);
    };
    let Some(carrier) = row.carrier_id else {
        return Ok(false);
    };
    let live: Option<StagingCommandRow> = sqlx::query_as(
        "select kind, machine_id, dispatch_attempt, delivery_state,
                payload->>'job_id', payload->>'attempt', payload->>'target_machine_id'
           from commands where id=$1",
    )
    .bind(command_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((kind, machine_id, dispatch_attempt, delivery_state, job_id, attempt, target)) = live
    else {
        return Ok(false);
    };
    if kind != "stage_source"
        || machine_id != carrier
        || Some(dispatch_attempt) != row.command_dispatch_attempt
        || delivery_state != "completed"
        || job_id.as_deref() != Some(row.job_id.to_string().as_str())
        || attempt.as_deref() != Some(row.attempt.to_string().as_str())
        || target.as_deref() != Some(row.machine_id.to_string().as_str())
    {
        return Ok(false);
    }
    let retired = retired_start_sql();
    let sql = format!(
        "select exists(select 1 from commands c
                        where c.kind='start_inplace_job'
                          and c.payload->>'job_id'=$1
                          and jsonb_typeof(c.payload->'attempt') = 'number'
                          and c.payload->>'attempt'=$2
                          and not {retired})"
    );
    let started: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(row.job_id.to_string())
        .bind(row.attempt.to_string())
        .fetch_one(&mut *conn)
        .await?;
    Ok(!started)
}

pub(crate) async fn build_view(
    conn: &mut PgConnection,
    fence: &FenceRow,
) -> Result<MaintenanceView, sqlx::Error> {
    let members = member_rows_in_tx(conn, fence.installation_id, fence.round).await?;
    let scope_reason = scope_changed_reason_in_tx(conn, fence).await?;
    let rows: Vec<AttemptRow> = sqlx::query_as(
        "select job_id, attempt, machine_id, carrier_id, job_state_snapshot,
                issue_kind, command_id, command_dispatch_attempt, command_kind,
                command_delivery_state, command_claimed_at
           from maintenance_fence_attempts
          where installation_id=$1 and round=$2
          order by job_id, attempt",
    )
    .bind(fence.installation_id)
    .bind(fence.round)
    .fetch_all(&mut *conn)
    .await?;
    let mut attempts = Vec::with_capacity(rows.len());
    for row in rows {
        let current = load(&mut *conn, row.job_id).await?;
        let current_job_state = current.as_ref().map(|job| job.state.clone());
        let current_same_attempt = current
            .as_ref()
            .is_some_and(|job| job.attempt == row.attempt);
        let safe_terminal = current.as_ref().is_some_and(|job| {
            job.attempt == row.attempt
                && State::parse(&job.state)
                    .is_some_and(|state| state.is_terminal() && state != State::Lost)
        });
        let staged_parked = current_same_attempt
            && current.as_ref().is_some_and(|job| {
                job.state == "queued"
                    || State::parse(&job.state)
                        .is_some_and(|state| state.is_terminal() && state != State::Lost)
            });
        let issue = AttemptKind::parse(&row.issue_kind);
        let resolved = if row.job_state_snapshot == "staging" {
            if staged_parked {
                staging_resolved(&mut *conn, &row).await?
            } else {
                false
            }
        } else if issue == AttemptKind::Unknown {
            // Пропавшая или неоднозначная команда не закрывается одним лишь
            // терминальным состоянием строки задачи.
            false
        } else if issue == AttemptKind::PendingUndeliveredStart
            && row.job_state_snapshot == "dispatched"
            && current_same_attempt
            && current.as_ref().is_some_and(|job| job.state == "queued")
        {
            match &current {
                Some(job) => parked_start_proof_in_tx(&mut *conn, fence, &row, job).await?,
                None => false,
            }
        } else {
            safe_terminal
        };
        attempts.push(MaintenanceAttempt {
            job_id: row.job_id,
            attempt: row.attempt,
            machine_id: row.machine_id,
            carrier_id: row.carrier_id,
            job_state_snapshot: row.job_state_snapshot,
            issue,
            command_id: row.command_id,
            command_dispatch_attempt: row.command_dispatch_attempt,
            command_kind: row.command_kind,
            command_delivery_state: row.command_delivery_state,
            command_claimed_at: row.command_claimed_at,
            resolved,
            current_job_state,
        });
    }
    let pending_undelivered_starts = attempts
        .iter()
        .filter(|attempt| {
            !attempt.resolved && attempt.issue == AttemptKind::PendingUndeliveredStart
        })
        .count();
    let unresolved_attempts = attempts.iter().filter(|attempt| !attempt.resolved).count();
    Ok(MaintenanceView {
        owner: MaintenanceOwner {
            installation_id: fence.installation_id,
            operation_id: fence.operation_id,
            round: fence.round,
            coordinator_id: fence.coordinator_id,
            coordinator_generation: fence.coordinator_generation,
            carrier_id: fence.carrier_id,
        },
        restore_generation: fence.restore_generation,
        state: parse_state(&fence.state),
        handoff: parse_handoff(&fence.handoff),
        reason: fence.reason.clone(),
        abort_reason: fence.abort_reason.clone(),
        scope_digest: fence.scope_digest.clone(),
        members,
        scope_changed: scope_reason.is_some(),
        scope_reason,
        attempts,
        pending_undelivered_starts,
        unresolved_attempts,
        created_at: fence.created_at,
        updated_at: fence.updated_at,
        aborted_at: fence.aborted_at,
        handoff_unknown_at: fence.handoff_unknown_at,
        terminal_outcome: fence
            .terminal_outcome
            .as_deref()
            .and_then(TerminalOutcome::parse),
        reconciled_at: fence.reconciled_at,
    })
}

/// Начать новый раунд или идемпотентно повторить точный уже удерживаемый раунд.
pub async fn begin(
    pool: &PgPool,
    owner: &MaintenanceOwner,
    reason: &str,
) -> Result<MaintenanceView, MaintenanceError> {
    begin_inner(pool, owner, reason, None, None).await
}

/// Строгое создание нового раунда для координатора установщика: только после
/// проверки точной тройки установки под замком обслуживания и после ожиданий,
/// без повтора уже удерживаемого раунда и без переписывания истории.
pub(crate) async fn begin_strict(
    pool: &PgPool,
    owner: &MaintenanceOwner,
    reason: &str,
    installation: Installation,
    expected_max_round: i64,
) -> Result<MaintenanceView, MaintenanceError> {
    begin_inner(
        pool,
        owner,
        reason,
        Some(installation),
        Some(expected_max_round),
    )
    .await
}

async fn begin_inner(
    pool: &PgPool,
    owner: &MaintenanceOwner,
    reason: &str,
    strict_installation: Option<Installation>,
    expected_max_round: Option<i64>,
) -> Result<MaintenanceView, MaintenanceError> {
    validate_owner(owner)?;
    let owner = owner.clone();
    let reason = clean_reason(reason, "maintenance");
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            lock_maintenance(conn).await?;
            let row: Option<(Uuid, Uuid, Uuid)> = sqlx::query_as(
                "select installation_id, restore_generation, owner_id
                   from installation where singleton",
            )
            .fetch_optional(&mut *conn)
            .await?;
            let Some((installation_id, restore_generation, owner_id)) = row else {
                return Err(MaintenanceError::InstallationMismatch);
            };
            if let Some(expected) = strict_installation
                && (expected.installation_id != installation_id
                    || expected.restore_generation != restore_generation
                    || expected.owner_id != owner_id)
            {
                return Err(MaintenanceError::InstallationMismatch);
            }
            if owner.installation_id != installation_id {
                return Err(MaintenanceError::InstallationMismatch);
            }
            if let Some(active) = fetch_active_in_tx(conn, installation_id).await? {
                if strict_installation.is_some() || active.state != "held" {
                    return Err(if owner.round < active.round {
                        MaintenanceError::StaleRound
                    } else {
                        MaintenanceError::ActiveHold
                    });
                }
                if owner.round != active.round {
                    return Err(if owner.round < active.round {
                        MaintenanceError::StaleRound
                    } else {
                        MaintenanceError::ActiveHold
                    });
                }
                if active.operation_id != owner.operation_id {
                    return Err(MaintenanceError::StaleRound);
                }
                if active.coordinator_id != owner.coordinator_id
                    || active.coordinator_generation != owner.coordinator_generation
                {
                    return Err(MaintenanceError::CoordinatorConflict);
                }
                if active.restore_generation != restore_generation {
                    return Err(MaintenanceError::GenerationChanged);
                }
                if active.carrier_id != owner.carrier_id {
                    return Err(MaintenanceError::ScopeMismatch);
                }
                if let Some(reason) = scope_changed_reason_in_tx(conn, &active).await? {
                    return Err(scope_error(&reason));
                }
                return Ok(build_view(conn, &active).await?);
            }
            let max_round: i64 = sqlx::query_scalar(
                "select coalesce(max(round), 0) from maintenance_fences where installation_id=$1",
            )
            .bind(installation_id)
            .fetch_one(&mut *conn)
            .await?;
            if let Some(expected) = expected_max_round
                && max_round != expected
            {
                return Err(MaintenanceError::StaleRound);
            }
            if strict_installation.is_some() && max_round > 0 {
                let latest_valid: bool = sqlx::query_scalar(
                    "select exists(
                       select 1 from maintenance_fences
                        where installation_id=$1 and round=$2
                          and state in ('aborted', 'reconciled'))",
                )
                .bind(installation_id)
                .bind(max_round)
                .fetch_one(&mut *conn)
                .await?;
                if !latest_valid {
                    return Err(MaintenanceError::StaleRound);
                }
            }
            if owner.round <= max_round {
                if strict_installation.is_some() {
                    return Err(MaintenanceError::StaleRound);
                }
                if let Some(existing) =
                    fetch_fence_in_tx(conn, installation_id, owner.round).await?
                {
                    if existing.operation_id != owner.operation_id {
                        return Err(MaintenanceError::StaleRound);
                    }
                    if existing.coordinator_id != owner.coordinator_id
                        || existing.coordinator_generation != owner.coordinator_generation
                    {
                        return Err(MaintenanceError::CoordinatorConflict);
                    }
                    if existing.restore_generation != restore_generation {
                        return Err(MaintenanceError::GenerationChanged);
                    }
                    if existing.carrier_id != owner.carrier_id {
                        return Err(MaintenanceError::ScopeMismatch);
                    }
                }
                return Err(MaintenanceError::StaleRound);
            }
            let carrier_role: Option<String> =
                sqlx::query_scalar("select role from machines where id=$1")
                    .bind(owner.carrier_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            match carrier_role.as_deref() {
                Some("worker") => {}
                Some(_) => return Err(MaintenanceError::CarrierNotCarrier),
                None => return Err(MaintenanceError::CarrierNotFound),
            }
            // Машинные замки берутся один раз по возрастанию ID. Если состав изменился,
            // пока ждали замки, транзакция закрывается отказом и не добирает новый
            // (возможно, меньший) ID после уже взятого большего.
            let mut members = membership_in_tx(conn, owner.carrier_id).await?;
            members.sort_by_key(|member| (member.machine_id, member.role.clone()));
            for member in &members {
                lock_machine(conn, member.machine_id).await?;
            }
            let mut rechecked = membership_in_tx(conn, owner.carrier_id).await?;
            rechecked.sort_by_key(|member| (member.machine_id, member.role.clone()));
            if scope_digest(&members) != scope_digest(&rechecked) {
                return Err(MaintenanceError::MembershipChanged);
            }
            members = rechecked;
            if let Some(expected) = strict_installation {
                let current: Option<(Uuid, Uuid, Uuid)> = sqlx::query_as(
                    "select installation_id, restore_generation, owner_id
                       from installation where singleton for share",
                )
                .fetch_optional(&mut *conn)
                .await?;
                match current {
                    Some((inst, restore, own))
                        if inst == expected.installation_id
                            && restore == expected.restore_generation
                            && own == expected.owner_id => {}
                    _ => return Err(MaintenanceError::InstallationMismatch),
                }
            }
            let digest = scope_digest(&members);
            sqlx::query(
                "insert into maintenance_fences
                   (installation_id, round, operation_id, coordinator_id,
                    coordinator_generation, restore_generation, carrier_id, scope_digest,
                    state, handoff, reason, managed)
                 values ($1,$2,$3,$4,$5,$6,$7,$8,'held','none',$9,$10)",
            )
            .bind(installation_id)
            .bind(owner.round)
            .bind(owner.operation_id)
            .bind(owner.coordinator_id)
            .bind(owner.coordinator_generation)
            .bind(restore_generation)
            .bind(owner.carrier_id)
            .bind(&digest)
            .bind(&reason)
            .bind(strict_installation.is_some())
            .execute(&mut *conn)
            .await?;
            for member in &members {
                sqlx::query(
                    "insert into maintenance_fence_members
                       (installation_id, round, machine_id, role, admission_generation)
                     values ($1,$2,$3,$4,$5)",
                )
                .bind(installation_id)
                .bind(owner.round)
                .bind(member.machine_id)
                .bind(&member.role)
                .bind(member.admission_generation)
                .execute(&mut *conn)
                .await?;
            }
            let machine_ids: Vec<Uuid> = members.iter().map(|member| member.machine_id).collect();
            capture_attempts(conn, installation_id, owner.round, &machine_ids).await?;
            let fence = fetch_fence_in_tx(conn, installation_id, owner.round)
                .await?
                .ok_or(MaintenanceError::NotFound)?;
            Ok(build_view(conn, &fence).await?)
        })
    })
    .await
}

async fn capture_attempts(
    conn: &mut PgConnection,
    installation_id: Uuid,
    round: i64,
    machine_ids: &[Uuid],
) -> Result<(), sqlx::Error> {
    let jobs: Vec<(Uuid, i32, String, Uuid, Option<Uuid>)> = sqlx::query_as(
        "select id, attempt, state, machine_id, carrier_id
           from jobs
          where machine_id = any($1)
            and state in ('staging','dispatched','waiting_lease','running',
                          'collecting','retry_pending')
          order by id, attempt",
    )
    .bind(machine_ids)
    .fetch_all(&mut *conn)
    .await?;
    for (job_id, attempt, job_state, machine_id, carrier_id) in jobs {
        let mut commands: Vec<CapturedCommandRow> = if job_state == "staging" {
            match carrier_id {
                Some(carrier) => {
                    sqlx::query_as(
                        "select id, kind, dispatch_attempt, delivery_state, dispatch_claimed_at, proven_unsent_through
                               from commands
                              where machine_id=$1 and kind='stage_source'
                                and payload->>'job_id'=$2
                                and payload->>'attempt'=$3
                                and payload->>'target_machine_id'=$4
                              order by created_at desc, id desc for share",
                    )
                    .bind(carrier)
                    .bind(job_id.to_string())
                    .bind(attempt.to_string())
                    .bind(machine_id.to_string())
                    .fetch_all(&mut *conn)
                    .await?
                }
                None => Vec::new(),
            }
        } else {
            let retired = retired_start_sql();
            let sql = format!(
                "select c.id, c.kind, c.dispatch_attempt, c.delivery_state, c.dispatch_claimed_at, c.proven_unsent_through
                       from commands c
                      where c.machine_id=$1 and c.kind='start_inplace_job'
                        and c.payload->>'job_id'=$2
                        and jsonb_typeof(c.payload->'attempt')='number'
                        and c.payload->>'attempt'=$3
                        and not {retired}
                      order by c.created_at desc, c.id desc for share"
            );
            sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(machine_id)
                .bind(job_id.to_string())
                .bind(attempt.to_string())
                .fetch_all(&mut *conn)
                .await?
        };
        // Пропавшая или неоднозначная команда — не доказательство; оставляем блокером.
        let command = if commands.len() == 1 {
            commands.pop()
        } else {
            None
        };
        let issue = classify_issue(&job_state, command.as_ref());
        sqlx::query(
            "insert into maintenance_fence_attempts
               (installation_id, round, job_id, attempt, machine_id, carrier_id,
                job_state_snapshot, issue_kind, command_id, command_dispatch_attempt,
                command_kind, command_delivery_state, command_claimed_at)
             values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)",
        )
        .bind(installation_id)
        .bind(round)
        .bind(job_id)
        .bind(attempt)
        .bind(machine_id)
        .bind(carrier_id)
        .bind(&job_state)
        .bind(issue.as_str())
        .bind(command.as_ref().map(|c| c.0))
        .bind(command.as_ref().map(|c| c.2))
        .bind(command.as_ref().map(|c| c.1.clone()))
        .bind(command.as_ref().map(|c| c.3.clone()))
        .bind(command.as_ref().and_then(|c| c.4))
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

fn classify_issue(job_state: &str, command: Option<&CapturedCommandRow>) -> AttemptKind {
    match job_state {
        "staging" => {
            if command.is_some() {
                AttemptKind::InFlight
            } else {
                AttemptKind::Unknown
            }
        }
        "dispatched" => match command {
            Some((_, _, attempt, state, None, unsent))
                if state == "pending" && attempt == unsent =>
            {
                AttemptKind::PendingUndeliveredStart
            }
            Some((_, _, _, state, _, _)) if state == "pending" => AttemptKind::ClaimedStart,
            Some((_, _, _, state, _, _))
                if matches!(state.as_str(), "stored_on_machine" | "completed") =>
            {
                AttemptKind::DeliveredStart
            }
            _ => AttemptKind::Unknown,
        },
        "waiting_lease" | "running" | "collecting" => {
            if command.is_some() {
                AttemptKind::InFlight
            } else {
                AttemptKind::Unknown
            }
        }
        _ => AttemptKind::Unknown,
    }
}

/// Наблюдение запрета в переданном соединении: все запросы идут в одной
/// транзакции или одном снимке вызывающего.
pub(crate) async fn inspect_in_tx(
    conn: &mut PgConnection,
) -> Result<Option<MaintenanceView>, sqlx::Error> {
    let Some((installation_id, _)) = installation_in_tx(conn).await? else {
        return Ok(None);
    };
    let fence: Option<FenceRow> = sqlx::query_as(
        "select installation_id, round, operation_id, coordinator_id,
                coordinator_generation, restore_generation, carrier_id, scope_digest,
                state, handoff, reason, abort_reason, created_at, updated_at,
                aborted_at, handoff_unknown_at, terminal_outcome, reconciled_at
           from maintenance_fences
          where installation_id=$1
          order by round desc limit 1",
    )
    .bind(installation_id)
    .fetch_optional(&mut *conn)
    .await?;
    match fence {
        Some(fence) => Ok(Some(build_view(conn, &fence).await?)),
        None => Ok(None),
    }
}

/// Наблюдаемое последнее состояние запрета установки. Это не доказательство тишины и
/// не разрешение объявить передачу завершённой.
pub async fn inspect(pool: &PgPool) -> Result<Option<MaintenanceView>, MaintenanceError> {
    let mut conn = pool.acquire().await?;
    Ok(inspect_in_tx(&mut conn).await?)
}

pub(crate) async fn inspect_round_in_tx(
    conn: &mut PgConnection,
    installation_id: Uuid,
    round: i64,
) -> Result<Option<MaintenanceView>, sqlx::Error> {
    let Some(fence) = fetch_fence_in_tx(conn, installation_id, round).await? else {
        return Ok(None);
    };
    Ok(Some(build_view(conn, &fence).await?))
}

/// Перевести удерживаемый запрет после намерения передачи в точный терминальный
/// исход. Нижний уровень не проверяет внешние доказательства исхода и доказательства
/// тишины: это делает координатор до вызова; здесь сверяются точная привязка,
/// состав, область и отсутствие незавершённой работы под общей очередью замков.
pub async fn reconcile_terminal(
    pool: &PgPool,
    owner: &MaintenanceOwner,
    expected_members: &[MaintenanceMember],
    expected_scope_digest: &[u8],
    outcome: TerminalOutcome,
) -> Result<MaintenanceView, MaintenanceError> {
    validate_owner(owner)?;
    let owner = owner.clone();
    let expected_scope_digest = expected_scope_digest.to_vec();
    let mut expected = expected_members.to_vec();
    expected.sort_by_key(|member| (member.machine_id, member.role.clone()));
    if expected.is_empty()
        || !expected
            .iter()
            .any(|member| member.role == "carrier" && member.machine_id == owner.carrier_id)
        || scope_digest(&expected).as_slice() != expected_scope_digest.as_slice()
    {
        return Err(MaintenanceError::ScopeMismatch);
    }
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            lock_maintenance(conn).await?;
            let Some((installation_id, _)) = installation_in_tx(conn).await? else {
                return Err(MaintenanceError::InstallationMismatch);
            };
            if owner.installation_id != installation_id {
                return Err(MaintenanceError::InstallationMismatch);
            }
            let Some(pre_fence) = fetch_fence_in_tx(conn, installation_id, owner.round).await?
            else {
                return Err(MaintenanceError::NotFound);
            };
            verify_owner(&pre_fence, &owner)?;
            let mut stored = member_rows_in_tx(conn, installation_id, owner.round).await?;
            stored.sort_by_key(|member| (member.machine_id, member.role.clone()));
            if stored != expected
                || pre_fence.scope_digest.as_slice() != expected_scope_digest.as_slice()
                || pre_fence.restore_generation.is_nil()
            {
                return Err(MaintenanceError::ScopeMismatch);
            }
            if pre_fence.state == "reconciled" {
                return if pre_fence.terminal_outcome.as_deref() == Some(outcome.as_str()) {
                    Ok(build_view(conn, &pre_fence).await?)
                } else {
                    Err(MaintenanceError::ReconcileConflict)
                };
            }
            if pre_fence.state != "held" {
                return Err(MaintenanceError::NotReconcilable);
            }
            if pre_fence.handoff != "unknown" {
                return Err(MaintenanceError::NotReconcilable);
            }
            let mut machine_ids: Vec<Uuid> =
                stored.iter().map(|member| member.machine_id).collect();
            machine_ids.push(pre_fence.carrier_id);
            machine_ids.sort_unstable();
            machine_ids.dedup();
            for machine_id in &machine_ids {
                lock_machine(conn, *machine_id).await?;
            }
            for machine_id in &machine_ids {
                let locked: Option<Uuid> = if *machine_id == pre_fence.carrier_id {
                    sqlx::query_scalar("select id from machines where id=$1 for update")
                        .bind(*machine_id)
                        .fetch_optional(&mut *conn)
                        .await?
                } else {
                    sqlx::query_scalar("select id from machines where id=$1 for share")
                        .bind(*machine_id)
                        .fetch_optional(&mut *conn)
                        .await?
                };
                if locked.is_none() {
                    return Err(MaintenanceError::MembershipChanged);
                }
            }
            let Some((locked_installation, locked_restore)): Option<(Uuid, Uuid)> = sqlx::query_as(
                "select installation_id, restore_generation from installation
                      where singleton for share",
            )
            .fetch_optional(&mut *conn)
            .await?
            else {
                return Err(MaintenanceError::InstallationMismatch);
            };
            if locked_installation != installation_id
                || locked_installation != owner.installation_id
            {
                return Err(MaintenanceError::InstallationMismatch);
            }
            let Some(fence) = lock_fence_in_tx(conn, installation_id, owner.round).await? else {
                return Err(MaintenanceError::NotFound);
            };
            verify_owner(&fence, &owner)?;
            if fence.restore_generation != locked_restore {
                return Err(MaintenanceError::GenerationChanged);
            }
            if fence.state == "reconciled" {
                return if fence.terminal_outcome.as_deref() == Some(outcome.as_str())
                    && fence.scope_digest.as_slice() == expected_scope_digest.as_slice()
                {
                    Ok(build_view(conn, &fence).await?)
                } else {
                    Err(MaintenanceError::ReconcileConflict)
                };
            }
            if fence.state != "held" || fence.handoff != "unknown" {
                return Err(MaintenanceError::NotReconcilable);
            }
            let mut current = membership_in_tx(conn, fence.carrier_id).await?;
            current.sort_by_key(|member| (member.machine_id, member.role.clone()));
            if current != stored
                || fence.scope_digest.as_slice() != scope_digest(&current).as_slice()
                || fence.scope_digest.as_slice() != expected_scope_digest.as_slice()
            {
                return Err(MaintenanceError::MembershipChanged);
            }
            let view = build_view(conn, &fence).await?;
            if view.unresolved_attempts > 0 || view.pending_undelivered_starts > 0 {
                return Err(MaintenanceError::UnresolvedWork);
            }
            let changed = sqlx::query(
                "update maintenance_fences
                    set state='reconciled', terminal_outcome=$3,
                        reconciled_at=clock_timestamp(), updated_at=clock_timestamp()
                  where installation_id=$1 and round=$2
                    and operation_id=$4 and coordinator_id=$5
                    and coordinator_generation=$6 and carrier_id=$7
                    and restore_generation=$8 and scope_digest=$9
                    and state='held' and handoff='unknown'",
            )
            .bind(installation_id)
            .bind(owner.round)
            .bind(outcome.as_str())
            .bind(owner.operation_id)
            .bind(owner.coordinator_id)
            .bind(owner.coordinator_generation)
            .bind(owner.carrier_id)
            .bind(fence.restore_generation)
            .bind(&fence.scope_digest)
            .execute(&mut *conn)
            .await?;
            if changed.rows_affected() != 1 {
                return Err(MaintenanceError::ReconcileConflict);
            }
            for member in &stored {
                sqlx::query("select pg_notify('canterlot_outbox', $1)")
                    .bind(member.machine_id.to_string())
                    .execute(&mut *conn)
                    .await?;
            }
            sqlx::query("select pg_notify('canterlot_place', $1)")
                .bind(fence.carrier_id.to_string())
                .execute(&mut *conn)
                .await?;
            let updated = fetch_fence_in_tx(conn, installation_id, owner.round)
                .await?
                .ok_or(MaintenanceError::NotFound)?;
            Ok(build_view(conn, &updated).await?)
        })
    })
    .await
}

/// Пометить передачу как неопределённую. Запрет при этом остаётся закрытым навсегда до
/// отдельной сверки; отменить его после этого нельзя.
pub async fn mark_handoff_unknown(
    pool: &PgPool,
    owner: &MaintenanceOwner,
) -> Result<MaintenanceView, MaintenanceError> {
    validate_owner(owner)?;
    let owner = owner.clone();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            lock_maintenance(conn).await?;
            let Some((installation_id, restore_generation)) = installation_in_tx(conn).await?
            else {
                return Err(MaintenanceError::InstallationMismatch);
            };
            if owner.installation_id != installation_id {
                return Err(MaintenanceError::InstallationMismatch);
            }
            let Some(fence) = fetch_fence_in_tx(conn, installation_id, owner.round).await? else {
                return Err(MaintenanceError::NotFound);
            };
            verify_owner(&fence, &owner)?;
            if fence.restore_generation != restore_generation {
                return Err(MaintenanceError::GenerationChanged);
            }
            let locked: Option<Uuid> =
                sqlx::query_scalar("select id from machines where id=$1 for update")
                    .bind(fence.carrier_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            if locked.is_none() {
                return Err(MaintenanceError::MembershipChanged);
            }
            if let Some(reason) = scope_changed_reason_in_tx(conn, &fence).await? {
                return Err(scope_error(&reason));
            }
            if fence.state == "reconciled" {
                return Err(MaintenanceError::AlreadyReconciled);
            }
            if fence.state != "held" {
                return Err(MaintenanceError::StaleRound);
            }
            if fence.handoff == "unknown" {
                return Ok(build_view(conn, &fence).await?);
            }
            sqlx::query(
                "update maintenance_fences
                    set handoff='unknown', handoff_unknown_at=clock_timestamp(),
                        updated_at=clock_timestamp()
                  where installation_id=$1 and round=$2 and state='held' and handoff='none'",
            )
            .bind(installation_id)
            .bind(owner.round)
            .execute(&mut *conn)
            .await?;
            let updated = fetch_fence_in_tx(conn, installation_id, owner.round)
                .await?
                .ok_or(MaintenanceError::NotFound)?;
            Ok(build_view(conn, &updated).await?)
        })
    })
    .await
}

pub(crate) fn verify_owner(
    fence: &FenceRow,
    owner: &MaintenanceOwner,
) -> Result<(), MaintenanceError> {
    if fence.operation_id != owner.operation_id {
        return Err(MaintenanceError::NotOwner);
    }
    if fence.coordinator_id != owner.coordinator_id
        || fence.coordinator_generation != owner.coordinator_generation
    {
        return Err(MaintenanceError::CoordinatorConflict);
    }
    if fence.carrier_id != owner.carrier_id {
        return Err(MaintenanceError::ScopeMismatch);
    }
    Ok(())
}

/// Отменить свой раунд до передачи. Для установщика выдача ждёт снятия запретов воркеров.
/// Идемпотентно для того же владельца; после `mark_handoff_unknown` недоступно.
pub async fn abort_pre_handoff(
    pool: &PgPool,
    owner: &MaintenanceOwner,
    reason: &str,
) -> Result<MaintenanceView, MaintenanceError> {
    validate_owner(owner)?;
    let owner = owner.clone();
    let reason = clean_reason(reason, "aborted_before_handoff");
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            lock_maintenance(conn).await?;
            let Some((installation_id, restore_generation)) = installation_in_tx(conn).await?
            else {
                return Err(MaintenanceError::InstallationMismatch);
            };
            if owner.installation_id != installation_id {
                return Err(MaintenanceError::InstallationMismatch);
            }
            let Some(fence) = fetch_fence_in_tx(conn, installation_id, owner.round).await? else {
                return Err(MaintenanceError::NotFound);
            };
            verify_owner(&fence, &owner)?;
            if fence.restore_generation != restore_generation {
                return Err(MaintenanceError::GenerationChanged);
            }
            if fence.state == "aborted" {
                return Ok(build_view(conn, &fence).await?);
            }
            if fence.state == "reconciled" {
                return Err(MaintenanceError::AlreadyReconciled);
            }
            if fence.handoff == "unknown" {
                return Err(MaintenanceError::HandoffUnknown);
            }
            let locked: Option<Uuid> =
                sqlx::query_scalar("select id from machines where id=$1 for update")
                    .bind(fence.carrier_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            if locked.is_none() {
                return Err(MaintenanceError::MembershipChanged);
            }
            if let Some(reason) = scope_changed_reason_in_tx(conn, &fence).await? {
                return Err(scope_error(&reason));
            }
            let blocked: bool = sqlx::query_scalar(
                "update maintenance_fences
                    set state='aborted', aborted_at=clock_timestamp(),
                        abort_reason=$3, updated_at=clock_timestamp()
                  where installation_id=$1 and round=$2 and state='held' and handoff='none' returning dispatch_blocked",
            )
            .bind(installation_id)
            .bind(owner.round)
            .bind(&reason)
            .fetch_one(&mut *conn)
            .await?;
            if !blocked {
                notify_resume(conn, &fence).await?;
            }
            let updated = fetch_fence_in_tx(conn, installation_id, owner.round)
                .await?
                .ok_or(MaintenanceError::NotFound)?;
            Ok(build_view(conn, &updated).await?)
        })
    })
    .await
}

async fn notify_resume(conn: &mut PgConnection, fence: &FenceRow) -> Result<(), sqlx::Error> {
    let members = member_rows_in_tx(conn, fence.installation_id, fence.round).await?;
    for member in &members {
        sqlx::query("select pg_notify('canterlot_outbox', $1)")
            .bind(member.machine_id.to_string())
            .execute(&mut *conn)
            .await?;
    }
    sqlx::query("select pg_notify('canterlot_place', $1)")
        .bind(fence.carrier_id.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// После ответов всего состава ещё раз сверяем отмену под замками выдачи.
/// Потеря ответа после фиксации не сдвигает конец паузы при повторе.
pub(crate) async fn finish_abort_release(
    pool: &PgPool,
    binding: &crate::maintenance_external::OperationBinding,
) -> Result<(), crate::maintenance_external::ExternalError> {
    let binding = binding.clone();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            lock_maintenance(conn).await?;
            for member in &binding.members {
                lock_machine(conn, member.machine_id).await?;
            }
            for member in &binding.members {
                let row = if member.machine_id == binding.carrier_id {
                    "select id from machines where id=$1 for update"
                } else {
                    "select id from machines where id=$1 for share"
                };
                sqlx::query(row)
                    .bind(member.machine_id)
                    .fetch_one(&mut *conn)
                    .await?;
            }
            sqlx::query("select installation_id from installation where singleton for share")
                .fetch_one(&mut *conn)
                .await?;
            let fence = lock_fence_in_tx(conn, binding.installation_id, binding.round)
                .await?
                .ok_or(MaintenanceError::NotFound)?;
            let view = build_view(conn, &fence).await?;
            crate::maintenance_external::check_aborted_view(&view, &binding)?;
            let changed = sqlx::query(
                "update maintenance_fences
                    set abort_released_at=clock_timestamp(), updated_at=clock_timestamp()
                  where installation_id=$1 and round=$2 and state='aborted'
                    and handoff='none' and managed and abort_released_at is null",
            )
            .bind(binding.installation_id)
            .bind(binding.round)
            .execute(&mut *conn)
            .await?;
            if changed.rows_affected() == 1 {
                notify_resume(conn, &fence).await?;
            }
            Ok(())
        })
    })
    .await
}

/// Явно отозвать доказанно невыданную команду старта и вернуть задачу в очередь.
/// Повтор точного запроса идемпотентен; любое расхождение или свидетельство выдачи
/// закрывают операцию без изменений.
pub async fn park_undelivered_start(
    pool: &PgPool,
    owner: &MaintenanceOwner,
    start: &MaintenanceStart,
    reason: &str,
) -> Result<MaintenanceView, MaintenanceError> {
    validate_owner(owner)?;
    validate_start(start)?;
    let owner = owner.clone();
    let start = start.clone();
    let reason = clean_reason(reason, "withdrawn_before_delivery");
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            lock_maintenance(conn).await?;
            let Some((installation_id, _)) = installation_in_tx(conn).await? else {
                return Err(MaintenanceError::InstallationMismatch);
            };
            if owner.installation_id != installation_id {
                return Err(MaintenanceError::InstallationMismatch);
            }
            let Some(pre_fence) = fetch_fence_in_tx(conn, installation_id, owner.round).await?
            else {
                return Err(MaintenanceError::NotFound);
            };
            verify_owner(&pre_fence, &owner)?;
            if pre_fence.handoff == "unknown" {
                return Err(MaintenanceError::HandoffUnknown);
            }
            if pre_fence.state != "held" {
                return Err(MaintenanceError::StaleRound);
            }
            let Some((pre_machine, pre_conversation)): Option<(Option<Uuid>, Option<Uuid>)> =
                sqlx::query_as("select machine_id, conversation_id from jobs where id=$1")
                    .bind(start.job_id)
                    .fetch_optional(&mut *conn)
                    .await?
            else {
                return Err(MaintenanceError::NotWithdrawable);
            };
            if pre_machine != Some(start.machine_id) {
                return Err(MaintenanceError::NotWithdrawable);
            }
            let mut stored_members = member_rows_in_tx(conn, installation_id, owner.round).await?;
            stored_members.sort_by_key(|member| (member.machine_id, member.role.clone()));
            if stored_members.is_empty()
                || !stored_members
                    .iter()
                    .any(|member| member.machine_id == pre_fence.carrier_id)
                || !stored_members
                    .iter()
                    .any(|member| member.machine_id == start.machine_id)
            {
                return Err(MaintenanceError::ScopeMismatch);
            }
            let mut machine_ids: Vec<Uuid> = stored_members
                .iter()
                .map(|member| member.machine_id)
                .collect();
            machine_ids.push(start.machine_id);
            machine_ids.sort_unstable();
            machine_ids.dedup();
            for machine in &machine_ids {
                lock_machine(conn, *machine).await?;
            }
            for machine in &machine_ids {
                let locked: Option<Uuid> =
                    sqlx::query_scalar("select id from machines where id=$1 for share")
                        .bind(*machine)
                        .fetch_optional(&mut *conn)
                        .await?;
                if locked.is_none() {
                    return Err(MaintenanceError::MembershipChanged);
                }
            }
            let Some((current_installation_id, current_restore_generation)): Option<(Uuid, Uuid)> =
                sqlx::query_as(
                    "select installation_id, restore_generation from installation
                      where singleton for share",
                )
                .fetch_optional(&mut *conn)
                .await?
            else {
                return Err(MaintenanceError::InstallationMismatch);
            };
            if current_installation_id != installation_id
                || current_installation_id != owner.installation_id
            {
                return Err(MaintenanceError::InstallationMismatch);
            }
            if let Some(conversation) = pre_conversation {
                lock_admission(conn, &[conversation]).await?;
            }
            let fence = lock_fence_in_tx(conn, installation_id, owner.round)
                .await?
                .ok_or(MaintenanceError::NotFound)?;
            verify_owner(&fence, &owner)?;
            if fence.restore_generation != current_restore_generation {
                return Err(MaintenanceError::GenerationChanged);
            }
            if fence.handoff == "unknown" {
                return Err(MaintenanceError::HandoffUnknown);
            }
            if fence.state != "held" {
                return Err(MaintenanceError::StaleRound);
            }
            let Some(job) = lock_row(conn, start.job_id).await? else {
                return Err(MaintenanceError::NotWithdrawable);
            };
            if job.conversation_id != pre_conversation {
                return Err(MaintenanceError::NotWithdrawable);
            }
            let command = lock_start_command_in_tx(conn, start.command_id).await?;
            let mut current_members = membership_in_tx(conn, fence.carrier_id).await?;
            current_members.sort_by_key(|member| (member.machine_id, member.role.clone()));
            if current_members != stored_members
                || fence.scope_digest != scope_digest(&stored_members)
                || !current_members
                    .iter()
                    .any(|member| member.machine_id == start.machine_id)
            {
                return Err(MaintenanceError::MembershipChanged);
            }
            let capture: Option<AttemptRow> = sqlx::query_as(
                "select job_id, attempt, machine_id, carrier_id, job_state_snapshot,
                        issue_kind, command_id, command_dispatch_attempt, command_kind,
                        command_delivery_state, command_claimed_at
                   from maintenance_fence_attempts
                  where installation_id=$1 and round=$2 and job_id=$3 and attempt=$4",
            )
            .bind(installation_id)
            .bind(owner.round)
            .bind(start.job_id)
            .bind(start.attempt)
            .fetch_optional(&mut *conn)
            .await?;
            let Some(capture) = capture else {
                return Err(MaintenanceError::NotWithdrawable);
            };
            if !command_identity_matches_capture(&capture, &start) {
                return Err(MaintenanceError::NotWithdrawable);
            }
            if job.id != start.job_id
                || job.attempt != start.attempt
                || job.machine_id != Some(start.machine_id)
                || job.carrier_id != capture.carrier_id
                || !job_has_no_worker_evidence(&job)
            {
                return Err(MaintenanceError::NotWithdrawable);
            }
            let Some(command) = command else {
                return Err(MaintenanceError::NotWithdrawable);
            };
            if !command_identity_matches(&command, &job, &start, &capture) {
                return Err(MaintenanceError::NotWithdrawable);
            }

            let by_key = fetch_withdrawal_for_attempt_in_tx(
                conn,
                installation_id,
                owner.round,
                start.job_id,
                start.attempt,
            )
            .await?;
            let by_command = fetch_withdrawal_by_command_in_tx(conn, start.command_id).await?;
            if by_key.is_some() || by_command.is_some() {
                if parked_start_proof_in_tx(conn, &fence, &capture, &job).await? {
                    return Ok(build_view(conn, &fence).await?);
                }
                return Err(MaintenanceError::WithdrawalConflict);
            }

            if job.state != "dispatched"
                || !command_is_pristine_unsent(&command, &start)
                || has_cancel_command_in_tx(conn, start.job_id).await?
                || !unique_live_start_matches_in_tx(conn, &job, start.command_id, start.machine_id)
                    .await?
            {
                return Err(MaintenanceError::NotWithdrawable);
            }

            let changed = sqlx::query(
                "update commands
                    set delivery_state='completed',
                        completed_at=clock_timestamp(),
                        last_status='withdrawn_before_delivery',
                        last_status_rank=3,
                        result=jsonb_build_object('status','withdrawn_before_delivery')
                  where id=$1 and kind='start_inplace_job' and machine_id=$2
                    and delivery_state='pending'
                    and dispatch_attempt=$3 and dispatch_attempt>=0
                    and proven_unsent_through=$3
                    and dispatch_claimed_at is null
                    and stored_at is null and machine_stored_at_ms is null
                    and completed_at is null and last_status is null
                    and last_status_rank=0 and result is null",
            )
            .bind(start.command_id)
            .bind(start.machine_id)
            .bind(start.dispatch_attempt)
            .execute(&mut *conn)
            .await?;
            if changed.rows_affected() != 1 {
                return Err(MaintenanceError::NotWithdrawable);
            }
            sqlx::query(
                "insert into maintenance_fence_withdrawals
                   (command_id, installation_id, round, operation_id, coordinator_id,
                    coordinator_generation, job_id, attempt, machine_id,
                    command_dispatch_attempt, reason)
                 values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
            )
            .bind(start.command_id)
            .bind(installation_id)
            .bind(owner.round)
            .bind(fence.operation_id)
            .bind(fence.coordinator_id)
            .bind(fence.coordinator_generation)
            .bind(start.job_id)
            .bind(start.attempt)
            .bind(start.machine_id)
            .bind(start.dispatch_attempt)
            .bind(&reason)
            .execute(&mut *conn)
            .await?;
            let moved = sqlx::query(
                "update jobs
                    set state='queued', dispatched_at=null, last_fact_at=null,
                        updated_at=clock_timestamp()
                  where id=$1 and state='dispatched' and attempt=$2 and machine_id=$3
                    and cancel_requested_at is null and cancel_reason is null",
            )
            .bind(start.job_id)
            .bind(start.attempt)
            .bind(start.machine_id)
            .execute(&mut *conn)
            .await?;
            if moved.rows_affected() != 1 {
                return Err(MaintenanceError::NotWithdrawable);
            }
            let moved = load(conn, start.job_id)
                .await?
                .ok_or(MaintenanceError::NotWithdrawable)?;
            emit_changed(conn, &moved, Uuid::now_v7()).await?;
            let refreshed = fetch_fence_in_tx(conn, installation_id, owner.round)
                .await?
                .ok_or(MaintenanceError::NotFound)?;
            Ok(build_view(conn, &refreshed).await?)
        })
    })
    .await
}

/// Проверка под замком машины: закрыт ли путь для этой машины сейчас. Учитывает и
/// захваченный состав, и текущую привязку раннера к несущей (новый раннер не проскакивает).
pub(crate) async fn active_block_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
) -> Result<Option<MaintenanceBlock>, sqlx::Error> {
    let carrier: Option<Uuid> = sqlx::query_scalar(
        "select case when role='runner' then parent_machine_id else id end
           from machines where id=$1",
    )
    .bind(machine_id)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    let fence: Option<FenceRow> = sqlx::query_as(
        "select f.installation_id, f.round, f.operation_id, f.coordinator_id,
                f.coordinator_generation, f.restore_generation, f.carrier_id, f.scope_digest,
                f.state, f.handoff, f.reason, f.abort_reason, f.created_at, f.updated_at,
                f.aborted_at, f.handoff_unknown_at, f.terminal_outcome, f.reconciled_at
           from maintenance_fences f
          where f.dispatch_blocked
            and (f.carrier_id = $2::uuid
                 or exists(select 1 from maintenance_fence_members m
                            where m.installation_id=f.installation_id
                              and m.round=f.round and m.machine_id=$1))
          order by f.created_at desc, f.round desc limit 1",
    )
    .bind(machine_id)
    .bind(carrier)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(fence) = fence else {
        return Ok(None);
    };
    let reason = match scope_changed_reason_in_tx(conn, &fence).await? {
        Some(reason) => reason,
        None => fence.reason.clone(),
    };
    Ok(Some(MaintenanceBlock {
        round: fence.round,
        operation_id: fence.operation_id,
        reason,
    }))
}

/// Сколько времени из `[start, end]` приходится на паузы обслуживания этого носителя.
/// Несколько пересекающихся пауз считаются как объединение интервалов; хвост до `start`
/// (поздний приход) и после `end` не учитывается.
pub(crate) async fn pause_overlap_in_tx(
    conn: &mut PgConnection,
    carrier_id: Uuid,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<chrono::Duration, sqlx::Error> {
    let intervals: Vec<(DateTime<Utc>, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select f.created_at,
                case when f.dispatch_blocked then null
                     else coalesce(f.abort_released_at, f.aborted_at, f.reconciled_at) end
           from maintenance_fences f
           join maintenance_fence_members m
             on m.installation_id=f.installation_id and m.round=f.round
          where m.machine_id=$1
            and f.created_at < $3
            and (f.dispatch_blocked
                 or coalesce(f.abort_released_at, f.aborted_at, f.reconciled_at) > $2)
          order by f.created_at, f.round",
    )
    .bind(carrier_id)
    .bind(start)
    .bind(end)
    .fetch_all(&mut *conn)
    .await?;
    Ok(pause_overlap(&intervals, start, end))
}

fn pause_overlap(
    intervals: &[(DateTime<Utc>, Option<DateTime<Utc>>)],
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> chrono::Duration {
    let start_ms = start.timestamp_millis();
    let end_ms = end.timestamp_millis();
    let mut clipped: Vec<(i64, i64)> = intervals
        .iter()
        .filter_map(|(from, until)| {
            let from_ms = from.timestamp_millis().max(start_ms);
            let until_ms = until
                .map(|value| value.timestamp_millis())
                .unwrap_or(end_ms)
                .min(end_ms);
            (until_ms > from_ms).then_some((from_ms, until_ms))
        })
        .collect();
    clipped.sort_unstable();
    let mut total = 0i64;
    let mut current: Option<(i64, i64)> = None;
    for (from, until) in clipped {
        match current {
            Some((cur_from, cur_until)) if from <= cur_until => {
                current = Some((cur_from, cur_until.max(until)));
            }
            Some((cur_from, cur_until)) => {
                total += cur_until - cur_from;
                current = Some((from, until));
            }
            None => current = Some((from, until)),
        }
    }
    if let Some((from, until)) = current {
        total += until - from;
    }
    chrono::Duration::milliseconds(total)
}

/// Все паузы, которые могут пересечь ожидание задач, для одного снимка sweep.
pub(crate) async fn pause_intervals_in_tx(
    conn: &mut PgConnection,
    now: DateTime<Utc>,
) -> Result<Vec<MachinePauseInterval>, sqlx::Error> {
    sqlx::query_as(
        "select m.machine_id, f.created_at,
                case when f.dispatch_blocked then null
                     else coalesce(f.abort_released_at, f.aborted_at, f.reconciled_at) end
           from maintenance_fences f
           join maintenance_fence_members m
             on m.installation_id=f.installation_id and m.round=f.round
          where f.created_at < $1
          order by m.machine_id, f.created_at, f.round",
    )
    .bind(now)
    .fetch_all(conn)
    .await
}

pub(crate) fn overlap_for_machine(
    intervals: &[MachinePauseInterval],
    carrier_id: Uuid,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> chrono::Duration {
    let clipped: Vec<(DateTime<Utc>, Option<DateTime<Utc>>)> = intervals
        .iter()
        .filter(|(machine, _, _)| *machine == carrier_id)
        .map(|(_, from, until)| (*from, *until))
        .collect();
    pause_overlap(&clipped, start, end)
}

/// Машина в безопасной владельческой проекции обслуживания: только своё имя и роль.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct MaintenanceMachineView {
    pub id: Uuid,
    pub name: String,
    /// `carrier` или `runner`.
    pub role: String,
}

/// Задача владельца в очереди на затронутой машине: без команды, путей и вывода.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema, FromRow)]
pub struct MaintenanceQueuedJobView {
    pub id: Uuid,
    #[schema(required = true)]
    pub conversation_id: Option<Uuid>,
}

/// Владельческая проекция активного обслуживания: только свои машины и свои задачи.
/// Здесь нет причин, операций, координаторов, путей, команд, отпечатков и свидетельств.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct MaintenanceStatusView {
    pub active: bool,
    pub handoff_unknown: bool,
    pub scope_changed: bool,
    pub machines: Vec<MaintenanceMachineView>,
    pub queued_jobs: Vec<MaintenanceQueuedJobView>,
}

fn inactive_status() -> MaintenanceStatusView {
    MaintenanceStatusView {
        active: false,
        handoff_unknown: false,
        scope_changed: false,
        machines: Vec::new(),
        queued_jobs: Vec::new(),
    }
}

/// Чтение владельческой проекции в одном снимке REPEATABLE READ READ ONLY: только
/// удерживаемый запрет своей несущей, объединение захваченного и текущего состава и
/// свои задачи, которые ещё ждут старта на затронутых машинах.
pub async fn owner_status(
    pool: &PgPool,
    owner_id: Uuid,
) -> Result<MaintenanceStatusView, sqlx::Error> {
    let mut tx = crate::snapshot::begin(pool).await?;
    let view = owner_status_in_tx(&mut tx, owner_id).await?;
    tx.commit().await?;
    Ok(view)
}

async fn owner_status_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<MaintenanceStatusView, sqlx::Error> {
    let fence: Option<FenceRow> = sqlx::query_as(
        "select f.installation_id, f.round, f.operation_id, f.coordinator_id,
                f.coordinator_generation, f.restore_generation, f.carrier_id, f.scope_digest,
                f.state, f.handoff, f.reason, f.abort_reason, f.created_at, f.updated_at,
                f.aborted_at, f.handoff_unknown_at, f.terminal_outcome, f.reconciled_at
           from maintenance_fences f
           join machines carrier on carrier.id = f.carrier_id and carrier.owner_id = $1
          where f.dispatch_blocked
          order by f.created_at desc, f.round desc
          limit 1",
    )
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(fence) = fence else {
        return Ok(inactive_status());
    };
    let scope_changed = scope_changed_reason_in_tx(conn, &fence).await?.is_some();
    let mut roles = std::collections::BTreeMap::new();
    roles.insert(fence.carrier_id, "carrier".to_owned());
    for member in member_rows_in_tx(conn, fence.installation_id, fence.round).await? {
        roles.entry(member.machine_id).or_insert(member.role);
    }
    for member in membership_in_tx(conn, fence.carrier_id).await? {
        roles.entry(member.machine_id).or_insert(member.role);
    }
    let ids: Vec<Uuid> = roles.keys().copied().collect();
    let mut machines: Vec<MaintenanceMachineView> = sqlx::query_as::<_, (Uuid, String)>(
        "select id, name from machines
          where owner_id = $1 and id = any($2)",
    )
    .bind(owner_id)
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .filter_map(|(id, name)| {
        roles.get(&id).map(|role| MaintenanceMachineView {
            id,
            name,
            role: role.clone(),
        })
    })
    .collect();
    machines.sort_by(|a, b| {
        let rank = |role: &str| if role == "carrier" { 0 } else { 1 };
        rank(&a.role)
            .cmp(&rank(&b.role))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
    let machine_ids: Vec<Uuid> = machines.iter().map(|machine| machine.id).collect();
    let queued_jobs: Vec<MaintenanceQueuedJobView> = if machine_ids.is_empty() {
        Vec::new()
    } else {
        sqlx::query_as(
            "select id, conversation_id from jobs
              where owner_id = $1
                and state in ('waiting_runner', 'queued', 'retry_pending')
                and (machine_id = any($2) or requested_machine_id = any($2)
                     or carrier_id = any($2))
              order by created_at, id",
        )
        .bind(owner_id)
        .bind(&machine_ids)
        .fetch_all(&mut *conn)
        .await?
    };
    Ok(MaintenanceStatusView {
        active: true,
        handoff_unknown: fence.handoff == "unknown",
        scope_changed,
        machines,
        queued_jobs,
    })
}
