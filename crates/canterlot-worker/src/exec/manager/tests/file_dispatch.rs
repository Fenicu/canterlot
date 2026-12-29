use super::*;

fn forced_removal(root: &Path) -> Command {
    Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        kind: Some(Kind::RemoveWorktree(RemoveWorktree {
            path: root
                .join("worktrees")
                .join(Uuid::now_v7().to_string())
                .display()
                .to_string(),
            source_workdir: root.display().to_string(),
            branch: "canterlot/synthetic".into(),
            force: true,
        })),
        ..Default::default()
    }
}

#[tokio::test]
async fn forced_removal_replay_cannot_wait_for_its_own_completion_and_run_again() {
    let (root, thread, manager, _relay) = catalog_environment().await;
    let command = forced_removal(root.path());
    let original = command.clone();
    let accept = thread
        .call(move |slot| Ok(open(slot)?.accept_command(&original)?))
        .await
        .unwrap();
    let slots = manager.shared.file_slots.clone();
    let held = slots.acquire_many(3).await.unwrap();
    manager.handle(command.clone(), accept).await.unwrap();
    // В одном потоке актор удаления ещё не исполнялся. Это снимок повтора
    // сразу после проверки незавершённой квитанции, перед захватом слота.
    manager.file_command(command.clone()).await.unwrap();
    drop(held);
    drop(slots.acquire_many(4).await.unwrap());
    manager.shutdown().await;
    thread
        .call(move |slot| {
            let store = open(slot)?;
            assert!(store.command_state(&command.command_id)?.unwrap().terminal);
            let count = store
                .cj_records_from(1, usize::MAX)?
                .iter()
                .filter(|record| {
                    matches!(record.body.as_ref().and_then(|b| b.body.as_ref()),
                Some(Body::WorktreeRemoved(f)) if f.command_id == command.command_id)
                })
                .count();
            assert_eq!(count, 1, "forced removal executed again after replay");
            Ok(())
        })
        .await
        .unwrap();
    thread.close().await.unwrap();
}

fn empty_forget() -> Command {
    Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        kind: Some(Kind::ForgetConversation(Default::default())),
        ..Default::default()
    }
}

#[cfg(feature = "synthetic-adapter")]
fn worktree_start(root: &Path) -> Command {
    let data = root.join("store");
    let conversation = Uuid::now_v7().to_string();
    Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: Uuid::now_v7().to_string(),
        execution_generation: 1,
        kind: Some(Kind::StartExecution(StartExecution {
            workdir: data
                .join("worktrees")
                .join(&conversation)
                .display()
                .to_string(),
            conversation_id: conversation,
            harness: "synthetic".into(),
            worktree: Some(canterlot_proto::worker::v1::WorktreeSpec {
                source_workdir: root.display().to_string(),
                branch: "canterlot/synthetic".into(),
                base: "HEAD".into(),
            }),
            ..Default::default()
        })),
    }
}

#[cfg(feature = "synthetic-adapter")]
#[tokio::test]
async fn saturated_file_slots_do_not_spawn_waiting_worktree_actors() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("store");
    let thread = StoreThread::new(WorkerStore::open(&data).unwrap());
    let (relay, _rx) = mpsc::channel(1);
    let manager = ExecutionManager::new_with_runtime_dir(
        ExecutionConfig {
            allowed_workdir_roots: vec![root.path().to_owned()],
            ..Default::default()
        },
        thread.client(),
        relay,
        Some(root.path().join("runtime")),
    );
    manager.set_enabled(true);
    let held = manager
        .shared
        .file_slots
        .clone()
        .acquire_many_owned(4)
        .await
        .unwrap();
    for _ in 0..40 {
        let command = worktree_start(root.path());
        let stored = command.clone();
        let accept = thread
            .call(move |slot| Ok(open(slot)?.accept_command(&stored)?))
            .await
            .unwrap();
        manager.handle(command, accept).await.unwrap();
    }
    let actors = manager.shared.actors.lock().unwrap().len();
    let pending = thread
        .call(|slot| Ok(open(slot)?.stored_commands()?.len()))
        .await
        .unwrap();
    {
        let shutdown = manager.shutdown();
        tokio::pin!(shutdown);
        tokio::select! {
            biased;
            () = &mut shutdown => {}
            () = std::future::ready(()) => {
                drop(held);
                shutdown.await;
            }
        }
    }
    thread.close().await.unwrap();
    assert_eq!(pending, 40);
    assert_eq!(actors, 0, "spawned actors waiting for file slots");
}

