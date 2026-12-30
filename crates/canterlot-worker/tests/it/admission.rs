//! Локальный запрет допуска воркера: долговечная запись, раунды, поколения, слив
//! выданных попыток и отказ при повреждённом состоянии.

use std::fs;

use canterlot_worker::{
    admission::{AdmissionFence, DrainState, FenceError, FenceIdentity, FenceRelease, FenceState},
    jobs::state::{self, Spec},
};
use uuid::Uuid;

const INSTALLATION: &str = "00000000-0000-7000-8000-000000000101";
const PARTICIPANT: &str = "00000000-0000-7000-8000-000000000102";

fn ids() -> (Uuid, Uuid) {
    (
        Uuid::parse_str(INSTALLATION).unwrap(),
        Uuid::parse_str(PARTICIPANT).unwrap(),
    )
}

fn operation(n: u128) -> Uuid {
    Uuid::from_u128(0x18300000000070008000000000000000 + n)
}

fn managed(data: &std::path::Path) -> AdmissionFence {
    let (installation, participant) = ids();
    let fence = AdmissionFence::managed(data, installation, participant);
    fence.initialize().unwrap();
    fence
}

fn identity(round: u64) -> FenceIdentity {
    let (installation, participant) = ids();
    FenceIdentity::new(
        installation,
        participant,
        operation(u128::from(round)),
        round,
    )
}

fn release(fence: &AdmissionFence, identity: FenceIdentity) -> FenceRelease {
    FenceRelease {
        identity,
        process_generation: fence.process_generation(),
        lease_generation: fence.lease_generation(),
    }
}

#[test]
fn fence_persists_round_and_rejects_stale_release_or_wrong_generation() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let fence = managed(data);
    assert_eq!(fence.status().state, FenceState::Open);

    let first = identity(1);
    let begun = fence.begin(&first).unwrap();
    assert_eq!(begun.state, FenceState::Closed);
    assert_eq!(begun.drain, DrainState::Drained);
    assert_eq!(begun.identity, Some(first.clone()));
    assert!(fence.path().is_file());

    // Рестарт: новый процесс видит тот же запрет, но со своим поколением.
    let restarted = managed(data);
    assert_ne!(restarted.process_generation(), fence.process_generation());
    assert_eq!(restarted.status().state, FenceState::Closed);
    assert!(matches!(
        restarted.release(&FenceRelease {
            identity: first.clone(),
            process_generation: fence.process_generation(),
            lease_generation: restarted.lease_generation(),
        }),
        Err(FenceError::GenerationMismatch)
    ));
    assert!(matches!(
        restarted.release(&FenceRelease {
            identity: first.clone(),
            process_generation: restarted.process_generation(),
            lease_generation: Uuid::now_v7(),
        }),
        Err(FenceError::GenerationMismatch)
    ));
    assert_eq!(restarted.status().state, FenceState::Closed);

    let released = restarted
        .release(&release(&restarted, first.clone()))
        .unwrap();
    assert_eq!(released.state, FenceState::Open);
    assert_eq!(released.last_round, 1);
    assert!(matches!(restarted.begin(&first), Err(FenceError::Stale)));

    let second = identity(2);
    assert_eq!(restarted.begin(&second).unwrap().state, FenceState::Closed);
    // Устаревшее подтверждение прежнего раунда не снимает новый запрет.
    assert!(matches!(
        restarted.release(&release(&restarted, first)),
        Err(FenceError::Stale)
    ));
    assert_eq!(restarted.status().state, FenceState::Closed);
    assert_eq!(
        restarted.begin(&identity(1)).unwrap_err().to_string(),
        "admission fence round is stale or conflicts with the current one"
    );
    assert_eq!(
        restarted
            .release(&release(&restarted, second))
            .unwrap()
            .state,
        FenceState::Open
    );
}

