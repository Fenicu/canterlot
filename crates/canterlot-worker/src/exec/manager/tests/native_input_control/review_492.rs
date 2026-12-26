use super::{review_474::*, *};
use canterlot_proto::worker::v1::{
    InputTransmissionStarted, JournalClosed, JournalRecord, RecordBody,
};

fn control_for(input: &Command, cancel: bool) -> Command {
    let (_, mut control) = native_input(input.execution_id.parse().unwrap(), cancel);
    match control.kind.as_mut().unwrap() {
        Kind::CancelInput(request) => {
            request.target_command_id = input.command_id.clone();
            request.target_dispatch_attempt = input.dispatch_attempt;
        }
        Kind::WithdrawInput(request) => {
            request.target_command_id = input.command_id.clone();
            request.target_dispatch_attempt = input.dispatch_attempt;
        }
        _ => unreachable!(),
    }
    control
}

fn assert_no_control_outcome(store: &WorkerStore, input: &Command) {
    for cancel in [true, false] {
        assert_eq!(
            store
                .input_control_outcome(&input.command_id, input.dispatch_attempt, cancel)
                .unwrap(),
            None,
            "ambiguous IPC refusal must not synthesize a control fact"
        );
        assert_eq!(
            store
                .native_input_receipt(&input.command_id)
                .unwrap()
                .control_outcome(cancel),
            None,
            "ambiguous IPC refusal must not cache a control outcome"
        );
    }
    assert!(
        store
            .inbox_command(&input.command_id, input.dispatch_attempt)
            .unwrap()
            .is_some()
    );
}

async fn ambiguous_ack(controls: &[bool], stale: bool) {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("store");
    let (input, _) = native_input(Uuid::now_v7(), true);
    let mut store = WorkerStore::open(&directory).unwrap();
    let admission = admit(&mut store, &input);
    assert!(matches!(
        store.reserve_native_handoff(&input, admission).unwrap(),
        Some(crate::store::NativeHandoffReservation::New)
    ));
    let controls = controls
        .iter()
        .map(|&cancel| (cancel, control_for(&input, cancel)))
        .collect::<Vec<_>>();
    for (_, control) in &controls {
        store.accept_command(control).unwrap();
    }
    let thread = StoreThread::new(store);
    let manager = manager_for(root.path(), &thread);
    let (mut actor, mut peer) = actor_with_peer(&manager, &input, vec![], 0);
    actor
        .on_batch(SjBatch {
            journal_id: actor.journal_id.unwrap().to_string(),
            records: vec![JournalRecord {
                seq: 1,
                body: Some(RecordBody {
                    body: Some(Body::TransmissionStarted(InputTransmissionStarted {
                        command_id: input.command_id.clone(),
                        dispatch_attempt: input.dispatch_attempt,
                        machine_time_ms: 0,
                    })),
                }),
            }],
        })
        .await
        .unwrap();
    for (cancel, control) in &controls {
        actor.on_command(control.clone()).await.unwrap();
        let msg = read_catalog_down(&mut peer).await;
        assert!(match msg {
            down::Msg::Cancel(request) if *cancel => request.target_command_id == input.command_id,
            down::Msg::Withdraw(request) if !cancel =>
                request.target_command_id == input.command_id,
            _ => false,
        });
    }
    let ack = DeliverAck {
        command_id: input.command_id.clone(),
        dispatch_attempt: input.dispatch_attempt + u32::from(stale),
        result: "not_applicable".into(),
    };
    actor.on_deliver_ack(ack).await.unwrap();
    drop(actor);
    manager.shutdown().await;
    thread.close().await.unwrap();

    let store = WorkerStore::open(&directory).unwrap();
    assert_no_control_outcome(&store, &input);
    assert!(
        store
            .cj_records_from(1, usize::MAX)
            .unwrap()
            .into_iter()
            .all(|record| {
                !matches!(
                    record.body.and_then(|body| body.body),
                    Some(Body::CancelLost(_) | Body::WithdrawRefused(_))
                )
            })
    );
    for (_, control) in &controls {
        assert!(
            store
                .inbox_command(&control.command_id, control.dispatch_attempt)
                .unwrap()
                .is_some()
        );
    }

    let thread = StoreThread::new(store);
    let manager = manager_for(root.path(), &thread);
    let (mut actor, mut peer) = actor_with_peer(&manager, &input, vec![], 1);
    actor
        .on_batch(SjBatch {
            journal_id: actor.journal_id.unwrap().to_string(),
            records: vec![JournalRecord {
                seq: 2,
                body: Some(RecordBody {
                    body: Some(Body::JournalClosed(JournalClosed {
                        execution_id: input.execution_id.clone(),
                        generation: input.execution_generation,
                        reason: "stopped".into(),
                    })),
                }),
            }],
        })
        .await
        .unwrap();
    actor.on_ack(2).await.unwrap();
    assert!(
        matches!(read_catalog_down(&mut peer).await, down::Msg::SjAck(ack)
        if ack.up_to_seq == 2)
    );
    assert!(actor.released);
    actor.retire_commands().await;
    drop(actor);
    manager.shutdown().await;
    thread.close().await.unwrap();

    let store = WorkerStore::open(&directory).unwrap();
    assert!(
        store
            .command_state(&input.command_id)
            .unwrap()
            .unwrap()
            .terminal
    );
    for (_, control) in &controls {
        assert!(
            store
                .command_state(&control.command_id)
                .unwrap()
                .unwrap()
                .terminal
        );
    }
    if controls.iter().all(|(cancel, _)| !cancel) {
        assert_eq!(
            store
                .input_control_outcome(&input.command_id, input.dispatch_attempt, true)
                .unwrap(),
            None
        );
    }
}

