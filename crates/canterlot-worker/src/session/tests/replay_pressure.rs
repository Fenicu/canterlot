use super::*;
use canterlot_proto::worker::v1::{
    CommandRejected, HeartbeatAck, JournalRangeAck, RecordBody, control_down::Msg as Down,
    control_up::Msg as Up,
};
use support::{Behavior, Observed, ProtocolHub};

async fn send(hub: &ProtocolHub, frame: Down) {
    hub.send(ControlDown { msg: Some(frame) }).await;
}

#[tokio::test]
async fn cumulative_ack_during_blocked_store_keeps_both_streams_moving() {
    use canterlot_journal::{Journal, JournalOptions};

    let (mut hub, store) = ProtocolHub::start(Behavior {
        range_ack: false,
        heartbeat_ack: false,
        ..Default::default()
    })
    .await;
    hub.config.timers.heartbeat_ack = Duration::from_secs(10);
    hub.config.timers.range_ack = Duration::from_secs(15);
    let path = hub.config.data_dir.clone();
    drop(store);
    let (mut cj, _) = Journal::open(&path.join("cj"), JournalOptions::default()).unwrap();
    let journal_id = cj.id().0.to_string();
    let body = RecordBody {
        body: Some(record_body::Body::CommandRejected(CommandRejected {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            reason: "busy".into(),
        })),
    }
    .encode_to_vec();
    cj.append_batch(&vec![body.as_slice(); 2049]).unwrap();
    drop(cj);
    let worker = Worker::new(hub.config.clone(), WorkerStore::open(&path).unwrap());
    let client = worker.store.client();
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    let mut heartbeat = None;
    let mut end = 0;
    timeout(STATE_WAIT, async {
        while end < 2048 || heartbeat.is_none() {
            if let Observed::Control(frame) = hub.event().await {
                match frame.msg {
                    Some(Up::Heartbeat(h)) => heartbeat = Some(h.seq),
                    Some(Up::CjRecords(batch)) => end = batch.records.last().unwrap().seq,
                    _ => {}
                }
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(end, 2048);
    // Последнее событие добавлено уже после Hello, за полным окном отправки.
    let grown = client
        .call(|slot| {
            Ok(
                store_mut(slot)?.append_cj_fact(record_body::Body::CommandRejected(
                    CommandRejected {
                        command_id: Uuid::now_v7().to_string(),
                        dispatch_attempt: 1,
                        reason: "busy".into(),
                    },
                ))?,
            )
        })
        .await
        .unwrap();
    assert_eq!(grown, 2050);
    let (entered, blocked) = tokio::sync::oneshot::channel();
    let (release, held) = std::sync::mpsc::channel();
    let blocker = tokio::spawn(client.call(move |_| {
        entered.send(()).unwrap();
        let _ = held.recv();
        Ok(())
    }));
    blocked.await.unwrap();
    for up_to_seq in [2049, 2050, 2049] {
        send(
            &hub,
            Down::CjAck(JournalRangeAck {
                journal_id: journal_id.clone(),
                up_to_seq,
            }),
        )
        .await;
    }
    let (command, id, _) = cancel_command();
    send(&hub, Down::Command(command)).await;
    let seq = heartbeat.unwrap();
    send(&hub, Down::HeartbeatAck(HeartbeatAck { seq })).await;
    // Следующий пульс доказывает, что цикл прочитал и команду, и квитанцию за ней.
    let progress = timeout(Duration::from_secs(3), async {
        loop {
            if let Some(Observed::Control(frame)) = hub.events.recv().await
                && let Some(Up::Heartbeat(next)) = frame.msg
                && next.seq > seq
            {
                send(&hub, Down::HeartbeatAck(HeartbeatAck { seq: next.seq })).await;
                break;
            }
        }
        hub.fail_data(Status::unavailable("synthetic disconnect"))
            .await;
        while *state.borrow_and_update() != SessionState::ControlOnly {
            state.changed().await.unwrap();
        }
    })
    .await;
    release.send(()).unwrap();
    blocker.await.unwrap().unwrap();
    progress.expect("held CJ validation stopped control or data");
    wait_command_stored(&mut hub, &id).await;
    wait_live(&mut state).await;
    let cursor = client
        .call(|slot| Ok(store_mut(slot)?.cj_cursor()?))
        .await
        .unwrap();
    assert_eq!(cursor.acked_seq_known_to_worker, 2050);
    assert!(cursor.last_seq > 2050);
    drop(client);
    stop.send_replace(true);
    join.await.unwrap().unwrap();
}

#[cfg(feature = "fault-injection")]
async fn stalled_login(duplicate: bool) {
    use std::os::unix::fs::PermissionsExt;
    let (mut hub, store) = ProtocolHub::start(Behavior {
        capabilities: vec!["opencode_login_v1".into()],
        ..Default::default()
    })
    .await;
    let root = hub.config.data_dir.clone();
    let exe = root.join("version-only");
    fs::write(&exe, "#!/bin/sh\nprintf '%s\\n' 'opencode v2.4.6'\n").unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    crate::adapter::opencode::version::check(&exe, &[])
        .await
        .unwrap();
    hub.config.opencode = Some(crate::config::OpenCodeConfig {
        executable: exe,
        data_root: Some(root.join("synthetic-data")),
        owner_config: Some(root.join("synthetic-config")),
        account: "owner".into(),
        ..Default::default()
    });
    let gate = crate::fault_injection::SessionProbe::default();
    gate.hold_optional_replies(true);
    let worker = Worker::new(hub.config.clone(), store).with_session_probe(gate.clone());
    let login = worker.login.clone();
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_live(&mut state).await;
    let id = Uuid::now_v7().to_string();
    let cancel = login.begin_test_attempt(&id);
    for _ in 0..8 {
        send(
            &hub,
            Down::CancelOpencodeLogin(CancelOpenCodeLogin {
                request_id: Uuid::now_v7().to_string(),
            }),
        )
        .await;
    }
    if duplicate {
        send(
            &hub,
            Down::RequestOpencodeLogin(RequestOpenCodeLogin {
                request_id: id.clone(),
            }),
        )
        .await;
    }
    let (command, key, _) = cancel_command();
    send(&hub, Down::Command(command)).await;
    wait_command_stored(&mut hub, &key).await;
    assert!(!*cancel.borrow());
    login.complete_test_attempt(&id);
    if !duplicate {
        send(
            &hub,
            Down::CancelOpencodeLogin(CancelOpenCodeLogin {
                request_id: id.clone(),
            }),
        )
        .await;
    }
    let (command, key, _) = cancel_command();
    send(&hub, Down::Command(command)).await;
    wait_command_stored(&mut hub, &key).await;
    gate.hold_optional_replies(false);
    // Как и хаб, принимаем первый терминальный ответ. Последующая
    // коррекция уже не восстановит испорченное состояние.
    let first = timeout(Duration::from_secs(5), async {
        loop {
            if let Observed::Control(frame) = hub.event().await
                && let Some(Up::OpencodeLogin(reply)) = frame.msg
                && reply.request_id == id
                && reply.state != "pending"
            {
                break reply;
            }
        }
    })
    .await
    .unwrap();
    stop.send_replace(true);
    join.await.unwrap().unwrap();
    assert_eq!(first.state, "complete");
    assert_eq!(first.account_label, "synthetic");
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn duplicate_active_login_cannot_overtake_the_result() {
    stalled_login(true).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn late_cancel_cannot_overtake_the_result() {
    stalled_login(false).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn finished_id_cannot_restart_after_the_attempt_task_has_exited() {
    use crate::adapter::opencode::login::{Login, Started};
    let root = tempfile::tempdir().unwrap();
    let login = Login::new();
    let id = Uuid::now_v7().to_string();
    let _cancel = login.begin_test_attempt(&id);
    login.complete_test_attempt(&id);
    let cfg = crate::config::OpenCodeConfig {
        executable: root.path().join("absent"),
        ..Default::default()
    };
    let repeated = login.request(&id, cfg, root.path().to_path_buf());
    assert!(matches!(repeated, Started::Running(Some(state)) if state.state == "complete"));
    let current = login.connect().current.unwrap();
    assert_eq!(current.request_id, id);
    assert_eq!(current.state.state, "complete");
}

#[cfg(feature = "test-seams")]
#[tokio::test]
async fn saturated_file_slots_keep_ack_heartbeat_and_ordinary_commands_moving() {
    use canterlot_proto::worker::v1::{RemoveWorktree, record_body::Body};
    let (mut hub, store) = ProtocolHub::start(Behavior {
        capabilities: vec!["exec_v1".into()],
        ..Default::default()
    })
    .await;
    hub.config.timers.heartbeat_ack = Duration::from_secs(5);
    hub.config.timers.range_ack = Duration::from_secs(10);
    let mut worker = Worker::new(hub.config.clone(), store);
    let client = worker.store.client();
    let (held, slots) = tokio::sync::oneshot::channel();
    worker.install_test_actor = Some(Box::new(move |manager| {
        let permit = manager
            .shared()
            .file_slots
            .clone()
            .try_acquire_many_owned(4)
            .unwrap();
        assert!(held.send(permit).is_ok());
    }));
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_live(&mut state).await;
    let permits = slots.await.unwrap();
    let mut pending = std::collections::HashSet::new();
    for _ in 0..48 {
        let command_id = Uuid::now_v7().to_string();
        pending.insert(command_id.clone());
        send(
            &hub,
            Down::Command(Command {
                command_id,
                dispatch_attempt: 1,
                kind: Some(command::Kind::RemoveWorktree(RemoveWorktree {
                    source_workdir: hub.config.data_dir.display().to_string(),
                    path: hub
                        .config
                        .data_dir
                        .join("worktrees")
                        .join(Uuid::now_v7().to_string())
                        .display()
                        .to_string(),
                    branch: "canterlot/synthetic".into(),
                    force: true,
                })),
                ..Default::default()
            }),
        )
        .await;
    }
    let forget = Uuid::now_v7().to_string();
    send(
        &hub,
        Down::Command(Command {
            command_id: forget.clone(),
            dispatch_attempt: 1,
            kind: Some(command::Kind::ForgetConversation(Default::default())),
            ..Default::default()
        }),
    )
    .await;
    let (command, _, target) = cancel_command();
    send(&hub, Down::Command(command)).await;
    let progress = timeout(Duration::from_secs(4), async {
        let mut won = 0;
        let mut beats = 0;
        loop {
            if let Observed::Control(frame) = hub.events.recv().await.unwrap() {
                match frame.msg {
                    Some(Up::Heartbeat(_)) if won > 0 => {
                        beats += 1;
                        let cursor = client
                            .call(|slot| Ok(store_mut(slot)?.cj_cursor()?))
                            .await
                            .unwrap();
                        if beats >= 3 && cursor.acked_seq_known_to_worker >= won {
                            break;
                        }
                    }
                    Some(Up::CjRecords(batch)) => {
                        for record in batch.records {
                            match record.body.and_then(|body| body.body) {
                                Some(Body::CancelWon(f)) if f.command_id == target => {
                                    won = record.seq;
                                }
                                Some(Body::WorktreeRemoved(_) | Body::ConversationForgotten(_)) => {
                                    panic!("file work escaped the limit")
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    })
    .await;
    drop(permits);
    timeout(STATE_WAIT, async {
        let mut forgotten = false;
        while !pending.is_empty() || !forgotten {
            if let Observed::Control(frame) = hub.event().await
                && let Some(Up::CjRecords(batch)) = frame.msg
            {
                for record in batch.records {
                    match record.body.and_then(|body| body.body) {
                        Some(Body::WorktreeRemoved(f)) => assert!(pending.remove(&f.command_id)),
                        Some(Body::ConversationForgotten(f)) => {
                            assert!(!forgotten);
                            assert_eq!(f.command_id, forget);
                            assert_eq!(f.outcome, "forgotten");
                            assert_eq!((f.dispatch_attempt, f.removed, f.skipped), (1, 0, 0));
                            forgotten = true;
                        }
                        _ => {}
                    }
                }
            }
        }
    })
    .await
    .expect("admitted file commands did not drain");
    drop(client);
    stop.send_replace(true);
    join.await.unwrap().unwrap();
    progress.expect("file slots blocked ordinary CJ or ACK progress");
}
