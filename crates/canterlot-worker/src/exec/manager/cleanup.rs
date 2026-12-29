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
    let old = tokio::task::spawn_blocking(move || retired::resume(&data, identity, id, 0))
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
    let Ok(candidate) = candidate.probe().await else {
        return Ok(());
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

async fn probe(
    shared: &Shared,
    id: Uuid,
    identity: (u64, u64),
) -> Result<retired::Checked, ExecError> {
    let runtime = shared.runtime_dir.clone();
    let data = shared.data_dir().await?.clone();
    let candidate = tokio::task::spawn_blocking(move || {
        retired::Candidate::capture(&data, identity, runtime, id)
    })
    .await
    .map_err(|_| ExecError::Shutdown)??;
    Ok(candidate.probe().await?)
}

pub(in crate::exec) async fn sweep_runtime(shared: &Arc<Shared>) -> Result<(), ExecError> {
    cleanup_released(shared).await?;
    let data_dir = shared.data_dir().await?.clone();
    let runtime_dir = shared.runtime_dir.clone();
    let spawn_timeout = shared.config.spawn_timeout;
    maintenance::ensure_test_runtime_allowed(runtime_dir.as_deref())?;
    let (identity, known) = shared
        .store
        .call(|slot| {
            let store = open(slot)?;
            Ok((store.data_identity, store.ownership().ids()))
        })
        .await?;
    let (executions, sockets) = tokio::task::spawn_blocking(move || {
        let stale = maintenance::stale_executions(&data_dir, spawn_timeout, SystemTime::now())?;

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
        let checked = if execution.staged {
            None
        } else {
            if known.contains(&id) || shared.actors.lock().expect("actors lock").contains_key(&id) {
                continue;
            }
            let Ok(checked) = probe(shared, id, identity).await else {
                continue;
            };
            Some(checked)
        };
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
                    checked,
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
        if known.contains(&id) || shared.actors.lock().expect("actors lock").contains_key(&id) {
            continue;
        }
        let Ok(checked) = probe(shared, id, identity).await else {
            continue;
        };
        before_recheck(&id.to_string()).await;
        let state = shared.clone();
        let result = shared
            .store
            .call(move |slot| {
                let store = open(slot)?;
                let actors = state.actors.lock().expect("actors lock");
                if actors.contains_key(&id)
                    || store.ownership().get(id).is_some()
                    || store
                        .ownership()
                        .unreleased()
                        .iter()
                        .any(|r| Path::new(&r.ipc_socket) == path)
                {
                    return Ok(Ok(()));
                }
                Ok(checked.remove_orphan(store.data_dir(), store.data_identity))
            })
            .await?;
        if let Err(error) = result {
            tracing::warn!(execution_id = %id, error_kind = ?error.kind(), "stale socket removal deferred");
        }
    }
    Ok(())
}

/// Уже зарегистрированный актор может встретить каталог от прерванной подготовки.
/// Отделяем его до создания нового, но только пока нет записи владения.
pub(super) async fn before_prepare(
    shared: &Arc<Shared>,
    id: Uuid,
) -> Result<(u64, u64), ExecError> {
    let identity = shared
        .store
        .call(move |slot| {
            let store = open(slot)?;
            if store.ownership().get(id).is_some() {
                return Err(WorkerError::Execution);
            }
            Ok(store.data_identity)
        })
        .await?;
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
        return Ok(identity);
    };
    let checked = probe(shared, id, identity).await?;
    shared
        .store
        .call(move |slot| {
            let store = open(slot)?;
            if store.ownership().get(id).is_some() {
                return Err(WorkerError::Execution);
            }
            Ok(checked.stale(
                store.data_dir(),
                store.data_identity,
                ino,
                Duration::ZERO,
                SystemTime::now(),
            ))
        })
        .await??
        .ok_or(ExecError::Verify("preparation replaced"))?;
    shared.request_cleanup(id);
    Ok(identity)
}
