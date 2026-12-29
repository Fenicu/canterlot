use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::Instant;

use prost::Message;

use canterlot_proto::worker::v1::{Command, JournalCursor};

#[derive(Clone, Default)]
pub struct SessionProbe {
    hold_file_operations: Arc<std::sync::atomic::AtomicBool>,
    hold_optional_replies: Arc<std::sync::atomic::AtomicBool>,
    sent: Arc<Mutex<std::collections::HashMap<u64, Instant>>>,
    sends: Arc<Mutex<Vec<Instant>>>,
    acks: Arc<Mutex<Vec<std::time::Duration>>>,
    data_attaches: Arc<AtomicU64>,
    pub(crate) native_readiness: NativeReadinessTrace,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeReadinessStage {
    ControlReceived,
    ControlSlotHeld,
    IpcSent,
    IpcNotSent,
    ReplyMatched,
    ReplyBackpressured,
    ReplyNoSpareSlot,
    ReplyControlClosed,
    ReplyQueued,
}

#[derive(Clone, Default)]
pub(crate) struct NativeReadinessTrace(Arc<Mutex<NativeReadinessState>>);

#[derive(Default)]
struct NativeReadinessState {
    hold_next: bool,
    held: Option<(
        String,
        tokio::sync::mpsc::OwnedPermit<canterlot_proto::worker::v1::ControlUp>,
    )>,
    stages: Vec<(String, NativeReadinessStage)>,
    #[cfg(all(test, feature = "test-seams"))]
    publication: Arc<tokio::sync::Notify>,
}

impl SessionProbe {
    /// Заполняем входные очереди до начала работы с файлами.
    pub fn hold_file_operations(&self, hold: bool) {
        self.hold_file_operations.store(hold, Ordering::SeqCst);
    }

    pub(crate) fn file_operations_held(&self) -> bool {
        self.hold_file_operations.load(Ordering::SeqCst)
    }

    /// Удерживаем выдачу ответов каталога, входа и настроек независимо от размера буферов транспорта.
    pub fn hold_optional_replies(&self, hold: bool) {
        self.hold_optional_replies.store(hold, Ordering::SeqCst);
    }

    pub(crate) fn optional_replies_held(&self) -> bool {
        self.hold_optional_replies.load(Ordering::SeqCst)
    }

    pub fn hold_control_slot_for_next_native_probe(&self) {
        let mut trace = self.native_readiness.0.lock().unwrap();
        assert!(!trace.hold_next && trace.held.is_none());
        trace.hold_next = true;
    }

    pub(crate) async fn native_probe_received(
        &self,
        request: &str,
        control: &tokio::sync::mpsc::Sender<canterlot_proto::worker::v1::ControlUp>,
    ) {
        self.native_readiness
            .record(request, NativeReadinessStage::ControlReceived);
        let hold = std::mem::take(&mut self.native_readiness.0.lock().unwrap().hold_next);
        if hold && let Ok(permit) = control.clone().reserve_owned().await {
            self.native_readiness.0.lock().unwrap().held = Some((request.to_owned(), permit));
            self.native_readiness
                .record(request, NativeReadinessStage::ControlSlotHeld);
        }
    }

    pub fn native_readiness_stages(&self, request: &str) -> Vec<NativeReadinessStage> {
        self.native_readiness
            .0
            .lock()
            .unwrap()
            .stages
            .iter()
            .filter_map(|(id, stage)| (id == request).then_some(*stage))
            .collect()
    }

    #[cfg(all(test, feature = "test-seams"))]
    pub(crate) async fn readiness_publication(&self, request: &str) -> NativeReadinessStage {
        let publication = self.native_readiness.0.lock().unwrap().publication.clone();
        loop {
            if let Some(stage) = self
                .native_readiness_stages(request)
                .into_iter()
                .find(|stage| stage.is_publication())
            {
                return stage;
            }
            publication.notified().await;
        }
    }

    pub(crate) fn data_attached(&self) {
        self.data_attaches.fetch_add(1, Ordering::Relaxed);
    }
    pub fn data_attaches(&self) -> u64 {
        self.data_attaches.load(Ordering::Relaxed)
    }
    pub(crate) fn sent(&self, seq: u64) {
        let at = Instant::now();
        self.sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(seq, at);
        push(
            &mut self.sends.lock().unwrap_or_else(|e| e.into_inner()),
            at,
        );
    }

    pub(crate) fn ack(&self, seq: u64) {
        if let Some(at) = self
            .sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&seq)
        {
            push(
                &mut self.acks.lock().unwrap_or_else(|e| e.into_inner()),
                at.elapsed(),
            );
        }
    }

