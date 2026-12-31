use super::*;

use canterlot_hub::maintenance_coordinator::{
    CoordinatorBlocker, CoordinatorError, MaintenanceCoordinator, OperationRequest,
    PreparePbsOutcome, ReconcileOutcome,
};
use canterlot_hub::maintenance_startup::StartupReconcileError;

async fn coordinator_for(
    pool: &PgPool,
    hub: &TestHub,
    dir: &tempfile::TempDir,
) -> MaintenanceCoordinator {
    let config = startup_installer_config(dir);
    MaintenanceCoordinator::new(
        pool.clone(),
        hub.registry.clone(),
        &config,
        hub.installation,
    )
    .await
    .unwrap()
}

fn operation_request(
    hub: &TestHub,
    owner: &MaintenanceOwner,
    target: &DeploymentTarget,
) -> OperationRequest {
    OperationRequest {
        installation_id: owner.installation_id,
        restore_generation: hub.installation.restore_generation,
        operation_id: owner.operation_id,
        round: owner.round,
        coordinator_id: owner.coordinator_id,
        coordinator_generation: owner.coordinator_generation,
        carrier_id: owner.carrier_id,
        target: target.clone(),
    }
}

#[tokio::test]
async fn coordinator_pending_and_claimed_round_parks_finishes_receives_and_dispatches_once() {
    let pool = testkit::db().await;
    let (hub, carrier, runner, carrier_journal, runner_journal) = setup_two_members(&pool).await;
    let (pending_job, pending_command) =
        insert_unresolved_job(&pool, hub.installation.owner_id, carrier.machine_id, false).await;
    let (claimed_job, _claimed_command) =
        insert_unresolved_job(&pool, hub.installation.owner_id, runner.machine_id, true).await;
    sqlx::query(
        "update commands
            set payload = payload || jsonb_build_object(
                'workdir','/tmp/w','shell','true','env','[]'::jsonb,
                'timeout_seconds',60,'lease','none')
          where id=$1",
    )
    .bind(pending_command)
    .execute(&pool)
    .await
    .unwrap();

    let owner = owner_for(&hub, carrier.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request = operation_request(&hub, &owner, &target);
    let dir = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool, &hub, &dir).await;

    let opened = coordinator.open(&request).await.unwrap();
    assert!(!opened.replayed);
    assert_eq!(opened.phase, ExternalPhase::Bound);
    assert!(opened.attempt_id.is_none());
    assert_eq!(opened.binding.owner(), owner);
    assert_eq!(opened.binding.members.len(), 2);
    assert_eq!(opened.binding.target, target);
    assert_eq!(
        opened.binding.restore_generation,
        hub.installation.restore_generation
    );
    let status = coordinator.status().await.unwrap();
    assert_eq!(status.installation_id, hub.installation.installation_id);
    assert_eq!(status.maximum_round, 1);
    assert!(status.last_aborted.is_none());
    let active = status.active.as_ref().expect("active operation");
    assert_eq!(active.phase, ExternalPhase::Bound);
    assert_eq!(active.binding, opened.binding);

    let replayed = coordinator.open(&request).await.unwrap();
    assert!(replayed.replayed);
    assert_eq!(replayed.binding, opened.binding);
    assert_eq!(replayed.phase, ExternalPhase::Bound);
    assert!(replayed.attempt_id.is_none());

    let process_a = Uuid::now_v7();
    let lease_a = Uuid::now_v7();
    let process_b = Uuid::now_v7();
    let lease_b = Uuid::now_v7();
    let peer_a = QuietPeer::connect(
        &hub,
        &carrier,
        peer_spec(carrier_journal, process_a, lease_a, 4),
    )
    .await;
    let peer_b = QuietPeer::connect(
        &hub,
        &runner,
        peer_spec(runner_journal, process_b, lease_b, 4),
    )
    .await;

    let first = coordinator.prepare_pbs_snapshot(&request).await.unwrap();
    match first {
        PreparePbsOutcome::Waiting { blockers } => {
            assert!(blockers.contains(&CoordinatorBlocker::PendingStartParked));
            assert!(blockers.contains(&CoordinatorBlocker::UnresolvedAttempts));
        }
        other => panic!("expected waiting after parking pending start: {other:?}"),
    }
    let pending_state: String = sqlx::query_scalar("select state from jobs where id=$1")
        .bind(pending_job)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(pending_state, "queued");
    let after_park = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(after_park.pending_undelivered_starts, 0, "{after_park:?}");
    assert_eq!(after_park.unresolved_attempts, 1, "{after_park:?}");
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let record = store.inspect().await.unwrap().unwrap();
    assert_eq!(record.phase, Some(ExternalPhase::Bound));
    assert!(record.attempt_id.is_none());
    sync_heartbeat_without_start(&peer_a, 1).await;
    sync_heartbeat_without_start(&peer_b, 1).await;

    finish_claimed_job(&pool, runner.machine_id, claimed_job).await;
    let second = coordinator.prepare_pbs_snapshot(&request).await.unwrap();
    let attempt = match second {
        PreparePbsOutcome::Prepared(attempt) => *attempt,
        other => panic!("expected prepared attempt: {other:?}"),
    };
    assert_eq!(attempt.binding, opened.binding);
    let record = store.inspect().await.unwrap().unwrap();
    assert_eq!(record.phase, Some(ExternalPhase::PbsPending));
    assert_eq!(record.attempt_id, Some(attempt.attempt_id));
    let pending_bytes = std::fs::read(external_record_path(&dir)).unwrap();
    let pending_replay = coordinator.prepare_pbs_snapshot(&request).await.unwrap();
    assert_eq!(
        pending_replay,
        PreparePbsOutcome::Pending {
            attempt_id: attempt.attempt_id
        }
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        pending_bytes
    );

    let receipt = external_receipt(&attempt, &target);
    let pinned = coordinator
        .record_pbs_receipt(&request, &attempt, &receipt)
        .await
        .unwrap();
    assert_eq!(pinned.binding, opened.binding);
    assert_eq!(pinned.attempt_id, attempt.attempt_id);
    assert_eq!(pinned.receipt, receipt);
    let verified_bytes = std::fs::read(external_record_path(&dir)).unwrap();
    let verified_record = store.inspect().await.unwrap().unwrap();
    assert_eq!(verified_record.phase, Some(ExternalPhase::PbsVerified));
    let replayed_pinned = coordinator
        .record_pbs_receipt(&request, &attempt, &receipt)
        .await
        .unwrap();
    assert_eq!(replayed_pinned, pinned);
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        verified_bytes
    );

    assert_eq!(
        coordinator
            .prepare_pbs_snapshot(&request)
            .await
            .unwrap_err(),
        CoordinatorError::AlreadyVerified
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        verified_bytes
    );

    coordinator
        .verify_pbs_continuity(&request, &pinned)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        verified_bytes
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.handoff, maintenance::HandoffState::None);
    let status = coordinator.status().await.unwrap();
    assert_eq!(
        status.active.as_ref().expect("active").phase,
        ExternalPhase::PbsVerified
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        verified_bytes
    );
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap().handoff,
        maintenance::HandoffState::None
    );

    coordinator.fail_next_write();
    let refused = coordinator.dispatch_handoff(&request, &pinned).await;
    assert!(
        matches!(refused, Err(CoordinatorError::StoreIo)),
        "{refused:?}"
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        verified_bytes
    );
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap().handoff,
        maintenance::HandoffState::None
    );

    let decision = coordinator
        .dispatch_handoff(&request, &pinned)
        .await
        .unwrap();
    assert_eq!(decision.owner(), &owner);
    drop(decision);
    let intent_bytes = std::fs::read(external_record_path(&dir)).unwrap();
    let record = store.inspect().await.unwrap().unwrap();
    assert_eq!(record.phase, Some(ExternalPhase::HandoffIntent));
    assert_eq!(record.binding.as_ref(), Some(&opened.binding));
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);
    assert_eq!(fence.owner, owner);

    let replay = coordinator
        .dispatch_handoff(&request, &pinned)
        .await
        .unwrap_err();
    assert_eq!(replay, CoordinatorError::HandoffIntentRecorded);
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        intent_bytes
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);
    assert_eq!(fence.owner, owner);
    let record = store.inspect().await.unwrap().unwrap();
    assert_eq!(record.phase, Some(ExternalPhase::HandoffIntent));
    assert_eq!(record.binding.as_ref(), Some(&opened.binding));

    let other_target = external_target(EXTERNAL_BUILD_B);
    let other_request = OperationRequest {
        target: other_target.clone(),
        ..request.clone()
    };
    let mut other_pin = pinned.clone();
    other_pin.binding.target = other_target.clone();
    other_pin.receipt.identity.notes = format!(
        "pre-{}-{}",
        &other_target.build_identity[..12],
        other_pin.attempt_id
    );
    let refused = coordinator
        .dispatch_handoff(&other_request, &other_pin)
        .await
        .unwrap_err();
    assert_eq!(refused, CoordinatorError::TargetMismatch);
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        intent_bytes
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);
    assert_eq!(fence.owner, owner);
    let record = store.inspect().await.unwrap().unwrap();
    assert_eq!(record.phase, Some(ExternalPhase::HandoffIntent));
    assert_eq!(record.binding.as_ref(), Some(&opened.binding));

    assert_eq!(
        coordinator.abort(&request).await.unwrap_err(),
        CoordinatorError::HandoffIntentRecorded
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        intent_bytes
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);
    assert_eq!(fence.owner, owner);
    let record = store.inspect().await.unwrap().unwrap();
    assert_eq!(record.phase, Some(ExternalPhase::HandoffIntent));
    assert_eq!(record.binding.as_ref(), Some(&opened.binding));
    assert_eq!(
        coordinator.release_after_abort(&request).await.unwrap_err(),
        CoordinatorError::ReleaseNotMatched
    );
    let status = coordinator.status().await.unwrap();
    let active = status.active.as_ref().expect("active");
    assert_eq!(active.phase, ExternalPhase::HandoffIntent);
    assert_eq!(active.binding, opened.binding);

    peer_a.close(&hub, carrier.machine_id).await;
    peer_b.close(&hub, runner.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn coordinator_open_replays_and_rejects_changed_target_and_db_only_hold() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let request = operation_request(&hub, &owner, &target);

    let blocked_dir = tempfile::tempdir().unwrap();
    let blocked = coordinator_for(&pool, &hub, &blocked_dir).await;
    maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let fence_before = maintenance::inspect(&pool).await.unwrap().unwrap();
    let refused = blocked.open(&request).await.unwrap_err();
    assert!(
        matches!(
            refused,
            CoordinatorError::Reconcile(StartupReconcileError::RecordMissing)
        ),
        "{refused:?}"
    );
    assert!(!external_record_path(&blocked_dir).exists());
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap(),
        fence_before
    );

    let pool2 = testkit::db().await;
    let (hub2, machine2, _journal2) = setup(&pool2).await;
    let owner2 = owner_for(&hub2, machine2.machine_id, 1).await;
    let target2 = external_target(EXTERNAL_BUILD_A);
    let request2 = operation_request(&hub2, &owner2, &target2);
    let dir = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool2, &hub2, &dir).await;
    let opened = coordinator.open(&request2).await.unwrap();
    let bound_bytes = std::fs::read(external_record_path(&dir)).unwrap();
    let replay = coordinator.open(&request2).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.binding, opened.binding);
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        bound_bytes
    );

    let mut changed = request2.clone();
    changed.target = external_target(EXTERNAL_BUILD_B);
    let refused = coordinator.open(&changed).await.unwrap_err();
    assert_eq!(refused, CoordinatorError::TargetMismatch);
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        bound_bytes
    );
    assert_eq!(
        coordinator.status().await.unwrap().active.unwrap().binding,
        opened.binding
    );
    finish_hub(hub2).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn coordinator_competing_opens_and_bind_failure_fail_closed() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let config_a = startup_installer_config(&dir);
    let coordinator_a = MaintenanceCoordinator::new(
        pool.clone(),
        hub.registry.clone(),
        &config_a,
        hub.installation,
    )
    .await
    .unwrap();
    let config_b = startup_installer_config(&dir);
    let coordinator_b = MaintenanceCoordinator::new(
        pool.clone(),
        hub.registry.clone(),
        &config_b,
        hub.installation,
    )
    .await
    .unwrap();
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let request_a = operation_request(&hub, &owner, &external_target(EXTERNAL_BUILD_A));
    let request_b = operation_request(&hub, &owner, &external_target(EXTERNAL_BUILD_B));
    let task_a = tokio::spawn({
        let coordinator = coordinator_a.clone();
        let request = request_a.clone();
        async move { coordinator.open(&request).await }
    });
    let task_b = tokio::spawn({
        let coordinator = coordinator_b.clone();
        let request = request_b.clone();
        async move { coordinator.open(&request).await }
    });
    let result_a = within("open a", task_a).await.unwrap();
    let result_b = within("open b", task_b).await.unwrap();
    let mut winners = 0;
    let mut refusals = 0;
    for outcome in [result_a, result_b] {
        match outcome {
            Ok(opened) => {
                winners += 1;
                assert_eq!(opened.binding.owner(), owner);
            }
            Err(_) => refusals += 1,
        }
    }
    assert_eq!(winners, 1);
    assert_eq!(refusals, 1);
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let record = store.inspect().await.unwrap().unwrap();
    assert_eq!(record.phase, Some(ExternalPhase::Bound));
    let binding = record.binding.expect("winner binding");
    assert_eq!(binding.owner(), owner);
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.owner, owner);
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    finish_hub(hub).await;

    let pool2 = testkit::db().await;
    let (hub2, machine2, _journal2) = setup(&pool2).await;
    let dir2 = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool2, &hub2, &dir2).await;
    let owner2 = owner_for(&hub2, machine2.machine_id, 1).await;
    let request2 = operation_request(&hub2, &owner2, &external_target(EXTERNAL_BUILD_A));
    coordinator.fail_next_write();
    let refused = coordinator.open(&request2).await.unwrap_err();
    assert_eq!(refused, CoordinatorError::StoreIo);
    assert!(!external_record_path(&dir2).exists());
    let fence = maintenance::inspect(&pool2).await.unwrap().unwrap();
    assert_eq!(fence.owner, owner2);
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    assert_eq!(fence.handoff, maintenance::HandoffState::None);
    let retry = coordinator.open(&request2).await.unwrap_err();
    assert!(
        matches!(
            retry,
            CoordinatorError::Reconcile(StartupReconcileError::RecordMissing)
        ),
        "{retry:?}"
    );
    assert!(!external_record_path(&dir2).exists());
    assert_eq!(maintenance::inspect(&pool2).await.unwrap().unwrap(), fence);
    finish_hub(hub2).await;
}

