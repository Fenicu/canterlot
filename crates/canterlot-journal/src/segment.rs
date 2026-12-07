use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::format::{self, RECORD_HEADER_BYTES, Scanned};
use crate::{CorruptedTail, JournalError, Record};

/// Где и почему проверка сегмента остановилась раньше конца файла.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ScanStop {
    pub offset: u64,
    /// Запись доказуемо оборвана незавершённым append, а не испорчена.
    pub cut: bool,
}

#[derive(Debug)]
pub(crate) struct RecordPosition {
    pub seq: u64,
    pub offset: u64,
    pub len: u32,
}

#[derive(Debug)]
pub(crate) struct Segment {
    pub first_seq: u64,
    pub path: PathBuf,
    pub bytes: u64,
    pub records: Vec<RecordPosition>,
}

impl Segment {
    pub fn create(dir: &Path, first_seq: u64) -> io::Result<Self> {
        let path = dir.join(format!("seg-{first_seq:020}.log"));
        let file = private_file().write(true).create_new(true).open(&path)?;
        file.sync_all()?;
        sync_dir(dir)?;
        Ok(Self {
            first_seq,
            path,
            bytes: 0,
            records: Vec::new(),
        })
    }

    pub fn last_seq(&self) -> u64 {
        self.records
            .last()
            .map_or(self.first_seq - 1, |record| record.seq)
    }

    pub fn scan(
        path: PathBuf,
        first_seq: u64,
        last_valid_seq: &mut u64,
        max_record_bytes: u32,
    ) -> io::Result<(Self, Option<ScanStop>)> {
        let mut file = File::open(&path)?;
        let bytes = file.metadata()?.len();
        let mut segment = Self {
            first_seq,
            path,
            bytes,
            records: Vec::new(),
        };
        let stop = |offset, cut| Some(ScanStop { offset, cut });
        if last_valid_seq.checked_add(1) != Some(first_seq) {
            return Ok((segment, stop(0, false)));
        }
        let mut offset = 0;
        while offset < bytes {
            let record = match format::scan_record(&mut file, bytes - offset, max_record_bytes)? {
                Scanned::Record(record) => record,
                Scanned::Cut => {
                    // Хвост меньше заголовка и предела записи: читается целиком.
                    let mut tail = Vec::new();
                    file.seek(SeekFrom::Start(offset))?;
                    file.read_to_end(&mut tail)?;
                    let expected = last_valid_seq.checked_add(1).unwrap_or(u64::MAX);
                    let torn = format::cut_is_torn(&tail, expected, max_record_bytes);
                    return Ok((segment, stop(offset, torn)));
                }
                Scanned::Invalid => {
                    // Хвост, целиком заполненный нулями, — недописанная запись после потери
                    // питания: файл вырос, а данные не легли. Это тот же оборванный хвост.
                    // Нули посреди сегмента (дальше есть ненулевые байты) остаются порчей.
                    let torn = zero_tail(&mut file, offset)?;
                    return Ok((segment, stop(offset, torn)));
                }
            };
            if last_valid_seq.checked_add(1) != Some(record.seq) {
                return Ok((segment, stop(offset, false)));
            }
            let len = record.payload.len() as u32;
            *last_valid_seq = record.seq;
            segment.records.push(RecordPosition {
                seq: record.seq,
                offset,
                len,
            });
            offset += RECORD_HEADER_BYTES + u64::from(len);
        }
        Ok((segment, None))
    }
}

/// Все ли байты от `offset` до конца файла нулевые. Читает кусками: хвост может быть
/// большим, а важен только первый ненулевой байт.
fn zero_tail(file: &mut File, offset: u64) -> io::Result<bool> {
    file.seek(SeekFrom::Start(offset))?;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(true);
        }
        if buffer[..read].iter().any(|byte| *byte != 0) {
            return Ok(false);
        }
    }
}

pub(crate) fn list(dir: &Path) -> Result<Vec<(u64, PathBuf)>, JournalError> {
    let mut segments = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("seg-") || !name.ends_with(".log") {
            continue;
        }
        let digits = &name[4..name.len() - 4];
        if digits.len() != 20 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(JournalError::NotAJournal);
        }
        let seq = digits
            .parse::<u64>()
            .map_err(|_| JournalError::NotAJournal)?;
        if seq == 0 || !entry.file_type()?.is_file() {
            return Err(JournalError::NotAJournal);
        }
        segments.push((seq, entry.path()));
    }
    segments.sort_unstable_by_key(|(seq, _)| *seq);
    if segments.is_empty() {
        return Err(JournalError::NotAJournal);
    }
    Ok(segments)
}

