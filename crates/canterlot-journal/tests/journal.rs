use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use canterlot_journal::{
    Journal, JournalError, JournalId, JournalOptions, Record, TruncationDecision,
};
use tempfile::TempDir;
use uuid::Uuid;

const RECORD_HEADER_BYTES: usize = 16;

fn create(dir: &Path) -> Journal {
    Journal::create(dir, JournalId(Uuid::now_v7()), JournalOptions::default()).unwrap()
}

fn segments(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
        .collect();
    paths.sort();
    paths
}

fn copy_journal(source: &Path, destination: &Path) {
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        assert!(entry.file_type().unwrap().is_file());
        fs::copy(entry.path(), destination.join(entry.file_name())).unwrap();
    }
}

fn assert_records(records: &[Record], expected: &[(u64, &[u8])]) {
    assert_eq!(records.len(), expected.len());
    for (record, (seq, payload)) in records.iter().zip(expected) {
        assert_eq!(record.seq, *seq);
        assert_eq!(record.payload, *payload);
    }
}

#[test]
fn append_and_read_roundtrip() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    assert_eq!(journal.first_seq(), 1);
    assert_eq!(journal.last_seq(), 0);
    assert_eq!(journal.acked_seq(), 0);
    assert_eq!(journal.is_sealed(), None);
    assert_eq!(journal.append(b"first").unwrap(), 1);
    assert_eq!(journal.append(b"second\0").unwrap(), 2);
    assert_eq!(journal.append("третий".as_bytes()).unwrap(), 3);
    assert_records(
        &journal.read_from(2, usize::MAX).unwrap(),
        &[(2, b"second\0"), (3, "третий".as_bytes())],
    );
}

#[test]
fn reopen_preserves_records_and_ack() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    let id = journal.id();
    for _ in 0..5 {
        journal.append(b"record").unwrap();
    }
    journal.ack(3).unwrap();
    journal.ack(2).unwrap();
    drop(journal);
    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(journal.id().0, id.0);
    assert_eq!(journal.last_seq(), 5);
    assert_eq!(journal.acked_seq(), 3);
    assert!(report.corrupted_tail.is_none());
    assert_eq!(journal.is_sealed(), None);
    assert_records(
        &journal.read_from(1, usize::MAX).unwrap(),
        &[
            (1, b"record"),
            (2, b"record"),
            (3, b"record"),
            (4, b"record"),
            (5, b"record"),
        ],
    );
}

#[test]
fn torn_tail_at_every_offset_keeps_valid_prefix() {
    let original = TempDir::new().unwrap();
    let mut journal = create(original.path());
    journal.append(b"one").unwrap();
    journal.append(b"two-two").unwrap();
    let end_two = fs::metadata(&segments(original.path())[0]).unwrap().len();
    journal.append(b"third payload").unwrap();
    let segment = segments(original.path()).remove(0);
    let original_bytes = fs::read(&segment).unwrap();
    let end_three = original_bytes.len() as u64;
    drop(journal);

    for length in end_two..end_three {
        let copy = TempDir::new().unwrap();
        copy_journal(original.path(), copy.path());
        let path = copy.path().join(segment.file_name().unwrap());
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(length)
            .unwrap();
        let (mut journal, report) = Journal::open(copy.path(), JournalOptions::default()).unwrap();
        assert_eq!(journal.last_seq(), 2, "length {length}");
        assert_records(
            &journal.read_from(1, usize::MAX).unwrap(),
            &[(1, b"one"), (2, b"two-two")],
        );
        if length == end_two {
            assert!(report.corrupted_tail.is_none());
            assert_eq!(journal.is_sealed(), None);
            assert_eq!(journal.append(b"replacement").unwrap(), 3);
        } else {
            let tail = report.corrupted_tail.unwrap();
            assert_eq!(tail.from_seq, 3, "length {length}");
            assert_eq!(tail.bytes, length - end_two);
            assert!(tail.quarantine_path.is_file());
            assert_eq!(
                tail.quarantine_path.file_name().unwrap().to_str().unwrap(),
                format!(
                    "{}-{end_two}.bin",
                    segment.file_name().unwrap().to_str().unwrap()
                )
            );
            assert_eq!(
                fs::read(tail.quarantine_path).unwrap(),
                original_bytes[end_two as usize..length as usize]
            );
            // Запись, оборванная концом файла, не была дописана: её номер никто
            // не видел. Пока это не подтверждено курсором получателя, журнал не
            // выдаёт номер 3 заново.
            assert_eq!(journal.is_sealed(), None, "length {length}");
            assert!(!copy.path().join("sealed").exists());
            assert_eq!(report.truncated_from, Some(2), "length {length}");
            assert!(matches!(
                journal.append(b"too early"),
                Err(JournalError::Truncated { last_seq: 2 })
            ));
            journal
                .resolve_truncation(TruncationDecision::Resume)
                .unwrap();
            assert_eq!(fs::metadata(&path).unwrap().len(), end_two);
            assert_eq!(journal.append(b"replacement").unwrap(), 3);
        }
        drop(journal);
        let (journal, report) = Journal::open(copy.path(), JournalOptions::default()).unwrap();
        assert!(report.corrupted_tail.is_none());
        assert_eq!(journal.last_seq(), 3);
        assert_eq!(journal.is_sealed(), None);
        assert_records(
            &journal.read_from(3, usize::MAX).unwrap(),
            &[(3, b"replacement")],
        );
    }
}

#[test]
fn torn_record_before_a_later_segment_is_sealed() {
    let dir = TempDir::new().unwrap();
    let options = JournalOptions {
        segment_max_bytes: 20,
        ..JournalOptions::default()
    };
    let mut journal = Journal::create(dir.path(), JournalId(Uuid::now_v7()), options).unwrap();
    journal.append(b"one").unwrap();
    journal.append(b"two").unwrap();
    drop(journal);
    let paths = segments(dir.path());
    assert_eq!(paths.len(), 2);
    // Обрыв в непоследнем сегменте: за ним лежат записи, которые уже были выданы.
    let length = fs::metadata(&paths[0]).unwrap().len();
    OpenOptions::new()
        .write(true)
        .open(&paths[0])
        .unwrap()
        .set_len(length - 1)
        .unwrap();
    let (mut journal, report) = Journal::open(dir.path(), options).unwrap();
    assert_eq!(report.corrupted_tail.unwrap().from_seq, 1);
    assert_eq!(journal.is_sealed(), Some(1));
    assert!(matches!(
        journal.append(b"replacement"),
        Err(JournalError::Sealed { from_seq: 1 })
    ));
}

#[test]
fn torn_tail_below_the_stored_ack_is_sealed() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    journal.append(b"two").unwrap();
    journal.ack(2).unwrap();
    drop(journal);
    let path = segments(dir.path()).remove(0);
    let length = fs::metadata(&path).unwrap().len();
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(length - 1)
        .unwrap();
    // Подтверждённую запись получатель уже видел: её номер занят навсегда.
    let (mut journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(report.corrupted_tail.unwrap().from_seq, 2);
    assert_eq!(journal.is_sealed(), Some(2));
    assert!(matches!(
        journal.append(b"replacement"),
        Err(JournalError::Sealed { from_seq: 2 })
    ));
}

