//! Потерянное исполнение до выхода из `owner_lost`. Живого сопровождения нет, поэтому здесь
//! свой маленький актор: ждёт пустую группу, остаток `SJ` читает только для чтения и отдаёт
//! хабу, а итог пишет в `CJ` уже после подтверждения остатка.

use std::{
    collections::{HashSet, VecDeque},
    path::Path,
    sync::Arc,
    time::Duration,
};

use canterlot_journal::{Journal, ReadOnlyJournal};
use canterlot_proto::{
    limits::{MAX_EVENT_BATCH_BYTES, MAX_SJ_BATCH_RECORDS, check_record_batch},
    worker::{
        ipc::{Ownership, OwnershipPhase},
        v1::{
            CancelInput, Command, CompactionState, CompactionStatus, ExecutionState,
            InputAcceptanceUnconfirmed, InputCancelLost, InputCancelWon, InputDispatchDeferred,
            InputWithdrawn, JournalRecord, JournalRecords, RecordBody, WithdrawInput,
            command::Kind, record_body::Body,
        },
    },
};
use prost::Message;
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, sleep_until},
};
use uuid::Uuid;

use super::{
    ExecError, Shared, SjRelay,
    group::{self, Group},
    manager::{self, Msg, Start},
    open,
};
use crate::session::WorkerError;

const FIRST_CHECK: Duration = Duration::from_millis(250);
const MAX_CHECK: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug)]
pub(super) struct Exit {
    state: &'static str,
    outcome: &'static str,
}

impl Exit {
    pub(super) fn outcome(self) -> &'static str {
        self.outcome
    }
}

pub(super) const SUPERVISOR_DIED: Exit = Exit {
    state: "failed",
    outcome: "supervisor_died",
};
const ADMIN_RESOLVED: Exit = Exit {
    state: "failed",
    outcome: "admin_resolved",
};
pub(super) const MACHINE_REBOOTED: Exit = Exit {
    state: "stopped",
    outcome: "machine_rebooted",
};

/// Итог исполнения, остановленного вместе с контейнером: сопровождение успело закрыть свой
/// журнал и убито уже после этого.
pub(super) const MACHINE_SHUTDOWN: Exit = Exit {
    state: "stopped",
    outcome: "machine_shutdown",
};

/// Причина, с которой сопровождение закрыло свой журнал; `None`, пока журнал открыт или
/// не читается. Закрытие — всегда последняя запись.
pub(super) fn closed_reason(exec_dir: &Path) -> Option<String> {
    let journal = Journal::open_read_only(&exec_dir.join("sj")).ok()?;
    let last = journal.last_seq();
    let record = journal
        .read_from(last, MAX_EVENT_BATCH_BYTES)
        .ok()?
        .into_iter()
        .find(|record| record.seq == last)?;
    match RecordBody::decode(record.payload.as_slice()).ok()?.body? {
        Body::JournalClosed(closed) => Some(closed.reason),
        _ => None,
    }
}

struct Drain {
    journal: ReadOnlyJournal,
    journal_id: Uuid,
    confirmed: u64,
    inflight: Option<u64>,
}

struct Watch {
    shared: Arc<Shared>,
    id: Uuid,
    record: Ownership,
    rx: mpsc::UnboundedReceiver<Msg>,
    hub_rx: watch::Receiver<Option<Arc<std::collections::HashMap<Uuid, u64>>>>,
    shutdown: watch::Receiver<bool>,
    exit: Option<Exit>,
    drain: Option<Drain>,
    /// Журнал не прочитан целиком: о передачах ввода судить нельзя.
    journal_incomplete: bool,
    outbox: VecDeque<SjRelay>,
    done: bool,
}

/// Заменяет запись актора: команды исполнения идут сюда, пока выход не состоялся.
/// `false`, если наблюдатель не встал.
pub(super) fn watch(shared: &Arc<Shared>, record: Ownership, exit: Option<Exit>) -> bool {
    let Ok(id) = Uuid::parse_str(&record.execution_id) else {
        return false;
    };
    announce_journal(shared, id, &record);
    let (sender, rx) = mpsc::unbounded_channel();
    shared
        .actors
        .lock()
        .expect("actors lock")
        .insert(id, sender);
    let watch = Watch::new(shared, id, record, rx, exit);
    let task = tokio::spawn(watch.run());
    shared.tasks.lock().expect("tasks lock").push(task);
    true
}

/// Сессия хаба начинает отправку журнала с его курсора и без курсора посчитает остаток
/// разрывом, поэтому журнал объявляется сразу, ещё до рукопожатия.
fn announce_journal(shared: &Shared, id: Uuid, record: &Ownership) {
    let path = Path::new(&record.exec_dir).join("sj");
    let Ok(journal) = Journal::open_read_only(&path) else {
        return;
    };
    let (journal_id, last, acked) = (journal.id().0, journal.last_seq(), journal.acked_seq());
    // Печать переживает рестарт воркера; набор из одной сверки при старте — нет.
    // Иначе сессия приняла бы больший курсор хаба за расхождение и уронила воркер.
    if path.join("sealed").is_file() {
        shared
            .sealed_journals
            .lock()
            .expect("sealed journals lock")
            .insert(journal_id);
    }
    shared.with_info(id, |info| {
        info.sj_journal_id = Some(journal_id);
        info.last_seq = last;
        info.acked_seq = acked;
        info.lost_journal = true;
    });
}

