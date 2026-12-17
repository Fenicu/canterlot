use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use canterlot_journal::{
    Journal, JournalError, JournalId, JournalOptions, PendingTruncation, TruncationDecision,
};
use canterlot_proto::limits::{self, LimitError, MAX_MESSAGE_BYTES};
use canterlot_proto::worker::ipc::OwnershipPhase;
use canterlot_proto::worker::v1::{
    Command, CommandRejected, CommandStored, JournalCursor, JournalRecord, RecordBody, command,
    record_body,
};
use prost::Message;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::ownership::OwnershipStore;

#[derive(Debug, PartialEq, Eq)]
pub enum Accept {
    Stored {
        cj_seq: u64,
    },
    Redelivered {
        cj_seq: u64,
    },
    Duplicate,
    Stale,
    DroppedInvalidId,
    Rejected {
        cj_seq: u64,
        reason: &'static str,
    },
    /// Входящая именованная команда Go столкнулась с уже известным ID:
    /// отказ без квитанции и без изменения прежней записи.
    Collision,
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("insecure_data_dir")]
    InsecureDataDir,
    #[error("store needs to be reopened after a write failure")]
    NeedsReopen,
    #[error("store I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("journal error: {0}")]
    Journal(#[from] JournalError),
    #[error("CJ acknowledgement is beyond the journal end")]
    CjAckBeyondEnd,
    #[error("CJ is sealed; local recovery is required before connecting")]
    CjSealed,
    #[error("local journal {0} is sealed; local recovery is required")]
    LocalSealed(&'static str),
    #[error("invalid command ID: {0}")]
    InvalidCommandId(#[from] uuid::Error),
    #[error("command exceeds protocol limits: {0:?}")]
    Limits(LimitError),
    #[error("invalid CJ record: {0}")]
    Decode(#[from] prost::DecodeError),
    #[error("invalid local metadata: {0}")]
    Metadata(#[from] toml::de::Error),
    #[error("cannot encode local metadata: {0}")]
    EncodeMetadata(#[from] toml::ser::Error),
    #[error("local metadata is not UTF-8: {0}")]
    MetadataUtf8(#[from] std::str::Utf8Error),
    #[error("reader floor state is unsafe: {0}")]
    ReaderFloor(&'static str),
    #[error("reader floor transition is blocked by a rollback in progress")]
    ReaderFloorBlocked,
}

impl StoreError {
    /// Слово для `<data_dir>/fatal`: запечатанный журнал перезапуск не вылечит.
    pub fn fatal_reason(&self) -> Option<&'static str> {
        matches!(self, Self::CjSealed | Self::LocalSealed(_))
            .then_some(crate::fatal::JOURNAL_SEALED)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct ReceiptEntry {
    command_id: String,
    attempt: u32,
    class: ReceiptClass,
    #[serde(default)]
    inbox_seq: Option<u64>,
    #[serde(default)]
    terminal: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    transmitted: bool,
    #[serde(default)]
    pilot_v1: bool,
    /// Исполнение, которому принадлежала команда: по нему `ForgetConversation` находит
    /// квитанции удалённого разговора. У старых записей поля нет; тогда исполнение
    /// восстанавливается из записи inbox, пока она жива.
    #[serde(default)]
    execution_id: Option<String>,
    /// Надгробие: квитанция удалена вместе с разговором. Пока в `CJ` или inbox есть запись
    /// этой команды, надгробие не даёт сверке создать квитанцию заново; сама команда
    /// дубликатом не считается.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    forgotten: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandState {
    pub attempt: u32,
    pub class: ReceiptClass,
    pub inbox_seq: Option<u64>,
    pub terminal: bool,
    pub transmitted: bool,
    pub pilot_v1: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptClass {
    Stored,
    Rejected,
}

/// Версия прежнего барьера чтения в локальном `hub.toml` и втором свидетельстве.
const READER_FLOOR_VERSION: u32 = 2;
/// Версия барьера чтения для именованных данных Go.
const READER_FLOOR_THREE_VERSION: u32 = 3;
/// Основной барьер от старого читателя; второе свидетельство только доказывает,
/// что при пропавшем или повреждённом `hub.toml` это не чистый первый запуск.
const READER_FLOOR_WITNESS: &str = ".bound-reader-floor.toml";
/// Намерение установщика вернуть совместимый релиз; переход обязан его переждать.
const READER_ROLLBACK_INTENT: &str = ".bound-reader-rollback.toml";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum ReaderFloorLevel {
    #[default]
    Legacy,
    V2,
    V3,
}

impl ReaderFloorLevel {
    fn from_version(version: u32) -> Option<Self> {
        match version {
            READER_FLOOR_VERSION => Some(Self::V2),
            READER_FLOOR_THREE_VERSION => Some(Self::V3),
            _ => None,
        }
    }

    fn version(self) -> Option<u32> {
        match self {
            Self::Legacy => None,
            Self::V2 => Some(READER_FLOOR_VERSION),
            Self::V3 => Some(READER_FLOOR_THREE_VERSION),
        }
    }
}

#[derive(Default)]
struct HubState {
    restore_generation: Option<Uuid>,
    floor: ReaderFloorLevel,
    floor_witness_synced: Option<ReaderFloorLevel>,
}

struct LoadedHubState {
    hub: HubState,
    witness: Option<ReaderFloorLevel>,
}

#[derive(Serialize)]
struct PlainHubState {
    restore_generation: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReaderFloorWitness {
    version: u32,
}

#[cfg(any(test, feature = "test-seams"))]
thread_local! {
    static BEFORE_READER_FLOOR_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Тестовый шов: сигнал непосредственно перед фактическим захватом замка каталога.
#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
pub fn set_before_reader_floor_lock_hook(hook: impl FnOnce() + 'static) {
    BEFORE_READER_FLOOR_LOCK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(any(test, feature = "test-seams"))]
fn run_before_reader_floor_lock_hook() {
    BEFORE_READER_FLOOR_LOCK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

#[cfg(not(any(test, feature = "test-seams")))]
fn run_before_reader_floor_lock_hook() {}

pub struct WorkerStore {
    #[cfg(feature = "fault-injection")]
    probe: Option<crate::fault_injection::StoreProbe>,
    poisoned: bool,
    #[cfg(test)]
    fail_after: Option<tests::AppendPoint>,
    #[cfg(test)]
    fail_disk_full: bool,
    #[cfg(test)]
    fail_floor_witness: bool,
    #[cfg(test)]
    fail_floor_witness_after_rename: bool,
    #[cfg(test)]
    fail_floor_confirm_sync: bool,
    data_dir: PathBuf,
    cj: Journal,
    /// Конец `CJ` при открытии, до восстановления: по нему первый рукопожатие ловит
    /// потерю целого хвоста, которую чистый файл больше не показывает.
    cj_open_last_seq: u64,
    inbox: Journal,
    receipts: Journal,
    ownership: OwnershipStore,
    index: HashMap<String, ReceiptEntry>,
    /// Надгробия удалённых квитанций; живут, пока `CJ` или inbox ещё помнят команду.
    forgotten: HashMap<String, ReceiptEntry>,
    hub: HubState,
    cancelled_starts: HashSet<Uuid>,
    #[cfg(test)]
    crash_after: Option<tests::AppendPoint>,
    #[cfg(test)]
    rewrite_crash: Option<tests::RewritePoint>,
}

impl WorkerStore {
    #[cfg(test)]
    pub(crate) fn fail_next_write_with_disk_full(&mut self) {
        self.fail_after = Some(tests::AppendPoint::Inbox);
        self.fail_disk_full = true;
    }

    #[cfg(feature = "fault-injection")]
    pub fn with_probe(mut self, probe: crate::fault_injection::StoreProbe) -> Self {
        self.ownership.set_probe(Some(probe.clone()));
        self.probe = Some(probe);
        if self.record_snapshot().is_err() {
            eprintln!("fault injection: initial store snapshot failed");
        }
        self
    }

    #[cfg(feature = "fault-injection")]
    pub fn fault_snapshot(&self) -> Result<crate::fault_injection::StoreSnapshot, StoreError> {
        Ok(crate::fault_injection::StoreSnapshot {
            at: std::time::Instant::now(),
            cursor: self.cj_cursor()?,
            inbox: self
                .inbox
                .read_from(self.inbox.first_seq(), usize::MAX)?
                .into_iter()
                .map(|record| {
                    Command::decode(record.payload.as_slice())
                        .map(|command| crate::fault_injection::CommandTrace::from(&command))
                        .map_err(StoreError::from)
                })
                .collect::<Result<_, _>>()?,
            cj: self
                .cj_records_from(self.cj.first_seq(), usize::MAX)?
                .iter()
                .map(crate::fault_injection::RecordTrace::from)
                .collect(),
            receipt_count: self.receipts.last_seq(),
        })
    }

    #[cfg(feature = "fault-injection")]
    fn record_snapshot(&self) -> Result<(), StoreError> {
        if let Some(probe) = &self.probe {
            probe.record(self.fault_snapshot()?);
        }
        Ok(())
    }

    pub fn open(data_dir: &Path) -> Result<WorkerStore, StoreError> {
        Self::open_inner(
            data_dir,
            #[cfg(feature = "fault-injection")]
            None,
        )
    }

    #[cfg(feature = "fault-injection")]
    pub fn open_with_probe(
        data_dir: &Path,
        probe: crate::fault_injection::StoreProbe,
    ) -> Result<WorkerStore, StoreError> {
        Self::open_inner(data_dir, Some(probe))
    }

    fn open_inner(
        data_dir: &Path,
        #[cfg(feature = "fault-injection")] probe: Option<crate::fault_injection::StoreProbe>,
    ) -> Result<WorkerStore, StoreError> {
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(data_dir)?;
            if fs::metadata(data_dir)?.permissions().mode() & 0o077 != 0 {
                return Err(StoreError::InsecureDataDir);
            }
        }
        let cj = open_journal(&data_dir.join("cj"))?;
        if cj.is_sealed().is_some() {
            return Err(StoreError::CjSealed);
        }
        let cj_open_last_seq = cj.last_seq();
        let inbox = open_local_journal(&data_dir.join("inbox"))?;
        recover_receipts_rewrite(data_dir)?;
        let receipts = open_local_journal(&data_dir.join("receipts"))?;
        for (name, journal) in [("inbox", &inbox), ("receipts", &receipts)] {
            if journal.is_sealed().is_some() {
                return Err(StoreError::LocalSealed(name));
            }
        }
        let ownership = OwnershipStore::open(&data_dir.join("ownership"))?;
        let cancelled_starts = match fs::read_to_string(data_dir.join("cancelled_starts.toml")) {
            Ok(text) => toml::from_str::<CancelledStarts>(&text)?.executions,
            Err(error) if error.kind() == io::ErrorKind::NotFound => HashSet::new(),
            Err(error) => return Err(error.into()),
        };
        let hub = load_hub_state(data_dir)?.hub;
        let mut store = Self {
            #[cfg(feature = "fault-injection")]
            probe,
            poisoned: false,
            #[cfg(test)]
            fail_after: None,
            #[cfg(test)]
            fail_disk_full: false,
            #[cfg(test)]
            fail_floor_witness: false,
            #[cfg(test)]
            fail_floor_witness_after_rename: false,
            #[cfg(test)]
            fail_floor_confirm_sync: false,
            data_dir: data_dir.to_path_buf(),
            cj,
            cj_open_last_seq,
            inbox,
            receipts,
            ownership,
            index: HashMap::new(),
            forgotten: HashMap::new(),
            hub,
            cancelled_starts,
            #[cfg(test)]
            crash_after: tests::take_open_crash_point(),
            #[cfg(test)]
            rewrite_crash: None,
        };
        #[cfg(feature = "fault-injection")]
        store.ownership.set_probe(store.probe.clone());
        store.reconcile()?;
        Ok(store)
    }

    fn reconcile(&mut self) -> Result<(), StoreError> {
        let mut from_seq = self.receipts.first_seq();
        while from_seq <= self.receipts.last_seq() {
            for record in self.receipts.read_from(from_seq, MAX_MESSAGE_BYTES)? {
                let entry: ReceiptEntry = toml::from_str(std::str::from_utf8(&record.payload)?)?;
                self.remember_receipt(entry);
                from_seq = record.seq + 1;
            }
        }

        let legacy = self
            .index
            .values()
            .any(|entry| !entry.terminal && entry.inbox_seq.is_none());
        let highest = self
            .index
            .values()
            .filter_map(|entry| entry.inbox_seq)
            .max()
            .unwrap_or(0);
        let mut from_seq = if legacy || !self.forgotten.is_empty() {
            self.inbox.first_seq()
        } else {
            highest.saturating_add(1).max(self.inbox.first_seq())
        };
        let mut pending = Vec::new();
        let mut inbox_seqs = HashMap::new();
        let mut inbox_executions: HashMap<(String, u32), Option<String>> = HashMap::new();
        while from_seq <= self.inbox.last_seq() {
            for record in self.inbox.read_from(from_seq, MAX_MESSAGE_BYTES)? {
                from_seq = record.seq + 1;
                #[cfg(feature = "fault-injection")]
                if let Some(probe) = &self.probe {
                    probe.scan_inbox();
                }
                let cmd = Command::decode(record.payload.as_slice())?;
                let key = (receipt_id(&cmd.command_id), cmd.dispatch_attempt);
                inbox_seqs.insert(key.clone(), record.seq);
                inbox_executions.insert(key, normalized_execution_id(&cmd.execution_id));
                pending.push((record.seq, cmd));
            }
        }

        let mut facts = Vec::new();
        let mut transmitted = HashSet::new();
        let mut from_seq = self.cj.first_seq();
        while from_seq <= self.cj.last_seq() {
            for record in self.cj.read_from(from_seq, MAX_MESSAGE_BYTES)? {
                from_seq = record.seq + 1;
                match RecordBody::decode(record.payload.as_slice())?.body {
                    Some(record_body::Body::ExecutionState(fact)) => {
                        self.remember_cancelled_start(&fact)?;
                        if fact.state == "owner_lost" && record.seq <= self.cj.acked_seq() {
                            self.retire_owner_lost(&fact.execution_id, record.seq)?;
                        }
                    }
                    Some(record_body::Body::CommandStored(fact)) => facts.push((
                        receipt_id(&fact.command_id),
                        fact.dispatch_attempt,
                        ReceiptClass::Stored,
                    )),
                    Some(record_body::Body::CommandRejected(fact)) => facts.push((
                        receipt_id(&fact.command_id),
                        fact.dispatch_attempt,
                        ReceiptClass::Rejected,
                    )),
                    Some(record_body::Body::TransmissionStarted(fact)) => {
                        transmitted.insert(receipt_id(&fact.command_id));
                    }
                    _ => {}
                }
            }
        }
        let fact_ids: HashSet<String> = facts
            .iter()
            .map(|(command_id, _, _)| command_id.clone())
            .collect();
        for (command_id, attempt, class) in facts {
            if self.forgotten.contains_key(&command_id) {
                continue;
            }
            if self
                .index
                .get(&command_id)
                .is_none_or(|entry| entry.attempt < attempt)
            {
                let key = (command_id.clone(), attempt);
                let inbox_seq = if class == ReceiptClass::Stored {
                    inbox_seqs.get(&key).copied()
                } else {
                    self.index
                        .get(&command_id)
                        .and_then(|entry| entry.inbox_seq)
                };
                let was_transmitted = transmitted.contains(&command_id)
                    || self
                        .index
                        .get(&command_id)
                        .is_some_and(|entry| entry.transmitted);
                let terminal = class == ReceiptClass::Rejected;
                let pilot_v1 = self.pilot_marker(&command_id, attempt).exists();
                let execution_id = self
                    .index
                    .get(&command_id)
                    .and_then(|entry| entry.execution_id.clone())
                    .or_else(|| inbox_executions.get(&key).cloned().flatten());
                self.append_receipt(ReceiptEntry {
                    command_id,
                    attempt,
                    class,
                    inbox_seq,
                    terminal,
                    transmitted: was_transmitted,
                    pilot_v1,
                    execution_id,
                    forgotten: false,
                })?;
            }
        }
        for (inbox_seq, cmd) in pending {
            // Точка обрезки `CJ` ещё не сверена с хабом: запись стала бы новым номером
            // в потерянном диапазоне. Восстановление повторится после сверки.
            if self.cj.truncated_from().is_some() {
                break;
            }
            let command_id = receipt_id(&cmd.command_id);
            if self.forgotten.contains_key(&command_id) {
                continue;
            }
            if self
                .index
                .get(&command_id)
                .is_none_or(|entry| entry.attempt < cmd.dispatch_attempt)
            {
                self.append_stored_fact(&cmd)?;
                let pilot_v1 = self
                    .pilot_marker(&command_id, cmd.dispatch_attempt)
                    .exists();
                self.append_receipt(ReceiptEntry {
                    transmitted: transmitted.contains(&command_id),
                    pilot_v1,
                    command_id,
                    attempt: cmd.dispatch_attempt,
                    class: ReceiptClass::Stored,
                    inbox_seq: Some(inbox_seq),
                    terminal: false,
                    execution_id: normalized_execution_id(&cmd.execution_id),
                    forgotten: false,
                })?;
            } else if let Some(entry) = self.index.get(&command_id)
                && entry.attempt == cmd.dispatch_attempt
                && entry.class == ReceiptClass::Stored
                && entry.inbox_seq.is_none()
            {
                let mut entry = entry.clone();
                entry.inbox_seq = Some(inbox_seq);
                self.append_receipt(entry)?;
            }
        }
        let legacy_rejected: Vec<_> = self
            .index
            .values()
            .filter(|entry| entry.class == ReceiptClass::Rejected && !entry.terminal)
            .cloned()
            .collect();
        for mut entry in legacy_rejected {
            entry.terminal = true;
            self.append_receipt(entry)?;
        }
        for command_id in transmitted {
            self.record_transmission(&command_id)?;
        }
        let inbox_ids: HashSet<String> = inbox_seqs
            .keys()
            .map(|(command_id, _)| command_id.clone())
            .collect();
        let before = self.forgotten.len();
        self.forgotten.retain(|command_id, _| {
            fact_ids.contains(command_id) || inbox_ids.contains(command_id)
        });
        if self.forgotten.len() != before {
            // `CJ` и inbox больше не помнят эти команды: надгробия не нужны и уходят с диска.
            let survivors: Vec<ReceiptEntry> = self
                .index
                .values()
                .cloned()
                .chain(self.forgotten.values().cloned())
                .collect();
            self.rewrite_receipts(&survivors)?;
        }
        self.release_inbox()?;
        for entry in fs::read_dir(&self.data_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if name
                .to_str()
                .is_some_and(|name| name.starts_with(".pilot-") && name.ends_with(".mark"))
            {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    fn append_receipt(&mut self, entry: ReceiptEntry) -> Result<(), StoreError> {
        self.receipts.append(toml::to_string(&entry)?.as_bytes())?;
        self.append_boundary(AppendBoundary::Receipt)?;
        self.remember_receipt(entry);
        Ok(())
    }

    fn remember_receipt(&mut self, entry: ReceiptEntry) {
        if entry.forgotten {
            self.index.remove(&entry.command_id);
            self.forgotten.insert(entry.command_id.clone(), entry);
        } else {
            self.forgotten.remove(&entry.command_id);
            self.index.insert(entry.command_id.clone(), entry);
        }
    }

    /// Надгробие удалённой квитанции: команда больше не дубликат, но сверка не создаст
    /// квитанцию заново, пока `CJ` или inbox помнят её.
    fn forgotten_receipt(command_id: &str, attempt: u32) -> ReceiptEntry {
        ReceiptEntry {
            command_id: command_id.to_owned(),
            attempt,
            class: ReceiptClass::Stored,
            inbox_seq: None,
            terminal: true,
            transmitted: false,
            pilot_v1: false,
            execution_id: None,
            forgotten: true,
        }
    }

    fn ensure_open(&self) -> Result<(), StoreError> {
        if self.poisoned || self.ownership.is_poisoned() {
            Err(StoreError::NeedsReopen)
        } else {
            Ok(())
        }
    }

    pub fn cj_journal_id(&self) -> Result<Uuid, StoreError> {
        self.ensure_open()?;
        Ok(self.cj.id().0)
    }

    pub fn accept_command(&mut self, cmd: &Command) -> Result<Accept, StoreError> {
        self.accept_command_with_pilot(cmd, false)
    }

    pub fn accept_command_with_pilot(
        &mut self,
        cmd: &Command,
        pilot_v1: bool,
    ) -> Result<Accept, StoreError> {
        self.ensure_open()?;
        let Ok(id) = Uuid::parse_str(&cmd.command_id) else {
            tracing::warn!(error_kind = "invalid_command_id", "command dropped");
            return Ok(Accept::DroppedInvalidId);
        };
        let command_id = id.to_string();
        let named_go = matches!(
            cmd.kind,
            Some(command::Kind::GoStart(_) | command::Kind::GoInput(_) | command::Kind::GoSteer(_))
        );
        // Именованная команда с уже известным ID не становится ни дубликатом,
        // ни устаревшей попыткой и не переписывает прежнюю квитанцию.
        if named_go
            && (self.index.contains_key(&command_id) || self.forgotten.contains_key(&command_id))
        {
            return Ok(Accept::Collision);
        }
        let previous = self.index.get(&command_id);
        if let Some(entry) = previous
            && cmd.dispatch_attempt <= entry.attempt
        {
            #[cfg(feature = "fault-injection")]
            {
                if let Some(probe) = &self.probe {
                    probe.duplicate();
                }
                self.record_snapshot()?;
            }
            return Ok(if cmd.dispatch_attempt == entry.attempt {
                Accept::Duplicate
            } else {
                Accept::Stale
            });
        }
        let redelivered = previous.is_some();
        let reason = if previous.is_some_and(|entry| entry.transmitted) {
            Some("already_transmitted")
        } else if named_go
            || matches!(
                cmd.kind,
                Some(command::Kind::GuardedStart(_) | command::Kind::GuardedInput(_))
            )
        {
            // Защищённые и именованные команды пока не поддерживаются: отклоняются
            // ровно как неподдержанные, до inbox и независимо от привязки внутри.
            Some("unsupported_command")
        } else if limits::check_deliver_input(cmd).is_err() {
            Some("resource_limit")
        } else if cmd.kind.is_none() {
            Some("unsupported_command")
        } else {
            None
        };
        let result = if let Some(reason) = reason {
            self.reject_command(cmd, command_id, reason)
        } else {
            self.append_command(cmd, command_id, redelivered, pilot_v1)
        };
        if let Err(error) = &result
            && !matches!(error, StoreError::Journal(JournalError::Truncated { .. }))
        {
            self.poisoned = true;
        }
        #[cfg(feature = "fault-injection")]
        if result.is_ok() {
            self.record_snapshot()?;
        }
        result
    }

    fn reject_command(
        &mut self,
        cmd: &Command,
        command_id: String,
        reason: &'static str,
    ) -> Result<Accept, StoreError> {
        let cj_seq = self.cj.append(
            &RecordBody {
                body: Some(record_body::Body::CommandRejected(CommandRejected {
                    command_id: cmd.command_id.clone(),
                    dispatch_attempt: cmd.dispatch_attempt,
                    reason: reason.into(),
                })),
            }
            .encode_to_vec(),
        )?;
        self.append_boundary(AppendBoundary::Cj)?;
        let transmitted = self
            .index
            .get(&command_id)
            .is_some_and(|entry| entry.transmitted);
        let inbox_seq = self
            .index
            .get(&command_id)
            .and_then(|entry| entry.inbox_seq);
        self.append_receipt(ReceiptEntry {
            command_id,
            attempt: cmd.dispatch_attempt,
            class: ReceiptClass::Rejected,
            inbox_seq,
            terminal: true,
            transmitted,
            pilot_v1: false,
            execution_id: normalized_execution_id(&cmd.execution_id),
            forgotten: false,
        })?;
        Ok(Accept::Rejected { cj_seq, reason })
    }

    fn append_stored_fact(&mut self, cmd: &Command) -> Result<u64, StoreError> {
        let seq = self.cj.append(
            &RecordBody {
                body: Some(record_body::Body::CommandStored(CommandStored {
                    machine_time_ms: machine_time_ms(),
                    command_id: cmd.command_id.clone(),
                    dispatch_attempt: cmd.dispatch_attempt,
                })),
            }
            .encode_to_vec(),
        )?;
        self.append_boundary(AppendBoundary::Cj)?;
        Ok(seq)
    }

    fn append_command(
        &mut self,
        cmd: &Command,
        command_id: String,
        redelivered: bool,
        pilot_v1: bool,
    ) -> Result<Accept, StoreError> {
        let marker = self.pilot_marker(&command_id, cmd.dispatch_attempt);
        if pilot_v1 {
            write_private_atomic(&marker, b"")?;
        }
        let inbox_seq = self.inbox.append(&cmd.encode_to_vec())?;
        self.append_boundary(AppendBoundary::Inbox)?;
        let cj_seq = self.append_stored_fact(cmd)?;
        self.append_receipt(ReceiptEntry {
            command_id,
            attempt: cmd.dispatch_attempt,
            class: ReceiptClass::Stored,
            inbox_seq: Some(inbox_seq),
            terminal: false,
            transmitted: false,
            pilot_v1,
            execution_id: normalized_execution_id(&cmd.execution_id),
            forgotten: false,
        })?;
        if pilot_v1 {
            fs::remove_file(marker)?;
        }
        Ok(if redelivered {
            Accept::Redelivered { cj_seq }
        } else {
            Accept::Stored { cj_seq }
        })
    }

    fn pilot_marker(&self, command_id: &str, attempt: u32) -> PathBuf {
        self.data_dir
            .join(format!(".pilot-{command_id}-{attempt}.mark"))
    }

    pub fn command_state(&self, command_id: &str) -> Result<Option<CommandState>, StoreError> {
        self.ensure_open()?;
        Ok(self
            .index
            .get(&receipt_id(command_id))
            .map(|entry| CommandState {
                attempt: entry.attempt,
                class: entry.class.clone(),
                inbox_seq: entry.inbox_seq,
                terminal: entry.terminal,
                transmitted: entry.transmitted,
                pilot_v1: entry.pilot_v1,
            }))
    }

    pub(crate) fn delivery_is_closed(
        &self,
        command_id: &str,
        attempt: u32,
    ) -> Result<bool, StoreError> {
        if self
            .command_state(command_id)?
            .is_some_and(|s| s.attempt > attempt || (s.attempt == attempt && s.terminal))
        {
            return Ok(true);
        }
        let mut from = self.cj.first_seq();
        while from <= self.cj.last_seq() {
            for record in self.cj_records_from(from, MAX_MESSAGE_BYTES)? {
                from = record.seq + 1;
                let cancelled = match record.body.and_then(|b| b.body) {
                    Some(record_body::Body::CancelWon(f)) => {
                        f.command_id == command_id && f.dispatch_attempt == attempt
                    }
                    Some(record_body::Body::InputWithdrawn(f)) => {
                        f.command_id == command_id && f.dispatch_attempt == attempt
                    }
                    _ => false,
                };
                if cancelled {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub fn inbox_command(
        &self,
        command_id: &str,
        attempt: u32,
    ) -> Result<Option<Command>, StoreError> {
        self.ensure_open()?;
        let Some(entry) = self.index.get(&receipt_id(command_id)) else {
            return Ok(None);
        };
        let Some(seq) = entry.inbox_seq else {
            return Ok(None);
        };
        if entry.attempt != attempt || entry.terminal || entry.class != ReceiptClass::Stored {
            return Ok(None);
        }
        let record = self.inbox.read_from(seq, 0)?.into_iter().next();
        record
            .map(|record| Command::decode(record.payload.as_slice()).map_err(StoreError::from))
            .transpose()
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Непогашенные сохранённые команды в порядке inbox.
    pub fn stored_commands(&self) -> Result<Vec<Command>, StoreError> {
        self.ensure_open()?;
        let mut entries: Vec<u64> = self
            .index
            .values()
            .filter(|entry| !entry.terminal && entry.class == ReceiptClass::Stored)
            .filter_map(|entry| entry.inbox_seq)
            .collect();
        entries.sort_unstable();
        let mut commands = Vec::new();
        for seq in entries {
            if let Some(record) = self.inbox.read_from(seq, 0)?.into_iter().next()
                && record.seq == seq
            {
                commands.push(Command::decode(record.payload.as_slice())?);
            }
        }
        Ok(commands)
    }

    /// Факт `transmission_started` из SJ: следующие попытки команды отклоняются.
    pub fn note_transmitted(&mut self, command_id: &str) -> Result<(), StoreError> {
        self.ensure_open()?;
        let result = self.record_transmission(&receipt_id(command_id));
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    pub fn append_cj_fact(&mut self, body: record_body::Body) -> Result<u64, StoreError> {
        self.ensure_open()?;
        let result = (|| {
            let seq = self.cj.append(
                &RecordBody {
                    body: Some(body.clone()),
                }
                .encode_to_vec(),
            )?;
            self.append_boundary(AppendBoundary::Cj)?;
            if let record_body::Body::ExecutionState(fact) = &body {
                self.remember_cancelled_start(fact)?;
            }
            if let record_body::Body::TransmissionStarted(fact) = body {
                self.record_transmission(&receipt_id(&fact.command_id))?;
            }
            Ok(seq)
        })();
        if let Err(error) = &result
            && !matches!(error, StoreError::Journal(JournalError::Truncated { .. }))
        {
            // Отказ до сверки точки обрезки ожидаем: хранилище цело, и после сверки
            // запись пойдёт. Всё остальное требует переоткрытия.
            self.poisoned = true;
        }
        result
    }

    fn record_transmission(&mut self, command_id: &str) -> Result<(), StoreError> {
        if let Some(entry) = self.index.get(command_id)
            && !entry.transmitted
        {
            let mut entry = entry.clone();
            entry.transmitted = true;
            self.append_receipt(entry)?;
        }
        Ok(())
    }

    pub fn mark_terminal(&mut self, command_id: &str, attempt: u32) -> Result<(), StoreError> {
        self.ensure_open()?;
        let result = (|| {
            if let Some(entry) = self.index.get(&receipt_id(command_id))
                && entry.attempt == attempt
                && !entry.terminal
            {
                let mut entry = entry.clone();
                entry.terminal = true;
                self.append_receipt(entry)?;
            } else if !self.forgotten.contains_key(&receipt_id(command_id))
                && !self.index.contains_key(&receipt_id(command_id))
                && Uuid::parse_str(command_id).is_ok()
            {
                // Отмена может прийти раньше самого ввода; сохраняем её после compaction CJ.
                self.append_receipt(ReceiptEntry {
                    command_id: receipt_id(command_id),
                    attempt,
                    class: ReceiptClass::Stored,
                    inbox_seq: None,
                    terminal: true,
                    transmitted: false,
                    pilot_v1: false,
                    execution_id: None,
                    forgotten: false,
                })?;
            }
            self.release_inbox()
        })();
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    /// Убирает квитанции исполнений забытого разговора: из индекса и с диска, оставляя
    /// надгробия до тех пор, пока `CJ` или inbox ещё помнят команды.
    /// Квитанция самой команды забывания (`keep_command_id`) остаётся, чтобы повтор
    /// команды после потерянного подтверждения оставался дубликатом и не запускал работу
    /// заново. Старые записи без `execution_id` сопоставляются по записи inbox, пока она
    /// жива; без неё квитанция остаётся, как и раньше.
    pub fn forget_receipts(
        &mut self,
        execution_ids: &[String],
        keep_command_id: &str,
    ) -> Result<usize, StoreError> {
        self.ensure_open()?;
        if execution_ids.is_empty() {
            return Ok(0);
        }
        let wanted: HashSet<String> = execution_ids.iter().map(|id| receipt_id(id)).collect();
        let keep = receipt_id(keep_command_id);
        let mut victims = HashSet::new();
        for (command_id, entry) in &self.index {
            if command_id == &keep {
                continue;
            }
            if self
                .receipt_execution_id(entry)?
                .is_some_and(|id| wanted.contains(&id))
            {
                victims.insert(command_id.clone());
            }
        }
        if victims.is_empty() {
            return Ok(0);
        }
        let tombstones: HashMap<String, ReceiptEntry> = victims
            .iter()
            .map(|command_id| {
                let attempt = self.index[command_id].attempt;
                (
                    command_id.clone(),
                    Self::forgotten_receipt(command_id, attempt),
                )
            })
            .collect();
        let survivors: Vec<ReceiptEntry> = self
            .index
            .iter()
            .filter(|(command_id, _)| !victims.contains(*command_id))
            .map(|(_, entry)| entry.clone())
            .chain(self.forgotten.values().cloned())
            .chain(tombstones.values().cloned())
            .collect();
        let result = (|| {
            self.rewrite_receipts(&survivors)?;
            self.index
                .retain(|command_id, _| !victims.contains(command_id));
            self.forgotten.extend(tombstones);
            self.release_inbox()
        })();
        if result.is_err() {
            self.poisoned = true;
        }
        result.map(|()| victims.len())
    }

    /// Исполнение, записанное в квитанции, или найденное в её записи inbox.
    fn receipt_execution_id(&self, entry: &ReceiptEntry) -> Result<Option<String>, StoreError> {
        if let Some(execution_id) = &entry.execution_id {
            return Ok(Some(execution_id.clone()));
        }
        let Some(seq) = entry.inbox_seq else {
            return Ok(None);
        };
        if seq < self.inbox.first_seq() {
            return Ok(None);
        }
        let Some(record) = self.inbox.read_from(seq, 0)?.into_iter().next() else {
            return Ok(None);
        };
        if record.seq != seq {
            return Ok(None);
        }
        let command = Command::decode(record.payload.as_slice())?;
        if receipt_id(&command.command_id) != entry.command_id
            || command.dispatch_attempt != entry.attempt
        {
            return Ok(None);
        }
        Ok(normalized_execution_id(&command.execution_id))
    }

    /// Переписывает журнал квитанций без удалённых записей: новый журнал во временном
    /// каталоге, fsync, затем обмен каталогов. Сбой на любом шаге оставляет либо старый,
    /// либо новый журнал; незавершённый обмен дочищает [`recover_receipts_rewrite`] при
    /// открытии хранилища.
    fn rewrite_receipts(&mut self, live: &[ReceiptEntry]) -> Result<(), StoreError> {
        let staging = self.data_dir.join(RECEIPTS_REWRITE);
        let previous = self.data_dir.join(RECEIPTS_PREVIOUS);
        remove_dir_if_exists(&staging)?;
        remove_dir_if_exists(&previous)?;
        let mut journal = Journal::create(&staging, self.receipts.id(), JournalOptions::default())?;
        append_receipt_entries(&mut journal, live)?;
        drop(journal);
        #[cfg(test)]
        self.after_rewrite_step(tests::RewritePoint::BeforeRename);
        let receipts = self.data_dir.join("receipts");
        fs::rename(&receipts, &previous)?;
        sync_data_dir(&self.data_dir)?;
        #[cfg(test)]
        self.after_rewrite_step(tests::RewritePoint::AfterOldMoved);
        fs::rename(&staging, &receipts)?;
        sync_data_dir(&self.data_dir)?;
        #[cfg(test)]
        self.after_rewrite_step(tests::RewritePoint::AfterNewMoved);
        let new = open_journal(&receipts)?;
        let old = std::mem::replace(&mut self.receipts, new);
        drop(old);
        remove_dir_if_exists(&previous)?;
        sync_data_dir(&self.data_dir)?;
        Ok(())
    }

    fn release_inbox(&mut self) -> Result<(), StoreError> {
        let floor = self
            .index
            .values()
            .filter(|entry| !entry.terminal)
            .filter_map(|entry| entry.inbox_seq)
            .min()
            .map_or(self.inbox.last_seq(), |seq| seq - 1);
        self.inbox.ack(floor)?;
        self.append_boundary(AppendBoundary::InboxAck)?;
        self.inbox.compact()?;
        self.append_boundary(AppendBoundary::InboxCompact)?;
        Ok(())
    }

    pub fn ownership(&self) -> &OwnershipStore {
        &self.ownership
    }

    pub fn start_cancelled(&self, execution: Uuid) -> bool {
        self.cancelled_starts.contains(&execution)
    }

    fn remember_cancelled_start(
        &mut self,
        fact: &canterlot_proto::worker::v1::ExecutionState,
    ) -> Result<(), StoreError> {
        if fact.state == "stopped" && fact.outcome == "start_cancelled" {
            let id = Uuid::parse_str(&fact.execution_id)?;
            if self.cancelled_starts.insert(id) {
                write_private_atomic(
                    &self.data_dir.join("cancelled_starts.toml"),
                    toml::to_string(&CancelledStarts {
                        executions: self.cancelled_starts.clone(),
                    })?
                    .as_bytes(),
                )?;
            }
        }
        Ok(())
    }

    fn retire_owner_lost(&mut self, execution: &str, seq: u64) -> Result<(), StoreError> {
        if let Some(mut record) = self.ownership.get(Uuid::parse_str(execution)?).cloned()
            && record.released_reason != "owner_lost_reported"
            && record.phase != OwnershipPhase::Released as i32
            && seq > record.reclaimed_cj_seq
        {
            record.released_reason = "owner_lost_reported".into();
            self.ownership.append(record)?;
        }
        Ok(())
    }

    pub fn ownership_mut(&mut self) -> Result<&mut OwnershipStore, StoreError> {
        self.ensure_open()?;
        Ok(&mut self.ownership)
    }

    fn append_boundary(&self, point: AppendBoundary) -> Result<(), StoreError> {
        #[cfg(test)]
        {
            let test_point = match point {
                AppendBoundary::Inbox => tests::AppendPoint::Inbox,
                AppendBoundary::Cj => tests::AppendPoint::Cj,
                AppendBoundary::Receipt => tests::AppendPoint::Receipt,
                AppendBoundary::InboxAck => tests::AppendPoint::InboxAck,
                AppendBoundary::InboxCompact => tests::AppendPoint::InboxCompact,
            };
            self.after_append(test_point);
            if self.fail_after == Some(test_point) {
                let error = if self.fail_disk_full {
                    io::Error::from_raw_os_error(rustix::io::Errno::NOSPC.raw_os_error())
                } else {
                    io::Error::other("injected write failure")
                };
                return Err(error.into());
            }
        }
        #[cfg(feature = "fault-injection")]
        if let Some(probe) = &self.probe {
            use crate::fault_injection::StoreAppendPoint;
            probe.appended(match point {
                AppendBoundary::Inbox => StoreAppendPoint::Inbox,
                AppendBoundary::Cj => StoreAppendPoint::Cj,
                AppendBoundary::Receipt => StoreAppendPoint::Receipt,
                AppendBoundary::InboxAck => StoreAppendPoint::InboxAck,
                AppendBoundary::InboxCompact => StoreAppendPoint::InboxCompact,
            });
        }
        let _ = point;
        Ok(())
    }

    pub fn peek_next_unacknowledged(
        &self,
        journal_id: Uuid,
    ) -> Result<Option<RecordBody>, StoreError> {
        self.ensure_open()?;
        if journal_id == self.cj_journal_id()? {
            return Ok(self
                .cj_records_from(self.cj.acked_seq().saturating_add(1), 0)?
                .into_iter()
                .next()
                .and_then(|r| r.body));
        }
        let record = self
            .ownership
            .live()
            .into_iter()
            .find(|r| r.sj_journal_id == journal_id.to_string());
        let Some(record) = record else {
            return Ok(None);
        };
        peek_sj_head(&PathBuf::from(&record.exec_dir).join("sj"), journal_id)
    }

    pub fn journal_next_requires_pilot(&self, journal_id: Uuid) -> Result<bool, StoreError> {
        Ok(self
            .peek_next_unacknowledged(journal_id)?
            .as_ref()
            .is_some_and(requires_pilot))
    }

    /// Последний номер журнала управления, без проверки открытости: только для сравнения.
    pub fn cj_last_seq(&self) -> u64 {
        self.cj.last_seq()
    }

    pub fn cj_cursor(&self) -> Result<JournalCursor, StoreError> {
        self.ensure_open()?;
        Ok(JournalCursor {
            journal_id: self.cj_journal_id()?.to_string(),
            first_stored_seq: self.cj.first_seq(),
            last_seq: self.cj.last_seq(),
            acked_seq_known_to_worker: self.cj.acked_seq(),
        })
    }

    /// Точка обрезки `CJ`, ещё не сверенная с курсором хаба. Пока она есть, журнал
    /// не пишет: новый номер мог бы лечь в уже закоммиченный хабом диапазон. Значение
    /// берётся из открытого журнала: он уже ограничил точку концом файла, а повторное
    /// чтение маркера вернуло бы неограниченную.
    pub fn cj_pending_truncation(&self) -> Result<Option<PendingTruncation>, StoreError> {
        self.ensure_open()?;
        Ok(self
            .cj
            .truncated_from()
            .map(|last_intact_seq| PendingTruncation {
                journal_id: self.cj.id(),
                first_stored_seq: self.cj.first_seq(),
                last_intact_seq,
                acked_seq: self.cj.acked_seq(),
            }))
    }

    /// Конец `CJ` при открытии, до восстановления: целый хвост, потерянный без маркера,
    /// виден только в сравнении с курсором хаба.
    pub fn cj_open_last_seq(&self) -> u64 {
        self.cj_open_last_seq
    }

    /// Решение сверки точки обрезки `CJ`: продолжить нумерацию или запечатать журнал.
    /// Точка обрезки нужна и чистому журналу: маркера у него нет, а хаб мог уйти выше
    /// его конца. После продолжения восстановление, отложенное открытием, повторяется.
    pub fn resolve_cj_truncation(
        &mut self,
        decision: TruncationDecision,
        last_intact_seq: u64,
    ) -> Result<(), StoreError> {
        self.ensure_open()?;
        if self.cj.truncated_from().is_some() {
            self.cj.resolve_truncation(decision)?;
        } else if decision == TruncationDecision::Seal {
            self.cj.seal_above(last_intact_seq)?;
        }
        if decision == TruncationDecision::Resume {
            self.reconcile()?;
        }
        Ok(())
    }

    pub fn cj_records_from(
        &self,
        from_seq: u64,
        max_bytes: usize,
    ) -> Result<Vec<JournalRecord>, StoreError> {
        self.ensure_open()?;
        self.cj
            .read_from(from_seq, max_bytes)?
            .into_iter()
            .map(|record| {
                Ok(JournalRecord {
                    seq: record.seq,
                    body: Some(RecordBody::decode(record.payload.as_slice())?),
                })
            })
            .collect()
    }

    pub fn on_cj_ack(&mut self, up_to: u64) -> Result<(), StoreError> {
        self.ensure_open()?;
        // Подтверждение за концом журнала — ошибка протокола, а не порча диска:
        // журнал не трогаем и не закрываем хранилище.
        if up_to > self.cj.last_seq() {
            return Err(StoreError::CjAckBeyondEnd);
        }
        let result = (|| {
            self.cj.ack(up_to)?;
            let mut next = self.cj.first_seq();
            while next <= up_to {
                let records = self.cj_records_from(next, MAX_MESSAGE_BYTES)?;
                if records.is_empty() {
                    break;
                }
                for record in records {
                    next = record.seq + 1;
                    if record.seq > up_to {
                        break;
                    }
                    if let Some(record_body::Body::ExecutionState(fact)) =
                        record.body.and_then(|body| body.body)
                        && fact.state == "owner_lost"
                    {
                        self.retire_owner_lost(&fact.execution_id, record.seq)?;
                    }
                }
            }
            self.cj.compact()?;
            Ok(())
        })();
        if result.is_err() {
            self.poisoned = true;
        }
        #[cfg(feature = "fault-injection")]
        if result.is_ok() {
            self.record_snapshot()?;
        }
        result
    }

    pub fn restore_generation(&self) -> Result<Option<Uuid>, StoreError> {
        self.ensure_open()?;
        Ok(self.hub.restore_generation)
    }

    pub fn set_restore_generation(&mut self, g: Uuid) -> Result<(), StoreError> {
        self.ensure_open()?;
        let result = self.write_restore_generation(g);
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    fn lock_data_dir(&self) -> Result<File, StoreError> {
        let dir = File::open(&self.data_dir)?;
        run_before_reader_floor_lock_hook();
        rustix::fs::flock(&dir, rustix::fs::FlockOperation::LockExclusive)
            .map_err(io::Error::from)?;
        Ok(dir)
    }

    fn check_disk_transition(&self, disk: &HubState) -> Result<(), StoreError> {
        if disk.restore_generation != self.hub.restore_generation {
            return Err(StoreError::ReaderFloor(
                "restore generation changed on disk",
            ));
        }
        if disk.floor < self.hub.floor {
            return Err(StoreError::ReaderFloor(
                if disk.floor == ReaderFloorLevel::Legacy {
                    "reader floor metadata disappeared"
                } else {
                    "reader floor metadata regressed on disk"
                },
            ));
        }
        Ok(())
    }

    fn write_restore_generation(&mut self, g: Uuid) -> Result<(), StoreError> {
        let _lock = self.lock_data_dir()?;
        let disk = load_hub_state(&self.data_dir)?;
        self.check_disk_transition(&disk.hub)?;
        let effective = disk.hub.floor.max(self.hub.floor);
        if effective == ReaderFloorLevel::Legacy {
            let hub = PlainHubState {
                restore_generation: Some(g),
            };
            let bytes = toml::to_string(&hub)?;
            self.write_atomic_metadata(
                "hub",
                &self.data_dir.join("hub.toml"),
                bytes.as_bytes(),
                false,
            )?;
            self.hub = HubState {
                restore_generation: Some(g),
                floor: ReaderFloorLevel::Legacy,
                floor_witness_synced: None,
            };
            return Ok(());
        }
        self.write_versioned_hub(g, effective)?;
        if disk.witness != Some(effective) {
            self.write_reader_floor_witness(effective)?;
        } else {
            self.hub.floor_witness_synced = Some(effective);
        }
        self.hub = HubState {
            restore_generation: Some(g),
            floor: effective,
            floor_witness_synced: Some(effective),
        };
        Ok(())
    }

    /// Единая точка первого долговечного перехода: вызывается перед новым
    /// необратимым действием, но не при обычном запуске и не для старых команд.
    pub fn ensure_bound_reader_floor(&mut self) -> Result<(), StoreError> {
        self.ensure_open()?;
        let result = self.ensure_bound_reader_floor_inner();
        if let Err(error) = &result
            && !matches!(error, StoreError::ReaderFloorBlocked)
        {
            self.poisoned = true;
        }
        result
    }

    fn ensure_bound_reader_floor_inner(&mut self) -> Result<(), StoreError> {
        let _lock = self.lock_data_dir()?;
        match fs::symlink_metadata(self.data_dir.join(READER_ROLLBACK_INTENT)) {
            Ok(_) => return Err(StoreError::ReaderFloorBlocked),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let disk = load_hub_state(&self.data_dir)?;
        self.check_disk_transition(&disk.hub)?;
        let effective = disk.hub.floor.max(self.hub.floor);
        if effective == ReaderFloorLevel::Legacy {
            let Some(generation) = self.hub.restore_generation else {
                return Err(StoreError::ReaderFloor(
                    "restore generation is not established",
                ));
            };
            // Основной барьер пишется первым: даже обрыв до свидетельства оставляет
            // старый читатель без разбора нового `hub.toml`. Обычный переход даёт
            // только вторую версию; третья появляется лишь из уже durable primary.
            self.write_versioned_hub(generation, ReaderFloorLevel::V2)?;
            self.write_reader_floor_witness(ReaderFloorLevel::V2)?;
            self.hub = HubState {
                restore_generation: Some(generation),
                floor: ReaderFloorLevel::V2,
                floor_witness_synced: Some(ReaderFloorLevel::V2),
            };
            return Ok(());
        }
        if disk.witness != Some(effective) {
            self.write_reader_floor_witness(effective)?;
        } else if self.hub.floor_witness_synced != Some(effective) {
            #[cfg(test)]
            if self.fail_floor_confirm_sync {
                return Err(StoreError::ReaderFloor(
                    "injected witness sync confirmation failure",
                ));
            }
            sync_data_dir(&self.data_dir)?;
        }
        self.hub = HubState {
            restore_generation: self.hub.restore_generation,
            floor: effective,
            floor_witness_synced: Some(effective),
        };
        Ok(())
    }

    fn write_versioned_hub(
        &self,
        generation: Uuid,
        floor: ReaderFloorLevel,
    ) -> Result<(), StoreError> {
        let version = floor.version().ok_or(StoreError::ReaderFloor(
            "legacy metadata has no floor version",
        ))?;
        let bytes =
            format!("restore_generation = {{ version = {version}, uuid = \"{generation}\" }}\n");
        self.write_atomic_metadata(
            "hub",
            &self.data_dir.join("hub.toml"),
            bytes.as_bytes(),
            false,
        )
    }

    fn write_reader_floor_witness(&mut self, floor: ReaderFloorLevel) -> Result<(), StoreError> {
        #[cfg(test)]
        if self.fail_floor_witness {
            return Err(StoreError::ReaderFloor("injected witness write failure"));
        }
        let version = floor.version().ok_or(StoreError::ReaderFloor(
            "legacy metadata has no floor witness version",
        ))?;
        let bytes = format!("version = {version}\n");
        #[cfg(test)]
        let fail_after_rename = self.fail_floor_witness_after_rename;
        #[cfg(not(test))]
        let fail_after_rename = false;
        self.write_atomic_metadata(
            "floor",
            &self.data_dir.join(READER_FLOOR_WITNESS),
            bytes.as_bytes(),
            fail_after_rename,
        )?;
        self.hub.floor_witness_synced = Some(floor);
        Ok(())
    }

    fn write_atomic_metadata(
        &self,
        prefix: &str,
        target: &Path,
        bytes: &[u8],
        fail_after_rename: bool,
    ) -> Result<(), StoreError> {
        use std::os::unix::fs::OpenOptionsExt;
        let temporary = self
            .data_dir
            .join(format!(".{prefix}-{}.tmp", Uuid::now_v7()));
        let result = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .mode(0o600)
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, target)?;
            if fail_after_rename {
                return Err(io::Error::other("injected post-rename sync failure"));
            }
            sync_data_dir(&self.data_dir)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result.map_err(StoreError::from)
    }
}

fn load_hub_state(data_dir: &Path) -> Result<LoadedHubState, StoreError> {
    let hub_text = match fs::read_to_string(data_dir.join("hub.toml")) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let witness_text = match fs::read_to_string(data_dir.join(READER_FLOOR_WITNESS)) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let hub = match hub_text.as_deref() {
        Some(text) => Some(parse_hub_file(text)?),
        None => None,
    };
    let witness = match witness_text.as_deref() {
        Some(text) => {
            let witness: ReaderFloorWitness = toml::from_str(text)?;
            Some(
                ReaderFloorLevel::from_version(witness.version)
                    .ok_or(StoreError::ReaderFloor("unsupported reader floor witness"))?,
            )
        }
        None => None,
    };
    let hub = match (hub, witness) {
        (None, None) => HubState::default(),
        (Some((_, ReaderFloorLevel::Legacy)), Some(_)) => {
            return Err(StoreError::ReaderFloor(
                "reader floor witness contradicts plain generation",
            ));
        }
        (Some((generation, ReaderFloorLevel::Legacy)), None) => HubState {
            restore_generation: generation,
            floor: ReaderFloorLevel::Legacy,
            floor_witness_synced: None,
        },
        (Some((_, ReaderFloorLevel::V2)), Some(ReaderFloorLevel::V3)) => {
            return Err(StoreError::ReaderFloor(
                "reader floor witness contradicts lower primary",
            ));
        }
        (Some((generation, floor)), _) => HubState {
            restore_generation: generation,
            floor,
            floor_witness_synced: None,
        },
        (None, Some(_)) => {
            return Err(StoreError::ReaderFloor(
                "reader floor witness exists without hub metadata",
            ));
        }
    };
    Ok(LoadedHubState { hub, witness })
}

fn parse_hub_file(text: &str) -> Result<(Option<Uuid>, ReaderFloorLevel), StoreError> {
    let table: toml::Table = toml::from_str(text)?;
    match table.get("restore_generation") {
        None => Ok((None, ReaderFloorLevel::Legacy)),
        Some(toml::Value::String(generation)) => {
            let generation = generation
                .parse::<Uuid>()
                .map_err(|_| StoreError::ReaderFloor("invalid restore generation UUID"))?;
            Ok((Some(generation), ReaderFloorLevel::Legacy))
        }
        Some(toml::Value::Table(generation)) => {
            if generation.len() != 2 {
                return Err(StoreError::ReaderFloor(
                    "versioned restore generation has unexpected fields",
                ));
            }
            let version = generation
                .get("version")
                .and_then(toml::Value::as_integer)
                .ok_or(StoreError::ReaderFloor(
                    "versioned restore generation has no version",
                ))?;
            let floor = u32::try_from(version)
                .ok()
                .and_then(ReaderFloorLevel::from_version)
                .ok_or(StoreError::ReaderFloor(
                    "unsupported restore generation version",
                ))?;
            let uuid = generation.get("uuid").and_then(toml::Value::as_str).ok_or(
                StoreError::ReaderFloor("versioned restore generation has no uuid"),
            )?;
            let uuid = uuid
                .parse::<Uuid>()
                .map_err(|_| StoreError::ReaderFloor("invalid restore generation UUID"))?;
            Ok((Some(uuid), floor))
        }
        Some(_) => Err(StoreError::ReaderFloor(
            "restore generation must be a string or table",
        )),
    }
}

/// Пачка записей при перезаписи квитанций: заметно меньше сегмента журнала, чтобы
/// перезапись не плодила лишние сегменты и не держала в памяти весь новый журнал.
const RECEIPTS_BATCH_BYTES: usize = 256 * 1024;
/// Предел числа записей в пачке: даже мелкие квитанции не собираются без границы.
const RECEIPTS_BATCH_RECORDS: usize = 1024;

/// Заполняет новый журнал квитанций в прежнем порядке: по `command_id`, с тем же
/// представлением записей. Сортировка нужна и проверкам, и восстановлению: номер
/// записи на диске не обязан совпадать с порядком индекса в памяти.
fn append_receipt_entries(journal: &mut Journal, live: &[ReceiptEntry]) -> Result<(), StoreError> {
    let mut entries: Vec<&ReceiptEntry> = live.iter().collect();
    entries.sort_by(|left, right| left.command_id.cmp(&right.command_id));
    let mut batch: Vec<Vec<u8>> = Vec::new();
    let mut bytes = 0usize;
    for entry in entries {
        let payload = toml::to_string(entry)?.into_bytes();
        if !batch.is_empty()
            && (bytes + payload.len() > RECEIPTS_BATCH_BYTES
                || batch.len() >= RECEIPTS_BATCH_RECORDS)
        {
            append_receipt_batch(journal, &mut batch)?;
            bytes = 0;
        }
        bytes += payload.len();
        batch.push(payload);
    }
    append_receipt_batch(journal, &mut batch)
}

/// Пишет накопленную пачку одной синхронизацией журнала. Пустую пачку не пишет:
/// `append_batch` отвергает пустой список.
fn append_receipt_batch(journal: &mut Journal, batch: &mut Vec<Vec<u8>>) -> Result<(), StoreError> {
    if batch.is_empty() {
        return Ok(());
    }
    let payloads: Vec<&[u8]> = batch.iter().map(Vec::as_slice).collect();
    journal.append_batch(&payloads)?;
    batch.clear();
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct CancelledStarts {
    executions: HashSet<Uuid>,
}

pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    use std::os::unix::fs::OpenOptionsExt;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing parent"))?;
    let temporary = parent.join(format!(".snapshot-{}.tmp", Uuid::now_v7()));
    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .mode(0o600)
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        File::open(parent)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    Ok(result?)
}

fn machine_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn receipt_id(raw: &str) -> String {
    Uuid::parse_str(raw).map_or_else(|_| raw.to_owned(), |id| id.to_string())
}

/// Пустое `execution_id` — команда уровня машины, ей нечего забывать вместе с разговором.
fn normalized_execution_id(raw: &str) -> Option<String> {
    (!raw.is_empty()).then(|| receipt_id(raw))
}

/// Каталоги обмена журнала квитанций; имена постоянные, чтобы открытие дочистило сбой.
const RECEIPTS_REWRITE: &str = "receipts.rewrite";
const RECEIPTS_PREVIOUS: &str = "receipts.previous";

/// Дочищает незавершённую перезапись журнала квитанций.
///
/// Сбой до первого `rename` оставляет старый журнал и временный каталог. Сбой между
/// `rename`‑ами оставляет оба журнала без `receipts`: новый уже дописан, поэтому он и
/// выбирается. Сбой после второго `rename` оставляет новый журнал и старый каталог.
fn recover_receipts_rewrite(data_dir: &Path) -> Result<(), StoreError> {
    let receipts = data_dir.join("receipts");
    let staging = data_dir.join(RECEIPTS_REWRITE);
    let previous = data_dir.join(RECEIPTS_PREVIOUS);
    if receipts.try_exists()? {
        remove_dir_if_exists(&staging)?;
        remove_dir_if_exists(&previous)?;
    } else if staging.try_exists()? {
        fs::rename(&staging, &receipts)?;
        sync_data_dir(data_dir)?;
        remove_dir_if_exists(&previous)?;
    } else if previous.try_exists()? {
        fs::rename(&previous, &receipts)?;
        sync_data_dir(data_dir)?;
    }
    Ok(())
}

fn remove_dir_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn sync_data_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

pub(crate) fn open_journal(path: &Path) -> Result<Journal, StoreError> {
    let options = JournalOptions::default();
    if path.join("header").try_exists()? {
        let (journal, report) = Journal::open(path, options)?;
        if let Some(tail) = report.corrupted_tail {
            // Оборванный хвост (незавершённый append) журнал пережил и продолжает;
            // запечатанный журнал вызывающий код откроет ошибкой.
            tracing::warn!(
                kind = "journal_tail_corrupted",
                journal = %path.file_name().unwrap_or_default().to_string_lossy(),
                journal_id = %journal.id().0,
                from_seq = tail.from_seq,
                bytes = tail.bytes,
                sealed = journal.is_sealed().is_some(),
                "journal tail was moved to quarantine"
            );
        }
        Ok(journal)
    } else {
        Ok(Journal::create(path, JournalId(Uuid::now_v7()), options)?)
    }
}

/// Журнал без получателя на хабе (inbox, квитанции, принадлежность): потерянный хвост
/// продолжается с той же нумерации, как и раньше. Сверять его не с кем, а записи этого
/// журнала не уходят в сеть.
pub(crate) fn open_local_journal(path: &Path) -> Result<Journal, StoreError> {
    let mut journal = open_journal(path)?;
    if journal.truncated_from().is_some() {
        tracing::warn!(
            kind = "journal_truncation_resumed",
            journal = %path.file_name().unwrap_or_default().to_string_lossy(),
            last_intact_seq = journal.truncated_from().unwrap_or_default(),
            "local journal continues after a lost tail"
        );
        journal.resolve_truncation(TruncationDecision::Resume)?;
    }
    Ok(journal)
}

#[derive(Clone, Copy)]
enum AppendBoundary {
    Inbox,
    Cj,
    Receipt,
    InboxAck,
    InboxCompact,
}

#[cfg(test)]
mod tests;

/// Факты задач на месте уходят только на соединение с `jobs_inplace_v1`: хаб без неё
/// отказал бы всей партии на незнакомой записи.
pub(crate) fn requires_jobs(record: &RecordBody) -> bool {
    matches!(
        &record.body,
        Some(
            record_body::Body::JobDispatched(_)
                | record_body::Body::JobWaitingLease(_)
                | record_body::Body::JobStarted(_)
                | record_body::Body::JobFinished(_)
        )
    )
}

/// Факты носителя (`runners_v1`): хаб без согласованной возможности отказал бы всей партии.
pub(crate) fn requires_runners(record: &RecordBody) -> bool {
    matches!(
        &record.body,
        Some(
            record_body::Body::SourceStaged(_)
                | record_body::Body::SourceStageFailed(_)
                | record_body::Body::OutputsCollected(_)
                | record_body::Body::OutputsCollectFailed(_)
                | record_body::Body::SourceCleaned(_)
        )
    )
}

pub(crate) fn requires_pilot(record: &RecordBody) -> bool {
    matches!(
        &record.body,
        Some(
            record_body::Body::LimitObserved(_)
                | record_body::Body::LimitReached(_)
                | record_body::Body::ProviderCredential(_)
                | record_body::Body::AttachmentReady(_)
                | record_body::Body::AttachmentFailed(_)
                | record_body::Body::BlockMedia(_)
        )
    )
}

// SJ уже открыт супервизором; читаем снимок без lock и без восстановления.
fn peek_sj_head(path: &Path, id: Uuid) -> Result<Option<RecordBody>, StoreError> {
    let journal = Journal::open_read_only(path)?;
    if journal.id().0 != id {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "journal id mismatch").into());
    }
    journal
        .read_from(journal.acked_seq().saturating_add(1), 0)?
        .into_iter()
        .next()
        .map(|record| Ok(RecordBody::decode(record.payload.as_slice())?))
        .transpose()
}
