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

fn write_spec(data: &std::path::Path, job_id: Uuid, command_id: Uuid, attempt: u32) {
    let work = data.parent().unwrap().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let attempt_dir = state::attempt_dir(data, &job_id.to_string(), attempt);
    std::fs::create_dir_all(&attempt_dir).unwrap();
    let spec = Spec {
        job_id: job_id.to_string(),
        attempt,
        command_id: command_id.to_string(),
        dispatch_attempt: 1,
        workdir: work.display().to_string(),
        allowed_roots: vec![work],
        shell: "true".into(),
        env: Vec::new(),
        timeout_seconds: 60,
        lease: "none".into(),
        lease_socket: None,
        log_max_bytes: 1024,
        label: "issued".into(),
    };
    state::write_json(&attempt_dir.join(state::SPEC), &spec).unwrap();
}

const FINISHED_RESULT: &str = r#"{"outcome":"succeeded","exit_code":0,"duration_ms":1,"log_bytes":0,"truncated":false,"finished_at_ms":2}"#;

#[test]
fn malformed_or_truncated_result_before_begin_is_never_drained() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let job_id = Uuid::now_v7();
    let command_id = Uuid::now_v7();
    write_spec(&data, job_id, command_id, 1);
    let attempt_dir = state::attempt_dir(&data, &job_id.to_string(), 1);
    fs::write(attempt_dir.join(state::RESULT), b"{truncated").unwrap();

    let fence = managed(&data);
    let identity = identity(1);
    let begun = fence.begin(&identity).unwrap();
    assert_eq!(begun.drain, DrainState::Unknown, "{begun:?}");
    assert_eq!(begun.unknown_jobs, 1, "{begun:?}");
    assert!(fence.release(&release(&fence, identity.clone())).is_err());

    fs::write(attempt_dir.join(state::RESULT), FINISHED_RESULT).unwrap();
    assert_eq!(fence.drain().unwrap().drain, DrainState::Drained);
    assert_eq!(
        fence.release(&release(&fence, identity)).unwrap().state,
        FenceState::Open
    );
}

#[test]
fn new_round_keeps_malformed_or_vanished_attempt_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let job_id = Uuid::now_v7();
    let command_id = Uuid::now_v7();
    write_spec(&data, job_id, command_id, 1);
    let attempt_dir = state::attempt_dir(&data, &job_id.to_string(), 1);
    let fence = managed(&data);
    let first = identity(1);
    assert_eq!(fence.begin(&first).unwrap().drain, DrainState::Pending);

    fs::write(attempt_dir.join(state::RESULT), b"{truncated").unwrap();
    let second = identity(2);
    let next = fence.begin(&second).unwrap();
    assert_eq!(next.drain, DrainState::Unknown, "{next:?}");
    assert!(next.unknown_jobs >= 1, "{next:?}");
    assert!(fence.release(&release(&fence, second)).is_err());
    let reloaded = managed(&data);
    assert_eq!(reloaded.status().state, FenceState::Closed);
    assert_eq!(reloaded.drain().unwrap().drain, DrainState::Unknown);

    let vanished = tempfile::tempdir().unwrap();
    let data = vanished.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let job_id = Uuid::now_v7();
    write_spec(&data, job_id, Uuid::now_v7(), 1);
    let fence = managed(&data);
    let first = identity(3);
    assert_eq!(fence.begin(&first).unwrap().drain, DrainState::Pending);
    fs::remove_dir_all(state::attempt_dir(&data, &job_id.to_string(), 1)).unwrap();
    let second = identity(4);
    let next = fence.begin(&second).unwrap();
    assert_eq!(next.drain, DrainState::Unknown, "{next:?}");
    assert!(fence.release(&release(&fence, second)).is_err());
    let reloaded = managed(&data);
    assert_eq!(reloaded.status().state, FenceState::Closed);
    assert_eq!(reloaded.drain().unwrap().drain, DrainState::Unknown);
}

