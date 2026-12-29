use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

fn fixture(root: &Path) -> (WorkerStore, Ownership, PathBuf) {
    release_fixture(root, false)
}

fn release_fixture(root: &Path, prepare: bool) -> (WorkerStore, Ownership, PathBuf) {
    let data = root.join("store");
    let store = WorkerStore::open(&data).unwrap();
    let id = Uuid::now_v7();
    let dir = data.join("executions").join(id.to_string());
    let socket = root.join(format!("runtime/canterlot/{id}.sock"));
    let spec = format!(
        "execution_id = '{id}'\ngeneration = 1\nipc_socket = '{}'\n",
        socket.display()
    );
    if prepare {
        spawn::prepare(
            &data,
            store.data_identity,
            id,
            Some(&root.join("runtime")),
            &spec,
        )
        .unwrap();
    } else {
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        fs::write(dir.join("spec.toml"), spec).unwrap();
    }
    let owner = Ownership {
        execution_id: id.to_string(),
        conversation_id: Uuid::now_v7().to_string(),
        generation: 1,
        exec_dir: dir.to_string_lossy().into_owned(),
        ipc_socket: socket.to_string_lossy().into_owned(),
        phase: OwnershipPhase::Released as i32,
        ..Default::default()
    };
    (store, owner, dir)
}

#[tokio::test]
async fn released_preparation_rejects_a_copy_before_first_inspection_and_after_restart() {
    let root = tempfile::tempdir().unwrap();
    let (mut store, owner, dir) = release_fixture(root.path(), true);
    let data = store.data_dir().to_owned();
    let socket = PathBuf::from(&owner.ipc_socket);
    store.ownership_mut().unwrap().append(owner).unwrap();
    let original = root.path().join("original");
    fs::rename(&dir, &original).unwrap();
    fs::create_dir(&dir).unwrap();
    for name in ["spec.toml", ".attempt"] {
        fs::copy(original.join(name), dir.join(name)).unwrap();
    }
    fs::write(dir.join("sentinel"), "keep").unwrap();
    let pinned = fs::File::open(&dir).unwrap();
    pinned
        .set_permissions(fs::Permissions::from_mode(0o500))
        .unwrap();
    age_tree(&dir);
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());

    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    cleanup_released(&manager.shared).await.unwrap();
    manager.shutdown().await;
    thread.close().await.unwrap();
    let thread = StoreThread::new(WorkerStore::open(&data).unwrap());
    let manager = gc_manager(root.path(), &thread);
    sweep_runtime(&manager.shared).await.unwrap();
    manager.shutdown().await;
    thread.close().await.unwrap();
    assert_eq!(
        (
            dir.exists(),
            socket.exists(),
            pinned.metadata().unwrap().permissions().mode() & 0o777
        ),
        (true, true, 0o500)
    );
    assert_eq!(fs::read(dir.join("sentinel")).unwrap(), b"keep");
    assert!(original.join(".attempt").exists());
    pinned
        .set_permissions(fs::Permissions::from_mode(0o700))
        .unwrap();
}

#[tokio::test]
async fn released_preparation_rechecks_attempt_before_unlinking_socket() {
    use crate::exec::retired::Candidate;
    let root = tempfile::tempdir().unwrap();
    let (mut store, owner, dir) = release_fixture(root.path(), true);
    store
        .ownership_mut()
        .unwrap()
        .append(owner.clone())
        .unwrap();
    let data = store.data_dir();
    let identity = store.data_identity;
    let socket = PathBuf::from(&owner.ipc_socket);
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let checked = Candidate::inspect(data, identity, Some(root.path().join("runtime")), &owner)
        .unwrap()
        .unwrap()
        .probe()
        .await
        .unwrap();
    // Оставляем тот же inode каталога и обе ссылки на исходный файл попытки.
    let saved = root.path().join("saved");
    fs::rename(dir.join(".attempt"), &saved).unwrap();
    fs::copy(saved, dir.join(".attempt")).unwrap();
    fs::write(dir.join("sentinel"), "keep").unwrap();
    let claimed = checked.claim(data, identity, &owner);
    assert!(socket.exists(), "socket removed after witness substitution");
    assert!(!matches!(claimed, Ok(Some(_))));
    assert_eq!(fs::read(dir.join("sentinel")).unwrap(), b"keep");
}

