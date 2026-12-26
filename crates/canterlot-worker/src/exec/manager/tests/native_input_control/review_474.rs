use super::*;
use canterlot_proto::worker::{
    ipc::ReceivedInput,
    v1::{InputRejected, InputTransmissionStarted, JournalRecord, RecordBody},
};

pub(super) fn actor_with_peer(
    manager: &ExecutionManager,
    input: &Command,
    received: Vec<ReceivedInput>,
    acked: u64,
) -> (Actor, tokio::net::UnixStream) {
    actor_on_journal(manager, input, received, acked, Uuid::now_v7())
}

fn actor_on_journal(
    manager: &ExecutionManager,
    input: &Command,
    received: Vec<ReceivedInput>,
    acked: u64,
    journal: Uuid,
) -> (Actor, tokio::net::UnixStream) {
    let (_tx, rx) = mpsc::unbounded_channel();
    let mut actor = Actor::new(
        manager.shared.clone(),
        input.execution_id.parse().unwrap(),
        input.execution_generation,
        rx,
    );
    actor.native_binding = crate::go_execution::native_command_binding(input).cloned();
    let (local, peer) = tokio::net::UnixStream::pair().unwrap();
    let (read, write) = local.into_split();
    actor.relink(spawn::Linked {
        read,
        write,
        attached: Attached {
            sj_journal_id: journal.to_string(),
            ipc_capabilities: vec![IPC_CAP_GO_NATIVE_EXECUTION_V1.into()],
            received,
            acked_sj_seq: acked,
            last_sj_seq: acked,
            ..Default::default()
        },
    });
    (actor, peer)
}

pub(super) fn manager_for(root: &Path, thread: &StoreThread) -> ExecutionManager {
    let (relay, _rx) = mpsc::channel(1);
    ExecutionManager::new_with_runtime_dir(
        ExecutionConfig::default(),
        thread.client(),
        relay,
        Some(root.join("runtime")),
    )
}

async fn process_old_sj(rejection: bool, cancel: bool) {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("store");
    let (input, control) = native_input(Uuid::now_v7(), cancel);
    let mut store = WorkerStore::open(&directory).unwrap();
    let admission = admit(&mut store, &input);
    assert!(matches!(
        store.reserve_native_handoff(&input, admission).unwrap(),
        Some(crate::store::NativeHandoffReservation::New)
    ));
    if !rejection {
        assert!(matches!(
            store.accept_command(&control).unwrap(),
            crate::store::Accept::Stored { .. }
        ));
    }
    let thread = StoreThread::new(store);
    let manager = manager_for(root.path(), &thread);
    let (mut actor, mut peer) = actor_with_peer(&manager, &input, vec![], 0);
    if !rejection {
        actor.on_command(control.clone()).await.unwrap();
        let msg = read_catalog_down(&mut peer).await;
        assert!(match msg {
            down::Msg::Cancel(request) if cancel => request.target_command_id == input.command_id,
            down::Msg::Withdraw(request) if !cancel =>
                request.target_command_id == input.command_id,
            _ => false,
        });
    }
    let (id, attempt) = (input.command_id.clone(), input.dispatch_attempt);
    let records = if rejection {
        vec![Body::InputRejected(InputRejected {
            command_id: id,
            dispatch_attempt: attempt,
            reason: "attachment_unavailable".into(),
        })]
    } else {
        vec![
            Body::TransmissionStarted(InputTransmissionStarted {
                command_id: id.clone(),
                dispatch_attempt: attempt,
                machine_time_ms: 0,
            }),
            if cancel {
                Body::CancelLost(InputCancelLost {
                    command_id: id,
                    dispatch_attempt: attempt,
                    reason: "transmission_started".into(),
                })
            } else {
                Body::WithdrawRefused(WithdrawRefused {
                    command_id: id,
                    dispatch_attempt: attempt,
                    reason: "too_late".into(),
                })
            },
        ]
    };
    let cursor = records.len() as u64;
    actor
        .on_batch(SjBatch {
            journal_id: actor.journal_id.unwrap().to_string(),
            records: records
                .into_iter()
                .enumerate()
                .map(|(index, body)| JournalRecord {
                    seq: index as u64 + 1,
                    body: Some(RecordBody { body: Some(body) }),
                })
                .collect(),
        })
        .await
        .unwrap();
    actor.on_ack(cursor).await.unwrap();
    assert!(
        matches!(read_catalog_down(&mut peer).await, down::Msg::SjAck(ack)
        if ack.up_to_seq == cursor)
    );
    drop(actor);
    manager.shutdown().await;
    thread.close().await.unwrap();

    let mut store = WorkerStore::open(&directory).unwrap();
    let mut later = control.clone();
    if !rejection {
        assert!(
            store
                .command_state(&control.command_id)
                .unwrap()
                .unwrap()
                .terminal
        );
        later.dispatch_attempt += 1;
    }
    store.accept_command(&later).unwrap();
    assert_eq!(
        store
            .inbox_command(&later.command_id, later.dispatch_attempt)
            .unwrap(),
        Some(later.clone())
    );
    let thread = StoreThread::new(store);
    let manager = manager_for(root.path(), &thread);
    let (mut actor, peer) = actor_with_peer(&manager, &input, vec![], cursor);
    actor.on_command(later.clone()).await.unwrap();
    drop(actor);
    manager.shutdown().await;
    thread.close().await.unwrap();

    let store = WorkerStore::open(&directory).unwrap();
    assert!(
        store
            .command_state(&later.command_id)
            .unwrap()
            .unwrap()
            .terminal,
        "later control must settle from acknowledged SJ evidence"
    );
    assert_ne!(
        store
            .input_control_outcome(&input.command_id, attempt, cancel)
            .unwrap(),
        Some(true)
    );
    assert_eq!(
        store
            .command_state(&input.command_id)
            .unwrap()
            .unwrap()
            .terminal,
        rejection,
        "an SJ control refusal alone must leave the target pending"
    );
    assert_eq!(
        peer.try_read(&mut [0]).unwrap(),
        0,
        "no repeat control or Input frame"
    );
}

