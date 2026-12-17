#![forbid(unsafe_code)]

mod error;
mod format;
mod read_only;
mod segment;

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

pub use error::JournalError;
use format::RECORD_HEADER_BYTES;
pub use read_only::ReadOnlyJournal;
use segment::{RecordPosition, Segment};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct JournalId(pub uuid::Uuid);

#[derive(Clone, Copy, Debug)]
pub struct JournalOptions {
    pub segment_max_bytes: u64,
    pub max_record_bytes: u32,
}

impl Default for JournalOptions {
    fn default() -> Self {
        Self {
            segment_max_bytes: 8 * 1024 * 1024,
            max_record_bytes: 1_048_576,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub seq: u64,
    pub payload: Vec<u8>,
}

#[derive(Debug)]
pub struct CorruptedTail {
    pub from_seq: u64,
    pub quarantine_path: PathBuf,
    pub bytes: u64,
}

#[derive(Debug, Default)]
pub struct OpenReport {
    pub corrupted_tail: Option<CorruptedTail>,
    /// Последняя целая запись до потерянного хвоста: номера выше неё не выдавались
    /// этому получателю и не должны выдаваться, пока точка обрезки не сверена с ним.
    pub truncated_from: Option<u64>,
}

/// Что делать с точкой обрезки после сверки с курсором получателя.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TruncationDecision {
    /// Получатель не видел записей выше точки обрезки: журнал продолжает нумерацию.
    Resume,
    /// Получатель уже закоммитил записи выше точки обрезки: журнал запечатывается.
    Seal,
}

/// Незавершённая сверка точки обрезки, прочитанная без замка каталога. Так вызывающий
/// узнаёт о потере хвоста до открытия журнала на запись.
#[derive(Clone, Copy, Debug)]
pub struct PendingTruncation {
    pub journal_id: JournalId,
    pub first_stored_seq: u64,
    /// Последняя целая запись: всё выше неё потеряно.
    pub last_intact_seq: u64,
    pub acked_seq: u64,
}

#[derive(Debug)]
pub struct Journal {
    dir: PathBuf,
    _lock: JournalLock,
    id: JournalId,
    options: JournalOptions,
    segments: Vec<Segment>,
    last_seq: u64,
    acked_seq: u64,
    sealed_from: Option<u64>,
    truncated_from: Option<u64>,
    failed: bool,
    /// Синхронизации файлов и каталогов, сделанные этим объектом: счётчик для проверок
    /// и диагностики стоимости записи.
    sync_count: u64,
    #[cfg(test)]
    write_hook: tests::WriteHook,
}

impl Journal {
    pub fn create(
        dir: &Path,
        id: JournalId,
        opts: JournalOptions,
    ) -> Result<Journal, JournalError> {
        Self::create_inner(
            dir,
            id,
            opts,
            #[cfg(test)]
            |_| Ok(()),
        )
    }

