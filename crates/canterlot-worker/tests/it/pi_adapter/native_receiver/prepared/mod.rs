use super::*;
use canterlot_proto::worker::v1::GoNativeExecutionBinding;
use canterlot_worker::containment::start_ticks;

mod background;
mod compact_boundary;
mod concurrent;
mod local;
mod reattach;
mod regressions;
mod session_replay;
mod worker_data;
use local::Local;

const TARGET: usize = 1;
const MODEL: &str = "opencode-go/pi-fixture";

fn fixture() -> (Bench, Local, PathBuf) {
    prepare_fixture(Bench::fixture("turn"), "pi")
}

fn prepare_fixture(bench: Bench, harness: &str) -> (Bench, Local, PathBuf) {
    let log = observe(&bench);
    let package = bench.cfg.package_dir.as_ref().unwrap();
    fs::write(
        package.join("package.json"),
        json!({"name":"@earendil-works/pi-coding-agent","version":"1.10.0"}).to_string(),
    )
    .unwrap();
    let local = Local::new(bench._root.path(), harness, MODEL);
    seed_agent(&local.roots[TARGET].join(".pi/agent"), "ready-pi");
    seed_agent(&local.roots[1 - TARGET].join(".pi/agent"), "other-pi");
    seed_agent(bench.cfg.agent_dir.as_deref().unwrap(), "ordinary-pi");
    seed_agent(&bench.home.join(".pi/agent"), "ordinary-pi");
    (bench, local, log)
}

fn configure(bench: &mut Bench, local: &Local, pin: GoNativeExecutionBinding) {
    bench.adapter = prepared_adapter(bench, local, pin);
    bench.spec.model = MODEL.into();
}

fn prepared_adapter(bench: &Bench, local: &Local, pin: GoNativeExecutionBinding) -> PiAdapter {
    let home = &bench.home;
    let mut decoys: Vec<(OsString, OsString)> = [
        ("HOME", home.clone()),
        ("XDG_CONFIG_HOME", home.join("config")),
        ("XDG_DATA_HOME", home.join("data")),
        ("XDG_STATE_HOME", home.join("state")),
        ("XDG_CACHE_HOME", home.join("cache")),
        ("XDG_RUNTIME_DIR", home.join("runtime")),
        ("TMPDIR", home.join("tmp")),
        ("PI_CODING_AGENT_DIR", home.join(".pi/agent")),
    ]
    .into_iter()
    .map(|(key, path)| (key.into(), path.into_os_string()))
    .collect();
    decoys.extend([
        ("OPENCODE_GO_API_KEY".into(), "fixture-inherited-go".into()),
        (
            "CANTERLOT_TEST_INHERITED".into(),
            "fixture-inherited-config".into(),
        ),
    ]);
    PiAdapter::new(
        bench.cfg.clone(),
        bench.exec.clone(),
        Duration::from_secs(10),
    )
    .with_ready_wait(WAIT)
    .with_data_dir(bench.data.clone())
    .with_native_go_profile_for_test(local.config.clone(), pin, decoys)
}

fn assert_gone(started: &Started) {
    assert_ne!(
        start_ticks(started.cli_pid).ok(),
        Some(started.cli_start_ticks)
    );
}

fn assert_receiver(row: &Value) {
    assert_eq!(row["login"], "ready-pi");
    assert_eq!(row["paths"]["HOME"], "native-secondary");
    for (name, suffix) in [
        ("XDG_CONFIG_HOME", ".config"),
        ("XDG_DATA_HOME", ".local/share"),
        ("XDG_STATE_HOME", ".local/state"),
        ("XDG_CACHE_HOME", ".cache"),
    ] {
        assert_eq!(row["paths"][name], format!("native-secondary/{suffix}"));
    }
    assert!(row["paths"]["XDG_RUNTIME_DIR"].is_null());
    assert!(
        row["paths"]["TMPDIR"]
            .as_str()
            .is_some_and(|path| !path.starts_with("home/"))
    );
    assert!(!row["agent"].as_str().unwrap().starts_with("home/"));
    assert_ne!(row["agent"], "owner");
    assert_eq!(row["config"], "ready-pi");
    assert_eq!(row["api_key_present"], false);
    assert_eq!(row["inherited"], false);
}