#[test]
fn oversized_capture_is_rejected_without_overwriting_fence() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let fence = managed(&data);
    let before = fs::read(fence.path()).unwrap();
    let job = data.join("jobs").join(Uuid::now_v7().to_string());
    for attempt in 1..=4097 {
        std::fs::create_dir_all(job.join(attempt.to_string())).unwrap();
    }
    let identity = identity(1);
    assert!(matches!(fence.begin(&identity), Err(FenceError::Corrupt)));
    assert_eq!(fs::read(fence.path()).unwrap(), before);
    assert_eq!(managed(&data).status().state, FenceState::Open);
}

fn binding(byte: u8) -> canterlot_worker::admission::FenceBinding {
    canterlot_worker::admission::FenceBinding {
        restore_generation: Uuid::now_v7(),
        admission_generation: 3,
        scope_digest: canterlot_proto::job_quiet::scope_digest_hex(&[byte; 32]),
    }
}

#[test]
fn legacy_release_and_unbound_begin_cannot_open_active_bound_fence() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    let fence = managed(&data);
    let first = identity(1);
    let first_binding = binding(0x11);
    let begun = fence.begin_with_binding(&first, &first_binding).unwrap();
    assert_eq!(begun.state, FenceState::Closed);

    // Старое локальное снятие не открывает привязанный запрет, даже с точными владельцем,
    // раундом, процессом и арендой.
    assert!(matches!(
        fence.release(&release(&fence, first.clone())),
        Err(FenceError::BindingMismatch)
    ));
    assert_eq!(fence.status().state, FenceState::Closed);
    assert_eq!(fence.status().binding.as_ref(), Some(&first_binding));

    // Новый непривязанный раунд не может подменить активный привязанный запрет.
    let second = identity(2);
    assert!(matches!(
        fence.begin(&second),
        Err(FenceError::BindingMismatch)
    ));
    let still = fence.status();
    assert_eq!(still.state, FenceState::Closed);
    assert_eq!(still.last_round, 1);
    assert_eq!(still.binding.as_ref(), Some(&first_binding));

    // Точное привязанное снятие и его повтор работают.
    let proof = canterlot_proto::job_quiet::release_proof(&[0x11; 32]);
    let released = fence
        .release_bound(&release(&fence, first.clone()), &first_binding, &proof)
        .unwrap();
    assert_eq!(released.state, FenceState::Open);
    let repeated = fence
        .release_bound(&release(&fence, first), &first_binding, &proof)
        .unwrap();
    assert_eq!(repeated.state, FenceState::Open);

    // Законный переход к следующему привязанному раунду сохраняется.
    let third = identity(3);
    let third_binding = binding(0x33);
    assert_eq!(
        fence
            .begin_with_binding(&third, &third_binding)
            .unwrap()
            .state,
        FenceState::Closed
    );
    let fourth = identity(4);
    let fourth_binding = binding(0x44);
    let next = fence.begin_with_binding(&fourth, &fourth_binding).unwrap();
    assert_eq!(next.state, FenceState::Closed);
    assert_eq!(next.last_round, 4);
    let proof = canterlot_proto::job_quiet::release_proof(&[0x44; 32]);
    assert_eq!(
        fence
            .release_bound(&release(&fence, fourth), &fourth_binding, &proof)
            .unwrap()
            .state,
        FenceState::Open
    );
}

#[test]
fn genuinely_unbound_fence_keeps_legacy_begin_and_release() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    let fence = managed(&data);
    let first = identity(1);
    assert_eq!(fence.begin(&first).unwrap().state, FenceState::Closed);
    assert!(fence.status().binding.is_none());
    let released = fence.release(&release(&fence, first)).unwrap();
    assert_eq!(released.state, FenceState::Open);
}

