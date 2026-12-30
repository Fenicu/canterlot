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
use sha2::{Digest, Sha256};
use sqlx::{FromRow, PgConnection, PgPool};
use uuid::Uuid;

use crate::inplace_jobs::{State, lock_machine};

const MAX_REASON_CHARS: usize = 200;

type StagingCommandRow = (
    String,
    Uuid,
    i32,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);
type CapturedCommandRow = (Uuid, String, i32, String, Option<DateTime<Utc>>);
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
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

#[derive(Clone, Debug, FromRow)]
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
    reason: String,
    abort_reason: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    aborted_at: Option<DateTime<Utc>>,
    handoff_unknown_at: Option<DateTime<Utc>>,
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

fn validate_owner(owner: &MaintenanceOwner) -> Result<(), MaintenanceError> {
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

async fn lock_maintenance(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    // Отдельный ключ от `canterlot:maintenance` фоновой службы-одиночки: иначе
    // begin/abort/unknown ждали бы её постоянный session-level замок.
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended('canterlot:job-maintenance:fence',0))",
    )
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn installation_in_tx(conn: &mut PgConnection) -> Result<Option<(Uuid, Uuid)>, sqlx::Error> {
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

fn scope_digest(members: &[MaintenanceMember]) -> Vec<u8> {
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

async fn fetch_fence_in_tx(
    conn: &mut PgConnection,
    installation_id: Uuid,
    round: i64,
) -> Result<Option<FenceRow>, sqlx::Error> {
    sqlx::query_as(
        "select installation_id, round, operation_id, coordinator_id,
                coordinator_generation, restore_generation, carrier_id, scope_digest,
                state, handoff, reason, abort_reason, created_at, updated_at,
                aborted_at, handoff_unknown_at
           from maintenance_fences
          where installation_id=$1 and round=$2",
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
                aborted_at, handoff_unknown_at
           from maintenance_fences
          where installation_id=$1 and state='held'
          order by round desc limit 1",
    )
    .bind(installation_id)
    .fetch_optional(conn)
    .await
}

async fn member_rows_in_tx(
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
    if value == "aborted" {
        MaintenanceState::Aborted
    } else {
        MaintenanceState::Held
    }
}

fn parse_handoff(value: &str) -> HandoffState {
    if value == "unknown" {
        HandoffState::Unknown
    } else {
        HandoffState::None
    }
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
    let started: bool = sqlx::query_scalar(
        "select exists(select 1 from commands
                        where kind='start_inplace_job'
                          and payload->>'job_id'=$1
                          and (payload->>'attempt')::int=$2)",
    )
    .bind(row.job_id.to_string())
    .bind(row.attempt)
    .fetch_one(&mut *conn)
    .await?;
    Ok(!started)
}

async fn build_view(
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
        let current: Option<(i32, String)> =
            sqlx::query_as("select attempt, state from jobs where id=$1")
                .bind(row.job_id)
                .fetch_optional(&mut *conn)
                .await?;
        let current_job_state = current.as_ref().map(|(_, state)| state.clone());
        let current_same_attempt = current
            .as_ref()
            .is_some_and(|(attempt, _)| *attempt == row.attempt);
        let safe_terminal = current.as_ref().is_some_and(|(attempt, state)| {
            *attempt == row.attempt
                && State::parse(state)
                    .is_some_and(|state| state.is_terminal() && state != State::Lost)
        });
        let staged_parked = current_same_attempt
            && current.as_ref().is_some_and(|(_, state)| {
                state == "queued"
                    || State::parse(state)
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
    })
}

/// Начать новый раунд или идемпотентно повторить точный уже удерживаемый раунд.
pub async fn begin(
    pool: &PgPool,
    owner: &MaintenanceOwner,
    reason: &str,
) -> Result<MaintenanceView, MaintenanceError> {
    validate_owner(owner)?;
    let owner = owner.clone();
    let reason = clean_reason(reason, "maintenance");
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
            if let Some(active) = fetch_active_in_tx(conn, installation_id).await? {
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
            if owner.round <= max_round {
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
            let digest = scope_digest(&members);
            sqlx::query(
                "insert into maintenance_fences
                   (installation_id, round, operation_id, coordinator_id,
                    coordinator_generation, restore_generation, carrier_id, scope_digest,
                    state, handoff, reason)
                 values ($1,$2,$3,$4,$5,$6,$7,$8,'held','none',$9)",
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
                        "select id, kind, dispatch_attempt, delivery_state, dispatch_claimed_at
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
            sqlx::query_as(
                "select id, kind, dispatch_attempt, delivery_state, dispatch_claimed_at
                       from commands
                      where machine_id=$1 and kind='start_inplace_job'
                        and payload->>'job_id'=$2
                        and (payload->>'attempt')::int=$3
                      order by created_at desc, id desc for share",
            )
            .bind(machine_id)
            .bind(job_id.to_string())
            .bind(attempt)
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
            Some((_, _, _, state, claimed)) if state == "pending" && claimed.is_none() => {
                AttemptKind::PendingUndeliveredStart
            }
            Some((_, _, _, state, _)) if state == "pending" => AttemptKind::ClaimedStart,
            Some((_, _, _, state, _))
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
                aborted_at, handoff_unknown_at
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

fn verify_owner(fence: &FenceRow, owner: &MaintenanceOwner) -> Result<(), MaintenanceError> {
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

/// Доказанно отменить и возобновить нормальную выдачу только свой раунд до передачи.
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
            sqlx::query(
                "update maintenance_fences
                    set state='aborted', aborted_at=clock_timestamp(),
                        abort_reason=$3, updated_at=clock_timestamp()
                  where installation_id=$1 and round=$2 and state='held' and handoff='none'",
            )
            .bind(installation_id)
            .bind(owner.round)
            .bind(&reason)
            .execute(&mut *conn)
            .await?;
            let members = member_rows_in_tx(conn, installation_id, owner.round).await?;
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
            let updated = fetch_fence_in_tx(conn, installation_id, owner.round)
                .await?
                .ok_or(MaintenanceError::NotFound)?;
            Ok(build_view(conn, &updated).await?)
        })
    })
    .await
}

/// Явно отозвать доказанно невыданную команду старта и вернуть задачу в очередь.
pub async fn park_undelivered_start(
    pool: &PgPool,
    owner: &MaintenanceOwner,
    start: &MaintenanceStart,
    reason: &str,
) -> Result<MaintenanceView, MaintenanceError> {
    let _ = (pool, owner, start, reason);
    Err(MaintenanceError::Db(sqlx::Error::Protocol(
        "maintenance withdrawal is not implemented".into(),
    )))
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
                f.aborted_at, f.handoff_unknown_at
           from maintenance_fences f
          where f.state='held'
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
        "select f.created_at, f.aborted_at
           from maintenance_fences f
           join maintenance_fence_members m
             on m.installation_id=f.installation_id and m.round=f.round
          where m.machine_id=$1
            and f.created_at < $3
            and (f.aborted_at is null or f.aborted_at > $2)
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
        "select m.machine_id, f.created_at, f.aborted_at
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