#[tokio::test]
async fn coordinator_waits_for_missing_and_unquiet_peer_and_requires_fresh_dispatch() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool, &hub, &dir).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request = operation_request(&hub, &owner, &target);
    coordinator.open(&request).await.unwrap();
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let bound_bytes = std::fs::read(external_record_path(&dir)).unwrap();

    let first = coordinator.prepare_pbs_snapshot(&request).await.unwrap();
    match first {
        PreparePbsOutcome::Waiting { blockers } => {
            assert!(blockers.contains(&CoordinatorBlocker::MissingSession));
        }
        other => panic!("expected missing session wait: {other:?}"),
    }
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        bound_bytes
    );

    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let plain = QuietPeer::connect(
        &hub,
        &machine,
        PeerSpec {
            journal,
            last_seq: 4,
            process_generation: process,
            lease_generation: lease,
            fence_process_generation: process,
            fence_lease_generation: lease,
            offer_quiet: false,
        },
    )
    .await;
    let second = coordinator.prepare_pbs_snapshot(&request).await.unwrap();
    match second {
        PreparePbsOutcome::Waiting { blockers } => {
            assert!(blockers.contains(&CoordinatorBlocker::MissingCapability));
        }
        other => panic!("expected missing capability wait: {other:?}"),
    }
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        bound_bytes
    );
    plain.close(&hub, machine.machine_id).await;

    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let attempt = match coordinator.prepare_pbs_snapshot(&request).await.unwrap() {
        PreparePbsOutcome::Prepared(attempt) => *attempt,
        other => panic!("expected prepared attempt: {other:?}"),
    };
    let receipt = external_receipt(&attempt, &target);
    let pinned = coordinator
        .record_pbs_receipt(&request, &attempt, &receipt)
        .await
        .unwrap();
    let verified_bytes = std::fs::read(external_record_path(&dir)).unwrap();
    peer.close(&hub, machine.machine_id).await;

    assert_eq!(
        coordinator
            .verify_pbs_continuity(&request, &pinned)
            .await
            .unwrap_err(),
        CoordinatorError::QuietBlocked
    );
    assert_eq!(
        coordinator
            .dispatch_handoff(&request, &pinned)
            .await
            .unwrap_err(),
        CoordinatorError::QuietBlocked
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        verified_bytes
    );
    assert_eq!(
        store.inspect().await.unwrap().unwrap().phase,
        Some(ExternalPhase::PbsVerified)
    );
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap().handoff,
        maintenance::HandoffState::None
    );

    let peer2 = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    coordinator
        .verify_pbs_continuity(&request, &pinned)
        .await
        .unwrap();
    let decision = coordinator
        .dispatch_handoff(&request, &pinned)
        .await
        .unwrap();
    assert_eq!(decision.owner(), &owner);
    drop(decision);
    peer2.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn coordinator_rejects_stale_pin_and_generation_drift_without_consuming() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool, &hub, &dir).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request = operation_request(&hub, &owner, &target);
    coordinator.open(&request).await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let attempt = match coordinator.prepare_pbs_snapshot(&request).await.unwrap() {
        PreparePbsOutcome::Prepared(attempt) => *attempt,
        other => panic!("expected prepared attempt: {other:?}"),
    };
    let receipt = external_receipt(&attempt, &target);
    let pinned = coordinator
        .record_pbs_receipt(&request, &attempt, &receipt)
        .await
        .unwrap();
    let verified_bytes = std::fs::read(external_record_path(&dir)).unwrap();
    let store = ExternalStore::open(dir.path()).await.unwrap();

    let mut stale_carrier = pinned.clone();
    stale_carrier.binding.carrier_id = Uuid::now_v7();
    let refused = coordinator
        .verify_pbs_continuity(&request, &stale_carrier)
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused,
            CoordinatorError::NotOwner | CoordinatorError::BindingMismatch
        ),
        "{refused:?}"
    );
    let refused = coordinator
        .dispatch_handoff(&request, &stale_carrier)
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused,
            CoordinatorError::NotOwner | CoordinatorError::BindingMismatch
        ),
        "{refused:?}"
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        verified_bytes
    );

    let mut stale_attempt = pinned.clone();
    stale_attempt.attempt_id = Uuid::now_v7();
    let refused = coordinator
        .verify_pbs_continuity(&request, &stale_attempt)
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused,
            CoordinatorError::ReceiptRejected | CoordinatorError::StoreContradiction
        ),
        "{refused:?}"
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        verified_bytes
    );

    let mut stale_request = request.clone();
    stale_request.coordinator_generation = Uuid::now_v7();
    let refused = coordinator
        .verify_pbs_continuity(&stale_request, &pinned)
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused,
            CoordinatorError::NotOwner | CoordinatorError::BindingMismatch
        ),
        "{refused:?}"
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        verified_bytes
    );

    let new_restore = Uuid::now_v7();
    sqlx::query("update installation set restore_generation=$1")
        .bind(new_restore)
        .execute(&pool)
        .await
        .unwrap();
    let refused = coordinator
        .verify_pbs_continuity(&request, &pinned)
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused,
            CoordinatorError::Reconcile(StartupReconcileError::RestoreGenerationMismatch)
        ),
        "{refused:?}"
    );
    let refused = coordinator
        .dispatch_handoff(&request, &pinned)
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused,
            CoordinatorError::Reconcile(StartupReconcileError::RestoreGenerationMismatch)
        ),
        "{refused:?}"
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        verified_bytes
    );
    assert_eq!(
        store.inspect().await.unwrap().unwrap().phase,
        Some(ExternalPhase::PbsVerified)
    );
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap().handoff,
        maintenance::HandoffState::None
    );
    sqlx::query("update installation set restore_generation=$1")
        .bind(hub.installation.restore_generation)
        .execute(&pool)
        .await
        .unwrap();
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn coordinator_aborts_preintent_releases_exact_round_and_requires_new_backup() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool, &hub, &dir).await;
    let owner1 = owner_for(&hub, machine.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request1 = operation_request(&hub, &owner1, &target);
    let opened = coordinator.open(&request1).await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let attempt1 = match coordinator.prepare_pbs_snapshot(&request1).await.unwrap() {
        PreparePbsOutcome::Prepared(attempt) => *attempt,
        other => panic!("expected prepared attempt: {other:?}"),
    };
    let receipt1 = external_receipt(&attempt1, &target);
    let pinned1 = coordinator
        .record_pbs_receipt(&request1, &attempt1, &receipt1)
        .await
        .unwrap();

    let mut wrong = request1.clone();
    wrong.target = external_target(EXTERNAL_BUILD_B);
    assert_eq!(
        coordinator.abort(&wrong).await.unwrap_err(),
        CoordinatorError::TargetMismatch
    );
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap().state,
        maintenance::MaintenanceState::Held
    );
    peer.close(&hub, machine.machine_id).await;

    let aborted = coordinator.abort(&request1).await.unwrap();
    assert_eq!(aborted.binding, opened.binding);
    assert!(!aborted.released);
    assert!(
        aborted
            .blockers
            .contains(&CoordinatorBlocker::MissingSession)
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Aborted);
    assert_eq!(fence.handoff, maintenance::HandoffState::None);
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let record = store.inspect().await.unwrap().unwrap();
    assert!(record.phase.is_none());
    assert!(record.binding.is_none());
    assert_eq!(record.last_aborted.as_ref(), Some(&opened.binding));
    assert!(coordinator.abort(&request1).await.is_err());
    let status = coordinator.status().await.unwrap();
    assert_eq!(status.maximum_round, 1);
    assert!(status.active.is_none());
    assert_eq!(status.last_aborted.as_ref(), Some(&opened.binding));

    let peer2 = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let released = coordinator.release_after_abort(&request1).await.unwrap();
    assert!(released.released, "{:?}", released.blockers);
    assert!(released.blockers.is_empty());
    let again = coordinator.release_after_abort(&request1).await.unwrap();
    assert!(again.released);

    let owner2 = owner_for(&hub, machine.machine_id, 2).await;
    let request2 = operation_request(&hub, &owner2, &target);
    let opened2 = coordinator.open(&request2).await.unwrap();
    assert!(!opened2.replayed);
    assert_eq!(opened2.phase, ExternalPhase::Bound);
    assert_eq!(opened2.binding.round, 2);
    assert!(
        coordinator
            .verify_pbs_continuity(&request2, &pinned1)
            .await
            .is_err()
    );
    assert!(
        coordinator
            .dispatch_handoff(&request2, &pinned1)
            .await
            .is_err()
    );
    let attempt2 = match coordinator.prepare_pbs_snapshot(&request2).await.unwrap() {
        PreparePbsOutcome::Prepared(attempt) => *attempt,
        other => panic!("expected second round attempt: {other:?}"),
    };
    assert_eq!(attempt2.binding, opened2.binding);
    assert_ne!(attempt2.attempt_id, attempt1.attempt_id);
    let refused = coordinator
        .record_pbs_receipt(&request2, &attempt1, &receipt1)
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused,
            CoordinatorError::NotOwner | CoordinatorError::BindingMismatch
        ),
        "{refused:?}"
    );
    assert_eq!(
        coordinator
            .release_after_abort(&request1)
            .await
            .unwrap_err(),
        CoordinatorError::ReleaseNotMatched
    );
    peer2.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn coordinator_requires_installer_deployment_and_keeps_manual_startup() {
    let pool = testkit::db().await;
    let (hub, _machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let blob = dir.path().join("attachments");
    std::fs::create_dir_all(&blob).unwrap();
    let config = startup_config_with_blob(&dir, &blob, "manual");
    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();
    let Err(refused) = MaintenanceCoordinator::new(
        pool.clone(),
        hub.registry.clone(),
        &config,
        hub.installation,
    )
    .await
    else {
        panic!("manual deployment must not open installer coordinator");
    };
    assert_eq!(refused, CoordinatorError::UnsupportedDeployment);
    finish_hub(hub).await;
}

#[tokio::test]
async fn coordinator_open_excludes_competing_handle_and_keeps_winner_target() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let config_a = startup_installer_config(&dir);
    let coordinator_a = MaintenanceCoordinator::new(
        pool.clone(),
        hub.registry.clone(),
        &config_a,
        hub.installation,
    )
    .await
    .unwrap();
    let config_b = startup_installer_config(&dir);
    let coordinator_b = MaintenanceCoordinator::new(
        pool.clone(),
        hub.registry.clone(),
        &config_b,
        hub.installation,
    )
    .await
    .unwrap();
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let target_a = external_target(EXTERNAL_BUILD_A);
    let target_b = external_target(EXTERNAL_BUILD_B);
    let request_a = operation_request(&hub, &owner, &target_a);
    let request_b = operation_request(&hub, &owner, &target_b);

    let (paused, release) = coordinator_a.pause_next_open_before_begin();
    let task_a = tokio::spawn({
        let coordinator = coordinator_a.clone();
        let request = request_a.clone();
        async move { coordinator.open(&request).await }
    });
    within("open A paused", paused).await.unwrap();
    let result_b = coordinator_b.open(&request_b).await;
    release.send(()).unwrap();
    let result_a = within("open A completion", task_a).await.unwrap();

    let refused_b = match result_b {
        Err(error) => error,
        Ok(opened) => panic!("competing open must be busy, not bind: {opened:?}"),
    };
    assert_eq!(refused_b, CoordinatorError::StoreBusy);
    let opened = result_a.expect("A keeps the target it started");
    assert_eq!(opened.binding.target, target_a);
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let record = store.inspect().await.unwrap().unwrap();
    assert_eq!(
        record.binding.as_ref().map(|binding| &binding.target),
        Some(&target_a)
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.owner, owner);
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    finish_hub(hub).await;
}

