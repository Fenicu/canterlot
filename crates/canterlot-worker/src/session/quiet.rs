//! Обработка `job_quiet_v1` на воркере. Блокирующие проверки запрета и обход
//! каталога попыток уходят в `spawn_blocking` под общим ограниченным сроком;
//! управляющий цикл, heartbeat и отмена продолжаются, пока идёт оценка.

use std::{sync::Arc, time::Duration};

use canterlot_proto::{
    job_quiet::{
        self, CODE_BAD_BINDING, CODE_BAD_REQUEST, CODE_CORRUPT, CODE_IO, CODE_OK, CODE_OVERFLOW,
        CODE_PROOF_REQUIRED, CODE_STALE, CODE_TIMEOUT, MAX_OUTSTANDING, MAX_REPORTED_COUNT,
    },
    worker::v1::{
        JobQuietAction, JobQuietDrainState, JobQuietFenceState, JobQuietOutstandingAttempt,
        JobQuietReply, JobQuietRequest,
    },
};

use crate::{
    admission::{
        AdmissionFence, DrainState, FenceError, FenceIdentity, FenceRelease, FenceState,
        FenceStatus,
    },
    jobs::{JobManager, QuietScan},
};

const EVALUATE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub(super) struct QuietLocal {
    pub connection_id: String,
    pub installation_id: String,
    pub machine_id: String,
    pub restore_generation: String,
    pub process_generation: String,
    pub lease_generation: String,
    pub journal_id: String,
}

#[derive(Clone, Debug)]
pub(super) struct QuietJournal {
    pub last_seq: u64,
    pub acknowledged_seq: u64,
    pub pending_batches: u32,
    pub dirty: bool,
    pub ready_batch: bool,
    pub store_ack_pending: bool,
}

pub(super) struct QuietEvaluation {
    pub status: Option<FenceStatus>,
    pub scan: QuietScan,
    pub code: &'static str,
}

fn error_code(error: FenceError) -> &'static str {
    match error {
        FenceError::WrongOwner => CODE_BAD_BINDING,
        FenceError::Stale => CODE_STALE,
        FenceError::GenerationMismatch => CODE_STALE,
        FenceError::Corrupt => CODE_CORRUPT,
        FenceError::Io(_) => CODE_IO,
        FenceError::Closed => CODE_BAD_REQUEST,
        FenceError::NotDrained => "not_closed",
    }
}

fn validate(
    request: &JobQuietRequest,
    local: &QuietLocal,
    admission: &AdmissionFence,
) -> Result<JobQuietAction, &'static str> {
    let Ok(action) = JobQuietAction::try_from(request.action) else {
        return Err(CODE_BAD_REQUEST);
    };
    if action == JobQuietAction::Release && request.release_proof.is_empty() {
        return Err(CODE_PROOF_REQUIRED);
    }
    if !job_quiet::valid_request(request) {
        return Err(CODE_BAD_REQUEST);
    }
    let current_process = admission.process_generation().to_string();
    let current_lease = admission.lease_generation().to_string();
    if request.installation_id != local.installation_id
        || request.machine_id != local.machine_id
        || request.restore_generation != local.restore_generation
        || request.connection_id != local.connection_id
        || request.process_generation != local.process_generation
        || request.lease_generation != local.lease_generation
        || local.process_generation != current_process
        || local.lease_generation != current_lease
    {
        return Err(CODE_BAD_BINDING);
    }
    Ok(action)
}

