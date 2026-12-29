use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
};

use canterlot_journal::Journal;
use canterlot_proto::{
    limits::MAX_MESSAGE_BYTES,
    worker::ipc::{Ownership, OwnershipPhase},
};
use prost::Message;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::store::{
    StoreError, check_native_restore_generation, open_local_journal, write_private_atomic,
};

/// Нативное владение нельзя восстановить до подтверждённого барьера.
fn validate_ownership_supported(
    record: &Ownership,
    native_allowed: bool,
) -> Result<(), StoreError> {
    if !canterlot_proto::go_native_execution::valid_ownership_bindings(record) {
        return Err(StoreError::ReaderFloor("conflicting ownership bindings"));
    }
    if let Some(binding) = &record.go_native_binding {
        if !native_allowed {
            return Err(StoreError::ReaderFloor("native ownership is not supported"));
        }
        let canonical_id = |value: &str| {
            Uuid::parse_str(value).is_ok_and(|id| !id.is_nil() && id.to_string() == value)
        };
        if !canterlot_proto::go_native_execution::valid_binding(binding)
            || !canonical_id(&record.execution_id)
            || !canonical_id(&record.conversation_id)
            || record.generation == 0
            || !matches!(
                OwnershipPhase::try_from(record.phase),
                Ok(OwnershipPhase::Spawning | OwnershipPhase::Attached | OwnershipPhase::Released)
            )
        {
            return Err(StoreError::ReaderFloor("invalid native ownership"));
        }
    }
    Ok(())
}

fn validate_recovered_ownership(
    record: &Ownership,
    generation: Option<Uuid>,
) -> Result<(), StoreError> {
    validate_ownership_supported(record, generation.is_some())?;
    if let Some(binding) = &record.go_native_binding {
        check_native_restore_generation(binding, generation)?;
    }
    Ok(())
}

fn check_native_history(
    previous: Option<&Ownership>,
    record: &Ownership,
) -> Result<(), StoreError> {
    if let Some(previous) = previous
        && (previous.go_native_binding.is_some() || record.go_native_binding.is_some())
    {
        if previous.go_native_binding != record.go_native_binding
            || previous.conversation_id != record.conversation_id
            || previous.generation != record.generation
        {
            return Err(StoreError::ReaderFloor("native ownership identity changed"));
        }
        if previous.phase == OwnershipPhase::Released as i32
            && record.phase != OwnershipPhase::Released as i32
        {
            return Err(StoreError::ReaderFloor(
                "released native ownership cannot be reopened",
            ));
        }
    }
    Ok(())
}

#[derive(Default, Deserialize, Serialize)]
struct Snapshot {
    seq: u64,
    records: Vec<Vec<u8>>,
}

pub struct OwnershipStore {
    journal: Journal,
    latest: HashMap<Uuid, Ownership>,
    poisoned: bool,
    snapshot_path: PathBuf,
    #[cfg(feature = "fault-injection")]
    probe: Option<crate::fault_injection::StoreProbe>,
}

