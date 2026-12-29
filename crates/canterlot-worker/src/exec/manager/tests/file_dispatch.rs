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