#[tokio::test]
async fn prepared_secondary_receives_fresh_and_resumed_prompt_with_idle_catalog_slot() {
    let (mut bench, local, log) = fixture();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let fresh = bench.start_ok().await;
    local.assert_no_key_opens();
    local.assert_catalog_available(TARGET);
    bench.turn("Say hi").await;
    local.assert_no_key_opens();
    bench.close().await;
    assert_gone(&fresh);

    bench.spec.execution_id = Uuid::now_v7();
    bench.spec.native_conversation_id = Some(fresh.native_conversation_id.clone());
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let resumed = bench.start_ok().await;
    assert_eq!(resumed.native_conversation_id, fresh.native_conversation_id);
    local.assert_catalog_available(TARGET);
    bench.turn("Say hi").await;
    local.assert_no_key_opens();
    bench.close().await;
    assert_gone(&resumed);

    let rows = observations(&log);
    let children: Vec<_> = rows.iter().filter(|row| row["op"] == "exec").collect();
    assert_eq!(children.len(), 2);
    for (row, started, resume) in [(children[0], fresh, false), (children[1], resumed, true)] {
        assert_receiver(row);
        assert_eq!(row["pid"], started.cli_pid);
        assert_eq!(row["resume"], resume);
    }
    for row in rows.iter().filter(|row| row["op"] == "probe") {
        assert_receiver(row);
        assert!(
            children
                .iter()
                .all(|launch| launch["agent"] != row["agent"])
        );
        assert!(
            children
                .iter()
                .all(|launch| launch["paths"]["TMPDIR"] != row["paths"]["TMPDIR"])
        );
    }
    let frames = bench.log_frames();
    let starts = start_positions(&frames);
    assert_eq!(starts.len(), 2);
    for slice in [&frames[starts[0]..starts[1]], &frames[starts[1]..]] {
        assert!(prompt_position(slice, "Say hi").is_some());
    }
}

#[tokio::test]
async fn prepared_secondary_rejects_mismatched_label_and_missing_login() {
    let (mut bench, local, log) = fixture();
    configure(&mut bench, &local, local.sibling_source_pin(TARGET));
    assert!(bench.start().await.is_err());
    assert!(observations(&log).is_empty());
    assert!(bench.log_frames().is_empty());
    local.assert_no_key_opens();

    fs::remove_file(local.roots[TARGET].join(".pi/agent/auth.json")).unwrap();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    assert!(bench.start().await.is_err());
    assert!(
        bench.log_frames().is_empty(),
        "execution child started without native login"
    );
    for row in observations(&log).iter().filter(|row| row["op"] == "probe") {
        assert_eq!(row["paths"]["HOME"], "native-secondary");
        assert!(row["login"].is_null());
    }
    local.assert_no_key_opens();
}

#[tokio::test]
async fn prepared_secondary_rejects_stale_effects_but_can_stop() {
    for rotate in [true, false] {
        let (mut bench, local, log) = fixture();
        configure(&mut bench, &local, local.pins[TARGET].clone());
        let started = bench.start_ok().await;
        local.assert_catalog_available(TARGET);
        local.assert_no_key_opens();
        if rotate {
            local.rotate_source(TARGET);
        } else {
            // Новый inode даёт наблюдаемую смену входа без доступа к содержимому.
            let login = local.roots[TARGET].join(".pi/agent/auth.json");
            fs::rename(&login, login.with_extension("old")).unwrap();
            seed_agent(login.parent().unwrap(), "other-pi");
        }
        let mark = bench.log_frames().len();
        let boots = observations(&log)
            .iter()
            .filter(|row| row["op"] == "exec")
            .count();
        let input = bench.input("stale Pi input");
        assert!(matches!(
            bench.transmit(&input).await,
            TransmitOutcome::Rejected(_)
        ));
        bench.close().await;
        assert_gone(&started);
        assert!(prompt_position(&bench.log_frames()[mark..], &input.text).is_none());
        assert_eq!(
            observations(&log)
                .iter()
                .filter(|row| row["op"] == "exec")
                .count(),
            boots
        );
        local.assert_no_key_opens();
    }
}