#[test]
fn corrupted_length_in_the_middle_of_the_last_segment_is_sealed() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    for payload in [b"a", b"b", b"c"] {
        journal.append(payload).unwrap();
    }
    journal.ack(1).unwrap();
    drop(journal);
    let path = segments(dir.path()).remove(0);
    let mut bytes = fs::read(&path).unwrap();
    // Длина второй записи 1 становится 65 и уходит за конец файла, третья
    // запись цела. Это порча, а не недописанный append: номера 2 и 3 уже выданы.
    let second = RECORD_HEADER_BYTES + 1;
    bytes[second] ^= 0x40;
    fs::write(&path, &bytes).unwrap();
    let (mut journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(journal.last_seq(), 1);
    assert_eq!(report.corrupted_tail.unwrap().from_seq, 2);
    assert_eq!(journal.is_sealed(), Some(2));
    assert!(matches!(
        journal.append(b"replacement"),
        Err(JournalError::Sealed { from_seq: 2 })
    ));
}

#[test]
fn corrupted_length_of_the_last_complete_record_is_sealed() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    journal.append(b"two").unwrap();
    drop(journal);
    let path = segments(dir.path()).remove(0);
    let mut bytes = fs::read(&path).unwrap();
    // Последняя запись дописана целиком, но её длина испорчена в большую
    // сторону: CRC сходится по всем байтам до конца файла, append вернулся.
    let second = RECORD_HEADER_BYTES + 3;
    bytes[second] ^= 0x10;
    fs::write(&path, &bytes).unwrap();
    let (mut journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(journal.last_seq(), 1);
    assert_eq!(report.corrupted_tail.unwrap().from_seq, 2);
    assert_eq!(journal.is_sealed(), Some(2));
    assert!(matches!(
        journal.append(b"replacement"),
        Err(JournalError::Sealed { from_seq: 2 })
    ));
}

#[test]
fn cut_header_with_a_foreign_sequence_is_sealed() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    drop(journal);
    let path = segments(dir.path()).remove(0);
    // Полный заголовок с номером, который append здесь выдать не мог.
    let mut header = [0u8; RECORD_HEADER_BYTES];
    header[..4].copy_from_slice(&64u32.to_le_bytes());
    header[8..].copy_from_slice(&7u64.to_le_bytes());
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(&header).unwrap();
    file.write_all(b"xy").unwrap();
    file.sync_all().unwrap();
    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(report.corrupted_tail.unwrap().from_seq, 2);
    assert_eq!(journal.is_sealed(), Some(2));
}

#[test]
fn oversized_length_at_the_tail_is_sealed() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    drop(journal);
    let path = segments(dir.path()).remove(0);
    // Длина больше предела записи: библиотека такую запись не пишет, это порча.
    let mut header = [0u8; RECORD_HEADER_BYTES];
    header[..4].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(&header).unwrap();
    file.sync_all().unwrap();
    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(report.corrupted_tail.unwrap().from_seq, 2);
    assert_eq!(journal.is_sealed(), Some(2));
}

#[test]
fn bit_flip_in_payload_is_quarantined() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    let end_one = fs::metadata(&segments(dir.path())[0]).unwrap().len();
    journal.append(b"two").unwrap();
    journal.append(b"three").unwrap();
    drop(journal);
    let segment = segments(dir.path()).remove(0);
    let mut bytes = fs::read(&segment).unwrap();
    bytes[end_one as usize + RECORD_HEADER_BYTES] ^= 1;
    fs::write(&segment, &bytes).unwrap();
    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(journal.last_seq(), 1);
    assert_records(&journal.read_from(1, usize::MAX).unwrap(), &[(1, b"one")]);
    let tail = report.corrupted_tail.unwrap();
    assert_eq!(tail.from_seq, 2);
    assert_eq!(tail.bytes, bytes.len() as u64 - end_one);
    assert_eq!(
        fs::read(tail.quarantine_path).unwrap(),
        bytes[end_one as usize..]
    );
}

#[test]
fn ack_beyond_end_is_rejected() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    let ack = journal.last_seq() + 1;
    assert!(matches!(
        journal.ack(ack),
        Err(JournalError::AckBeyondEnd { ack: 2, last: 1 })
    ));
    assert_eq!(journal.acked_seq(), 0);
}

#[test]
fn compaction_removes_only_acked_segments() {
    let dir = TempDir::new().unwrap();
    let options = JournalOptions {
        segment_max_bytes: 60,
        ..JournalOptions::default()
    };
    let mut journal = Journal::create(dir.path(), JournalId(Uuid::now_v7()), options).unwrap();
    for _ in 0..10 {
        journal.append(b"data").unwrap();
    }
    let before = segments(dir.path());
    assert!(before.len() >= 3);
    let ack = 5;
    let mut removed = Vec::new();
    let mut kept = Vec::new();
    for path in before {
        let first: u64 = path.file_name().unwrap().to_str().unwrap()[4..24]
            .parse()
            .unwrap();
        let last = first + fs::metadata(&path).unwrap().len() / 20 - 1;
        if last <= ack {
            removed.push(path);
        } else {
            kept.push((first, last, path));
        }
    }
    assert!(kept[0].0 < ack && ack < kept[0].1);
    let expected_freed: u64 = removed
        .iter()
        .map(|path| fs::metadata(path).unwrap().len())
        .sum();
    let bytes_before = journal.bytes_on_disk();
    journal.ack(ack).unwrap();
    assert_eq!(journal.compact().unwrap(), expected_freed);
    assert_eq!(journal.bytes_on_disk(), bytes_before - expected_freed);
    assert!(removed.iter().all(|path| !path.exists()));
    assert!(kept.iter().all(|(_, _, path)| path.exists()));
    let expected_first = kept[0].0;
    assert_eq!(journal.first_seq(), expected_first);
    assert!(
        matches!(journal.read_from(1, usize::MAX), Err(JournalError::SeqCompacted { requested: 1, first }) if first == expected_first)
    );
    assert_eq!(journal.compact().unwrap(), 0);
    drop(journal);
    let (mut journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(journal.first_seq(), expected_first);
    assert_eq!(journal.last_seq(), 10);
    assert_eq!(journal.acked_seq(), ack);
    assert!(report.corrupted_tail.is_none());
    assert_eq!(journal.append(b"after compact").unwrap(), 11);
}

#[test]
fn record_too_large_is_rejected() {
    let dir = TempDir::new().unwrap();
    let options = JournalOptions {
        max_record_bytes: 8,
        ..JournalOptions::default()
    };
    let mut journal = Journal::create(dir.path(), JournalId(Uuid::now_v7()), options).unwrap();
    assert!(matches!(
        journal.append(&[0; 9]),
        Err(JournalError::RecordTooLarge { len: 9, max: 8 })
    ));
    assert_eq!(journal.last_seq(), 0);
    assert_eq!(journal.append(b"fits").unwrap(), 1);
}

#[test]
fn append_batch_assigns_contiguous_range() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    journal.append(b"two").unwrap();
    assert_eq!(
        journal
            .append_batch(&[b"three".as_slice(), b"four", b"five", b"six"])
            .unwrap(),
        3..=6
    );
    assert_records(
        &journal.read_from(3, usize::MAX).unwrap(),
        &[(3, b"three"), (4, b"four"), (5, b"five"), (6, b"six")],
    );
    drop(journal);
    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(journal.last_seq(), 6);
    assert!(report.corrupted_tail.is_none());
}