fn write_attempt_spec(
    data: &std::path::Path,
    job_id: Uuid,
    attempt: u32,
    command_id: Uuid,
    dispatch_attempt: u32,
) -> std::path::PathBuf {
    let work = data.parent().unwrap().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let attempt_dir = state::attempt_dir(data, &job_id.to_string(), attempt);
    std::fs::create_dir_all(&attempt_dir).unwrap();
    let spec = Spec {
        job_id: job_id.to_string(),
        attempt,
        command_id: command_id.to_string(),
        dispatch_attempt,
        workdir: work.display().to_string(),
        allowed_roots: vec![work],
        shell: "true".into(),
        env: Vec::new(),
        timeout_seconds: 60,
        lease: "none".into(),
        lease_socket: None,
        log_max_bytes: 1024,
        label: "issued".into(),
    };
    state::write_json(&attempt_dir.join(state::SPEC), &spec).unwrap();
    attempt_dir
}

#[test]
fn bound_round_keeps_command_identity_across_spec_replacement_and_round() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let fence = managed(&data);
    let job_id = Uuid::now_v7();
    let command_a = Uuid::now_v7();
    let command_b = Uuid::now_v7();
    let attempt_dir = write_attempt_spec(&data, job_id, 1, command_a, 1);
    let round_one = identity(1);
    let binding_one = binding(0x11);
    let begun = fence.begin_with_binding(&round_one, &binding_one).unwrap();
    assert_eq!(begun.drain, DrainState::Pending);
    assert!(begun.pending_jobs.iter().any(|attempt| {
        attempt.job_id == job_id
            && attempt.attempt == 1
            && attempt.command_id == command_a
            && attempt.dispatch_attempt == 1
    }));

    // Под той же попыткой появляется чужая команда B и валидный результат.
    write_attempt_spec(&data, job_id, 1, command_b, 7);
    fs::write(attempt_dir.join(state::RESULT), FINISHED_RESULT).unwrap();
    let replaced = fence.status();
    assert_eq!(replaced.state, FenceState::Closed);
    assert!(replaced.pending_jobs.is_empty(), "{replaced:?}");
    assert_eq!(replaced.unknown_jobs, 1, "{replaced:?}");
    assert_eq!(replaced.drain, DrainState::Unknown);
    let proof_one = canterlot_proto::job_quiet::release_proof(&[0x11; 32]);
    assert!(
        fence
            .release_bound(
                &release(&fence, round_one.clone()),
                &binding_one,
                &proof_one
            )
            .is_err()
    );

    // Новый привязанный раунд не превращает чужую замену в завершённую исходную попытку.
    let round_two = identity(2);
    let binding_two = binding(0x22);
    let next = fence.begin_with_binding(&round_two, &binding_two).unwrap();
    assert_eq!(next.state, FenceState::Closed);
    assert_eq!(next.drain, DrainState::Unknown, "{next:?}");
    assert_eq!(next.unknown_jobs, 1, "{next:?}");
    assert!(next.pending_jobs.is_empty(), "{next:?}");
    let proof_two = canterlot_proto::job_quiet::release_proof(&[0x22; 32]);
    assert!(
        fence
            .release_bound(
                &release(&fence, round_two.clone()),
                &binding_two,
                &proof_two
            )
            .is_err()
    );

    // После перезапуска сохранённая личность A всё ещё держит запрет закрытым.
    let reopened = managed(&data);
    let durable = reopened.status();
    assert_eq!(durable.state, FenceState::Closed);
    assert_eq!(durable.drain, DrainState::Unknown, "{durable:?}");
    assert_eq!(durable.unknown_jobs, 1, "{durable:?}");
    assert!(durable.pending_jobs.is_empty(), "{durable:?}");
    assert!(
        reopened
            .release_bound(
                &release(&reopened, round_two.clone()),
                &binding_two,
                &proof_two
            )
            .is_err()
    );

    // Возврат точной спецификации A с прежним результатом безопасно завершает попытку.
    write_attempt_spec(&data, job_id, 1, command_a, 1);
    let recovered = reopened.status();
    assert_eq!(recovered.state, FenceState::Closed);
    assert_eq!(recovered.drain, DrainState::Drained, "{recovered:?}");
    assert_eq!(recovered.unknown_jobs, 0, "{recovered:?}");
    assert!(recovered.pending_jobs.is_empty(), "{recovered:?}");
    assert_eq!(
        reopened
            .release_bound(&release(&reopened, round_two), &binding_two, &proof_two)
            .unwrap()
            .state,
        FenceState::Open
    );
}