fn terminal(command: &Command) -> (String, u32) {
    (command.command_id.clone(), command.dispatch_attempt)
}

fn read_batch(
    journal: &ReadOnlyJournal,
    journal_id: Uuid,
    from: u64,
) -> Result<Vec<JournalRecord>, ExecError> {
    let mut batch = JournalRecords {
        journal_id: journal_id.to_string(),
        records: Vec::new(),
    };
    let broken = |_| ExecError::Verify("journal");
    for record in journal
        .read_from(from, MAX_EVENT_BATCH_BYTES)
        .map_err(|_| ExecError::Verify("journal"))?
    {
        if batch.records.len() == MAX_SJ_BATCH_RECORDS {
            break;
        }
        batch.records.push(JournalRecord {
            seq: record.seq,
            body: Some(RecordBody::decode(record.payload.as_slice()).map_err(broken)?),
        });
        if check_record_batch(&batch).is_err() && batch.records.len() > 1 {
            batch.records.pop();
            break;
        }
    }
    Ok(batch.records)
}

pub(super) fn go_operation(command: &Command) -> bool {
    matches!(
        command.kind,
        Some(
            Kind::GoInput(_)
                | Kind::GoSteer(_)
                | Kind::GoNativeInput(_)
                | Kind::GoNativeSteer(_)
                | Kind::GoNativeCompact(_)
        )
    )
}

/// Итоги неотвеченных команд: сопровождения нет, и за него отвечает управляющая служба.
/// Ввод с начатой передачей и вливание получают только неопределённость: повторять их нельзя.
fn close_commands(
    commands: &[Command],
    transmitted: &HashSet<String>,
    incomplete: bool,
    outcome: &str,
) -> Vec<Body> {
    let started = |id: &str| incomplete || transmitted.contains(id);
    let mut cancelled = HashSet::new();
    let mut withdrawn = HashSet::new();
    for command in commands {
        match &command.kind {
            Some(Kind::CancelInput(CancelInput {
                target_command_id,
                target_dispatch_attempt,
            })) => {
                cancelled.insert((target_command_id.clone(), *target_dispatch_attempt));
            }
            Some(Kind::WithdrawInput(WithdrawInput {
                target_command_id,
                target_dispatch_attempt,
            })) => {
                withdrawn.insert((target_command_id.clone(), *target_dispatch_attempt));
            }
            _ => {}
        }
    }
    commands
        .iter()
        .filter(|command| {
            matches!(
                command.kind,
                Some(Kind::DeliverInput(_) | Kind::SteerInput(_))
            ) || go_operation(command)
        })
        .map(|command| {
            let key = terminal(command);
            let (command_id, dispatch_attempt) = key.clone();
            // Для сжатия без финального SJ-факта нельзя доказать отсутствие эффекта.
            if matches!(command.kind, Some(Kind::GoNativeCompact(_))) {
                return Body::CompactionStatus(CompactionStatus {
                    command_id,
                    dispatch_attempt,
                    state: CompactionState::Failed.into(),
                });
            }
            // Вливание не пишет намерения до записи в CLI: без факта оно могло дойти.
            if matches!(
                command.kind,
                Some(Kind::SteerInput(_) | Kind::GoSteer(_) | Kind::GoNativeSteer(_))
            ) {
                return Body::AcceptanceUnconfirmed(InputAcceptanceUnconfirmed {
                    command_id,
                    dispatch_attempt,
                    reason: outcome.into(),
                });
            }
            if started(&command_id) {
                if cancelled.contains(&key) {
                    return Body::CancelLost(InputCancelLost {
                        command_id,
                        dispatch_attempt,
                        reason: "transmission_started".into(),
                    });
                }
                return Body::AcceptanceUnconfirmed(InputAcceptanceUnconfirmed {
                    command_id,
                    dispatch_attempt,
                    reason: outcome.into(),
                });
            }
            if cancelled.contains(&key) {
                Body::CancelWon(InputCancelWon {
                    command_id,
                    dispatch_attempt,
                })
            } else if withdrawn.contains(&key) {
                Body::InputWithdrawn(InputWithdrawn {
                    command_id,
                    dispatch_attempt,
                })
            } else {
                Body::DispatchDeferred(InputDispatchDeferred {
                    command_id,
                    dispatch_attempt,
                    reason: "execution_stopped".into(),
                })
            }
        })
        .collect()
}

