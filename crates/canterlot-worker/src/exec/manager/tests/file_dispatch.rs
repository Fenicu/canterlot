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
        let conversation = Uuid::now_v7().to_string();
        let command = Command {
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
                    source_workdir: root.path().display().to_string(),
                    branch: "canterlot/synthetic".into(),
                    base: "HEAD".into(),
                }),
                ..Default::default()
            })),
        };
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
    for _ in 0..40 {
        let command = forced_removal(root.path());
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
