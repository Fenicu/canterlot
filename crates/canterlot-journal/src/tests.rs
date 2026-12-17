use std::io::Write;

use super::*;
use crate::format::RECORD_HEADER_BYTES;

#[derive(Debug, Default)]
pub(super) struct WriteHook {
    fail_after: Option<usize>,
    calls: usize,
}

pub(super) struct AppendWriter<'a> {
    pub file: &'a mut File,
    pub hook: &'a mut WriteHook,
}

impl Write for AppendWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.hook.calls += 1;
        let limit = self.hook.fail_after.unwrap_or(bytes.len()).min(bytes.len());
        if limit == 0 && !bytes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "injected write failure",
            ));
        }
        let written = self.file.write(&bytes[..limit])?;
        if let Some(remaining) = &mut self.hook.fail_after {
            *remaining -= written;
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[test]
fn failed_append_rolls_back_before_reopen() {
    for segment_max_bytes in [0, u64::MAX] {
        for batch in [false, true] {
            let payloads: &[&[u8]] = if batch {
                &[b"two", b"three"]
            } else {
                &[b"two"]
            };
            let batch_bytes: usize = payloads.iter().map(|p| 16 + p.len()).sum();
            for fail_after in 0..batch_bytes {
                let dir = tempfile::tempdir().unwrap();
                let options = JournalOptions {
                    segment_max_bytes,
                    ..JournalOptions::default()
                };
                let mut journal =
                    Journal::create(dir.path(), JournalId(uuid::Uuid::now_v7()), options).unwrap();
                journal.append(b"one").unwrap();
                let before = fs::read(&journal.segments[0].path).unwrap();
                journal.write_hook.fail_after = Some(fail_after);
                let result = if batch {
                    journal.append_batch(payloads).map(|range| *range.end())
                } else {
                    journal.append(payloads[0])
                };
                assert!(
                    matches!(result, Err(JournalError::Io(error)) if error.kind() == io::ErrorKind::StorageFull)
                );
                assert_eq!(journal.last_seq(), 1);
                assert_eq!(
                    journal.read_from(1, usize::MAX).unwrap(),
                    vec![Record {
                        seq: 1,
                        payload: b"one".to_vec()
                    }]
                );
                assert!(matches!(journal.append(b"retry"), Err(JournalError::Io(_))));
                assert!(matches!(journal.ack(1), Err(JournalError::Io(_))));
                assert!(matches!(journal.compact(), Err(JournalError::Io(_))));
                assert_eq!(
                    fs::read(&journal.segments[0].path).unwrap()[..before.len()],
                    before
                );
                drop(journal);
                let (mut journal, report) = Journal::open(dir.path(), options).unwrap();
                assert_eq!(
                    journal.last_seq(),
                    1,
                    "batch={batch}, fail_after={fail_after}, segment_max_bytes={segment_max_bytes}"
                );
                assert!(
                    report.corrupted_tail.is_none(),
                    "batch={batch}, fail_after={fail_after}, segment_max_bytes={segment_max_bytes}"
                );
                assert_eq!(journal.is_sealed(), None);
                assert!(!dir.path().join("quarantine").exists());
                assert_eq!(journal.append(b"replacement").unwrap(), 2);
                drop(journal);
                let (journal, report) = Journal::open(dir.path(), options).unwrap();
                assert!(report.corrupted_tail.is_none());
                assert_eq!(journal.is_sealed(), None);
                assert_eq!(journal.last_seq(), 2);
            }
        }
    }
}

#[test]
fn reopen_in_place_resumes_appends_after_a_write_failure() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = Journal::create(
        dir.path(),
        JournalId(uuid::Uuid::now_v7()),
        JournalOptions::default(),
    )
    .unwrap();
    let id = journal.id();
    journal.append(b"one").unwrap();
    journal.ack(1).unwrap();
    journal.write_hook.fail_after = Some(5);
    assert!(matches!(journal.append(b"two"), Err(JournalError::Io(_))));
    assert!(matches!(journal.append(b"two"), Err(JournalError::Io(_))));
    // Хранилище снова пишет: журнал открывается заново под тем же замком.
    journal.write_hook.fail_after = None;
    let report = journal.reopen().unwrap();
    assert!(report.corrupted_tail.is_none());
    assert_eq!(journal.id(), id);
    assert_eq!((journal.last_seq(), journal.acked_seq()), (1, 1));
    assert_eq!(journal.append(b"two").unwrap(), 2);
    journal.ack(2).unwrap();
    drop(journal);
    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert!(report.corrupted_tail.is_none());
    assert_eq!((journal.last_seq(), journal.acked_seq()), (2, 2));
}

