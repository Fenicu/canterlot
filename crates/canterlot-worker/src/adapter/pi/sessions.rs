//! Долговечный корень сессий Pi и проверка файла перед продолжением.
//! Нативный идентификатор беседы — абсолютный путь файла; Pi называет файлы
//! `<метка времени>_<id>.jsonl`, а первая строка — заголовок сессии.

pub mod capture;
pub mod checkpoint;

use serde_json::Value;
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

/// Больше заголовок сессии не бывает: остальное — уже сообщения.
const MAX_HEADER_BYTES: u64 = 1024 * 1024;

/// Корень сессий беседы: `<data_dir>/pi-sessions/<id беседы>`. Переживает
/// исполнения и перезапуски воркера; у боковой беседы свой подкаталог.
pub fn session_root(data_dir: &Path, conversation: &str) -> PathBuf {
    data_dir.join("pi-sessions").join(conversation)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeError {
    Missing,
    Empty,
    HeaderMismatch,
}

impl fmt::Display for ResumeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("pi session file is missing"),
            Self::Empty => f.write_str("pi session file is empty"),
            Self::HeaderMismatch => f.write_str("pi session header does not match the file name"),
        }
    }
}

impl std::error::Error for ResumeError {}

/// `id` из имени `<метка времени>_<id>.jsonl`: часть после последнего `_`.
pub fn session_id_from_path(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".jsonl")?;
    let (_, id) = stem.rsplit_once('_')?;
    (!id.is_empty()).then(|| id.to_owned())
}

/// Проверить файл перед `--session <path>`: он есть, не пуст и заголовок называет
/// тот же id, что и имя файла. Иначе Pi молча завёл бы новую сессию.
pub fn check_resume(path: &Path) -> Result<(), ResumeError> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ResumeError::Missing);
        }
        Err(_) => return Err(ResumeError::HeaderMismatch),
    };
    if !meta.is_file() {
        return Err(ResumeError::Missing);
    }
    if meta.len() == 0 {
        return Err(ResumeError::Empty);
    }
    let file = fs::File::open(path).map_err(|_| ResumeError::HeaderMismatch)?;
    let mut reader = BufReader::new(file.take(MAX_HEADER_BYTES));
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|_| ResumeError::HeaderMismatch)?;
    let line = line.trim_end_matches(['\r', '\n']);
    if line.trim().is_empty() {
        return Err(ResumeError::Empty);
    }
    let header: Value = serde_json::from_str(line).map_err(|_| ResumeError::HeaderMismatch)?;
    if header.get("type").and_then(Value::as_str) != Some("session") {
        return Err(ResumeError::HeaderMismatch);
    }
    let named = session_id_from_path(path).ok_or(ResumeError::HeaderMismatch)?;
    if header.get("id").and_then(Value::as_str) != Some(named.as_str()) {
        return Err(ResumeError::HeaderMismatch);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    const SESSION_ID: &str = "00000000-0000-0000-0000-000000000001";
    const NAME: &str = "2026-12-02T05-47-05-674Z_00000000-0000-0000-0000-000000000001.jsonl";

    fn header(id: &str) -> String {
        // Заголовок из docs/session-format.md: type, version, id, timestamp, cwd.
        json!({
            "type": "session",
            "version": 3,
            "id": id,
            "timestamp": "2026-12-02T05:47:05.674Z",
            "cwd": "/srv/pi-test/project",
        })
        .to_string()
    }

    #[test]
    fn session_root_is_per_conversation() {
        let root = session_root(Path::new("/srv/data"), "conversation");
        assert_eq!(root, PathBuf::from("/srv/data/pi-sessions/conversation"));
    }

    #[test]
    fn session_id_comes_after_the_last_underscore() {
        assert_eq!(
            session_id_from_path(Path::new(NAME)).as_deref(),
            Some(SESSION_ID)
        );
        assert_eq!(
            session_id_from_path(Path::new("/srv/x/2026-12-02T05_47_05Z_abc.jsonl")).as_deref(),
            Some("abc")
        );
        assert_eq!(session_id_from_path(Path::new("/srv/x/abc.json")), None);
        assert_eq!(session_id_from_path(Path::new("/srv/x/abc.jsonl")), None);
        assert_eq!(
            session_id_from_path(Path::new("/srv/x/_abc.jsonl")),
            Some("abc".into())
        );
    }

    #[test]
    fn check_resume_detects_missing_empty_and_header_mismatch() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(NAME);
        assert_eq!(check_resume(&path), Err(ResumeError::Missing));

        fs::write(&path, b"").unwrap();
        assert_eq!(check_resume(&path), Err(ResumeError::Empty));

        fs::write(&path, b"\n").unwrap();
        assert_eq!(check_resume(&path), Err(ResumeError::Empty));

        fs::write(&path, header("00000000-0000-0000-0000-000000000002")).unwrap();
        assert_eq!(check_resume(&path), Err(ResumeError::HeaderMismatch));

        fs::write(&path, "{\"type\":\"message\",\"id\":\"x\"}\n").unwrap();
        assert_eq!(check_resume(&path), Err(ResumeError::HeaderMismatch));

        fs::write(&path, "not json\n").unwrap();
        assert_eq!(check_resume(&path), Err(ResumeError::HeaderMismatch));

        fs::write(&path, header(SESSION_ID)).unwrap();
        assert_eq!(check_resume(&path), Ok(()));

        // Заголовок с CRLF и продолжением файла тоже годится.
        fs::write(
            &path,
            format!("{}\r\n{}\r\n", header(SESSION_ID), "{\"type\":\"message\"}"),
        )
        .unwrap();
        assert_eq!(check_resume(&path), Ok(()));
    }

    #[test]
    fn missing_id_in_the_name_is_a_mismatch() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("session.jsonl");
        fs::write(&path, header(SESSION_ID)).unwrap();
        assert_eq!(check_resume(&path), Err(ResumeError::HeaderMismatch));
    }
}