#[tokio::test]
async fn g2_474_acknowledged_cancel_loss_reused_after_reopen() {
    process_old_sj(false, true).await;
}

#[tokio::test]
async fn g2_474_acknowledged_withdraw_refusal_reused_after_reopen() {
    process_old_sj(false, false).await;
}

#[tokio::test]
async fn g2_474_cancel_after_acknowledged_pretransmission_rejection() {
    process_old_sj(true, true).await;
}

#[tokio::test]
async fn g2_474_exact_attached_evidence_overrides_default_handoff_bit() {
    let root = tempfile::tempdir().unwrap();
    let (input, control) = native_input(Uuid::now_v7(), true);
    let directory = root.path().join("store");
    let mut store = WorkerStore::open(&directory).unwrap();
    admit(&mut store, &input);
    assert!(matches!(
        store.accept_command(&control).unwrap(),
        crate::store::Accept::Stored { .. }
    ));
    let thread = StoreThread::new(store);
    let manager = manager_for(root.path(), &thread);
    let (mut actor, mut peer) = actor_with_peer(
        &manager,
        &input,
        vec![ReceivedInput {
            command_id: input.command_id.clone(),
            dispatch_attempt: input.dispatch_attempt,
            state: "queued".into(),
        }],
        0,
    );
    actor.on_command(control).await.unwrap();
    let checked = input.clone();
    let pending = thread
        .client()
        .call(move |slot| {
            Ok(open(slot)?
                .inbox_command(&checked.command_id, checked.dispatch_attempt)?
                .is_some())
        })
        .await
        .unwrap();
    assert!(
        pending,
        "exact Attached evidence must block a false local win"
    );
    assert!(
        matches!(read_catalog_down(&mut peer).await, down::Msg::Cancel(request)
        if request.target_command_id == input.command_id
            && request.target_dispatch_attempt == input.dispatch_attempt)
    );
    drop(actor);
    manager.shutdown().await;
    thread.close().await.unwrap();
    let store = WorkerStore::open(&directory).unwrap();
    assert!(store.native_handoff_reserved(&input.command_id, input.dispatch_attempt));
}

#[tokio::test]
async fn g2_474_superseded_control_preserves_attachment_fetch() {
    let root = tempfile::tempdir().unwrap();
    let (input, control) = native_input(Uuid::now_v7(), true);
    let (other, _) = native_input(input.execution_id.parse().unwrap(), true);
    let mut store = WorkerStore::open(&root.path().join("store")).unwrap();
    admit(&mut store, &input);
    let mut newer = control.clone();
    newer.dispatch_attempt += 1;
    newer.kind = Some(Kind::CancelInput(CancelInput {
        target_command_id: other.command_id,
        target_dispatch_attempt: other.dispatch_attempt,
    }));
    for request in [&control, &newer] {
        store.accept_command(request).unwrap();
        assert_eq!(
            store
                .inbox_command(&request.command_id, request.dispatch_attempt)
                .unwrap()
                .as_ref(),
            Some(request)
        );
    }
    let thread = StoreThread::new(store);
    let manager = manager_for(root.path(), &thread);
    let (mut actor, _peer) = actor_with_peer(&manager, &input, vec![], 0);
    actor.attachments = Some(Arc::new(AttachmentStore::new(root.path(), 1).unwrap()));
    let Some(content_block::Block::Attachment(reference)) = review_326_attachment().block else {
        unreachable!()
    };
    let temporary = root
        .path()
        .join("attachments/.tmp")
        .join(format!("{}.part", reference.attachment_id));
    fs::write(&temporary, b"synthetic partial attachment").unwrap();
    let token = CancellationToken::new();
    let task_token = token.clone();
    let key = native_key(&input).unwrap();
    actor.fetching.insert(
        key,
        FetchTask {
            command: input,
            references: vec![reference],
            cancel: token.clone(),
            shutdown: CancellationToken::new(),
            task: tokio::spawn(async move { task_token.cancelled().await }),
        },
    );
    actor.on_command(control).await.unwrap();
    let preserved =
        actor.fetching.contains_key(&key) && !token.is_cancelled() && temporary.is_file();
    actor.cancel_fetch(key).await;
    drop(actor);
    manager.shutdown().await;
    thread.close().await.unwrap();
    assert!(
        preserved,
        "a superseded control must preserve the live fetch and partial file"
    );
}

