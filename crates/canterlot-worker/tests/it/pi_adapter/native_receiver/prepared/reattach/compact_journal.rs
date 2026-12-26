use super::*;
use canterlot_journal::Journal;
use canterlot_proto::{
    go_native_execution::valid_ipc_compact,
    worker::v1::{CompactionState, RecordBody},
};
use prost::Message as _;
use tokio::net::UnixListener;

const ATTEMPT: u32 = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Peer {
    BrokenReader,
    LostReply,
    CorrelatedReply,
}

fn compact(binding: &GoNativeExecutionBinding, execution: Uuid, id: &str) -> down::Msg {
    let frame = ipc::GoNativeCompact {
        binding: Some(binding.clone()),
        compact: Some(ipc::CompactRequest {
            command_id: id.into(),
            dispatch_attempt: ATTEMPT,
        }),
        command: Some(Command {
            command_id: id.into(),
            dispatch_attempt: ATTEMPT,
            execution_id: execution.to_string(),
            execution_generation: 1,
            kind: Some(Kind::GoNativeCompact(v1::GoNativeCompact {
                binding: Some(binding.clone()),
                compact: Some(v1::CompactSession {}),
            })),
        }),
    };
    assert!(valid_ipc_compact(&frame));
    down::Msg::GoNativeCompact(frame)
}

fn durable(dir: &Path) -> Vec<(u64, Body)> {
    let journal = Journal::open_read_only(&dir.join("sj")).unwrap();
    assert!(!journal.incomplete());
    journal
        .read_from(journal.first_seq(), usize::MAX)
        .unwrap()
        .into_iter()
        .map(|record| {
            let body = RecordBody::decode(record.payload.as_slice()).unwrap();
            (record.seq, body.body.unwrap())
        })
        .collect()
}

fn statuses(bodies: &[(u64, Body)], id: &str) -> Vec<(u64, i32)> {
    bodies
        .iter()
        .filter_map(|(seq, body)| {
            let Body::CompactionStatus(status) = body else {
                return None;
            };
            assert_eq!(status.command_id, id);
            assert_eq!(status.dispatch_attempt, ATTEMPT);
            Some((*seq, status.state))
        })
        .collect()
}

fn peer_frames(bench: &Bench) -> Vec<Value> {
    bench
        .requests()
        .into_iter()
        .filter(|frame| frame["type"] == "compact")
        .collect()
}

async fn shipped(
    link: &mut Link,
    journal: &str,
    checkpoint: &str,
    predicate: impl Fn(&Body) -> bool,
) -> ipc::SjBatch {
    loop {
        let msg = timeout(WAIT, read_message::<SupervisorToControl, _>(&mut link.0))
            .await
            .unwrap_or_else(|_| panic!("missing SJ checkpoint: {checkpoint}"))
            .unwrap()
            .msg
            .unwrap();
        match msg {
            up::Msg::CliStarted(_) => {}
            up::Msg::SjBatch(batch) => {
                assert_eq!(batch.journal_id, journal);
                // Не подтверждаем последнюю запись: иначе SJ удалит сегмент
                // до повторного открытия. Предыдущий пакет освобождает окно IPC.
                link.send(down::Msg::SjAck(ipc::SjAck {
                    up_to_seq: batch.records.last().unwrap().seq - 1,
                }))
                .await;
                if batch.records.iter().any(|entry| {
                    entry
                        .body
                        .as_ref()
                        .and_then(|record| record.body.as_ref())
                        .is_some_and(&predicate)
                }) {
                    return batch;
                }
            }
            other => panic!("unexpected IPC while waiting for SJ: {other:?}"),
        }
    }
}

async fn marker(dir: &Path, name: &str) {
    let watch = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
    inotify::add_watch(&watch, dir, WatchFlags::CREATE).unwrap();
    #[expect(deprecated)]
    let watch = AsyncFd::new(watch).unwrap();
    timeout(WAIT, socket_published(watch, &dir.join(name)))
        .await
        .unwrap_or_else(|_| panic!("missing peer marker {name}"));
}

