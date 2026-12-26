mod review_474;
mod review_492;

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
        let pending = control.clone();
        let was_pending = thread
            .client()
            .call(move |slot| {
                Ok(
                    open(slot)?.inbox_command(&pending.command_id, pending.dispatch_attempt)?
                        == Some(pending),
                )
            })
            .await
            .unwrap();
        assert!(
            was_pending,
            "socket enqueue must leave the native control receipt pending"
        );
        actor.on_command(control.clone()).await.unwrap();
        let mut remote = remote;
        let msg = read_catalog_down(&mut remote).await;
        let target = match msg {
            down::Msg::Cancel(request) if cancel => {
                (request.target_command_id, request.target_dispatch_attempt)
            }
            down::Msg::Withdraw(request) if !cancel => {
                (request.target_command_id, request.target_dispatch_attempt)
            }
            other => panic!("unexpected control frame: {other:?}"),
        };
        assert_eq!(target, (input.command_id.clone(), input.dispatch_attempt));
        assert_eq!(
            remote.try_read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        actor
            .on_batch(SjBatch {
                journal_id: actor.journal_id.unwrap().to_string(),
                records: vec![canterlot_proto::worker::v1::JournalRecord {
                    seq: 1,
                    body: Some(canterlot_proto::worker::v1::RecordBody {
                        body: Some(Body::WithdrawRefused(WithdrawRefused {
                            command_id: input.command_id.clone(),
                            dispatch_attempt: input.dispatch_attempt,
                            reason: "too_late".into(),
                        })),
                    }),
                }],
            })
            .await
            .unwrap();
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

fn control_before_reservation(cancel: bool, stop: bool, mismatch: Option<&str>) {
    let root = tempfile::tempdir().unwrap();
    let mut store = WorkerStore::open(&root.path().join("store")).unwrap();
    let (mut input, mut control) = native_input(Uuid::now_v7(), cancel);
    input.dispatch_attempt = 2;
    match &mut control.kind {
        Some(Kind::CancelInput(request)) => request.target_dispatch_attempt = 2,
        Some(Kind::WithdrawInput(request)) => request.target_dispatch_attempt = 2,
        _ => unreachable!(),
    }
    if stop {
        control.kind = Some(Kind::StopExecution(StopExecution { force: false }));
    }
    let admission = admit(&mut store, &input);
    match mismatch {
        Some("generation") => control.execution_generation += 1,
        Some("execution") => control.execution_id = Uuid::now_v7().to_string(),
        Some("attempt") => match &mut control.kind {
            Some(Kind::CancelInput(request)) => request.target_dispatch_attempt -= 1,
            Some(Kind::WithdrawInput(request)) => request.target_dispatch_attempt -= 1,
            _ => unreachable!(),
        },
        None => {}
        _ => unreachable!(),
    }
    assert!(matches!(
        store.accept_command(&control).unwrap(),
        crate::store::Accept::Stored { .. }
    ));
    let _ = store.reserve_native_handoff(&input, admission).unwrap();
    assert_eq!(
        store.native_handoff_reserved(&input.command_id, input.dispatch_attempt),
        mismatch.is_some(),
        "pending control precedes native Input reservation"
    );
    assert_eq!(
        store.inbox_command(&control.command_id, 1).unwrap(),
        Some(control)
    );
}

#[test]
fn g2_438_pending_cancel_blocks_reservation() {
    control_before_reservation(true, false, None);
}

#[test]
fn g2_438_pending_withdraw_blocks_reservation() {
    control_before_reservation(false, false, None);
}

#[test]
fn g2_438_pending_stop_blocks_reservation() {
    control_before_reservation(false, true, None);
}

#[test]
fn g2_438_foreign_generation_does_not_block_reservation() {
    for mismatch in ["generation", "execution"] {
        control_before_reservation(true, false, Some(mismatch));
        control_before_reservation(false, false, Some(mismatch));
        control_before_reservation(false, true, Some(mismatch));
    }
    control_before_reservation(true, false, Some("attempt"));
    control_before_reservation(false, false, Some("attempt"));
}

#[tokio::test]
async fn g2_438_actor_processes_controls_that_precede_reservation() {
    for control_kind in ["cancel", "withdraw", "stop"] {
        let (root, thread, manager, _relay) = catalog_environment().await;
        let execution = Uuid::now_v7();
        let (input, mut control) = native_input(execution, control_kind == "cancel");
        let stop = control_kind == "stop";
        if stop {
            control.kind = Some(Kind::StopExecution(StopExecution { force: false }));
        }
        let admitted = input.clone();
        let admission = thread
            .client()
            .call(move |slot| Ok(admit(open(slot)?, &admitted)))
            .await
            .unwrap();
        let link = manager.native_hub_link(Uuid::now_v7(), Some(admission));
        let dispatch = link.dispatch.as_ref().unwrap();
        explicitly_reissue_native(&thread, dispatch, &input).await;
        let pending = control.clone();
        thread
            .client()
            .call(move |slot| {
                assert!(matches!(
                    open(slot)?.accept_command(&pending)?,
                    crate::store::Accept::Stored { .. }
                ));
                Ok(())
            })
            .await
            .unwrap();

        let (_tx, rx) = mpsc::unbounded_channel();
        let mut actor = Actor::new(manager.shared.clone(), execution, 1, rx);
        actor.native_binding = crate::go_execution::native_command_binding(&input).cloned();
        actor.cli_started = true;
        actor.start_cli_sent = true;
        let (local, mut peer) = tokio::net::UnixStream::pair().unwrap();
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

        let frame = canterlot_proto::worker::ipc::GoNativeDeliver {
            binding: actor.native_binding.clone(),
            deliver: Some(Deliver {
                command: Some(input.clone()),
                files: vec![],
            }),
        };
        assert!(
            !actor
                .send_native_frame(
                    dispatch,
                    &input,
                    native_key(&input).unwrap(),
                    down::Msg::GoNativeDeliver(frame),
                )
                .await
                .unwrap()
        );
        let Some(Msg::Command(queued)) = actor.pending.pop_front() else {
            panic!("actor must schedule the already stored control");
        };
        assert_eq!(queued, control);
        actor.on_command(queued).await.unwrap();
        if stop {
            assert!(
                matches!(read_catalog_down(&mut peer).await, down::Msg::Stop(request)
                if request.command_id == control.command_id)
            );
        }
        assert_eq!(
            peer.try_read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(actor);
        drop(link);
        manager.shutdown().await;
        thread.close().await.unwrap();

        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        assert!(!store.native_handoff_reserved(&input.command_id, input.dispatch_attempt));
        if !stop {
            assert_eq!(
                store
                    .input_control_outcome(
                        &input.command_id,
                        input.dispatch_attempt,
                        control_kind == "cancel"
                    )
                    .unwrap(),
                Some(true)
            );
        }
    }
}

#[test]
fn g2_438_torn_local_cancel_loss_settles_only_newer_control() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("store");
    let (input, control) = native_input(Uuid::now_v7(), true);
    let mut store = WorkerStore::open(&directory).unwrap();
    let admission = admit(&mut store, &input);
    assert!(matches!(
        store.reserve_native_handoff(&input, admission).unwrap(),
        Some(crate::store::NativeHandoffReservation::New)
    ));
    let mut newer = control.clone();
    newer.dispatch_attempt += 1;
    let stale = Command {
        command_id: Uuid::now_v7().to_string(),
        execution_generation: control.execution_generation + 1,
        ..control.clone()
    };
    for request in [&control, &newer, &stale] {
        store.accept_command(request).unwrap();
        assert_eq!(
            store
                .inbox_command(&request.command_id, request.dispatch_attempt)
                .unwrap()
                .as_ref(),
            Some(request)
        );
    }
    let seq = store
        .append_cj_fact(Body::CancelLost(InputCancelLost {
            command_id: input.command_id.clone(),
            dispatch_attempt: input.dispatch_attempt,
            reason: "too_late".into(),
        }))
        .unwrap();
    drop(store);

    let mut store = WorkerStore::open(&directory).unwrap();
    assert!(
        !store
            .delivery_is_closed(&input.command_id, input.dispatch_attempt)
            .unwrap()
    );
    store.on_cj_ack(seq).unwrap();
    drop(store);

    let store = WorkerStore::open(&directory).unwrap();
    assert!(
        store
            .command_state(&newer.command_id)
            .unwrap()
            .is_some_and(|state| { state.attempt == newer.dispatch_attempt && state.terminal })
    );
    assert!(
        store
            .inbox_command(&stale.command_id, stale.dispatch_attempt)
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .inbox_command(&input.command_id, input.dispatch_attempt)
            .unwrap()
            .is_some()
    );
}