    fn create_inner(
        dir: &Path,
        id: JournalId,
        opts: JournalOptions,
        #[cfg(test)] before_header: impl FnOnce(&Path) -> io::Result<()>,
    ) -> Result<Journal, JournalError> {
        if dir.join("lock").try_exists()? {
            let _lock = lock_directory(dir)?;
        }
        match fs::read_dir(dir) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "journal directory is not empty",
                    )
                    .into());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let parent = dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let staging = parent.join(format!(".canterlot-journal-{}.tmp", uuid::Uuid::now_v7()));
        segment::private_dir(&staging)?;
        let lock = lock_directory(&staging)?;
        lock.0.sync_all()?;
        let mut first = Segment::create(&staging, 1)?;
        segment::atomic_replace(&staging, "ack", &format::encode_ack(0))?;
        #[cfg(test)]
        before_header(&staging)?;
        segment::atomic_replace(
            &staging,
            "header",
            &format::encode_header(id, opts.max_record_bytes),
        )?;
        if let Err(error) = fs::rename(&staging, dir) {
            if dir.join("lock").try_exists()? {
                let _lock = lock_directory(dir)?;
            }
            return Err(error.into());
        }
        segment::sync_dir(parent)?;
        first.path = dir.join(first.path.file_name().unwrap());
        Ok(Self {
            dir: dir.to_path_buf(),
            _lock: lock,
            id,
            options: opts,
            segments: vec![first],
            last_seq: 0,
            acked_seq: 0,
            sealed_from: None,
            truncated_from: None,
            failed: false,
            sync_count: 0,
            #[cfg(test)]
            write_hook: tests::WriteHook::default(),
        })
    }

    pub fn open(
        dir: &Path,
        mut opts: JournalOptions,
    ) -> Result<(Journal, OpenReport), JournalError> {
        let (id, max_record_bytes) =
            format::decode_header(&segment::read_metadata(dir, "header")?)?;
        let lock = lock_directory(dir)?;
        opts.max_record_bytes = max_record_bytes;
        let (recovered, report) = Recovered::load(dir, max_record_bytes)?;
        let journal = Self {
            dir: dir.to_path_buf(),
            _lock: lock,
            id,
            options: opts,
            segments: recovered.segments,
            last_seq: recovered.last_seq,
            acked_seq: recovered.acked_seq,
            sealed_from: recovered.sealed_from,
            truncated_from: recovered.truncated_from,
            failed: false,
            sync_count: 0,
            #[cfg(test)]
            write_hook: tests::WriteHook::default(),
        };
        Ok((journal, report))
    }

    /// Журнал отклоняет изменения после ошибки I/O, пока не открыт заново.
    pub fn needs_reopen(&self) -> bool {
        self.failed
    }

    /// Открывает журнал заново на месте, под уже взятым замком: так владелец
    /// продолжает работу после ошибки I/O, когда хранилище снова пишет. Состояние
    /// читается с диска теми же проверками, что в `open`. При ошибке объект
    /// остаётся прежним: чтение работает, изменения отклоняются.
    pub fn reopen(&mut self) -> Result<OpenReport, JournalError> {
        let before = self.last_seq;
        let (recovered, mut report) = Recovered::load(&self.dir, self.options.max_record_bytes)?;
        self.segments = recovered.segments;
        self.last_seq = recovered.last_seq;
        self.acked_seq = recovered.acked_seq;
        self.sealed_from = recovered.sealed_from;
        self.truncated_from = recovered.truncated_from;
        // Оборванный хвост мог остаться от append, который не вернулся: номер выше
        // `before` не выдавался получателю, и сверять его не с чем. Иначе новый append
        // упёрся бы в `Truncated`, а живому сопровождению его некому снять.
        if self.truncated_from.is_some_and(|cut| cut >= before) {
            clear_truncated(&self.dir)?;
            self.truncated_from = None;
            report.truncated_from = None;
        }
        self.failed = false;
        Ok(report)
    }

    /// Снимок журнала без lock и записи: см. [`ReadOnlyJournal`].
    pub fn open_read_only(dir: &Path) -> Result<ReadOnlyJournal, JournalError> {
        read_only::open(dir)
    }

    pub fn id(&self) -> JournalId {
        self.id
    }

    pub fn is_sealed(&self) -> Option<u64> {
        self.sealed_from
    }

    /// Последняя целая запись до потерянного хвоста, пока точка обрезки не сверена
    /// с получателем. Пока она есть, новые записи не пишутся.
    pub fn truncated_from(&self) -> Option<u64> {
        self.truncated_from
    }

    /// Сверка потерянного хвоста с курсором получателя: продолжить нумерацию или
    /// запечатать журнал. Без потерянного хвоста ничего не делает.
    pub fn resolve_truncation(&mut self, decision: TruncationDecision) -> Result<(), JournalError> {
        let Some(last_seq) = self.truncated_from else {
            return Ok(());
        };
        match decision {
            TruncationDecision::Resume => clear_truncated(&self.dir)?,
            TruncationDecision::Seal => {
                let from_seq = next_seq(last_seq)?;
                segment::atomic_replace(&self.dir, "sealed", &format::encode_ack(from_seq))?;
                clear_truncated(&self.dir)?;
                self.sealed_from = Some(from_seq);
            }
        }
        self.truncated_from = None;
        Ok(())
    }

    /// Запечатывает журнал, чей целый конец на диске ниже курсора получателя: целый
    /// сегмент потерян или снимок диска откатился. Точка обрезки здесь не записана,
    /// потому что чистый конец файла не говорит о потере сам по себе.
    pub fn seal_above(&mut self, last_intact_seq: u64) -> Result<(), JournalError> {
        let from_seq = next_seq(last_intact_seq)?;
        segment::atomic_replace(&self.dir, "sealed", &format::encode_ack(from_seq))?;
        clear_truncated(&self.dir)?;
        self.sealed_from = Some(from_seq);
        self.truncated_from = None;
        Ok(())
    }

    pub fn append(&mut self, payload: &[u8]) -> Result<u64, JournalError> {
        Ok(*self.append_batch(&[payload])?.start())
    }

    pub fn append_batch(
        &mut self,
        payloads: &[&[u8]],
    ) -> Result<RangeInclusive<u64>, JournalError> {
        if let Some(from_seq) = self.sealed_from {
            return Err(JournalError::Sealed { from_seq });
        }
        if let Some(last_seq) = self.truncated_from {
            return Err(JournalError::Truncated { last_seq });
        }
        self.ensure_writable()?;
        if payloads.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty journal batch").into());
        }
        let mut batch_bytes = 0u64;
        for payload in payloads {
            if payload.len() > self.options.max_record_bytes as usize {
                return Err(JournalError::RecordTooLarge {
                    len: payload.len(),
                    max: self.options.max_record_bytes,
                });
            }
            batch_bytes = batch_bytes
                .checked_add(RECORD_HEADER_BYTES + payload.len() as u64)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "batch size overflow")
                })?;
        }
        let first = next_seq(self.last_seq)?;
        let last = self
            .last_seq
            .checked_add(payloads.len() as u64)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "sequence space exhausted")
            })?;
        let result = self.write_batch(payloads, batch_bytes, first);
        if let Err(error) = result {
            let active = self.segments.last().unwrap();
            if let Ok(file) = OpenOptions::new().write(true).open(&active.path) {
                let _ = file.set_len(active.bytes).and_then(|()| file.sync_all());
            }
            self.failed = true;
            return Err(error.into());
        }
        self.last_seq = last;
        Ok(first..=last)
    }

    fn write_batch(&mut self, payloads: &[&[u8]], batch_bytes: u64, first: u64) -> io::Result<()> {
        let capacity = usize::try_from(batch_bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "batch size overflow"))?;
        let mut buffer = Vec::with_capacity(capacity);
        for (index, payload) in payloads.iter().enumerate() {
            format::write_record(&mut buffer, first + index as u64, payload)?;
        }
        let active = self.segments.last().unwrap();
        if active.bytes > 0
            && active.bytes.saturating_add(batch_bytes) > self.options.segment_max_bytes
        {
            self.segments.push(Segment::create(&self.dir, first)?);
            // Синхронизации нового сегмента: файл и каталог.
            self.sync_count += 2;
        }
        let active = self.segments.last_mut().unwrap();
        let mut file = OpenOptions::new().append(true).open(&active.path)?;
        #[cfg(test)]
        let mut writer = tests::AppendWriter {
            file: &mut file,
            hook: &mut self.write_hook,
        };
        #[cfg(not(test))]
        let writer = &mut file;
        writer.write_all(&buffer)?;
        file.sync_data()?;
        // fdatasync пакета записей.
        self.sync_count += 1;

        let mut offset = active.bytes;
        for (index, payload) in payloads.iter().enumerate() {
            active.records.push(RecordPosition {
                seq: first + index as u64,
                offset,
                len: payload.len() as u32,
            });
            offset += RECORD_HEADER_BYTES + payload.len() as u64;
        }
        active.bytes = offset;
        Ok(())
    }

    pub fn read_from(&self, from_seq: u64, max_bytes: usize) -> Result<Vec<Record>, JournalError> {
        segment::read_records(
            &self.segments,
            from_seq,
            max_bytes,
            self.options.max_record_bytes,
        )
    }

    pub fn ack(&mut self, up_to: u64) -> Result<(), JournalError> {
        if up_to > self.last_seq {
            return Err(JournalError::AckBeyondEnd {
                ack: up_to,
                last: self.last_seq,
            });
        }
        if up_to <= self.acked_seq {
            return Ok(());
        }
        self.ensure_writable()?;
        if let Err(error) = segment::atomic_replace(&self.dir, "ack", &format::encode_ack(up_to)) {
            self.failed = true;
            return Err(error.into());
        }
        // fsync временного файла ack и каталога после rename.
        self.sync_count += 2;
        self.acked_seq = up_to;
        Ok(())
    }

    pub fn compact(&mut self) -> Result<u64, JournalError> {
        self.ensure_writable()?;
        let result = self.compact_segments();
        if result.is_err() {
            self.failed = true;
        }
        result.map_err(JournalError::Io)
    }

    /// Удаляет начальные сегменты, чьи записи подтверждены и лежат строго ниже
    /// горизонта: записи открытого запроса (и его передачи решения) остаются
    /// для восстановления после рестарта.
    pub fn compact_up_to(&mut self, horizon: u64) -> Result<u64, JournalError> {
        self.ensure_writable()?;
        let result = self.compact_segments_up_to(horizon);
        if result.is_err() {
            self.failed = true;
        }
        result.map_err(JournalError::Io)
    }

    fn compact_segments(&mut self) -> io::Result<u64> {
        self.compact_segments_up_to(u64::MAX)
    }

    fn compact_segments_up_to(&mut self, horizon: u64) -> io::Result<u64> {
        let removable = self
            .segments
            .iter()
            .take_while(|segment| {
                segment.last_seq() <= self.acked_seq && segment.last_seq() < horizon
            })
            .count();
        let mut syncs = 0;
        if removable == self.segments.len() {
            let active = self.segments.last().unwrap();
            if active.records.is_empty() {
                if removable == 1 {
                    return Ok(0);
                }
            } else {
                self.segments
                    .push(Segment::create(&self.dir, next_seq(self.last_seq)?)?);
                // fsync нового сегмента и каталога.
                syncs += 2;
            }
        }
        let mut freed = 0;
        while self.segments.len() > 1
            && self.segments[0].last_seq() <= self.acked_seq
            && self.segments[0].last_seq() < horizon
        {
            fs::remove_file(&self.segments[0].path)?;
            segment::sync_dir(&self.dir)?;
            syncs += 1;
            freed += self.segments.remove(0).bytes;
        }
        self.sync_count += syncs;
        Ok(freed)
    }

    pub fn first_seq(&self) -> u64 {
        self.segments[0].first_seq
    }

    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    pub fn acked_seq(&self) -> u64 {
        self.acked_seq
    }

    /// Сколько синхронизаций файлов и каталогов сделал журнал: счётчик для проверок
    /// и диагностики стоимости записи.
    pub fn sync_count(&self) -> u64 {
        self.sync_count
    }

    /// Сколько сегментов сейчас открыто: смена числа означает прокрутку сегмента.
    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    pub fn bytes_on_disk(&self) -> u64 {
        format::HEADER_BYTES
            + format::ACK_BYTES
            + if self.sealed_from.is_some() {
                format::ACK_BYTES
            } else {
                0
            }
            + if self.truncated_from.is_some() {
                format::ACK_BYTES
            } else {
                0
            }
            + self
                .segments
                .iter()
                .map(|segment| segment.bytes)
                .sum::<u64>()
    }

    fn ensure_writable(&self) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other(
                "journal must be reopened after an I/O failure",
            ));
        }
        if self.acked_seq > self.last_seq && self.sealed_from.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "acknowledgement exceeds recovered journal end",
            ));
        }
        Ok(())
    }
}