#[tokio::test]
async fn coordinator_open_refuses_db_only_same_owner_hold_inserted_before_begin() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool, &hub, &dir).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request = operation_request(&hub, &owner, &target);

    let (paused, release) = coordinator.pause_next_open_before_begin();
    let task = tokio::spawn({
        let coordinator = coordinator.clone();
        let request = request.clone();
        async move { coordinator.open(&request).await }
    });
    within("open paused before begin", paused).await.unwrap();
    maintenance::begin(&pool, &owner, "manual").await.unwrap();
    let fence_before = maintenance::inspect(&pool).await.unwrap().unwrap();
    release.send(()).unwrap();
    let result = within("open completion", task).await.unwrap();

    assert!(
        result.is_err(),
        "DB-only hold must not be adopted: {result:?}"
    );
    assert!(!external_record_path(&dir).exists());
    let store = ExternalStore::open(dir.path()).await.unwrap();
    assert!(store.inspect().await.unwrap().is_none());
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap(),
        fence_before
    );
    finish_hub(hub).await;
}

async fn assert_open_refuses_installation_drift(drift: &'static str) {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool, &hub, &dir).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request = operation_request(&hub, &owner, &target);

    let (paused, release) = coordinator.pause_next_open_before_begin();
    let task = tokio::spawn({
        let coordinator = coordinator.clone();
        let request = request.clone();
        async move { coordinator.open(&request).await }
    });
    within("drift open paused", paused).await.unwrap();
    if drift == "restore" {
        sqlx::query("update installation set restore_generation=$1")
            .bind(Uuid::now_v7())
            .execute(&pool)
            .await
            .unwrap();
    } else {
        let new_owner = Uuid::now_v7();
        sqlx::query("insert into owners(id) values($1)")
            .bind(new_owner)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("update installation set owner_id=$1")
            .bind(new_owner)
            .execute(&pool)
            .await
            .unwrap();
    }
    release.send(()).unwrap();
    let result = within("drift open completion", task).await.unwrap();
    if drift == "restore" {
        sqlx::query("update installation set restore_generation=$1")
            .bind(hub.installation.restore_generation)
            .execute(&pool)
            .await
            .unwrap();
    } else {
        sqlx::query("update installation set owner_id=$1")
            .bind(hub.installation.owner_id)
            .execute(&pool)
            .await
            .unwrap();
    }

    let fences: i64 =
        sqlx::query_scalar("select count(*) from maintenance_fences where installation_id=$1")
            .bind(hub.installation.installation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(result.is_err(), "{drift} drift must not open: {result:?}");
    assert_eq!(fences, 0, "{drift} drift must leave no hold");
    assert!(!external_record_path(&dir).exists(), "{drift}");
    let store = ExternalStore::open(dir.path()).await.unwrap();
    assert!(store.inspect().await.unwrap().is_none(), "{drift}");
    finish_hub(hub).await;
}

#[tokio::test]
async fn coordinator_open_rejects_installation_drift_before_maintenance_lock() {
    assert_open_refuses_installation_drift("restore").await;
    assert_open_refuses_installation_drift("owner").await;
}

#[tokio::test]
async fn coordinator_continuity_rechecks_live_peer_after_pause_without_consuming() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool, &hub, &dir).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request = operation_request(&hub, &owner, &target);
    coordinator.open(&request).await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let attempt = match coordinator.prepare_pbs_snapshot(&request).await.unwrap() {
        PreparePbsOutcome::Prepared(attempt) => *attempt,
        other => panic!("expected prepared attempt: {other:?}"),
    };
    let receipt = external_receipt(&attempt, &target);
    let pinned = coordinator
        .record_pbs_receipt(&request, &attempt, &receipt)
        .await
        .unwrap();
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let verified_bytes = std::fs::read(external_record_path(&dir)).unwrap();

    let (paused, release) = coordinator.pause_next_continuity_before_final_check();
    let task = tokio::spawn({
        let coordinator = coordinator.clone();
        let request = request.clone();
        let pinned = pinned.clone();
        async move { coordinator.verify_pbs_continuity(&request, &pinned).await }
    });
    within("continuity paused", paused).await.unwrap();
    peer.close(&hub, machine.machine_id).await;
    release.send(()).unwrap();
    let result = within("continuity completion", task).await.unwrap();

    assert!(
        matches!(result, Err(CoordinatorError::QuietBlocked)),
        "lost peer after pause must close continuity: {result:?}"
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        verified_bytes
    );
    assert_eq!(
        store.inspect().await.unwrap().unwrap().phase,
        Some(ExternalPhase::PbsVerified)
    );
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap().handoff,
        maintenance::HandoffState::None
    );
    finish_hub(hub).await;
}