async fn run(peer: Peer) {
    let control = TempDir::new().unwrap();
    let dir = control.path();
    let path = dir.to_str().unwrap();
    let mut flags = if peer == Peer::BrokenReader {
        vec!["--break-stdin-on-demand", path]
    } else {
        vec!["--compact-gate", path]
    };
    if peer == Peer::LostReply {
        flags.push("--compact-exit-after-start");
    }
    let script = compact_script(vec![
        compact_started(),
        compact_ok_end(120),
        compact_success_response(120),
    ]);
    let (bench, local, log) = prepare_fixture(Bench::scripted(&script, &flags), "pi");
    let write_path = dir.join("before-write.sock");
    let listener = UnixListener::bind(&write_path).unwrap();
    let mut supervisor = spawn_supervisor(&bench, &local, Mode::Native, Some(&write_path)).await;
    let execution = supervisor.execution;
    let (mut link, first) = attach(&supervisor.socket, execution).await;
    let journal = &first.sj_journal_id;
    link.send(down::Msg::ShipFrom(ipc::ShipFrom { committed_seq: 0 }))
        .await;
    link.send(start_message(
        Mode::Native,
        &bench,
        &local,
        execution,
        supervisor.conversation,
        true,
    ))
    .await;
    shipped(
        &mut link,
        journal,
        "start ready",
        |body| matches!(body, Body::PhaseChanged(fact) if fact.phase == "awaiting_input"),
    )
    .await;

    let id = Uuid::now_v7().to_string();
    let request = compact(&local.pins[TARGET], execution, &id);
    let frame = json!({"id": format!("m_{id}_1"), "type": "compact"});
    link.send(request.clone()).await;
    let (mut gate, _) = timeout(WAIT, listener.accept())
        .await
        .expect("the adapter did not reach the first Compact write")
        .unwrap();
    let mut queued = vec![0; frame.to_string().len() + 1];
    timeout(WAIT, gate.read_exact(&mut queued))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(queued, format!("{frame}\n").as_bytes());
    assert!(peer_frames(&bench).is_empty());
    let before = statuses(&durable(&supervisor.dir), &id);
    assert_eq!(before.len(), 1);
    let sent = before[0].0;
    assert_eq!(before[0].1, i32::from(CompactionState::SentToAgent));

    if peer == Peer::BrokenReader {
        UnixStream::connect(dir.join("break-demand.sock"))
            .await
            .unwrap();
        marker(dir, "stdin-broken").await;
    }
    gate.write_all(b"+").await.unwrap();
    let mut write_result = String::new();
    timeout(WAIT, gate.read_to_string(&mut write_result))
        .await
        .expect("first Compact write result")
        .unwrap();
    let expected_write = if peer == Peer::BrokenReader {
        "BrokenPipe".to_owned()
    } else {
        queued.len().to_string()
    };
    assert_eq!(write_result.trim_end(), expected_write);
    drop(listener);

    if peer != Peer::BrokenReader {
        marker(dir, "compact-hold").await;
        assert_eq!(peer_frames(&bench).as_slice(), std::slice::from_ref(&frame));
        let manual_start = |body: &Body| matches!(body, Body::CompactionEvent(event) if event.started && event.manual);
        shipped(&mut link, journal, "live manual start", manual_start).await;
        link.detach_without_reading_replies().await;

        let (mut reattached, current) = attach(&supervisor.socket, execution).await;
        assert_eq!(current.sj_journal_id, *journal);
        assert_eq!(
            (current.pid, current.start_ticks),
            (first.pid, first.start_ticks)
        );
        reattached
            .send(down::Msg::ShipFrom(ipc::ShipFrom { committed_seq: 0 }))
            .await;
        shipped(
            &mut reattached,
            journal,
            "replayed manual start",
            manual_start,
        )
        .await;
        reattached.send(request).await;
        let fence = Uuid::now_v7().to_string();
        reattached
            .send(down::Msg::Cancel(v1::CancelInput {
                target_command_id: fence.clone(),
                target_dispatch_attempt: ATTEMPT,
            }))
            .await;
        shipped(
            &mut reattached,
            journal,
            "duplicate fence",
            |body| matches!(body, Body::CancelWon(fact) if fact.command_id == fence),
        )
        .await;
        assert_eq!(statuses(&durable(&supervisor.dir), &id), before);
        assert_eq!(peer_frames(&bench).as_slice(), std::slice::from_ref(&frame));
        UnixStream::connect(dir.join("compact-release.sock"))
            .await
            .unwrap();
        link = reattached;
    }

    let terminal = if peer == Peer::CorrelatedReply {
        shipped(&mut link, journal, "matching Compact success", |body| {
            matches!(body, Body::CompactionStatus(status)
                if status.command_id == id && status.state == i32::from(CompactionState::Completed))
        })
        .await;
        link.send(down::Msg::Stop(ipc::StopRequest {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            force: true,
            ..Default::default()
        }))
        .await;
        CompactionState::Completed
    } else {
        CompactionState::Superseded
    };
    let closed = shipped(&mut link, journal, "closed journal", |body| {
        matches!(body, Body::JournalClosed(_))
    })
    .await;
    let closed_seq = closed.records.last().unwrap().seq;
    let rows = durable(&supervisor.dir);
    let outcomes = statuses(&rows, &id);
    assert_eq!(outcomes.len(), 2, "{rows:?}");
    assert_eq!(outcomes[0], before[0]);
    assert_eq!(outcomes[1].1, i32::from(terminal));
    assert!(sent < outcomes[1].0 && outcomes[1].0 < closed_seq);
    assert!(matches!(rows.last(), Some((seq, Body::JournalClosed(fact)))
        if *seq == closed_seq && fact.execution_id == execution.to_string() && fact.generation == 1));

    let episode: Vec<_> = rows
        .iter()
        .filter_map(|(seq, body)| {
            let Body::CompactionEvent(event) = body else {
                return None;
            };
            assert_eq!(event.execution_id, execution.to_string());
            assert_eq!(event.generation, 1);
            assert!(event.manual);
            Some((*seq, event))
        })
        .collect();
    let write_failures: Vec<_> = rows
        .iter()
        .filter_map(|(seq, body)| match body {
            Body::AdapterDiagnostic(fact) if fact.event_type == "pi_rpc_write_failed" => {
                assert_eq!(fact.kind, "unknown_required_event");
                assert_eq!(fact.execution_id, execution.to_string());
                Some(*seq)
            }
            _ => None,
        })
        .collect();
    if peer == Peer::BrokenReader {
        let [diagnostic] = write_failures.as_slice() else {
            panic!("expected one write failure: {rows:?}")
        };
        assert!(sent < *diagnostic && *diagnostic < outcomes[1].0);
    } else {
        assert!(write_failures.is_empty());
    }
    match peer {
        Peer::BrokenReader => {
            assert!(episode.is_empty());
            assert!(peer_frames(&bench).is_empty());
        }
        Peer::LostReply => {
            let [(seq, start)] = episode.as_slice() else {
                panic!("{episode:?}")
            };
            assert!(start.started && !start.ok && sent < *seq && *seq < outcomes[1].0);
            assert_eq!(peer_frames(&bench), [frame]);
        }
        Peer::CorrelatedReply => {
            let [(start_seq, start), (finish_seq, finish)] = episode.as_slice() else {
                panic!("{episode:?}")
            };
            assert!(start.started && !finish.started && finish.ok);
            assert_eq!(start.id, finish.id);
            assert!(sent < *start_seq && start_seq < finish_seq && *finish_seq < outcomes[1].0);
            assert_eq!(peer_frames(&bench), [frame]);
        }
    }
    let launches: Vec<_> = observations(&log)
        .into_iter()
        .filter(|row| row["op"] == "exec")
        .collect();
    assert_eq!(launches.len(), 1);
    assert_receiver(&launches[0]);
    local.assert_no_key_opens();

    link.send(down::Msg::SjAck(ipc::SjAck {
        up_to_seq: closed_seq,
    }))
    .await;
    assert!(matches!(link.recv().await, up::Msg::Exited(_)));
    assert!(
        timeout(WAIT, supervisor.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let reopened = Journal::open_read_only(&supervisor.dir.join("sj")).unwrap();
    assert!(!reopened.incomplete());
    assert_eq!(reopened.last_seq(), closed_seq);
    assert_eq!(reopened.acked_seq(), closed_seq);
}

#[tokio::test]
async fn native_compact_journals_before_real_broken_pipe_write() {
    run(Peer::BrokenReader).await;
}

#[tokio::test]
async fn native_compact_reconnect_after_parsed_frame_loses_reply() {
    run(Peer::LostReply).await;
}

#[tokio::test]
async fn native_compact_reconnect_after_parsed_frame_correlates_reply() {
    run(Peer::CorrelatedReply).await;
}