#[test]
fn format_matches_little_endian_layout_and_crc32c() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    let mut expected_header = b"CNTJ".to_vec();
    expected_header.extend_from_slice(&1u32.to_le_bytes());
    expected_header.extend_from_slice(journal.id().0.as_bytes());
    expected_header.extend_from_slice(&JournalOptions::default().max_record_bytes.to_le_bytes());
    assert_eq!(
        fs::read(dir.path().join("header")).unwrap(),
        expected_header
    );
    journal.append(b"payload").unwrap();
    journal.ack(1).unwrap();
    let mut protected = 1u64.to_le_bytes().to_vec();
    protected.extend_from_slice(b"payload");
    let mut expected_record = 7u32.to_le_bytes().to_vec();
    expected_record.extend_from_slice(&crc32c::crc32c(&protected).to_le_bytes());
    expected_record.extend_from_slice(&protected);
    assert_eq!(fs::read(&segments(dir.path())[0]).unwrap(), expected_record);
    let mut expected_ack = 1u64.to_le_bytes().to_vec();
    expected_ack.extend_from_slice(&crc32c::crc32c(&expected_ack).to_le_bytes());
    assert_eq!(fs::read(dir.path().join("ack")).unwrap(), expected_ack);
    let file_bytes: u64 = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().metadata().unwrap().len())
        .sum();
    assert_eq!(journal.bytes_on_disk(), file_bytes);
}

#[test]
fn corruption_quarantines_all_later_segments() {
    let dir = TempDir::new().unwrap();
    let options = JournalOptions {
        segment_max_bytes: 40,
        ..JournalOptions::default()
    };
    let mut journal = Journal::create(dir.path(), JournalId(Uuid::now_v7()), options).unwrap();
    for _ in 0..6 {
        journal.append(b"data").unwrap();
    }
    drop(journal);
    let paths = segments(dir.path());
    assert_eq!(paths.len(), 3);
    let mut first = fs::read(&paths[0]).unwrap();
    first[20 + RECORD_HEADER_BYTES] ^= 1;
    fs::write(&paths[0], &first).unwrap();
    let tails = [
        first[20..].to_vec(),
        fs::read(&paths[1]).unwrap(),
        fs::read(&paths[2]).unwrap(),
    ];
    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(journal.last_seq(), 1);
    let tail = report.corrupted_tail.unwrap();
    assert_eq!(tail.from_seq, 2);
    assert_eq!(
        tail.bytes,
        tails.iter().map(|bytes| bytes.len() as u64).sum::<u64>()
    );
    assert_eq!(segments(dir.path()).len(), 1);
    for (index, (path, expected)) in paths.iter().zip(tails).enumerate() {
        let offset = if index == 0 { 20 } else { 0 };
        let name = format!(
            "{}-{offset}.bin",
            path.file_name().unwrap().to_str().unwrap()
        );
        assert_eq!(
            fs::read(dir.path().join("quarantine").join(name)).unwrap(),
            expected
        );
    }
    drop(journal);
    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(journal.last_seq(), 1);
    assert!(report.corrupted_tail.is_none());
}

#[test]
fn bad_length_and_sequence_end_the_valid_prefix() {
    for field in [0, 8] {
        let dir = TempDir::new().unwrap();
        let mut journal = create(dir.path());
        journal.append(b"one").unwrap();
        journal.append(b"two").unwrap();
        drop(journal);
        let path = segments(dir.path()).remove(0);
        let mut bytes = fs::read(&path).unwrap();
        if field == 0 {
            bytes[19..23].copy_from_slice(&u32::MAX.to_le_bytes());
        } else {
            bytes[27..35].copy_from_slice(&9u64.to_le_bytes());
            let checksum = crc32c::crc32c(&bytes[27..]);
            bytes[23..27].copy_from_slice(&checksum.to_le_bytes());
        }
        fs::write(path, bytes).unwrap();
        let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
        assert_eq!(journal.last_seq(), 1);
        assert_eq!(report.corrupted_tail.unwrap().from_seq, 2);
    }
}

#[test]
fn read_budget_returns_at_least_one_record() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"12345").unwrap();
    journal.append(b"678").unwrap();
    assert_records(&journal.read_from(1, 0).unwrap(), &[(1, b"12345")]);
    assert_records(&journal.read_from(1, 7).unwrap(), &[(1, b"12345")]);
    assert_eq!(journal.read_from(1, 8).unwrap().len(), 2);
    assert!(journal.read_from(3, 0).unwrap().is_empty());
}

#[test]
fn read_budget_excludes_empty_records_after_an_oversized_first_record() {
    let dir = TempDir::new().unwrap();
    let options = JournalOptions {
        segment_max_bytes: 0,
        ..JournalOptions::default()
    };
    let mut journal = Journal::create(dir.path(), JournalId(Uuid::now_v7()), options).unwrap();
    journal.append(b"12345").unwrap();
    journal.append(b"").unwrap();
    journal.append(b"").unwrap();
    journal.append(b"6").unwrap();
    for budget in [0, 4] {
        assert_records(&journal.read_from(1, budget).unwrap(), &[(1, b"12345")]);
    }
    assert_records(
        &journal.read_from(1, 5).unwrap(),
        &[(1, b"12345"), (2, b""), (3, b"")],
    );
    assert_records(&journal.read_from(2, 0).unwrap(), &[(2, b""), (3, b"")]);
    assert_eq!(journal.read_from(1, 6).unwrap().len(), 4);
}

#[test]
fn reopen_adopts_segment_left_by_interrupted_creation() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    drop(journal);
    let pending_segment = dir.path().join("seg-00000000000000000002.log");
    fs::write(&pending_segment, b"").unwrap();
    let (mut journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert!(report.corrupted_tail.is_none());
    assert_eq!(journal.last_seq(), 1);
    assert_eq!(journal.append(b"two").unwrap(), 2);
    assert_eq!(fs::metadata(pending_segment).unwrap().len(), 19);
    drop(journal);
    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert!(report.corrupted_tail.is_none());
    assert_records(
        &journal.read_from(1, usize::MAX).unwrap(),
        &[(1, b"one"), (2, b"two")],
    );
}

#[test]
fn recovery_with_preexisting_quarantine_preserves_tail_and_later_segments() {
    let dir = TempDir::new().unwrap();
    let options = JournalOptions {
        segment_max_bytes: 20,
        ..JournalOptions::default()
    };
    let mut journal = Journal::create(dir.path(), JournalId(Uuid::now_v7()), options).unwrap();
    for payload in [b"one", b"two", b"end"] {
        journal.append(payload).unwrap();
    }
    drop(journal);
    let paths = segments(dir.path());
    let mut tail = fs::read(&paths[1]).unwrap();
    tail[RECORD_HEADER_BYTES] ^= 1;
    fs::write(&paths[1], &tail).unwrap();
    let later = fs::read(&paths[2]).unwrap();
    let quarantine = dir.path().join("quarantine");
    fs::create_dir(&quarantine).unwrap();
    let (journal, report) = Journal::open(dir.path(), options).unwrap();
    let report = report.corrupted_tail.unwrap();
    assert_eq!(report.from_seq, 2);
    assert_eq!(report.bytes, (tail.len() + later.len()) as u64);
    assert_eq!(fs::read(report.quarantine_path).unwrap(), tail);
    assert_eq!(
        fs::read(quarantine.join(format!(
            "{}-0.bin",
            paths[2].file_name().unwrap().to_str().unwrap()
        )))
        .unwrap(),
        later,
    );
    assert_eq!(fs::metadata(&paths[1]).unwrap().len(), 0);
    assert!(!paths[2].exists());
    assert_records(&journal.read_from(1, usize::MAX).unwrap(), &[(1, b"one")]);
}