#[tokio::test]
async fn release_retires_even_when_removal_fails_and_retries_after_restart() {
    let root = tempfile::tempdir().unwrap();
    let (mut store, mut owner, dir) = fixture(root.path());
    let id = Uuid::parse_str(&owner.execution_id).unwrap();
    let parent = dir.parent().unwrap();
    owner.phase = OwnershipPhase::Attached as i32;
    store
        .ownership_mut()
        .unwrap()
        .append(owner.clone())
        .unwrap();
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    let (_, rx) = mpsc::unbounded_channel();
    let mut actor = Actor::new(manager.shared.clone(), id, 1, rx);
    actor.exec_dir = Some(dir.clone());
    actor.ipc_socket = Some(owner.ipc_socket.into());
    fs::set_permissions(parent, fs::Permissions::from_mode(0o500)).unwrap();
    let result = actor.release().await;
    let repeated = actor.release().await;
    let retired = actor.released;
    drop(actor);
    manager.shutdown().await;
    thread
        .call(move |slot| {
            let ownership = open(slot)?.ownership_mut()?;
            assert_eq!(
                ownership.get(id).unwrap().phase,
                OwnershipPhase::Released as i32
            );
            ownership.append(Ownership {
                execution_id: Uuid::now_v7().to_string(),
                generation: 2,
                conversation_id: owner.conversation_id,
                phase: OwnershipPhase::Attached as i32,
                ..Default::default()
            })?;
            ownership.compact()?;
            assert!(ownership.get(id).is_some());
            Ok(())
        })
        .await
        .unwrap();
    thread.close().await.unwrap();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(dir.exists());
    assert!(
        result.is_ok() && repeated.is_ok() && retired,
        "cleanup must not restart a settled actor"
    );
    let thread = StoreThread::new(WorkerStore::open(&root.path().join("store")).unwrap());
    let manager = gc_manager(root.path(), &thread);
    sweep_runtime(&manager.shared).await.unwrap();
    assert!(!dir.exists());
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn periodic_sweep_repairs_only_directories_of_the_released_tree() {
    let root = tempfile::tempdir().unwrap();
    let (mut store, owner, dir) = fixture(root.path());
    store
        .ownership_mut()
        .unwrap()
        .append(owner.clone())
        .unwrap();
    let sibling = dir.with_file_name(Uuid::now_v7().to_string());
    fs::create_dir(&sibling).unwrap();
    store
        .ownership_mut()
        .unwrap()
        .append(Ownership {
            execution_id: sibling.file_name().unwrap().to_str().unwrap().into(),
            phase: OwnershipPhase::Attached as i32,
            ..Default::default()
        })
        .unwrap();
    let sentinel = sibling.join("sentinel");
    fs::write(&sentinel, "outside").unwrap();
    fs::set_permissions(&sentinel, fs::Permissions::from_mode(0o400)).unwrap();
    let inner = dir.join("cache/modules");
    fs::create_dir_all(&inner).unwrap();
    fs::hard_link(&sentinel, inner.join("link")).unwrap();
    symlink(&sibling, inner.join("outside")).unwrap();
    for path in [&inner, inner.parent().unwrap()] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    }
    drop(std::os::unix::net::UnixListener::bind(&owner.ipc_socket).unwrap());
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    sweep_runtime(&manager.shared).await.unwrap();
    assert_eq!(fs::read(&sentinel).unwrap(), b"outside");
    assert_eq!(
        fs::metadata(&sentinel).unwrap().permissions().mode() & 0o777,
        0o400
    );
    assert!(!dir.exists() && !Path::new(&owner.ipc_socket).exists());
    assert_eq!(fs::read_dir(dir.parent().unwrap()).unwrap().count(), 1);
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn stale_release_cannot_retire_a_new_generation() {
    let root = tempfile::tempdir().unwrap();
    let (mut store, mut owner, dir) = fixture(root.path());
    let id = Uuid::parse_str(&owner.execution_id).unwrap();
    owner.phase = OwnershipPhase::Attached as i32;
    owner.generation = 2;
    store
        .ownership_mut()
        .unwrap()
        .append(owner.clone())
        .unwrap();
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    let (_, rx) = mpsc::unbounded_channel();
    let mut actor = Actor::new(manager.shared.clone(), id, 1, rx);
    actor.exec_dir = Some(dir.clone());
    let _ = actor.release().await;
    drop(actor);
    let observed = thread
        .call(move |slot| Ok(open(slot)?.ownership().get(id).cloned()))
        .await
        .unwrap();
    assert_eq!(observed, Some(owner));
    assert!(dir.exists());
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn untrusted_socket_and_replaced_spec_cannot_authorize_deletion() {
    let root = tempfile::tempdir().unwrap();
    let (mut store, mut owner, dir) = fixture(root.path());
    let sentinel = root.path().join("sentinel");
    fs::write(&sentinel, "outside").unwrap();
    owner.ipc_socket = sentinel.to_string_lossy().into_owned();
    fs::write(
        dir.join("spec.toml"),
        format!(
            "execution_id = '{}'\ngeneration = 2\nipc_socket = '{}'\n",
            owner.execution_id,
            sentinel.display()
        ),
    )
    .unwrap();
    store.ownership_mut().unwrap().append(owner).unwrap();
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    cleanup_released(&manager.shared).await.unwrap();
    assert_eq!(fs::read(&sentinel).unwrap(), b"outside");
    assert!(dir.exists());
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn stale_sweep_does_not_follow_a_replacement_after_listing() {
    let root = tempfile::tempdir().unwrap();
    let (store, _, dir) = fixture(root.path());
    age_tree(&dir);
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    let original = dir.clone();
    *BEFORE_RECHECK.lock().unwrap() = Some(Arc::new(move |_| {
        let path = original.clone();
        Box::pin(async move {
            fs::rename(&path, path.with_file_name("original")).unwrap();
            fs::create_dir(&path).unwrap();
            fs::write(path.join("replacement"), "keep").unwrap();
            age_tree(&path);
        })
    }));
    sweep_runtime(&manager.shared).await.unwrap();
    *BEFORE_RECHECK.lock().unwrap() = None;
    assert_eq!(fs::read(dir.join("replacement")).unwrap(), b"keep");
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn live_supervisor_fences_released_cleanup() {
    let root = tempfile::tempdir().unwrap();
    let (mut store, mut owner, dir) = fixture(root.path());
    owner.supervisor_pid = std::process::id();
    owner.supervisor_start_ticks = procfs::stat(owner.supervisor_pid).unwrap().start_ticks;
    store.ownership_mut().unwrap().append(owner).unwrap();
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    cleanup_released(&manager.shared).await.unwrap();
    assert!(dir.exists());
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn detached_tree_survives_compaction_and_cleanup_never_retargets_its_old_name() {
    use crate::exec::retired::Candidate;
    let root = tempfile::tempdir().unwrap();
    let (mut store, owner, dir) = fixture(root.path());
    let id = Uuid::parse_str(&owner.execution_id).unwrap();
    let data = store.data_dir().to_owned();
    let identity = store.data_identity;
    let runtime = Some(root.path().join("runtime"));
    store
        .ownership_mut()
        .unwrap()
        .append(owner.clone())
        .unwrap();
    let candidate = Candidate::inspect(&data, identity, runtime, &owner)
        .unwrap()
        .unwrap();
    let detached = candidate
        .probe()
        .await
        .unwrap()
        .claim(&data, identity, &owner)
        .unwrap()
        .unwrap();
    assert!(!dir.exists());
    store
        .ownership_mut()
        .unwrap()
        .append(Ownership {
            execution_id: Uuid::now_v7().to_string(),
            conversation_id: owner.conversation_id.clone(),
            generation: 2,
            phase: OwnershipPhase::Attached as i32,
            ..Default::default()
        })
        .unwrap();
    store.ownership_mut().unwrap().compact().unwrap();
    drop(store);
    let store = WorkerStore::open(&data).unwrap();
    assert_eq!(store.ownership().get(id), Some(&owner));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("replacement"), "keep").unwrap();
    detached.purge().unwrap();
    assert_eq!(fs::read(dir.join("replacement")).unwrap(), b"keep");
}

#[tokio::test]
async fn cleanup_rechecks_released_ownership_after_inspection() {
    let root = tempfile::tempdir().unwrap();
    let (mut store, mut owner, dir) = fixture(root.path());
    store
        .ownership_mut()
        .unwrap()
        .append(owner.clone())
        .unwrap();
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    owner.generation += 1;
    owner.phase = OwnershipPhase::Attached as i32;
    let client = thread.client();
    *BEFORE_RECHECK.lock().unwrap() = Some(Arc::new(move |_| {
        let owner = owner.clone();
        let client = client.clone();
        Box::pin(async move {
            client
                .call(move |slot| {
                    open(slot)?.ownership_mut()?.append(owner)?;
                    Ok(())
                })
                .await
                .unwrap();
        })
    }));
    cleanup_released(&manager.shared).await.unwrap();
    *BEFORE_RECHECK.lock().unwrap() = None;
    assert!(dir.exists());
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn released_socket_is_retried_without_an_executions_parent() {
    let root = tempfile::tempdir().unwrap();
    let (mut store, owner, dir) = fixture(root.path());
    fs::remove_file(dir.join("spec.toml")).unwrap();
    fs::remove_dir(&dir).unwrap();
    fs::remove_dir(dir.parent().unwrap()).unwrap();
    let socket = PathBuf::from(&owner.ipc_socket);
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    store.ownership_mut().unwrap().append(owner).unwrap();
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    sweep_runtime(&manager.shared).await.unwrap();
    assert!(socket.exists());
    drop(listener);
    sweep_runtime(&manager.shared).await.unwrap();
    assert!(!socket.exists());
    assert!(!dir.parent().unwrap().exists());
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn replaced_socket_is_not_unlinked_after_the_probe() {
    let root = tempfile::tempdir().unwrap();
    let (mut store, owner, dir) = fixture(root.path());
    let socket = PathBuf::from(&owner.ipc_socket);
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    store.ownership_mut().unwrap().append(owner).unwrap();
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    let path = socket.clone();
    *BEFORE_RECHECK.lock().unwrap() = Some(Arc::new(move |_| {
        let path = path.clone();
        Box::pin(async move {
            fs::rename(&path, path.with_extension("old")).unwrap();
            drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        })
    }));
    cleanup_released(&manager.shared).await.unwrap();
    *BEFORE_RECHECK.lock().unwrap() = None;
    assert!(socket.exists());
    assert!(dir.exists());
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn released_cleanup_requires_evidence_for_a_legacy_directory() {
    let root = tempfile::tempdir().unwrap();
    let (mut store, owner, dir) = fixture(root.path());
    fs::remove_file(dir.join("spec.toml")).unwrap();
    fs::write(dir.join("replacement"), "keep").unwrap();
    store.ownership_mut().unwrap().append(owner).unwrap();
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    sweep_runtime(&manager.shared).await.unwrap();
    assert_eq!(fs::read(dir.join("replacement")).unwrap(), b"keep");
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn retired_name_stays_protected_after_restart_and_compaction() {
    let root = tempfile::tempdir().unwrap();
    let (mut store, owner, dir) = fixture(root.path());
    let data = store.data_dir().to_owned();
    let id = Uuid::parse_str(&owner.execution_id).unwrap();
    let spec = fs::read(dir.join("spec.toml")).unwrap();
    store
        .ownership_mut()
        .unwrap()
        .append(owner.clone())
        .unwrap();
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    cleanup_released(&manager.shared).await.unwrap();
    assert!(!dir.exists());
    manager.shutdown().await;
    thread.close().await.unwrap();
    let mut store = WorkerStore::open(&data).unwrap();
    store
        .ownership_mut()
        .unwrap()
        .append(Ownership {
            execution_id: Uuid::now_v7().to_string(),
            generation: 2,
            conversation_id: owner.conversation_id,
            phase: OwnershipPhase::Attached as i32,
            ..Default::default()
        })
        .unwrap();
    store.ownership_mut().unwrap().compact().unwrap();
    drop(store);
    let store = WorkerStore::open(&data).unwrap();
    assert!(store.ownership().get(id).is_none());
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("spec.toml"), spec).unwrap();
    fs::write(dir.join("replacement"), "keep").unwrap();
    age_tree(&dir);
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    sweep_runtime(&manager.shared).await.unwrap();
    assert_eq!(fs::read(dir.join("replacement")).unwrap(), b"keep");
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn interrupted_purge_resumes_only_the_detached_tree() {
    interrupted_purge(false).await;
}

#[tokio::test]
async fn released_preparation_resumes_detached_purge_without_witness() {
    interrupted_purge(true).await;
}

async fn interrupted_purge(prepare: bool) {
    use std::os::unix::fs::MetadataExt;
    let root = tempfile::tempdir().unwrap();
    let (mut store, owner, dir) = release_fixture(root.path(), prepare);
    let data = store.data_dir().to_owned();
    let id = Uuid::parse_str(&owner.execution_id).unwrap();
    let bin = dir.with_file_name(crate::exec::retired::bin_name(id, 1));
    let inode = fs::metadata(&dir).unwrap().ino();
    let blocked = bin.join(inode.to_string()).join("blocked");
    let witness = data.join(".retired").join(format!("{id}.attempt-{inode}"));
    assert_eq!(witness.exists(), prepare);
    let spec = fs::read(dir.join("spec.toml")).unwrap();
    fs::create_dir(dir.join("blocked")).unwrap();
    fs::set_permissions(dir.join("blocked"), fs::Permissions::from_mode(0o000)).unwrap();
    store.ownership_mut().unwrap().append(owner).unwrap();
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    cleanup_released(&manager.shared).await.unwrap();
    assert!(!dir.exists() && blocked.exists());
    assert!(!witness.exists());
    manager.shutdown().await;
    thread.close().await.unwrap();
    fs::set_permissions(blocked, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("spec.toml"), spec).unwrap();
    fs::write(dir.join("replacement"), "keep").unwrap();
    let thread = StoreThread::new(WorkerStore::open(&data).unwrap());
    let manager = gc_manager(root.path(), &thread);
    sweep_runtime(&manager.shared).await.unwrap();
    assert!(!bin.exists());
    sweep_runtime(&manager.shared).await.unwrap();
    assert_eq!(fs::read(dir.join("replacement")).unwrap(), b"keep");
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn stale_sweep_cannot_reuse_a_detached_unowned_name() {
    let root = tempfile::tempdir().unwrap();
    let (store, _, dir) = fixture(root.path());
    age_tree(&dir);
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    sweep_runtime(&manager.shared).await.unwrap();
    assert!(!dir.exists());
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("replacement"), "keep").unwrap();
    age_tree(&dir);
    sweep_runtime(&manager.shared).await.unwrap();
    assert_eq!(fs::read(dir.join("replacement")).unwrap(), b"keep");
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn supervisor_staging_sockets_are_probed_and_swept() {
    use std::os::unix::net::UnixListener;
    let root = tempfile::tempdir().unwrap();
    let (mut store, owner, dir) = fixture(root.path());
    let path = PathBuf::from(&owner.ipc_socket).with_extension("tmp");
    let orphan = path.with_file_name(format!("{}.tmp", Uuid::now_v7()));
    let other = path.with_extension("other");
    drop(UnixListener::bind(&orphan).unwrap());
    drop(UnixListener::bind(&other).unwrap());
    let listener = UnixListener::bind(&path).unwrap();
    store.ownership_mut().unwrap().append(owner).unwrap();
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    sweep_runtime(&manager.shared).await.unwrap();
    assert!(dir.exists() && path.exists() && other.exists());
    assert!(!orphan.exists());
    drop(listener);
    sweep_runtime(&manager.shared).await.unwrap();
    assert!(!dir.exists() && !path.exists() && other.exists());
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn saturated_listener_cannot_stall_cleanup_or_store() {
    use tokio::{net::UnixStream, time::timeout};
    let root = tempfile::tempdir().unwrap();
    let (mut store, owner, dir) = fixture(root.path());
    let path = PathBuf::from(&owner.ipc_socket);
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    rustix::net::listen(&listener, 1).unwrap();
    let mut clients = Vec::new();
    loop {
        match timeout(Duration::from_secs(1), UnixStream::connect(&path)).await {
            Ok(Ok(stream)) => clients.push(stream),
            Ok(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => break,
            Ok(Err(e)) => panic!("unexpected connect error: {e}"),
        }
        assert!(clients.len() < 8);
    }
    store.ownership_mut().unwrap().append(owner).unwrap();
    let thread = StoreThread::new(store);
    let manager = gc_manager(root.path(), &thread);
    let result = timeout(Duration::from_secs(3), async {
        cleanup_released(&manager.shared).await.unwrap();
        thread
            .call(|slot| {
                open(slot)?;
                Ok(())
            })
            .await
            .unwrap();
        assert!(manager.shared.actors.try_lock().is_ok());
    })
    .await;
    drop(listener);
    assert!(result.is_ok() && dir.exists() && path.exists());
    manager.shutdown().await;
    thread.close().await.unwrap();
}

#[tokio::test]
async fn repeated_native_preparation_with_pending_bin() {
    repeat_preparation(false, false).await;
}

#[tokio::test]
async fn repeated_native_preparation_with_persisted_marker() {
    repeat_preparation(true, false).await;
}

#[tokio::test]
async fn repeated_native_preparation_preserves_replacement() {
    repeat_preparation(true, true).await;
}

async fn repeat_preparation(purge_first: bool, replace: bool) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("store");
    let id = Uuid::now_v7();
    let dir = data.join("executions").join(id.to_string());
    let command = native_route_command(&Uuid::now_v7().to_string(), id, 1);
    let Some(Kind::GoNativeStart(operation)) = command.kind.clone() else {
        unreachable!()
    };
    let binding = operation.binding.unwrap();
    let start = operation.start.unwrap();
    let generation = binding.restore_generation.parse().unwrap();
    let mut admitted = 0;
    for attempt in 1..=3 {
        let mut store = WorkerStore::open(&data).unwrap();
        assert!(store.ownership().get(id).is_none());
        if attempt == 1 {
            store.set_restore_generation(generation).unwrap();
        }
        let admission = store
            .activate_native_go_local_opt_in(crate::store::NativeGoLocalOptInAuthorized::for_test())
            .unwrap()
            .admission()
            .unwrap();
        let thread = StoreThread::new(store);
        let manager = gc_manager(root.path(), &thread);
        // Управляем очередью вручную: обе точки перезапуска не зависят
        // от того, успела ли фоновая задача начать первый проход.
        let mut pending = manager.shared.cleanup_rx.lock().unwrap().take().unwrap();
        let mut link = Some(manager.native_hub_link(Uuid::now_v7(), Some(admission)));
        let dispatch = link.as_ref().unwrap().dispatch.clone().unwrap();
        assert!(!dispatch.permits(&command));
        let issued = command.clone();
        let authority = dispatch.clone();
        let before = thread
            .call(move |slot| {
                let store = open(slot)?;
                let result = authority.admit(store, &issued, true)?;
                if attempt == 1 {
                    assert!(matches!(result, crate::store::Accept::Stored { .. }));
                } else {
                    assert_eq!(result, crate::store::Accept::Duplicate);
                }
                Ok(store.cj_cursor()?.last_seq)
            })
            .await
            .unwrap();
        assert!(dispatch.permits(&command));
        let (tx, rx) = mpsc::unbounded_channel();
        manager.shared.actors.lock().unwrap().insert(id, tx);
        let mut actor = Actor::new(manager.shared.clone(), id, 1, rx);
        actor.stop_at_ownership = true;
        let request = SpawnRequest {
            command: command.clone(),
            conversation_id: start.conversation_id.parse().unwrap(),
            start: start.clone(),
            named: None,
            source: None,
            workdir: root.path().to_owned(),
            native: Some(NativeSpawn {
                spec: crate::supervisor::NativeGoSpec {
                    machine_id: binding.target_machine_id.parse().unwrap(),
                    restore_generation: generation,
                    go_profiles: std::collections::BTreeMap::from([(
                        binding.profile_name.clone(),
                        crate::config::NativeGoProfileConfig {
                            opencode_worker_data: false,
                            opencode_home: Some(root.path().to_owned()),
                            pi_home: None,
                            revision: binding.native_revision.clone(),
                            usage_source: binding.usage_source.clone(),
                        },
                    )]),
                },
                binding: binding.clone(),
                dispatch: dispatch.clone(),
            }),
        };
        let success = if attempt < 3 {
            let (reached, prepared) = tokio::sync::oneshot::channel();
            let (resume, wait) = tokio::sync::oneshot::channel();
            *manager.shared.native_preparation_barrier.lock().unwrap() = Some((reached, wait));
            let (result, ()) = tokio::join!(actor.spawn_sequence(request), async {
                tokio::time::timeout(Duration::from_secs(5), prepared)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(dir.join("spec.toml").exists());
                drop(link.take());
                assert!(!dispatch.permits(&command));
                resume.send(()).unwrap();
            });
            assert!(actor.retry_unprepared_native);
            result.unwrap()
        } else {
            actor.spawn_sequence(request).await.unwrap()
        };
        drop(actor);
        manager.shared.actors.lock().unwrap().remove(&id);
        admitted += usize::from(success);
        assert_eq!(success, attempt == 3 && !replace, "dispatch {attempt}");
        let checked = command.clone();
        thread
            .call(move |slot| {
                let store = open(slot)?;
                assert_eq!(store.ownership().get(id).is_some(), success);
                if attempt < 3 || success {
                    assert!(!store.command_state(&checked.command_id)?.unwrap().terminal);
                    assert_eq!(store.native_start_preparation_only(&checked), success);
                    assert_eq!(store.cj_cursor()?.last_seq, before);
                }
                Ok(())
            })
            .await
            .unwrap();
        if attempt == 2 {
            assert_eq!(pending.try_recv().unwrap(), id);
            if purge_first {
                cleanup_requested(&manager.shared, id).await.unwrap();
                assert!(
                    !dir.with_file_name(crate::exec::retired::bin_name(id, 0))
                        .exists()
                );
                assert!(
                    data.join(".retired")
                        .join(format!("{id}.preparation"))
                        .exists()
                );
            } else {
                assert!(
                    dir.with_file_name(crate::exec::retired::bin_name(id, 0))
                        .exists()
                );
            }
            if replace {
                let other = dir.with_file_name("original");
                fs::rename(&dir, &other).unwrap();
                fs::create_dir(&dir).unwrap();
                fs::copy(other.join("spec.toml"), dir.join("spec.toml")).unwrap();
                // Даже перенос файла попытки не делает новый каталог исходным.
                fs::rename(other.join(".attempt"), dir.join(".attempt")).unwrap();
                fs::write(dir.join("sentinel"), "keep").unwrap();
                age_tree(&dir);
            }
        }
        if attempt == 3 {
            sweep_runtime(&manager.shared).await.unwrap();
            if replace {
                assert_eq!(fs::read(dir.join("sentinel")).unwrap(), b"keep");
            }
            assert!(dir.join("spec.toml").exists());
            assert!(
                !dir.with_file_name(crate::exec::retired::bin_name(id, 0))
                    .exists()
            );
        }
        drop(link);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }
    let store = WorkerStore::open(&data).unwrap();
    assert_eq!(admitted, usize::from(!replace));
    if !replace {
        let record = store.ownership().get(id).unwrap();
        assert_eq!(record.phase, OwnershipPhase::Spawning as i32);
        assert!(store.native_start_matches_owner(&command, record));
    }
}