/// Состояние журнала, прочитанное с диска: проверка сегментов, карантин, печать.
struct Recovered {
    segments: Vec<Segment>,
    last_seq: u64,
    acked_seq: u64,
    sealed_from: Option<u64>,
    truncated_from: Option<u64>,
}

impl Recovered {
    /// Вызывается только владельцем замка каталога.
    fn load(dir: &Path, max_record_bytes: u32) -> Result<(Self, OpenReport), JournalError> {
        let acked_seq = format::decode_ack(&segment::read_metadata(dir, "ack")?)?;
        let mut sealed_from = match fs::read(dir.join("sealed")) {
            Ok(bytes) => {
                let from_seq = format::decode_ack(&bytes)?;
                if from_seq == 0 {
                    return Err(JournalError::NotAJournal);
                }
                Some(from_seq)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if sealed_from.is_some() {
            // Запечатанный журнал важнее оставшейся точки обрезки: он уже не пишется.
            clear_truncated(dir)?;
        }
        let mut truncated_from = read_truncated(dir)?;
        let paths = segment::list(dir)?;
        let mut last_seq = paths[0].0 - 1;
        let mut segments = Vec::new();
        let mut report = OpenReport::default();
        for (index, (first_seq, path)) in paths.iter().enumerate() {
            let (mut segment, corrupted_at) =
                Segment::scan(path.clone(), *first_seq, &mut last_seq, max_record_bytes)?;
            if let Some(stop) = corrupted_at {
                let offset = stop.offset;
                let from_seq = next_seq(last_seq)?;
                // Оборванный хвост — запись последнего сегмента, обрезанная концом
                // файла: её append не вернулся, но получатель мог уже видеть этот номер,
                // если подтверждение хаба не легло в файл ack. Такой хвост уходит
                // в карантин без печати, а точка обрезки ждёт сверки. Обрыв ниже
                // сохранённого ACK значит, что получатель запись точно видел: это порча.
                let torn = stop.cut
                    && index + 1 == paths.len()
                    && sealed_from.is_none()
                    && acked_seq <= last_seq;
                if !torn {
                    let sealed = sealed_from.map_or(from_seq, |prior| prior.min(from_seq));
                    segment::atomic_replace(dir, "sealed", &format::encode_ack(sealed))?;
                    sealed_from = Some(sealed);
                    clear_truncated(dir)?;
                    truncated_from = None;
                } else {
                    // Номер мог быть всё же виден получателю: подтверждение хаба могло
                    // не лечь в файл ack. Продолжать с этого номера можно только после
                    // сверки с его курсором.
                    write_truncated(dir, last_seq)?;
                    truncated_from = Some(last_seq);
                }
                report.corrupted_tail =
                    Some(segment::quarantine(dir, &paths[index..], offset, from_seq)?);
                segment.bytes = offset;
                if segment.first_seq != next_seq(last_seq)? && offset == 0 {
                    fs::remove_file(&segment.path)?;
                    segment::sync_dir(dir)?;
                } else {
                    segments.push(segment);
                }
                break;
            }
            segments.push(segment);
        }
        let mut truncated_from = truncated_from.map(|cut| cut.min(last_seq));
        // Старая версия воркера могла дописать журнал поверх несверенного маркера.
        // Конец файла выше точки значит, что потерянных номеров между ними нет:
        // маркер не описывает этот журнал, и сверка пойдёт по чистому концу.
        if truncated_from.is_some_and(|cut| cut < last_seq) {
            clear_truncated(dir)?;
            truncated_from = None;
        }
        report.truncated_from = truncated_from;
        for segment in &segments {
            OpenOptions::new()
                .write(true)
                .open(&segment.path)?
                .sync_all()?;
        }
        segment::sync_dir(dir)?;
        Ok((
            Self {
                segments,
                last_seq,
                acked_seq,
                sealed_from,
                truncated_from,
            },
            report,
        ))
    }
}

#[derive(Debug)]
struct JournalLock(File);

impl Drop for JournalLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn lock_directory(dir: &Path) -> Result<JournalLock, JournalError> {
    let lock = segment::private_file()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("lock"))?;
    lock.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => JournalError::Locked,
        TryLockError::Error(error) => JournalError::Io(error),
    })?;
    Ok(JournalLock(lock))
}