/// Закрытие пишет исход раньше квитанции. После обрыва между записями
/// повторный проход использует уже записанный исход той же попытки.
pub(super) fn settle_commands(
    store: &mut crate::store::WorkerStore,
    commands: &[Command],
    incomplete: bool,
    outcome: &str,
    defer_reason: &str,
) -> Result<(), crate::store::StoreError> {
    let mut pending = Vec::new();
    let mut transmitted = HashSet::new();
    for command in commands {
        let (id, attempt) = terminal(command);
        if store.delivery_is_closed(&id, attempt)? {
            store.mark_terminal(&id, attempt)?;
            continue;
        }
        if store
            .command_state(&id)?
            .is_some_and(|state| state.transmitted)
        {
            transmitted.insert(id);
        }
        pending.push(command.clone());
    }
    for mut fact in close_commands(&pending, &transmitted, incomplete, outcome) {
        if let Body::DispatchDeferred(deferred) = &mut fact {
            deferred.reason = defer_reason.into();
        }
        let (id, attempt) = crate::store::delivery_outcome_key(&fact)
            .expect("command closure produces a delivery outcome");
        let id = id.to_owned();
        store.append_cj_fact(fact)?;
        store.mark_terminal(&id, attempt)?;
    }
    for command in pending {
        store.mark_terminal(&command.command_id, command.dispatch_attempt)?;
    }
    Ok(())
}

#[cfg(test)]
pub(super) async fn drive_watch_handover(
    shared: &Arc<Shared>,
    record: Ownership,
    stop: Option<Command>,
    linked: Option<super::spawn::Linked>,
) -> Result<(), ExecError> {
    let (sender, rx) = mpsc::unbounded_channel();
    let id = Uuid::parse_str(&record.execution_id).map_err(|_| ExecError::Verify("id"))?;
    let generation = record.generation;
    let mut watch = Watch::new(shared, id, record, rx, None);
    shared
        .actors
        .lock()
        .expect("actors lock")
        .insert(id, sender);
    if let Some(stop) = stop {
        watch.on_command(stop).await?;
    }
    if let Some(linked) = linked {
        let resolve = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: id.to_string(),
            execution_generation: generation,
            kind: Some(Kind::ResolveOwnerLost(Default::default())),
        };
        let stored = resolve.clone();
        shared
            .store
            .call(move |slot| {
                open(slot)?.accept_command(&stored)?;
                Ok(())
            })
            .await?;
        watch.adopt(linked, resolve).await
    } else {
        watch.begin_exit(SUPERVISOR_DIED).await
    }
}

impl Watch {
    fn new(
        shared: &Arc<Shared>,
        id: Uuid,
        record: Ownership,
        rx: mpsc::UnboundedReceiver<Msg>,
        exit: Option<Exit>,
    ) -> Self {
        Self {
            shared: shared.clone(),
            id,
            record,
            rx,
            hub_rx: shared.hub.subscribe(),
            shutdown: shared.shutdown.clone(),
            exit,
            drain: None,
            journal_incomplete: false,
            outbox: VecDeque::new(),
            done: false,
        }
    }

    async fn run(mut self) {
        if let Err(error) = self.run_inner().await {
            tracing::warn!(execution_id = %self.id, error_kind = ?std::mem::discriminant(&error), "lost execution watch stopped");
            self.shared
                .actors
                .lock()
                .expect("actors lock")
                .remove(&self.id);
        }
    }

    async fn run_inner(&mut self) -> Result<(), ExecError> {
        if self.exit.is_some() {
            self.start_drain().await?;
        }
        let mut delay = FIRST_CHECK;
        let mut check_at = Instant::now();
        let relay = self.shared.relay.clone();
        while !self.done {
            tokio::select! {
                biased;
                _ = self.shutdown.changed() => return Ok(()),
                changed = self.hub_rx.changed() => {
                    if changed.is_ok() {
                        self.on_hub().await?;
                    }
                }
                message = self.rx.recv() => match message {
                    Some(Msg::NativeCommand(command, dispatch)) => {
                        if self.shared.native_receipt_current(&command, &dispatch).await? {
                            self.on_command(command).await?;
                        }
                    }
                    Some(Msg::Command(command)) => self.on_command(command).await?,
                    Some(Msg::SjAck(up_to)) => self.on_ack(up_to).await?,
                    // Запрос повтора описывает окно отправителя, а не квитанцию.
                    Some(Msg::Replay(_)) => self.restart().await?,
                    Some(_) => {}
                    None => return Ok(()),
                },
                permit = relay.reserve(), if !self.outbox.is_empty() => {
                    let permit = permit.map_err(|_| ExecError::Shutdown)?;
                    if let Some(batch) = self.outbox.pop_front() {
                        permit.send(batch);
                    }
                }
                () = sleep_until(check_at), if self.exit.is_none() => {
                    let group = group::confirmed(&self.record).await;
                    tracing::debug!(execution_id = %self.id, ?group, next_ms = delay.as_millis() as u64, "lost execution group check");
                    if group == Group::Empty {
                        self.begin_exit(SUPERVISOR_DIED).await?;
                    } else {
                        tracing::debug!(execution_id = %self.id, kind = "lost_group_not_empty", "lost execution keeps waiting");
                        check_at = Instant::now() + delay;
                        delay = (delay * 2).min(MAX_CHECK);
                    }
                }
            }
        }
        Ok(())
    }