#[test]
fn failed_reopen_leaves_the_journal_readable_and_unwritable() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = Journal::create(
        dir.path(),
        JournalId(uuid::Uuid::now_v7()),
        JournalOptions::default(),
    )
    .unwrap();
    journal.append(b"one").unwrap();
    journal.write_hook.fail_after = Some(0);
    assert!(matches!(journal.append(b"two"), Err(JournalError::Io(_))));
    let ack = dir.path().join("ack");
    let saved = fs::read(&ack).unwrap();
    fs::remove_file(&ack).unwrap();
    assert!(journal.reopen().is_err());
    assert_eq!(journal.last_seq(), 1);
    assert_eq!(journal.read_from(1, usize::MAX).unwrap().len(), 1);
    assert!(matches!(journal.append(b"two"), Err(JournalError::Io(_))));
    fs::write(&ack, saved).unwrap();
    journal.write_hook.fail_after = None;
    journal.reopen().unwrap();
    assert_eq!(journal.append(b"two").unwrap(), 2);
}

#[test]
fn sync_counter_counts_appends_and_ack_replacements() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = Journal::create(
        dir.path(),
        JournalId(uuid::Uuid::now_v7()),
        JournalOptions::default(),
    )
    .unwrap();
    assert_eq!(journal.sync_count(), 0);
    journal.append(b"one").unwrap();
    // Один fdatasync на пакет записей.
    assert_eq!(journal.sync_count(), 1);
    journal.append_batch(&[b"two", b"three"]).unwrap();
    assert_eq!(journal.sync_count(), 2);
    // Замена файла ack: fsync временного файла и каталога.
    journal.ack(3).unwrap();
    assert_eq!(journal.sync_count(), 4);
}