#[tokio::test]
async fn prepared_secondary_file_cannot_resume_with_another_valid_pin() {
    let (mut bench, local, log) = fixture();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;
    bench.close().await;
    assert_gone(&started);
    let mark = bench.starts().len();
    bench.spec.execution_id = Uuid::now_v7();
    bench.spec.native_conversation_id = Some(started.native_conversation_id);
    configure(&mut bench, &local, local.pins[1 - TARGET].clone());
    assert!(bench.start().await.is_err());
    assert_eq!(bench.starts().len(), mark);
    assert_eq!(
        observations(&log)
            .iter()
            .filter(|row| row["op"] == "exec")
            .count(),
        mark
    );
    local.assert_no_key_opens();
}

#[tokio::test]
async fn g2_347_spawned_supervisor_starts_synthetic_native_pi_once() {
    native_supervisor_negotiation(NativeSpawnCase::Ready).await;
}

#[tokio::test]
async fn g2_347_old_supervisor_releases_native_start_without_cli() {
    native_supervisor_negotiation(NativeSpawnCase::OldPeer).await;
}

#[tokio::test]
async fn g2_349_profile_drift_during_attach_stops_unstarted_supervisor() {
    native_supervisor_negotiation(NativeSpawnCase::DriftDuringAttach).await;
}