fn next_seq(last: u64) -> io::Result<u64> {
    last.checked_add(1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "sequence space exhausted"))
}

fn read_truncated(dir: &Path) -> Result<Option<u64>, JournalError> {
    match fs::read(dir.join("truncated")) {
        Ok(bytes) => Ok(Some(format::decode_ack(&bytes)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn write_truncated(dir: &Path, last_seq: u64) -> Result<(), JournalError> {
    segment::atomic_replace(dir, "truncated", &format::encode_ack(last_seq))?;
    Ok(())
}

fn clear_truncated(dir: &Path) -> Result<(), JournalError> {
    match fs::remove_file(dir.join("truncated")) {
        Ok(()) => segment::sync_dir(dir)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// Свободен ли журнал: нет ли живого писателя. Только чтение: файл замка не создаётся,
/// ссылка на его месте не разыменовывается, а существующий замок пробуется неблокирующе.
/// Так журнал умершего владельца можно прочитать, ничего не меняя на диске.
pub fn is_unlocked(dir: &Path) -> Result<bool, JournalError> {
    let lock_path = dir.join("lock");
    let metadata = match fs::symlink_metadata(&lock_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error.into()),
    };
    if !metadata.file_type().is_file() {
        return Err(JournalError::NotAJournal);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NOFOLLOW | O_NONBLOCK: не идти по ссылке и не ждать на FIFO.
        #[cfg(target_os = "linux")]
        options.custom_flags(0x20000 | 0x800);
        #[cfg(not(target_os = "linux"))]
        options.custom_flags(0x800);
    }
    let lock = options.open(&lock_path)?;
    match lock.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(JournalError::Io(error)),
    }
}

/// Идентификатор журнала без открытия: им называют журнал, когда чтение снимка
/// не удалось и другой возможности узнать его нет.
pub fn journal_id(dir: &Path) -> Result<JournalId, JournalError> {
    let (id, _) = format::decode_header(&segment::read_metadata(dir, "header")?)?;
    Ok(id)
}

/// Точка обрезки, ещё не сверенная с получателем. Читается без замка каталога: так
/// вызывающий узнаёт о потере хвоста до открытия журнала на запись. Запечатанный
/// журнал точки обрезки не имеет.
pub fn pending_truncation(dir: &Path) -> Result<Option<PendingTruncation>, JournalError> {
    if dir.join("sealed").try_exists()? {
        return Ok(None);
    }
    let Some(last_intact_seq) = read_truncated(dir)? else {
        return Ok(None);
    };
    let (journal_id, _) = format::decode_header(&segment::read_metadata(dir, "header")?)?;
    let acked_seq = format::decode_ack(&segment::read_metadata(dir, "ack")?)?;
    let first_stored_seq = segment::list(dir)?
        .first()
        .map(|(first, _)| *first)
        .ok_or(JournalError::NotAJournal)?;
    Ok(Some(PendingTruncation {
        journal_id,
        first_stored_seq,
        last_intact_seq,
        acked_seq,
    }))
}

/// Разрешает точку обрезки на диске, не открывая журнал на запись и не трогая хвост.
/// `Resume` только снимает маркер `truncated`; `Seal` пишет `sealed` и снимает маркер.
/// Карантина и обрезки здесь нет: снимок только для чтения уже назвал последнюю целую
/// запись, и осколок хвоста остаётся на месте. Так запечатывается журнал умершего
/// сопровождения, который новый писатель не откроет.
pub fn resolve_truncation_at(
    dir: &Path,
    last_intact_seq: u64,
    decision: TruncationDecision,
) -> Result<(), JournalError> {
    match decision {
        TruncationDecision::Resume => clear_truncated(dir)?,
        TruncationDecision::Seal => {
            let from_seq = next_seq(last_intact_seq)?;
            segment::atomic_replace(dir, "sealed", &format::encode_ack(from_seq))?;
            clear_truncated(dir)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