#[test]
fn fence_persists_issued_attempt_and_waits_for_its_result_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    let work = dir.path().join("work");
    fs::create_dir(&work).unwrap();
    let job_id = Uuid::now_v7();
    let command_id = Uuid::now_v7();
    let attempt_dir = state::attempt_dir(&data, &job_id.to_string(), 1);
    fs::create_dir_all(&attempt_dir).unwrap();
    let spec = Spec {
        job_id: job_id.to_string(),
        attempt: 1,
        command_id: command_id.to_string(),
        dispatch_attempt: 2,
        workdir: work.display().to_string(),
        allowed_roots: vec![work.clone()],
        shell: "true".into(),
        env: Vec::new(),
        timeout_seconds: 60,
        lease: "build".into(),
        lease_socket: None,
        log_max_bytes: 1024,
        label: "issued".into(),
    };
    state::write_json(&attempt_dir.join(state::SPEC), &spec).unwrap();

    let fence = managed(&data);
    let identity = identity(1);
    let begun = fence.begin(&identity).unwrap();
    assert_eq!(begun.drain, DrainState::Pending);
    assert_eq!(begun.pending_jobs.len(), 1);
    assert_eq!(begun.pending_jobs[0].job_id, job_id);
    assert_eq!(begun.pending_jobs[0].attempt, 1);
    assert_eq!(begun.pending_jobs[0].command_id, command_id);
    assert_eq!(begun.pending_jobs[0].dispatch_attempt, 2);
    assert_eq!(begun.pending_jobs[0].lease, "build");

    // Идемпотентный повтор того же раунда не пересоздаёт набор и не сбрасывает слив.
    let again = fence.begin(&identity).unwrap();
    assert_eq!(again.pending_jobs, begun.pending_jobs);

    // Рестарт воркера сохраняет запрет и тот же выданный набор.
    let restarted = managed(&data);
    let after_restart = restarted.drain().unwrap();
    assert_eq!(after_restart.state, FenceState::Closed);
    assert_eq!(after_restart.drain, DrainState::Pending);
    assert_eq!(after_restart.pending_jobs, begun.pending_jobs);
    assert_ne!(
        after_restart.process_generation,
        after_restart.bound_process_generation.unwrap_or_default()
    );

    fs::write(
        attempt_dir.join(state::RESULT),
        r#"{"outcome":"succeeded","exit_code":0,"duration_ms":1,"log_bytes":0,"truncated":false,"finished_at_ms":2}"#,
    )
    .unwrap();
    let drained = restarted.drain().unwrap();
    assert_eq!(drained.drain, DrainState::Drained);
    assert!(drained.pending_jobs.is_empty());
    assert_eq!(
        restarted
            .release(&release(&restarted, identity))
            .unwrap()
            .state,
        FenceState::Open
    );
}

#[test]
fn unknown_attempt_evidence_is_not_drained_until_result_exists() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    let job_id = Uuid::now_v7();
    let attempt_dir = state::attempt_dir(&data, &job_id.to_string(), 1);
    fs::create_dir_all(&attempt_dir).unwrap();
    let fence = managed(&data);
    let identity = identity(1);
    let begun = fence.begin(&identity).unwrap();
    assert_eq!(begun.drain, DrainState::Unknown);
    assert_eq!(begun.unknown_jobs, 1);
    assert!(matches!(
        fence.release(&release(&fence, identity.clone())),
        Err(FenceError::Corrupt)
    ));
    assert_eq!(fence.status().state, FenceState::Closed);

    fs::write(
        attempt_dir.join(state::RESULT),
        r#"{"outcome":"succeeded","exit_code":0,"duration_ms":1,"log_bytes":0,"truncated":false,"finished_at_ms":2}"#,
    )
    .unwrap();
    let drained = fence.drain().unwrap();
    assert_eq!(drained.drain, DrainState::Drained);
    assert_eq!(drained.unknown_jobs, 0);
    assert_eq!(
        fence.release(&release(&fence, identity)).unwrap().state,
        FenceState::Open
    );
}

#[test]
fn corrupt_or_deleted_fence_fails_closed_and_corrupt_is_not_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    let fence = managed(&data);
    let identity = identity(1);
    fence.begin(&identity).unwrap();
    fs::remove_file(fence.path()).unwrap();
    assert_eq!(fence.status().state, FenceState::Corrupt);
    assert!(matches!(fence.begin(&identity), Err(FenceError::Corrupt)));
    assert!(matches!(fence.drain(), Err(FenceError::Corrupt)));

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    let fence = managed(&data);
    fs::write(fence.path(), b"{not json").unwrap();
    assert!(fence.initialize().is_err());
    assert_eq!(fs::read(fence.path()).unwrap(), b"{not json");
    assert_eq!(fence.status().state, FenceState::Corrupt);
    assert!(matches!(
        fence.release(&release(&fence, identity)),
        Err(FenceError::Corrupt)
    ));
}
