use super::*;

use std::{os::unix::fs::PermissionsExt, path::Path};

use canterlot_hub::{
    maintenance_coordinator::{MaintenanceCoordinator, OperationRequest},
    maintenance_transport::{
        MAX_REQUEST_BYTES, MaintenanceTransportServer, TRANSPORT_SOCKET, TransportError,
        TransportLayout,
    },
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};
use tokio_util::sync::CancellationToken;

fn request_for(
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

fn operation_json(request: &OperationRequest) -> Value {
    json!({
        "installation_id": request.installation_id.to_string(),
        "restore_generation": request.restore_generation.to_string(),
        "operation_id": request.operation_id.to_string(),
        "round": request.round,
        "coordinator_id": request.coordinator_id.to_string(),
        "coordinator_generation": request.coordinator_generation.to_string(),
        "carrier_id": request.carrier_id.to_string(),
        "target": {
            "version": request.target.version,
            "build_identity": request.target.build_identity,
        }
    })
}

fn request_with(command: &str, id: Uuid, operation: Option<&Value>) -> Value {
    let mut request = json!({
        "version": 1,
        "request_id": id.to_string(),
        "command": command,
    });
    if let Some(operation) = operation {
        request["operation"] = operation.clone();
    }
    request
}

struct RunningTransport {
    coordinator: MaintenanceCoordinator,
    shutdown: CancellationToken,
    handle: tokio::task::JoinHandle<Result<(), TransportError>>,
    layout: TransportLayout,
    finished: tokio::sync::mpsc::UnboundedReceiver<()>,
}

impl RunningTransport {
    async fn stop(self) {
        self.shutdown.cancel();
        within("transport shutdown", self.handle)
            .await
            .unwrap()
            .unwrap();
    }
}

async fn start_transport(
    pool: &PgPool,
    hub: &TestHub,
    dir: &tempfile::TempDir,
) -> RunningTransport {
    let config = startup_installer_config(dir);
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o750)).unwrap();
    let layout = TransportLayout::from_hub_config(&config)
        .unwrap()
        .expect("installer layout");
    let coordinator = MaintenanceCoordinator::new(
        pool.clone(),
        hub.registry.clone(),
        &config,
        hub.installation,
    )
    .await
    .unwrap();
    let mut server =
        MaintenanceTransportServer::bind(coordinator.clone(), hub.registry.clone(), layout.clone())
            .await
            .unwrap();
    let finished = server.testkit_report_connection_finished();
    let shutdown = CancellationToken::new();
    let handle = tokio::spawn(server.serve(shutdown.clone()));
    RunningTransport {
        coordinator,
        shutdown,
        handle,
        layout,
        finished,
    }
}

async fn raw_exchange(socket: &Path, bytes: &[u8]) -> Vec<u8> {
    let mut stream = UnixStream::connect(socket).await.unwrap();
    within("raw exchange", async {
        let _ = stream.write_all(bytes).await;
        let _ = stream.shutdown().await;
        let mut out = Vec::new();
        let _ = stream.read_to_end(&mut out).await;
        out
    })
    .await
}

async fn rpc_call(socket: &Path, request: &Value) -> Value {
    let raw = raw_exchange(socket, request.to_string().as_bytes()).await;
    assert!(!raw.is_empty(), "server closed without a reply");
    serde_json::from_slice(&raw).unwrap()
}

fn error_code(reply: &Value) -> &str {
    assert_eq!(reply["ok"], json!(false), "{reply}");
    assert!(reply.get("result").is_none(), "{reply}");
    reply["error"]["code"].as_str().unwrap()
}