/// Хвост из нулей после последней записи — недописанный append после потери питания:
/// журнал открывается, хвост уходит в карантин, и запись продолжается.
#[test]
fn zero_filled_tail_of_the_last_segment_is_torn() {
    for zeros in [16usize, 64, 4096] {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::create(
            dir.path(),
            JournalId(uuid::Uuid::now_v7()),
            JournalOptions::default(),
        )
        .unwrap();
        journal.append(b"one").unwrap();
        journal.append(b"two").unwrap();
        let segment = journal.segments.last().unwrap().path.clone();
        drop(journal);
        let mut file = fs::OpenOptions::new().append(true).open(&segment).unwrap();
        file.write_all(&vec![0; zeros]).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let (mut journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
        assert_eq!(journal.last_seq(), 2, "zeros={zeros}");
        assert_eq!(journal.is_sealed(), None, "zeros={zeros}");
        assert_eq!(
            journal.read_from(1, usize::MAX).unwrap().len(),
            2,
            "zeros={zeros}"
        );
        assert!(report.corrupted_tail.is_some(), "zeros={zeros}");
        // Номер мог быть уже у получателя: пока сверки нет, запись не выдаёт его заново.
        assert_eq!(report.truncated_from, Some(2), "zeros={zeros}");
        assert!(matches!(
            journal.append(b"too early"),
            Err(JournalError::Truncated { last_seq: 2 })
        ));
        journal
            .resolve_truncation(TruncationDecision::Resume)
            .unwrap();
        assert_eq!(journal.append(b"three").unwrap(), 3, "zeros={zeros}");
    }
}

/// Нули посреди сегмента — порча, а не оборванный хвост: журнал запечатывается.
#[test]
fn zeros_in_the_middle_of_a_segment_seal_the_journal() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = Journal::create(
        dir.path(),
        JournalId(uuid::Uuid::now_v7()),
        JournalOptions::default(),
    )
    .unwrap();
    journal.append(b"one").unwrap();
    journal.append(b"two").unwrap();
    let segment = journal.segments[0].path.clone();
    drop(journal);
    let bytes = fs::read(&segment).unwrap();
    let first_record = 16 + b"one".len();
    let mut damaged = bytes[..first_record].to_vec();
    damaged.extend_from_slice(&[0; 16]);
    damaged.extend_from_slice(&bytes[first_record..]);
    fs::write(&segment, damaged).unwrap();
    let (journal, _report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(journal.last_seq(), 1);
    assert!(journal.is_sealed().is_some());
}

/// Нули в уже запечатанном сегменте не делают его оборванным: печать остаётся.
#[test]
fn zeros_in_a_sealed_journal_keep_it_sealed() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = Journal::create(
        dir.path(),
        JournalId(uuid::Uuid::now_v7()),
        JournalOptions::default(),
    )
    .unwrap();
    journal.append(b"one").unwrap();
    let segment = journal.segments[0].path.clone();
    drop(journal);
    fs::write(dir.path().join("sealed"), format::encode_ack(2)).unwrap();
    let mut file = fs::OpenOptions::new().append(true).open(&segment).unwrap();
    file.write_all(&[0; 64]).unwrap();
    file.sync_all().unwrap();
    drop(file);
    let (journal, _report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(journal.last_seq(), 1);
    assert!(journal.is_sealed().is_some());
}

/// Запись, разошедшаяся с проверенной при открытии, — порча, а не сбой ввода-вывода:
/// повтор чтения её не вылечит.
#[test]
fn a_record_changed_after_open_reads_as_corruption() {
    let second = RECORD_HEADER_BYTES as usize + b"one".len();
    for damage in ["checksum", "sequence", "truncation"] {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::create(
            dir.path(),
            JournalId(uuid::Uuid::now_v7()),
            JournalOptions::default(),
        )
        .unwrap();
        journal.append(b"one").unwrap();
        journal.append(b"two").unwrap();
        let segment = journal.segments[0].path.clone();
        let mut bytes = fs::read(&segment).unwrap();
        match damage {
            "checksum" => *bytes.last_mut().unwrap() ^= 1,
            "sequence" => {
                bytes.truncate(second);
                format::write_record(&mut bytes, 7, b"two").unwrap();
            }
            _ => {
                bytes.pop();
            }
        }
        fs::write(&segment, bytes).unwrap();
        let read = journal.read_from(1, usize::MAX);
        assert!(
            matches!(read, Err(JournalError::Corrupted { from_seq: 2 })),
            "{damage}: {read:?}"
        );
    }
}

/// Снимок чтения видит байты раньше `sync_data` писателя, а тот после отказа откатывает их.
/// Это устаревший снимок, а не порча: читается свежий.
#[test]
fn a_rollback_under_a_read_only_snapshot_is_not_corruption() {
    let first = RECORD_HEADER_BYTES as usize + b"one".len();
    for rewritten in [None, Some(&b"new"[..]), Some(&b"longer"[..])] {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::create(
            dir.path(),
            JournalId(uuid::Uuid::now_v7()),
            JournalOptions::default(),
        )
        .unwrap();
        journal.append(b"one").unwrap();
        journal.append(b"two").unwrap();
        let snapshot = Journal::open_read_only(dir.path()).unwrap();
        let segment = journal.segments[0].path.clone();
        let mut bytes = fs::read(&segment).unwrap();
        bytes.truncate(first);
        if let Some(payload) = rewritten {
            format::write_record(&mut bytes, 2, payload).unwrap();
        }
        fs::write(&segment, bytes).unwrap();
        let read: Vec<Vec<u8>> = snapshot
            .read_from(1, usize::MAX)
            .unwrap()
            .into_iter()
            .map(|record| record.payload)
            .collect();
        let mut expected = vec![b"one".to_vec()];
        expected.extend(rewritten.map(<[u8]>::to_vec));
        assert_eq!(read, expected, "{rewritten:?}");
    }
}

#[test]
fn batch_uses_one_contiguous_write() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = Journal::create(
        dir.path(),
        JournalId(uuid::Uuid::now_v7()),
        JournalOptions::default(),
    )
    .unwrap();
    journal.append_batch(&[b"one", b"two", b"three"]).unwrap();
    assert_eq!(journal.write_hook.calls, 1);
}