#[test]
fn corruption_without_local_ack_durably_blocks_sequence_reuse() {
    let dir = TempDir::new().unwrap();
    let options = JournalOptions {
        segment_max_bytes: 20,
        ..JournalOptions::default()
    };
    let mut journal = Journal::create(dir.path(), JournalId(Uuid::now_v7()), options).unwrap();
    let id = journal.id();
    journal.append(b"one").unwrap();
    journal.append(b"two").unwrap();
    journal.append(b"end").unwrap();
    drop(journal);
    let path = segments(dir.path()).remove(2);
    let mut bytes = fs::read(&path).unwrap();
    bytes[RECORD_HEADER_BYTES] ^= 1;
    fs::write(path, bytes).unwrap();
    let (mut journal, report) = Journal::open(dir.path(), options).unwrap();
    assert_eq!(report.corrupted_tail.unwrap().from_seq, 3);
    assert_eq!(journal.acked_seq(), 0);
    assert_eq!(journal.is_sealed(), Some(3));
    assert!(matches!(
        journal.append(b"replacement"),
        Err(JournalError::Sealed { from_seq: 3 })
    ));
    assert!(matches!(
        journal.append_batch(&[b"replacement"]),
        Err(JournalError::Sealed { from_seq: 3 })
    ));
    let mut expected_seal = 3u64.to_le_bytes().to_vec();
    expected_seal.extend_from_slice(&crc32c::crc32c(&expected_seal).to_le_bytes());
    assert_eq!(fs::read(dir.path().join("sealed")).unwrap(), expected_seal);
    assert_eq!(journal.bytes_on_disk(), 28 + 12 + 12 + 38);
    assert_records(
        &journal.read_from(1, usize::MAX).unwrap(),
        &[(1, b"one"), (2, b"two")],
    );
    journal.ack(1).unwrap();
    journal.ack(2).unwrap();
    assert_eq!(journal.compact().unwrap(), 38);
    assert_eq!(journal.first_seq(), 3);
    drop(journal);
    let (mut journal, report) = Journal::open(dir.path(), options).unwrap();
    assert!(report.corrupted_tail.is_none());
    assert_eq!(journal.id(), id);
    assert_eq!(journal.last_seq(), 2);
    assert_eq!(journal.acked_seq(), 2);
    assert_eq!(journal.is_sealed(), Some(3));
    assert!(matches!(
        journal.append_batch(&[b"replacement"]),
        Err(JournalError::Sealed { from_seq: 3 })
    ));
    assert!(matches!(
        journal.append_batch(&[]),
        Err(JournalError::Sealed { from_seq: 3 })
    ));
    assert!(journal.read_from(3, 0).unwrap().is_empty());
    assert_eq!(journal.compact().unwrap(), 0);
}

#[test]
fn seal_publication_failure_keeps_original_tail_for_retry() {
    let dir = TempDir::new().unwrap();
    let options = JournalOptions {
        segment_max_bytes: 20,
        ..JournalOptions::default()
    };
    let mut journal = Journal::create(dir.path(), JournalId(Uuid::now_v7()), options).unwrap();
    journal.append(b"one").unwrap();
    journal.append(b"two").unwrap();
    drop(journal);
    let paths = segments(dir.path());
    let mut first = fs::read(&paths[0]).unwrap();
    first[RECORD_HEADER_BYTES] ^= 1;
    fs::write(&paths[0], &first).unwrap();
    let later = fs::read(&paths[1]).unwrap();
    let temporary = dir.path().join("sealed.tmp");
    fs::create_dir(&temporary).unwrap();
    assert!(matches!(
        Journal::open(dir.path(), options),
        Err(JournalError::Io(_))
    ));
    assert_eq!(fs::read(&paths[0]).unwrap(), first);
    assert_eq!(fs::read(&paths[1]).unwrap(), later);
    assert!(!dir.path().join("sealed").exists());
    fs::remove_dir(temporary).unwrap();
    let (mut journal, report) = Journal::open(dir.path(), options).unwrap();
    assert_eq!(report.corrupted_tail.unwrap().from_seq, 1);
    assert_eq!(journal.last_seq(), 0);
    assert_eq!(journal.is_sealed(), Some(1));
    assert!(journal.read_from(1, 0).unwrap().is_empty());
    assert!(matches!(
        journal.append(b"replacement"),
        Err(JournalError::Sealed { from_seq: 1 })
    ));
}

#[test]
fn failed_quarantine_keeps_durable_seal_and_original_tail() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    journal.append(b"two").unwrap();
    drop(journal);
    let path = segments(dir.path()).remove(0);
    let mut bytes = fs::read(&path).unwrap();
    bytes[19 + RECORD_HEADER_BYTES] ^= 1;
    fs::write(&path, &bytes).unwrap();
    let quarantine = dir.path().join("quarantine");
    fs::write(&quarantine, b"blocked").unwrap();
    assert!(matches!(
        Journal::open(dir.path(), JournalOptions::default()),
        Err(JournalError::Io(_))
    ));
    assert!(dir.path().join("sealed").is_file());
    assert_eq!(fs::read(&path).unwrap(), bytes);
    fs::remove_file(quarantine).unwrap();
    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(report.corrupted_tail.unwrap().from_seq, 2);
    assert_eq!(journal.is_sealed(), Some(2));
    assert_records(&journal.read_from(1, usize::MAX).unwrap(), &[(1, b"one")]);
}

#[test]
fn sealed_metadata_is_validated_and_temporary_seal_is_ignored() {
    let dir = TempDir::new().unwrap();
    let journal = create(dir.path());
    drop(journal);
    fs::write(dir.path().join("sealed.tmp"), b"interrupted seal").unwrap();
    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(journal.is_sealed(), None);
    assert!(report.corrupted_tail.is_none());
    drop(journal);
    let zero = fs::read(dir.path().join("ack")).unwrap();
    let mut bad_crc = zero.clone();
    bad_crc[0] = 1;
    let seal = dir.path().join("sealed");
    for bytes in [Vec::new(), zero, bad_crc] {
        fs::write(&seal, bytes).unwrap();
        assert!(matches!(
            Journal::open(dir.path(), JournalOptions::default()),
            Err(JournalError::NotAJournal)
        ));
    }
}

#[test]
fn full_compaction_preserves_sequence_after_reopen() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    journal.append(b"two").unwrap();
    journal.ack(2).unwrap();
    assert_eq!(journal.compact().unwrap(), 38);
    assert_eq!(journal.first_seq(), 3);
    assert_eq!(journal.last_seq(), 2);
    assert!(journal.read_from(3, usize::MAX).unwrap().is_empty());
    drop(journal);
    let (mut journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(journal.first_seq(), 3);
    assert_eq!(journal.last_seq(), 2);
    assert_eq!(journal.acked_seq(), 2);
    assert!(report.corrupted_tail.is_none());
    assert_eq!(journal.append(b"three").unwrap(), 3);
}