use canterlot_hub::maintenance::{TerminalOutcome, reconcile_terminal};
use canterlot_hub::maintenance_external::{
    PinnedSnapshot, ReconciliationEvidence, RollbackEvidence,
};
use canterlot_hub::maintenance_quiet::release_worker_after_reconcile;

async fn dispatch_direct(
    coordinator: &MaintenanceCoordinator,
    request: &OperationRequest,
    owner: &MaintenanceOwner,
    target: &DeploymentTarget,
) -> PinnedSnapshot {
    coordinator.open(request).await.unwrap();
    let attempt = match coordinator.prepare_pbs_snapshot(request).await.unwrap() {
        PreparePbsOutcome::Prepared(attempt) => *attempt,
        other => panic!("expected prepared attempt: {other:?}"),
    };
    let receipt = external_receipt(&attempt, target);
    let pinned = coordinator
        .record_pbs_receipt(request, &attempt, &receipt)
        .await
        .unwrap();
    let decision = coordinator
        .dispatch_handoff(request, &pinned)
        .await
        .unwrap();
    assert_eq!(decision.owner(), owner);
    pinned
}

#[tokio::test]
async fn coordinator_reconcile_updated_after_restart_releases_once_and_keeps_new_round() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool, &hub, &dir).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request = operation_request(&hub, &owner, &target);
    coordinator.open(&request).await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let attempt = match coordinator.prepare_pbs_snapshot(&request).await.unwrap() {
        PreparePbsOutcome::Prepared(attempt) => *attempt,
        other => panic!("expected prepared attempt: {other:?}"),
    };
    let receipt = external_receipt(&attempt, &target);
    let pinned = coordinator
        .record_pbs_receipt(&request, &attempt, &receipt)
        .await
        .unwrap();
    coordinatordecision(&coordinator, &request, &pinned, &owner).await;
    peer.close(&hub, machine.machine_id).await;

    let intent_bytes = std::fs::read(external_record_path(&dir)).unwrap();
    let missing = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap();
    assert!(!missing.released);
    assert!(
        missing
            .blockers
            .contains(&CoordinatorBlocker::MissingSession),
        "{missing:?}"
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        intent_bytes
    );
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap().handoff,
        maintenance::HandoffState::Unknown
    );

    // Законный рестарт воркера: новое соединение, процесс и аренда, старые поколения
    // запрета на диске. Свежая сверка не требует прежней сессии или токена.
    let process2 = Uuid::now_v7();
    let lease2 = Uuid::now_v7();
    let restarted = QuietPeer::connect(
        &hub,
        &machine,
        PeerSpec {
            journal,
            last_seq: 4,
            process_generation: process2,
            lease_generation: lease2,
            fence_process_generation: process,
            fence_lease_generation: lease,
            offer_quiet: true,
        },
    )
    .await;
    restarted.set_worker_version("0.0.1");
    let wrong_version = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap();
    assert!(!wrong_version.released);
    assert!(
        wrong_version
            .blockers
            .contains(&CoordinatorBlocker::WorkerVersionMismatch),
        "{wrong_version:?}"
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        intent_bytes
    );
    restarted.set_worker_version(env!("CARGO_PKG_VERSION"));

    let reconciled = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap();
    assert_eq!(
        reconciled,
        ReconcileOutcome {
            outcome: TerminalOutcome::Updated,
            released: true,
            blockers: Vec::new(),
        }
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Reconciled);
    assert_eq!(fence.terminal_outcome, Some(TerminalOutcome::Updated));
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);
    assert!(fence.reconciled_at.is_some());
    let record = ExternalStore::open(dir.path())
        .await
        .unwrap()
        .inspect()
        .await
        .unwrap()
        .unwrap();
    assert!(record.phase.is_none());
    assert!(record.binding.is_none());
    assert!(record.last_aborted.is_none());
    let last = record.last_reconciled.expect("durable outcome");
    assert_eq!(last.outcome, TerminalOutcome::Updated);
    assert_eq!(last.binding, pinned.binding);
    assert_eq!(last.attempt_id, pinned.attempt_id);
    assert_eq!(last.issued_unix, pinned.issued_unix);
    assert_eq!(last.receipt, pinned.receipt);
    let terminal_bytes = std::fs::read(external_record_path(&dir)).unwrap();

    let replay = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap();
    assert!(replay.released);
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        terminal_bytes
    );
    let after_replay = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(after_replay.reconciled_at, fence.reconciled_at);
    assert_eq!(
        after_replay.state,
        maintenance::MaintenanceState::Reconciled
    );

    // Новый раунд не наследует старый исход и не снимается повтором старой сверки.
    let owner2 = owner_for(&hub, machine.machine_id, 2).await;
    let request2 = operation_request(&hub, &owner2, &target);
    coordinator.open(&request2).await.unwrap();
    let latest_before = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(latest_before.owner.round, 2);
    assert_eq!(latest_before.state, maintenance::MaintenanceState::Held);
    assert_eq!(latest_before.handoff, maintenance::HandoffState::None);
    let old_retry = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap();
    assert!(old_retry.released);
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap(),
        latest_before
    );
    let record_after = ExternalStore::open(dir.path())
        .await
        .unwrap()
        .inspect()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        record_after.binding.as_ref().map(|binding| binding.round),
        Some(2)
    );
    assert_eq!(
        record_after
            .last_reconciled
            .as_ref()
            .map(|item| item.binding.round),
        Some(1)
    );
    restarted.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