pub(super) async fn evaluate(
    request: JobQuietRequest,
    local: QuietLocal,
    admission: AdmissionFence,
    jobs: Option<Arc<JobManager>>,
) -> QuietEvaluation {
    let action = match validate(&request, &local, &admission) {
        Ok(action) => action,
        Err(code) => {
            return QuietEvaluation {
                status: None,
                scan: QuietScan {
                    scanned_ok: true,
                    ..Default::default()
                },
                code,
            };
        }
    };
    let installation_id = uuid::Uuid::parse_str(&request.installation_id).unwrap_or_default();
    let machine_id = uuid::Uuid::parse_str(&request.machine_id).unwrap_or_default();
    let operation_id = uuid::Uuid::parse_str(&request.operation_id).unwrap_or_default();
    let process_generation = uuid::Uuid::parse_str(&request.process_generation).unwrap_or_default();
    let lease_generation = uuid::Uuid::parse_str(&request.lease_generation).unwrap_or_default();
    let identity = FenceIdentity::new(installation_id, machine_id, operation_id, request.round);
    let evaluation = tokio::time::timeout(EVALUATE_TIMEOUT, async {
        let fence_task = tokio::task::spawn_blocking(move || match action {
            JobQuietAction::Begin => admission
                .begin(&identity)
                .map(|status| (status, CODE_OK))
                .map_err(error_code),
            JobQuietAction::Status => {
                let status = admission.status();
                let code = if status.state == FenceState::Corrupt {
                    CODE_CORRUPT
                } else {
                    CODE_OK
                };
                Ok((status, code))
            }
            JobQuietAction::Release => {
                let current = admission.status();
                if current.state == FenceState::Open
                    && current.last_round == identity.round
                    && current.last_operation_id == Some(identity.operation_id)
                {
                    return Ok((current, CODE_OK));
                }
                admission
                    .release(&FenceRelease {
                        identity,
                        process_generation,
                        lease_generation,
                    })
                    .map(|status| (status, CODE_OK))
                    .map_err(error_code)
            }
            JobQuietAction::Unspecified => Err(CODE_BAD_REQUEST),
        });
        let scan_task = async {
            match jobs {
                Some(jobs) => jobs.quiet_scan().await,
                None => QuietScan {
                    scanned_ok: true,
                    ..Default::default()
                },
            }
        };
        let (fence_result, scan) = tokio::join!(fence_task, scan_task);
        let fence_result = match fence_result {
            Ok(result) => result,
            Err(_) => Err(CODE_IO),
        };
        QuietEvaluation {
            status: fence_result.as_ref().ok().map(|(status, _)| status.clone()),
            scan,
            code: match fence_result {
                Ok((_, code)) => code,
                Err(code) => code,
            },
        }
    })
    .await;
    evaluation.unwrap_or(QuietEvaluation {
        status: None,
        scan: QuietScan {
            scanned_ok: true,
            ..Default::default()
        },
        code: CODE_TIMEOUT,
    })
}

fn fence_state(state: FenceState) -> JobQuietFenceState {
    match state {
        FenceState::Open => JobQuietFenceState::Open,
        FenceState::Closed => JobQuietFenceState::Closed,
        FenceState::Corrupt => JobQuietFenceState::Corrupt,
    }
}

fn drain_state(state: DrainState) -> JobQuietDrainState {
    match state {
        DrainState::Open => JobQuietDrainState::Open,
        DrainState::Drained => JobQuietDrainState::Drained,
        DrainState::Pending => JobQuietDrainState::Pending,
        DrainState::Unknown => JobQuietDrainState::Unknown,
        DrainState::Corrupt => JobQuietDrainState::Corrupt,
    }
}

fn count(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(MAX_REPORTED_COUNT)
}

