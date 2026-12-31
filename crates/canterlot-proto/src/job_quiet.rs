//! Согласование и структурная проверка `job_quiet_v1`.
//!
//! Возможность действует только на управляющем потоке и только когда воркер
//! предложил её в `Hello`, а хаб согласовал в `Accepted`. Проверки здесь общие
//! для обеих сторон: ни одна сторона не доверяет чужим идентификаторам вместо
//! привязки канала и точного раунда обслуживания.

use std::fmt::Write as _;

use crate::go_declarations::canonical_uuid;
use crate::worker::v1::{
    JobQuietAction, JobQuietAnnouncement, JobQuietDrainState, JobQuietFenceState,
    JobQuietOutstandingAttempt, JobQuietReply, JobQuietRequest,
};

pub const CAPABILITY_JOB_QUIET_V1: &str = "job_quiet_v1";
pub const MAX_ID_BYTES: usize = 64;
pub const MAX_CODE_BYTES: usize = 32;
pub const MAX_OUTSTANDING: usize = 256;
pub const MAX_REPORTED_COUNT: u32 = 4096;
pub const RELEASE_PROOF_PREFIX: &str = "pre_handoff_abort:";
pub const RECONCILE_RELEASE_PROOF_PREFIX: &str = "post_handoff_reconcile:";

pub const CODE_OK: &str = "ok";
pub const CODE_BAD_REQUEST: &str = "bad_request";
pub const CODE_BAD_BINDING: &str = "bad_binding";
pub const CODE_PROOF_REQUIRED: &str = "proof_required";
pub const CODE_STALE: &str = "stale";
pub const CODE_NOT_CLOSED: &str = "not_closed";
pub const CODE_CORRUPT: &str = "corrupt";
pub const CODE_IO: &str = "io";
pub const CODE_BUSY: &str = "busy";
pub const CODE_TIMEOUT: &str = "timeout";
pub const CODE_OVERFLOW: &str = "overflow";
pub const CODE_UNAVAILABLE: &str = "unavailable";

pub fn offered(capabilities: &[String]) -> bool {
    capabilities
        .iter()
        .any(|capability| capability == CAPABILITY_JOB_QUIET_V1)
}

pub fn negotiated(offered: &[String], accepted: &[String]) -> bool {
    offered.contains(&CAPABILITY_JOB_QUIET_V1.to_owned())
        && accepted.contains(&CAPABILITY_JOB_QUIET_V1.to_owned())
}

fn valid_uuid(raw: &str) -> bool {
    raw.len() <= MAX_ID_BYTES && canonical_uuid(raw)
}

pub fn valid_announcement(announcement: &JobQuietAnnouncement) -> bool {
    valid_uuid(&announcement.process_generation) && valid_uuid(&announcement.lease_generation)
}

