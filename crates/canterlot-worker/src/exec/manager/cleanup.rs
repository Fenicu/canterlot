use super::*;
use crate::exec::retired;

async fn purge(id: Uuid, result: io::Result<Option<retired::Batch>>) -> Result<(), ExecError> {
    let result = match result {
        Ok(Some(batch)) => tokio::task::spawn_blocking(move || batch.purge())
            .await
            .map_err(|_| ExecError::Shutdown)?,
        Ok(None) => return Ok(()),
        Err(error) => Err(error),
    };
    if let Err(error) = result {
        tracing::warn!(execution_id = %id, error_kind = ?error.kind(), "execution cleanup deferred");
    }
    Ok(())
}

pub(in crate::exec) async fn cleanup_released(shared: &Arc<Shared>) -> Result<(), ExecError> {
    let (records, identity) = shared
        .store
        .call(|slot| {
            let store = open(slot)?;
            Ok((store.ownership().released(), store.data_identity))
        })
        .await?;
    for record in records {
        if *shared.shutdown.borrow() {
            break;
        }
        cleanup_one(shared, record, identity).await?;
    }
    Ok(())
}

pub(in crate::exec) async fn cleanup_requested(
    shared: &Arc<Shared>,
    id: Uuid,
) -> Result<(), ExecError> {
    let (record, identity, data) = shared
        .store
        .call(move |slot| {
            let store = open(slot)?;
            Ok((
                store.ownership().get(id).cloned(),
                store.data_identity,
                store.data_dir().to_owned(),
            ))
        })
        .await?;
    let old = tokio::task::spawn_blocking(move || match retired::root(&data, identity) {
        Ok(root) => retired::resume(root, retired::bin_name(id, 0)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    })
    .await
    .map_err(|_| ExecError::Shutdown)?;
    purge(id, old).await?;
    if let Some(record) = record.filter(|record| record.phase == OwnershipPhase::Released as i32) {
        cleanup_one(shared, record, identity).await?;
    }
    Ok(())
}

async fn cleanup_one(
    shared: &Arc<Shared>,
    record: Ownership,
    identity: (u64, u64),
) -> Result<(), ExecError> {
    let Ok(id) = Uuid::parse_str(&record.execution_id) else {
        return Ok(());
    };
    let data = shared.data_dir().await?.clone();
    let runtime = shared.runtime_dir.clone();
    maintenance::ensure_test_runtime_allowed(runtime.as_deref())?;
    let inspect = record.clone();
    let candidate = tokio::task::spawn_blocking(move || {
        retired::Candidate::inspect(&data, identity, runtime, &inspect)
    })
    .await
    .map_err(|_| ExecError::Shutdown)?;
    let candidate = match candidate {
        Ok(Some(candidate)) => candidate,
        Ok(None) => return Ok(()),
        Err(error) => return purge(id, Err(error)).await,
    };
    before_recheck(&record.execution_id).await;
    let state = shared.clone();
    let batch = shared
        .store
        .call(move |slot| {
            let store = open(slot)?;
            let actors = state.actors.lock().expect("actors lock");
            if actors.contains_key(&id)
                || store.data_identity != identity
                || store.ownership().get(id) != Some(&record)
            {
                return Ok(Ok(None));
            }
            Ok(candidate.claim(store.data_dir(), identity, &record))
        })
        .await?;
    purge(id, batch).await
}

pub(in crate::exec) async fn sweep_runtime(shared: &Arc<Shared>) -> Result<(), ExecError> {
    cleanup_released(shared).await?;
    let data_dir = shared.data_dir().await?.clone();
    let runtime_dir = shared.runtime_dir.clone();
    let spawn_timeout = shared.config.spawn_timeout;
    maintenance::ensure_test_runtime_allowed(runtime_dir.as_deref())?;
    let executions_dir = data_dir.join("executions");
    let (executions, sockets) = tokio::task::spawn_blocking(move || {
        let mut stale = maintenance::stale_executions(&data_dir, spawn_timeout, SystemTime::now())?;
        stale.retain(|entry| entry.staged || procfs::find_supervisor(&entry.dir).is_none());
        Ok::<_, io::Error>((
            stale,
            maintenance::stale_sockets(&data_dir, runtime_dir.as_deref())?,
        ))
    })
    .await
    .map_err(|_| ExecError::Shutdown)??;
    for execution in executions {
        if *shared.shutdown.borrow() {
            break;
        }
        let id = execution.id;
        before_recheck(&id.to_string()).await;
        let state = shared.clone();
        let batch = shared
            .store
            .call(move |slot| {
                let store = open(slot)?;
                let actors = state.actors.lock().expect("actors lock");
                if !execution.staged
                    && (actors.contains_key(&id) || store.ownership().get(id).is_some())
                {
                    return Ok(Ok(None));
                }
                Ok(maintenance::stage_stale(
                    &execution,
                    store.data_dir(),
                    store.data_identity,
                    state.runtime_dir.as_deref(),
                    spawn_timeout,
                    SystemTime::now(),
                ))
            })
            .await?;
        purge(id, batch).await?;
    }
    for (id, path) in sockets {
        if *shared.shutdown.borrow() {
            break;
        }
        before_recheck(&id.to_string()).await;
        let executions_dir = executions_dir.clone();
        let state = shared.clone();
        shared.store.call(move |slot| {
            let store=open(slot)?;
            let actors=state.actors.lock().expect("actors lock");
            if actors.contains_key(&id) || store.ownership().get(id).is_some()
                || store.ownership().unreleased().iter().any(|r| Path::new(&r.ipc_socket)==path) {
                return Ok(());
            }
            if let Err(error)=maintenance::remove_stale_socket(id,state.runtime_dir.as_deref(),&executions_dir) {
                tracing::warn!(execution_id=%id,error_kind=?error.kind(),"stale socket removal deferred");
            }
            Ok(())
        }).await?;
    }
    Ok(())
}

/// Уже зарегистрированный актор может встретить каталог от прерванной подготовки.
/// Отделяем его до создания нового, но только пока нет записи владения.
pub(super) async fn before_prepare(shared: &Arc<Shared>, id: Uuid) -> Result<(), ExecError> {
    let path = shared
        .data_dir()
        .await?
        .join("executions")
        .join(id.to_string());
    let Some(ino) = tokio::task::spawn_blocking(move || {
        use std::os::unix::fs::MetadataExt;
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Ok(meta) if meta.is_dir() && procfs::find_supervisor(&path).is_none() => {
                Ok(Some(meta.ino()))
            }
            _ => Err(ExecError::Verify("preparation directory")),
        }
    })
    .await
    .map_err(|_| ExecError::Shutdown)??
    else {
        return Ok(());
    };
    let runtime = shared.runtime_dir.clone();
    shared
        .store
        .call(move |slot| {
            let store = open(slot)?;
            if store.ownership().get(id).is_some() {
                return Err(WorkerError::Execution);
            }
            Ok(
                retired::root(store.data_dir(), store.data_identity).and_then(|root| {
                    retired::stale(
                        root,
                        id,
                        ino,
                        runtime.as_deref(),
                        Duration::ZERO,
                        SystemTime::now(),
                    )
                }),
            )
        })
        .await??
        .ok_or(ExecError::Verify("preparation replaced"))?;
    shared.request_cleanup(id);
    Ok(())
}
