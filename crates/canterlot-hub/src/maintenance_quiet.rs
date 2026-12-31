//! Живой барьер тишины обслуживания: `job_quiet_v1` на Control, память доказательств
//! только в живом сеансе и проверка границы журнала и фактов задач в PostgreSQL.
//!
//! Модуль возвращает живое [`VerifiedQuiet`] и одноразовое [`HandoffDecision`]
//! для точного удерживаемого раунда и закрывается при любом расхождении состава,
//! поколений, соединения или незавершённых записях. Он не отправляет команду
//! установщику и не меняет установщик; долговечная внешняя запись операции живёт
//! в [`crate::maintenance_external`].

use std::time::Duration;

use canterlot_proto::{
    job_quiet::{self, CODE_OK},
    worker::v1::{
        JobQuietAction, JobQuietDrainState, JobQuietFenceState, JobQuietReply, JobQuietRequest,
    },
};
use sqlx::{PgConnection, PgPool};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::{
    maintenance::{self, HandoffState, MaintenanceError, MaintenanceOwner, MaintenanceState},
    session::Registry,
};

pub use canterlot_proto::job_quiet::CAPABILITY_JOB_QUIET_V1 as CAPABILITY;
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);
const READ_SNAPSHOT: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";

/// Приватное живое свидетельство соединения: объявление поколений из Hello и
/// текущая граница журнала. Хранится только в памяти записи реестра.
pub(crate) type QuietReplyWaiter = oneshot::Sender<Result<JobQuietReply, &'static str>>;
pub(crate) type QuietReplyReceiver = oneshot::Receiver<Result<JobQuietReply, &'static str>>;

#[derive(Default)]
pub(crate) struct QuietSessionState {
    announcement: Option<canterlot_proto::worker::v1::JobQuietAnnouncement>,
    journal_id: Option<Uuid>,
    connection_id: Option<Uuid>,
    pending: Option<PendingQuiet>,
    proof: Option<JobQuietReply>,
}

struct PendingQuiet {
    request: JobQuietRequest,
    waiter: QuietReplyWaiter,
}

#[derive(Clone, Debug)]
pub(crate) struct QuietPeer {
    pub connection_id: Uuid,
    pub journal_id: Uuid,
    pub process_generation: String,
    pub lease_generation: String,
}

