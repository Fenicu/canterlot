use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::segment::{self, Segment};
use crate::{JournalError, JournalId, Record, format, next_seq};

const SNAPSHOT_ATTEMPTS: usize = 16;

/// Снимок журнала только для чтения. Не берёт lock, ничего не пишет, не запечатывает
/// и не обрезает, поэтому безопасен рядом с живым писателем и для журнала умершего
/// владельца. Снимок кончается на последней полной записи с верной контрольной
/// суммой; недописанный или повреждённый хвост последнего сегмента считается ещё не
/// записанным. Порча до хвоста (в непоследнем сегменте или разрыв между сегментами)
/// возвращает `JournalError::Corrupted`. Свежие данные дают только новый
/// `open_read_only`; запись, разошедшаяся с увиденной при открытии, читается из свежего
/// снимка: писатель мог откатить хвост неудачного append, который снимок успел увидеть.
/// После открытия писатель может удалить сегмент компакцией, тогда
/// чтение вернёт `Io(NotFound)`.
#[derive(Debug)]
pub struct ReadOnlyJournal {
    dir: PathBuf,
    id: JournalId,
    max_record_bytes: u32,
    segments: Vec<Segment>,
    last_seq: u64,
    acked_seq: u64,
    /// Снимок кончился на оборванном или повреждённом хвосте: записи выше `last_seq`
    /// могли существовать, и судить об их отсутствии нельзя.
    incomplete: bool,
}

impl ReadOnlyJournal {
    pub fn id(&self) -> JournalId {
        self.id
    }

    pub fn first_seq(&self) -> u64 {
        self.segments[0].first_seq
    }

    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    /// ACK читается после списка сегментов, поэтому `first_seq() <= acked_seq() + 1`;
    /// писатель мог успеть записать и подтвердить запись позже снимка сегментов.
    pub fn acked_seq(&self) -> u64 {
        self.acked_seq
    }

    /// Хвост журнала потерян: снимок — только целый префикс. Всё, что могло лежать
    /// выше `last_seq`, неизвестно, и по снимку нельзя доказать отсутствие факта.
    /// Журнал, уже прошедший сверку, тоже неполон: точка обрезки (`truncated`),
    /// печать или карантин означают, что прежний хвост отсюда не вернуть.
    pub fn incomplete(&self) -> bool {
        self.incomplete
    }

    pub fn read_from(&self, from_seq: u64, max_bytes: usize) -> Result<Vec<Record>, JournalError> {
        match segment::read_records(&self.segments, from_seq, max_bytes, self.max_record_bytes) {
            // Свежий снимок кончается на последней целой записи, а порчу до хвоста называет
            // сам. У владельца журнала откатывать некому, и там это остаётся порчей.
            Err(JournalError::Corrupted { .. }) => {
                let fresh = open(&self.dir)?;
                segment::read_records(&fresh.segments, from_seq, max_bytes, fresh.max_record_bytes)
            }
            read => read,
        }
    }
}

pub(crate) fn open(dir: &Path) -> Result<ReadOnlyJournal, JournalError> {
    let (id, max_record_bytes) = format::decode_header(&segment::read_metadata(dir, "header")?)?;
    let mut attempt = 1;
    loop {
        match snapshot(dir, id, max_record_bytes) {
            // Писатель успел удалить сегмент компакцией или откатить хвост.
            Err(JournalError::Io(error))
                if attempt < SNAPSHOT_ATTEMPTS
                    && matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof
                    ) =>
            {
                attempt += 1;
            }
            result => return result,
        }
    }
}

fn snapshot(
    dir: &Path,
    id: JournalId,
    max_record_bytes: u32,
) -> Result<ReadOnlyJournal, JournalError> {
    let paths = segment::list(dir)?;
    let last_index = paths.len() - 1;
    let mut last_seq = paths[0].0 - 1;
    let mut segments = Vec::with_capacity(paths.len());
    // Журнал, обрезанный или запечатанный прежним запуском, и карантин: хвост уже
    // потерян, и целый конец файла этого не отменяет. Без этих признаков потерянный
    // хвост после сверки выглядел бы целым, и ввод вернулся бы в очередь.
    let mut incomplete = any_entry(dir.join("truncated"))?
        || any_entry(dir.join("sealed"))?
        || any_entry(dir.join("quarantine"))?;
    for (index, (first_seq, path)) in paths.into_iter().enumerate() {
        if last_seq.checked_add(1) != Some(first_seq) {
            return Err(JournalError::Corrupted {
                from_seq: next_seq(last_seq)?,
            });
        }
        let (segment, stopped_at) =
            Segment::scan(path, first_seq, &mut last_seq, max_record_bytes)?;
        if stopped_at.is_some() && index != last_index {
            return Err(JournalError::Corrupted {
                from_seq: next_seq(last_seq)?,
            });
        }
        incomplete |= stopped_at.is_some();
        segments.push(segment);
    }
    let acked_seq = format::decode_ack(&segment::read_metadata(dir, "ack")?)?;
    Ok(ReadOnlyJournal {
        dir: dir.to_owned(),
        id,
        max_record_bytes,
        segments,
        last_seq,
        acked_seq,
        incomplete,
    })
}

/// Есть ли по пути файл или хотя бы одна запись каталога. Отсутствие — `false`.
fn any_entry(path: PathBuf) -> io::Result<bool> {
    if path.is_dir() {
        return Ok(fs::read_dir(path)?.next().is_some());
    }
    path.try_exists()
}
