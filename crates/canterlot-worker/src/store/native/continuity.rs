use super::*;
use std::os::unix::fs::MetadataExt;

// Сверка занимает очередь хранилища. Большой журнал, долгий список файлов
// или необходимость восстановления оставляют исход неизвестным.
pub(super) const MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_RECORDS: u64 = 256;

#[derive(Clone, Copy, PartialEq)]
struct Directory {
    device: u64,
    inode: u64,
}

impl Directory {
    fn at(path: &Path) -> Option<Self> {
        let metadata = path.symlink_metadata().ok()?;
        metadata.is_dir().then_some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    fn intact(self, path: &Path, log: &Journal) -> bool {
        if Self::at(path) != Some(self)
            || log.needs_reopen()
            || log.is_sealed().is_some()
            || log.truncated_from().is_some()
            || log.acked_seq() > log.last_seq()
            || log.first_seq() > log.acked_seq().saturating_add(1)
            || log.last_seq() - (log.first_seq() - 1) > MAX_RECORDS
            || log.segment_count() > 16
            || log.bytes_on_disk() > MAX_BYTES
            || !bounded_files(path).unwrap_or(false)
            || !matches!(canterlot_journal::is_unlocked(path), Ok(false))
        {
            return false;
        }
        Journal::open_read_only(path).is_ok_and(|snapshot| {
            !snapshot.incomplete()
                && snapshot.id() == log.id()
                && snapshot.first_seq() == log.first_seq()
                && snapshot.last_seq() == log.last_seq()
                && snapshot.acked_seq() == log.acked_seq()
        })
    }
}

fn bounded_files(path: &Path) -> io::Result<bool> {
    let mut remaining = MAX_BYTES;
    for (index, item) in fs::read_dir(path)?.enumerate() {
        let item = item?;
        let meta = item.metadata()?;
        if index >= 32 || meta.len() > remaining || !meta.is_file() {
            return Ok(false);
        }
        remaining -= meta.len();
    }
    Ok(true)
}

// Открытие локального журнала может снять маркер обрезки до сверки.
// Для CJ решение о продолжении отдельно принимает хаб.
pub(in crate::store) fn local_history_intact(root: &Path) -> bool {
    ["inbox", "receipts", "ownership"]
        .iter()
        .all(|name| matches!(root.join(name).join("truncated").try_exists(), Ok(false)))
        && [RECEIPTS_REWRITE, RECEIPTS_PREVIOUS]
            .iter()
            .all(|name| matches!(root.join(name).try_exists(), Ok(false)))
}

pub(in crate::store) struct InputLineage {
    root: Directory,
    cj: Directory,
    inbox: Directory,
    receipts: Directory,
    ownership: Directory,
    inbox_at_open: u64,
}

impl InputLineage {
    pub(in crate::store) fn capture(root: &Path, inbox_at_open: u64) -> Option<Self> {
        Some(Self {
            root: Directory::at(root)?,
            cj: Directory::at(&root.join("cj"))?,
            inbox: Directory::at(&root.join("inbox"))?,
            receipts: Directory::at(&root.join("receipts"))?,
            ownership: Directory::at(&root.join("ownership"))?,
            inbox_at_open,
        })
    }

    pub(in crate::store) fn receipts_intact(&self, root: &Path, log: &Journal) -> bool {
        self.receipts.intact(&root.join("receipts"), log)
    }

    pub(in crate::store) fn after_rewrite(mut self, receipts: &Path) -> Option<Self> {
        self.receipts = Directory::at(receipts)?;
        Some(self)
    }
}

impl WorkerStore {
    pub(super) fn input_history_intact(&self, command: &Command) -> Result<bool, StoreError> {
        let Some(lineage) = &self.input_lineage else {
            return Ok(false);
        };
        let root = &self.data_dir;
        let ownership = self.ownership.observation_journal();
        if Directory::at(root) != Some(lineage.root)
            || !local_history_intact(root)
            || !lineage.cj.intact(&root.join("cj"), &self.cj)
            || !lineage.inbox.intact(&root.join("inbox"), &self.inbox)
            || !lineage.receipts_intact(root, &self.receipts)
            || !lineage.ownership.intact(&root.join("ownership"), ownership)
            || ownership.acked_seq() != 0
            || root.join("ownership/snapshot.toml").try_exists()?
        {
            return Ok(false);
        }
        for file in ["hub.toml", READER_FLOOR_WITNESS] {
            let metadata = root.join(file).symlink_metadata()?;
            if !metadata.is_file() || metadata.len() > 4096 {
                return Ok(false);
            }
        }

        // Старый Start или восстановленная из CJ квитанция не подтверждают,
        // что этот писатель наблюдал все попытки передачи ввода.
        let execution = Uuid::parse_str(&command.execution_id)?;
        let Some(owner) = self.ownership.get(execution) else {
            return Ok(false);
        };
        if !owner.released_reason.is_empty()
            || !self.index.values().any(|entry| {
                Self::native_start_receipt_matches(entry, owner)
                    && !entry.native_start_unissued
                    && entry
                        .inbox_seq
                        .is_some_and(|seq| seq > lineage.inbox_at_open)
            })
            || self.index.get(&command.command_id).is_some_and(|entry| {
                entry
                    .inbox_seq
                    .is_none_or(|seq| seq <= lineage.inbox_at_open)
            })
        {
            return Ok(false);
        }
        // Сжатый снимок не доказывает непрерывность SJ. В полной истории
        // проверяем и промежуточную смену владельца с возвратом прежнего UUID.
        let mut attached = None;
        for record in ownership.read_from(ownership.first_seq(), MAX_BYTES as usize)? {
            let observed =
                canterlot_proto::worker::ipc::Ownership::decode(record.payload.as_slice())?;
            if observed.execution_id != command.execution_id {
                continue;
            }
            if observed.phase == OwnershipPhase::Attached as i32
                && observed.sj_journal_id == owner.sj_journal_id
                && observed.released_reason.is_empty()
            {
                attached = Some(observed);
            } else if attached.is_some() || observed.phase != OwnershipPhase::Spawning as i32 {
                return Ok(false);
            }
        }
        Ok(attached.as_ref() == Some(owner))
    }
}