    async fn on_command(&mut self, command: Command) -> Result<(), ExecError> {
        if matches!(command.kind, Some(Kind::ResolveOwnerLost(_))) {
            return self.resolve(command).await;
        }
        manager::answer_without_execution(&self.shared, &command).await
    }

    /// Решение владельца. Сначала проверяется, не живо ли то же сопровождение: тогда сессия
    /// возвращается целой, и завершать нечего.
    async fn resolve(&mut self, command: Command) -> Result<(), ExecError> {
        if self.exit.is_some() {
            return Ok(());
        }
        if command.execution_generation != self.record.generation {
            return self.shared.cj(vec![], vec![terminal(&command)]).await;
        }
        let started = Instant::now();
        let verified = manager::verify(&self.shared, &self.record).await;
        tracing::debug!(
            execution_id = %self.id,
            verified = verified.is_ok(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "resolve: verify of the lost supervisor"
        );
        match verified {
            Ok(linked) => return self.adopt(linked, command).await,
            Err(error) => {
                tracing::info!(execution_id = %self.id, reason = %error, "lost ownership not reclaimed");
            }
        }
        let grace = self.shared.config.supervisor.stop_grace;
        let group = group::terminate(&self.record, grace).await;
        tracing::debug!(
            execution_id = %self.id,
            ?group,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "resolve: group terminated"
        );
        tracing::info!(execution_id = %self.id, confirmed = (group == Group::Empty), kind = "owner_lost_resolved", "lost group terminated by owner");
        self.begin_exit(if group == Group::Empty {
            SUPERVISOR_DIED
        } else {
            ADMIN_RESOLVED
        })
        .await
    }

    async fn adopt(
        &mut self,
        linked: super::spawn::Linked,
        command: Command,
    ) -> Result<(), ExecError> {
        manager::reclaim_owner(&self.shared, self.id, self.record.generation).await?;
        self.shared.cj(vec![], vec![terminal(&command)]).await?;
        let id = self.id;
        let record = self
            .shared
            .store
            .call(move |store| Ok(open(store)?.ownership().get(id).cloned()))
            .await?
            .ok_or(ExecError::Store(WorkerError::Execution))?;
        tracing::info!(execution_id = %id, kind = "owner_reclaimed", "lost ownership reclaimed");
        self.shared.with_info(id, |info| {
            info.state = if record.cli_pid != 0 {
                "running".into()
            } else {
                "starting".into()
            };
            info.outcome.clear();
            info.retired = false;
            info.cj_terminal_seq = None;
            info.lost_journal = false;
        });
        manager::spawn_actor(
            &self.shared,
            id,
            Start::Reattach(Box::new((linked, record))),
        );
        self.rx.close();
        let sender = self
            .shared
            .actors
            .lock()
            .expect("actors lock")
            .get(&id)
            .cloned();
        let execution = id.to_string();
        let stored = self
            .shared
            .store
            .call(move |store| {
                Ok(open(store)?
                    .stored_commands()?
                    .into_iter()
                    .filter(|command| command.execution_id == execution)
                    .collect::<Vec<_>>())
            })
            .await?;
        if let Some(sender) = sender {
            for command in stored {
                if let Some(message) = self.shared.execution_replay_message(command) {
                    let _ = sender.send(message);
                }
            }
        }
        self.done = true;
        Ok(())
    }

    async fn begin_exit(&mut self, exit: Exit) -> Result<(), ExecError> {
        tracing::info!(execution_id = %self.id, outcome = exit.outcome, kind = "owner_lost_exit", "lost execution exits");
        self.exit = Some(exit);
        self.start_drain().await
    }

    async fn start_drain(&mut self) -> Result<(), ExecError> {
        let path = Path::new(&self.record.exec_dir).join("sj");
        let journal = match Journal::open_read_only(&path) {
            Ok(journal) => journal,
            Err(_) if !path.exists() => {
                self.journal_incomplete |= self.record.phase == OwnershipPhase::Attached as i32;
                return self.finish().await;
            }
            Err(error) => {
                tracing::warn!(execution_id = %self.id, error_kind = ?std::mem::discriminant(&error), kind = "lost_journal_unreadable", "lost supervisor journal unreadable");
                self.journal_incomplete = true;
                return self.finish().await;
            }
        };
        // Снимок кончается на последней целой записи. Если хвост оборван, запись о
        // передаче могла быть в нём: по снимку отсутствие передачи не доказывается.
        self.journal_incomplete |= journal.incomplete();
        let journal_id = journal.id().0;
        let (last, acked) = (journal.last_seq(), journal.acked_seq());
        self.shared.with_info(self.id, |info| {
            info.sj_journal_id = Some(journal_id);
            info.last_seq = last;
            info.acked_seq = acked;
            info.lost_journal = true;
        });
        self.drain = Some(Drain {
            journal,
            journal_id,
            confirmed: acked,
            inflight: None,
        });
        self.on_hub().await
    }

    /// Новая сессия хаба называет свою точку продолжения; без сессии ждём её.
    async fn on_hub(&mut self) -> Result<(), ExecError> {
        let Some(drain) = &mut self.drain else {
            return Ok(());
        };
        let Some(map) = self.hub_rx.borrow_and_update().clone() else {
            return Ok(());
        };
        // Снимок мог быть собран до объявления журнала. Очистка канала
        // при перепривязке в таком случае уничтожила и первый пакет.
        if let Some(&committed) = map.get(&drain.journal_id) {
            drain.confirmed = committed;
            self.shared.with_info(self.id, |info| {
                info.acked_seq = info.acked_seq.max(committed)
            });
        }
        self.restart().await
    }

    async fn restart(&mut self) -> Result<(), ExecError> {
        self.outbox.clear();
        let Some(drain) = &mut self.drain else {
            return Ok(());
        };
        drain.inflight = None;
        self.send_next().await
    }

    async fn on_ack(&mut self, up_to: u64) -> Result<(), ExecError> {
        let Some(drain) = &mut self.drain else {
            return Ok(());
        };
        // Data может разделить пакет. Промежуточная квитанция сохраняет
        // прогресс, но не открывает окно следующему пакету.
        if up_to > drain.confirmed && up_to <= drain.journal.last_seq() {
            drain.confirmed = up_to;
            self.shared
                .with_info(self.id, |info| info.acked_seq = info.acked_seq.max(up_to));
            if drain.inflight.is_some_and(|last| last <= up_to) {
                drain.inflight = None;
                self.send_next().await?;
            }
        }
        Ok(())
    }

    async fn send_next(&mut self) -> Result<(), ExecError> {
        let Some(drain) = &mut self.drain else {
            return Ok(());
        };
        if drain.inflight.is_some() {
            return Ok(());
        }
        let last_seq = drain.journal.last_seq();
        if drain.confirmed >= last_seq {
            return self.finish().await;
        }
        let from = (drain.confirmed + 1).max(drain.journal.first_seq());
        let records = match read_batch(&drain.journal, drain.journal_id, from) {
            Ok(records) if !records.is_empty() => records,
            _ => {
                tracing::warn!(execution_id = %self.id, kind = "lost_journal_unreadable", "lost supervisor journal unreadable");
                self.journal_incomplete = true;
                return self.finish().await;
            }
        };
        let last = records.last().map_or(from, |record| record.seq);
        drain.inflight = Some(last);
        let journal_id = drain.journal_id;
        manager::store_relayed(&self.shared, self.id, self.record.generation, &records).await?;
        self.outbox.push_back(SjRelay {
            journal_id,
            records,
        });
        Ok(())
    }

    /// Журнал отдан: итог и освобождение одной записью на хранилище. Сбой между ними лишь
    /// повторит итог, хаб примет его как уже применённый.
    async fn finish(&mut self) -> Result<(), ExecError> {
        let Some(exit) = self.exit else {
            return Ok(());
        };
        self.drain = None;
        let (id, generation, incomplete) =
            (self.id, self.record.generation, self.journal_incomplete);
        let (seq, state, record) = self
            .shared
            .store
            .call(move |store| {
                let store = open(store)?;
                if store.ownership().get(id).is_none_or(|record| {
                    record.generation != generation
                        || record.phase == OwnershipPhase::Released as i32
                }) {
                    return Err(WorkerError::Execution);
                }
                let execution = id.to_string();
                let commands: Vec<Command> = store
                    .stored_commands()?
                    .into_iter()
                    .filter(|command| {
                        command.execution_id == execution
                            && command.execution_generation == generation
                            && !matches!(command.kind, Some(Kind::GoNativeStart(_)))
                    })
                    .collect();
                settle_commands(
                    store,
                    &commands,
                    incomplete,
                    exit.outcome,
                    "execution_stopped",
                )?;
                let state = ExecutionState {
                    execution_id: execution,
                    generation,
                    state: exit.state.into(),
                    outcome: exit.outcome.into(),
                    native_conversation_id: String::new(),
                    fresh_fork: false,
                    canonical_workdir: String::new(),
                    canonical_source: String::new(),
                    interrupted_git: None,
                };
                let seq = store.append_cj_fact(Body::ExecutionState(state.clone()))?;
                store.settle_native_owner_start(id, generation)?;
                let mut record = store
                    .ownership()
                    .get(id)
                    .cloned()
                    .ok_or(WorkerError::Execution)?;
                record.phase = OwnershipPhase::Released as i32;
                record.released_reason = exit.outcome.into();
                store.update_ownership(record.clone())?;
                Ok((seq, state, record))
            })
            .await?;
        self.shared.remember_cj_states(vec![(seq, state)]);
        self.shared.remember_ownership(&record);
        self.shared.with_info(id, |info| {
            info.lost_journal = false;
            info.attached = false;
        });
        self.shared.actors.lock().expect("actors lock").remove(&id);
        self.shared.request_cleanup(id);
        self.done = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canterlot_proto::worker::v1::{DeliverInput, SteerInput};

    fn command(id: &str, kind: Kind) -> Command {
        Command {
            command_id: id.into(),
            dispatch_attempt: 1,
            kind: Some(kind),
            ..Default::default()
        }
    }

    fn deliver(id: &str) -> Command {
        command(id, Kind::DeliverInput(DeliverInput::default()))
    }

    #[test]
    fn g2_313_lost_go_commands_receive_one_outcome_each() {
        let commands = [
            deliver("ordinary"),
            command("managed", Kind::GoInput(Default::default())),
            command("native", Kind::GoNativeInput(Default::default())),
            command("managed-steer", Kind::GoSteer(Default::default())),
            command("native-steer", Kind::GoNativeSteer(Default::default())),
            command("compact", Kind::GoNativeCompact(Default::default())),
            command(
                "cancel",
                Kind::CancelInput(CancelInput {
                    target_command_id: "managed".into(),
                    target_dispatch_attempt: 1,
                }),
            ),
        ];
        let sent = HashSet::from(["native".into()]);
        let facts = close_commands(&commands, &sent, false, "supervisor_died");
        assert!(
            matches!(facts.first(), Some(Body::DispatchDeferred(f)) if f.command_id == "ordinary")
        );
        assert_eq!(facts.len(), 6);
        assert!(matches!(&facts[1], Body::CancelWon(f) if f.command_id == "managed"));
        for (fact, id) in facts[2..5]
            .iter()
            .zip(["native", "managed-steer", "native-steer"])
        {
            assert!(matches!(fact, Body::AcceptanceUnconfirmed(f) if f.command_id == id));
        }
        assert!(matches!(&facts[5], Body::CompactionStatus(f) if f.command_id == "compact"));
    }

    #[test]
    fn started_transmission_stays_undetermined_and_the_rest_returns_to_the_queue() {
        let commands = [deliver("sent"), deliver("waiting")];
        let sent = HashSet::from(["sent".to_owned()]);
        let facts = close_commands(&commands, &sent, false, "supervisor_died");
        assert!(
            matches!(&facts[0], Body::AcceptanceUnconfirmed(f) if f.command_id == "sent" && f.reason == "supervisor_died")
        );
        assert!(
            matches!(&facts[1], Body::DispatchDeferred(f) if f.command_id == "waiting" && f.reason == "execution_stopped")
        );
    }

    #[test]
    fn unread_journal_proves_no_input_stayed_on_the_machine() {
        let commands = [deliver("unknown")];
        let facts = close_commands(&commands, &HashSet::new(), true, "supervisor_died");
        assert!(matches!(&facts[0], Body::AcceptanceUnconfirmed(_)));
    }

    // Порча хранилища обрывает хвост `SJ`: запись о начатой передаче могла быть в нём,
    // и «не передано» по такому журналу не доказывается, поэтому ввод не возвращается
    // в очередь, а становится неопределённым.
    /// Печать живёт в файле, а не только в памяти прошлого запуска: после рестарта
    /// объявление потерянного журнала снова помечает его запечатанным, иначе сессия
    /// приняла бы больший курсор хаба за расхождение и уронила воркер.
    async fn omitted_snapshot(previous: u64, explicit: Option<u64>, partial: bool) {
        use crate::{exec::ExecutionManager, session_store::StoreThread, store::WorkerStore};
        use canterlot_journal::{JournalId, JournalOptions};

        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        let (sender, mut relay) = mpsc::channel(1);
        let journal_id = Uuid::now_v7();
        let end = previous + 2;
        let dir = root.path().join("exec");
        std::fs::create_dir_all(&dir).unwrap();
        let mut journal = Journal::create(
            &dir.join("sj"),
            JournalId(journal_id),
            JournalOptions::default(),
        )
        .unwrap();
        let body = RecordBody {
            body: Some(Body::BlockDelta(Default::default())),
        }
        .encode_to_vec();
        journal
            .append_batch(&vec![body.as_slice(); end as usize])
            .unwrap();
        drop(journal);

        let thread = StoreThread::new(store);
        let manager = ExecutionManager::new_with_runtime_dir(
            Default::default(),
            thread.client(),
            sender.clone(),
            Some(root.path().join("runtime")),
        );
        let shared = manager.shared();
        let snapshot = std::collections::HashMap::new();
        assert!(manager.journal_cursors().is_empty());
        manager.on_hub_session(snapshot.clone());
        let _actor = manager.test_actor(journal_id, true);
        let id = *shared.infos.lock().unwrap().keys().next().unwrap();
        let record = Ownership {
            execution_id: id.to_string(),
            generation: 1,
            phase: OwnershipPhase::Attached as i32,
            exec_dir: dir.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let saved = record.clone();
        thread
            .call(move |slot| {
                open(slot)?.update_ownership(saved)?;
                Ok(())
            })
            .await
            .unwrap();
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut watcher = Watch::new(&shared, id, record, rx, Some(SUPERVISOR_DIED));
        watcher.start_drain().await.unwrap();
        if previous != 0 {
            let first = watcher.outbox.pop_front().unwrap();
            assert_eq!(first.records.last().unwrap().seq, previous);
            watcher.on_ack(previous).await.unwrap();
        }
        let queued = watcher.outbox.pop_front().unwrap();
        assert_eq!(queued.records[0].seq, previous + 1);
        sender.send(queued).await.unwrap();
        // Между сбором курсоров и публикацией новой сессии наблюдатель
        // успел передать пакет. При перепривязке Data очищает этот канал.
        assert_eq!(relay.len(), 1);
        if partial {
            // Отправитель Data может разделить пакет наблюдателя.
            watcher.on_ack(previous + 1).await.unwrap();
            assert!(!watcher.done && watcher.outbox.is_empty());
        }
        let mut snapshot = snapshot;
        if let Some(committed) = explicit {
            snapshot.insert(journal_id, committed);
        }
        manager.reset_data_relay(&mut relay, &snapshot, true);
        assert!(relay.try_recv().is_err());
        watcher.on_hub().await.unwrap();
        if explicit != Some(end) {
            assert!(!watcher.done, "unacknowledged journal released");
            assert_eq!(watcher.outbox.len(), 1);
            let resumed = watcher.outbox.pop_front().unwrap();
            assert_eq!(
                resumed.records[0].seq,
                explicit.unwrap_or(previous + u64::from(partial)) + 1
            );
            assert_eq!(resumed.records.last().unwrap().seq, end);
            watcher.on_ack(previous).await.unwrap();
            assert!(!watcher.done && watcher.outbox.is_empty());
            watcher.on_ack(end).await.unwrap();
        }
        assert!(watcher.done);
        watcher.on_ack(end).await.unwrap();
        assert!(watcher.outbox.is_empty());
        let (phase, count) = thread
            .call(move |slot| {
                let store = open(slot)?;
                Ok((
                    store.ownership().get(id).unwrap().phase,
                    store.cj_last_seq(),
                ))
            })
            .await
            .unwrap();
        assert_eq!(phase, OwnershipPhase::Released as i32);
        assert_eq!(count, 1);
        drop(watcher);
        drop(shared);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn omitted_lost_cursor_replays_first_queued_batch() {
        omitted_snapshot(0, None, false).await;
    }

    #[tokio::test]
    async fn omitted_lost_cursor_preserves_the_previous_ack() {
        omitted_snapshot(MAX_SJ_BATCH_RECORDS as u64, None, false).await;
    }

    #[tokio::test]
    async fn omitted_lost_cursor_preserves_partial_batch_ack() {
        omitted_snapshot(0, None, true).await;
    }

    #[tokio::test]
    async fn explicit_lost_cursor_controls_partial_replay_and_release() {
        omitted_snapshot(0, Some(1), false).await;
        omitted_snapshot(0, Some(2), false).await;
    }

    #[tokio::test]
    async fn announcing_a_sealed_lost_journal_marks_it_sealed_after_a_restart() {
        use crate::{exec::ExecutionManager, session_store::StoreThread, store::WorkerStore};
        use canterlot_journal::{JournalId, JournalOptions};
        let root = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&root.path().join("store")).unwrap();
        let thread = StoreThread::new(store);
        let (relay, _rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            Default::default(),
            thread.client(),
            relay,
            Some(root.path().join("runtime")),
        );
        let execution = Uuid::now_v7();
        let exec_dir = root.path().join("executions").join(execution.to_string());
        let sj = exec_dir.join("sj");
        std::fs::create_dir_all(&sj).unwrap();
        let mut journal =
            Journal::create(&sj, JournalId(Uuid::now_v7()), JournalOptions::default()).unwrap();
        journal.append(b"one").unwrap();
        journal.seal_above(1).unwrap();
        let journal_id = journal.id().0;
        drop(journal);

        let record = Ownership {
            execution_id: execution.to_string(),
            exec_dir: exec_dir.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let shared = manager.shared();
        watch(&shared, record, None);
        assert!(
            shared
                .sealed_journals
                .lock()
                .expect("sealed journals lock")
                .contains(&journal_id)
        );
    }

    #[test]
    fn torn_tail_after_a_started_transmission_makes_delivery_undetermined() {
        use canterlot_journal::{Journal, JournalId, JournalOptions};
        use canterlot_proto::worker::v1::InputTransmissionStarted;
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::create(
            &dir.path().join("sj"),
            JournalId(Uuid::now_v7()),
            JournalOptions::default(),
        )
        .unwrap();
        journal
            .append(
                &RecordBody {
                    body: Some(Body::TransmissionStarted(InputTransmissionStarted {
                        command_id: "sent".into(),
                        dispatch_attempt: 1,
                        machine_time_ms: 1,
                    })),
                }
                .encode_to_vec(),
            )
            .unwrap();
        journal.append(b"next record").unwrap();
        drop(journal);
        let segment = dir.path().join("sj").join(format!("seg-{:020}.log", 1));
        let bytes = std::fs::read(&segment).unwrap();
        std::fs::write(&segment, &bytes[..bytes.len() - 3]).unwrap();

        let view = Journal::open_read_only(&dir.path().join("sj")).unwrap();
        assert!(view.incomplete());
        let commands = [deliver("sent")];
        let facts = close_commands(
            &commands,
            &HashSet::new(),
            view.incomplete(),
            "supervisor_died",
        );
        assert!(
            matches!(&facts[..], [Body::AcceptanceUnconfirmed(f)] if f.command_id == "sent"),
            "{facts:?}"
        );
    }

    /// Сверка `Resume` или `Seal` не возвращает признак потери: снимок после неё остаётся
    /// неполным, поэтому потерянный ввод после рестарта снова получает неопределённость,
    /// а не возвращается в очередь.
    #[test]
    fn preflight_reconciliation_keeps_a_torn_transmission_undetermined() {
        use canterlot_journal::{Journal, JournalId, JournalOptions, TruncationDecision};
        use canterlot_proto::worker::v1::InputTransmissionStarted;

        for decision in [TruncationDecision::Resume, TruncationDecision::Seal] {
            let dir = tempfile::tempdir().unwrap();
            let sj = dir.path().join("sj");
            let mut journal =
                Journal::create(&sj, JournalId(Uuid::now_v7()), JournalOptions::default()).unwrap();
            journal
                .append(
                    &RecordBody {
                        body: Some(Body::TransmissionStarted(InputTransmissionStarted {
                            command_id: "sent".into(),
                            dispatch_attempt: 1,
                            machine_time_ms: 1,
                        })),
                    }
                    .encode_to_vec(),
                )
                .unwrap();
            journal.append(b"next record").unwrap();
            drop(journal);
            let segment = sj.join(format!("seg-{:020}.log", 1));
            let bytes = std::fs::read(&segment).unwrap();
            std::fs::write(&segment, &bytes[..bytes.len() - 3]).unwrap();

            // Предполётный снимок только читает: точка обрезки — последняя целая запись.
            let view = Journal::open_read_only(&sj).unwrap();
            assert!(view.incomplete());
            let cut = view.last_seq();
            drop(view);
            canterlot_journal::resolve_truncation_at(&sj, cut, decision).unwrap();

            // Рестарт воркера: объявление потерянного журнала снова читает его с диска.
            let view = Journal::open_read_only(&sj).unwrap();
            assert!(view.incomplete(), "{decision:?}");
            let facts = close_commands(
                &[deliver("sent")],
                &HashSet::new(),
                view.incomplete(),
                "supervisor_died",
            );
            assert!(
                matches!(&facts[..], [Body::AcceptanceUnconfirmed(f)] if f.command_id == "sent"),
                "{decision:?}: {facts:?}"
            );
        }
    }

    #[test]
    fn cancel_and_withdraw_of_an_untransmitted_input_win() {
        let target = |id: &str| (id.to_owned(), 1);
        let commands = [
            deliver("cancelled"),
            deliver("withdrawn"),
            deliver("sent"),
            command(
                "c1",
                Kind::CancelInput(CancelInput {
                    target_command_id: target("cancelled").0,
                    target_dispatch_attempt: 1,
                }),
            ),
            command(
                "c2",
                Kind::WithdrawInput(WithdrawInput {
                    target_command_id: target("withdrawn").0,
                    target_dispatch_attempt: 1,
                }),
            ),
            command(
                "c3",
                Kind::CancelInput(CancelInput {
                    target_command_id: target("sent").0,
                    target_dispatch_attempt: 1,
                }),
            ),
        ];
        let sent = HashSet::from(["sent".to_owned()]);
        let facts = close_commands(&commands, &sent, false, "supervisor_died");
        assert!(matches!(&facts[0], Body::CancelWon(_)));
        assert!(matches!(&facts[1], Body::InputWithdrawn(_)));
        assert!(matches!(&facts[2], Body::CancelLost(_)));
    }

    #[test]
    fn steer_without_a_fact_is_undetermined() {
        let commands = [command("steer", Kind::SteerInput(SteerInput::default()))];
        for incomplete in [false, true] {
            let facts = close_commands(&commands, &HashSet::new(), incomplete, "supervisor_died");
            assert!(
                matches!(&facts[..], [Body::AcceptanceUnconfirmed(f)] if f.command_id == "steer" && f.reason == "supervisor_died"),
                "{facts:?}"
            );
        }
    }
}