pub(super) fn build_reply(
    request: &JobQuietRequest,
    local: &QuietLocal,
    evaluation: QuietEvaluation,
    journal: QuietJournal,
) -> JobQuietReply {
    let QuietEvaluation { status, scan, code } = evaluation;
    let mut code = code;
    if !scan.scanned_ok && code == CODE_OK {
        code = CODE_IO;
    }
    let (state, drain, pending_jobs, unknown_jobs, pending_leases, pending_fallbacks) =
        match &status {
            Some(status) => (
                fence_state(status.state),
                drain_state(status.drain),
                count(status.pending_jobs.len()),
                count(status.unknown_jobs),
                count(status.pending_leases),
                count(status.pending_fallbacks),
            ),
            None => (
                if code == CODE_CORRUPT {
                    JobQuietFenceState::Corrupt
                } else {
                    JobQuietFenceState::Open
                },
                if code == CODE_CORRUPT {
                    JobQuietDrainState::Corrupt
                } else {
                    JobQuietDrainState::Open
                },
                0,
                0,
                0,
                0,
            ),
        };
    let mut outstanding = Vec::new();
    if let Some(status) = &status {
        if status.pending_jobs.len() > MAX_OUTSTANDING && code == CODE_OK {
            code = CODE_OVERFLOW;
        }
        for attempt in status.pending_jobs.iter().take(MAX_OUTSTANDING) {
            outstanding.push(JobQuietOutstandingAttempt {
                job_id: attempt.job_id.to_string(),
                attempt: attempt.attempt,
                command_id: attempt.command_id.to_string(),
                dispatch_attempt: attempt.dispatch_attempt,
                lease: attempt.lease.clone(),
            });
        }
    }
    let fence_process_generation = status
        .as_ref()
        .and_then(|status| status.bound_process_generation)
        .unwrap_or_else(|| uuid::Uuid::parse_str(&local.process_generation).unwrap_or_default())
        .to_string();
    let fence_lease_generation = status
        .as_ref()
        .and_then(|status| status.bound_lease_generation)
        .unwrap_or_else(|| uuid::Uuid::parse_str(&local.lease_generation).unwrap_or_default())
        .to_string();
    JobQuietReply {
        request_id: request.request_id.clone(),
        challenge: request.challenge.clone(),
        installation_id: request.installation_id.clone(),
        machine_id: request.machine_id.clone(),
        restore_generation: request.restore_generation.clone(),
        operation_id: request.operation_id.clone(),
        round: request.round,
        admission_generation: request.admission_generation,
        connection_id: request.connection_id.clone(),
        process_generation: request.process_generation.clone(),
        lease_generation: request.lease_generation.clone(),
        fence_process_generation,
        fence_lease_generation,
        state: state as i32,
        drain: drain as i32,
        pending_jobs,
        unknown_jobs,
        pending_leases,
        pending_fallbacks,
        outstanding,
        cj_journal_id: local.journal_id.clone(),
        cj_last_seq: journal.last_seq,
        cj_acknowledged_seq: journal.acknowledged_seq,
        cj_pending_batches: journal.pending_batches,
        cj_dirty: journal.dirty,
        cj_ready_batch: journal.ready_batch,
        cj_store_ack_pending: journal.store_ack_pending,
        pending_results: scan.pending_results,
        pending_fact_writes: scan.pending_fact_writes,
        pending_uploads: scan.pending_uploads,
        tracked_jobs: scan.tracked_jobs,
        uploading_jobs: scan.uploading_jobs,
        code: code.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::{FenceIdentity, FenceState};

    #[tokio::test]
    async fn quiet_gate_refuses_overlap_and_busy_does_not_mutate_fence() {
        let dir = tempfile::tempdir().unwrap();
        let installation = uuid::Uuid::now_v7();
        let machine = uuid::Uuid::now_v7();
        let fence = AdmissionFence::managed(dir.path(), installation, machine);
        fence.initialize().unwrap();
        let connection = uuid::Uuid::now_v7();
        let operation = uuid::Uuid::now_v7();
        let local = QuietLocal {
            connection_id: connection.to_string(),
            installation_id: installation.to_string(),
            machine_id: machine.to_string(),
            restore_generation: uuid::Uuid::now_v7().to_string(),
            process_generation: fence.process_generation().to_string(),
            lease_generation: fence.lease_generation().to_string(),
            journal_id: uuid::Uuid::now_v7().to_string(),
        };
        let request = JobQuietRequest {
            request_id: uuid::Uuid::now_v7().to_string(),
            challenge: uuid::Uuid::now_v7().to_string(),
            action: JobQuietAction::Begin as i32,
            installation_id: local.installation_id.clone(),
            machine_id: local.machine_id.clone(),
            restore_generation: local.restore_generation.clone(),
            operation_id: operation.to_string(),
            round: 1,
            admission_generation: 3,
            connection_id: local.connection_id.clone(),
            process_generation: local.process_generation.clone(),
            lease_generation: local.lease_generation.clone(),
            release_proof: String::new(),
            scope_digest: job_quiet::scope_digest_hex(&[0x11; 32]),
        };
        let gate = Arc::new(QuietGate::new());
        assert!(gate.try_enter());
        let busy = evaluate(
            request.clone(),
            local.clone(),
            fence.clone(),
            None,
            gate.clone(),
        )
        .await;
        assert_eq!(busy.code, job_quiet::CODE_BUSY);
        assert_eq!(fence.status().state, FenceState::Open);
        gate.leave();

        let begun = evaluate(request, local, fence.clone(), None, gate).await;
        assert_eq!(begun.code, CODE_OK);
        assert_eq!(fence.status().state, FenceState::Closed);
        assert!(fence.status().binding.is_some());
        let legacy = fence.begin(&FenceIdentity::new(installation, machine, operation, 1));
        assert!(matches!(
            legacy,
            Err(crate::admission::FenceError::BindingMismatch)
        ));
    }
}