#[tokio::test]
async fn g2_347_busy_start_retries_on_same_hub_connection() {
    native_supervisor_negotiation(NativeSpawnCase::BusyBeforeStart).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NativeSpawnCase {
    Ready,
    BusyBeforeStart,
    OldPeer,
    DriftDuringAttach,
}

async fn native_supervisor_negotiation(case: NativeSpawnCase) {
    use crate::{
        process_guard::ProcessGuard,
        support::{Behavior, Observed, ProtocolHub},
    };
    use canterlot_proto::{
        go_native_execution::{CAPABILITY_DATA_INCARNATION_V1, CAPABILITY_GO_NATIVE_EXECUTION_V1},
        release::ReleaseGates,
        worker::v1::{
            CancelInput, Command, ControlDown, GoNativeStart, Instructions, StartExecution,
            StopExecution, command::Kind, control_down, control_up, data_up, record_body::Body,
        },
    };
    use canterlot_worker::{
        session::{SessionState, Worker},
        store::WorkerStore,
    };
    use tokio::{sync::watch, time::timeout};

    let (bench, local, log) = fixture();
    let (mut hub, unused_store) = ProtocolHub::start(Behavior {
        generation: local.config.restore_generation,
        capabilities: vec![
            CAPABILITY_GO_NATIVE_EXECUTION_V1.into(),
            CAPABILITY_DATA_INCARNATION_V1.into(),
            "exec_v1".into(),
            "pilot_v1".into(),
        ],
        ..Default::default()
    })
    .await;
    drop(unused_store);
    hub.config.machine_id = local.config.machine_id;
    hub.config.data_dir = local.config.data_dir.clone();
    hub.config.go_profiles = local.config.go_profiles.clone();
    hub.config.pi = Some(bench.cfg.clone());
    hub.config.execution.allowed_workdir_roots = vec![bench.spec.workdir.clone()];
    let executable = PathBuf::from(env!("CARGO_BIN_EXE_canterlot-worker"));
    let guard = ProcessGuard::for_executable(bench._root.path(), &executable);
    let mut before_attach = None;
    let supervisor = match case {
        NativeSpawnCase::Ready | NativeSpawnCase::BusyBeforeStart => executable,
        NativeSpawnCase::OldPeer => {
            let path = bench._root.path().join("old-supervisor");
            fs::write(
                &path,
                format!(
                    "#!/bin/sh
exec env -u CANTERLOT_TEST_SEAMS_GO_NATIVE_EXECUTION CANTERLOT_TEST_SEAMS_GO_EXECUTION=1 '{}' \"$@\"
",
                    executable.display(),
                ),
            )
            .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            path
        }
        NativeSpawnCase::DriftDuringAttach => {
            let path = bench._root.path().join("held-supervisor");
            let socket = bench._root.path().join("held.sock");
            let script = bench._root.path().join("hold-supervisor.py");
            fs::write(
                &script,
                r#"
import os
import socket
import sys
address, real, *args = sys.argv[1:]
with socket.socket(socket.AF_UNIX) as barrier:
    barrier.connect(address)
    assert barrier.recv(1) == b"+"
os.execv(real, [real, *args])
"#,
            )
            .unwrap();
            fs::write(
                &path,
                format!(
                    "#!/bin/sh
exec /usr/bin/python3 '{}' '{}' '{}' \"$@\"
",
                    script.display(),
                    socket.display(),
                    executable.display(),
                ),
            )
            .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            before_attach = Some(tokio::net::UnixListener::bind(socket).unwrap());
            path
        }
    };
    hub.config.execution.supervisor_exe = Some(supervisor);
    let store = WorkerStore::open(&hub.config.data_dir).unwrap();
    let worker = Worker::new(hub.config.clone(), store)
        .with_runtime_dir(bench._root.path().join("rt"))
        .with_release_gates(ReleaseGates::tests_with_go_native_execution());
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    timeout(WAIT, state.wait_for(|state| *state == SessionState::Live))
        .await
        .unwrap()
        .unwrap();
    let execution_id = Uuid::now_v7().to_string();
    let command = Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: execution_id.clone(),
        execution_generation: 1,
        kind: Some(Kind::GoNativeStart(GoNativeStart {
            binding: Some(local.pins[TARGET].clone()),
            start: Some(StartExecution {
                conversation_id: Uuid::now_v7().to_string(),
                harness: "pi".into(),
                model: MODEL.into(),
                effort: bench.spec.effort.clone(),
                permission_mode: bench.spec.permission_mode.clone(),
                workdir: bench.spec.workdir.to_str().unwrap().into(),
                instructions: Some(Instructions {
                    mode: "clean".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        })),
    };
    assert!(canterlot_proto::go_native_execution::valid_command(
        &command
    ));
    let busy_profile = (case == NativeSpawnCase::BusyBeforeStart).then(|| {
        canterlot_worker::machine::go_native::acquire_profile_lease(
            &hub.config.data_dir,
            &local.pins[TARGET].native_profile_id,
        )
        .expect("fixture holds the exclusive native profile lock")
    });
    let command_id = command.command_id.clone();
    hub.send(ControlDown {
        msg: Some(control_down::Msg::Command(command.clone())),
    })
    .await;
    if let Some(busy_profile) = busy_profile {
        let target = Uuid::now_v7().to_string();
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(Command {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                execution_id: Uuid::now_v7().to_string(),
                execution_generation: 1,
                kind: Some(Kind::CancelInput(CancelInput {
                    target_command_id: target.clone(),
                    target_dispatch_attempt: 1,
                })),
            })),
        })
        .await;
        // Обе команды проходят один слот выдачи. Ответ отмены означает, что
        // попытка выдачи Start уже вернулась при удерживаемой аренде.
        timeout(WAIT, async {
            let mut stored = false;
            loop {
                if let Observed::Control(message) = hub.event().await
                    && let Some(control_up::Msg::CjRecords(batch)) = message.msg
                {
                    for fact in batch
                        .records
                        .into_iter()
                        .filter_map(|record| record.body.and_then(|body| body.body))
                    {
                        match fact {
                            Body::CommandStored(fact) if fact.command_id == command_id => {
                                stored = true
                            }
                            Body::CancelWon(fact) if fact.command_id == target => {
                                assert!(stored);
                                return;
                            }
                            Body::CommandRejected(fact) if fact.command_id == command_id => {
                                panic!("busy input was rejected")
                            }
                            _ => {}
                        }
                    }
                }
            }
        })
        .await
        .expect("ordinary control passes an admitted busy Start");
        assert!(
            observations(&log)
                .iter()
                .all(|row| row["op"] != "exec" || row["paths"]["HOME"] != "native-secondary")
        );
        drop(busy_profile);
    }
    if let Some(barrier) = before_attach {
        let (mut child, _) = timeout(WAIT, barrier.accept()).await.unwrap().unwrap();
        local.rotate_source(TARGET);
        child.write_all(b"+").await.unwrap();
    }
    let mut journal_closed = false;
    let outcome = timeout(WAIT, async {
        let mut diagnostic = None;
        loop {
            let records = match hub.event().await {
                Observed::Data(message) => match message.msg {
                    Some(data_up::Msg::SjRecords(batch)) => batch.records,
                    _ => continue,
                },
                Observed::Control(message) => match message.msg {
                    Some(control_up::Msg::CjRecords(batch)) => batch.records,
                    _ => continue,
                },
                Observed::Hello(_, _) if case == NativeSpawnCase::BusyBeforeStart => {
                    panic!("busy Start retried on a new hub connection");
                }
                _ => continue,
            };
            for record in records {
                match record.body.and_then(|body| body.body) {
                    Some(Body::JournalClosed(closed)) if closed.execution_id == execution_id => {
                        journal_closed = true;
                    }
                    Some(Body::CommandRejected(fact)) if fact.command_id == command_id => {
                        return Err(fact.reason);
                    }
                    Some(Body::AdapterDiagnostic(fact))
                        if fact.execution_id == execution_id && fact.kind == "start_failed" =>
                    {
                        diagnostic = Some(fact.event_type);
                    }
                    Some(Body::ExecutionState(fact)) if fact.execution_id == execution_id => {
                        if fact.state == "running" {
                            return Ok(());
                        }
                        if fact.state == "failed" {
                            return Err(diagnostic.unwrap_or(fact.outcome));
                        }
                    }
                    _ => {}
                }
            }
        }
    })
    .await;
    if matches!(outcome, Ok(Ok(()))) {
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(command)),
        })
        .await;
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(Command {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                execution_id: execution_id.clone(),
                execution_generation: 1,
                kind: Some(Kind::StopExecution(StopExecution { force: true })),
            })),
        })
        .await;
    }
    let closed = if case != NativeSpawnCase::OldPeer && !journal_closed {
        timeout(WAIT, async {
            loop {
                if let Observed::Data(message) = hub.event().await
                    && let Some(data_up::Msg::SjRecords(batch)) = message.msg
                    && batch.records.into_iter().any(|entry| {
                        matches!(entry.body.and_then(|body| body.body),
                        Some(Body::JournalClosed(closed)) if closed.execution_id == execution_id)
                    })
                {
                    break;
                }
            }
        })
        .await
    } else {
        Ok(())
    };
    stop.send_replace(true);
    timeout(WAIT, join).await.unwrap().unwrap().unwrap();
    let observed = outcome.expect("native startup must reach a terminal observation");
    let observations = observations(&log);
    let launches: Vec<_> = observations
        .iter()
        .filter(|row| {
            row["op"] == "exec"
                && (case != NativeSpawnCase::BusyBeforeStart
                    || row["paths"]["HOME"] == "native-secondary")
        })
        .collect();
    if case == NativeSpawnCase::OldPeer {
        assert_eq!(observed, Err("capability_missing".into()));
        assert!(launches.is_empty());
        assert!(guard.members().is_empty());
        let store = WorkerStore::open(&hub.config.data_dir).unwrap();
        let ownership = store
            .ownership()
            .get(execution_id.parse().unwrap())
            .unwrap();
        assert_eq!(
            ownership.phase,
            canterlot_proto::worker::ipc::OwnershipPhase::Released as i32
        );
    } else if case == NativeSpawnCase::DriftDuringAttach {
        assert_eq!(observed, Err("local_native_source_changed".into()));
        assert!(launches.is_empty());
        closed.expect("the unstarted supervisor must close its journal after refusal");
    } else {
        closed.expect("the running supervisor must close its journal after Stop");
        assert_eq!(observed, Ok(()));
        assert_eq!(launches.len(), 1);
        assert_receiver(launches[0]);
    }
    local.assert_no_key_opens();
}

