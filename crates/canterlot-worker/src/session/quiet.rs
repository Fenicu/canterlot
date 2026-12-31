//! Обработка `job_quiet_v1` на воркере. Блокирующие проверки запрета и строгий
//! обход каталога попыток выполняются одной сериализованной задачей в
//! `spawn_blocking` под ограниченным сроком; управляющий цикл, heartbeat и отмена
//! продолжаются, а перекрывающиеся запросы получают `busy`.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use canterlot_proto::{
    job_quiet::{
        self, CODE_BAD_BINDING, CODE_BAD_REQUEST, CODE_BUSY, CODE_CORRUPT, CODE_IO,
        CODE_NOT_CLOSED, CODE_OK, CODE_OVERFLOW, CODE_PROOF_REQUIRED, CODE_STALE, CODE_TIMEOUT,
        MAX_OUTSTANDING, MAX_REPORTED_COUNT,
    },
    worker::v1::{
        JobQuietAction, JobQuietDrainState, JobQuietFenceState, JobQuietOutstandingAttempt,
        JobQuietReply, JobQuietRequest,
    },
};
use tokio::sync::oneshot;

use crate::{
    admission::{
        AdmissionFence, DrainState, FenceBinding, FenceError, FenceIdentity, FenceRelease,
        FenceState, FenceStatus,
    },
    jobs::{JobManager, QuietScan},
};

const EVALUATE_TIMEOUT: Duration = Duration::from_secs(2);

/// Один блокирующий проход обслуживания на воркер. Пока прошлый `spawn_blocking`
/// не завершился (в том числе после таймаута ответа), новые запросы получают
/// `busy`, поэтому задачи не накапливаются и устаревшая мутация не обгоняет
/// освобождение или переподключение.
#[derive(Default)]
pub(super) struct QuietGate {
    busy: AtomicBool,
}

impl QuietGate {
    pub(super) fn new() -> Self {
        Self::default()
    }

    fn try_enter(&self) -> bool {
        self.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn leave(&self) {
        self.busy.store(false, Ordering::Release);
    }
}

struct GateGuard(Arc<QuietGate>);

impl Drop for GateGuard {
    fn drop(&mut self) {
        self.0.leave();
    }
}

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
        FenceError::BindingMismatch | FenceError::ProofMismatch => CODE_BAD_BINDING,
        FenceError::Corrupt => CODE_CORRUPT,
        FenceError::Io(_) => CODE_IO,
        FenceError::Closed => CODE_BAD_REQUEST,
        FenceError::NotDrained => CODE_NOT_CLOSED,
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

fn request_binding(request: &JobQuietRequest) -> Result<FenceBinding, &'static str> {
    let restore_generation =
        uuid::Uuid::parse_str(&request.restore_generation).map_err(|_| CODE_BAD_REQUEST)?;
    Ok(FenceBinding {
        restore_generation,
        admission_generation: request.admission_generation,
        scope_digest: request.scope_digest.clone(),
    })
}

struct QuietGenerations {
    process_generation: uuid::Uuid,
    lease_generation: uuid::Uuid,
}

