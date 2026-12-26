use super::*;
use canterlot_proto::worker::{
    ipc::Attached,
    v1::{GoNativeInput, StopExecution},
};

fn native_input(execution: Uuid, cancel: bool) -> (Command, Command) {
    let (mut input, control) = input_control_test_commands(execution, cancel);
    let Some(Kind::GoNativeStart(start)) =
        native_route_command(&input.command_id, execution, input.dispatch_attempt).kind
    else {
        unreachable!()
    };
    input.kind = Some(Kind::GoNativeInput(GoNativeInput {
        binding: start.binding,
        input: Some(DeliverInput {
            conversation_id: start.start.unwrap().conversation_id,
            input_id: Uuid::now_v7().to_string(),
            ..Default::default()
        }),
    }));
    (input, control)
}

fn admit(store: &mut WorkerStore, input: &Command) -> crate::store::NativeGoAdmissionAuthorized {
    let binding = crate::go_execution::native_command_binding(input).unwrap();
    store
        .set_restore_generation(binding.restore_generation.parse().unwrap())
        .unwrap();
    let admission = store
        .activate_native_go_local_opt_in(crate::store::NativeGoLocalOptInAuthorized::for_test())
        .unwrap()
        .admission()
        .unwrap();
    assert!(matches!(
        store
            .accept_native_command_authorized(input, admission, true)
            .unwrap(),
        crate::store::Accept::Stored { .. }
    ));
    admission
}

async fn after_reopen(cancel: bool, reserved: bool, attached: bool) {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("store");
    let execution = Uuid::now_v7();
    let (input, control) = native_input(execution, cancel);
    let mut store = WorkerStore::open(&directory).unwrap();
    let admission = admit(&mut store, &input);
    if reserved {
        assert!(
            store
                .reserve_native_handoff(&input, admission)
                .unwrap()
                .is_some()
        );
    }
    assert!(matches!(
        store.accept_command(&control).unwrap(),
        crate::store::Accept::Stored { .. }
    ));
    drop(store);

    let store = WorkerStore::open(&directory).unwrap();
    assert_eq!(
        store.native_handoff_reserved(&input.command_id, input.dispatch_attempt),
        reserved
    );
    let thread = StoreThread::new(store);
    let (relay, _rx) = mpsc::channel(1);
    let manager = ExecutionManager::new_with_runtime_dir(
        ExecutionConfig::default(),
        thread.client(),
        relay,
        Some(root.path().join("runtime")),
    );
    let mut peer = None;
    if attached {
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), execution, 1, rx);
        actor.native_binding = crate::go_execution::native_command_binding(&input).cloned();
        let (local, remote) = tokio::net::UnixStream::pair().unwrap();
        let (read, write) = local.into_split();
        actor.relink(spawn::Linked {
            read,
            write,
            attached: Attached {
                sj_journal_id: Uuid::now_v7().to_string(),
                ipc_capabilities: vec![IPC_CAP_GO_NATIVE_EXECUTION_V1.into()],
                ..Default::default()
            },
        });
        assert!(actor.handed.is_empty());
        actor.on_command(control.clone()).await.unwrap();
        peer = Some(remote);
    } else {
        answer_without_execution(&manager.shared, &control)
            .await
            .unwrap();
    }
    manager.shutdown().await;
    thread.close().await.unwrap();

    let store = WorkerStore::open(&directory).unwrap();
    assert_eq!(
        store
            .input_control_outcome(&input.command_id, 1, cancel)
            .unwrap(),
        if !reserved {
            Some(true)
        } else if attached {
            None
        } else {
            Some(false)
        },
        "reopened native Input control outcome"
    );
    assert_eq!(
        store
            .command_state(&input.command_id)
            .unwrap()
            .unwrap()
            .terminal,
        !reserved
    );
    assert!(
        store
            .command_state(&control.command_id)
            .unwrap()
            .unwrap()
            .terminal
    );
    if let Some(mut peer) = peer {
        let msg = read_catalog_down(&mut peer).await;
        let target = match msg {
            down::Msg::Cancel(request) if cancel => {
                (request.target_command_id, request.target_dispatch_attempt)
            }
            down::Msg::Withdraw(request) if !cancel => {
                (request.target_command_id, request.target_dispatch_attempt)
            }
            other => panic!("unexpected control frame: {other:?}"),
        };
        assert_eq!(target, (input.command_id, input.dispatch_attempt));
        use tokio::io::AsyncReadExt;
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    }
}

#[tokio::test]
async fn g2_438_reserved_cancel_reopened_without_supervisor() {
    after_reopen(true, true, false).await;
}

#[tokio::test]
async fn g2_438_reserved_withdraw_reopened_with_empty_attached() {
    after_reopen(false, true, true).await;
}

#[tokio::test]
async fn g2_438_unissued_control_reopened() {
    after_reopen(true, false, false).await;
    after_reopen(false, false, false).await;
}

fn control_before_reservation(cancel: bool, stop: bool, matching: bool) {
    let root = tempfile::tempdir().unwrap();
    let mut store = WorkerStore::open(&root.path().join("store")).unwrap();
    let (input, mut control) = native_input(Uuid::now_v7(), cancel);
    if stop {
        control.kind = Some(Kind::StopExecution(StopExecution { force: false }));
    }
    let admission = admit(&mut store, &input);
    if !matching {
        control.execution_generation += 1;
    }
    assert!(matches!(
        store.accept_command(&control).unwrap(),
        crate::store::Accept::Stored { .. }
    ));
    let _ = store.reserve_native_handoff(&input, admission).unwrap();
    assert_eq!(
        store.native_handoff_reserved(&input.command_id, input.dispatch_attempt),
        !matching,
        "pending control precedes native Input reservation"
    );
    assert_eq!(
        store.inbox_command(&control.command_id, 1).unwrap(),
        Some(control)
    );
}

#[test]
fn g2_438_pending_cancel_blocks_reservation() {
    control_before_reservation(true, false, true);
}

#[test]
fn g2_438_pending_withdraw_blocks_reservation() {
    control_before_reservation(false, false, true);
}

#[test]
fn g2_438_pending_stop_blocks_reservation() {
    control_before_reservation(false, true, true);
}

#[test]
fn g2_438_foreign_generation_does_not_block_reservation() {
    control_before_reservation(true, false, false);
    control_before_reservation(false, false, false);
    control_before_reservation(false, true, false);
}