async fn coordinatordecision(
    coordinator: &MaintenanceCoordinator,
    request: &OperationRequest,
    pinned: &PinnedSnapshot,
    owner: &MaintenanceOwner,
) {
    let decision = coordinator.dispatch_handoff(request, pinned).await.unwrap();
    assert_eq!(decision.owner(), owner);
}

#[tokio::test]
async fn coordinator_reconcile_partial_release_retries_and_startup_keeps_pending_hold() {
    let pool = testkit::db().await;
    let (hub, carrier, runner, carrier_journal, runner_journal) = setup_two_members(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool, &hub, &dir).await;
    let owner = owner_for(&hub, carrier.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request = operation_request(&hub, &owner, &target);
    coordinator.open(&request).await.unwrap();
    let process_a = Uuid::now_v7();
    let lease_a = Uuid::now_v7();
    let process_b = Uuid::now_v7();
    let lease_b = Uuid::now_v7();
    let peer_a = QuietPeer::connect(
        &hub,
        &carrier,
        peer_spec(carrier_journal, process_a, lease_a, 4),
    )
    .await;
    let peer_b = QuietPeer::connect(
        &hub,
        &runner,
        peer_spec(runner_journal, process_b, lease_b, 4),
    )
    .await;
    let pinned = dispatch_direct(&coordinator, &request, &owner, &target).await;
    let intent_bytes = std::fs::read(external_record_path(&dir)).unwrap();

    peer_b.set_mode(Mode::Silent);
    let incomplete = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap();
    assert!(!incomplete.released);
    assert!(
        incomplete
            .blockers
            .contains(&CoordinatorBlocker::RequestFailed),
        "{incomplete:?}"
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        intent_bytes
    );
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap().handoff,
        maintenance::HandoffState::Unknown
    );
    peer_b.set_mode(Mode::SilentRelease);

    let partial = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap();
    assert!(!partial.released);
    assert!(
        partial
            .blockers
            .contains(&CoordinatorBlocker::RequestFailed),
        "{partial:?}"
    );
    let pending_record = std::fs::read(external_record_path(&dir)).unwrap();
    assert_ne!(pending_record, intent_bytes);
    let pending_view = ExternalStore::open(dir.path())
        .await
        .unwrap()
        .inspect()
        .await
        .unwrap()
        .unwrap();
    assert!(pending_view.phase.is_none());
    assert!(pending_view.binding.is_none());
    assert_eq!(
        pending_view
            .last_reconciled
            .as_ref()
            .map(|item| item.outcome),
        Some(TerminalOutcome::Updated)
    );
    let held = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(held.state, maintenance::MaintenanceState::Held);
    assert_eq!(held.handoff, maintenance::HandoffState::Unknown);
    let config = startup_installer_config(&dir);
    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();
    assert_eq!(maintenance::inspect(&pool).await.unwrap().unwrap(), held);

    peer_b.set_mode(Mode::Drained);
    let completed = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap();
    assert!(completed.released, "{completed:?}");
    assert!(completed.blockers.is_empty());
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        pending_record
    );
    let terminal = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(terminal.state, maintenance::MaintenanceState::Reconciled);
    assert_eq!(terminal.terminal_outcome, Some(TerminalOutcome::Updated));
    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();

    sqlx::query(
        "update maintenance_fences
            set terminal_outcome='rolled_back'
          where installation_id=$1 and round=$2",
    )
    .bind(owner.installation_id)
    .bind(owner.round)
    .execute(&pool)
    .await
    .unwrap();
    let refused = reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .expect_err("mismatched durable outcome must block startup");
    assert_eq!(refused, StartupReconcileError::StateMismatch);
    sqlx::query(
        "update maintenance_fences
            set terminal_outcome='updated'
          where installation_id=$1 and round=$2",
    )
    .bind(owner.installation_id)
    .bind(owner.round)
    .execute(&pool)
    .await
    .unwrap();
    reconcile_installer_startup(&pool, &config, &hub.installation)
        .await
        .unwrap();

    peer_a.close(&hub, carrier.machine_id).await;
    peer_b.close(&hub, runner.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn coordinator_reconcile_rollback_requires_exact_evidence_and_ties_to_pin() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool, &hub, &dir).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let target = DeploymentTarget {
        version: "9.9.9".into(),
        build_identity: EXTERNAL_BUILD_A.into(),
    };
    let request = operation_request(&hub, &owner, &target);
    coordinator.open(&request).await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let attempt = match coordinator.prepare_pbs_snapshot(&request).await.unwrap() {
        PreparePbsOutcome::Prepared(attempt) => *attempt,
        other => panic!("expected prepared attempt: {other:?}"),
    };
    let receipt = external_receipt(&attempt, &target);
    let pinned = coordinator
        .record_pbs_receipt(&request, &attempt, &receipt)
        .await
        .unwrap();
    let before_intent = std::fs::read(external_record_path(&dir)).unwrap();
    let oid: i64 =
        sqlx::query_scalar("select oid::bigint from pg_database where datname=current_database()")
            .fetch_one(&pool)
            .await
            .unwrap();
    let database_oid = u32::try_from(oid).unwrap();
    let evidence = ReconciliationEvidence::RolledBack(RollbackEvidence {
        record_id: Uuid::now_v7(),
        record_target: "9.9.9".into(),
        record_previous: env!("CARGO_PKG_VERSION").into(),
        record_result: "RolledBack".into(),
        record_phase: "done".into(),
        database_oid,
    });
    let early = coordinator
        .reconcile_handoff(&request, &pinned, &evidence)
        .await
        .unwrap_err();
    assert_eq!(early, CoordinatorError::ReconcileNotAllowed);
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        before_intent
    );
    let decision = coordinator
        .dispatch_handoff(&request, &pinned)
        .await
        .unwrap();
    assert_eq!(decision.owner(), &owner);
    drop(decision);

    let updated = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap_err();
    assert_eq!(updated, CoordinatorError::OutcomeMismatch);

    let base_rollback = match &evidence {
        ReconciliationEvidence::RolledBack(rollback) => rollback.clone(),
        _ => unreachable!(),
    };
    let wrong_oid = ReconciliationEvidence::RolledBack(RollbackEvidence {
        database_oid: database_oid.wrapping_add(1),
        ..base_rollback.clone()
    });
    let refused = coordinator
        .reconcile_handoff(&request, &pinned, &wrong_oid)
        .await
        .unwrap_err();
    assert_eq!(refused, CoordinatorError::OutcomeMismatch);
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap().handoff,
        maintenance::HandoffState::Unknown
    );
    let wrong_target = ReconciliationEvidence::RolledBack(RollbackEvidence {
        record_target: "8.8.8".into(),
        ..base_rollback.clone()
    });
    let refused = coordinator
        .reconcile_handoff(&request, &pinned, &wrong_target)
        .await
        .unwrap_err();
    assert_eq!(refused, CoordinatorError::InvalidInput);

    let completed = coordinator
        .reconcile_handoff(&request, &pinned, &evidence)
        .await
        .unwrap();
    assert_eq!(
        completed,
        ReconcileOutcome {
            outcome: TerminalOutcome::RolledBack,
            released: true,
            blockers: Vec::new(),
        }
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Reconciled);
    assert_eq!(fence.terminal_outcome, Some(TerminalOutcome::RolledBack));
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);
    let record = ExternalStore::open(dir.path())
        .await
        .unwrap()
        .inspect()
        .await
        .unwrap()
        .unwrap();
    let last = record.last_reconciled.expect("rollback outcome");
    assert_eq!(last.outcome, TerminalOutcome::RolledBack);
    assert_eq!(last.rollback, evidence.rollback().cloned());
    let idempotent = coordinator
        .reconcile_handoff(&request, &pinned, &evidence)
        .await
        .unwrap();
    assert!(idempotent.released);
    let terminal_bytes = std::fs::read(external_record_path(&dir)).unwrap();
    let other_record = ReconciliationEvidence::RolledBack(RollbackEvidence {
        record_id: Uuid::from_u128(1),
        ..base_rollback
    });
    for (candidate, expected) in [
        (&wrong_oid, CoordinatorError::OutcomeMismatch),
        (&other_record, CoordinatorError::ReconcileConflict),
    ] {
        let refused = coordinator
            .reconcile_handoff(&request, &pinned, candidate)
            .await
            .unwrap_err();
        assert_eq!(refused, expected);
        assert_eq!(
            std::fs::read(external_record_path(&dir)).unwrap(),
            terminal_bytes
        );
        assert_eq!(maintenance::inspect(&pool).await.unwrap().unwrap(), fence);
    }
    let replay = coordinator
        .reconcile_handoff(&request, &pinned, &evidence)
        .await
        .unwrap();
    assert_eq!(replay, completed);
    // Старое снятие до передачи не открывает терминальный раунд.
    let abort = maintenance::abort_pre_handoff(&pool, &owner, "late")
        .await
        .unwrap_err();
    assert!(matches!(
        abort,
        maintenance::MaintenanceError::AlreadyReconciled
    ));
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn direct_reconcile_terminal_is_owner_scoped_and_requires_unknown_work_clear() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let view = maintenance::begin(&pool, &owner, "upgrade").await.unwrap();
    let refused = reconcile_terminal(
        &pool,
        &owner,
        &view.members,
        &view.scope_digest,
        TerminalOutcome::Updated,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        refused,
        maintenance::MaintenanceError::NotReconcilable
    ));
    maintenance::mark_handoff_unknown(&pool, &owner)
        .await
        .unwrap();
    let mut wrong_members = view.members.clone();
    wrong_members[0].admission_generation += 1;
    let refused = reconcile_terminal(
        &pool,
        &owner,
        &wrong_members,
        &view.scope_digest,
        TerminalOutcome::Updated,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        refused,
        maintenance::MaintenanceError::ScopeMismatch
    ));
    let terminal = reconcile_terminal(
        &pool,
        &owner,
        &view.members,
        &view.scope_digest,
        TerminalOutcome::Updated,
    )
    .await
    .unwrap();
    assert_eq!(terminal.state, maintenance::MaintenanceState::Reconciled);
    assert_eq!(terminal.terminal_outcome, Some(TerminalOutcome::Updated));
    let repeated = reconcile_terminal(
        &pool,
        &owner,
        &view.members,
        &view.scope_digest,
        TerminalOutcome::Updated,
    )
    .await
    .unwrap();
    assert_eq!(repeated.reconciled_at, terminal.reconciled_at);
    let conflict = reconcile_terminal(
        &pool,
        &owner,
        &view.members,
        &view.scope_digest,
        TerminalOutcome::RolledBack,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        conflict,
        maintenance::MaintenanceError::ReconcileConflict
    ));
    let released =
        release_worker_after_reconcile(&pool, &hub.registry, &owner, env!("CARGO_PKG_VERSION"))
            .await
            .unwrap();
    assert!(!released.released);
    finish_hub(hub).await;
}