fn evaluate_blocking(
    action: JobQuietAction,
    request: &JobQuietRequest,
    identity: FenceIdentity,
    binding: FenceBinding,
    generations: QuietGenerations,
    admission: AdmissionFence,
    jobs: Option<Arc<JobManager>>,
) -> QuietEvaluation {
    let mut fence_result = match action {
        JobQuietAction::Begin => admission
            .begin_with_binding(&identity, &binding)
            .map(|status| (status, CODE_OK))
            .map_err(error_code),
        JobQuietAction::Status => admission
            .status_bound(&identity, &binding)
            .map(|status| (status, CODE_OK))
            .map_err(error_code),
        JobQuietAction::Release => admission
            .release_bound(
                &FenceRelease {
                    identity,
                    process_generation: generations.process_generation,
                    lease_generation: generations.lease_generation,
                },
                &binding,
                &request.release_proof,
            )
            .map(|status| (status, CODE_OK))
            .map_err(error_code),
        JobQuietAction::Reconcile => admission
            .status_bound(&identity, &binding)
            .map(|status| {
                let code = match status.state {
                    FenceState::Closed | FenceState::Open => CODE_OK,
                    FenceState::Corrupt => CODE_CORRUPT,
                };
                (status, code)
            })
            .map_err(error_code),
        JobQuietAction::Unspecified => Err(CODE_BAD_REQUEST),
    };
    let readiness_action = matches!(
        action,
        JobQuietAction::Begin | JobQuietAction::Status | JobQuietAction::Reconcile
    );
    let stale_generations = matches!(action, JobQuietAction::Begin | JobQuietAction::Status)
        && matches!(
            &fence_result,
            Ok((status, _))
                if status.state == FenceState::Closed
                    && (status.bound_process_generation != Some(generations.process_generation)
                        || status.bound_lease_generation != Some(generations.lease_generation))
        );
    if stale_generations {
        fence_result = Err(CODE_STALE);
    }
    // Строгий обход диска идёт только после долговечного закрытия/проверки запрета
    // в том же блокирующем проходе; до закрытия снимок не берётся.
    let scan = if readiness_action && fence_result.is_ok() {
        match &jobs {
            Some(jobs) => jobs.quiet_scan_blocking(),
            None => QuietScan {
                scanned_ok: true,
                ..Default::default()
            },
        }
    } else {
        QuietScan {
            scanned_ok: true,
            ..Default::default()
        }
    };
    QuietEvaluation {
        status: fence_result.as_ref().ok().map(|(status, _)| status.clone()),
        scan,
        code: match fence_result {
            Ok((_, code)) => code,
            Err(code) => code,
        },
    }
}