#[test]
fn invalid_batch_is_rejected_before_any_write() {
    let dir = TempDir::new().unwrap();
    let options = JournalOptions {
        max_record_bytes: 4,
        ..JournalOptions::default()
    };
    let mut journal = Journal::create(dir.path(), JournalId(Uuid::now_v7()), options).unwrap();
    let before = journal.bytes_on_disk();
    assert!(matches!(
        journal.append_batch(&[b"okay".as_slice(), b"too large"]),
        Err(JournalError::RecordTooLarge { .. })
    ));
    assert_eq!(journal.last_seq(), 0);
    assert_eq!(journal.bytes_on_disk(), before);
    assert!(
        matches!(journal.append_batch(&[]), Err(JournalError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidInput)
    );
    assert_eq!(journal.append(b"").unwrap(), 1);
}

#[test]
fn metadata_corruption_is_rejected_without_repair() {
    let dir = TempDir::new().unwrap();
    assert!(matches!(
        Journal::open(dir.path(), JournalOptions::default()),
        Err(JournalError::NotAJournal)
    ));
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    journal.ack(1).unwrap();
    drop(journal);
    let header_path = dir.path().join("header");
    let header = fs::read(&header_path).unwrap();
    let mut invalid_version = header.clone();
    invalid_version[4..8].copy_from_slice(&2u32.to_le_bytes());
    fs::write(&header_path, invalid_version).unwrap();
    assert!(matches!(
        Journal::open(dir.path(), JournalOptions::default()),
        Err(JournalError::UnsupportedVersion(2))
    ));
    fs::write(&header_path, b"invalid").unwrap();
    assert!(matches!(
        Journal::open(dir.path(), JournalOptions::default()),
        Err(JournalError::NotAJournal)
    ));
    fs::write(&header_path, header).unwrap();
    let mut ack = OpenOptions::new()
        .write(true)
        .open(dir.path().join("ack"))
        .unwrap();
    ack.seek(SeekFrom::Start(0)).unwrap();
    ack.write_all(&[2]).unwrap();
    assert!(matches!(
        Journal::open(dir.path(), JournalOptions::default()),
        Err(JournalError::NotAJournal)
    ));
}

#[test]
fn missing_middle_segment_recovers_a_sealed_prefix() {
    let dir = TempDir::new().unwrap();
    let options = JournalOptions {
        segment_max_bytes: 40,
        ..JournalOptions::default()
    };
    let mut journal = Journal::create(dir.path(), JournalId(Uuid::now_v7()), options).unwrap();
    for _ in 0..6 {
        journal.append(b"data").unwrap();
    }
    drop(journal);
    let paths = segments(dir.path());
    fs::remove_file(&paths[1]).unwrap();
    let (mut journal, report) = Journal::open(dir.path(), options).unwrap();
    assert_eq!(journal.last_seq(), 2);
    assert_eq!(report.corrupted_tail.unwrap().from_seq, 3);
    assert_eq!(journal.is_sealed(), Some(3));
    assert!(matches!(
        journal.append(b"replacement"),
        Err(JournalError::Sealed { from_seq: 3 })
    ));
    drop(journal);
    let (journal, report) = Journal::open(dir.path(), options).unwrap();
    assert_eq!(journal.last_seq(), 2);
    assert_eq!(journal.is_sealed(), Some(3));
    assert_records(
        &journal.read_from(1, usize::MAX).unwrap(),
        &[(1, b"data"), (2, b"data")],
    );
    assert!(report.corrupted_tail.is_none());
}

#[test]
fn quarantine_preserves_previous_and_interrupted_recoveries() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    journal.append(b"two").unwrap();
    drop(journal);
    let segment = segments(dir.path()).remove(0);
    let mut bytes = fs::read(&segment).unwrap();
    bytes[19 + RECORD_HEADER_BYTES] ^= 1;
    fs::write(&segment, &bytes).unwrap();
    let base = dir.path().join("quarantine");
    fs::create_dir(&base).unwrap();
    let name = format!("{}-19.bin", segment.file_name().unwrap().to_str().unwrap());
    let temporary = base.join(format!("{name}.tmp"));
    fs::write(&temporary, b"interrupted recovery").unwrap();
    let (mut journal, first_report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    let first_path = first_report.corrupted_tail.unwrap().quarantine_path;
    let first_bytes = fs::read(&first_path).unwrap();
    assert!(matches!(
        journal.append(b"different"),
        Err(JournalError::Sealed { from_seq: 2 })
    ));
    drop(journal);
    bytes[19 + RECORD_HEADER_BYTES] ^= 2;
    fs::write(&segment, bytes).unwrap();
    let (journal, second_report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    let second_path = second_report.corrupted_tail.unwrap().quarantine_path;
    assert_eq!(journal.last_seq(), 1);
    assert_eq!(journal.is_sealed(), Some(2));
    assert_ne!(first_path, second_path);
    assert_eq!(fs::read(first_path).unwrap(), first_bytes);
    assert_eq!(fs::read(temporary).unwrap(), b"interrupted recovery");
    assert_ne!(fs::read(second_path).unwrap(), first_bytes);
}

#[test]
fn batch_rotates_as_a_unit_even_beyond_segment_target() {
    let dir = TempDir::new().unwrap();
    let options = JournalOptions {
        segment_max_bytes: 40,
        ..JournalOptions::default()
    };
    let mut journal = Journal::create(dir.path(), JournalId(Uuid::now_v7()), options).unwrap();
    journal.append(b"data").unwrap();
    assert_eq!(
        journal.append_batch(&[b"data", b"data", b"data"]).unwrap(),
        2..=4
    );
    let paths = segments(dir.path());
    assert_eq!(paths.len(), 2);
    assert_eq!(fs::metadata(&paths[0]).unwrap().len(), 20);
    assert_eq!(fs::metadata(&paths[1]).unwrap().len(), 60);
    drop(journal);
    let (journal, report) = Journal::open(dir.path(), options).unwrap();
    assert_eq!(journal.last_seq(), 4);
    assert!(report.corrupted_tail.is_none());
}

#[test]
fn io_failure_requires_reopen_before_more_mutations() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    let temporary = dir.path().join("ack.tmp");
    fs::create_dir(&temporary).unwrap();
    assert!(matches!(journal.ack(1), Err(JournalError::Io(_))));
    assert!(matches!(journal.append(b"two"), Err(JournalError::Io(_))));
    assert!(matches!(journal.compact(), Err(JournalError::Io(_))));
    fs::remove_dir(temporary).unwrap();
    drop(journal);
    let (mut journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(journal.last_seq(), 1);
    assert_eq!(journal.acked_seq(), 0);
    assert!(report.corrupted_tail.is_none());
    assert_eq!(journal.append(b"two").unwrap(), 2);
}

#[test]
fn corruption_preserves_ack_and_blocks_reuse_of_acked_sequences() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    journal.append(b"two").unwrap();
    journal.ack(2).unwrap();
    drop(journal);
    let path = segments(dir.path()).remove(0);
    let mut bytes = fs::read(&path).unwrap();
    bytes[19 + RECORD_HEADER_BYTES] ^= 1;
    fs::write(path, bytes).unwrap();
    let (mut journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(journal.last_seq(), 1);
    assert_eq!(journal.acked_seq(), 2);
    assert_eq!(report.corrupted_tail.unwrap().from_seq, 2);
    assert_eq!(journal.is_sealed(), Some(2));
    assert!(matches!(
        journal.append(b"replacement"),
        Err(JournalError::Sealed { from_seq: 2 })
    ));
    assert_records(&journal.read_from(1, usize::MAX).unwrap(), &[(1, b"one")]);
    journal.ack(1).unwrap();
    assert_eq!(journal.acked_seq(), 2);
    assert_eq!(journal.compact().unwrap(), 19);
    assert_eq!(journal.first_seq(), 2);
    drop(journal);
    let (mut journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert!(report.corrupted_tail.is_none());
    assert_eq!(journal.last_seq(), 1);
    assert_eq!(journal.acked_seq(), 2);
    assert_eq!(journal.is_sealed(), Some(2));
    assert!(journal.read_from(2, 0).unwrap().is_empty());
    assert_eq!(journal.compact().unwrap(), 0);
    assert!(matches!(
        journal.append(b"replacement"),
        Err(JournalError::Sealed { from_seq: 2 })
    ));
}

#[test]
fn reopen_uses_persisted_record_limit() {
    let dir = TempDir::new().unwrap();
    let options = JournalOptions {
        max_record_bytes: 8,
        ..JournalOptions::default()
    };
    let mut journal = Journal::create(dir.path(), JournalId(Uuid::now_v7()), options).unwrap();
    journal.append(b"12345678").unwrap();
    drop(journal);
    for max_record_bytes in [0, 4, 16] {
        let (mut journal, report) = Journal::open(
            dir.path(),
            JournalOptions {
                max_record_bytes,
                ..options
            },
        )
        .unwrap();
        assert!(report.corrupted_tail.is_none());
        assert_eq!(journal.is_sealed(), None);
        assert_records(&journal.read_from(1, 0).unwrap(), &[(1, b"12345678")]);
        assert!(matches!(
            journal.append(b"123456789"),
            Err(JournalError::RecordTooLarge { len: 9, max: 8 })
        ));
        assert_eq!(journal.append(b"12345678").unwrap(), journal.last_seq());
    }
    assert!(!dir.path().join("quarantine").exists());
    assert!(!dir.path().join("sealed").exists());
}

#[test]
fn open_validates_lengths_against_header_limit() {
    let dir = TempDir::new().unwrap();
    let options = JournalOptions {
        max_record_bytes: 4,
        ..JournalOptions::default()
    };
    let mut journal = Journal::create(dir.path(), JournalId(Uuid::now_v7()), options).unwrap();
    journal.append(b"one").unwrap();
    drop(journal);
    let mut record = 5u32.to_le_bytes().to_vec();
    let mut protected = 2u64.to_le_bytes().to_vec();
    protected.extend_from_slice(b"12345");
    record.extend_from_slice(&crc32c::crc32c(&protected).to_le_bytes());
    record.extend_from_slice(&protected);
    OpenOptions::new()
        .append(true)
        .open(&segments(dir.path())[0])
        .unwrap()
        .write_all(&record)
        .unwrap();
    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(journal.last_seq(), 1);
    assert_eq!(journal.is_sealed(), Some(2));
    assert_eq!(
        fs::read(report.corrupted_tail.unwrap().quarantine_path).unwrap(),
        record
    );
}

#[test]
fn exclusive_lock_blocks_other_processes_and_releases_on_drop() {
    const CHILD_DIR: &str = "CANTERLOT_JOURNAL_LOCK_REGRESSION_DIR";
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        let dir = Path::new(&dir);
        assert!(matches!(
            Journal::open(dir, JournalOptions::default()),
            Err(JournalError::Locked)
        ));
        assert!(matches!(
            Journal::create(dir, JournalId(Uuid::now_v7()), JournalOptions::default()),
            Err(JournalError::Locked)
        ));
        return;
    }
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "exclusive_lock_blocks_other_processes_and_releases_on_drop",
            "--nocapture",
        ])
        .env(CHILD_DIR, dir.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(matches!(
        Journal::open(dir.path(), JournalOptions::default()),
        Err(JournalError::Locked)
    ));
    assert!(matches!(
        Journal::create(
            dir.path(),
            JournalId(Uuid::now_v7()),
            JournalOptions::default()
        ),
        Err(JournalError::Locked)
    ));
    drop(journal);
    let (mut journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert!(report.corrupted_tail.is_none());
    assert_eq!(journal.last_seq(), 1);
    assert_eq!(journal.append(b"two").unwrap(), 2);
    assert!(matches!(
        Journal::open(dir.path(), JournalOptions::default()),
        Err(JournalError::Locked)
    ));
    drop(journal);
    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert!(report.corrupted_tail.is_none());
    assert_eq!(journal.last_seq(), 2);
}

type DirState = BTreeMap<String, (Vec<u8>, SystemTime)>;

fn dir_state(dir: &Path) -> (DirState, SystemTime) {
    let files = fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            let modified = entry.metadata().unwrap().modified().unwrap();
            let bytes = if entry.file_type().unwrap().is_file() {
                fs::read(entry.path()).unwrap()
            } else {
                Vec::new()
            };
            (name, (bytes, modified))
        })
        .collect();
    (files, fs::metadata(dir).unwrap().modified().unwrap())
}

