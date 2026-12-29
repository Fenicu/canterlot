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