#[tokio::test]
async fn coordinator_reconcile_blocks_old_db_contradiction_and_changed_membership() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool, &hub, &dir).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request = operation_request(&hub, &owner, &target);
    coordinator.open(&request).await.unwrap();
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let pinned = dispatch_direct(&coordinator, &request, &owner, &target).await;
    let intent_bytes = std::fs::read(external_record_path(&dir)).unwrap();

    sqlx::query(
        "update maintenance_fences
            set handoff='none', handoff_unknown_at=null
          where installation_id=$1 and round=$2",
    )
    .bind(owner.installation_id)
    .bind(owner.round)
    .execute(&pool)
    .await
    .unwrap();
    let refused = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap_err();
    assert_eq!(refused.code(), "maintenance_not_reconcilable");
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        intent_bytes
    );
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap().handoff,
        maintenance::HandoffState::None
    );
    sqlx::query(
        "update maintenance_fences
            set handoff='unknown', handoff_unknown_at=clock_timestamp()
          where installation_id=$1 and round=$2",
    )
    .bind(owner.installation_id)
    .bind(owner.round)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "update machines
            set remote_admission_generation = remote_admission_generation + 1
          where id=$1",
    )
    .bind(machine.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    let refused = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap_err();
    assert_eq!(refused.code(), "maintenance_membership_changed");
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        intent_bytes
    );
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap().state,
        maintenance::MaintenanceState::Held
    );
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn coordinator_reconcile_allows_compatible_runner_but_requires_exact_carrier() {
    let pool = testkit::db().await;
    let (hub, carrier, runner, carrier_journal, runner_journal) = setup_two_members(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool, &hub, &dir).await;
    let owner = owner_for(&hub, carrier.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request = operation_request(&hub, &owner, &target);
    coordinator.open(&request).await.unwrap();
    let process_a = Uuid::now_v7();
    let lease_a = Uuid::now_v7();
    let process_b = Uuid::now_v7();
    let lease_b = Uuid::now_v7();
    let peer_a = QuietPeer::connect(
        &hub,
        &carrier,
        peer_spec(carrier_journal, process_a, lease_a, 4),
    )
    .await;
    let peer_b = QuietPeer::connect(
        &hub,
        &runner,
        peer_spec(runner_journal, process_b, lease_b, 4),
    )
    .await;
    let pinned = dispatch_direct(&coordinator, &request, &owner, &target).await;
    let intent_bytes = std::fs::read(external_record_path(&dir)).unwrap();

    peer_b.set_worker_version("");
    let missing_version = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap();
    assert!(!missing_version.released);
    assert!(
        missing_version
            .blockers
            .contains(&CoordinatorBlocker::WorkerVersionMismatch),
        "{missing_version:?}"
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        intent_bytes
    );

    peer_b.set_worker_version("not-version");
    let invalid_version = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap();
    assert!(!invalid_version.released);
    assert!(
        invalid_version
            .blockers
            .contains(&CoordinatorBlocker::WorkerVersionMismatch),
        "{invalid_version:?}"
    );

    peer_b.set_mode(Mode::Silent);
    let no_reply = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap();
    assert!(!no_reply.released);
    assert!(
        no_reply
            .blockers
            .contains(&CoordinatorBlocker::RequestFailed),
        "{no_reply:?}"
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        intent_bytes
    );
    peer_b.set_mode(Mode::Drained);

    peer_b.set_worker_version("1.80.0");
    peer_a.set_worker_version("1.80.0");
    let wrong_carrier = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap();
    assert!(!wrong_carrier.released);
    assert!(
        wrong_carrier
            .blockers
            .contains(&CoordinatorBlocker::WorkerVersionMismatch),
        "{wrong_carrier:?}"
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        intent_bytes
    );

    peer_a.set_worker_version(env!("CARGO_PKG_VERSION"));
    let completed = coordinator
        .reconcile_handoff(&request, &pinned, &ReconciliationEvidence::Updated)
        .await
        .unwrap();
    assert!(completed.released, "{completed:?}");
    assert!(completed.blockers.is_empty());
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Reconciled);
    assert_eq!(fence.terminal_outcome, Some(TerminalOutcome::Updated));
    peer_a.close(&hub, carrier.machine_id).await;
    peer_b.close(&hub, runner.machine_id).await;
    finish_hub(hub).await;
}