#[tokio::test]
async fn superseded_forced_removal_cannot_run_from_a_replay_snapshot() {
    let (root, thread, manager, _relay) = catalog_environment().await;
    let first = forced_removal(root.path());
    let mut second = first.clone();
    second.dispatch_attempt = 2;
    if let Some(Kind::RemoveWorktree(request)) = &mut second.kind {
        request.force = false;
    }
    let old = first.clone();
    thread
        .call(move |slot| Ok(open(slot)?.accept_command(&old)?))
        .await
        .unwrap();
    let slots = manager.shared.file_slots.clone();
    let held = slots.acquire_many(4).await.unwrap();
    {
        let replay = manager.file_command(first);
        tokio::pin!(replay);
        let done = tokio::select! {
            biased;
            result = &mut replay => { result.unwrap(); true }
            () = std::future::ready(()) => false,
        };
        let latest = second.clone();
        let accept = thread
            .call(move |slot| Ok(open(slot)?.accept_command(&latest)?))
            .await
            .unwrap();
        drop(held);
        if !done {
            replay.await.unwrap();
        }
        manager.handle(second.clone(), accept).await.unwrap();
    }
    drop(slots.acquire_many(4).await.unwrap());
    manager.shutdown().await;
    thread
        .call(move |slot| {
            let store = open(slot)?;
            let attempts: Vec<_> = store
                .cj_records_from(1, usize::MAX)?
                .into_iter()
                .filter_map(|record| match record.body?.body? {
                    Body::WorktreeRemoved(f) if f.command_id == second.command_id => {
                        Some(f.dispatch_attempt)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(attempts, [2]);
            assert!(store.command_state(&second.command_id)?.unwrap().terminal);
            Ok(())
        })
        .await
        .unwrap();
    thread.close().await.unwrap();
}

#[tokio::test]
async fn queued_worktree_commands_survive_shutdown_without_releasing_slots() {
    let (root, thread, manager, _relay) = catalog_environment().await;
    let slots = manager.shared.file_slots.clone();
    let held = slots.acquire_many(4).await.unwrap();
    let mut commands = Vec::new();
    for command in (0..40)
        .map(|_| forced_removal(root.path()))
        .chain([empty_forget()])
    {
        let stored = command.clone();
        let accept = thread
            .call(move |slot| Ok(open(slot)?.accept_command(&stored)?))
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            manager.handle(command.clone(), accept),
        )
        .await
        .expect("queued command waited for a slot")
        .unwrap();
        commands.push(command);
    }
    assert!(manager.shared.tasks.lock().unwrap().len() <= 1);
    tokio::time::timeout(Duration::from_secs(5), manager.shutdown())
        .await
        .expect("shutdown waited for file capacity");
    drop(held);
    thread.close().await.unwrap();

    let data = root.path().join("store");
    let store = WorkerStore::open(&data).unwrap();
    assert_eq!(store.stored_commands().unwrap(), commands);
    let thread = StoreThread::new(store);
    let (relay, _rx) = mpsc::channel(1);
    let manager = ExecutionManager::new_with_runtime_dir(
        ExecutionConfig::default(),
        thread.client(),
        relay,
        Some(root.path().join("runtime")),
    );
    let grown = thread.cj_grown();
    manager.startup_verify().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while thread
            .call(|slot| Ok(!open(slot)?.stored_commands()?.is_empty()))
            .await
            .unwrap()
        {
            grown.notified().await;
        }
    })
    .await
    .expect("worktree queue did not drain after restart");
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn forget_replay_uses_only_the_pending_attempt_once() {
    let (_root, thread, manager, _relay) = catalog_environment().await;
    let first = empty_forget();
    let mut second = first.clone();
    second.dispatch_attempt = 2;
    let (old, current) = (first.clone(), second.clone());
    let accept = thread
        .call(move |slot| {
            let store = open(slot)?;
            store.accept_command(&old)?;
            Ok(store.accept_command(&current)?)
        })
        .await
        .unwrap();
    let slots = manager.shared.file_slots.clone();
    // Старый снимок до выдачи новой попытки, затем повтор уже погашенной.
    manager.file_command(first).await.unwrap();
    drop(slots.acquire_many(4).await.unwrap());
    manager.handle(second.clone(), accept).await.unwrap();
    drop(slots.acquire_many(4).await.unwrap());
    manager.file_command(second.clone()).await.unwrap();
    drop(slots.acquire_many(4).await.unwrap());
    manager.shutdown().await;
    let attempts = thread
        .call(move |slot| {
            let store = open(slot)?;
            assert!(store.command_state(&second.command_id)?.unwrap().terminal);
            Ok(store
                .cj_records_from(1, usize::MAX)?
                .into_iter()
                .filter_map(|record| match record.body?.body? {
                    Body::ConversationForgotten(f) if f.command_id == second.command_id => {
                        Some(f.dispatch_attempt)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>())
        })
        .await
        .unwrap();
    thread.close().await.unwrap();
    assert_eq!(attempts, [2]);
}

#[cfg(feature = "synthetic-adapter")]
#[tokio::test]
async fn stop_prevents_a_queued_worktree_start_across_release_and_restart() {
    for release_first in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let setup = || {
            let thread = StoreThread::new(WorkerStore::open(&data).unwrap());
            let (relay, _rx) = mpsc::channel(1);
            let manager = ExecutionManager::new_with_runtime_dir(
                ExecutionConfig {
                    allowed_workdir_roots: vec![root.path().to_owned()],
                    ..Default::default()
                },
                thread.client(),
                relay,
                Some(root.path().join("runtime")),
            );
            manager.set_enabled(true);
            (thread, manager)
        };
        let (thread, manager) = setup();
        let slots = manager.shared.file_slots.clone();
        let held = slots.acquire_many(4).await.unwrap();
        let start = worktree_start(root.path());
        let id = Uuid::parse_str(&start.execution_id).unwrap();
        let stop = Command {
            command_id: Uuid::now_v7().to_string(),
            execution_id: start.execution_id.clone(),
            execution_generation: start.execution_generation,
            dispatch_attempt: 1,
            kind: Some(Kind::StopExecution(Default::default())),
        };
        for command in [start.clone(), stop] {
            let copy = command.clone();
            let accept = thread
                .call(move |slot| Ok(open(slot)?.accept_command(&copy)?))
                .await
                .unwrap();
            manager.handle(command, accept).await.unwrap();
            assert!(manager.shared.actors.lock().unwrap().is_empty());
        }
        assert!(
            thread
                .call(move |slot| Ok(open(slot)?.start_cancelled(id)))
                .await
                .unwrap()
        );
        if release_first {
            // Погашение старта без нового факта не будит CJ. Дожидаемся
            // самого диспетчера до остановки, пока повтор ещё невозможен.
            let dispatcher = manager.shared.tasks.lock().unwrap().pop().unwrap();
            drop(held);
            tokio::time::timeout(Duration::from_secs(5), dispatcher)
                .await
                .unwrap()
                .unwrap();
            assert!(manager.shared.actors.lock().unwrap().is_empty());
            assert!(
                thread
                    .call(|slot| Ok(open(slot)?.stored_commands()?.is_empty()))
                    .await
                    .unwrap()
            );
        }
        manager.shutdown().await;
        thread.close().await.unwrap();

        let (thread, manager) = setup();
        manager.startup_verify().await.unwrap();
        assert!(manager.shared.actors.lock().unwrap().is_empty());
        manager.shutdown().await;
        thread.close().await.unwrap();
        let store = WorkerStore::open(&data).unwrap();
        assert!(store.start_cancelled(id));
        assert!(store.ownership().get(id).is_none());
        assert!(store.stored_commands().unwrap().is_empty());
        let outcomes: Vec<_> = store
            .cj_records_from(1, usize::MAX)
            .unwrap()
            .into_iter()
            .filter_map(|record| match record.body?.body? {
                Body::ExecutionState(f) => Some(f.outcome),
                Body::CommandRejected(_) => panic!("cancelled start reached validation"),
                _ => None,
            })
            .collect();
        assert_eq!(outcomes, ["start_cancelled"]);
        let Some(Kind::StartExecution(request)) = start.kind else {
            unreachable!()
        };
        assert!(!Path::new(&request.workdir).exists());
    }
}