pub(crate) fn read_metadata(dir: &Path, name: &str) -> Result<Vec<u8>, JournalError> {
    match fs::read(dir.join(name)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(JournalError::NotAJournal),
        result => result.map_err(JournalError::Io),
    }
}

pub(crate) fn read_records(
    segments: &[Segment],
    from_seq: u64,
    max_bytes: usize,
    max_record_bytes: u32,
) -> Result<Vec<Record>, JournalError> {
    let first = segments[0].first_seq;
    if from_seq < first {
        return Err(JournalError::SeqCompacted {
            requested: from_seq,
            first,
        });
    }
    let mut records = Vec::new();
    let mut bytes = 0usize;
    for segment in segments {
        if segment.last_seq() < from_seq {
            continue;
        }
        let mut file = File::open(&segment.path)?;
        for position in segment
            .records
            .iter()
            .filter(|record| record.seq >= from_seq)
        {
            if !records.is_empty()
                && (bytes > max_bytes || position.len as usize > max_bytes - bytes)
            {
                return Ok(records);
            }
            file.seek(SeekFrom::Start(position.offset))?;
            // Запись прошла проверку при открытии. Другая сумма, другой номер или
            // укоротившийся файл — порча: повтор чтения её не вылечит, это не сбой ввода-вывода.
            let record = match format::read_record(
                &mut file,
                RECORD_HEADER_BYTES + u64::from(position.len),
                max_record_bytes,
            ) {
                Err(error) if error.kind() != io::ErrorKind::UnexpectedEof => {
                    return Err(error.into());
                }
                read => read
                    .ok()
                    .flatten()
                    .filter(|record| record.seq == position.seq)
                    .ok_or(JournalError::Corrupted {
                        from_seq: position.seq,
                    })?,
            };
            bytes = bytes.saturating_add(record.payload.len());
            records.push(record);
        }
    }
    Ok(records)
}

pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

pub(crate) fn atomic_replace(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let temporary = dir.join(format!("{name}.tmp"));
    let mut file = private_file()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, dir.join(name))?;
    sync_dir(dir)
}

pub(crate) fn quarantine(
    dir: &Path,
    affected: &[(u64, PathBuf)],
    offset: u64,
    from_seq: u64,
) -> io::Result<CorruptedTail> {
    let base = dir.join("quarantine");
    if !base.exists() {
        private_dir(&base)?;
    }
    sync_dir(dir)?;
    let destination_name = |path: &Path, offset| {
        format!(
            "{}-{offset}.bin",
            path.file_name().unwrap().to_str().unwrap()
        )
    };
    let collision = affected.iter().enumerate().any(|(index, (_, path))| {
        let name = destination_name(path, if index == 0 { offset } else { 0 });
        base.join(&name).exists() || base.join(format!("{name}.tmp")).exists()
    });
    let destination = if collision {
        let path = base.join(uuid::Uuid::now_v7().to_string());
        private_dir(&path)?;
        sync_dir(&base)?;
        path
    } else {
        base
    };
    let quarantine_path = destination.join(destination_name(&affected[0].1, offset));
    let mut bytes = 0;
    for (index, (_, path)) in affected.iter().enumerate() {
        let cut = if index == 0 { offset } else { 0 };
        let mut source = File::open(path)?;
        source.seek(SeekFrom::Start(cut))?;
        let name = destination_name(path, cut);
        let temporary = destination.join(format!("{name}.tmp"));
        let mut target = private_file()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        bytes += io::copy(&mut source, &mut target)?;
        target.sync_all()?;
        fs::rename(temporary, destination.join(name))?;
        sync_dir(&destination)?;
    }
    sync_dir(dir)?;
    // Карантин устойчив до удаления исходного хвоста.
    for (_, path) in affected.iter().skip(1).rev() {
        fs::remove_file(path)?;
        sync_dir(dir)?;
    }
    let file = private_file().write(true).open(&affected[0].1)?;
    file.set_len(offset)?;
    file.sync_all()?;
    Ok(CorruptedTail {
        from_seq,
        quarantine_path,
        bytes,
    })
}

pub(crate) fn private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    options.mode(0o600);
    options
}

pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)
}