#[test]
fn bound_rollover_does_not_authorize_pending_replacement_or_lose_independent_capture() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let fence = managed(&data);
    let job_a = Uuid::now_v7();
    let command_a = Uuid::now_v7();
    let command_b = Uuid::now_v7();
    let attempt_a = write_attempt_spec(&data, job_a, 1, command_a, 1);
    let job_c = Uuid::now_v7();
    let command_c = Uuid::now_v7();

    let round_one = identity(1);
    let binding_one = binding(0x31);
    let first = fence.begin_with_binding(&round_one, &binding_one).unwrap();
    assert_eq!(first.pending_jobs.len(), 1);
    assert_eq!(first.pending_jobs[0].command_id, command_a);

    // B без результата подменяет спецификацию A; независимая C ждёт своей очереди.
    write_attempt_spec(&data, job_a, 1, command_b, 5);
    let attempt_c = write_attempt_spec(&data, job_c, 1, command_c, 2);
    let round_two = identity(2);
    let binding_two = binding(0x32);
    let second = fence.begin_with_binding(&round_two, &binding_two).unwrap();
    assert_eq!(second.state, FenceState::Closed);
    assert_eq!(second.drain, DrainState::Unknown, "{second:?}");
    assert_eq!(second.unknown_jobs, 1, "{second:?}");
    assert!(
        second
            .pending_jobs
            .iter()
            .all(|attempt| attempt.job_id != job_a),
        "replacement B must not become an authorized prior attempt: {:?}",
        second.pending_jobs
    );
    assert!(second.pending_jobs.iter().any(|attempt| {
        attempt.job_id == job_c
            && attempt.attempt == 1
            && attempt.command_id == command_c
            && attempt.dispatch_attempt == 2
    }));

    // Завершение независимой C не маскирует неизвестную исходную A.
    fs::write(attempt_c.join(state::RESULT), FINISHED_RESULT).unwrap();
    let after_c = fence.status();
    assert_eq!(after_c.drain, DrainState::Unknown, "{after_c:?}");
    assert_eq!(after_c.unknown_jobs, 1, "{after_c:?}");
    assert!(after_c.pending_jobs.is_empty(), "{after_c:?}");

    // Поздний результат B не доказывает завершение A.
    fs::write(attempt_a.join(state::RESULT), FINISHED_RESULT).unwrap();
    let after_b = fence.status();
    assert_eq!(after_b.state, FenceState::Closed);
    assert_eq!(after_b.drain, DrainState::Unknown, "{after_b:?}");
    assert_eq!(after_b.unknown_jobs, 1, "{after_b:?}");
    assert!(after_b.pending_jobs.is_empty(), "{after_b:?}");
    let proof_two = canterlot_proto::job_quiet::release_proof(&[0x32; 32]);
    assert!(
        fence
            .release_bound(
                &release(&fence, round_two.clone()),
                &binding_two,
                &proof_two
            )
            .is_err()
    );
    assert_eq!(managed(&data).status().drain, DrainState::Unknown);

    // Точная A с результатом всё же даёт восстановление.
    write_attempt_spec(&data, job_a, 1, command_a, 1);
    let recovered = fence.status();
    assert_eq!(recovered.drain, DrainState::Drained, "{recovered:?}");
    assert_eq!(recovered.unknown_jobs, 0, "{recovered:?}");
    assert_eq!(
        fence
            .release_bound(&release(&fence, round_two), &binding_two, &proof_two)
            .unwrap()
            .state,
        FenceState::Open
    );
}