#[test]
fn g2_474_pending_control_fences_replay_of_reserved_input() {
    let root = tempfile::tempdir().unwrap();
    let (input, control) = native_input(Uuid::now_v7(), true);
    let mut store = WorkerStore::open(&root.path().join("store")).unwrap();
    let admission = admit(&mut store, &input);
    assert!(matches!(
        store.reserve_native_handoff(&input, admission).unwrap(),
        Some(crate::store::NativeHandoffReservation::New)
    ));
    store.accept_command(&control).unwrap();
    assert!(matches!(
        store.reserve_native_handoff(&input, admission).unwrap(),
        Some(crate::store::NativeHandoffReservation::PendingInputControls(controls))
            if controls == vec![control]
    ));
    assert!(store.native_handoff_reserved(&input.command_id, input.dispatch_attempt));
}

#[tokio::test]
async fn g2_474_attached_from_other_attempt_does_not_block_local_cancel() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("store");
    let (input, control) = native_input(Uuid::now_v7(), true);
    let mut store = WorkerStore::open(&directory).unwrap();
    admit(&mut store, &input);
    store.accept_command(&control).unwrap();
    let thread = StoreThread::new(store);
    let manager = manager_for(root.path(), &thread);
    let (mut actor, peer) = actor_with_peer(
        &manager,
        &input,
        vec![ReceivedInput {
            command_id: input.command_id.clone(),
            dispatch_attempt: input.dispatch_attempt + 1,
            state: "queued".into(),
        }],
        0,
    );
    actor.on_command(control).await.unwrap();
    drop(actor);
    manager.shutdown().await;
    thread.close().await.unwrap();
    let store = WorkerStore::open(&directory).unwrap();
    assert_eq!(
        store
            .input_control_outcome(&input.command_id, input.dispatch_attempt, true)
            .unwrap(),
        Some(true)
    );
    assert!(!store.native_handoff_reserved(&input.command_id, input.dispatch_attempt));
    assert_eq!(peer.try_read(&mut [0]).unwrap(), 0);
}

#[tokio::test]
async fn g2_519_cancel_reattach_waits_for_typed_sj() {
    attached_prevention_waits_for_sj(true).await;
}

#[tokio::test]
async fn g2_519_withdraw_reattach_waits_for_typed_sj() {
    attached_prevention_waits_for_sj(false).await;
}