#[path = "../../../../../src/adapter/pi/failed_native_switch_tests.rs"]
mod failed_native_switch_tests;

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn authenticated_hub_renews_native_pi_input_and_stops_after_reconnect() {
    let pool = canterlot_hub::testkit::db().await;
    let (bench, local, log) = fixture();
    let mut config = (*local.config).clone();
    config.pi = Some(bench.cfg.clone());
    let _other = canterlot_worker::machine::go_native::acquire_profile_lease(
        &config.data_dir,
        &local.pins[1 - TARGET].native_profile_id,
    )
    .unwrap();
    crate::native_input::exercise(
        pool,
        config,
        local.pins[TARGET].clone(),
        &bench.spec,
        true,
        || {
            bench
                .log_frames()
                .iter()
                .filter(|row| row["type"] == "prompt")
                .map(|row| row["message"].as_str().unwrap().to_owned())
                .collect()
        },
    )
    .await;
    let rows = observations(&log);
    let execution: Vec<_> = rows
        .iter()
        .filter(|row| row["op"] == "exec" && row["login"] == "ready-pi")
        .collect();
    assert_eq!(execution.len(), 1);
    assert_receiver(execution[0]);
    local.assert_no_key_opens();
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn authenticated_hub_establishes_reserved_native_pi_start_and_stops() {
    let pool = canterlot_hub::testkit::db().await;
    reserved_start(pool, crate::native_input::StartPath::Replay).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_664_pi_free_http_start_behind_limits_snapshot() {
    let pool = canterlot_hub::testkit::db().await;
    reserved_start(pool, crate::native_input::StartPath::HttpFreeSnapshot).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_609_pi_start_keeps_original_control_and_data() {
    let pool = canterlot_hub::testkit::db().await;
    reserved_start(pool, crate::native_input::StartPath::Original).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_609_pi_reconciliation_and_catalog_share_first_connection() {
    let pool = canterlot_hub::testkit::db().await;
    reserved_start(pool, crate::native_input::StartPath::Reconcile).await;
}

#[cfg(feature = "fault-injection")]
async fn reserved_start(pool: sqlx::PgPool, path: crate::native_input::StartPath) {
    let (bench, local, log) = fixture();
    let mut config = (*local.config).clone();
    config.pi = Some(bench.cfg.clone());
    let _other = canterlot_worker::machine::go_native::acquire_profile_lease(
        &config.data_dir,
        &local.pins[1 - TARGET].native_profile_id,
    )
    .unwrap();
    crate::native_input::establish_start(
        path,
        pool,
        config,
        local.pins[TARGET].clone(),
        &bench.spec,
        || {
            bench
                .log_frames()
                .iter()
                .filter(|row| row["type"] == "prompt")
                .map(|row| row["message"].as_str().unwrap().to_owned())
                .collect()
        },
        || {
            observations(&log)
                .iter()
                .filter(|row| row["op"] == "exec" && row["login"] == "ready-pi")
                .count()
        },
    )
    .await;
    let rows = observations(&log);
    let execution: Vec<_> = rows
        .iter()
        .filter(|row| row["op"] == "exec" && row["login"] == "ready-pi")
        .collect();
    assert_eq!(execution.len(), 1);
    assert_receiver(execution[0]);
    assert!(bench.log_frames().iter().all(|row| row["type"] != "prompt"));
    local.assert_no_key_opens();
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn authenticated_hub_persisted_native_pi_input_runs_and_settles() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::Settle).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_616_pi_owner_start_and_paid_input_settle_on_first_connection() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::OriginalSettle).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_622_pi_http_start_settles_first_paid_input() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::HttpSettle).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_622_pi_http_start_and_http_input_settle_once() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::HttpInput).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_661_pi_owner_http_resume_paid_continues_exact_history() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::HttpResume {
            purge: false,
            free: false,
        },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_661_pi_owner_http_resume_free_continues_exact_history() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::HttpResume {
            purge: false,
            free: true,
        },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_672_pi_owner_http_resume_paid_after_event_purge() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::HttpResume {
            purge: true,
            free: false,
        },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_672_pi_owner_http_resume_free_after_event_purge() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::HttpResume {
            purge: true,
            free: true,
        },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_652_pi_owner_http_manual_compact_paid_settles_once() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::HttpCompact { free: false },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_652_pi_owner_http_manual_compact_free_settles_once() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::HttpCompact { free: true },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_622_pi_http_start_records_prevented_handoff() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::HttpPrevent).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_622_pi_http_start_replacement_cannot_record_handoff() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::HttpLose).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_609_pi_prevents_exact_handoff_before_intent() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::Prevent).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_609_pi_lost_observation_cannot_renew_on_replacement() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::Lose).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn authenticated_hub_http_free_native_pi_input_runs_without_paid_poll() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::HttpFreeInput).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn explicit_schedule_pi_reaches_one_process_prompt() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::Schedule { free: true },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_650_pi_explicit_native_delegate_paid_delivers_once_and_respects_revoke() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::Delegate { free: false },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_650_pi_explicit_native_delegate_free_delivers_once_and_respects_revoke() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::Delegate { free: true },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
