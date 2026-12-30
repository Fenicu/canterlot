//! Живой барьер тишины обслуживания: `job_quiet_v1` на Control, память доказательств
//! только в живом сеансе и проверка границы журнала и фактов задач в PostgreSQL.
//!
//! Модуль не выдаёт разрешение на передачу или установщик: он лишь возвращает
//! типизированный [`VerifiedQuiet`] для следующего координатора и закрывается при
//! любом расхождении состава, поколений, соединения или незавершённых записях.

use std::time::Duration;

use canterlot_proto::{
    job_quiet::{self, CODE_OK},
    worker::v1::{
        JobQuietAction, JobQuietDrainState, JobQuietFenceState, JobQuietReply, JobQuietRequest,
    },
};
use sqlx::PgPool;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::{
    maintenance::{self, HandoffState, MaintenanceError, MaintenanceOwner, MaintenanceState},
    session::Registry,
};

pub use canterlot_proto::job_quiet::CAPABILITY_JOB_QUIET_V1 as CAPABILITY;
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

/// Приватное живое свидетельство соединения: объявление поколений из Hello и
/// текущая граница журнала. Хранится только в памяти записи реестра.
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
    waiter: oneshot::Sender<Result<JobQuietReply, &'static str>>,
}

#[derive(Clone, Debug)]
pub(crate) struct QuietPeer {
    pub connection_id: Uuid,
    pub journal_id: Uuid,
    pub process_generation: String,
    pub lease_generation: String,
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
        waiter: oneshot::Sender<Result<JobQuietReply, &'static str>>,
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
        if quiet_reply_is_ready(reply) {
            self.proof = Some(reply.clone());
        } else {
            self.proof = None;
        }
        let _ = pending.waiter.send(Ok(reply.clone()));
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

fn quiet_reply_is_ready(reply: &JobQuietReply) -> bool {
    reply.code == CODE_OK
        && reply.state == JobQuietFenceState::Closed as i32
        && reply.drain == JobQuietDrainState::Drained as i32
        && reply.pending_jobs == 0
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuietBlocker {
    NoActiveFence,
    FenceNotHeld,
    HandoffUnknown,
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

fn owner_matches(view: &maintenance::MaintenanceView, owner: &MaintenanceOwner) -> bool {
    view.owner.installation_id == owner.installation_id
        && view.owner.operation_id == owner.operation_id
        && view.owner.round == owner.round
        && view.owner.coordinator_id == owner.coordinator_id
        && view.owner.coordinator_generation == owner.coordinator_generation
        && view.owner.carrier_id == owner.carrier_id
}

async fn load_view(
    pool: &PgPool,
    owner: &MaintenanceOwner,
) -> Result<Option<(maintenance::MaintenanceView, Vec<QuietBlocker>)>, MaintenanceError> {
    let Some(view) = maintenance::inspect(pool).await? else {
        return Ok(None);
    };
    let mut blockers = Vec::new();
    if !owner_matches(&view, owner) {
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
    Ok(Some((view, blockers)))
}

async fn journal_state(
    pool: &PgPool,
    machine_id: Uuid,
    journal_id: Uuid,
) -> Result<(Option<u64>, bool), sqlx::Error> {
    let committed: Option<i64> = sqlx::query_scalar(
        "select committed_seq from journal_cursors where machine_id=$1 and journal_id=$2",
    )
    .bind(machine_id)
    .bind(journal_id)
    .fetch_optional(pool)
    .await?;
    let stopped: bool = sqlx::query_scalar(
        "select exists(select 1 from journal_stops where machine_id=$1 and journal_id=$2)",
    )
    .bind(machine_id)
    .bind(journal_id)
    .fetch_one(pool)
    .await?;
    Ok((
        committed.and_then(|value| u64::try_from(value).ok()),
        stopped,
    ))
}

async fn probe(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
    action: JobQuietAction,
) -> Result<(QuietReadiness, Vec<(Uuid, JobQuietReply)>), MaintenanceError> {
    let Some((view, mut blockers)) = load_view(pool, owner).await? else {
        return Ok((
            QuietReadiness {
                ready: false,
                blockers: vec![QuietBlocker::NoActiveFence],
                token: None,
            },
            Vec::new(),
        ));
    };
    if view.handoff == HandoffState::Unknown {
        blockers.push(QuietBlocker::HandoffUnknown);
    }
    match action {
        JobQuietAction::Release => {
            if view.state != MaintenanceState::Aborted {
                blockers.push(QuietBlocker::NotAborted);
            }
        }
        _ => {
            if view.state != MaintenanceState::Held {
                blockers.push(QuietBlocker::FenceNotHeld);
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
    if !blockers.is_empty() {
        return Ok((
            QuietReadiness {
                ready: false,
                blockers,
                token: None,
            },
            Vec::new(),
        ));
    }
    let mut members = view.members.clone();
    members.sort_by_key(|member| member.machine_id);
    let mut evidence = Vec::new();
    for member in &members {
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
                job_quiet::release_proof(&view.scope_digest)
            } else {
                String::new()
            },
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
            && reply.cj_journal_id == peer.journal_id.to_string();
        if !binding {
            blockers.push(QuietBlocker::WorkerReplyRejected {
                machine_id: member.machine_id,
                reason: "binding_mismatch",
            });
            continue;
        }
        if action == JobQuietAction::Release {
            let released = reply.code == CODE_OK && reply.state == JobQuietFenceState::Open as i32;
            if !released {
                blockers.push(QuietBlocker::WorkerNotQuiet {
                    machine_id: member.machine_id,
                    reason: "not_released",
                });
                continue;
            }
            evidence.push((member.machine_id, reply));
            continue;
        }
        if reply.fence_process_generation != reply.process_generation
            || reply.fence_lease_generation != reply.lease_generation
        {
            blockers.push(QuietBlocker::GenerationMismatch {
                machine_id: member.machine_id,
            });
            continue;
        }
        if reply.code != CODE_OK {
            blockers.push(QuietBlocker::WorkerNotQuiet {
                machine_id: member.machine_id,
                reason: "error_code",
            });
            continue;
        }
        if reply.state != JobQuietFenceState::Closed as i32 {
            blockers.push(QuietBlocker::WorkerNotQuiet {
                machine_id: member.machine_id,
                reason: "not_closed",
            });
            continue;
        }
        if reply.drain != JobQuietDrainState::Drained as i32 {
            blockers.push(QuietBlocker::WorkerNotQuiet {
                machine_id: member.machine_id,
                reason: "not_drained",
            });
            continue;
        }
        if !quiet_reply_is_ready(&reply) {
            blockers.push(QuietBlocker::WorkerNotQuiet {
                machine_id: member.machine_id,
                reason: "pending_evidence",
            });
            continue;
        }
        let (committed, stopped) = journal_state(pool, member.machine_id, peer.journal_id).await?;
        if stopped {
            blockers.push(QuietBlocker::JournalStopped {
                machine_id: member.machine_id,
            });
            continue;
        }
        let committed = committed.or((reply.cj_last_seq == 0).then_some(0));
        if committed != Some(reply.cj_last_seq) {
            blockers.push(QuietBlocker::JournalNotCommitted {
                machine_id: member.machine_id,
                local: reply.cj_last_seq,
                committed,
            });
            continue;
        }
        evidence.push((member.machine_id, reply));
    }
    if blockers.is_empty() {
        let Some((after, after_blockers)) = load_view(pool, owner).await? else {
            return Ok((
                QuietReadiness {
                    ready: false,
                    blockers: vec![QuietBlocker::NoActiveFence],
                    token: None,
                },
                Vec::new(),
            ));
        };
        if !after_blockers.is_empty() {
            blockers.extend(after_blockers);
        } else if action == JobQuietAction::Release {
            if after.handoff != HandoffState::None {
                blockers.push(QuietBlocker::HandoffUnknown);
            } else if after.state != MaintenanceState::Aborted {
                blockers.push(QuietBlocker::NotAborted);
            } else if after.scope_digest != view.scope_digest {
                blockers.push(QuietBlocker::ScopeChanged {
                    reason: "changed_during_probe".into(),
                });
            }
        } else if after.state != MaintenanceState::Held
            || after.handoff != HandoffState::None
            || after.unresolved_attempts > 0
            || after.pending_undelivered_starts > 0
            || after.scope_digest != view.scope_digest
        {
            blockers.push(QuietBlocker::ScopeChanged {
                reason: "changed_during_probe".into(),
            });
        }
    }
    if action == JobQuietAction::Release {
        return Ok((
            QuietReadiness {
                ready: blockers.is_empty(),
                blockers,
                token: None,
            },
            evidence,
        ));
    }
    if blockers.is_empty() && evidence.len() == members.len() {
        let verified_members = members
            .iter()
            .map(|member| {
                let (_, reply) = evidence
                    .iter()
                    .find(|(machine, _)| *machine == member.machine_id)
                    .expect("member evidence");
                VerifiedQuietMember {
                    machine_id: member.machine_id,
                    admission_generation: member.admission_generation,
                    reply: reply.clone(),
                }
            })
            .collect();
        return Ok((
            QuietReadiness {
                ready: true,
                blockers: Vec::new(),
                token: Some(VerifiedQuiet {
                    owner: (*owner).clone(),
                    scope_digest: view.scope_digest,
                    members: verified_members,
                }),
            },
            evidence,
        ));
    }
    Ok((
        QuietReadiness {
            ready: false,
            blockers,
            token: None,
        },
        evidence,
    ))
}

/// Закрыть допуск всех участников точного состава и получить живое доказательство.
pub async fn begin_worker_quiet(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
) -> Result<QuietReadiness, MaintenanceError> {
    Ok(probe(pool, registry, owner, JobQuietAction::Begin).await?.0)
}

/// Свежий запрос состояния без изменения запрета; готовность считается только по
/// закрытому и слитому ответу с совпавшей границей журнала.
pub async fn check_worker_quiet(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
) -> Result<QuietReadiness, MaintenanceError> {
    Ok(probe(pool, registry, owner, JobQuietAction::Status)
        .await?
        .0)
}

/// Освободить допуск воркера только по доказанной отмене этого раунда до передачи.
pub async fn release_worker_after_abort(
    pool: &PgPool,
    registry: &Registry,
    owner: &MaintenanceOwner,
) -> Result<QuietRelease, MaintenanceError> {
    let readiness = probe(pool, registry, owner, JobQuietAction::Release)
        .await?
        .0;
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
    let Some(view) = maintenance::inspect(pool).await? else {
        return Ok(false);
    };
    if !owner_matches(&view, &token.owner)
        || view.state != MaintenanceState::Held
        || view.handoff != HandoffState::None
        || view.scope_changed
        || view.unresolved_attempts > 0
        || view.pending_undelivered_starts > 0
        || view.scope_digest != token.scope_digest
        || view.members.len() != token.members.len()
    {
        return Ok(false);
    }
    let mut members = view.members.clone();
    members.sort_by_key(|member| member.machine_id);
    for (member, proof) in members.iter().zip(token.members.iter()) {
        if member.machine_id != proof.machine_id
            || member.admission_generation != proof.admission_generation
        {
            return Ok(false);
        }
        if !registry.quiet_proof_matches(member.machine_id, &proof.reply) {
            return Ok(false);
        }
        let journal = match Uuid::parse_str(&proof.reply.cj_journal_id) {
            Ok(id) => id,
            Err(_) => return Ok(false),
        };
        let (committed, stopped) = journal_state(pool, member.machine_id, journal).await?;
        if stopped || committed != Some(proof.reply.cj_last_seq) {
            return Ok(false);
        }
    }
    Ok(true)
}