async fn attached_prevention_waits_for_sj(cancel: bool) {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("store");
    let execution = Uuid::now_v7();
    let (input, control) = native_input(execution, cancel);
    let mut store = WorkerStore::open(&directory).unwrap();
    let admission = admit(&mut store, &input);
    assert!(matches!(
        store.reserve_native_handoff(&input, admission).unwrap(),
        Some(crate::store::NativeHandoffReservation::New)
    ));
    assert!(matches!(
        store.accept_command(&control).unwrap(),
        crate::store::Accept::Stored { .. }
    ));
    let thread = StoreThread::new(store);
    let manager = manager_for(root.path(), &thread);
    let (mut actor, mut peer) = actor_with_peer(&manager, &input, vec![], 0);
    let journal = actor.journal_id.unwrap();
    actor.on_command(control.clone()).await.unwrap();
    assert_control_frame(read_catalog_down(&mut peer).await, &input, cancel);
    drop(peer);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), recv_up(&mut actor.link))
            .await
            .unwrap(),
        Some(Up::Eof)
    ));
    actor.link_lost();

    // Подключение проходит штатный Attach с проверкой PID и нового сокета.
    let socket = root.path().join("control.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let attach_marker = b"synthetic attach marker";
    fs::write(root.path().join("secret"), attach_marker).unwrap();
    let pid = std::process::id();
    actor.supervisor = Some((pid, crate::containment::start_ticks(pid).unwrap()));
    actor.exec_dir = Some(root.path().to_path_buf());
    actor.ipc_socket = Some(socket);
    let (reattached, mut peer) = tokio::join!(actor.check_link(), async {
        let (mut peer, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let down::Msg::Attach(request) = read_catalog_down(&mut peer).await else {
            panic!("expected authenticated Attach");
        };
        assert_eq!(request.secret.as_slice(), attach_marker);
        assert_eq!(request.execution_id, input.execution_id);
        assert_eq!(request.generation, input.execution_generation);
        write_catalog_up(
            &mut peer,
            up::Msg::Attached(Attached {
                sj_journal_id: journal.to_string(),
                ipc_capabilities: vec![IPC_CAP_GO_NATIVE_EXECUTION_V1.into()],
                received: vec![ReceivedInput {
                    command_id: input.command_id.clone(),
                    dispatch_attempt: input.dispatch_attempt,
                    state: if cancel { "cancelled" } else { "withdrawn" }.into(),
                }],
                ..Default::default()
            }),
        )
        .await;
        peer
    });
    reattached.unwrap();
    assert!(actor.link.is_some());
    assert_eq!(actor.journal_id, Some(journal));
    let mut replayed = false;
    while let Some(message) = actor.pending.pop_front() {
        replayed |= matches!(&message, Msg::Command(command) if *command == control);
        actor.on_msg(message).await.unwrap();
    }
    assert!(replayed, "reattach must replay the durably pending control");
    let sent = actor.waiting.contains(&control);
    if sent {
        assert_control_frame(read_catalog_down(&mut peer).await, &input, cancel);
    }
    drop(peer);
    drop(actor);
    manager.shutdown().await;
    thread.close().await.unwrap();

    let store = WorkerStore::open(&directory).unwrap();
    let pending = !store
        .command_state(&control.command_id)
        .unwrap()
        .unwrap()
        .terminal;
    assert!(store.native_handoff_reserved(&input.command_id, input.dispatch_attempt));
    assert_eq!(
        store
            .native_input_receipt(&input.command_id)
            .unwrap()
            .control_outcome(cancel),
        None
    );

    let thread = StoreThread::new(store);
    let manager = manager_for(root.path(), &thread);
    let (mut actor, mut peer) = actor_on_journal(&manager, &input, vec![], 0, journal);
    assert_eq!(actor.journal_id, Some(journal));
    let body = if cancel {
        Body::CancelWon(InputCancelWon {
            command_id: input.command_id.clone(),
            dispatch_attempt: input.dispatch_attempt,
        })
    } else {
        Body::InputWithdrawn(InputWithdrawn {
            command_id: input.command_id.clone(),
            dispatch_attempt: input.dispatch_attempt,
        })
    };
    let batch = SjBatch {
        journal_id: journal.to_string(),
        records: vec![JournalRecord {
            seq: 1,
            body: Some(RecordBody { body: Some(body) }),
        }],
    };
    let mut observed_seq = None;
    for _ in 0..2 {
        write_catalog_up(&mut peer, up::Msg::SjBatch(batch.clone())).await;
        let Some(Up::Msg(message)) = recv_up(&mut actor.link).await else {
            panic!("expected typed SJ batch");
        };
        actor.on_up(message).await.unwrap();
        let seq = thread
            .client()
            .call(|slot| Ok(open(slot)?.cj_last_seq()))
            .await
            .unwrap();
        assert_eq!(*observed_seq.get_or_insert(seq), seq);
    }
    drop(actor);
    manager.shutdown().await;
    thread.close().await.unwrap();
    let store = WorkerStore::open(&directory).unwrap();
    assert!(
        store
            .command_state(&control.command_id)
            .unwrap()
            .unwrap()
            .terminal
    );
    assert!(
        store
            .command_state(&input.command_id)
            .unwrap()
            .unwrap()
            .terminal
    );
    assert_eq!(
        store
            .native_input_receipt(&input.command_id)
            .unwrap()
            .control_outcome(cancel),
        Some(true)
    );
    assert!(
        pending && sent,
        "exact Attached prevention must leave control pending for typed SJ"
    );
}

fn assert_control_frame(frame: down::Msg, input: &Command, cancel: bool) {
    match frame {
        down::Msg::Cancel(request) if cancel => {
            assert_eq!(request.target_command_id, input.command_id);
            assert_eq!(request.target_dispatch_attempt, input.dispatch_attempt);
        }
        down::Msg::Withdraw(request) if !cancel => {
            assert_eq!(request.target_command_id, input.command_id);
            assert_eq!(request.target_dispatch_attempt, input.dispatch_attempt);
        }
        other => panic!("unexpected control frame: {other:?}"),
    }
}