pub fn scope_digest_hex(scope: &[u8]) -> String {
    let mut hex = String::with_capacity(scope.len() * 2);
    for byte in scope {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub fn valid_scope_digest(scope: &str) -> bool {
    scope.len() == 64
        && scope
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn release_proof(scope_digest: &[u8]) -> String {
    format!("{RELEASE_PROOF_PREFIX}{}", scope_digest_hex(scope_digest))
}

pub fn reconcile_release_proof(scope_digest: &[u8]) -> String {
    format!(
        "{RECONCILE_RELEASE_PROOF_PREFIX}{}",
        scope_digest_hex(scope_digest)
    )
}

pub fn valid_release_proof(proof: &str) -> bool {
    let Some(hex) = proof.strip_prefix(RELEASE_PROOF_PREFIX) else {
        return false;
    };
    valid_scope_digest(hex)
}

pub fn valid_reconcile_release_proof(proof: &str) -> bool {
    let Some(hex) = proof.strip_prefix(RECONCILE_RELEASE_PROOF_PREFIX) else {
        return false;
    };
    valid_scope_digest(hex)
}

pub fn valid_any_release_proof(proof: &str) -> bool {
    valid_release_proof(proof) || valid_reconcile_release_proof(proof)
}

pub fn release_proof_matches_scope(proof: &str, scope_digest: &str) -> bool {
    valid_scope_digest(scope_digest) && proof == format!("{RELEASE_PROOF_PREFIX}{scope_digest}")
}

pub fn reconcile_release_proof_matches_scope(proof: &str, scope_digest: &str) -> bool {
    valid_scope_digest(scope_digest)
        && proof == format!("{RECONCILE_RELEASE_PROOF_PREFIX}{scope_digest}")
}

pub fn any_release_proof_matches_scope(proof: &str, scope_digest: &str) -> bool {
    release_proof_matches_scope(proof, scope_digest)
        || reconcile_release_proof_matches_scope(proof, scope_digest)
}

pub fn valid_request(request: &JobQuietRequest) -> bool {
    let Ok(action) = JobQuietAction::try_from(request.action) else {
        return false;
    };
    if action == JobQuietAction::Unspecified {
        return false;
    }
    if request.round == 0 || request.admission_generation < 0 {
        return false;
    }
    if !valid_scope_digest(&request.scope_digest) {
        return false;
    }
    if !valid_uuid(&request.request_id)
        || !valid_uuid(&request.challenge)
        || !valid_uuid(&request.installation_id)
        || !valid_uuid(&request.machine_id)
        || !valid_uuid(&request.restore_generation)
        || !valid_uuid(&request.operation_id)
        || !valid_uuid(&request.connection_id)
        || !valid_uuid(&request.process_generation)
        || !valid_uuid(&request.lease_generation)
    {
        return false;
    }
    match action {
        JobQuietAction::Release => valid_any_release_proof(&request.release_proof),
        _ => request.release_proof.is_empty(),
    }
}

fn valid_outstanding(item: &JobQuietOutstandingAttempt) -> bool {
    item.attempt > 0
        && item.dispatch_attempt > 0
        && valid_uuid(&item.job_id)
        && valid_uuid(&item.command_id)
        && matches!(item.lease.as_str(), "none" | "build" | "gate")
}

fn valid_code(code: &str) -> bool {
    code.len() <= MAX_CODE_BYTES
        && matches!(
            code,
            CODE_OK
                | CODE_BAD_REQUEST
                | CODE_BAD_BINDING
                | CODE_PROOF_REQUIRED
                | CODE_STALE
                | CODE_NOT_CLOSED
                | CODE_CORRUPT
                | CODE_IO
                | CODE_BUSY
                | CODE_TIMEOUT
                | CODE_OVERFLOW
                | CODE_UNAVAILABLE
        )
}

pub fn valid_reply(reply: &JobQuietReply) -> bool {
    let Ok(state) = JobQuietFenceState::try_from(reply.state) else {
        return false;
    };
    let Ok(drain) = JobQuietDrainState::try_from(reply.drain) else {
        return false;
    };
    if state == JobQuietFenceState::Unspecified || drain == JobQuietDrainState::Unspecified {
        return false;
    }
    if reply.round == 0 || reply.admission_generation < 0 {
        return false;
    }
    if !valid_scope_digest(&reply.scope_digest) {
        return false;
    }
    if !valid_uuid(&reply.request_id)
        || !valid_uuid(&reply.challenge)
        || !valid_uuid(&reply.installation_id)
        || !valid_uuid(&reply.machine_id)
        || !valid_uuid(&reply.restore_generation)
        || !valid_uuid(&reply.operation_id)
        || !valid_uuid(&reply.connection_id)
        || !valid_uuid(&reply.process_generation)
        || !valid_uuid(&reply.lease_generation)
        || !valid_uuid(&reply.fence_process_generation)
        || !valid_uuid(&reply.fence_lease_generation)
        || !valid_uuid(&reply.cj_journal_id)
    {
        return false;
    }
    if !valid_code(&reply.code) {
        return false;
    }
    if reply.worker_version.len() > MAX_ID_BYTES
        || !reply
            .worker_version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+' | b'_'))
    {
        return false;
    }
    for count in [
        reply.pending_jobs,
        reply.unknown_jobs,
        reply.pending_leases,
        reply.pending_fallbacks,
        reply.cj_pending_batches,
        reply.pending_results,
        reply.pending_fact_writes,
        reply.pending_uploads,
        reply.tracked_jobs,
        reply.uploading_jobs,
    ] {
        if count > MAX_REPORTED_COUNT {
            return false;
        }
    }
    if reply.outstanding.len() > MAX_OUTSTANDING || !reply.outstanding.iter().all(valid_outstanding)
    {
        return false;
    }
    if drain == JobQuietDrainState::Drained
        && (reply.pending_jobs != 0
            || reply.unknown_jobs != 0
            || reply.pending_leases != 0
            || reply.pending_fallbacks != 0
            || !reply.outstanding.is_empty())
    {
        return false;
    }
    true
}