#[tokio::test]
async fn transport_status_rejects_bad_requests_before_coordinator() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let running = start_transport(&pool, &hub, &dir).await;
    let socket = running.layout.socket();

    let id = Uuid::now_v7();
    let status = rpc_call(&socket, &request_with("status", id, None)).await;
    assert_eq!(status["version"], json!(1));
    assert_eq!(status["request_id"], json!(id.to_string()));
    assert_eq!(status["ok"], json!(true));
    assert_eq!(status["result"]["outcome"], json!("status"));
    let payload = &status["result"]["payload"];
    assert_eq!(
        payload["installation_id"],
        json!(hub.installation.installation_id.to_string())
    );
    assert_eq!(
        payload["restore_generation"],
        json!(hub.installation.restore_generation.to_string())
    );
    assert_eq!(payload["maximum_round"], json!(0));
    let payload_object = payload.as_object().unwrap();
    assert!(payload_object.contains_key("active"));
    assert!(payload_object.contains_key("last_aborted"));
    assert!(payload["active"].is_null());
    assert!(payload["last_aborted"].is_null());

    let unknown = rpc_call(&socket, &request_with("bogus", Uuid::now_v7(), None)).await;
    assert_eq!(error_code(&unknown), "protocol_unknown_command");
    let unsupported = rpc_call(
        &socket,
        &json!({
            "version": 2,
            "request_id": Uuid::now_v7().to_string(),
            "command": "status"
        }),
    )
    .await;
    assert_eq!(error_code(&unsupported), "protocol_unsupported_version");

    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request = request_for(&hub, &owner, &target);
    let mut bad_operation = operation_json(&request);
    bad_operation["round"] = json!(0);
    let bad = rpc_call(
        &socket,
        &request_with("open", Uuid::now_v7(), Some(&bad_operation)),
    )
    .await;
    assert_eq!(error_code(&bad), "protocol_invalid_request");
    assert!(maintenance::inspect(&pool).await.unwrap().is_none());

    let mut unknown_nested = operation_json(&request);
    unknown_nested["target"]["extra"] = json!(true);
    assert!(
        raw_exchange(
            &socket,
            request_with("open", Uuid::now_v7(), Some(&unknown_nested))
                .to_string()
                .as_bytes(),
        )
        .await
        .is_empty()
    );
    assert!(maintenance::inspect(&pool).await.unwrap().is_none());

    let extra_id = Uuid::now_v7();
    let extra =
        format!(r#"{{"version":1,"request_id":"{extra_id}","command":"status","extra":1}}"#);
    assert!(raw_exchange(&socket, extra.as_bytes()).await.is_empty());
    let duplicate = format!(
        r#"{{"version":1,"request_id":"{extra_id}","request_id":"{extra_id}","command":"status"}}"#
    );
    assert!(raw_exchange(&socket, duplicate.as_bytes()).await.is_empty());
    let null_field =
        format!(r#"{{"version":1,"request_id":"{extra_id}","command":"status","operation":null}}"#);
    assert!(
        raw_exchange(&socket, null_field.as_bytes())
            .await
            .is_empty()
    );
    assert!(
        raw_exchange(&socket, br#"{"version":1,"request_id":"#)
            .await
            .is_empty()
    );
    let trailing = format!(
        r#"{{"version":1,"request_id":"{extra_id}","command":"status"}}{{"version":1,"request_id":"{extra_id}","command":"status"}}"#
    );
    assert!(raw_exchange(&socket, trailing.as_bytes()).await.is_empty());
    let oversized = vec![b' '; MAX_REQUEST_BYTES + 1];
    assert!(raw_exchange(&socket, &oversized).await.is_empty());

    let closed = UnixStream::connect(&socket).await.unwrap();
    drop(closed);

    let after = rpc_call(&socket, &request_with("status", Uuid::now_v7(), None)).await;
    assert_eq!(after["ok"], json!(true));
    assert_eq!(after["result"]["payload"]["maximum_round"], json!(0));
    assert!(after["result"]["payload"]["active"].is_null());
    running.stop().await;
    finish_hub(hub).await;
}

struct DispatchReady {
    operation: Value,
    binding: Value,
    attempt_id: String,
    pin: Value,
    peer: QuietPeer,
    running: RunningTransport,
}

type WithdrawalSnapshot = (
    Uuid,
    Uuid,
    i64,
    Uuid,
    Uuid,
    Uuid,
    Uuid,
    i32,
    Uuid,
    i32,
    String,
);

async fn prepare_dispatch_flow(
    pool: &PgPool,
    hub: &TestHub,
    machine: &NewMachine,
    journal: Uuid,
    dir: &tempfile::TempDir,
    target: &DeploymentTarget,
) -> DispatchReady {
    let running = start_transport(pool, hub, dir).await;
    let socket = running.layout.socket();
    let owner = owner_for(hub, machine.machine_id, 1).await;
    let request = request_for(hub, &owner, target);
    let operation = operation_json(&request);

    let (pending_job, pending_command) =
        insert_unresolved_job(pool, hub.installation.owner_id, machine.machine_id, false).await;
    let updated = sqlx::query(
        "update commands
            set payload = payload || jsonb_build_object(
                'workdir','/tmp/w','shell','true','env','[]'::jsonb,
                'timeout_seconds',60,'lease','none')
          where id=$1",
    )
    .bind(pending_command)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(updated.rows_affected(), 1);

    let opened = rpc_call(
        &socket,
        &request_with("open", Uuid::now_v7(), Some(&operation)),
    )
    .await;
    assert_eq!(opened["ok"], json!(true), "{opened}");
    assert_eq!(opened["result"]["outcome"], json!("opened"));
    let opened_payload = &opened["result"]["payload"];
    assert!(
        opened_payload
            .as_object()
            .unwrap()
            .contains_key("attempt_id")
    );
    assert_eq!(opened_payload["replayed"], json!(false));
    assert_eq!(opened_payload["phase"], json!("bound"));
    assert!(opened_payload["attempt_id"].is_null());
    let binding = opened_payload["binding"].clone();
    assert_eq!(
        binding["operation_id"],
        json!(request.operation_id.to_string())
    );
    assert_eq!(
        binding["target"]["build_identity"],
        json!(target.build_identity)
    );

    let replayed = rpc_call(
        &socket,
        &request_with("open", Uuid::now_v7(), Some(&operation)),
    )
    .await;
    assert_eq!(replayed["result"]["outcome"], json!("opened"));
    assert_eq!(replayed["result"]["payload"]["replayed"], json!(true));
    assert_eq!(replayed["result"]["payload"]["binding"], binding);

    let captured = maintenance::inspect(pool).await.unwrap().unwrap();
    assert_eq!(captured.pending_undelivered_starts, 1, "{captured:?}");
    assert_eq!(captured.unresolved_attempts, 1, "{captured:?}");
    assert_eq!(captured.attempts.len(), 1, "{captured:?}");
    let captured_attempt = captured
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == pending_job)
        .expect("pending start captured at open")
        .clone();
    assert_eq!(captured_attempt.attempt, 1);
    assert_eq!(captured_attempt.machine_id, machine.machine_id);
    assert_eq!(captured_attempt.issue, AttemptKind::PendingUndeliveredStart);
    assert_eq!(captured_attempt.command_id, Some(pending_command));
    assert_eq!(captured_attempt.command_dispatch_attempt, Some(0));
    assert_eq!(
        captured_attempt.command_kind.as_deref(),
        Some("start_inplace_job")
    );
    assert_eq!(
        captured_attempt.command_delivery_state.as_deref(),
        Some("pending")
    );
    assert!(captured_attempt.command_claimed_at.is_none());
    assert!(!captured_attempt.resolved);

    let waiting = rpc_call(
        &socket,
        &request_with("prepare_pbs_snapshot", Uuid::now_v7(), Some(&operation)),
    )
    .await;
    assert_eq!(waiting["ok"], json!(true), "{waiting}");
    assert_eq!(waiting["result"]["outcome"], json!("waiting"));
    let blockers = waiting["result"]["payload"]["blockers"].as_array().unwrap();
    assert!(
        blockers
            .iter()
            .any(|blocker| blocker == "coordinator_pending_start_parked"),
        "{blockers:?}"
    );
    assert!(
        blockers
            .iter()
            .any(|blocker| blocker == "coordinator_missing_session"),
        "{blockers:?}"
    );
    let pending_state: String = sqlx::query_scalar("select state from jobs where id=$1")
        .bind(pending_job)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(pending_state, "queued");
    let fence = maintenance::inspect(pool).await.unwrap().unwrap();
    assert_eq!(fence.pending_undelivered_starts, 0, "{fence:?}");
    assert_eq!(fence.unresolved_attempts, 0, "{fence:?}");
    let resolved_attempt = fence
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == pending_job)
        .expect("same captured pending attempt")
        .clone();
    assert_eq!(resolved_attempt.attempt, captured_attempt.attempt);
    assert_eq!(resolved_attempt.command_id, captured_attempt.command_id);
    assert_eq!(resolved_attempt.issue, AttemptKind::PendingUndeliveredStart);
    assert!(resolved_attempt.resolved);
    assert_eq!(
        resolved_attempt.current_job_state.as_deref(),
        Some("queued")
    );
    let command_state: (String, Option<String>, i32, Option<String>) = sqlx::query_as(
        "select delivery_state, last_status, last_status_rank, result->>'status'
           from commands where id=$1",
    )
    .bind(pending_command)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(command_state.0, "completed");
    assert_eq!(
        command_state.1.as_deref(),
        Some("withdrawn_before_delivery")
    );
    assert_eq!(command_state.2, 3);
    assert_eq!(
        command_state.3.as_deref(),
        Some("withdrawn_before_delivery")
    );
    let withdrawals: Vec<WithdrawalSnapshot> = sqlx::query_as(
        "select command_id, installation_id, round, operation_id, coordinator_id,
                    coordinator_generation, job_id, attempt, machine_id,
                    command_dispatch_attempt, reason
               from maintenance_fence_withdrawals order by command_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(withdrawals.len(), 1);
    assert_eq!(
        withdrawals[0],
        (
            pending_command,
            hub.installation.installation_id,
            request.round,
            request.operation_id,
            request.coordinator_id,
            request.coordinator_generation,
            pending_job,
            1,
            machine.machine_id,
            0,
            "installer_park_undelivered".to_owned(),
        )
    );

    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(hub, machine, peer_spec(journal, process, lease, 4)).await;
    sync_heartbeat_without_start(&peer, 1).await;

    let prepared = rpc_call(
        &socket,
        &request_with("prepare_pbs_snapshot", Uuid::now_v7(), Some(&operation)),
    )
    .await;
    assert_eq!(prepared["ok"], json!(true), "{prepared}");
    assert_eq!(prepared["result"]["outcome"], json!("prepared"));
    let attempt = prepared["result"]["payload"]["attempt"].clone();
    let attempt_id = attempt["attempt_id"].as_str().unwrap().to_owned();
    let issued_unix = attempt["issued_unix"].as_i64().unwrap();
    assert_eq!(attempt["binding"], binding);
    assert!(issued_unix > 0);

    let pending = rpc_call(
        &socket,
        &request_with("prepare_pbs_snapshot", Uuid::now_v7(), Some(&operation)),
    )
    .await;
    assert_eq!(pending["result"]["outcome"], json!("pending"));
    assert_eq!(
        pending["result"]["payload"]["attempt_id"],
        json!(attempt_id)
    );

    let receipt = json!({
        "attempt_id": attempt_id,
        "snapshot_record_sha256": "a".repeat(64),
        "identity": {
            "volid": "backup/ct/101/2026-12-30T12:00:00Z",
            "notes": format!("pre-{}-{}", &EXTERNAL_BUILD_A[..12], attempt_id),
            "started_unix": issued_unix,
            "verified_unix": issued_unix + 5,
        }
    });
    let expected_attempt = json!({
        "attempt_id": attempt_id,
        "binding": binding,
        "issued_unix": issued_unix,
    });
    let rc = rpc_call(
        &socket,
        &json!({
            "version": 1,
            "request_id": Uuid::now_v7().to_string(),
            "command": "record_pbs_receipt",
            "operation": operation,
            "expected_attempt": expected_attempt,
            "receipt": receipt,
        }),
    )
    .await;
    assert_eq!(rc["ok"], json!(true), "{rc}");
    assert_eq!(rc["result"]["outcome"], json!("pinned"));
    let pin = rc["result"]["payload"]["pin"].clone();
    assert_eq!(pin["binding"], binding);
    assert_eq!(pin["attempt_id"], json!(attempt_id));
    assert_eq!(pin["issued_unix"], json!(issued_unix));
    assert_eq!(pin["receipt"], receipt);

    let verified = rpc_call(
        &socket,
        &json!({
            "version": 1,
            "request_id": Uuid::now_v7().to_string(),
            "command": "verify_pbs_continuity",
            "operation": operation,
            "expected_pin": pin,
        }),
    )
    .await;
    assert_eq!(verified["ok"], json!(true), "{verified}");
    assert_eq!(verified["result"]["outcome"], json!("verified"));
    assert_eq!(verified["result"]["payload"]["binding"], binding);
    assert_eq!(
        verified["result"]["payload"]["attempt_id"],
        json!(attempt_id)
    );
    let fence = maintenance::inspect(pool).await.unwrap().unwrap();
    assert_eq!(fence.handoff, maintenance::HandoffState::None);

    DispatchReady {
        operation,
        binding,
        attempt_id,
        pin,
        peer,
        running,
    }
}

#[tokio::test]
async fn transport_db_control_flow_waits_prepares_receives_and_loses_dispatch_once() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    let DispatchReady {
        operation,
        pin,
        peer,
        mut running,
        ..
    } = prepare_dispatch_flow(&pool, &hub, &machine, journal, &dir, &target).await;
    let socket = running.layout.socket();

    let dispatch = json!({
        "version": 1,
        "request_id": Uuid::now_v7().to_string(),
        "command": "dispatch_handoff",
        "operation": operation,
        "expected_pin": pin,
    });
    let mut stream = UnixStream::connect(&socket).await.unwrap();
    stream
        .write_all(dispatch.to_string().as_bytes())
        .await
        .unwrap();
    stream.shutdown().await.unwrap();
    drop(stream);
    // Семь предыдущих запросов и потерянный dispatch: сигнал сервера после
    // обработки соединения даёт детерминированное завершение без опроса.
    for _ in 0..8 {
        within("connection finished", running.finished.recv())
            .await
            .expect("server connection report");
    }
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let record = store.inspect().await.unwrap().unwrap();
    assert_eq!(record.phase, Some(ExternalPhase::HandoffIntent));

    let mut replay = dispatch.clone();
    replay["request_id"] = json!(Uuid::now_v7().to_string());
    let refused = rpc_call(&socket, &replay).await;
    assert_eq!(
        error_code(&refused),
        "coordinator_handoff_intent_recorded",
        "{refused}"
    );
    let abort = rpc_call(
        &socket,
        &request_with("abort", Uuid::now_v7(), Some(&operation)),
    )
    .await;
    assert_eq!(
        error_code(&abort),
        "coordinator_handoff_intent_recorded",
        "{abort}"
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);
    peer.close(&hub, machine.machine_id).await;
    running.stop().await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn transport_db_control_flow_dispatches_once_and_refuses_replay_after_success() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    let DispatchReady {
        operation,
        binding,
        attempt_id,
        pin,
        peer,
        mut running,
    } = prepare_dispatch_flow(&pool, &hub, &machine, journal, &dir, &target).await;
    let socket = running.layout.socket();
    let request_id = Uuid::now_v7();
    let dispatch = json!({
        "version": 1,
        "request_id": request_id.to_string(),
        "command": "dispatch_handoff",
        "operation": operation,
        "expected_pin": pin,
    });
    let reply = rpc_call(&socket, &dispatch).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["request_id"], json!(request_id.to_string()));
    assert_eq!(reply["result"]["outcome"], json!("dispatched"));
    let payload = &reply["result"]["payload"];
    assert_eq!(payload["binding"], binding);
    assert_eq!(payload["attempt_id"], json!(attempt_id));
    for _ in 0..8 {
        within("connection finished", running.finished.recv())
            .await
            .expect("server connection report");
    }
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Held);
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let record = store.inspect().await.unwrap().unwrap();
    assert_eq!(record.phase, Some(ExternalPhase::HandoffIntent));
    assert_eq!(
        serde_json::to_value(record.binding.as_ref().expect("intent binding")).unwrap(),
        binding
    );

    let mut replay = dispatch.clone();
    replay["request_id"] = json!(Uuid::now_v7().to_string());
    let refused = rpc_call(&socket, &replay).await;
    assert_eq!(
        error_code(&refused),
        "coordinator_handoff_intent_recorded",
        "{refused}"
    );
    let abort = rpc_call(
        &socket,
        &request_with("abort", Uuid::now_v7(), Some(&operation)),
    )
    .await;
    assert_eq!(
        error_code(&abort),
        "coordinator_handoff_intent_recorded",
        "{abort}"
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);
    let record = ExternalStore::open(dir.path())
        .await
        .unwrap()
        .inspect()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.phase, Some(ExternalPhase::HandoffIntent));
    peer.close(&hub, machine.machine_id).await;
    running.stop().await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn transport_pre_intent_abort_and_release_after_abort_stay_exact() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let running = start_transport(&pool, &hub, &dir).await;
    let socket = running.layout.socket();
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request = request_for(&hub, &owner, &target);
    let operation = operation_json(&request);

    let opened = rpc_call(
        &socket,
        &request_with("open", Uuid::now_v7(), Some(&operation)),
    )
    .await;
    assert_eq!(opened["result"]["outcome"], json!("opened"));
    let binding = opened["result"]["payload"]["binding"].clone();

    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let prepared = rpc_call(
        &socket,
        &request_with("prepare_pbs_snapshot", Uuid::now_v7(), Some(&operation)),
    )
    .await;
    assert_eq!(
        prepared["result"]["outcome"],
        json!("prepared"),
        "{prepared}"
    );
    let attempt = prepared["result"]["payload"]["attempt"].clone();
    let attempt_id = attempt["attempt_id"].as_str().unwrap().to_owned();
    let issued_unix = attempt["issued_unix"].as_i64().unwrap();
    let receipt = json!({
        "attempt_id": attempt_id,
        "snapshot_record_sha256": "a".repeat(64),
        "identity": {
            "volid": "backup/ct/101/2026-12-30T12:00:00Z",
            "notes": format!("pre-{}-{}", &EXTERNAL_BUILD_A[..12], attempt_id),
            "started_unix": issued_unix,
            "verified_unix": issued_unix + 5,
        }
    });
    let rc = rpc_call(
        &socket,
        &json!({
            "version": 1,
            "request_id": Uuid::now_v7().to_string(),
            "command": "record_pbs_receipt",
            "operation": operation,
            "expected_attempt": {
                "attempt_id": attempt_id,
                "binding": binding,
                "issued_unix": issued_unix,
            },
            "receipt": receipt,
        }),
    )
    .await;
    assert_eq!(rc["ok"], json!(true), "{rc}");
    peer.close(&hub, machine.machine_id).await;

    let aborted = rpc_call(
        &socket,
        &request_with("abort", Uuid::now_v7(), Some(&operation)),
    )
    .await;
    assert_eq!(aborted["ok"], json!(true), "{aborted}");
    assert_eq!(aborted["result"]["outcome"], json!("aborted"));
    assert_eq!(aborted["result"]["payload"]["binding"], binding);
    assert_eq!(aborted["result"]["payload"]["released"], json!(false));
    assert!(
        aborted["result"]["payload"]["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|blocker| blocker == "coordinator_missing_session")
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Aborted);
    assert_eq!(fence.handoff, maintenance::HandoffState::None);
    let store = ExternalStore::open(dir.path()).await.unwrap();
    let record = store.inspect().await.unwrap().unwrap();
    assert!(record.binding.is_none());
    assert_eq!(
        record.last_aborted.as_ref().map(|item| item.operation_id),
        Some(owner.operation_id)
    );

    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let released = rpc_call(
        &socket,
        &request_with("release_after_abort", Uuid::now_v7(), Some(&operation)),
    )
    .await;
    assert_eq!(released["ok"], json!(true), "{released}");
    assert_eq!(released["result"]["outcome"], json!("release_result"));
    assert_eq!(released["result"]["payload"]["released"], json!(true));
    assert_eq!(released["result"]["payload"]["blockers"], json!([]));
    peer.close(&hub, machine.machine_id).await;
    running.stop().await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn transport_concurrent_open_has_single_winner_and_slow_client_does_not_block() {
    let pool = testkit::db().await;
    let (hub, machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let running = start_transport(&pool, &hub, &dir).await;
    let socket = running.layout.socket();

    let mut slow = UnixStream::connect(&socket).await.unwrap();
    slow.write_all(br#"{"version":1,"request_id":""#)
        .await
        .unwrap();

    let status = rpc_call(&socket, &request_with("status", Uuid::now_v7(), None)).await;
    assert_eq!(status["ok"], json!(true), "{status}");
    assert_eq!(status["result"]["payload"]["maximum_round"], json!(0));

    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let target_a = external_target(EXTERNAL_BUILD_A);
    let request_a = request_for(&hub, &owner, &target_a);
    let operation_a = operation_json(&request_a);
    let (paused, release) = running.coordinator.pause_next_open_before_begin();
    let socket_for_task = socket.clone();
    let first = tokio::spawn(async move {
        rpc_call(
            &socket_for_task,
            &request_with("open", Uuid::now_v7(), Some(&operation_a)),
        )
        .await
    });
    within("open paused", paused).await.unwrap();

    let target_b = external_target(EXTERNAL_BUILD_B);
    let request_b = request_for(&hub, &owner, &target_b);
    let operation_b = operation_json(&request_b);
    let second = rpc_call(
        &socket,
        &request_with("open", Uuid::now_v7(), Some(&operation_b)),
    )
    .await;
    assert_eq!(error_code(&second), "coordinator_store_busy", "{second}");

    release.send(()).unwrap();
    let first = within("first open", first).await.unwrap();
    assert_eq!(first["ok"], json!(true), "{first}");
    assert_eq!(first["result"]["outcome"], json!("opened"));
    assert_eq!(
        first["result"]["payload"]["binding"]["target"]["build_identity"],
        json!(EXTERNAL_BUILD_A)
    );

    hub.registry.begin_shutdown();
    let shutdown = rpc_call(&socket, &request_with("status", Uuid::now_v7(), None)).await;
    assert_eq!(
        error_code(&shutdown),
        "transport_shutting_down",
        "{shutdown}"
    );
    running.stop().await;
    assert!(!socket.exists());
    assert!(UnixStream::connect(&socket).await.is_err());
    drop(slow);
    finish_hub(hub).await;
}

async fn coordinator_for_dir(
    pool: &PgPool,
    hub: &TestHub,
    dir: &tempfile::TempDir,
) -> (TransportLayout, MaintenanceCoordinator) {
    let config = startup_installer_config(dir);
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o750)).unwrap();
    let layout = TransportLayout::from_hub_config(&config)
        .unwrap()
        .expect("installer layout");
    let coordinator = MaintenanceCoordinator::new(
        pool.clone(),
        hub.registry.clone(),
        &config,
        hub.installation,
    )
    .await
    .unwrap();
    (layout, coordinator)
}

#[tokio::test]
async fn transport_excludes_manual_compose_and_rejects_unsafe_paths_without_chmod() {
    let pool = testkit::db().await;
    let (hub, _machine, _journal) = setup(&pool).await;
    for kind in ["manual", "compose"] {
        let dir = tempfile::tempdir().unwrap();
        let blob = dir.path().join("attachments");
        std::fs::create_dir_all(&blob).unwrap();
        let config = startup_config_with_blob(&dir, &blob, kind);
        assert_eq!(TransportLayout::from_hub_config(&config).unwrap(), None);
    }

    let dir = tempfile::tempdir().unwrap();
    let (layout, _coordinator) = coordinator_for_dir(&pool, &hub, &dir).await;
    let child = layout.dir();
    std::fs::create_dir(&child).unwrap();
    std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o755)).unwrap();
    let coordinator = coordinator_for_dir(&pool, &hub, &dir).await.1;
    let refused = MaintenanceTransportServer::bind(coordinator, hub.registry.clone(), layout).await;
    assert_eq!(refused.err(), Some(TransportError::DirUnsafe));
    assert_eq!(
        std::fs::metadata(&child).unwrap().permissions().mode() & 0o777,
        0o755
    );

    let dir = tempfile::tempdir().unwrap();
    let (layout, _coordinator) = coordinator_for_dir(&pool, &hub, &dir).await;
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("marker"), "keep").unwrap();
    std::os::unix::fs::symlink(&outside, layout.dir()).unwrap();
    let coordinator = coordinator_for_dir(&pool, &hub, &dir).await.1;
    let refused =
        MaintenanceTransportServer::bind(coordinator, hub.registry.clone(), layout.clone()).await;
    assert_eq!(refused.err(), Some(TransportError::DirUnsafe));
    assert_eq!(
        std::fs::read_to_string(outside.join("marker")).unwrap(),
        "keep"
    );
    assert!(
        std::fs::symlink_metadata(layout.dir())
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(!outside.join(TRANSPORT_SOCKET).exists());

    let dir = tempfile::tempdir().unwrap();
    let (layout, _coordinator) = coordinator_for_dir(&pool, &hub, &dir).await;
    std::fs::create_dir(layout.dir()).unwrap();
    std::fs::set_permissions(layout.dir(), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(layout.socket(), "keep").unwrap();
    std::fs::set_permissions(layout.socket(), std::fs::Permissions::from_mode(0o644)).unwrap();
    let coordinator = coordinator_for_dir(&pool, &hub, &dir).await.1;
    let refused =
        MaintenanceTransportServer::bind(coordinator, hub.registry.clone(), layout.clone()).await;
    assert_eq!(refused.err(), Some(TransportError::SocketUnsafe));
    assert_eq!(std::fs::read_to_string(layout.socket()).unwrap(), "keep");
    assert_eq!(
        std::fs::metadata(layout.socket())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );

    let dir = tempfile::tempdir().unwrap();
    let (layout, _coordinator) = coordinator_for_dir(&pool, &hub, &dir).await;
    std::fs::create_dir(layout.dir()).unwrap();
    std::fs::set_permissions(layout.dir(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let outside_file = dir.path().join("outside.sock");
    std::fs::write(&outside_file, "keep").unwrap();
    std::os::unix::fs::symlink(&outside_file, layout.socket()).unwrap();
    let coordinator = coordinator_for_dir(&pool, &hub, &dir).await.1;
    let refused =
        MaintenanceTransportServer::bind(coordinator, hub.registry.clone(), layout.clone()).await;
    assert_eq!(refused.err(), Some(TransportError::SocketUnsafe));
    assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), "keep");
    assert!(
        std::fs::symlink_metadata(layout.socket())
            .unwrap()
            .file_type()
            .is_symlink()
    );

    let dir = tempfile::tempdir().unwrap();
    let (layout, _coordinator) = coordinator_for_dir(&pool, &hub, &dir).await;
    std::fs::create_dir(layout.dir()).unwrap();
    std::fs::set_permissions(layout.dir(), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(layout.lock(), "keep").unwrap();
    std::fs::set_permissions(layout.lock(), std::fs::Permissions::from_mode(0o644)).unwrap();
    let coordinator = coordinator_for_dir(&pool, &hub, &dir).await.1;
    let refused =
        MaintenanceTransportServer::bind(coordinator, hub.registry.clone(), layout.clone()).await;
    assert_eq!(refused.err(), Some(TransportError::LockUnsafe));
    assert_eq!(std::fs::read_to_string(layout.lock()).unwrap(), "keep");
    assert_eq!(
        std::fs::metadata(layout.lock())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    assert!(!layout.socket().exists());

    let dir = tempfile::tempdir().unwrap();
    let (layout, coordinator) = coordinator_for_dir(&pool, &hub, &dir).await;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let refused =
        MaintenanceTransportServer::bind(coordinator, hub.registry.clone(), layout.clone()).await;
    assert_eq!(refused.err(), Some(TransportError::StoreUnsafe));
    assert_eq!(
        std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777,
        0o777
    );
    finish_hub(hub).await;
}

#[tokio::test]
async fn transport_busy_listener_stale_restart_and_inode_safe_teardown() {
    let pool = testkit::db().await;
    let (hub, _machine, _journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let running = start_transport(&pool, &hub, &dir).await;
    let layout = running.layout.clone();
    let socket = layout.socket();
    assert_eq!(
        std::fs::metadata(layout.dir())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(layout.lock())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let status = rpc_call(&socket, &request_with("status", Uuid::now_v7(), None)).await;
    assert_eq!(status["ok"], json!(true));

    let coordinator = coordinator_for_dir(&pool, &hub, &dir).await.1;
    let refused =
        MaintenanceTransportServer::bind(coordinator, hub.registry.clone(), layout.clone()).await;
    assert_eq!(refused.err(), Some(TransportError::Busy));
    let status = rpc_call(&socket, &request_with("status", Uuid::now_v7(), None)).await;
    assert_eq!(status["ok"], json!(true));
    running.stop().await;
    assert!(!socket.exists());

    let stale = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    drop(stale);
    assert!(socket.exists());
    let coordinator = coordinator_for_dir(&pool, &hub, &dir).await.1;
    let server =
        MaintenanceTransportServer::bind(coordinator, hub.registry.clone(), layout.clone())
            .await
            .unwrap();
    let shutdown = CancellationToken::new();
    let handle = tokio::spawn(server.serve(shutdown.clone()));
    let status = rpc_call(&socket, &request_with("status", Uuid::now_v7(), None)).await;
    assert_eq!(status["ok"], json!(true));

    std::fs::remove_file(&socket).unwrap();
    std::fs::write(&socket, "foreign").unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o644)).unwrap();
    shutdown.cancel();
    within("transport shutdown", handle).await.unwrap().unwrap();
    assert_eq!(std::fs::read_to_string(&socket).unwrap(), "foreign");
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o644
    );
    std::fs::remove_file(&socket).unwrap();

    let coordinator = coordinator_for_dir(&pool, &hub, &dir).await.1;
    let server =
        MaintenanceTransportServer::bind(coordinator, hub.registry.clone(), layout.clone())
            .await
            .unwrap();
    let shutdown = CancellationToken::new();
    let handle = tokio::spawn(server.serve(shutdown.clone()));
    let status = rpc_call(&socket, &request_with("status", Uuid::now_v7(), None)).await;
    assert_eq!(status["ok"], json!(true));
    std::fs::remove_file(&socket).unwrap();
    let replacement = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    shutdown.cancel();
    within("transport shutdown", handle).await.unwrap().unwrap();
    assert!(socket.exists());
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(std::os::unix::net::UnixStream::connect(&socket).is_ok());
    drop(replacement);
    std::fs::remove_file(&socket).unwrap();

    let live = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let coordinator = coordinator_for_dir(&pool, &hub, &dir).await.1;
    let refused =
        MaintenanceTransportServer::bind(coordinator, hub.registry.clone(), layout.clone()).await;
    assert_eq!(refused.err(), Some(TransportError::Busy));
    assert!(socket.exists());
    assert!(std::os::unix::net::UnixStream::connect(&socket).is_ok());
    drop(live);
    finish_hub(hub).await;
}

#[tokio::test]
async fn transport_rejects_positional_structs_and_mismatched_pins_before_coordinator() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let running = start_transport(&pool, &hub, &dir).await;
    let socket = running.layout.socket();
    let owner = owner_for(&hub, machine.machine_id, 1).await;
    let target = external_target(EXTERNAL_BUILD_A);
    let request = request_for(&hub, &owner, &target);
    let operation = operation_json(&request);

    let top_array = json!([1, Uuid::now_v7().to_string(), "status"]);
    assert!(
        raw_exchange(&socket, top_array.to_string().as_bytes())
            .await
            .is_empty()
    );
    let operation_array = json!([
        request.installation_id.to_string(),
        request.restore_generation.to_string(),
        request.operation_id.to_string(),
        request.round,
        request.coordinator_id.to_string(),
        request.coordinator_generation.to_string(),
        request.carrier_id.to_string(),
        {"version": target.version, "build_identity": target.build_identity}
    ]);
    let array_request = json!({
        "version": 1,
        "request_id": Uuid::now_v7().to_string(),
        "command": "open",
        "operation": operation_array,
    });
    assert!(
        raw_exchange(&socket, array_request.to_string().as_bytes())
            .await
            .is_empty()
    );
    let mut target_array = operation.clone();
    target_array["target"] = json!([target.version, target.build_identity]);
    let nested_array_request = json!({
        "version": 1,
        "request_id": Uuid::now_v7().to_string(),
        "command": "open",
        "operation": target_array,
    });
    assert!(
        raw_exchange(&socket, nested_array_request.to_string().as_bytes())
            .await
            .is_empty()
    );
    assert!(maintenance::inspect(&pool).await.unwrap().is_none());

    let opened = rpc_call(
        &socket,
        &request_with("open", Uuid::now_v7(), Some(&operation)),
    )
    .await;
    assert_eq!(opened["ok"], json!(true), "{opened}");
    let process = Uuid::now_v7();
    let lease = Uuid::now_v7();
    let peer = QuietPeer::connect(&hub, &machine, peer_spec(journal, process, lease, 4)).await;
    let prepared = rpc_call(
        &socket,
        &request_with("prepare_pbs_snapshot", Uuid::now_v7(), Some(&operation)),
    )
    .await;
    assert_eq!(
        prepared["result"]["outcome"],
        json!("prepared"),
        "{prepared}"
    );
    let attempt = prepared["result"]["payload"]["attempt"].clone();
    let attempt_id = attempt["attempt_id"].as_str().unwrap().to_owned();
    let issued_unix = attempt["issued_unix"].as_i64().unwrap();
    let binding = attempt["binding"].clone();
    let receipt = json!({
        "attempt_id": attempt_id,
        "snapshot_record_sha256": "a".repeat(64),
        "identity": {
            "volid": "backup/ct/101/2026-12-30T12:00:00Z",
            "notes": format!("pre-{}-{}", &EXTERNAL_BUILD_A[..12], attempt_id),
            "started_unix": issued_unix,
            "verified_unix": issued_unix + 5,
        }
    });
    let rc = rpc_call(
        &socket,
        &json!({
            "version": 1,
            "request_id": Uuid::now_v7().to_string(),
            "command": "record_pbs_receipt",
            "operation": operation,
            "expected_attempt": {
                "attempt_id": attempt_id,
                "binding": binding,
                "issued_unix": issued_unix,
            },
            "receipt": receipt,
        }),
    )
    .await;
    assert_eq!(rc["ok"], json!(true), "{rc}");
    let pin = rc["result"]["payload"]["pin"].clone();
    let record_before = std::fs::read(external_record_path(&dir)).unwrap();

    let mut wrong_operation = operation.clone();
    wrong_operation["operation_id"] = json!(Uuid::now_v7().to_string());
    let refused = rpc_call(
        &socket,
        &json!({
            "version": 1,
            "request_id": Uuid::now_v7().to_string(),
            "command": "record_pbs_receipt",
            "operation": wrong_operation,
            "expected_attempt": {
                "attempt_id": attempt_id,
                "binding": binding,
                "issued_unix": issued_unix,
            },
            "receipt": receipt,
        }),
    )
    .await;
    assert_eq!(
        error_code(&refused),
        "protocol_invalid_request",
        "{refused}"
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        record_before
    );

    let refused = rpc_call(
        &socket,
        &json!({
            "version": 1,
            "request_id": Uuid::now_v7().to_string(),
            "command": "verify_pbs_continuity",
            "operation": wrong_operation,
            "expected_pin": pin,
        }),
    )
    .await;
    assert_eq!(
        error_code(&refused),
        "protocol_invalid_request",
        "{refused}"
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        record_before
    );

    let refused = rpc_call(
        &socket,
        &json!({
            "version": 1,
            "request_id": Uuid::now_v7().to_string(),
            "command": "dispatch_handoff",
            "operation": wrong_operation,
            "expected_pin": pin,
        }),
    )
    .await;
    assert_eq!(
        error_code(&refused),
        "protocol_invalid_request",
        "{refused}"
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.handoff, maintenance::HandoffState::None);
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        record_before
    );

    let mut wrong_pin = pin.clone();
    wrong_pin["binding"]["operation_id"] = json!(Uuid::now_v7().to_string());
    let refused = rpc_call(
        &socket,
        &json!({
            "version": 1,
            "request_id": Uuid::now_v7().to_string(),
            "command": "verify_pbs_continuity",
            "operation": operation,
            "expected_pin": wrong_pin,
        }),
    )
    .await;
    assert_eq!(
        error_code(&refused),
        "protocol_invalid_request",
        "{refused}"
    );
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        record_before
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.handoff, maintenance::HandoffState::None);
    peer.close(&hub, machine.machine_id).await;
    running.stop().await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn transport_reconcile_handoff_updates_once_and_keeps_old_paths_pre_intent() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let target = external_target(EXTERNAL_BUILD_A);
    let DispatchReady {
        operation,
        pin,
        peer,
        mut running,
        ..
    } = prepare_dispatch_flow(&pool, &hub, &machine, journal, &dir, &target).await;
    let socket = running.layout.socket();
    for (body, code) in [
        (
            json!({
                "command": "status",
                "reconcile": {"outcome": "updated"}
            }),
            "protocol_unexpected_field",
        ),
        (
            json!({
                "command": "reconcile_handoff",
                "expected_pin": pin.clone(),
                "reconcile": {"outcome": "updated"}
            }),
            "protocol_invalid_request",
        ),
        (
            json!({
                "command": "reconcile_handoff",
                "operation": operation.clone(),
                "reconcile": {"outcome": "updated"}
            }),
            "protocol_invalid_request",
        ),
        (
            json!({
                "command": "reconcile_handoff",
                "operation": operation.clone(),
                "expected_pin": pin.clone()
            }),
            "protocol_invalid_request",
        ),
        (
            json!({
                "command": "reconcile_handoff",
                "operation": operation.clone(),
                "expected_pin": pin.clone(),
                "reconcile": {"outcome": "rolled_back"}
            }),
            "protocol_invalid_request",
        ),
        (
            json!({
                "command": "reconcile_handoff",
                "operation": operation.clone(),
                "expected_pin": pin.clone(),
                "reconcile": {
                    "outcome": "updated",
                    "rollback": {
                        "record_id": Uuid::now_v7().to_string(),
                        "record_target": "1.2.3",
                        "record_previous": "1.2.2",
                        "record_result": "RolledBack",
                        "record_phase": "done",
                        "database_oid": 1
                    }
                }
            }),
            "protocol_invalid_request",
        ),
    ] {
        let mut request = body;
        request["version"] = json!(1);
        request["request_id"] = json!(Uuid::now_v7().to_string());
        let reply = rpc_call(&socket, &request).await;
        assert_eq!(error_code(&reply), code, "{request}: {reply}");
    }
    let reconcile = json!({
        "version": 1,
        "request_id": Uuid::now_v7().to_string(),
        "command": "reconcile_handoff",
        "operation": operation.clone(),
        "expected_pin": pin.clone(),
        "reconcile": {"outcome": "updated"},
    });
    let early = rpc_call(&socket, &reconcile).await;
    assert_eq!(error_code(&early), "coordinator_reconcile_not_allowed");

    let dispatch = json!({
        "version": 1,
        "request_id": Uuid::now_v7().to_string(),
        "command": "dispatch_handoff",
        "operation": operation.clone(),
        "expected_pin": pin.clone(),
    });
    let dispatched = rpc_call(&socket, &dispatch).await;
    assert_eq!(dispatched["ok"], json!(true), "{dispatched}");
    assert_eq!(dispatched["result"]["outcome"], json!("dispatched"));
    let intent_bytes = std::fs::read(external_record_path(&dir)).unwrap();
    let replay = rpc_call(&socket, &dispatch).await;
    assert_eq!(error_code(&replay), "coordinator_handoff_intent_recorded");

    let reconciled = rpc_call(&socket, &reconcile).await;
    assert_eq!(reconciled["ok"], json!(true), "{reconciled}");
    assert_eq!(reconciled["result"]["outcome"], json!("reconciled"));
    assert_eq!(
        reconciled["result"]["payload"],
        json!({"outcome": "updated", "released": true, "blockers": []})
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Reconciled);
    assert_eq!(
        fence.terminal_outcome,
        Some(canterlot_hub::maintenance::TerminalOutcome::Updated)
    );
    let contract = ExternalStore::open(dir.path())
        .await
        .unwrap()
        .inspect()
        .await
        .unwrap()
        .unwrap();
    assert!(contract.phase.is_none());
    assert!(contract.binding.is_none());
    assert_eq!(
        contract.last_reconciled.as_ref().map(|item| item.outcome),
        Some(canterlot_hub::maintenance::TerminalOutcome::Updated)
    );
    let terminal_bytes = std::fs::read(external_record_path(&dir)).unwrap();
    assert_ne!(terminal_bytes, intent_bytes);
    let retry = rpc_call(&socket, &reconcile).await;
    assert_eq!(retry["ok"], json!(true), "{retry}");
    assert_eq!(
        std::fs::read(external_record_path(&dir)).unwrap(),
        terminal_bytes
    );
    let abort = rpc_call(
        &socket,
        &request_with("abort", Uuid::now_v7(), Some(&operation)),
    )
    .await;
    assert_eq!(
        error_code(&abort),
        "coordinator_no_active_operation",
        "{abort}"
    );
    let release = rpc_call(
        &socket,
        &request_with("release_after_abort", Uuid::now_v7(), Some(&operation)),
    )
    .await;
    assert_eq!(
        error_code(&release),
        "coordinator_release_not_matched",
        "{release}"
    );
    let replay_dispatch = rpc_call(&socket, &dispatch).await;
    assert!(
        !replay_dispatch["ok"].as_bool().unwrap(),
        "{replay_dispatch}"
    );
    assert_eq!(
        maintenance::inspect(&pool).await.unwrap().unwrap().state,
        maintenance::MaintenanceState::Reconciled
    );
    peer.close(&hub, machine.machine_id).await;
    running.stop().await;
    finish_hub(hub).await;
}