#[test]
fn bound_unknown_requires_matching_spec_and_directory_for_valid_result() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let fence = managed(&data);
    let job_id = Uuid::now_v7();
    let command_id = Uuid::now_v7();
    let attempt_dir = write_attempt_spec(&data, job_id, 1, command_id, 1);
    fs::write(attempt_dir.join(state::RESULT), b"{truncated").unwrap();

    let round_one = identity(1);
    let binding_one = binding(0x41);
    let first = fence.begin_with_binding(&round_one, &binding_one).unwrap();
    assert_eq!(first.unknown_jobs, 1, "{first:?}");
    assert_eq!(first.drain, DrainState::Unknown);

    // Валидный результат при чужой спецификации не считается завершением bound-попытки.
    fs::write(attempt_dir.join(state::RESULT), FINISHED_RESULT).unwrap();
    let other_job = Uuid::now_v7();
    // Спецификация с чужим job_id лежит в каталоге job_id.
    let wrong_dir = state::attempt_dir(&data, &job_id.to_string(), 1);
    std::fs::create_dir_all(&wrong_dir).unwrap();
    let wrong_spec = Spec {
        job_id: other_job.to_string(),
        attempt: 1,
        command_id: command_id.to_string(),
        dispatch_attempt: 1,
        workdir: data.parent().unwrap().join("work").display().to_string(),
        allowed_roots: vec![data.parent().unwrap().join("work")],
        shell: "true".into(),
        env: Vec::new(),
        timeout_seconds: 60,
        lease: "none".into(),
        lease_socket: None,
        log_max_bytes: 1024,
        label: "issued".into(),
    };
    state::write_json(&wrong_dir.join(state::SPEC), &wrong_spec).unwrap();
    let mismatch = fence.status();
    assert_eq!(mismatch.state, FenceState::Closed);
    assert_eq!(mismatch.drain, DrainState::Unknown, "{mismatch:?}");
    assert_eq!(mismatch.unknown_jobs, 1, "{mismatch:?}");

    // Новый привязанный раунд тоже сохраняет неизвестность до точной спецификации.
    let round_two = identity(2);
    let binding_two = binding(0x42);
    let next = fence.begin_with_binding(&round_two, &binding_two).unwrap();
    assert_eq!(next.drain, DrainState::Unknown, "{next:?}");
    assert_eq!(next.unknown_jobs, 1, "{next:?}");

    // Точная спецификация каталога снимает неизвестность.
    state::write_json(
        &wrong_dir.join(state::SPEC),
        &Spec {
            job_id: job_id.to_string(),
            ..wrong_spec
        },
    )
    .unwrap();
    let recovered = fence.status();
    assert_eq!(recovered.drain, DrainState::Drained, "{recovered:?}");
    assert_eq!(recovered.unknown_jobs, 0, "{recovered:?}");
    let proof_two = canterlot_proto::job_quiet::release_proof(&[0x42; 32]);
    assert_eq!(
        fence
            .release_bound(&release(&fence, round_two), &binding_two, &proof_two)
            .unwrap()
            .state,
        FenceState::Open
    );
}

#[test]
fn post_handoff_reconcile_proof_releases_exact_bound_fence_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    let fence = managed(&data);
    let first = identity(1);
    let first_binding = binding(0x51);
    assert_eq!(
        fence
            .begin_with_binding(&first, &first_binding)
            .unwrap()
            .state,
        FenceState::Closed
    );
    let restarted = managed(&data);
    assert_ne!(restarted.process_generation(), fence.process_generation());
    let scope = canterlot_proto::job_quiet::scope_digest_hex(&[0x51; 32]);
    let wrong = format!(
        "post_handoff_reconcile:{}",
        canterlot_proto::job_quiet::scope_digest_hex(&[0x52; 32])
    );
    assert!(matches!(
        restarted.release_bound(&release(&restarted, first.clone()), &first_binding, &wrong),
        Err(FenceError::ProofMismatch)
    ));
    let proof = format!("post_handoff_reconcile:{scope}");
    let released = restarted
        .release_bound(&release(&restarted, first.clone()), &first_binding, &proof)
        .unwrap();
    assert_eq!(released.state, FenceState::Open);
    // Точный повтор после рестарта идемпотентен, чужой раунд не трогается.
    let repeated = restarted
        .release_bound(&release(&restarted, first), &first_binding, &proof)
        .unwrap();
    assert_eq!(repeated.state, FenceState::Open);
}