fn small_segments() -> JournalOptions {
    JournalOptions {
        segment_max_bytes: 60,
        ..JournalOptions::default()
    }
}

#[test]
fn read_only_open_does_not_take_the_lock_or_mutate() {
    let dir = TempDir::new().unwrap();
    let mut writer =
        Journal::create(dir.path(), JournalId(Uuid::now_v7()), small_segments()).unwrap();
    for _ in 0..6 {
        writer.append(b"data").unwrap();
    }
    writer.ack(2).unwrap();
    let before = dir_state(dir.path());

    let view = Journal::open_read_only(dir.path()).unwrap();
    let second = Journal::open_read_only(dir.path()).unwrap();
    assert_eq!(view.id(), writer.id());
    assert_eq!(
        (view.first_seq(), view.last_seq(), view.acked_seq()),
        (1, 6, 2)
    );
    assert_eq!(view.read_from(3, usize::MAX).unwrap().len(), 4);
    assert_eq!(second.last_seq(), 6);
    assert_eq!(dir_state(dir.path()), before);

    assert_eq!(writer.append(b"after").unwrap(), 7);
    writer.ack(5).unwrap();
    writer.compact().unwrap();
    assert!(matches!(
        Journal::open(dir.path(), small_segments()),
        Err(JournalError::Locked)
    ));
    assert_eq!(view.last_seq(), 6);
    let fresh = Journal::open_read_only(dir.path()).unwrap();
    assert_eq!((fresh.last_seq(), fresh.acked_seq()), (7, 5));
    drop((view, second, fresh));

    let copy = TempDir::new().unwrap();
    copy_journal(dir.path(), copy.path());
    fs::remove_file(copy.path().join("lock")).unwrap();
    let before = dir_state(copy.path());
    let view = Journal::open_read_only(copy.path()).unwrap();
    assert_eq!(view.last_seq(), 7);
    assert!(!copy.path().join("lock").exists());
    assert_eq!(dir_state(copy.path()), before);
}

#[test]
fn read_only_sees_complete_records_and_ignores_a_torn_tail() {
    let dir = TempDir::new().unwrap();
    let mut writer = create(dir.path());
    writer.append(b"one").unwrap();
    writer.append(b"two-two").unwrap();
    let segment = segments(dir.path()).remove(0);
    let end_two = fs::metadata(&segment).unwrap().len();
    writer.append(b"third payload").unwrap();
    let full = fs::read(&segment).unwrap();

    for length in end_two..full.len() as u64 {
        OpenOptions::new()
            .write(true)
            .open(&segment)
            .unwrap()
            .set_len(length)
            .unwrap();
        let before = dir_state(dir.path());
        let view = Journal::open_read_only(dir.path()).unwrap();
        assert_eq!(view.last_seq(), 2, "length {length}");
        assert_eq!(view.incomplete(), length > end_two, "length {length}");
        assert_records(
            &view.read_from(1, usize::MAX).unwrap(),
            &[(1, b"one"), (2, b"two-two")],
        );
        assert!(view.read_from(3, usize::MAX).unwrap().is_empty());
        assert_eq!(dir_state(dir.path()), before);
        assert!(!dir.path().join("quarantine").exists());
        assert!(!dir.path().join("sealed").exists());
    }

    let mut flipped = full.clone();
    *flipped.last_mut().unwrap() ^= 1;
    fs::write(&segment, &flipped).unwrap();
    assert_eq!(Journal::open_read_only(dir.path()).unwrap().last_seq(), 2);

    fs::write(&segment, &full).unwrap();
    let view = Journal::open_read_only(dir.path()).unwrap();
    assert_eq!(view.last_seq(), 3);
    assert_records(
        &view.read_from(2, usize::MAX).unwrap(),
        &[(2, b"two-two"), (3, b"third payload")],
    );
}

