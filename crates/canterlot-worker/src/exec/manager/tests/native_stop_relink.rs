use super::*;
use canterlot_proto::worker::{
    ipc::Attached,
    v1::{JournalClosed, JournalRecord, RecordBody, StopExecution},
};
use std::net::Shutdown;
use tokio::{
    io::{AsyncReadExt, copy},
    net::{UnixListener, UnixStream},
    process::Command as Process,
    time::timeout,
};

const PEER_TEST: &str = "exec::manager::tests::native_stop_relink::synthetic_relink_peer";
const PEER_DIR: &str = "CANTERLOT_TEST_STOP_PEER_DIR";
const CUT_BEFORE_STOP: &str = "CANTERLOT_TEST_STOP_CUT_BEFORE";
const SECRET: &[u8] = b"synthetic-relink-attach";
const DEADLINE: Duration = Duration::from_secs(10);

#[tokio::test]
async fn synthetic_relink_peer() {
    let Some(root) = std::env::var_os(PEER_DIR).map(PathBuf::from) else {
        return;
    };
    let listener = UnixListener::bind(root.join("supervisor.sock")).unwrap();
    for index in 0..2 {
        // Подключение моста подтверждает готовность слушателя с PID этого процесса.
        let mut bridge = UnixStream::connect(root.join("bridge.sock")).await.unwrap();
        let (mut worker, _) = listener.accept().await.unwrap();
        let attach = read_catalog_down(&mut worker).await;
        let (_, mut write) = bridge.split();
        write_message(&mut write, &ControlToSupervisor { msg: Some(attach) })
            .await
            .unwrap();
        let attached: SupervisorToControl = read_message(&mut bridge).await.unwrap();
        if index == 0 && std::env::var_os(CUT_BEFORE_STOP).is_some() {
            // Закрываем чтение до ответа Attached, чтобы Stop не мог попасть в буфер сокета.
            let socket = worker.into_std().unwrap();
            socket.shutdown(Shutdown::Read).unwrap();
            worker = UnixStream::from_std(socket).unwrap();
            let (_, mut write) = worker.split();
            write_message(&mut write, &attached).await.unwrap();
        } else {
            let (mut read_worker, mut write_worker) = worker.split();
            write_message(&mut write_worker, &attached).await.unwrap();
            let (mut read_bridge, mut write_bridge) = bridge.split();
            tokio::select! {
                result = copy(&mut read_worker, &mut write_bridge) => { result.unwrap(); }
                result = copy(&mut read_bridge, &mut write_worker) => { result.unwrap(); }
            }
        }
    }
}

async fn admit(thread: &StoreThread, manager: &ExecutionManager, command: &Command) {
    let stored = command.clone();
    let accept = thread
        .client()
        .call(move |slot| Ok(open(slot)?.accept_command(&stored)?))
        .await
        .unwrap();
    manager.handle(command.clone(), accept).await.unwrap();
}

fn stop(start: &Command, generation: u64, force: bool) -> Command {
    Command {
        command_id: Uuid::now_v7().to_string(),
        execution_generation: generation,
        kind: Some(Kind::StopExecution(StopExecution { force })),
        ..start.clone()
    }
}

async fn accept_bridge(listener: &UnixListener) -> UnixStream {
    timeout(DEADLINE, listener.accept())
        .await
        .expect("synthetic peer bridge readiness")
        .unwrap()
        .0
}

async fn authenticate(bridge: &mut UnixStream, owner: &Ownership, journal: Uuid) {
    let down::Msg::Attach(attach) = read_catalog_down(bridge).await else {
        panic!("expected Attach");
    };
    assert_eq!(attach.execution_id, owner.execution_id);
    assert_eq!(attach.generation, owner.generation);
    assert_eq!(attach.secret, SECRET);
    write_catalog_up(
        bridge,
        up::Msg::Attached(Attached {
            pid: owner.supervisor_pid,
            start_ticks: owner.supervisor_start_ticks,
            sj_journal_id: journal.to_string(),
            ipc_capabilities: vec![IPC_CAP_GO_NATIVE_EXECUTION_V1.into()],
            ..Default::default()
        }),
    )
    .await;
}

