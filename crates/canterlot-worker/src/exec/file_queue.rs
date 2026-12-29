//! При насыщении слотов очередь остаётся в inbox. Один диспетчер хранит
//! только границы непросмотренного участка, даже при повторе всей очереди.

use super::{ExecError, ExecutionManager, Kind, Shared, manager, open};
use canterlot_proto::worker::v1::Command;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

#[derive(Default)]
pub(super) struct Queue {
    pending: Option<(u64, u64)>,
    removals: HashMap<Uuid, u32>,
}

impl Shared {
    pub(super) async fn reserve_file_slot(
        self: &Arc<Self>,
        command: &Command,
    ) -> Result<Option<OwnedSemaphorePermit>, ExecError> {
        if let Ok(permit) = self.file_slots.clone().try_acquire_owned() {
            return Ok(Some(permit));
        }
        let id = command.command_id.clone();
        let attempt = command.dispatch_attempt;
        let seq = self
            .store
            .call(move |slot| {
                Ok(open(slot)?
                    .command_state(&id)?
                    .filter(|state| !state.terminal && state.attempt == attempt)
                    .and_then(|state| state.inbox_seq))
            })
            .await?;
        let Some(seq) = seq else {
            return Ok(None);
        };
        let mut queue = self.file_queue.lock().expect("file queue lock");
        if let Some((first, last)) = &mut queue.pending {
            *first = (*first).min(seq);
            *last = (*last).max(seq);
        } else {
            queue.pending = Some((seq, seq));
            self.track_task(tokio::spawn(self.clone().drain_file_queue()));
        }
        Ok(None)
    }

    async fn drain_file_queue(self: Arc<Self>) {
        let mut shutdown = self.shutdown.clone();
        loop {
            let permit = tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => return,
                permit = self.file_slots.clone().acquire_owned() => {
                    let Ok(permit) = permit else { return };
                    permit
                }
            };
            let _route = self.route_lock.lock().await;
            if *shutdown.borrow() {
                return;
            }
            let (seq, last) = {
                let mut queue = self.file_queue.lock().expect("file queue lock");
                let (seq, end) = queue.pending.take().expect("pending file command range");
                if seq < end {
                    queue.pending = Some((seq + 1, end));
                }
                (seq, seq == end)
            };
            if let Err(error) = self.dispatch_file_command(seq, permit).await {
                tracing::warn!(error_kind = ?std::mem::discriminant(&error), "file dispatch failed");
            }
            if last {
                return;
            }
        }
    }

    /// Повтор во время удаления не занимает второй слот в ожидании первого.
    /// Новую попытку подхватывает та же задача после завершения предыдущей.
    pub(super) fn launch_removal(
        self: &Arc<Self>,
        command: &Command,
        permit: OwnedSemaphorePermit,
    ) {
        let Ok(id) = Uuid::parse_str(&command.command_id) else {
            return;
        };
        let mut attempt = command.dispatch_attempt;
        let mut queue = self.file_queue.lock().expect("file queue lock");
        if let Some(active) = queue.removals.get_mut(&id) {
            *active = (*active).max(attempt);
            return;
        }
        queue.removals.insert(id, attempt);
        drop(queue);
        let shared = self.clone();
        self.track_task(tokio::spawn(async move {
            let _permit = permit;
            loop {
                // Проверяем квитанцию после захвата и слота, и ключа. Снимок
                // повтора мог устареть даже при немедленной выдаче слота.
                let current = shared
                    .store
                    .call(move |slot| Ok(open(slot)?.inbox_command(&id.to_string(), attempt)?))
                    .await;
                let result = match current {
                    Ok(Some(command)) => match &command.kind {
                        Some(Kind::RemoveWorktree(request)) => {
                            manager::remove_worktree(&shared, &command, request).await
                        }
                        Some(Kind::ForgetConversation(request)) => {
                            manager::forget_conversation(&shared, &command, request).await
                        }
                        _ => Ok(()),
                    },
                    Ok(None) => Ok(()),
                    Err(error) => Err(error.into()),
                };
                if let Err(error) = result {
                    tracing::warn!(error_kind = ?std::mem::discriminant(&error), "file operation failed");
                }
                let mut queue = shared.file_queue.lock().expect("file queue lock");
                let latest = queue.removals[&id];
                if latest == attempt || *shared.shutdown.borrow() {
                    queue.removals.remove(&id);
                    return;
                }
                attempt = latest;
            }
        }));
    }

    async fn dispatch_file_command(
        self: &Arc<Self>,
        seq: u64,
        permit: OwnedSemaphorePermit,
    ) -> Result<(), ExecError> {
        let Some(command) = self
            .store
            .call(move |slot| Ok(open(slot)?.pending_command_at(seq)?))
            .await?
        else {
            return Ok(());
        };
        match &command.kind {
            Some(Kind::RemoveWorktree(_) | Kind::ForgetConversation(_)) => {
                self.launch_removal(&command, permit);
            }
            Some(Kind::StartExecution(start)) if start.worktree.is_some() => {
                let start = start.clone();
                ExecutionManager::start(self, command, start, Some(permit)).await?;
            }
            _ => {}
        }
        Ok(())
    }
}