#[test]
fn read_only_ignores_a_torn_tail_in_the_last_of_several_segments() {
    let dir = TempDir::new().unwrap();
    let mut writer =
        Journal::create(dir.path(), JournalId(Uuid::now_v7()), small_segments()).unwrap();
    for _ in 0..5 {
        writer.append(b"data").unwrap();
    }
    let paths = segments(dir.path());
    assert_eq!(paths.len(), 2);
    let full = fs::read(&paths[1]).unwrap();
    for (length, expected_last) in [(0, 3), (7, 3), (20, 4), (27, 4)] {
        fs::write(&paths[1], &full[..length]).unwrap();
        let view = Journal::open_read_only(dir.path()).unwrap();
        assert_eq!(view.last_seq(), expected_last, "length {length}");
        assert_eq!(
            view.read_from(1, usize::MAX).unwrap().len() as u64,
            expected_last
        );
    }
}

#[test]
fn read_only_respects_ack_and_compaction() {
    let dir = TempDir::new().unwrap();
    let mut writer =
        Journal::create(dir.path(), JournalId(Uuid::now_v7()), small_segments()).unwrap();
    for _ in 0..10 {
        writer.append(b"data").unwrap();
    }
    writer.ack(5).unwrap();
    let view = Journal::open_read_only(dir.path()).unwrap();
    assert_eq!(
        (view.first_seq(), view.last_seq(), view.acked_seq()),
        (1, 10, 5)
    );
    let unacked = view.read_from(view.acked_seq() + 1, usize::MAX).unwrap();
    assert_eq!(
        unacked.iter().map(|r| r.seq).collect::<Vec<_>>(),
        (6..=10).collect::<Vec<_>>()
    );
    drop(view);

    assert!(writer.compact().unwrap() > 0);
    let first = writer.first_seq();
    assert!(first > 1);
    let view = Journal::open_read_only(dir.path()).unwrap();
    assert_eq!(view.first_seq(), first);
    assert_eq!(view.acked_seq(), 5);
    assert!(view.first_seq() <= view.acked_seq() + 1);
    assert!(matches!(
        view.read_from(first - 1, usize::MAX),
        Err(JournalError::SeqCompacted { requested, first: reported })
            if requested == first - 1 && reported == first
    ));
    let head = view.read_from(view.acked_seq() + 1, 0).unwrap();
    assert_eq!(head.len(), 1);
    assert_eq!((head[0].seq, head[0].payload.as_slice()), (6, &b"data"[..]));
    drop(view);

    writer.ack(10).unwrap();
    writer.compact().unwrap();
    let view = Journal::open_read_only(dir.path()).unwrap();
    assert_eq!(
        (view.first_seq(), view.last_seq(), view.acked_seq()),
        (11, 10, 10)
    );
    assert!(view.read_from(11, usize::MAX).unwrap().is_empty());
    assert_eq!(writer.append(b"next").unwrap(), 11);
    let view = Journal::open_read_only(dir.path()).unwrap();
    assert_records(&view.read_from(11, usize::MAX).unwrap(), &[(11, b"next")]);
}

#[test]
fn read_only_reports_corruption_before_the_tail() {
    let dir = TempDir::new().unwrap();
    let mut writer =
        Journal::create(dir.path(), JournalId(Uuid::now_v7()), small_segments()).unwrap();
    for _ in 0..7 {
        writer.append(b"data").unwrap();
    }
    drop(writer);
    let paths = segments(dir.path());
    assert_eq!(paths.len(), 3);

    let mut first = fs::read(&paths[0]).unwrap();
    first[20 + RECORD_HEADER_BYTES] ^= 1;
    let original = fs::read(&paths[0]).unwrap();
    fs::write(&paths[0], &first).unwrap();
    assert!(matches!(
        Journal::open_read_only(dir.path()),
        Err(JournalError::Corrupted { from_seq: 2 })
    ));
    fs::write(&paths[0], &original).unwrap();

    let middle = fs::read(&paths[1]).unwrap();
    fs::remove_file(&paths[1]).unwrap();
    assert!(matches!(
        Journal::open_read_only(dir.path()),
        Err(JournalError::Corrupted { from_seq: 4 })
    ));
    fs::write(&paths[1], &middle).unwrap();
    assert_eq!(Journal::open_read_only(dir.path()).unwrap().last_seq(), 7);
}

#[test]
fn read_only_rejects_non_journals() {
    let dir = TempDir::new().unwrap();
    assert!(matches!(
        Journal::open_read_only(dir.path()),
        Err(JournalError::NotAJournal)
    ));
    assert!(matches!(
        Journal::open_read_only(&dir.path().join("missing")),
        Err(JournalError::NotAJournal)
    ));
}