pub(super) async fn evaluate(
    request: JobQuietRequest,
    local: QuietLocal,
    admission: AdmissionFence,
    jobs: Option<Arc<JobManager>>,
    gate: Arc<QuietGate>,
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
    let binding = match request_binding(&request) {
        Ok(binding) => binding,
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
    if !gate.try_enter() {
        return QuietEvaluation {
            status: None,
            scan: QuietScan {
                scanned_ok: true,
                ..Default::default()
            },
            code: CODE_BUSY,
        };
    }
    let installation_id = uuid::Uuid::parse_str(&request.installation_id).unwrap_or_default();
    let machine_id = uuid::Uuid::parse_str(&request.machine_id).unwrap_or_default();
    let operation_id = uuid::Uuid::parse_str(&request.operation_id).unwrap_or_default();
    let process_generation = uuid::Uuid::parse_str(&request.process_generation).unwrap_or_default();
    let lease_generation = uuid::Uuid::parse_str(&request.lease_generation).unwrap_or_default();
    let identity = FenceIdentity::new(installation_id, machine_id, operation_id, request.round);
    let generations = QuietGenerations {
        process_generation,
        lease_generation,
    };
    let (sender, receiver) = oneshot::channel();
    let guard = GateGuard(gate);
    let _handle = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let evaluation = evaluate_blocking(
            action,
            &request,
            identity,
            binding,
            generations,
            admission,
            jobs,
        );
        let _ = sender.send(evaluation);
    });
    match tokio::time::timeout(EVALUATE_TIMEOUT, receiver).await {
        Ok(Ok(evaluation)) => evaluation,
        _ => QuietEvaluation {
            status: None,
            scan: QuietScan {
                scanned_ok: true,
                ..Default::default()
            },
            code: CODE_TIMEOUT,
        },
    }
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
    let (state, mut drain, pending_jobs, unknown_jobs, pending_leases, pending_fallbacks) =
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
    if !scan.scanned_ok && drain == JobQuietDrainState::Drained {
        drain = JobQuietDrainState::Unknown;
    }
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
    let (operation_id, round, restore_generation, admission_generation, scope_digest) =
        match &status {
            Some(status) => {
                let operation_id = status
                    .identity
                    .as_ref()
                    .map(|identity| identity.operation_id)
                    .or(status.last_operation_id)
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| request.operation_id.clone());
                let round = if status.last_round > 0 {
                    status.last_round
                } else {
                    request.round
                };
                if let Some(binding) = &status.binding {
                    (
                        operation_id,
                        round,
                        binding.restore_generation.to_string(),
                        binding.admission_generation,
                        binding.scope_digest.clone(),
                    )
                } else {
                    (
                        operation_id,
                        round,
                        request.restore_generation.clone(),
                        request.admission_generation,
                        request.scope_digest.clone(),
                    )
                }
            }
            None => (
                request.operation_id.clone(),
                request.round,
                request.restore_generation.clone(),
                request.admission_generation,
                request.scope_digest.clone(),
            ),
        };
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
        restore_generation,
        operation_id,
        round,
        admission_generation,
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
        scope_digest,
        worker_version: env!("CARGO_PKG_VERSION").to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet_fixture() -> (
        tempfile::TempDir,
        AdmissionFence,
        QuietLocal,
        JobQuietRequest,
    ) {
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
        (dir, fence, local, request)
    }

    #[tokio::test]
    async fn unseen_abort_survives_restart_and_rejects_delayed_begin() {
        let (dir, fence, mut local, mut request) = quiet_fixture();
        request.action = JobQuietAction::Release as i32;
        request.release_proof = job_quiet::reconcile_release_proof(&[0x11; 32]);
        let refused = evaluate(
            request.clone(),
            local.clone(),
            fence.clone(),
            None,
            Arc::new(QuietGate::new()),
        )
        .await;
        assert_ne!(refused.code, CODE_OK);
        assert_eq!(fence.status().last_round, 0);
        request.release_proof = job_quiet::release_proof(&[0x11; 32]);
        let released = evaluate(
            request.clone(),
            local.clone(),
            fence.clone(),
            None,
            Arc::new(QuietGate::new()),
        )
        .await;
        let reply = build_reply(
            &request,
            &local,
            released,
            QuietJournal {
                last_seq: 4,
                acknowledged_seq: 4,
                pending_batches: 0,
                dirty: false,
                ready_batch: false,
                store_ack_pending: false,
            },
        );
        assert!(job_quiet::valid_reply(&reply));
        assert_eq!(reply.code, CODE_OK);
        assert_eq!(reply.state, JobQuietFenceState::Open as i32);
        assert_eq!(reply.operation_id, request.operation_id);
        let reopened = AdmissionFence::managed(
            dir.path(),
            local.installation_id.parse().unwrap(),
            local.machine_id.parse().unwrap(),
        );
        reopened.initialize().unwrap();
        assert_eq!(reopened.status().last_round, 1);
        local.process_generation = reopened.process_generation().to_string();
        local.lease_generation = reopened.lease_generation().to_string();
        request
            .process_generation
            .clone_from(&local.process_generation);
        request.lease_generation.clone_from(&local.lease_generation);
        let retry = evaluate(
            request.clone(),
            local.clone(),
            reopened.clone(),
            None,
            Arc::new(QuietGate::new()),
        )
        .await;
        assert_eq!(retry.code, CODE_OK);
        request.release_proof = job_quiet::reconcile_release_proof(&[0x11; 32]);
        let refused = evaluate(
            request.clone(),
            local.clone(),
            reopened.clone(),
            None,
            Arc::new(QuietGate::new()),
        )
        .await;
        assert_ne!(refused.code, CODE_OK);
        request.action = JobQuietAction::Begin as i32;
        request.release_proof.clear();
        let stale = evaluate(
            request.clone(),
            local.clone(),
            reopened.clone(),
            None,
            Arc::new(QuietGate::new()),
        )
        .await;
        assert_eq!(stale.code, CODE_STALE);
        assert_eq!(reopened.status().state, FenceState::Open);
        request.round = 2;
        request.operation_id = uuid::Uuid::now_v7().to_string();
        let next = evaluate(
            request,
            local,
            reopened.clone(),
            None,
            Arc::new(QuietGate::new()),
        )
        .await;
        assert_eq!(next.code, CODE_OK);
        assert_eq!(reopened.status().state, FenceState::Closed);
    }

    #[tokio::test]
    async fn quiet_gate_refuses_overlap_and_busy_does_not_mutate_fence() {
        let (_dir, fence, local, request) = quiet_fixture();
        let installation = local.installation_id.parse().unwrap();
        let machine = local.machine_id.parse().unwrap();
        let operation = request.operation_id.parse().unwrap();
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