#[tokio::test]
async fn g2_492_withdraw_only_ambiguous_refusal() {
    ambiguous_ack(&[false], false).await;
}

#[tokio::test]
async fn g2_492_cancel_only_ambiguous_refusal() {
    ambiguous_ack(&[true], false).await;
}

#[tokio::test]
async fn g2_492_both_controls_ambiguous_refusal() {
    ambiguous_ack(&[false, true], false).await;
}

#[tokio::test]
async fn g2_492_stale_refusal_ignores_target() {
    ambiguous_ack(&[false], true).await;
}

#[tokio::test]
async fn g2_492_typed_prevention_survives_reopen() {
    for (cancel, result) in [(true, "cancel_won"), (false, "input_withdrawn")] {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("store");
        let (input, control) = native_input(Uuid::now_v7(), cancel);
        let mut store = WorkerStore::open(&directory).unwrap();
        let admission = admit(&mut store, &input);
        assert!(matches!(
            store.reserve_native_handoff(&input, admission).unwrap(),
            Some(crate::store::NativeHandoffReservation::New)
        ));
        store.accept_command(&control).unwrap();
        let thread = StoreThread::new(store);
        let manager = manager_for(root.path(), &thread);
        let (mut actor, _peer) = actor_with_peer(&manager, &input, vec![], 0);
        actor
            .on_deliver_ack(DeliverAck {
                command_id: input.command_id.clone(),
                dispatch_attempt: input.dispatch_attempt,
                result: result.into(),
            })
            .await
            .unwrap();
        drop(actor);
        manager.shutdown().await;
        thread.close().await.unwrap();

        let store = WorkerStore::open(&directory).unwrap();
        assert_eq!(
            store
                .native_input_receipt(&input.command_id)
                .unwrap()
                .control_outcome(cancel),
            Some(true)
        );
        assert_eq!(
            store
                .input_control_outcome(&input.command_id, input.dispatch_attempt, cancel)
                .unwrap(),
            Some(true)
        );
        assert!(
            store
                .command_state(&input.command_id)
                .unwrap()
                .unwrap()
                .terminal
        );
        assert!(
            store
                .command_state(&control.command_id)
                .unwrap()
                .unwrap()
                .terminal
        );
    }
}