async fn dispatch_queued(pool: &PgPool, machine: Uuid, job: Uuid) -> i64 {
    canterlot_hub::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            canterlot_hub::inplace_jobs::dispatch_machine_in_tx(conn, machine, Uuid::now_v7()).await?;
            sqlx::query_scalar("select count(*) from commands where kind='start_inplace_job' and payload->>'job_id'=$1")
                .bind(job.to_string()).fetch_one(conn).await
        })
    }).await.unwrap()
}

#[tokio::test]
async fn immediate_abort_retries_exact_release_before_next_round() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool, &hub, &dir).await;
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request = operation_request(&hub, &owner, &target);
    let opened = coordinator.open(&request).await.unwrap();
    let peer = QuietPeer::connect(
        &hub,
        &machine,
        peer_spec(journal, Uuid::now_v7(), Uuid::now_v7(), 4),
    )
    .await;
    peer.set_mode(Mode::MalformedChallenge);
    let aborted = coordinator.abort(&request).await.unwrap();
    assert_eq!(aborted.binding, opened.binding);
    assert!(!aborted.released);
    assert_eq!(peer.requests().len(), 1);
    assert_eq!(peer.requests()[0].action, JobQuietAction::Release as i32);
    assert!(
        maintenance::owner_status(&pool, hub.installation.owner_id)
            .await
            .unwrap()
            .active
    );
    peer.set_mode(Mode::Drained);
    let mut end = None;
    for _ in 0..2 {
        assert!(
            coordinator
                .release_after_abort(&request)
                .await
                .unwrap()
                .released
        );
        let timestamp: DateTime<Utc> = sqlx::query_scalar("select abort_released_at from maintenance_fences where round=1 and not dispatch_blocked")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(*end.get_or_insert(timestamp), timestamp);
    }
    let next = owner_for(&hub, machine.machine_id, 2).await;
    coordinator
        .open(&operation_request(&hub, &next, &target))
        .await
        .unwrap();
    assert!(coordinator.release_after_abort(&request).await.is_err());
    peer.close(&hub, machine.machine_id).await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn abort_keeps_queue_closed_across_partial_and_lost_release() {
    let pool = testkit::db().await;
    let (hub, carrier, runner, a, b) = setup_two_members(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let coordinator = coordinator_for(&pool, &hub, &dir).await;
    let owner = owner_for(&hub, carrier.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request = operation_request(&hub, &owner, &target);
    coordinator.open(&request).await.unwrap();
    let peer = QuietPeer::connect(
        &hub,
        &carrier,
        peer_spec(a, Uuid::now_v7(), Uuid::now_v7(), 4),
    )
    .await;
    assert!(matches!(
        coordinator.prepare_pbs_snapshot(&request).await.unwrap(),
        PreparePbsOutcome::Waiting { .. }
    ));
    assert_eq!(peer.requests().len(), 1);
    let job = Uuid::now_v7();
    sqlx::query("insert into jobs (id,owner_id,domain,machine_id,workdir,shell,timeout_seconds,state,attempt)
        values ($1,$2,'personal',$3,'/tmp/w','true',60,'queued',1)")
        .bind(job).bind(hub.installation.owner_id).bind(runner.machine_id).execute(&pool).await.unwrap();
    assert!(!coordinator.abort(&request).await.unwrap().released);
    assert_eq!(peer.state.fence_open.load(Ordering::SeqCst), 1);
    let coordinator = coordinator_for(&pool, &hub, &dir).await;
    let status = maintenance::owner_status(&pool, hub.installation.owner_id)
        .await
        .unwrap();
    assert!(status.active && status.queued_jobs.iter().any(|row| row.id == job));
    assert_eq!(dispatch_queued(&pool, runner.machine_id, job).await, 0);
    let next = owner_for(&hub, carrier.machine_id, 2).await;
    assert!(
        coordinator
            .open(&operation_request(&hub, &next, &target))
            .await
            .is_err()
    );
    let missing = QuietPeer::connect(
        &hub,
        &runner,
        peer_spec(b, Uuid::now_v7(), Uuid::now_v7(), 4),
    )
    .await;
    missing.set_mode(Mode::Hold);
    let mut retry = Box::pin(coordinator.release_after_abort(&request));
    tokio::select! {
        result = &mut retry => panic!("early release: {result:?}"),
        _ = missing.wait_seen(1) => {}
    }
    sync_heartbeat_without_start(&peer, 1).await;
    assert!(missing.start_commands().is_empty());
    // Воркер применил снятие, но ответ потерян до передачи в поток.
    let lost = make_reply(&missing.requests()[0], &missing.state, Mode::Drained);
    assert_eq!(lost.state, JobQuietFenceState::Open as i32);
    missing.close(&hub, runner.machine_id).await;
    assert!(!retry.await.unwrap().released);
    assert!(
        maintenance::owner_status(&pool, hub.installation.owner_id)
            .await
            .unwrap()
            .active
    );
    let back = QuietPeer::connect(
        &hub,
        &runner,
        peer_spec(b, Uuid::now_v7(), Uuid::now_v7(), 4),
    )
    .await;
    assert_eq!(dispatch_queued(&pool, runner.machine_id, job).await, 0);
    sync_heartbeat_without_start(&back, 1).await;
    assert!(
        coordinator
            .release_after_abort(&request)
            .await
            .unwrap()
            .released
    );
    assert!(
        !maintenance::owner_status(&pool, hub.installation.owner_id)
            .await
            .unwrap()
            .active
    );
    assert_eq!(dispatch_queued(&pool, runner.machine_id, job).await, 1);
    back.close(&hub, runner.machine_id).await;
    peer.close(&hub, carrier.machine_id).await;
    finish_hub(hub).await;
}