fn absent(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

impl OwnershipStore {
    #[cfg(test)]
    pub(crate) fn open(path: &Path) -> Result<Self, StoreError> {
        Self::open_with_native(path, None)
    }

    pub(crate) fn open_with_native(
        path: &Path,
        native_generation: Option<Uuid>,
    ) -> Result<Self, StoreError> {
        let journal = open_local_journal(path)?;
        if journal.is_sealed().is_some() {
            return Err(StoreError::LocalSealed("ownership"));
        }
        let snapshot_path = path.join("snapshot.toml");
        let snapshot: Snapshot = match std::fs::read_to_string(&snapshot_path) {
            Ok(text) => toml::from_str(&text)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Snapshot::default(),
            Err(error) => return Err(error.into()),
        };
        let mut latest = HashMap::new();
        for bytes in snapshot.records {
            let record = Ownership::decode(bytes.as_slice())?;
            validate_recovered_ownership(&record, native_generation)?;
            let id = Uuid::parse_str(&record.execution_id)?;
            check_native_history(latest.get(&id), &record)?;
            latest.insert(id, record);
        }
        let mut from_seq = journal.first_seq().max(snapshot.seq.saturating_add(1));
        while from_seq <= journal.last_seq() {
            for record in journal.read_from(from_seq, MAX_MESSAGE_BYTES)? {
                from_seq = record.seq + 1;
                let ownership = Ownership::decode(record.payload.as_slice())?;
                validate_recovered_ownership(&ownership, native_generation)?;
                let id = Uuid::parse_str(&ownership.execution_id)?;
                check_native_history(latest.get(&id), &ownership)?;
                latest.insert(id, ownership);
            }
        }
        Ok(Self {
            journal,
            latest,
            poisoned: false,
            snapshot_path,
            #[cfg(feature = "fault-injection")]
            probe: None,
        })
    }

    pub fn append(&mut self, record: Ownership) -> Result<(), StoreError> {
        self.append_inner(record, false)
    }

    pub(crate) fn append_native(
        &mut self,
        record: Ownership,
        _authorization: crate::store::NativeGoAdmissionAuthorized,
    ) -> Result<(), StoreError> {
        self.append_inner(record, true)
    }

    pub(crate) fn update_native(&mut self, record: Ownership) -> Result<(), StoreError> {
        let id = Uuid::parse_str(&record.execution_id)?;
        if self
            .get(id)
            .is_none_or(|previous| previous.go_native_binding.is_none())
        {
            return Err(StoreError::ReaderFloor(
                "native ownership update lacks existing ownership",
            ));
        }
        self.append_inner(record, true)
    }

    pub(crate) fn retire_owner_lost(
        &mut self,
        execution: Uuid,
        seq: u64,
    ) -> Result<(), StoreError> {
        if let Some(mut record) = self.get(execution).cloned()
            && record.released_reason != "owner_lost_reported"
            && record.phase != OwnershipPhase::Released as i32
            && seq > record.reclaimed_cj_seq
        {
            // Отчёт CJ обновляет существующее владение и сохраняет его привязку.
            let native = record.go_native_binding.is_some();
            record.released_reason = "owner_lost_reported".into();
            self.append_inner(record, native)?;
        }
        Ok(())
    }

    pub(crate) fn has_native(&self) -> bool {
        self.latest
            .values()
            .any(|record| record.go_native_binding.is_some())
    }

    pub(crate) fn native_records(&self) -> impl Iterator<Item = &Ownership> {
        self.latest
            .values()
            .filter(|record| record.go_native_binding.is_some())
    }

    fn append_inner(&mut self, record: Ownership, native_allowed: bool) -> Result<(), StoreError> {
        if self.poisoned {
            return Err(StoreError::NeedsReopen);
        }
        let result = (|| {
            validate_ownership_supported(&record, native_allowed)?;
            let id = Uuid::parse_str(&record.execution_id)?;
            check_native_history(self.latest.get(&id), &record)?;
            self.journal.append(&record.encode_to_vec())?;
            #[cfg(feature = "fault-injection")]
            if let Some(probe) = &self.probe {
                probe.appended(crate::fault_injection::StoreAppendPoint::Ownership);
            }
            self.latest.insert(id, record);
            if self.journal.last_seq() - self.journal.acked_seq()
                >= (self.latest.len() as u64 * 2).max(32)
            {
                self.compact()?;
            }
            Ok(())
        })();
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    pub(crate) fn ids(&self) -> std::collections::HashSet<Uuid> {
        self.latest.keys().copied().collect()
    }

    pub fn get(&self, execution_id: Uuid) -> Option<&Ownership> {
        self.latest.get(&execution_id)
    }

    pub fn compact(&mut self) -> Result<(), StoreError> {
        if self.poisoned {
            return Err(StoreError::NeedsReopen);
        }
        let result = (|| {
            self.forget_superseded();
            let snapshot = Snapshot {
                seq: self.journal.last_seq(),
                records: self.latest.values().map(Message::encode_to_vec).collect(),
            };
            write_private_atomic(&self.snapshot_path, toml::to_string(&snapshot)?.as_bytes())?;
            self.journal.ack(snapshot.seq)?;
            self.journal.compact()?;
            Ok(())
        })();
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    /// Убирает из памяти (а снимком и с диска) записи исполнений, которые больше ничему не
    /// нужны: запись освобождена, каталог исполнения уже убран, а в её разговоре есть
    /// поколение старше. Новое поколение хаб начинает только после итога прежнего, так что
    /// итог такого исполнения давно в PG. Запись старшего поколения остаётся и освобождённой:
    /// по ней отклоняются запуски с устаревшим поколением. Без этого записи всех когда-либо
    /// запущенных исполнений копились бы в памяти и переписывались в каждом снимке.
    fn forget_superseded(&mut self) {
        let mut newest: HashMap<&str, u64> = HashMap::new();
        for record in self.latest.values() {
            let generation = newest.entry(record.conversation_id.as_str()).or_default();
            *generation = (*generation).max(record.generation);
        }
        let superseded: Vec<Uuid> = self
            .latest
            .iter()
            .filter(|(id, record)| {
                record.phase == OwnershipPhase::Released as i32
                    // Снимок сохраняет запрет повторного открытия по тому же id.
                    && record.go_native_binding.is_none()
                    && !record.conversation_id.is_empty()
                    && newest
                        .get(record.conversation_id.as_str())
                        .is_some_and(|generation| record.generation < *generation)
                    && !record.exec_dir.is_empty()
                    // Каталог убран, только если это подтверждено: ошибка проверки (например,
                    // нет прав на родителя) оставляет запись для уборки.
                    && [&record.exec_dir, &record.ipc_socket].into_iter().all(|path|
                        path.is_empty() || absent(Path::new(path)))
                    && (record.ipc_socket.is_empty() || absent(&Path::new(&record.ipc_socket).with_extension("tmp")))
                    // После отделения дерева право повтора нужно до последнего rmdir.
                    && absent(&Path::new(&record.exec_dir).with_file_name(
                        crate::exec::retired::bin_name(**id, record.generation)))
            })
            .map(|(id, _)| *id)
            .collect();
        for id in superseded {
            self.latest.remove(&id);
        }
    }

    pub fn live(&self) -> Vec<&Ownership> {
        self.latest
            .values()
            .filter(|record| {
                record.phase != OwnershipPhase::Released as i32
                    && record.released_reason != "owner_lost_reported"
            })
            .collect()
    }

    pub(crate) fn unreleased(&self) -> Vec<Ownership> {
        self.latest
            .values()
            .filter(|record| record.phase != OwnershipPhase::Released as i32)
            .cloned()
            .collect()
    }

    pub(crate) fn released(&self) -> Vec<Ownership> {
        self.latest
            .values()
            .filter(|record| record.phase == OwnershipPhase::Released as i32)
            .cloned()
            .collect()
    }

    pub fn max_generation(&self, conversation_id: &str) -> u64 {
        self.latest
            .values()
            .filter(|record| record.conversation_id == conversation_id)
            .map(|record| record.generation)
            .max()
            .unwrap_or(0)
    }

    #[cfg(feature = "test-seams")]
    pub(crate) fn observation_journal(&self) -> &Journal {
        &self.journal
    }

    pub(crate) fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    #[cfg(feature = "fault-injection")]
    pub(crate) fn set_probe(&mut self, probe: Option<crate::fault_injection::StoreProbe>) {
        self.probe = probe;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compaction_preserves_latest_records_and_generation_after_reopen() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ownership");
        let mut store = OwnershipStore::open(&path).unwrap();
        let id = Uuid::now_v7();
        let conversation = Uuid::now_v7().to_string();
        for generation in 1..=100 {
            store
                .append(Ownership {
                    execution_id: id.to_string(),
                    conversation_id: conversation.clone(),
                    generation,
                    phase: OwnershipPhase::Attached as i32,
                    ..Default::default()
                })
                .unwrap();
        }
        assert!(store.journal.first_seq() > 1);
        assert!(store.journal.last_seq() - store.journal.first_seq() < 32);
        drop(store);
        let store = OwnershipStore::open(&path).unwrap();
        assert_eq!(store.max_generation(&conversation), 100);
        assert_eq!(store.live().len(), 1);
        assert_eq!(store.get(id).unwrap().generation, 100);
    }

    fn released(conversation: &str, generation: u64, exec_dir: &Path) -> Ownership {
        Ownership {
            execution_id: Uuid::now_v7().to_string(),
            conversation_id: conversation.into(),
            generation,
            phase: OwnershipPhase::Released as i32,
            released_reason: "user_stop".into(),
            exec_dir: exec_dir.to_string_lossy().into_owned(),
            secret_sha256: vec![7; 32],
            ..Default::default()
        }
    }

    /// Записи всех когда-либо запущенных исполнений не копятся: после компактации от
    /// разговора остаётся запись старшего поколения, по которой отклоняются устаревшие запуски.
    #[test]
    fn compaction_drops_released_records_superseded_in_their_conversation() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ownership");
        let gone = root.path().join("executions/gone");
        let kept_dir = root.path().join("executions/still-here");
        std::fs::create_dir_all(&kept_dir).unwrap();
        let mut store = OwnershipStore::open(&path).unwrap();
        let busy = Uuid::now_v7().to_string();
        let quiet = Uuid::now_v7().to_string();
        // Каталог старого исполнения ещё не убран: запись нужна уборке.
        let lingering = released(&busy, 1, &kept_dir);
        store.append(lingering.clone()).unwrap();
        let mut old = Vec::new();
        for generation in 2..=200 {
            let record = released(&busy, generation, &gone);
            old.push(record.execution_id.clone());
            store.append(record).unwrap();
        }
        let live = Ownership {
            phase: OwnershipPhase::Attached as i32,
            released_reason: String::new(),
            ..released(&busy, 201, &gone)
        };
        store.append(live.clone()).unwrap();
        let single = released(&quiet, 5, &gone);
        store.append(single.clone()).unwrap();
        store.compact().unwrap();

        let check = |store: &OwnershipStore| {
            assert_eq!(
                store.latest.len(),
                3,
                "one conversation does not keep 200 records"
            );
            for id in &old {
                assert!(store.get(Uuid::parse_str(id).unwrap()).is_none());
            }
            for record in [&lingering, &live, &single] {
                let id = Uuid::parse_str(&record.execution_id).unwrap();
                assert_eq!(store.get(id), Some(record));
            }
            assert_eq!(store.max_generation(&busy), 201);
            assert_eq!(store.max_generation(&quiet), 5);
        };
        check(&store);
        drop(store);
        check(&OwnershipStore::open(&path).unwrap());
    }

    /// Каталог исполнения нельзя проверить (нет прав на родительский каталог): это не значит,
    /// что его нет. Запись остаётся, она ещё понадобится уборке.
    #[test]
    fn a_record_whose_directory_cannot_be_checked_survives_compaction() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ownership");
        let locked = root.path().join("locked");
        let exec_dir = locked.join("exec");
        std::fs::create_dir_all(&exec_dir).unwrap();
        let gone = root.path().join("executions/gone");
        let mut store = OwnershipStore::open(&path).unwrap();
        let conversation = Uuid::now_v7().to_string();
        let old = released(&conversation, 1, &exec_dir);
        store.append(old.clone()).unwrap();
        store.append(released(&conversation, 2, &gone)).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let compacted = store.compact();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        compacted.unwrap();
        let id = Uuid::parse_str(&old.execution_id).unwrap();
        assert_eq!(store.get(id), Some(&old));
    }

    /// Старшее поколение разговора остаётся и освобождённым: без него следующий запуск
    /// с тем же или меньшим поколением прошёл бы проверку.
    #[test]
    fn the_newest_generation_of_a_conversation_survives_compaction() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ownership");
        let gone = root.path().join("executions/gone");
        let mut store = OwnershipStore::open(&path).unwrap();
        let conversation = Uuid::now_v7().to_string();
        for generation in 1..=40 {
            store
                .append(released(&conversation, generation, &gone))
                .unwrap();
        }
        store.compact().unwrap();
        assert_eq!(store.latest.len(), 1);
        assert_eq!(store.max_generation(&conversation), 40);
    }

    fn native_binding() -> canterlot_proto::worker::v1::GoNativeExecutionBinding {
        use canterlot_proto::worker::v1::GoPricing;
        canterlot_proto::worker::v1::GoNativeExecutionBinding {
            profile_name: "open-launch".into(),
            harness: "opencode".into(),
            native_profile_id: "00000000-0000-0000-0000-000000000020".into(),
            native_revision: "00000000-0000-0000-0000-000000000021".into(),
            usage_source: "reader-open".into(),
            source_profile_id: "00000000-0000-0000-0000-000000000022".into(),
            source_binding_revision: "00000000-0000-0000-0000-000000000023".into(),
            account_revision: 0x24,
            pair_generation: 0x25,
            approval_request_id: "00000000-0000-0000-0000-000000000026".into(),
            restore_generation: "00000000-0000-0000-0000-000000000010".into(),
            target_machine_id: "00000000-0000-0000-0000-000000000011".into(),
            model: "opencode-go/mock-paid".into(),
            pricing: GoPricing::Paid as i32,
        }
    }

    fn native_ownership() -> Ownership {
        Ownership {
            execution_id: Uuid::now_v7().to_string(),
            generation: 1,
            phase: OwnershipPhase::Spawning as i32,
            exec_dir: "/private/execution".into(),
            ipc_socket: "/private/execution/ipc.sock".into(),
            go_native_binding: Some(native_binding()),
            ..Default::default()
        }
    }

    /// Нативная и двойная привязки не пишутся и не читаются как прежнее
    /// исполнение; старая запись без обеих привязок остаётся обычной.
    #[test]
    fn native_and_mixed_ownership_are_rejected_fail_closed() {
        use canterlot_proto::worker::v1::{GoExecutionBinding, GoPricing};

        let root = tempfile::tempdir().unwrap();

        let path = root.path().join("append-native");
        let mut store = OwnershipStore::open(&path).unwrap();
        let no_append = store.journal.last_seq();
        assert!(matches!(
            store.append(native_ownership()),
            Err(StoreError::ReaderFloor("native ownership is not supported"))
        ));
        assert_eq!(store.journal.last_seq(), no_append);

        let path = root.path().join("append-mixed");
        let mut store = OwnershipStore::open(&path).unwrap();
        let mut mixed = native_ownership();
        mixed.go_binding = Some(GoExecutionBinding {
            account: "go-primary".into(),
            profile_id: "00000000-0000-0000-0000-000000000030".into(),
            binding_revision: "00000000-0000-0000-0000-000000000031".into(),
            harness: "opencode".into(),
            model: "opencode-go/mock-paid".into(),
            pricing: GoPricing::Paid as i32,
        });
        let no_append = store.journal.last_seq();
        assert!(matches!(
            store.append(mixed),
            Err(StoreError::ReaderFloor("conflicting ownership bindings"))
        ));
        assert_eq!(store.journal.last_seq(), no_append);

        for (name, record, expected) in [
            (
                "snapshot-native",
                native_ownership(),
                "native ownership is not supported",
            ),
            (
                "snapshot-mixed",
                Ownership {
                    go_binding: Some(GoExecutionBinding {
                        account: "go-primary".into(),
                        profile_id: "00000000-0000-0000-0000-000000000030".into(),
                        binding_revision: "00000000-0000-0000-0000-000000000031".into(),
                        harness: "opencode".into(),
                        model: "opencode-go/mock-paid".into(),
                        pricing: GoPricing::Paid as i32,
                    }),
                    ..native_ownership()
                },
                "conflicting ownership bindings",
            ),
        ] {
            let path = root.path().join(name);
            drop(OwnershipStore::open(&path).unwrap());
            let snapshot = Snapshot {
                seq: 0,
                records: vec![record.encode_to_vec()],
            };
            std::fs::write(
                path.join("snapshot.toml"),
                toml::to_string(&snapshot).unwrap(),
            )
            .unwrap();
            assert!(matches!(
                OwnershipStore::open(&path),
                Err(StoreError::ReaderFloor(reason)) if reason == expected
            ));
        }

        let path = root.path().join("legacy");
        let mut store = OwnershipStore::open(&path).unwrap();
        let legacy = Ownership {
            execution_id: Uuid::now_v7().to_string(),
            generation: 1,
            phase: OwnershipPhase::Spawning as i32,
            ..Default::default()
        };
        store.append(legacy.clone()).unwrap();
        drop(store);
        let store = OwnershipStore::open(&path).unwrap();
        let id = Uuid::parse_str(&legacy.execution_id).unwrap();
        let stored = store.get(id).unwrap();
        assert_eq!(stored, &legacy);
        assert!(stored.go_binding.is_none());
        assert!(stored.go_native_binding.is_none());
    }
}