async fn persisted_input(pool: sqlx::PgPool, path: crate::native_input::InputPath) {
    let (bench, local, log) = if matches!(path, crate::native_input::InputPath::HttpCompact { .. })
    {
        let turn = fs::read_to_string(evidence_path("turn")).unwrap();
        let compact = compact_script(vec![
            compact_started(),
            compact_ok_end(120),
            compact_success_response(120),
        ]);
        prepare_fixture(Bench::scripted(&format!("{turn}\n{compact}"), &[]), "pi")
    } else {
        fixture()
    };
    let mut config = (*local.config).clone();
    config.pi = Some(bench.cfg.clone());
    let _other = canterlot_worker::machine::go_native::acquire_profile_lease(
        &config.data_dir,
        &local.pins[1 - TARGET].native_profile_id,
    )
    .unwrap();
    let compact = crate::native_input::exercise_native_input(
        path,
        pool,
        config,
        local.pins[TARGET].clone(),
        &bench.spec,
        || {
            bench
                .log_frames()
                .iter()
                .filter(|row| row["type"] == "prompt")
                .map(|row| row["message"].as_str().unwrap().to_owned())
                .collect()
        },
        (
            || {
                observations(&log)
                    .iter()
                    .filter(|row| row["op"] == "exec" && row["login"] == "ready-pi")
                    .count()
            },
            |_| {},
        ),
    )
    .await;
    let rows = observations(&log);
    let execution: Vec<_> = rows
        .iter()
        .filter(|row| row["op"] == "exec" && row["login"] == "ready-pi")
        .collect();
    let resumed = matches!(path, crate::native_input::InputPath::HttpResume { .. });
    assert_eq!(execution.len(), if resumed { 2 } else { 1 });
    for child in &execution {
        assert_receiver(child);
    }
    if resumed {
        assert_ne!(execution[0]["pid"], execution[1]["pid"]);
        assert_eq!(execution[0]["resume"], false);
        assert_eq!(execution[1]["resume"], true);
    }
    let frames = bench.log_frames();
    if let Some(id) = compact {
        let sent: Vec<_> = frames
            .iter()
            .filter(|row| row["type"] == "compact")
            .collect();
        assert_eq!(
            sent,
            [&json!({"id": format!("m_{id}_1"), "type": "compact"})]
        );
        let pid = u32::try_from(execution[0]["pid"].as_u64().unwrap()).unwrap();
        assert!(start_ticks(pid).is_err(), "Pi survived Stop");
    }
    let prompts: Vec<_> = frames
        .iter()
        .filter(|row| row["type"] == "prompt")
        .collect();
    if path.observes() {
        assert!(prompts.is_empty());
        local.assert_no_key_opens();
        return;
    }
    assert_eq!(prompts.len(), if resumed { 2 } else { 1 });
    if matches!(path, crate::native_input::InputPath::Delegate { .. }) {
        let text = prompts[0]["message"].as_str().unwrap();
        assert_eq!(
            text.split_once("\n\n").unwrap().1,
            crate::native_input::NATIVE_INPUT_PROMPT
        );
        let pid = u32::try_from(execution[0]["pid"].as_u64().unwrap()).unwrap();
        assert!(start_ticks(pid).is_err(), "Pi survived Stop");
    } else {
        assert_eq!(
            prompts[0]["message"],
            crate::native_input::NATIVE_INPUT_PROMPT
        );
    }
    local.assert_no_key_opens();
}