#[test]
fn interrupted_create_leaves_only_a_sibling_temporary_directory() {
    for existing_empty in [false, true] {
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("journal");
        if existing_empty {
            fs::create_dir(&dir).unwrap();
        }
        let mut leftover = PathBuf::new();
        let result = Journal::create_inner(
            &dir,
            JournalId(uuid::Uuid::now_v7()),
            JournalOptions::default(),
            |staging| {
                leftover = staging.to_path_buf();
                Err(io::Error::other("simulated crash before header"))
            },
        );
        assert!(matches!(result, Err(JournalError::Io(_))));
        assert!(leftover.is_dir());
        assert!(!leftover.join("header").exists());
        assert!(leftover.join("ack").is_file());
        let mut journal = Journal::create(
            &dir,
            JournalId(uuid::Uuid::now_v7()),
            JournalOptions::default(),
        )
        .unwrap();
        assert_ne!(leftover, dir);
        assert_eq!(leftover.parent(), dir.parent());
        assert_eq!(journal.append(b"one").unwrap(), 1);
        assert!(leftover.join("ack").is_file());
        drop(journal);
        let (journal, report) = Journal::open(&dir, JournalOptions::default()).unwrap();
        assert_eq!(journal.last_seq(), 1);
        assert!(report.corrupted_tail.is_none());
    }
}

#[test]
fn overlapping_create_returns_locked_after_another_creator_publishes() {
    let parent = tempfile::tempdir().unwrap();
    let dir = parent.path().join("journal");
    let mut owner = None;
    let result = Journal::create_inner(
        &dir,
        JournalId(uuid::Uuid::now_v7()),
        JournalOptions::default(),
        |_| {
            owner = Some(
                Journal::create(
                    &dir,
                    JournalId(uuid::Uuid::now_v7()),
                    JournalOptions::default(),
                )
                .unwrap(),
            );
            Ok(())
        },
    );
    assert!(matches!(result, Err(JournalError::Locked)));
    assert_eq!(owner.as_mut().unwrap().append(b"one").unwrap(), 1);
    drop(owner);
    let (journal, report) = Journal::open(&dir, JournalOptions::default()).unwrap();
    assert_eq!(journal.last_seq(), 1);
    assert!(report.corrupted_tail.is_none());
}

/// Старая версия дописала журнал поверх несверенного маркера: маркер ниже конца файла
/// не описывает потерю, иначе здоровый журнал запечатался бы при следующем старте.
#[test]
fn a_marker_below_the_file_end_is_stale_and_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = Journal::create(
        dir.path(),
        JournalId(uuid::Uuid::now_v7()),
        JournalOptions::default(),
    )
    .unwrap();
    journal.append(b"one").unwrap();
    journal.append(b"two").unwrap();
    journal.ack(1).unwrap();
    drop(journal);
    std::fs::write(dir.path().join("truncated"), crate::format::encode_ack(1)).unwrap();

    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(report.truncated_from, None);
    assert_eq!(journal.truncated_from(), None);
    assert!(!dir.path().join("truncated").exists());
    assert_eq!(journal.last_seq(), 2);
}

#[test]
fn is_unlocked_probe_does_not_create_a_lock_or_follow_links() {
    let dir = tempfile::tempdir().unwrap();
    let journal_dir = dir.path().join("journal");
    std::fs::create_dir(&journal_dir).unwrap();
    assert!(crate::is_unlocked(&journal_dir).unwrap());
    assert!(!journal_dir.join("lock").exists());

    let outside = dir.path().join("outside");
    std::fs::write(&outside, b"KEEP").unwrap();
    std::os::unix::fs::symlink(&outside, journal_dir.join("lock")).unwrap();
    assert!(crate::is_unlocked(&journal_dir).is_err());
    assert_eq!(std::fs::read(&outside).unwrap(), b"KEEP");

    std::fs::remove_file(journal_dir.join("lock")).unwrap();
    let mut journal = Journal::create(
        &journal_dir,
        JournalId(uuid::Uuid::now_v7()),
        JournalOptions::default(),
    )
    .unwrap();
    journal.append(b"one").unwrap();
    assert!(!crate::is_unlocked(&journal_dir).unwrap());
    drop(journal);
    assert!(crate::is_unlocked(&journal_dir).unwrap());
}