    pub fn heartbeat_acks(&self) -> Vec<std::time::Duration> {
        self.acks.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Промежутки между отправками: стоп сеанса виден, даже если ни один heartbeat не был в полёте.
    pub fn heartbeat_gaps(&self) -> Vec<std::time::Duration> {
        self.sends
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .collect()
    }
}

impl NativeReadinessTrace {
    pub(crate) fn record(&self, request: &str, stage: NativeReadinessStage) {
        let mut trace = self.0.lock().unwrap();
        push(&mut trace.stages, (request.to_owned(), stage));
        if stage.is_publication() {
            if trace.held.as_ref().is_some_and(|(id, _)| id == request) {
                trace.held.take();
            }
            #[cfg(all(test, feature = "test-seams"))]
            trace.publication.notify_one();
        }
    }
}

impl NativeReadinessStage {
    fn is_publication(self) -> bool {
        matches!(
            self,
            Self::ReplyBackpressured
                | Self::ReplyNoSpareSlot
                | Self::ReplyControlClosed
                | Self::ReplyQueued
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandTrace {
    pub command_id: String,
    pub dispatch_attempt: u32,
    pub kind: Option<std::mem::Discriminant<canterlot_proto::worker::v1::command::Kind>>,
    pub encoded_len: usize,
}

impl From<&Command> for CommandTrace {
    fn from(command: &Command) -> Self {
        Self {
            command_id: command.command_id.clone(),
            dispatch_attempt: command.dispatch_attempt,
            kind: command.kind.as_ref().map(std::mem::discriminant),
            encoded_len: command.encoded_len(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordTrace {
    pub seq: u64,
    pub kind: Option<std::mem::Discriminant<canterlot_proto::worker::v1::record_body::Body>>,
    pub encoded_len: usize,
    pub stored_command: Option<(String, u32)>,
}

impl From<&canterlot_proto::worker::v1::JournalRecord> for RecordTrace {
    fn from(record: &canterlot_proto::worker::v1::JournalRecord) -> Self {
        let body = record.body.as_ref().and_then(|body| body.body.as_ref());
        Self {
            seq: record.seq,
            kind: body.map(std::mem::discriminant),
            encoded_len: record.encoded_len(),
            stored_command: match body {
                Some(canterlot_proto::worker::v1::record_body::Body::CommandStored(fact)) => {
                    Some((fact.command_id.clone(), fact.dispatch_attempt))
                }
                _ => None,
            },
        }
    }
}

/// Держит сопровождение перед публикацией IPC-сокета под боевым именем, пока тест не
/// создаст `fault_release` рядом с сокетом: так проверяется, что файл виден только уже
/// принимающим, а не между `bind` и `listen`.
pub async fn hold_before_socket_publish(socket: &std::path::Path) {
    if std::env::var("CANTERLOT_FAULT_HOLD_AT").as_deref() != Ok("before_socket_publish") {
        return;
    }
    let Some(parent) = socket.parent() else {
        return;
    };
    let release = parent.join("fault_release");
    while !release.exists() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

fn push<T>(history: &mut Vec<T>, entry: T) {
    if history.len() == 1024 {
        history.remove(0);
    }
    history.push(entry);
}

#[derive(Clone, Debug)]
pub struct StoreSnapshot {
    pub at: Instant,
    pub cursor: JournalCursor,
    pub inbox: Vec<CommandTrace>,
    pub cj: Vec<RecordTrace>,
    pub receipt_count: u64,
}

/// Читается только в режиме supervise при включённой feature.
pub struct SupervisorFaults {
    abort_at: Option<String>,
    hold_gate: bool,
    hold_attach: bool,
    hold_decision: bool,
    survivors: std::sync::atomic::AtomicU32,
    /// Выжившие до файла `survivors_release` в каталоге исполнения: тест сам решает,
    /// когда группа опустеет, и не гонится с раундами `stop_retry`.
    hold_survivors: bool,
    errors: std::sync::atomic::AtomicU32,
}

impl SupervisorFaults {
    pub fn from_env() -> Self {
        Self {
            abort_at: std::env::var("CANTERLOT_FAULT_ABORT_AT").ok(),
            hold_gate: std::env::var("CANTERLOT_FAULT_HOLD_AT").as_deref() == Ok("before_gate"),
            hold_attach: std::env::var("CANTERLOT_FAULT_HOLD_AT").as_deref() == Ok("before_attach"),
            hold_decision: std::env::var("CANTERLOT_FAULT_HOLD_AT").as_deref()
                == Ok("after_decision_intention"),
            errors: std::sync::atomic::AtomicU32::new(
                std::env::var("CANTERLOT_FAULT_TERMINATE_ERRORS")
                    .ok()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0),
            ),
            survivors: std::sync::atomic::AtomicU32::new(
                std::env::var("CANTERLOT_FAULT_TERMINATE_SURVIVORS")
                    .ok()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0),
            ),
            hold_survivors: std::env::var("CANTERLOT_FAULT_TERMINATE_SURVIVORS").as_deref()
                == Ok("until_release"),
        }
    }

    pub fn abort_at(&self, point: &str) {
        if self.abort_at.as_deref() == Some(point) {
            // Обрыв задуман тестом: без этого systemd-coredump машины, где идёт гейт, пишет
            // дамп на каждый такой обрыв, и владелец видит это как падение воркера.
            let _ = rustix::process::set_dumpable_behavior(
                rustix::process::DumpableBehavior::NotDumpable,
            );
            std::process::abort();
        }
    }

    pub fn will_abort(&self, point: &str) -> bool {
        self.abort_at.as_deref() == Some(point)
    }

    pub fn gate_held(&self, exec_dir: &std::path::Path) -> bool {
        self.hold_gate && !exec_dir.join("fault_release").exists()
    }
    pub fn attach_held(&self) -> bool {
        self.hold_attach
    }
    pub fn decision_held(&self) -> bool {
        self.hold_decision
    }

    pub fn take_survivor(&self, exec_dir: &std::path::Path) -> bool {
        if self.hold_survivors {
            return !exec_dir.join("survivors_release").exists();
        }
        self.survivors
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(1)
            })
            .is_ok()
    }

    pub fn take_error(&self) -> bool {
        self.errors
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(1)
            })
            .is_ok()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreAppendPoint {
    Inbox,
    Cj,
    Receipt,
    InboxAck,
    InboxCompact,
    Ownership,
}

#[derive(Clone, Default)]
pub struct StoreProbe {
    snapshots: Arc<Mutex<Vec<StoreSnapshot>>>,
    duplicates: Arc<AtomicU64>,
    scanned_inbox: Arc<AtomicU64>,
    crash: Arc<Mutex<Option<StoreAppendPoint>>>,
    hold: Arc<Mutex<Option<Held>>>,
}

struct Held {
    point: StoreAppendPoint,
    reached: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

/// Поток хранилища, остановленный сразу после записи: тест дожидается точки по сигналу,
/// делает своё и сам отпускает поток. Так проверяется порядок событий без пауз.
pub struct StoreHold {
    reached: tokio::sync::oneshot::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
}

impl StoreHold {
    pub async fn reached(&mut self) {
        (&mut self.reached)
            .await
            .expect("the store never reached the held point");
    }

    pub fn release(self) {
        let _ = self.release.send(());
    }
}

impl StoreProbe {
    pub fn crash_after(&self, point: StoreAppendPoint) {
        *self.crash.lock().unwrap_or_else(|error| error.into_inner()) = Some(point);
    }

    /// Останавливает поток хранилища после следующей записи `point`.
    pub fn hold_after(&self, point: StoreAppendPoint) -> StoreHold {
        let (reached_tx, reached) = tokio::sync::oneshot::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        *self.hold.lock().unwrap_or_else(|error| error.into_inner()) = Some(Held {
            point,
            reached: reached_tx,
            release: release_rx,
        });
        StoreHold { reached, release }
    }

    pub fn scanned_inbox_records(&self) -> u64 {
        self.scanned_inbox.load(Ordering::Relaxed)
    }

    pub(crate) fn scan_inbox(&self) {
        self.scanned_inbox.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn appended(&self, point: StoreAppendPoint) {
        let crash = *self.crash.lock().unwrap_or_else(|error| error.into_inner());
        assert_ne!(crash, Some(point), "simulated crash");
        let held = {
            let mut hold = self.hold.lock().unwrap_or_else(|error| error.into_inner());
            if hold.as_ref().is_some_and(|held| held.point == point) {
                hold.take()
            } else {
                None
            }
        };
        if let Some(held) = held {
            let _ = held.reached.send(());
            // Тест бросил ручку без `release`: поток идёт дальше.
            let _ = held.release.recv();
        }
    }

    pub fn snapshots(&self) -> Vec<StoreSnapshot> {
        self.snapshots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn duplicate_count(&self) -> u64 {
        self.duplicates.load(Ordering::Relaxed)
    }

    pub(crate) fn duplicate(&self) {
        self.duplicates.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record(&self, snapshot: StoreSnapshot) {
        push(
            &mut self
                .snapshots
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
            snapshot,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_keeps_last_1024_snapshots() {
        let probe = StoreProbe::default();
        for seq in 0..1030 {
            probe.record(StoreSnapshot {
                at: Instant::now(),
                cursor: JournalCursor {
                    last_seq: seq,
                    ..Default::default()
                },
                inbox: vec![],
                cj: vec![],
                receipt_count: seq,
            });
        }
        let snapshots = probe.snapshots();
        assert_eq!(snapshots.len(), 1024);
        assert_eq!(snapshots[0].cursor.last_seq, 6);
        assert_eq!(snapshots[1023].cursor.last_seq, 1029);
    }
}