async fn expect_stop(peer: &mut UnixStream, command: &Command, force: bool) {
    let frame = read_catalog_down(peer).await;
    assert!(
        matches!(&frame, down::Msg::Stop(request)
            if request.command_id == command.command_id
                && request.dispatch_attempt == command.dispatch_attempt
                && request.force == force),
        "expected the exact Stop (force={force}), received {frame:?}"
    );
}

#[tokio::test]
async fn g2_365_lost_watcher_replays_stop_after_ipc_cut_before_write() {
    exercise_relink(true, false).await;
}

#[tokio::test]
async fn g2_365_lost_watcher_replays_stop_after_ipc_cut_after_write() {
    exercise_relink(false, true).await;
}

async fn exercise_relink(cut_before: bool, reported: bool) {
    let (root, thread, manager, mut relays) = catalog_environment().await;
    let directory = root.path().join("store");
    let listener = UnixListener::bind(root.path().join("bridge.sock")).unwrap();
    let mut launch_peer = Process::new(std::env::current_exe().unwrap());
    launch_peer
        .args(["--exact", PEER_TEST, "--nocapture"])
        .env(PEER_DIR, root.path())
        .env_remove(CUT_BEFORE_STOP)
        .kill_on_drop(true);
    if cut_before {
        launch_peer.env(CUT_BEFORE_STOP, "1");
    }
    let mut peer_process = launch_peer.spawn().unwrap();
    let mut first = accept_bridge(&listener).await;
    let pid = peer_process.id().unwrap();

    let execution = Uuid::now_v7();
    let journal = Uuid::now_v7();
    let mut start = native_route_command(&Uuid::now_v7().to_string(), execution, 1);
    configure_watch_native_start(root.path(), &manager, &mut start);
    let (admission, mut owner) = g2_352_attached_start(&thread, &start, journal, false).await;
    let link = manager.native_hub_link(Uuid::now_v7(), Some(admission));
    let exec_dir = directory.join("executions").join(execution.to_string());
    let socket = root.path().join("supervisor.sock");
    fs::create_dir_all(&exec_dir).unwrap();
    fs::write(exec_dir.join("secret"), SECRET).unwrap();
    fs::write(
        exec_dir.join("spec.toml"),
        format!(
            "execution_id = \"{execution}\"\ngeneration = 1\nipc_socket = {:?}\n",
            socket.to_str().unwrap()
        ),
    )
    .unwrap();
    owner.boot_id = manager.shared.boot_id().await.unwrap().clone();
    owner.supervisor_pid = pid;
    owner.supervisor_start_ticks = procfs::stat(pid).unwrap().start_ticks;
    owner.exec_dir = exec_dir.to_str().unwrap().into();
    owner.ipc_socket = socket.to_str().unwrap().into();
    owner.secret_sha256 = sha256(SECRET);
    thread
        .client()
        .call({
            let owner = owner.clone();
            move |slot| Ok(open(slot)?.update_ownership(owner)?)
        })
        .await
        .unwrap();
    catalog_execution(
        &manager.shared,
        execution,
        owner.conversation_id.parse().unwrap(),
        1,
    );
    report_owner_lost(&manager.shared, execution, 1)
        .await
        .unwrap();
    let owner = thread
        .client()
        .call(move |slot| {
            let store = open(slot)?;
            if reported {
                store.on_cj_ack(store.cj_cursor()?.last_seq)?;
            }
            Ok(store.ownership().get(execution).unwrap().clone())
        })
        .await
        .unwrap();
    assert_eq!(is_reported(&owner), reported);
    assert_eq!(is_orphaned(&owner), !reported);
    assert!(lost::watch(&manager.shared, owner.clone(), None));

    let stale = stop(&start, 2, true);
    let ordinary = stop(&start, 1, false);
    let resolve = Command {
        command_id: Uuid::now_v7().to_string(),
        kind: Some(Kind::ResolveOwnerLost(Default::default())),
        ..start.clone()
    };
    admit(&thread, &manager, &stale).await;
    admit(&thread, &manager, &ordinary).await;
    admit(&thread, &manager, &resolve).await;
    authenticate(&mut first, &owner, journal).await;
    if cut_before {
        assert_eq!(
            timeout(DEADLINE, first.read(&mut [0]))
                .await
                .unwrap()
                .unwrap(),
            0,
            "the first peer dropped before receiving Stop"
        );
    } else {
        expect_stop(&mut first, &ordinary, false).await;
    }
    drop(first);

    let mut second = accept_bridge(&listener).await;
    authenticate(&mut second, &owner, journal).await;
    expect_stop(&mut second, &ordinary, false).await;
    // Повтор той же команды не создаёт кадра, а отдельная эскалация проходит.
    admit(&thread, &manager, &ordinary).await;
    manager
        .route_durable_native(start.clone(), link.dispatch.clone().unwrap())
        .await
        .unwrap();
    let force = stop(&start, 1, true);
    admit(&thread, &manager, &force).await;
    expect_stop(&mut second, &force, true).await;

    let pending = [
        start.command_id.clone(),
        ordinary.command_id.clone(),
        force.command_id.clone(),
    ];
    let completed = [stale.command_id, resolve.command_id];
    thread
        .client()
        .call({
            let pending = pending.clone();
            let completed = completed.clone();
            move |slot| {
                let store = open(slot)?;
                for id in pending {
                    let state = store.command_state(&id)?.unwrap();
                    assert!(!state.terminal && !state.transmitted, "{id}");
                }
                for id in completed {
                    assert!(store.command_state(&id)?.unwrap().terminal, "{id}");
                }
                let owner = store.ownership().get(execution).unwrap();
                assert!(!is_reported(owner) && !is_orphaned(owner));
                assert!(owner.reclaimed_cj_seq > 0);
                Ok(())
            }
        })
        .await
        .unwrap();

    let closed = JournalRecord {
        seq: 1,
        body: Some(RecordBody {
            body: Some(Body::JournalClosed(JournalClosed {
                execution_id: execution.to_string(),
                generation: 1,
                reason: "stopped".into(),
            })),
        }),
    };
    write_catalog_up(
        &mut second,
        up::Msg::SjBatch(SjBatch {
            journal_id: journal.to_string(),
            records: vec![closed.clone()],
        }),
    )
    .await;
    let batch = timeout(DEADLINE, relays.recv()).await.unwrap().unwrap();
    assert_eq!(batch.journal_id, journal);
    assert_eq!(batch.records, vec![closed]);
    manager.on_sj_ack(journal, 1);
    assert!(
        matches!(read_catalog_down(&mut second).await, down::Msg::SjAck(ack) if ack.up_to_seq == 1)
    );
    drop(second);
    assert!(
        timeout(DEADLINE, peer_process.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    drop(link);
    timeout(DEADLINE, manager.shutdown()).await.unwrap();
    assert!(relays.try_recv().is_err(), "unexpected repeated SJ relay");
    thread.close().await.unwrap();

    let reopened = WorkerStore::open(&directory).unwrap();
    let owner = reopened.ownership().get(execution).unwrap();
    assert_eq!(owner.phase, OwnershipPhase::Released as i32);
    for id in pending.into_iter().chain(completed) {
        let state = reopened.command_state(&id).unwrap().unwrap();
        assert!(state.terminal && !state.transmitted, "{id}");
    }
    let reclaim_count = reopened
        .cj_records_from(owner.reclaimed_cj_seq, 1024 * 1024)
        .unwrap()
        .into_iter()
        .filter(|record| matches!(&record.body, Some(RecordBody { body: Some(Body::ExecutionState(fact)) })
            if fact.execution_id == owner.execution_id && fact.outcome == canterlot_proto::OWNER_RECLAIMED))
        .count();
    assert_eq!(reclaim_count, 1);
}