#[test]
fn read_only_tolerates_a_concurrent_appender() {
    const TOTAL: u64 = 400;
    let dir = TempDir::new().unwrap();
    let options = JournalOptions {
        segment_max_bytes: 512,
        ..JournalOptions::default()
    };
    let mut writer = Journal::create(dir.path(), JournalId(Uuid::now_v7()), options).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let handle = std::thread::spawn({
        let done = Arc::clone(&done);
        move || {
            for seq in 1..=TOTAL {
                assert_eq!(
                    writer.append(format!("record-{seq}").as_bytes()).unwrap(),
                    seq
                );
                if seq % 25 == 0 {
                    writer.ack(seq - 10).unwrap();
                    writer.compact().unwrap();
                }
            }
            done.store(true, Ordering::Release);
        }
    });
    let mut seen = 0;
    loop {
        let finished = done.load(Ordering::Acquire);
        let view = Journal::open_read_only(dir.path()).unwrap();
        assert!(view.last_seq() >= seen);
        seen = view.last_seq();
        match view.read_from(view.first_seq(), usize::MAX) {
            Ok(records) => {
                let expected = view.first_seq()..=view.last_seq();
                assert_eq!(records.len() as u64, expected.end() + 1 - expected.start());
                for (record, seq) in records.iter().zip(expected) {
                    assert_eq!(record.seq, seq);
                    assert_eq!(record.payload, format!("record-{seq}").as_bytes());
                }
            }
            Err(JournalError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("unexpected read error: {error}"),
        }
        if finished {
            break;
        }
    }
    handle.join().unwrap();
    assert_eq!(seen, TOTAL);
}

/// Журнал, обрезанный хранилищем до сохранённого ACK: номер 2 мог быть уже у
/// получателя, поэтому новый номер 2 не выдаётся, пока точка обрезки не сверена.
fn truncated_journal(dir: &Path) -> PathBuf {
    let mut journal = create(dir);
    journal.append(b"one").unwrap();
    journal.append(b"two").unwrap();
    journal.append(b"three").unwrap();
    journal.ack(1).unwrap();
    drop(journal);
    let path = segments(dir).remove(0);
    let mut bytes = fs::read(&path).unwrap();
    // Записи 2 и 3 стёрты не по границе: остался целый префикс и обрывок записи 2.
    let end_one = RECORD_HEADER_BYTES as u64 + 3;
    bytes.truncate((end_one + 5) as usize);
    fs::write(&path, &bytes).unwrap();
    path
}

#[test]
fn truncation_marker_blocks_new_records_until_it_is_resolved() {
    let dir = TempDir::new().unwrap();
    truncated_journal(dir.path());
    let (mut journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(report.truncated_from, Some(1));
    assert_eq!(journal.truncated_from(), Some(1));
    assert_eq!(journal.last_seq(), 1);
    assert_eq!(
        journal.append(b"replacement").unwrap_err().to_string(),
        "journal tail above sequence 1 is lost; reconcile before writing"
    );

    // Сверка, не открывая журнал: так видит потерю хвоста тот, кто ещё не взял замок.
    let pending = canterlot_journal::pending_truncation(dir.path())
        .unwrap()
        .unwrap();
    assert_eq!(pending.last_intact_seq, 1);
    assert_eq!(pending.acked_seq, 1);

    journal
        .resolve_truncation(TruncationDecision::Resume)
        .unwrap();
    assert_eq!(journal.append(b"replacement").unwrap(), 2);
    assert_eq!(journal.last_seq(), 2);
}

#[test]
fn truncation_above_the_peer_cursor_seals_and_never_renumbers() {
    let dir = TempDir::new().unwrap();
    truncated_journal(dir.path());
    let (mut journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(report.truncated_from, Some(1));
    journal
        .resolve_truncation(TruncationDecision::Seal)
        .unwrap();
    assert_eq!(journal.is_sealed(), Some(2));
    assert_eq!(journal.truncated_from(), None);
    assert!(matches!(
        journal.append(b"replacement"),
        Err(JournalError::Sealed { from_seq: 2 })
    ));
    drop(journal);

    // Печать переживает переоткрытие: номер 2 больше не выдаётся.
    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert!(report.corrupted_tail.is_none());
    assert_eq!(report.truncated_from, None);
    assert_eq!(journal.is_sealed(), Some(2));
}

#[test]
fn unresolved_truncation_survives_a_crash_and_is_reported_again() {
    let dir = TempDir::new().unwrap();
    truncated_journal(dir.path());
    {
        let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
        assert_eq!(report.truncated_from, Some(1));
        drop(journal);
    }
    let (mut journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert!(report.corrupted_tail.is_none());
    assert_eq!(report.truncated_from, Some(1));
    assert!(matches!(
        journal.append(b"replacement"),
        Err(JournalError::Truncated { last_seq: 1 })
    ));
    journal
        .resolve_truncation(TruncationDecision::Resume)
        .unwrap();
    assert_eq!(journal.append(b"replacement").unwrap(), 2);
}

#[test]
fn resolve_truncation_at_writes_the_decision_without_opening_the_journal() {
    let dir = TempDir::new().unwrap();
    truncated_journal(dir.path());
    // Снимок только для чтения называет последнюю целую запись без замка и записи.
    let view = Journal::open_read_only(dir.path()).unwrap();
    assert_eq!(view.last_seq(), 1);
    canterlot_journal::resolve_truncation_at(dir.path(), view.last_seq(), TruncationDecision::Seal)
        .unwrap();
    assert!(dir.path().join("sealed").is_file());
    drop(view);
    let (journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(report.truncated_from, None);
    assert_eq!(journal.is_sealed(), Some(2));

    let other = TempDir::new().unwrap();
    truncated_journal(other.path());
    canterlot_journal::resolve_truncation_at(other.path(), 1, TruncationDecision::Resume).unwrap();
    assert!(!other.path().join("truncated").exists());
    // Снимок по-прежнему неполон: хвост не вернулся. Сверка лишь разрешает писателю
    // продолжить нумерацию, если он откроет журнал снова.
    assert!(Journal::open_read_only(other.path()).unwrap().incomplete());
}

#[test]
fn read_only_snapshot_of_a_truncated_journal_is_incomplete() {
    let dir = TempDir::new().unwrap();
    truncated_journal(dir.path());
    let view = Journal::open_read_only(dir.path()).unwrap();
    assert!(view.incomplete());
    assert_eq!(view.last_seq(), 1);
    assert_records(&view.read_from(1, usize::MAX).unwrap(), &[(1, b"one")]);
}

/// Сверка и печать не возвращают хвост: снимок после них обязан остаться неполным,
/// иначе объявление потерянного журнала вернуло бы ввод в очередь.
#[test]
fn read_only_snapshot_stays_incomplete_after_reconciliation_or_seal() {
    let resumed = TempDir::new().unwrap();
    truncated_journal(resumed.path());
    canterlot_journal::resolve_truncation_at(resumed.path(), 1, TruncationDecision::Resume)
        .unwrap();
    assert!(!resumed.path().join("truncated").exists());
    assert!(
        Journal::open_read_only(resumed.path())
            .unwrap()
            .incomplete()
    );

    let sealed = TempDir::new().unwrap();
    truncated_journal(sealed.path());
    canterlot_journal::resolve_truncation_at(sealed.path(), 1, TruncationDecision::Seal).unwrap();
    assert!(sealed.path().join("sealed").is_file());
    assert!(Journal::open_read_only(sealed.path()).unwrap().incomplete());

    // Карантин тоже переживает сверку: скопированного хвоста в журнале уже нет.
    let quarantined = TempDir::new().unwrap();
    created_with_records(quarantined.path());
    let segment = segments(quarantined.path()).remove(0);
    let mut bytes = fs::read(&segment).unwrap();
    bytes.truncate(bytes.len() - 3);
    fs::write(&segment, &bytes).unwrap();
    let (journal, report) = Journal::open(quarantined.path(), JournalOptions::default()).unwrap();
    assert!(report.corrupted_tail.is_some());
    assert!(journal.truncated_from().is_some());
    drop(journal);
    assert!(
        Journal::open_read_only(quarantined.path())
            .unwrap()
            .incomplete()
    );
}

fn created_with_records(dir: &Path) {
    let mut journal = create(dir);
    journal.append(b"one").unwrap();
    journal.append(b"two").unwrap();
    journal.ack(1).unwrap();
}

/// Ошибка записи с неудавшимся откатом могла оставить байты записи, номер которой
/// ещё не выдавался: `reopen` не должен ставить `truncated` и отказывать в записи.
#[test]
fn reopen_after_a_torn_append_does_not_mark_a_number_that_was_never_issued() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    journal.ack(1).unwrap();
    let segment = segments(dir.path()).remove(0);
    // Первые байты заголовка записи 2: короче заголовка, значит доказуемо оборванный
    // append, хотя его номер так и не был выдан.
    let mut torn = vec![0u8; 5];
    torn[..4].copy_from_slice(&3u32.to_le_bytes());
    torn[4] = 0;
    OpenOptions::new()
        .append(true)
        .open(&segment)
        .unwrap()
        .write_all(&torn)
        .unwrap();

    let report = journal.reopen().unwrap();
    assert_eq!(report.truncated_from, None);
    assert_eq!(journal.truncated_from(), None);
    assert!(!dir.path().join("truncated").exists());
    assert_eq!(journal.append(b"two").unwrap(), 2);
}

/// Целый конец файла ниже курсора получателя: маркера нет, но номера выше чистого
/// конца уже выданы и потеряны, поэтому журнал запечатывается, а не нумеруется заново.
#[test]
fn seal_above_refuses_to_reuse_numbers_after_a_clean_cut() {
    let dir = TempDir::new().unwrap();
    let mut journal = create(dir.path());
    journal.append(b"one").unwrap();
    journal.append(b"two").unwrap();
    journal.append(b"three").unwrap();
    drop(journal);
    let segment = segments(dir.path()).remove(0);
    let boundary = (RECORD_HEADER_BYTES as u64 + 3) * 2;
    let file = OpenOptions::new().write(true).open(&segment).unwrap();
    file.set_len(boundary).unwrap();
    drop(file);

    let (mut journal, report) = Journal::open(dir.path(), JournalOptions::default()).unwrap();
    assert_eq!(report.truncated_from, None);
    assert_eq!(journal.last_seq(), 2);
    journal.seal_above(2).unwrap();
    assert_eq!(journal.is_sealed(), Some(3));
    assert!(matches!(
        journal.append(b"four"),
        Err(JournalError::Sealed { from_seq: 3 })
    ));
}
