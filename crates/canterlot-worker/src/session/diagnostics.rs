//! Метки места задаёт воркер. Сообщение и метаданные статуса приходят извне,
//! поэтому в ошибку и журнал попадают только известные причины и проверенный UUID.
use super::{
    ControlUp, DiagnosticAck, DiagnosticBatch, DiagnosticCode, JournalDiagnostics, Status, Uuid,
    WorkerError, control_up, refused_record,
};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;
mod outbox;

pub(super) fn failure(site: &'static str, error: WorkerError) -> WorkerError {
    tracing::warn!(site, error_kind = ?error.kind(), "session operation failed");
    error
}

pub(super) fn at(site: &'static str) -> impl FnOnce(WorkerError) -> WorkerError {
    move |error| failure(site, error)
}

pub(super) fn status_error(status: Status) -> WorkerError {
    let message = match status.message() {
        reason if refused_record(reason) => reason,
        reason @ ("database" | "credential_revoked" | "journal_gap" | "capability_missing"
        | "ingest_backlog") => reason,
        _ => "unclassified",
    };
    WorkerError::Hub {
        code: status.code(),
        message: message.to_owned(),
    }
}

pub(super) fn hub_error(site: &'static str) -> impl FnOnce(Status) -> WorkerError {
    move |status| {
        let correlation_id = status
            .metadata()
            .get("x-correlation-id")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| Uuid::parse_str(value).ok())
            .filter(|id| !id.is_nil());
        tracing::warn!(site, code = ?status.code(), ?correlation_id, "hub stream failed");
        status_error(status)
    }
}

// Одна очередь записи для всех соединений воркера. Отменённая задача ещё
// может завершать fsync, поэтому каждая операция заново читает файл под замком.
#[derive(Clone, Default)]
pub(super) struct Writer(Arc<Mutex<()>>);

impl Writer {
    pub fn sweeper(&self, dir: PathBuf) -> AbortOnDropHandle<()> {
        let writer = self.clone();
        AbortOnDropHandle::new(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(300));
            loop {
                tick.tick().await;
                let dir = dir.clone();
                let lock = writer.0.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _guard = lock.lock().expect("diagnostic writer lock");
                    outbox::sweep(&dir)
                })
                .await;
            }
        }))
    }
}

pub(super) struct Delivery {
    pub dir: PathBuf,
    pub journal: Uuid,
    pub restore: Uuid,
    pub connection: Uuid,
    pub writer: Writer,
    pub journals: JournalDiagnostics,
}

impl Delivery {
    pub fn start(
        self,
        tx: mpsc::Sender<ControlUp>,
        mut receipts: mpsc::Receiver<DiagnosticAck>,
    ) -> AbortOnDropHandle<()> {
        AbortOnDropHandle::new(tokio::spawn(async move {
            let mut first = true;
            let mut previous = (0, 0);
            let mut receipt: Option<DiagnosticAck> = None;
            let mut retry = Duration::from_secs(1);
            let mut last_seq = None;
            loop {
                let current = (
                    self.journals
                        .0
                        .lock()
                        .expect("journal diagnostics lock")
                        .len() as u32,
                    self.journals
                        .1
                        .lock()
                        .expect("journal diagnostics lock")
                        .len() as u32,
                );
                if first || receipt.is_some() || previous != current || last_seq.is_some() {
                    let Self {
                        ref dir,
                        journal,
                        restore,
                        connection,
                        ..
                    } = self;
                    let path = dir.clone();
                    let lock = self.writer.0.clone();
                    let ack = receipt.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        let _guard = lock.lock().expect("diagnostic writer lock");
                        let mut store = outbox::load(&path)?
                            .filter(|s| s.journal == journal && s.restore == restore)
                            .unwrap_or_else(|| outbox::Outbox::new(journal, restore));
                        store.expire();
                        if let Some(ack) = ack {
                            store.ack(connection, &ack);
                        }
                        for (code, count) in [
                            (DiagnosticCode::Connected, u32::from(first)),
                            (
                                DiagnosticCode::JournalWithheld,
                                current.0.saturating_sub(previous.0),
                            ),
                            (
                                DiagnosticCode::JournalRefused,
                                current.1.saturating_sub(previous.1),
                            ),
                        ] {
                            if count > 0 {
                                store.record(connection, code, count, crate::machine::now_ms());
                            }
                        }
                        let batch = store.prepare(connection);
                        store.publish(&path)?;
                        Ok::<_, std::io::Error>(batch)
                    })
                    .await;
                    match result {
                        Ok(Ok(batch)) => {
                            previous = current;
                            first = false;
                            receipt = None;
                            let seq = batch.as_ref().map(|b| b.seq);
                            if seq != last_seq {
                                retry = Duration::from_secs(1);
                            }
                            last_seq = seq;
                            if let Some(batch) = batch {
                                let _ = tx.try_send(ControlUp {
                                    msg: Some(control_up::Msg::DiagnosticBatch(batch)),
                                });
                            }
                        }
                        _ => tracing::warn!(
                            kind = "diagnostic_publication_failed",
                            "diagnostic snapshot not published"
                        ),
                    }
                }
                let deadline = tokio::time::Instant::now() + retry;
                loop {
                    tokio::select! {
                        biased;
                        _=tokio::time::sleep_until(deadline)=>{
                            if last_seq.is_some() || first {retry=(retry*2).min(Duration::from_secs(8));}
                            break;
                        }
                        next=receipts.recv()=>{
                            let Some(ack)=next else {return;};
                            if receipt.is_none() && Some(ack.seq)==last_seq && ack.connection_id==self.connection.to_string(){
                                receipt=Some(ack);
                                break;
                            }
                        }
                    }
                }
            }
        }))
    }
}