#[derive(Clone, Debug)]
pub(crate) struct QuietMemberCheck {
    pub machine_id: Uuid,
    pub connection_id: Uuid,
    pub process_generation: String,
    pub lease_generation: String,
    pub journal_id: Uuid,
    pub reply: Option<JobQuietReply>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QuietPeerError {
    NoSession,
    CapabilityMissing,
    MissingAnnouncement,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QuietSendError {
    NoSession,
    CapabilityMissing,
    MissingAnnouncement,
    Busy,
    Closed,
    Full,
}

impl QuietSessionState {
    pub(crate) fn install(
        &mut self,
        announcement: Option<canterlot_proto::worker::v1::JobQuietAnnouncement>,
        journal_id: Option<Uuid>,
        connection_id: Uuid,
    ) {
        *self = Self {
            announcement,
            journal_id,
            connection_id: Some(connection_id),
            pending: None,
            proof: None,
        };
    }

    pub(crate) fn peer(&self, connection_id: Uuid) -> Result<QuietPeer, QuietPeerError> {
        if self.connection_id != Some(connection_id) {
            return Err(QuietPeerError::NoSession);
        }
        let Some(announcement) = &self.announcement else {
            return Err(QuietPeerError::MissingAnnouncement);
        };
        let Some(journal_id) = self.journal_id else {
            return Err(QuietPeerError::MissingAnnouncement);
        };
        Ok(QuietPeer {
            connection_id,
            journal_id,
            process_generation: announcement.process_generation.clone(),
            lease_generation: announcement.lease_generation.clone(),
        })
    }

    pub(crate) fn begin_request(
        &mut self,
        request: JobQuietRequest,
        waiter: QuietReplyWaiter,
    ) -> Result<(), QuietSendError> {
        if self.pending.is_some() {
            return Err(QuietSendError::Busy);
        }
        if self.announcement.is_none() || self.journal_id.is_none() || self.connection_id.is_none()
        {
            return Err(QuietSendError::MissingAnnouncement);
        }
        self.proof = None;
        self.pending = Some(PendingQuiet { request, waiter });
        Ok(())
    }

    pub(crate) fn cancel_request(&mut self, request_id: &str) {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.request.request_id == request_id)
        {
            self.pending = None;
        }
        if self
            .proof
            .as_ref()
            .is_some_and(|proof| proof.request_id == request_id)
        {
            self.proof = None;
        }
    }

    pub(crate) fn receive_reply(&mut self, reply: &JobQuietReply) -> bool {
        let Some(pending) = self.pending.take() else {
            // Поздний ответ без ожидающего запроса не становится доказательством.
            self.proof = None;
            return false;
        };
        let request = &pending.request;
        let binding_matches = request.request_id == reply.request_id
            && request.challenge == reply.challenge
            && request.installation_id == reply.installation_id
            && request.machine_id == reply.machine_id
            && request.restore_generation == reply.restore_generation
            && request.operation_id == reply.operation_id
            && request.round == reply.round
            && request.admission_generation == reply.admission_generation
            && request.connection_id == reply.connection_id
            && request.process_generation == reply.process_generation
            && request.lease_generation == reply.lease_generation
            && request.scope_digest == reply.scope_digest
            && self.connection_id == Some(reply.connection_id.parse().unwrap_or_default());
        if !binding_matches {
            self.proof = None;
            let _ = pending.waiter.send(Err("binding_mismatch"));
            return false;
        }
        if reply.code != CODE_OK {
            self.proof = None;
            let _ = pending.waiter.send(Ok(reply.clone()));
            return true;
        }
        let ready = quiet_reply_is_ready(reply)
            || (request.action == JobQuietAction::Reconcile as i32
                && reconcile_reply_is_ready(reply));
        let delivered = pending.waiter.send(Ok(reply.clone())).is_ok();
        if ready && delivered {
            self.proof = Some(reply.clone());
        } else {
            self.proof = None;
        }
        true
    }

    pub(crate) fn proof_matches(&self, reply: &JobQuietReply) -> bool {
        self.proof.as_ref() == Some(reply)
            && self.announcement.as_ref().is_some_and(|announcement| {
                announcement.process_generation == reply.process_generation
                    && announcement.lease_generation == reply.lease_generation
            })
            && self
                .journal_id
                .is_some_and(|journal| journal.to_string() == reply.cj_journal_id)
    }
}

fn quiet_counts_empty(reply: &JobQuietReply) -> bool {
    reply.pending_jobs == 0
        && reply.unknown_jobs == 0
        && reply.pending_leases == 0
        && reply.pending_fallbacks == 0
        && reply.outstanding.is_empty()
        && reply.cj_pending_batches == 0
        && !reply.cj_dirty
        && !reply.cj_ready_batch
        && !reply.cj_store_ack_pending
        && reply.cj_acknowledged_seq == reply.cj_last_seq
        && reply.pending_results == 0
        && reply.pending_fact_writes == 0
        && reply.pending_uploads == 0
        && reply.tracked_jobs == 0
        && reply.uploading_jobs == 0
}

fn quiet_reply_is_ready(reply: &JobQuietReply) -> bool {
    reply.code == CODE_OK
        && reply.state == JobQuietFenceState::Closed as i32
        && reply.drain == JobQuietDrainState::Drained as i32
        && quiet_counts_empty(reply)
}

fn worker_version_matches(
    expected_carrier_version: Option<&str>,
    carrier_id: Uuid,
    machine_id: Uuid,
    reported: &str,
) -> bool {
    match expected_carrier_version {
        None => true,
        Some(expected) if machine_id == carrier_id => reported == expected,
        Some(_) => !reported.is_empty() && crate::maintenance_external::validate_version(reported),
    }
}

fn reconcile_reply_is_ready(reply: &JobQuietReply) -> bool {
    reply.code == CODE_OK
        && quiet_counts_empty(reply)
        && ((reply.state == JobQuietFenceState::Closed as i32
            && reply.drain == JobQuietDrainState::Drained as i32)
            || (reply.state == JobQuietFenceState::Open as i32
                && reply.drain == JobQuietDrainState::Open as i32))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuietBlocker {
    NoActiveFence,
    FenceNotHeld,
    HandoffUnknown,
    HandoffNotUnknown,
    NotAborted,
    ScopeChanged {
        reason: String,
    },
    UnresolvedAttempts {
        count: usize,
    },
    PendingStarts {
        count: usize,
    },
    MissingCapability {
        machine_id: Uuid,
    },
    MissingSession {
        machine_id: Uuid,
    },
    MissingAnnouncement {
        machine_id: Uuid,
    },
    RequestFailed {
        machine_id: Uuid,
        reason: &'static str,
    },
    WorkerReplyRejected {
        machine_id: Uuid,
        reason: &'static str,
    },
    WorkerNotQuiet {
        machine_id: Uuid,
        reason: &'static str,
    },
    GenerationMismatch {
        machine_id: Uuid,
    },
    JournalNotCommitted {
        machine_id: Uuid,
        local: u64,
        committed: Option<u64>,
    },
    JournalStopped {
        machine_id: Uuid,
    },
    JournalInvalid {
        machine_id: Uuid,
    },
    JournalNotCurrent {
        machine_id: Uuid,
    },
    EvidenceChanged {
        machine_id: Uuid,
    },
    WorkerVersionMismatch {
        machine_id: Uuid,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct VerifiedQuietMember {
    pub machine_id: Uuid,
    pub admission_generation: i64,
    pub reply: JobQuietReply,
}

/// Живое доказательство тишины ровно этого раунда. Создаётся только проверкой
/// текущих ответов и базы; не хранится в PostgreSQL.
#[derive(Clone, Debug, PartialEq)]
pub struct VerifiedQuiet {
    owner: MaintenanceOwner,
    restore_generation: Uuid,
    scope_digest: Vec<u8>,
    members: Vec<VerifiedQuietMember>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuietReadiness {
    pub ready: bool,
    pub blockers: Vec<QuietBlocker>,
    pub token: Option<VerifiedQuiet>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuietRelease {
    pub released: bool,
    pub blockers: Vec<QuietBlocker>,
}

#[derive(Clone, Debug, PartialEq)]
struct QuietExpectation {
    machine_id: Uuid,
    connection_id: Uuid,
    process_generation: String,
    lease_generation: String,
    journal_id: Uuid,
    reply: JobQuietReply,
}

#[derive(Clone, Debug, PartialEq)]
struct QuietBoundary {
    owner: MaintenanceOwner,
    restore_generation: Uuid,
    scope_digest: Vec<u8>,
    members: Vec<(Uuid, i64)>,
    expectations: Vec<QuietExpectation>,
    expected_worker_version: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BoundaryPurpose {
    HeldQuiet,
    Release,
    HandoffCommitted,
    ReconcileHeld,
    ReconcileRelease,
}

impl BoundaryPurpose {
    fn requires_closed_proof(self) -> bool {
        matches!(
            self,
            Self::HeldQuiet | Self::HandoffCommitted | Self::ReconcileHeld
        )
    }

    fn requires_current_fence_generations(self) -> bool {
        matches!(self, Self::HeldQuiet | Self::HandoffCommitted)
    }
}

fn owner_matches(view: &maintenance::MaintenanceView, owner: &MaintenanceOwner) -> bool {
    view.owner.installation_id == owner.installation_id
        && view.owner.operation_id == owner.operation_id
        && view.owner.round == owner.round
        && view.owner.coordinator_id == owner.coordinator_id
        && view.owner.coordinator_generation == owner.coordinator_generation
        && view.owner.carrier_id == owner.carrier_id
}

fn boundary_view_blockers(
    view: &maintenance::MaintenanceView,
    boundary: &QuietBoundary,
    purpose: BoundaryPurpose,
) -> Vec<QuietBlocker> {
    let mut blockers = Vec::new();
    if !owner_matches(view, &boundary.owner) {
        blockers.push(QuietBlocker::ScopeChanged {
            reason: "owner_mismatch".into(),
        });
    }
    if view.scope_changed {
        blockers.push(QuietBlocker::ScopeChanged {
            reason: view
                .scope_reason
                .clone()
                .unwrap_or_else(|| "membership_changed".into()),
        });
    }
    if view.restore_generation != boundary.restore_generation {
        blockers.push(QuietBlocker::ScopeChanged {
            reason: "restore_generation_changed".into(),
        });
    }
    if view.scope_digest != boundary.scope_digest {
        blockers.push(QuietBlocker::ScopeChanged {
            reason: "scope_digest_changed".into(),
        });
    }
    match purpose {
        BoundaryPurpose::HeldQuiet => {
            if view.state != MaintenanceState::Held {
                blockers.push(QuietBlocker::FenceNotHeld);
            }
            if view.handoff != HandoffState::None {
                blockers.push(QuietBlocker::HandoffUnknown);
            }
            if view.unresolved_attempts > 0 {
                blockers.push(QuietBlocker::UnresolvedAttempts {
                    count: view.unresolved_attempts,
                });
            }
            if view.pending_undelivered_starts > 0 {
                blockers.push(QuietBlocker::PendingStarts {
                    count: view.pending_undelivered_starts,
                });
            }
        }
        BoundaryPurpose::Release => {
            if view.handoff != HandoffState::None {
                blockers.push(QuietBlocker::HandoffUnknown);
            }
            if view.state != MaintenanceState::Aborted {
                blockers.push(QuietBlocker::NotAborted);
            }
        }
        BoundaryPurpose::HandoffCommitted => {
            if view.state != MaintenanceState::Held {
                blockers.push(QuietBlocker::FenceNotHeld);
            }
            if view.handoff != HandoffState::Unknown {
                blockers.push(QuietBlocker::HandoffNotUnknown);
            }
            if view.unresolved_attempts > 0 {
                blockers.push(QuietBlocker::UnresolvedAttempts {
                    count: view.unresolved_attempts,
                });
            }
            if view.pending_undelivered_starts > 0 {
                blockers.push(QuietBlocker::PendingStarts {
                    count: view.pending_undelivered_starts,
                });
            }
        }
        BoundaryPurpose::ReconcileHeld | BoundaryPurpose::ReconcileRelease => {
            if !matches!(
                view.state,
                MaintenanceState::Held | MaintenanceState::Reconciled
            ) {
                blockers.push(QuietBlocker::FenceNotHeld);
            }
            if view.handoff != HandoffState::Unknown {
                blockers.push(QuietBlocker::HandoffNotUnknown);
            }
            if view.unresolved_attempts > 0 {
                blockers.push(QuietBlocker::UnresolvedAttempts {
                    count: view.unresolved_attempts,
                });
            }
            if view.pending_undelivered_starts > 0 {
                blockers.push(QuietBlocker::PendingStarts {
                    count: view.pending_undelivered_starts,
                });
            }
        }
    }
    let mut members = view.members.clone();
    members.sort_by_key(|member| member.machine_id);
    let expected: Vec<(Uuid, i64)> = members
        .iter()
        .map(|member| (member.machine_id, member.admission_generation))
        .collect();
    if expected != boundary.members {
        blockers.push(QuietBlocker::ScopeChanged {
            reason: "membership_changed".into(),
        });
    }
    blockers
}

fn reply_matches_boundary(
    reply: &JobQuietReply,
    expectation: &QuietExpectation,
    boundary: &QuietBoundary,
) -> bool {
    let scope_hex = job_quiet::scope_digest_hex(&boundary.scope_digest);
    let admission_generation = boundary
        .members
        .iter()
        .find(|(machine_id, _)| *machine_id == expectation.machine_id)
        .map(|(_, generation)| *generation);
    admission_generation == Some(reply.admission_generation)
        && reply.installation_id == boundary.owner.installation_id.to_string()
        && reply.machine_id == expectation.machine_id.to_string()
        && reply.restore_generation == boundary.restore_generation.to_string()
        && reply.operation_id == boundary.owner.operation_id.to_string()
        && reply.round == u64::try_from(boundary.owner.round).unwrap_or(0)
        && reply.scope_digest == scope_hex
        && reply.connection_id == expectation.connection_id.to_string()
        && reply.process_generation == expectation.process_generation
        && reply.lease_generation == expectation.lease_generation
        && reply.cj_journal_id == expectation.journal_id.to_string()
}

async fn journal_boundary(
    conn: &mut PgConnection,
    machine_id: Uuid,
    journal_id: Uuid,
    expected_seq: u64,
) -> Result<Option<QuietBlocker>, sqlx::Error> {
    let current_journal: Option<Uuid> =
        sqlx::query_scalar("select cj_journal_id from machines where id=$1")
            .bind(machine_id)
            .fetch_one(&mut *conn)
            .await?;
    if current_journal != Some(journal_id) {
        return Ok(Some(QuietBlocker::JournalNotCurrent { machine_id }));
    }
    let duplicate_current: bool = sqlx::query_scalar(
        "select exists(select 1 from machines where id<>$1 and cj_journal_id=$2)",
    )
    .bind(machine_id)
    .bind(journal_id)
    .fetch_one(&mut *conn)
    .await?;
    if duplicate_current {
        return Ok(Some(QuietBlocker::JournalNotCurrent { machine_id }));
    }
    let stopped: bool =
        sqlx::query_scalar("select exists(select 1 from journal_stops where journal_id=$1)")
            .bind(journal_id)
            .fetch_one(&mut *conn)
            .await?;
    if stopped {
        return Ok(Some(QuietBlocker::JournalStopped { machine_id }));
    }
    let row: Option<(Uuid, String, i64, bool, bool)> = sqlx::query_as(
        "select machine_id, kind, committed_seq, discarded, closed
           from journal_cursors
          where journal_id=$1",
    )
    .bind(journal_id)
    .fetch_optional(&mut *conn)
    .await?;
    let committed = match row {
        Some((owner, kind, seq, discarded, closed)) => {
            if owner != machine_id {
                return Ok(Some(QuietBlocker::JournalNotCurrent { machine_id }));
            }
            if kind != "cj" || discarded || closed || seq < 0 {
                return Ok(Some(QuietBlocker::JournalInvalid { machine_id }));
            }
            let Ok(seq) = u64::try_from(seq) else {
                return Ok(Some(QuietBlocker::JournalInvalid { machine_id }));
            };
            Some(seq)
        }
        None => (expected_seq == 0).then_some(0),
    };
    if committed != Some(expected_seq) {
        return Ok(Some(QuietBlocker::JournalNotCommitted {
            machine_id,
            local: expected_seq,
            committed,
        }));
    }
    Ok(None)
}

async fn load_view(
    pool: &PgPool,
) -> Result<Option<maintenance::MaintenanceView>, MaintenanceError> {
    let mut tx = crate::db::begin_with(pool, READ_SNAPSHOT)
        .await
        .map_err(MaintenanceError::Db)?;
    let view = maintenance::inspect_in_tx(&mut tx).await;
    match view {
        Ok(view) => {
            tx.commit().await.map_err(MaintenanceError::Db)?;
            Ok(view)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(MaintenanceError::Db(error))
        }
    }
}

async fn validate_expectations_in_tx(
    conn: &mut PgConnection,
    boundary: &QuietBoundary,
    purpose: BoundaryPurpose,
) -> Result<Vec<QuietBlocker>, MaintenanceError> {
    let mut blockers = Vec::new();
    for expectation in &boundary.expectations {
        let reply = &expectation.reply;
        if !reply_matches_boundary(reply, expectation, boundary) {
            blockers.push(QuietBlocker::EvidenceChanged {
                machine_id: expectation.machine_id,
            });
            continue;
        }
        if !worker_version_matches(
            boundary.expected_worker_version.as_deref(),
            boundary.owner.carrier_id,
            expectation.machine_id,
            &reply.worker_version,
        ) {
            blockers.push(QuietBlocker::WorkerVersionMismatch {
                machine_id: expectation.machine_id,
            });
            continue;
        }
        if purpose.requires_closed_proof() {
            if purpose.requires_current_fence_generations()
                && (reply.fence_process_generation != reply.process_generation
                    || reply.fence_lease_generation != reply.lease_generation)
            {
                blockers.push(QuietBlocker::GenerationMismatch {
                    machine_id: expectation.machine_id,
                });
                continue;
            }
            if reply.code != CODE_OK {
                blockers.push(QuietBlocker::WorkerNotQuiet {
                    machine_id: expectation.machine_id,
                    reason: "error_code",
                });
                continue;
            }
            if purpose == BoundaryPurpose::ReconcileHeld {
                if !reconcile_reply_is_ready(reply) {
                    blockers.push(QuietBlocker::WorkerNotQuiet {
                        machine_id: expectation.machine_id,
                        reason: "pending_evidence",
                    });
                    continue;
                }
            } else {
                if reply.state != JobQuietFenceState::Closed as i32 {
                    blockers.push(QuietBlocker::WorkerNotQuiet {
                        machine_id: expectation.machine_id,
                        reason: "not_closed",
                    });
                    continue;
                }
                if reply.drain != JobQuietDrainState::Drained as i32 {
                    blockers.push(QuietBlocker::WorkerNotQuiet {
                        machine_id: expectation.machine_id,
                        reason: "not_drained",
                    });
                    continue;
                }
                if !quiet_reply_is_ready(reply) {
                    blockers.push(QuietBlocker::WorkerNotQuiet {
                        machine_id: expectation.machine_id,
                        reason: "pending_evidence",
                    });
                    continue;
                }
            }
            if let Some(blocker) = journal_boundary(
                conn,
                expectation.machine_id,
                expectation.journal_id,
                reply.cj_last_seq,
            )
            .await
            .map_err(MaintenanceError::Db)?
            {
                blockers.push(blocker);
            }
        } else if reply.code != CODE_OK
            || reply.state != JobQuietFenceState::Open as i32
            || reply.drain != JobQuietDrainState::Open as i32
            || (purpose == BoundaryPurpose::Release
                && (reply.fence_process_generation != reply.process_generation
                    || reply.fence_lease_generation != reply.lease_generation))
        {
            blockers.push(QuietBlocker::WorkerNotQuiet {
                machine_id: expectation.machine_id,
                reason: "not_released",
            });
        }
    }
    Ok(blockers)
}

async fn validate_boundary_snapshot(
    pool: &PgPool,
    boundary: &QuietBoundary,
    purpose: BoundaryPurpose,
) -> Result<Vec<QuietBlocker>, MaintenanceError> {
    let mut tx = crate::db::begin_with(pool, READ_SNAPSHOT)
        .await
        .map_err(MaintenanceError::Db)?;
    let result: Result<Vec<QuietBlocker>, MaintenanceError> = async {
        let Some(view) = maintenance::inspect_in_tx(&mut tx)
            .await
            .map_err(MaintenanceError::Db)?
        else {
            return Ok(vec![QuietBlocker::NoActiveFence]);
        };
        let blockers = boundary_view_blockers(&view, boundary, purpose);
        if !blockers.is_empty() {
            return Ok(blockers);
        }
        validate_expectations_in_tx(&mut tx, boundary, purpose).await
    }
    .await;
    match result {
        Ok(blockers) => {
            tx.commit().await.map_err(MaintenanceError::Db)?;
            Ok(blockers)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

async fn validate_boundary(
    pool: &PgPool,
    registry: &Registry,
    boundary: &QuietBoundary,
    purpose: BoundaryPurpose,
) -> Result<Vec<QuietBlocker>, MaintenanceError> {
    let blockers = validate_boundary_snapshot(pool, boundary, purpose).await?;
    if !blockers.is_empty() {
        return Ok(blockers);
    }
    // Свежая финальная сверка после чтения журналов: изменения запрета или
    // журналов во время проверки не маскируются старым снимком.
    let blockers = validate_boundary_snapshot(pool, boundary, purpose).await?;
    if !blockers.is_empty() {
        return Ok(blockers);
    }
    let checks: Vec<QuietMemberCheck> = boundary
        .expectations
        .iter()
        .map(|expectation| QuietMemberCheck {
            machine_id: expectation.machine_id,
            connection_id: expectation.connection_id,
            process_generation: expectation.process_generation.clone(),
            lease_generation: expectation.lease_generation.clone(),
            journal_id: expectation.journal_id,
            reply: purpose
                .requires_closed_proof()
                .then(|| expectation.reply.clone()),
        })
        .collect();
    // Последняя проверка всех участников — один синхронный захват реестра без
    // последующих await: обрыв, замена или новая попытка уже не проскочат.
    if let Some(machine_id) =
        registry.quiet_members_current(&checks, purpose.requires_closed_proof())
    {
        return Ok(vec![QuietBlocker::EvidenceChanged { machine_id }]);
    }
    Ok(Vec::new())
}

struct ProbeGuard {
    registry: Registry,
    touched: Vec<(Uuid, Uuid, String)>,
    armed: bool,
}

impl ProbeGuard {
    fn new(registry: &Registry) -> Self {
        Self {
            registry: registry.clone(),
            touched: Vec::new(),
            armed: true,
        }
    }

    fn track(&mut self, machine_id: Uuid, connection_id: Uuid, request_id: String) {
        self.touched.push((machine_id, connection_id, request_id));
    }

    fn disarm(&mut self) {
        self.armed = false;
        self.touched.clear();
    }
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for (machine_id, connection_id, request_id) in &self.touched {
            self.registry
                .cancel_quiet_request(*machine_id, *connection_id, request_id);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeProof {
    PreHandoffAbort,
    Reconcile,
}

async fn probe(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
    action: JobQuietAction,
    proof_kind: ProbeProof,
    expected_worker_version: Option<&str>,
) -> Result<QuietReadiness, MaintenanceError> {
    let Some(view) = load_view(pool).await? else {
        return Ok(QuietReadiness {
            ready: false,
            blockers: vec![QuietBlocker::NoActiveFence],
            token: None,
        });
    };
    let purpose = match (action, proof_kind) {
        (JobQuietAction::Reconcile, _) => BoundaryPurpose::ReconcileHeld,
        (JobQuietAction::Release, ProbeProof::Reconcile) => BoundaryPurpose::ReconcileRelease,
        (JobQuietAction::Release, ProbeProof::PreHandoffAbort) => BoundaryPurpose::Release,
        _ => BoundaryPurpose::HeldQuiet,
    };
    let members: Vec<(Uuid, i64)> = {
        let mut sorted = view.members.clone();
        sorted.sort_by_key(|member| member.machine_id);
        sorted
            .iter()
            .map(|member| (member.machine_id, member.admission_generation))
            .collect()
    };
    let initial_boundary = QuietBoundary {
        owner: (*owner).clone(),
        restore_generation: view.restore_generation,
        scope_digest: view.scope_digest.clone(),
        members: members.clone(),
        expectations: Vec::new(),
        expected_worker_version: expected_worker_version.map(str::to_owned),
    };
    let mut blockers = boundary_view_blockers(&view, &initial_boundary, purpose);
    let begin_with_work_only = action == JobQuietAction::Begin
        && !blockers.is_empty()
        && blockers.iter().all(|blocker| {
            matches!(
                blocker,
                QuietBlocker::UnresolvedAttempts { .. } | QuietBlocker::PendingStarts { .. }
            )
        });
    if !blockers.is_empty() && !begin_with_work_only {
        return Ok(QuietReadiness {
            ready: false,
            blockers,
            token: None,
        });
    }
    let scope_hex = job_quiet::scope_digest_hex(&view.scope_digest);
    let mut members_sorted = view.members.clone();
    members_sorted.sort_by_key(|member| member.machine_id);
    let mut evidence = Vec::new();
    let mut guard = ProbeGuard::new(registry);
    for member in &members_sorted {
        let peer = match registry.quiet_peer(member.machine_id) {
            Ok(peer) => peer,
            Err(QuietPeerError::NoSession) => {
                blockers.push(QuietBlocker::MissingSession {
                    machine_id: member.machine_id,
                });
                continue;
            }
            Err(QuietPeerError::CapabilityMissing) => {
                blockers.push(QuietBlocker::MissingCapability {
                    machine_id: member.machine_id,
                });
                continue;
            }
            Err(QuietPeerError::MissingAnnouncement) => {
                blockers.push(QuietBlocker::MissingAnnouncement {
                    machine_id: member.machine_id,
                });
                continue;
            }
        };
        // Команда могла остаться в пути или в очереди воркера без каталога
        // попытки. До факта допуска BEGIN на этой машине обогнал бы старт.
        // Остальные участники закрываются сразу, блокер работы уже учтён.
        if action == JobQuietAction::Begin
            && view.attempts.iter().any(|attempt| {
                attempt.machine_id == member.machine_id
                    && !attempt.resolved
                    && attempt.job_state_snapshot == "dispatched"
                    && attempt.issue != maintenance::AttemptKind::PendingUndeliveredStart
                    && !matches!(
                        attempt.current_job_state.as_deref(),
                        Some("waiting_lease" | "running" | "collecting")
                    )
            })
        {
            continue;
        }
        let request = JobQuietRequest {
            request_id: Uuid::now_v7().to_string(),
            challenge: Uuid::now_v7().to_string(),
            action: action as i32,
            installation_id: view.owner.installation_id.to_string(),
            machine_id: member.machine_id.to_string(),
            restore_generation: view.restore_generation.to_string(),
            operation_id: view.owner.operation_id.to_string(),
            round: u64::try_from(view.owner.round).unwrap_or(0),
            admission_generation: member.admission_generation,
            connection_id: peer.connection_id.to_string(),
            process_generation: peer.process_generation.clone(),
            lease_generation: peer.lease_generation.clone(),
            release_proof: if action == JobQuietAction::Release {
                match proof_kind {
                    ProbeProof::PreHandoffAbort => job_quiet::release_proof(&view.scope_digest),
                    ProbeProof::Reconcile => job_quiet::reconcile_release_proof(&view.scope_digest),
                }
            } else {
                String::new()
            },
            scope_digest: scope_hex.clone(),
        };
        let receiver = match registry.send_quiet_request(
            member.machine_id,
            peer.connection_id,
            request.clone(),
        ) {
            Ok(receiver) => receiver,
            Err(QuietSendError::NoSession) => {
                blockers.push(QuietBlocker::MissingSession {
                    machine_id: member.machine_id,
                });
                continue;
            }
            Err(QuietSendError::CapabilityMissing) => {
                blockers.push(QuietBlocker::MissingCapability {
                    machine_id: member.machine_id,
                });
                continue;
            }
            Err(QuietSendError::MissingAnnouncement) => {
                blockers.push(QuietBlocker::MissingAnnouncement {
                    machine_id: member.machine_id,
                });
                continue;
            }
            Err(QuietSendError::Busy | QuietSendError::Closed | QuietSendError::Full) => {
                blockers.push(QuietBlocker::RequestFailed {
                    machine_id: member.machine_id,
                    reason: "unavailable",
                });
                continue;
            }
        };
        guard.track(
            member.machine_id,
            peer.connection_id,
            request.request_id.clone(),
        );
        let reply = tokio::time::timeout(REPLY_TIMEOUT, receiver).await;
        let reply = match reply {
            Ok(Ok(Ok(reply))) => reply,
            Ok(Ok(Err(reason))) => {
                blockers.push(QuietBlocker::WorkerReplyRejected {
                    machine_id: member.machine_id,
                    reason,
                });
                continue;
            }
            Ok(Err(_)) => {
                blockers.push(QuietBlocker::RequestFailed {
                    machine_id: member.machine_id,
                    reason: "disconnected",
                });
                continue;
            }
            Err(_) => {
                registry.cancel_quiet_request(
                    member.machine_id,
                    peer.connection_id,
                    &request.request_id,
                );
                blockers.push(QuietBlocker::RequestFailed {
                    machine_id: member.machine_id,
                    reason: "timeout",
                });
                continue;
            }
        };
        if !job_quiet::valid_reply(&reply) {
            blockers.push(QuietBlocker::WorkerReplyRejected {
                machine_id: member.machine_id,
                reason: "malformed",
            });
            continue;
        }
        let binding = reply.request_id == request.request_id
            && reply.challenge == request.challenge
            && reply.installation_id == request.installation_id
            && reply.machine_id == request.machine_id
            && reply.restore_generation == request.restore_generation
            && reply.operation_id == request.operation_id
            && reply.round == request.round
            && reply.admission_generation == request.admission_generation
            && reply.connection_id == request.connection_id
            && reply.process_generation == request.process_generation
            && reply.lease_generation == request.lease_generation
            && reply.scope_digest == request.scope_digest
            && reply.cj_journal_id == peer.journal_id.to_string();
        if !binding {
            blockers.push(QuietBlocker::WorkerReplyRejected {
                machine_id: member.machine_id,
                reason: "binding_mismatch",
            });
            continue;
        }
        if !worker_version_matches(
            expected_worker_version,
            owner.carrier_id,
            member.machine_id,
            &reply.worker_version,
        ) {
            blockers.push(QuietBlocker::WorkerVersionMismatch {
                machine_id: member.machine_id,
            });
            continue;
        }
        evidence.push(QuietExpectation {
            machine_id: member.machine_id,
            connection_id: peer.connection_id,
            process_generation: peer.process_generation.clone(),
            lease_generation: peer.lease_generation.clone(),
            journal_id: peer.journal_id,
            reply,
        });
    }
    if !blockers.is_empty() {
        return Ok(QuietReadiness {
            ready: false,
            blockers,
            token: None,
        });
    }
    let boundary = QuietBoundary {
        owner: (*owner).clone(),
        restore_generation: view.restore_generation,
        scope_digest: view.scope_digest.clone(),
        members,
        expectations: evidence,
        expected_worker_version: expected_worker_version.map(str::to_owned),
    };
    blockers = validate_boundary(pool, registry, &boundary, purpose).await?;
    if !blockers.is_empty() {
        return Ok(QuietReadiness {
            ready: false,
            blockers,
            token: None,
        });
    }
    if matches!(action, JobQuietAction::Release | JobQuietAction::Reconcile) {
        guard.disarm();
        return Ok(QuietReadiness {
            ready: true,
            blockers: Vec::new(),
            token: None,
        });
    }
    let token = VerifiedQuiet {
        owner: (*owner).clone(),
        restore_generation: view.restore_generation,
        scope_digest: view.scope_digest,
        members: boundary
            .expectations
            .iter()
            .map(|expectation| VerifiedQuietMember {
                machine_id: expectation.machine_id,
                admission_generation: expectation.reply.admission_generation,
                reply: expectation.reply.clone(),
            })
            .collect(),
    };
    guard.disarm();
    Ok(QuietReadiness {
        ready: true,
        blockers: Vec::new(),
        token: Some(token),
    })
}

/// Закрыть допуск всех участников точного состава и получить живое доказательство.
pub async fn begin_worker_quiet(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
) -> Result<QuietReadiness, MaintenanceError> {
    probe(
        pool,
        registry,
        owner,
        JobQuietAction::Begin,
        ProbeProof::PreHandoffAbort,
        None,
    )
    .await
}

/// Свежий запрос состояния без изменения запрета; готовность считается только по
/// закрытому и слитому ответу с совпавшей границей журнала.
pub async fn check_worker_quiet(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
) -> Result<QuietReadiness, MaintenanceError> {
    probe(
        pool,
        registry,
        owner,
        JobQuietAction::Status,
        ProbeProof::PreHandoffAbort,
        None,
    )
    .await
}

/// Освободить допуск воркера только по доказанной отмене этого раунда до передачи.
pub async fn release_worker_after_abort(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
) -> Result<QuietRelease, MaintenanceError> {
    let readiness = probe(
        pool,
        registry,
        owner,
        JobQuietAction::Release,
        ProbeProof::PreHandoffAbort,
        None,
    )
    .await?;
    Ok(QuietRelease {
        released: readiness.ready,
        blockers: readiness.blockers,
    })
}

/// Свежая проверка живых участников после намерения передачи: точный связанный
/// запрет, отсутствие незавершённой работы и совпадающая версия воркера. Переживает
/// законный рестарт процесса и аренды, не принимая старые доказательства сессии.
pub async fn verify_reconciled_worker_quiet(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
    expected_worker_version: &str,
) -> Result<QuietReadiness, MaintenanceError> {
    probe(
        pool,
        registry,
        owner,
        JobQuietAction::Reconcile,
        ProbeProof::Reconcile,
        Some(expected_worker_version),
    )
    .await
}

/// Освободить точные запреты участников после подтверждённой сверки, отдельным
/// доказательством `post_handoff_reconcile`; состояния `aborted` не требуется.
pub async fn release_worker_after_reconcile(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
    expected_worker_version: &str,
) -> Result<QuietRelease, MaintenanceError> {
    let readiness = probe(
        pool,
        registry,
        owner,
        JobQuietAction::Release,
        ProbeProof::Reconcile,
        Some(expected_worker_version),
    )
    .await?;
    Ok(QuietRelease {
        released: readiness.ready,
        blockers: readiness.blockers,
    })
}

/// Повторная проверка ранее выданного токена: доказательство должно всё ещё жить
/// в том же соединении, а состав, раунд и граница журнала — не измениться.
pub async fn verify_quiet_token(
    pool: &PgPool,
    registry: &Registry,
    token: &VerifiedQuiet,
) -> Result<bool, MaintenanceError> {
    let boundary = boundary_from_proof(token);
    let blockers = validate_boundary(pool, registry, &boundary, BoundaryPurpose::HeldQuiet).await?;
    Ok(blockers.is_empty())
}

pub(crate) async fn verify_quiet_proof_for_owner(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
    proof: &VerifiedQuiet,
) -> Result<Vec<QuietBlocker>, MaintenanceError> {
    if proof.owner != *owner {
        return Ok(vec![QuietBlocker::ScopeChanged {
            reason: "owner_mismatch".into(),
        }]);
    }
    let boundary = boundary_from_proof(proof);
    validate_boundary(pool, registry, &boundary, BoundaryPurpose::HeldQuiet).await
}

fn boundary_from_proof(token: &VerifiedQuiet) -> QuietBoundary {
    let mut members = token.members.clone();
    members.sort_by_key(|member| member.machine_id);
    QuietBoundary {
        owner: token.owner.clone(),
        restore_generation: token.restore_generation,
        scope_digest: token.scope_digest.clone(),
        members: members
            .iter()
            .map(|member| (member.machine_id, member.admission_generation))
            .collect(),
        expectations: members
            .iter()
            .map(|member| QuietExpectation {
                machine_id: member.machine_id,
                connection_id: Uuid::parse_str(&member.reply.connection_id).unwrap_or_default(),
                process_generation: member.reply.process_generation.clone(),
                lease_generation: member.reply.lease_generation.clone(),
                journal_id: Uuid::parse_str(&member.reply.cj_journal_id).unwrap_or_default(),
                reply: member.reply.clone(),
            })
            .collect(),
        expected_worker_version: None,
    }
}

/// Одноразовое решение на передачу установщику для точного удерживаемого раунда.
/// Создаётся только победившим переходом `held/none -> unknown` после повторной
/// проверки живой тишины; копировать, сериализовать и повторно использовать его нельзя.
#[derive(Debug)]
#[must_use = "handoff decision must be consumed before dispatching an update"]
pub struct HandoffDecision {
    owner: MaintenanceOwner,
    restore_generation: Uuid,
    scope_digest: Vec<u8>,
}

impl HandoffDecision {
    pub fn owner(&self) -> &MaintenanceOwner {
        &self.owner
    }

    pub fn restore_generation(&self) -> Uuid {
        self.restore_generation
    }

    pub fn scope_digest(&self) -> &[u8] {
        &self.scope_digest
    }
}

/// Причина отказа в одноразовом решении на передачу. Отказ не означает ни успеха,
/// ни права на повторную попытку без нового живого доказательства тишины.
#[derive(Debug, thiserror::Error)]
pub enum HandoffError {
    #[error(transparent)]
    Maintenance(#[from] MaintenanceError),
    #[error("quiet proof was not issued for the exact maintenance owner and scope")]
    StaleProof,
    #[error("maintenance quiet boundary is not satisfied: {0:?}")]
    Blocked(Vec<QuietBlocker>),
    #[error("handoff intent was already recorded for this maintenance round")]
    AlreadyConsumed,
    #[error("handoff intent committed but live quiet boundary no longer holds: {0:?}")]
    PostCommitInvalidated(Vec<QuietBlocker>),
}

impl From<sqlx::Error> for HandoffError {
    fn from(error: sqlx::Error) -> Self {
        Self::Maintenance(MaintenanceError::Db(error))
    }
}

/// Потребить одноразовое решение на передачу для точного удерживаемого раунда.
/// Сначала требует свежее живое доказательство тишины для того же владельца и области,
/// затем под общей очередью замков обслуживания переводит намерение из `held/none` в
/// `unknown`, требует единственного победителя и после коммита ещё раз проверяет
/// границу тишины свежим снимком базы и одним синхронным захватом реестра.
pub async fn consume_handoff_decision(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
    proof: &VerifiedQuiet,
) -> Result<HandoffDecision, HandoffError> {
    maintenance::validate_owner(owner)?;
    if proof.owner != *owner {
        return Err(HandoffError::StaleProof);
    }
    let boundary = boundary_from_proof(proof);
    let blockers = validate_boundary(pool, registry, &boundary, BoundaryPurpose::HeldQuiet).await?;
    if !blockers.is_empty() {
        return Err(HandoffError::Blocked(blockers));
    }
    let target_owner = owner.clone();
    let boundary_for_tx = boundary.clone();
    let registry_for_tx = registry.clone();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            maintenance::lock_maintenance(conn).await?;
            let Some((installation_id, _)) = maintenance::installation_in_tx(conn).await? else {
                return Err(HandoffError::from(MaintenanceError::InstallationMismatch));
            };
            if target_owner.installation_id != installation_id {
                return Err(HandoffError::from(MaintenanceError::InstallationMismatch));
            }
            let Some(pre_fence) =
                maintenance::fetch_fence_in_tx(conn, installation_id, target_owner.round).await?
            else {
                return Err(HandoffError::from(MaintenanceError::NotFound));
            };
            maintenance::verify_owner(&pre_fence, &target_owner)?;
            let mut stored_pre =
                maintenance::member_rows_in_tx(conn, installation_id, target_owner.round).await?;
            stored_pre.sort_by_key(|member| (member.machine_id, member.role.clone()));
            if stored_pre.is_empty()
                || !stored_pre
                    .iter()
                    .any(|member| member.machine_id == pre_fence.carrier_id)
            {
                return Err(HandoffError::from(MaintenanceError::ScopeMismatch));
            }
            let mut machine_ids: Vec<Uuid> =
                stored_pre.iter().map(|member| member.machine_id).collect();
            machine_ids.push(pre_fence.carrier_id);
            machine_ids.sort_unstable();
            machine_ids.dedup();
            for machine_id in &machine_ids {
                crate::inplace_jobs::lock_machine(conn, *machine_id).await?;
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
                    return Err(HandoffError::from(MaintenanceError::MembershipChanged));
                }
            }
            let Some((locked_installation, locked_restore)): Option<(Uuid, Uuid)> = sqlx::query_as(
                "select installation_id, restore_generation from installation
                      where singleton for share",
            )
            .fetch_optional(&mut *conn)
            .await?
            else {
                return Err(HandoffError::from(MaintenanceError::InstallationMismatch));
            };
            if locked_installation != installation_id
                || locked_installation != target_owner.installation_id
            {
                return Err(HandoffError::from(MaintenanceError::InstallationMismatch));
            }
            let Some(fence) =
                maintenance::lock_fence_in_tx(conn, installation_id, target_owner.round).await?
            else {
                return Err(HandoffError::from(MaintenanceError::NotFound));
            };
            maintenance::verify_owner(&fence, &target_owner)?;
            if fence.restore_generation != locked_restore {
                return Err(HandoffError::from(MaintenanceError::GenerationChanged));
            }
            if fence.handoff == "unknown" {
                return Err(HandoffError::AlreadyConsumed);
            }
            if fence.state != "held" {
                return Err(HandoffError::from(MaintenanceError::StaleRound));
            }
            if fence.handoff != "none" {
                return Err(HandoffError::AlreadyConsumed);
            }
            let mut stored =
                maintenance::member_rows_in_tx(conn, installation_id, target_owner.round).await?;
            stored.sort_by_key(|member| (member.machine_id, member.role.clone()));
            if stored != stored_pre {
                return Err(HandoffError::from(MaintenanceError::MembershipChanged));
            }
            let mut current = maintenance::membership_in_tx(conn, fence.carrier_id).await?;
            current.sort_by_key(|member| (member.machine_id, member.role.clone()));
            if current != stored || fence.scope_digest != maintenance::scope_digest(&current) {
                return Err(HandoffError::from(MaintenanceError::MembershipChanged));
            }
            let member_generations: Vec<(Uuid, i64)> = current
                .iter()
                .map(|member| (member.machine_id, member.admission_generation))
                .collect();
            if fence.restore_generation != boundary_for_tx.restore_generation
                || fence.scope_digest != boundary_for_tx.scope_digest
                || member_generations != boundary_for_tx.members
            {
                return Err(HandoffError::StaleProof);
            }
            let view = maintenance::build_view(conn, &fence).await?;
            let blockers =
                boundary_view_blockers(&view, &boundary_for_tx, BoundaryPurpose::HeldQuiet);
            if !blockers.is_empty() {
                return Err(HandoffError::Blocked(blockers));
            }
            let blockers =
                validate_expectations_in_tx(conn, &boundary_for_tx, BoundaryPurpose::HeldQuiet)
                    .await?;
            if !blockers.is_empty() {
                return Err(HandoffError::Blocked(blockers));
            }
            let checks: Vec<QuietMemberCheck> = boundary_for_tx
                .expectations
                .iter()
                .map(|expectation| QuietMemberCheck {
                    machine_id: expectation.machine_id,
                    connection_id: expectation.connection_id,
                    process_generation: expectation.process_generation.clone(),
                    lease_generation: expectation.lease_generation.clone(),
                    journal_id: expectation.journal_id,
                    reply: Some(expectation.reply.clone()),
                })
                .collect();
            if let Some(machine_id) = registry_for_tx.quiet_members_current(&checks, true) {
                return Err(HandoffError::Blocked(vec![QuietBlocker::EvidenceChanged {
                    machine_id,
                }]));
            }
            let changed = sqlx::query(
                "update maintenance_fences
                    set handoff='unknown', handoff_unknown_at=clock_timestamp(),
                        updated_at=clock_timestamp()
                  where installation_id=$1 and round=$2 and operation_id=$3
                    and coordinator_id=$4 and coordinator_generation=$5
                    and carrier_id=$6 and restore_generation=$7 and scope_digest=$8
                    and state='held' and handoff='none'",
            )
            .bind(installation_id)
            .bind(target_owner.round)
            .bind(target_owner.operation_id)
            .bind(target_owner.coordinator_id)
            .bind(target_owner.coordinator_generation)
            .bind(target_owner.carrier_id)
            .bind(fence.restore_generation)
            .bind(&fence.scope_digest)
            .execute(&mut *conn)
            .await?;
            if changed.rows_affected() != 1 {
                return Err(HandoffError::AlreadyConsumed);
            }
            Ok(())
        })
    })
    .await?;
    let blockers =
        validate_boundary(pool, registry, &boundary, BoundaryPurpose::HandoffCommitted).await?;
    if !blockers.is_empty() {
        return Err(HandoffError::PostCommitInvalidated(blockers));
    }
    Ok(HandoffDecision {
        owner: owner.clone(),
        restore_generation: boundary.restore_generation,
        scope_digest: boundary.scope_digest,
    })
}