#[tokio::test]
async fn transport_reconcile_handoff_rollback_requires_exact_evidence_and_pin() {
    let pool = testkit::db().await;
    let (hub, machine, journal) = setup(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let target = DeploymentTarget {
        version: "9.9.9".into(),
        build_identity: EXTERNAL_BUILD_A.into(),
    };
    let DispatchReady {
        operation,
        pin,
        peer,
        mut running,
        ..
    } = prepare_dispatch_flow(&pool, &hub, &machine, journal, &dir, &target).await;
    let socket = running.layout.socket();
    let dispatch = json!({
        "version": 1,
        "request_id": Uuid::now_v7().to_string(),
        "command": "dispatch_handoff",
        "operation": operation.clone(),
        "expected_pin": pin.clone(),
    });
    let dispatched = rpc_call(&socket, &dispatch).await;
    assert_eq!(dispatched["ok"], json!(true), "{dispatched}");

    let oid: i64 =
        sqlx::query_scalar("select oid::bigint from pg_database where datname=current_database()")
            .fetch_one(&pool)
            .await
            .unwrap();
    let database_oid = u32::try_from(oid).unwrap();
    let mut wrong = json!({
        "version": 1,
        "request_id": Uuid::now_v7().to_string(),
        "command": "reconcile_handoff",
        "operation": operation.clone(),
        "expected_pin": pin.clone(),
        "reconcile": {
            "outcome": "rolled_back",
            "rollback": {
                "record_id": Uuid::now_v7().to_string(),
                "record_target": "9.9.9",
                "record_previous": env!("CARGO_PKG_VERSION"),
                "record_result": "RolledBack",
                "record_phase": "done",
                "database_oid": database_oid.wrapping_add(1)
            }
        }
    });
    let refused = rpc_call(&socket, &wrong).await;
    assert_eq!(error_code(&refused), "coordinator_outcome_mismatch");
    let conflicting = rpc_call(&socket, &dispatch).await;
    assert_eq!(
        error_code(&conflicting),
        "coordinator_handoff_intent_recorded"
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.handoff, maintenance::HandoffState::Unknown);

    wrong["reconcile"]["rollback"]["database_oid"] = json!(database_oid);
    wrong["request_id"] = json!(Uuid::now_v7().to_string());
    let good = rpc_call(&socket, &wrong).await;
    assert_eq!(good["ok"], json!(true), "{good}");
    assert_eq!(
        good["result"]["payload"],
        json!({"outcome": "rolled_back", "released": true, "blockers": []})
    );
    let fence = maintenance::inspect(&pool).await.unwrap().unwrap();
    assert_eq!(fence.state, maintenance::MaintenanceState::Reconciled);
    assert_eq!(
        fence.terminal_outcome,
        Some(canterlot_hub::maintenance::TerminalOutcome::RolledBack)
    );
    let retry = rpc_call(&socket, &wrong).await;
    assert_eq!(retry["ok"], json!(true), "{retry}");
    peer.close(&hub, machine.machine_id).await;
    running.stop().await;
    finish_hub(hub).await;
}
