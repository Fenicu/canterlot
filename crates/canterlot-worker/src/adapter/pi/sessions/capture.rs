//! Захват проверенного снимка Pi в момент покоя хода: чтение файла под
//! дескриптором доверенного корня и сверка суффикса RPC с байтами журнала.
//! Модуль ничего не публикует и не вызывает Pi; вызывающий обязан доказать,
//! что ход был обычным принятым ходом владельца, без прерывания, взятия,
//! steering, вложений и преобразования, и что процесс один и неподвижен
//! до и после чтения. Байты сами по себе покой не доказывают, а защита от
//! подмены тем же пользователем не обещается.

use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::collections::HashSet;
use std::fmt;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use uuid::Uuid;

use super::checkpoint::{
    AppendCursor, MAX_CHECKPOINT_BYTES, MAX_CHECKPOINT_ENTRIES, PrefixCut, SettledSnapshot,
    SnapshotExpectation, UserAnchor, UserInputFingerprint, resolve_anchor_at_settle,
    validate_settled_snapshot,
};
use super::session_id_from_path;
use crate::machine::nofollow;

/// Предыдущий проверенный курсор добавления: явная первая граница либо
/// последняя запись предыдущего покоя с длиной и SHA-256 байтов до неё.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviousCursor<'a> {
    FirstInput,
    After {
        entry_id: &'a str,
        byte_len: usize,
        sha256: [u8; 32],
    },
}

/// Вход захвата: доверенные ожидания вызывающего и разобранные ответы Pi
/// `get_state` / `get_entries(since=курсор)` в момент покоя.
pub struct CaptureRequest<'a> {
    pub session_root: &'a Path,
    pub pinned_session_path: &'a Path,
    pub session_id: &'a str,
    pub cwd: &'a str,
    pub command_id: Uuid,
    pub attempt: u32,
    pub prompt_fingerprint: UserInputFingerprint,
    pub previous: PreviousCursor<'a>,
    pub state: &'a Value,
    pub entries: &'a Value,
}

impl fmt::Debug for CaptureRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Идентификаторы и пути в отладку не попадают: недостоверный вход
        // мог бы пронести туда путь-подобие.
        f.debug_struct("CaptureRequest")
            .field("command_id", &self.command_id)
            .field("attempt", &self.attempt)
            .finish_non_exhaustive()
    }
}

/// Захваченные байты и краткие метаданные для будущего издателя.
pub struct CapturedSettledCheckpoint {
    bytes: Vec<u8>,
    settled: SettledSnapshot,
    cut: PrefixCut,
    command_id: Uuid,
    attempt: u32,
}

impl CapturedSettledCheckpoint {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn settled(&self) -> &SettledSnapshot {
        &self.settled
    }

    pub fn prefix_cut(&self) -> &PrefixCut {
        &self.cut
    }

    pub fn command_id(&self) -> Uuid {
        self.command_id
    }

    pub fn attempt(&self) -> u32 {
        self.attempt
    }
}

impl fmt::Debug for CapturedSettledCheckpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Байты, пути и идентификаторы записей в отладку не попадают.
        f.debug_struct("CapturedSettledCheckpoint")
            .field("command_id", &self.command_id)
            .field("attempt", &self.attempt)
            .field("byte_len", &self.settled.byte_len)
            .field("entry_count", &self.settled.entry_count)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureError {
    InvalidInput,
    InvalidState,
    InvalidEntries,
    SuffixMismatch,
    PreviousPrefixMismatch,
    OversizedInput,
    MissingFile,
    UnsafeFile,
    ChangedDuringRead,
    Unreadable,
    Checkpoint(super::checkpoint::CheckpointError),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidInput => "pi capture input is invalid",
            Self::InvalidState => "pi capture state is invalid or busy",
            Self::InvalidEntries => "pi capture entries are invalid",
            Self::SuffixMismatch => "pi capture suffix does not match the session file",
            Self::PreviousPrefixMismatch => {
                "pi capture previous prefix does not match the session file"
            }
            Self::OversizedInput => "pi capture input exceeds the byte limit",
            Self::MissingFile => "pi capture session file is missing",
            Self::UnsafeFile => "pi capture session file is unsafe",
            Self::ChangedDuringRead => "pi capture session file changed during the read",
            Self::Unreadable => "pi capture session file is unreadable",
            Self::Checkpoint(error) => return error.fmt(f),
        })
    }
}

impl std::error::Error for CaptureError {}

const MAX_ID_BYTES: usize = 128;
const MAX_FILE_NAME_BYTES: usize = 512;
type FileIdentity = (u64, u64, u64, u32, u64, u64, i128, i128, i128, i128);

fn valid_id(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_ID_BYTES
        && text
            .chars()
            .all(|ch| !ch.is_control() && !ch.is_whitespace())
}

fn digest_of(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(&Sha256::digest(bytes));
    out
}

fn identity_of_stat(stat: &rustix::fs::Stat) -> FileIdentity {
    (
        stat.st_dev,
        stat.st_ino,
        stat.st_nlink,
        stat.st_uid,
        stat.st_size as u64,
        u64::from(stat.st_mode),
        i128::from(stat.st_mtime),
        i128::from(stat.st_mtime_nsec),
        i128::from(stat.st_ctime),
        i128::from(stat.st_ctime_nsec),
    )
}

fn identity_of_metadata(meta: &std::fs::Metadata) -> FileIdentity {
    (
        meta.dev(),
        meta.ino(),
        meta.nlink(),
        meta.uid(),
        meta.len(),
        u64::from(meta.mode()),
        i128::from(meta.mtime()),
        i128::from(meta.mtime_nsec()),
        i128::from(meta.ctime()),
        i128::from(meta.ctime_nsec()),
    )
}

fn regular_owned(stat: &rustix::fs::Stat) -> bool {
    rustix::fs::FileType::from_raw_mode(stat.st_mode) == rustix::fs::FileType::RegularFile
        && stat.st_nlink == 1
        && stat.st_uid == rustix::process::getuid().as_raw()
}

/// Каноническая лексическая форма абсолютного пути: сравнение компонентов
/// `Path` нормализует повторы слэшей, точки и завершающий слэш, поэтому
/// сырая строка сверяется по сегментам отдельно.
fn lexical_canonical_absolute(text: &str) -> bool {
    if text == "/" {
        return true;
    }
    text.starts_with('/')
        && !text.ends_with('/')
        && text[1..]
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// Лексические ожидания вызывающего: корень уже раскрыт, файл — прямой
/// ребёнок корня и назван той же сессией, попытка и команда не пустые.
/// Содержимое RPC здесь не смотрится: пути из него селектором не становятся.
fn validate_scalar_inputs(request: &CaptureRequest<'_>) -> Result<String, CaptureError> {
    if request.attempt == 0
        || request.attempt > i32::MAX as u32
        || request.command_id == Uuid::nil()
        || request.prompt_fingerprint.0 == [0u8; 32]
        || !valid_id(request.session_id)
        || !lexical_canonical_absolute(request.cwd)
    {
        return Err(CaptureError::InvalidInput);
    }
    if let PreviousCursor::After { entry_id, .. } = request.previous
        && !valid_id(entry_id)
    {
        return Err(CaptureError::InvalidInput);
    }
    let root = request.session_root;
    let root_text = root
        .to_str()
        .filter(|text| lexical_canonical_absolute(text))
        .ok_or(CaptureError::InvalidInput)?;
    let canonical = std::fs::canonicalize(root).map_err(|_| CaptureError::InvalidInput)?;
    if canonical != root
        || !std::fs::metadata(root)
            .map_err(|_| CaptureError::InvalidInput)?
            .is_dir()
    {
        return Err(CaptureError::InvalidInput);
    }
    let pinned = request.pinned_session_path;
    let pinned_text = pinned.to_str().ok_or(CaptureError::InvalidInput)?;
    let name = pinned
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(CaptureError::InvalidInput)?;
    // Закреплённый путь обязан дословно собираться из корня и имени файла:
    // компонентное равенство `Path` пропустило бы алиасы вида `/./` и `//`.
    let expected = if root_text == "/" {
        format!("/{name}")
    } else {
        format!("{root_text}/{name}")
    };
    if pinned_text != expected {
        return Err(CaptureError::InvalidInput);
    }
    let stem = name
        .strip_suffix(".jsonl")
        .ok_or(CaptureError::InvalidInput)?;
    let prefix = stem.rsplit_once('_').map(|(prefix, _)| prefix);
    if name.len() > MAX_FILE_NAME_BYTES
        || prefix.is_none_or(|prefix| prefix.is_empty())
        || session_id_from_path(pinned).as_deref() != Some(request.session_id)
    {
        return Err(CaptureError::InvalidInput);
    }
    Ok(name.to_owned())
}

/// Состояние живого процесса обязано быть покоем и называть закреплённый
/// файл и сессию; занятость или противоречие — отказ, а не ожидание.
fn validate_state(request: &CaptureRequest<'_>) -> Result<(), CaptureError> {
    let state = request
        .state
        .as_object()
        .ok_or(CaptureError::InvalidState)?;
    let session_file = state
        .get("sessionFile")
        .and_then(Value::as_str)
        .ok_or(CaptureError::InvalidState)?;
    let pinned_text = request
        .pinned_session_path
        .to_str()
        .ok_or(CaptureError::InvalidState)?;
    // Поле RPC обязано совпадать с закреплённым путём побайтово: сравнение
    // компонентов нормализовало бы алиасы, а путь из RPC селектором не бывает.
    if session_file != pinned_text
        || state.get("sessionId").and_then(Value::as_str) != Some(request.session_id)
        || state.get("isStreaming").and_then(Value::as_bool) != Some(false)
        || state.get("isCompacting").and_then(Value::as_bool) != Some(false)
        || state.get("pendingMessageCount").and_then(Value::as_u64) != Some(0)
    {
        return Err(CaptureError::InvalidState);
    }
    Ok(())
}

struct RpcSuffix<'a> {
    leaf_id: &'a str,
    entries: Vec<(&'a str, Option<&'a str>)>,
    values: Vec<&'a Value>,
    anchor_index: usize,
}

/// Суффикс RPC: пары (id, родитель) и ссылки на исходные значения записей
/// без копирования и пересборки байтов — полное равенство с файлом позже.
fn parse_rpc_entries<'a>(request: &CaptureRequest<'a>) -> Result<RpcSuffix<'a>, CaptureError> {
    let data = request
        .entries
        .as_object()
        .ok_or(CaptureError::InvalidEntries)?;
    let raw = data
        .get("entries")
        .and_then(Value::as_array)
        .ok_or(CaptureError::InvalidEntries)?;
    if raw.is_empty() || raw.len() > MAX_CHECKPOINT_ENTRIES {
        return Err(CaptureError::InvalidEntries);
    }
    let leaf_id = data
        .get("leafId")
        .and_then(Value::as_str)
        .filter(|leaf| valid_id(leaf))
        .ok_or(CaptureError::InvalidEntries)?;
    let mut entries = Vec::with_capacity(raw.len());
    let mut values = Vec::with_capacity(raw.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(raw.len());
    let mut anchor_index = None;
    for value in raw {
        let entry = value.as_object().ok_or(CaptureError::InvalidEntries)?;
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| valid_id(id))
            .ok_or(CaptureError::InvalidEntries)?;
        if !seen.insert(id) {
            return Err(CaptureError::InvalidEntries);
        }
        let parent_id = match entry.get("parentId") {
            Some(Value::Null) => None,
            Some(Value::String(text)) if valid_id(text) => Some(text.as_str()),
            _ => return Err(CaptureError::InvalidEntries),
        };
        let entry_type = entry
            .get("type")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .ok_or(CaptureError::InvalidEntries)?;
        if entry_type == "message" {
            let message = entry
                .get("message")
                .and_then(Value::as_object)
                .ok_or(CaptureError::InvalidEntries)?;
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .ok_or(CaptureError::InvalidEntries)?;
            if role == "user" {
                if anchor_index.is_some() {
                    return Err(CaptureError::InvalidEntries);
                }
                anchor_index = Some(entries.len());
            }
        }
        entries.push((id, parent_id));
        values.push(value);
    }
    let anchor_index = anchor_index.ok_or(CaptureError::InvalidEntries)?;
    if entries.last().map(|(id, _)| *id) != Some(leaf_id) {
        return Err(CaptureError::InvalidEntries);
    }
    Ok(RpcSuffix {
        leaf_id,
        entries,
        values,
        anchor_index,
    })
}

fn stat_entry_error(error: rustix::io::Errno) -> CaptureError {
    match error {
        rustix::io::Errno::NOENT => CaptureError::MissingFile,
        rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR => CaptureError::UnsafeFile,
        _ => CaptureError::Unreadable,
    }
}

/// Чтение только под дескриптором корня: запись каталога и открытый файл
/// сверяются до и после чтения, размер ограничен до чтения.
fn read_pinned_file(root: &Path, name: &str) -> Result<Vec<u8>, CaptureError> {
    let root_fd = nofollow::open_dir(root).map_err(stat_entry_error)?;
    let root_stat = rustix::fs::fstat(&root_fd).map_err(|_| CaptureError::Unreadable)?;
    if rustix::fs::FileType::from_raw_mode(root_stat.st_mode) != rustix::fs::FileType::Directory
        || root_stat.st_uid != rustix::process::getuid().as_raw()
    {
        return Err(CaptureError::UnsafeFile);
    }
    let pre_entry = rustix::fs::statat(&root_fd, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
        .map_err(stat_entry_error)?;
    if !regular_owned(&pre_entry) {
        return Err(CaptureError::UnsafeFile);
    }
    if pre_entry.st_size < 0 {
        return Err(CaptureError::UnsafeFile);
    }
    if pre_entry.st_size as u64 > MAX_CHECKPOINT_BYTES as u64 {
        return Err(CaptureError::OversizedInput);
    }
    let pre_identity = identity_of_stat(&pre_entry);
    let file = nofollow::open_file(&root_fd, name).map_err(stat_entry_error)?;
    let pre_meta = file.metadata().map_err(|_| CaptureError::Unreadable)?;
    if !pre_meta.is_file()
        || pre_meta.nlink() != 1
        || pre_meta.uid() != rustix::process::getuid().as_raw()
    {
        return Err(CaptureError::UnsafeFile);
    }
    if pre_meta.len() > MAX_CHECKPOINT_BYTES as u64 {
        return Err(CaptureError::OversizedInput);
    }
    if identity_of_metadata(&pre_meta) != pre_identity {
        return Err(CaptureError::UnsafeFile);
    }
    let mut bytes = Vec::with_capacity(pre_meta.len() as usize);
    (&file)
        .take(MAX_CHECKPOINT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| CaptureError::Unreadable)?;
    if bytes.len() > MAX_CHECKPOINT_BYTES {
        return Err(CaptureError::OversizedInput);
    }
    if bytes.len() as u64 != pre_meta.len() {
        return Err(CaptureError::ChangedDuringRead);
    }
    let post_meta = file.metadata().map_err(|_| CaptureError::Unreadable)?;
    if identity_of_metadata(&post_meta) != pre_identity {
        return Err(CaptureError::ChangedDuringRead);
    }
    let post_entry = rustix::fs::statat(&root_fd, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|_| CaptureError::ChangedDuringRead)?;
    if !regular_owned(&post_entry) || identity_of_stat(&post_entry) != pre_identity {
        return Err(CaptureError::ChangedDuringRead);
    }
    Ok(bytes)
}

struct FileEntry {
    id: String,
    parent_id: Option<String>,
    end: usize,
}

#[derive(serde::Deserialize)]
struct LineIdentity<'a> {
    id: &'a str,
    #[serde(rename = "parentId")]
    parent_id: Option<&'a str>,
}

fn line_without_eol(chunk: &[u8]) -> &[u8] {
    let mut line = chunk;
    if let Some(stripped) = line.strip_suffix(b"\n") {
        line = stripped;
    }
    if let Some(stripped) = line.strip_suffix(b"\r") {
        line = stripped;
    }
    line
}

/// Идентичности строк уже проверенных байтов: только id и родитель, без
/// копирования содержимого записей.
fn file_entries(bytes: &[u8]) -> Result<Vec<FileEntry>, CaptureError> {
    let mut entries = Vec::new();
    let mut offset = 0usize;
    for (index, chunk) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
        offset += chunk.len();
        if index == 0 {
            continue;
        }
        let line = std::str::from_utf8(line_without_eol(chunk))
            .map_err(|_| CaptureError::SuffixMismatch)?;
        let identity: LineIdentity<'_> =
            serde_json::from_str(line).map_err(|_| CaptureError::SuffixMismatch)?;
        entries.push(FileEntry {
            id: identity.id.to_owned(),
            parent_id: identity.parent_id.map(str::to_owned),
            end: offset,
        });
    }
    Ok(entries)
}

/// Полное семантическое равенство суффикса: каждая строка файла разбирается
/// по одной в готовое значение и сравнивается по ссылке с записью RPC.
/// Байты в сериализацию не превращаются, а значения строк не накапливаются.
fn verify_rpc_values(
    bytes: &[u8],
    start_index: usize,
    rpc_values: &[&Value],
) -> Result<(), CaptureError> {
    let mut entry_index = 0usize;
    for (index, chunk) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
        if index == 0 {
            continue;
        }
        if entry_index >= start_index {
            let slot = entry_index - start_index;
            let expected = rpc_values.get(slot).ok_or(CaptureError::SuffixMismatch)?;
            let line = std::str::from_utf8(line_without_eol(chunk))
                .map_err(|_| CaptureError::SuffixMismatch)?;
            let value: Value =
                serde_json::from_str(line).map_err(|_| CaptureError::SuffixMismatch)?;
            if &value != *expected {
                return Err(CaptureError::SuffixMismatch);
            }
        }
        entry_index += 1;
    }
    Ok(())
}

/// Захватить байты только что завершённого обычного принятого хода.
///
/// Вызывающий обязан заранее доказать принятый обычный ход владельца, без
/// прерывания, взятия, steering, вложений и преобразования текста, а также
/// сериализацию и неподвижность фактического процесса до и после чтения:
/// одними байтами и ответами RPC покой не выводится.
pub fn capture_settled_checkpoint(
    request: &CaptureRequest<'_>,
) -> Result<CapturedSettledCheckpoint, CaptureError> {
    let name = validate_scalar_inputs(request)?;
    validate_state(request)?;
    let rpc = parse_rpc_entries(request)?;
    let (anchor_id, anchor_parent) = rpc.entries[rpc.anchor_index];
    let bytes = read_pinned_file(request.session_root, &name)?;
    let expectation = SnapshotExpectation {
        session_id: request.session_id,
        cwd: request.cwd,
        leaf_id: rpc.leaf_id,
    };
    let settled =
        validate_settled_snapshot(&bytes, &expectation).map_err(CaptureError::Checkpoint)?;
    let cursor = match request.previous {
        PreviousCursor::FirstInput => AppendCursor::FirstInput,
        PreviousCursor::After { entry_id, .. } => AppendCursor::After(entry_id),
    };
    let anchor = UserAnchor {
        entry_id: anchor_id,
        parent_id: anchor_parent,
        fingerprint: request.prompt_fingerprint,
    };
    let cut = resolve_anchor_at_settle(&bytes, &expectation, cursor, &anchor)
        .map_err(CaptureError::Checkpoint)?;
    let entries = file_entries(&bytes)?;
    let start_index = match request.previous {
        PreviousCursor::FirstInput => 0,
        PreviousCursor::After {
            entry_id,
            byte_len,
            sha256,
        } => {
            if byte_len == 0 || byte_len > bytes.len() || digest_of(&bytes[..byte_len]) != sha256 {
                return Err(CaptureError::PreviousPrefixMismatch);
            }
            let cursor_index = entries
                .iter()
                .position(|entry| entry.id == entry_id)
                .ok_or(CaptureError::PreviousPrefixMismatch)?;
            if entries[cursor_index].end != byte_len {
                return Err(CaptureError::PreviousPrefixMismatch);
            }
            cursor_index + 1
        }
    };
    let suffix = &entries[start_index..];
    if suffix.len() != rpc.entries.len() {
        return Err(CaptureError::SuffixMismatch);
    }
    for (file_entry, (rpc_id, rpc_parent)) in suffix.iter().zip(&rpc.entries) {
        if file_entry.id != *rpc_id || file_entry.parent_id.as_deref() != *rpc_parent {
            return Err(CaptureError::SuffixMismatch);
        }
    }
    verify_rpc_values(&bytes, start_index, &rpc.values)?;
    Ok(CapturedSettledCheckpoint {
        bytes,
        settled,
        cut,
        command_id: request.command_id,
        attempt: request.attempt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::pi::sessions::checkpoint::{
        CheckpointError, MAX_CHECKPOINT_BYTES, MAX_CHECKPOINT_ENTRIES, user_input_fingerprint,
    };
    use serde_json::{Value, json};
    use sha2::Sha256;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    const SID: &str = "00000000-0000-0000-0000-000000000001";
    const NAME: &str = "2026-12-02T05-47-05-674Z_00000000-0000-0000-0000-000000000001.jsonl";
    const CWD: &str = "/srv/pi-test/project";
    const COMMAND: &str = "00000000-0000-0000-0000-0000000000aa";
    type Mutations = Vec<Box<dyn Fn(&mut Value)>>;

    fn digest_of(bytes: &[u8]) -> [u8; 32] {
        let mut out = [0u8; 32];
        out.copy_from_slice(&<Sha256 as sha2::Digest>::digest(bytes));
        out
    }

    fn parent(value: Option<&str>) -> Value {
        match value {
            Some(id) => json!(id),
            None => Value::Null,
        }
    }

    fn header(id: &str, cwd: &str) -> String {
        json!({"type": "session", "version": 3, "id": id,
               "timestamp": "2026-12-02T05:47:05.674Z", "cwd": cwd})
        .to_string()
    }

    fn model_change(id: &str, parent_id: Option<&str>) -> String {
        json!({"type": "model_change", "id": id, "parentId": parent(parent_id),
               "timestamp": "2026-12-02T05:47:05.674Z",
               "provider": "fake-provider", "modelId": "fake-model"})
        .to_string()
    }

    fn thinking_change(id: &str, parent_id: Option<&str>) -> String {
        json!({"type": "thinking_level_change", "id": id, "parentId": parent(parent_id),
               "timestamp": "2026-12-02T05:47:05.674Z", "thinkingLevel": "off"})
        .to_string()
    }

    fn system_msg(id: &str, parent_id: Option<&str>) -> String {
        json!({"type": "message", "id": id, "parentId": parent(parent_id),
               "timestamp": "2026-12-02T05:47:05.674Z",
               "message": {"role": "system", "content": "",
                           "sections": {"preamble": "boot", "cwd": "work"},
                           "timestamp": 1760000000000i64}})
        .to_string()
    }

    fn user(id: &str, parent_id: Option<&str>, text: &str) -> String {
        json!({"type": "message", "id": id, "parentId": parent(parent_id),
               "timestamp": "2026-12-02T05:47:05.674Z",
               "message": {"role": "user",
                           "content": [{"type": "text", "text": text}],
                           "timestamp": 1760000000000i64}})
        .to_string()
    }

    fn assistant(id: &str, parent_id: Option<&str>, text: &str, msg: &str) -> String {
        let signature = json!({"v": 1, "id": msg}).to_string();
        json!({"type": "message", "id": id, "parentId": parent(parent_id),
               "timestamp": "2026-12-02T05:47:06.674Z",
               "message": {"role": "assistant",
                           "content": [{"type": "text", "text": text,
                                        "textSignature": signature}],
                           "api": "openai-responses", "provider": "fake-provider",
                           "model": "fake-model", "stopReason": "stop",
                           "timestamp": 1760000001000i64}})
        .to_string()
    }

    /// Преамбула Pi 1.10.0 и два хода с текстами alpha, beta.
    fn alpha_beta_lines() -> Vec<String> {
        vec![
            header(SID, CWD),
            model_change("m1", None),
            thinking_change("t1", Some("m1")),
            system_msg("s1", Some("t1")),
            user("u1", Some("s1"), "alpha-secret-text"),
            assistant("a1", Some("u1"), "answer one", "msg_fixture1"),
            user("u2", Some("a1"), "beta-secret-text"),
            assistant("a2", Some("u2"), "answer two", "msg_fixture2"),
        ]
    }

    /// A/B/A: один текст в трёх ходах; поворот различают только курсор и id.
    fn aba_lines() -> Vec<String> {
        vec![
            header(SID, CWD),
            model_change("m1", None),
            thinking_change("t1", Some("m1")),
            system_msg("s1", Some("t1")),
            user("u1", Some("s1"), "same-text"),
            assistant("a1", Some("u1"), "answer one", "msg_fixture1"),
            user("u2", Some("a1"), "same-text"),
            assistant("a2", Some("u2"), "answer two", "msg_fixture2"),
            user("u3", Some("a2"), "same-text"),
            assistant("a3", Some("u3"), "answer three", "msg_fixture3"),
        ]
    }

    fn bytes_of(lines: &[String]) -> Vec<u8> {
        let mut text = lines.join("\n");
        text.push('\n');
        text.into_bytes()
    }

    struct Fixture {
        _dir: TempDir,
        root: PathBuf,
        pinned: PathBuf,
        lines: Vec<String>,
        bytes: Vec<u8>,
    }

    impl Fixture {
        fn new(lines: Vec<String>) -> Self {
            let dir = TempDir::new().unwrap();
            let root = fs::canonicalize(dir.path()).unwrap();
            let pinned = root.join(NAME);
            let bytes = bytes_of(&lines);
            fs::write(&pinned, &bytes).unwrap();
            Self {
                _dir: dir,
                root,
                pinned,
                lines,
                bytes,
            }
        }

        fn entry_values(&self) -> Vec<Value> {
            self.lines[1..]
                .iter()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }

        /// `get_entries` данные: записи с `start` в общем списке записей и лист.
        fn entries_data(&self, start: usize, leaf: &str) -> Value {
            json!({"entries": self.entry_values()[start..], "leafId": leaf})
        }

        fn entries_range(&self, range: std::ops::Range<usize>, leaf: &str) -> Value {
            json!({"entries": self.entry_values()[range], "leafId": leaf})
        }

        fn state(&self) -> Value {
            json!({
                "sessionFile": self.pinned.to_string_lossy(),
                "sessionId": SID,
                "isStreaming": false,
                "isCompacting": false,
                "pendingMessageCount": 0,
                "messageCount": 2,
                "thinkingLevel": "off",
                "model": {"id": "fake-model", "provider": "fake-provider"},
            })
        }

        fn request<'a>(
            &'a self,
            state: &'a Value,
            entries: &'a Value,
            previous: PreviousCursor<'a>,
            text: &str,
        ) -> CaptureRequest<'a> {
            CaptureRequest {
                session_root: &self.root,
                pinned_session_path: &self.pinned,
                session_id: SID,
                cwd: CWD,
                command_id: Uuid::parse_str(COMMAND).unwrap(),
                attempt: 1,
                prompt_fingerprint: user_input_fingerprint(text),
                previous,
                state,
                entries,
            }
        }

        /// Запись после заголовка с индексом `entry_index` кончается на этом
        /// числе строк файла (сама строка + перевод).
        fn through(&self, line_count: usize) -> (usize, [u8; 32]) {
            let prefix = bytes_of(&self.lines[..line_count]);
            (prefix.len(), digest_of(&prefix))
        }
    }

    #[test]
    fn first_input_captures_first_turn_without_leaking_content() {
        let fx = Fixture::new(alpha_beta_lines());
        let state = fx.state();
        // Первый покой: записи только до a1, предыдущий пользователь отсутствует.
        let entries = fx.entries_range(0..5, "a1");
        let first_bytes = fx.bytes_of_first();
        fs::write(&fx.pinned, &first_bytes).unwrap();
        let first = fx.request(
            &state,
            &entries,
            PreviousCursor::FirstInput,
            "alpha-secret-text",
        );
        let captured = capture_settled_checkpoint(&first).unwrap();
        assert_eq!(captured.bytes(), fx.bytes_of_first());
        assert_eq!(captured.settled().leaf_id, "a1");
        assert_eq!(captured.settled().pair_count, 1);
        assert_eq!(captured.settled().sha256, digest_of(&fx.bytes_of_first()));
        assert_eq!(captured.prefix_cut().anchor_entry_id, "u1");
        assert_eq!(captured.prefix_cut().prefix_pair_count, 0);
        assert_eq!(captured.command_id(), Uuid::parse_str(COMMAND).unwrap());
        assert_eq!(captured.attempt(), 1);
        let debug = format!("{:?}", captured);
        assert!(!debug.contains("alpha-secret-text"), "{debug}");
        assert!(!debug.contains(CWD), "{debug}");
        assert!(
            !debug.contains(&fx.root.to_string_lossy().to_string()),
            "{debug}"
        );
    }

    impl Fixture {
        fn bytes_of_first(&self) -> Vec<u8> {
            bytes_of(&self.lines[..6])
        }
    }

    #[test]
    fn second_turn_uses_previous_prefix_and_ab_a_by_cursor_and_id() {
        let fx = Fixture::new(aba_lines());
        let state = fx.state();
        // Второй ход: курсор после a1 (6 строк файла), суффикс с u2.
        let (len, sha) = fx.through(6);
        let entries2 = fx.entries_range(5..7, "a2");
        let req2 = fx.request(
            &state,
            &entries2,
            PreviousCursor::After {
                entry_id: "a1",
                byte_len: len,
                sha256: sha,
            },
            "same-text",
        );
        // Файл на диске шире снимка второго хода: для захвата пишем префикс до a2.
        let through_a2 = bytes_of(&fx.lines[..8]);
        fs::write(&fx.pinned, &through_a2).unwrap();
        let cap2 = capture_settled_checkpoint(&req2).unwrap();
        assert_eq!(cap2.bytes(), through_a2.as_slice());
        assert_eq!(cap2.prefix_cut().anchor_entry_id, "u2");
        assert_eq!(cap2.prefix_cut().prefix_pair_count, 1);

        // Третий ход с тем же текстом: курсор после a2, якорь u3.
        let (len2, sha2) = fx.through(8);
        let entries3 = fx.entries_range(7..9, "a3");
        let req3 = fx.request(
            &state,
            &entries3,
            PreviousCursor::After {
                entry_id: "a2",
                byte_len: len2,
                sha256: sha2,
            },
            "same-text",
        );
        fs::write(&fx.pinned, &fx.bytes).unwrap();
        let cap3 = capture_settled_checkpoint(&req3).unwrap();
        assert_eq!(cap3.prefix_cut().anchor_entry_id, "u3");
        assert_eq!(cap3.prefix_cut().prefix_pair_count, 2);
        assert_ne!(
            cap2.prefix_cut().prefix_sha256,
            cap3.prefix_cut().prefix_sha256
        );

        // Тот же текст, но курсор уже после якоря: отказ разрешителя якоря.
        fs::write(&fx.pinned, &through_a2).unwrap();
        let stale = fx.request(
            &state,
            &entries2,
            PreviousCursor::After {
                entry_id: "a2",
                byte_len: len2,
                sha256: sha2,
            },
            "same-text",
        );
        assert_eq!(
            capture_settled_checkpoint(&stale).err(),
            Some(CaptureError::Checkpoint(CheckpointError::CursorAfterAnchor))
        );
    }

    #[test]
    fn stale_or_tampered_previous_prefix_is_refused() {
        let fx = Fixture::new(alpha_beta_lines());
        let (len, sha) = fx.through(6);
        let state = fx.state();
        let entries = fx.entries_data(5, "a2");

        // Неверный дайджест префикса при верной длине.
        let bad_digest = fx.request(
            &state,
            &entries,
            PreviousCursor::After {
                entry_id: "a1",
                byte_len: len,
                sha256: [7u8; 32],
            },
            "beta-secret-text",
        );
        assert_eq!(
            capture_settled_checkpoint(&bad_digest).err(),
            Some(CaptureError::PreviousPrefixMismatch)
        );

        // Длина не на границе строки курсора.
        let mid_line = fx.request(
            &state,
            &entries,
            PreviousCursor::After {
                entry_id: "a1",
                byte_len: len - 1,
                sha256: digest_of(&fx.bytes[..len - 1]),
            },
            "beta-secret-text",
        );
        assert_eq!(
            capture_settled_checkpoint(&mid_line).err(),
            Some(CaptureError::PreviousPrefixMismatch)
        );

        // Префикс на диске подменён до курсора при старом дайджесте вызывающего.
        let mut tampered = fx.lines.clone();
        tampered[1] = tampered[1].replace("fake-model", "fake-modeX");
        fs::write(&fx.pinned, bytes_of(&tampered)).unwrap();
        let tamper = fx.request(
            &state,
            &entries,
            PreviousCursor::After {
                entry_id: "a1",
                byte_len: len,
                sha256: sha,
            },
            "beta-secret-text",
        );
        assert_eq!(
            capture_settled_checkpoint(&tamper).err(),
            Some(CaptureError::PreviousPrefixMismatch)
        );

        // Первый ввод объявлен для файла, где пользователь уже был.
        let first = fx.request(
            &state,
            &entries,
            PreviousCursor::FirstInput,
            "beta-secret-text",
        );
        assert_eq!(
            capture_settled_checkpoint(&first).err(),
            Some(CaptureError::Checkpoint(
                CheckpointError::DoubleCandidateAfterCursor
            ))
        );
    }

    #[test]
    fn missing_extra_or_reordered_rpc_suffix_is_refused() {
        let fx = Fixture::new(alpha_beta_lines());
        let state = fx.state();
        let (len, sha) = fx.through(6);
        let previous = PreviousCursor::After {
            entry_id: "a1",
            byte_len: len,
            sha256: sha,
        };
        // Нет ассистента в суффиксе: лист не совпадает с последней записью RPC.
        let missing = json!({"entries": [fx.entry_values()[5].clone()], "leafId": "a2"});
        assert_eq!(
            capture_settled_checkpoint(&fx.request(&state, &missing, previous, "beta-secret-text"))
                .err(),
            Some(CaptureError::InvalidEntries)
        );

        // Лишняя доброкачественная запись посредине суффикса.
        let mut extra_entries = vec![fx.entry_values()[5].clone()];
        extra_entries.push(serde_json::from_str::<Value>(&model_change("x9", Some("u2"))).unwrap());
        extra_entries.push(fx.entry_values()[6].clone());
        let extra = json!({"entries": extra_entries, "leafId": "a2"});
        assert_eq!(
            capture_settled_checkpoint(&fx.request(&state, &extra, previous, "beta-secret-text"))
                .err(),
            Some(CaptureError::SuffixMismatch)
        );

        // Переставленные записи суффикса.
        let reordered = json!({
            "entries": [fx.entry_values()[6].clone(), fx.entry_values()[5].clone()],
            "leafId": "a2",
        });
        assert_eq!(
            capture_settled_checkpoint(&fx.request(
                &state,
                &reordered,
                previous,
                "beta-secret-text"
            ))
            .err(),
            Some(CaptureError::InvalidEntries)
        );

        // Суффикс первого хода без преамбулы: файл длиннее RPC.
        let short_first = json!({
            "entries": [fx.entry_values()[3].clone(), fx.entry_values()[4].clone()],
            "leafId": "a1",
        });
        let first_req = fx.request(
            &state,
            &short_first,
            PreviousCursor::FirstInput,
            "alpha-secret-text",
        );
        let first_bytes = bytes_of(&fx.lines[..6]);
        fs::write(&fx.pinned, &first_bytes).unwrap();
        assert_eq!(
            capture_settled_checkpoint(&first_req).err(),
            Some(CaptureError::SuffixMismatch)
        );

        // Пустой суффикс RPC.
        fs::write(&fx.pinned, &fx.bytes).unwrap();
        let empty = json!({"entries": [], "leafId": "a2"});
        assert_eq!(
            capture_settled_checkpoint(&fx.request(&state, &empty, previous, "beta-secret-text"))
                .err(),
            Some(CaptureError::InvalidEntries)
        );
    }

    #[test]
    fn busy_or_contradictory_state_and_identity_mismatches_are_refused() {
        let fx = Fixture::new(alpha_beta_lines());
        let mut entries = fx.entries_data(5, "a2");
        let (len, sha) = fx.through(6);
        let previous = PreviousCursor::After {
            entry_id: "a1",
            byte_len: len,
            sha256: sha,
        };
        let other_file = fx.root.join("other.jsonl").to_string_lossy().into_owned();
        let mutations: Mutations = vec![
            Box::new(|s: &mut Value| s["isStreaming"] = json!(true)),
            Box::new(|s: &mut Value| s["isCompacting"] = json!(true)),
            Box::new(|s: &mut Value| s["pendingMessageCount"] = json!(1)),
            Box::new(|s: &mut Value| {
                s.as_object_mut().unwrap().remove("pendingMessageCount");
            }),
            Box::new(|s: &mut Value| s["pendingMessageCount"] = Value::Null),
            Box::new(|s: &mut Value| s["pendingMessageCount"] = json!(-1)),
            Box::new(|s: &mut Value| s["pendingMessageCount"] = json!("0")),
            Box::new(|s: &mut Value| {
                s.as_object_mut().unwrap().remove("isStreaming");
            }),
            Box::new(|s: &mut Value| {
                s["sessionId"] = json!("00000000-0000-0000-0000-000000000002")
            }),
            Box::new(move |s: &mut Value| s["sessionFile"] = json!(other_file.clone())),
        ];
        for mutate in mutations {
            let mut state = fx.state();
            mutate(&mut state);
            assert_eq!(
                capture_settled_checkpoint(&fx.request(
                    &state,
                    &entries,
                    previous,
                    "beta-secret-text"
                ))
                .err(),
                Some(CaptureError::InvalidState)
            );
        }

        // Неверный физический cwd и неверный отпечаток текста.
        let state = fx.state();
        let mut wrong_cwd = fx.request(&state, &entries, previous, "beta-secret-text");
        wrong_cwd.cwd = "/srv/pi-test/other";
        assert_eq!(
            capture_settled_checkpoint(&wrong_cwd).err(),
            Some(CaptureError::Checkpoint(CheckpointError::CwdMismatch))
        );
        let wrong_text = fx.request(&state, &entries, previous, "another-text");
        assert_eq!(
            capture_settled_checkpoint(&wrong_text).err(),
            Some(CaptureError::Checkpoint(
                CheckpointError::AnchorFingerprintMismatch
            ))
        );

        // Лист RPC не равен последней записи.
        entries["leafId"] = json!("zzz");
        assert_eq!(
            capture_settled_checkpoint(&fx.request(&state, &entries, previous, "beta-secret-text"))
                .err(),
            Some(CaptureError::InvalidEntries)
        );
    }

    #[test]
    fn bad_caller_inputs_are_refused_before_reading() {
        let fx = Fixture::new(alpha_beta_lines());
        let state = fx.state();
        let entries = fx.entries_data(5, "a2");
        let (len, sha) = fx.through(6);
        let previous = PreviousCursor::After {
            entry_id: "a1",
            byte_len: len,
            sha256: sha,
        };
        let base = || fx.request(&state, &entries, previous, "beta-secret-text");

        let mut zero_attempt = base();
        zero_attempt.attempt = 0;
        assert_eq!(
            capture_settled_checkpoint(&zero_attempt).err(),
            Some(CaptureError::InvalidInput)
        );

        let mut huge_attempt = base();
        huge_attempt.attempt = u32::try_from(i32::MAX).unwrap() + 1;
        assert_eq!(
            capture_settled_checkpoint(&huge_attempt).err(),
            Some(CaptureError::InvalidInput)
        );

        let mut nil_command = base();
        nil_command.command_id = Uuid::nil();
        assert_eq!(
            capture_settled_checkpoint(&nil_command).err(),
            Some(CaptureError::InvalidInput)
        );

        let mut zero_fingerprint = base();
        zero_fingerprint.prompt_fingerprint = UserInputFingerprint([0u8; 32]);
        assert_eq!(
            capture_settled_checkpoint(&zero_fingerprint).err(),
            Some(CaptureError::InvalidInput)
        );

        let mut bad_session = base();
        bad_session.session_id = "bad session";
        assert_eq!(
            capture_settled_checkpoint(&bad_session).err(),
            Some(CaptureError::InvalidInput)
        );

        // Файл вне доверенного корня исполнения и неканонический корень.
        let other_dir = TempDir::new().unwrap();
        let other_root = fs::canonicalize(other_dir.path()).unwrap();
        let other_pinned = other_root.join(NAME);
        fs::write(&other_pinned, &fx.bytes).unwrap();
        let mut outside = base();
        outside.pinned_session_path = &other_pinned;
        assert_eq!(
            capture_settled_checkpoint(&outside).err(),
            Some(CaptureError::InvalidInput)
        );

        let uncanonical = fx.root.join("..").join(fx.root.file_name().unwrap());
        let mut bad_root = base();
        bad_root.session_root = &uncanonical;
        assert_eq!(
            capture_settled_checkpoint(&bad_root).err(),
            Some(CaptureError::InvalidInput)
        );

        let relative_root = Path::new("relative/root");
        let mut rel = base();
        rel.session_root = relative_root;
        assert_eq!(
            capture_settled_checkpoint(&rel).err(),
            Some(CaptureError::InvalidInput)
        );

        // Имя файла называет другую сессию.
        let wrong_name = fx
            .root
            .join("2026-12-02T05-47-05-674Z_00000000-0000-0000-0000-000000000002.jsonl");
        fs::write(&wrong_name, &fx.bytes).unwrap();
        let mut wrong_file = base();
        wrong_file.pinned_session_path = &wrong_name;
        assert_eq!(
            capture_settled_checkpoint(&wrong_file).err(),
            Some(CaptureError::InvalidInput)
        );
    }

    #[test]
    fn links_fifo_hardlink_and_missing_are_refused_without_leaks() {
        let fx = Fixture::new(alpha_beta_lines());
        let state = fx.state();
        let entries = fx.entries_data(5, "a2");
        let (len, sha) = fx.through(6);
        let previous = PreviousCursor::After {
            entry_id: "a1",
            byte_len: len,
            sha256: sha,
        };
        let req = || fx.request(&state, &entries, previous, "beta-secret-text");

        // Отсутствует файл.
        fs::remove_file(&fx.pinned).unwrap();
        assert_eq!(
            capture_settled_checkpoint(&req()).err(),
            Some(CaptureError::MissingFile)
        );

        // Симлинк на настоящее содержимое под тем же именем.
        let target = fx.root.join("real-target.jsonl");
        fs::write(&target, &fx.bytes).unwrap();
        std::os::unix::fs::symlink(&target, &fx.pinned).unwrap();
        let error = capture_settled_checkpoint(&req()).unwrap_err();
        assert_eq!(error, CaptureError::UnsafeFile);
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains("real-target"), "{shown}");
        assert!(
            !shown.contains(&fx.root.to_string_lossy().to_string()),
            "{shown}"
        );
        fs::remove_file(&fx.pinned).unwrap();

        // Жёсткая ссылка: счётчик связей больше одного.
        fs::hard_link(&target, &fx.pinned).unwrap();
        assert_eq!(
            capture_settled_checkpoint(&req()).err(),
            Some(CaptureError::UnsafeFile)
        );
        fs::remove_file(&fx.pinned).unwrap();

        // FIFO вместо обычного файла.
        let status = std::process::Command::new("mkfifo")
            .arg(&fx.pinned)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            capture_settled_checkpoint(&req()).err(),
            Some(CaptureError::UnsafeFile)
        );
        fs::remove_file(&fx.pinned).unwrap();

        // Восстановленный обычный файл снова захватывается.
        fs::write(&fx.pinned, &fx.bytes).unwrap();
        assert!(capture_settled_checkpoint(&req()).is_ok());
    }

    #[test]
    fn oversized_file_and_entry_list_are_refused() {
        let fx = Fixture::new(alpha_beta_lines());
        let state = fx.state();
        let entries = fx.entries_data(5, "a2");
        let (len, sha) = fx.through(6);
        let previous = PreviousCursor::After {
            entry_id: "a1",
            byte_len: len,
            sha256: sha,
        };
        let req = fx.request(&state, &entries, previous, "beta-secret-text");

        let mut huge = vec![b'x'; MAX_CHECKPOINT_BYTES + 1];
        huge[0] = b'{';
        fs::write(&fx.pinned, &huge).unwrap();
        assert_eq!(
            capture_settled_checkpoint(&req).err(),
            Some(CaptureError::OversizedInput)
        );

        // Слишком много записей в RPC-суффиксе при годном файле.
        fs::write(&fx.pinned, &fx.bytes).unwrap();
        let many: Vec<Value> = (0..=MAX_CHECKPOINT_ENTRIES)
            .map(|i| {
                json!({"type": "message", "id": format!("e{i}"),
                       "parentId": if i == 0 { Value::Null } else { json!(format!("e{}", i - 1)) },
                       "timestamp": "t",
                       "message": {"role": "user", "content": "x"}})
            })
            .collect();
        let many_entries = json!({"entries": many, "leafId": format!("e{MAX_CHECKPOINT_ENTRIES}")});
        let many_req = fx.request(&state, &many_entries, previous, "beta-secret-text");
        assert_eq!(
            capture_settled_checkpoint(&many_req).err(),
            Some(CaptureError::InvalidEntries)
        );
    }

    #[test]
    fn rpc_content_changes_with_same_ids_are_refused() {
        let fx = Fixture::new(alpha_beta_lines());
        let state = fx.state();
        let (len, sha) = fx.through(6);
        let previous = PreviousCursor::After {
            entry_id: "a1",
            byte_len: len,
            sha256: sha,
        };
        let base = fx.entries_data(5, "a2");
        macro_rules! attempt {
            ($entries:expr) => {
                fx.request(&state, $entries, previous, "beta-secret-text")
            };
        }

        // Только RPC-текст пользователя отличается при тех же id.
        let mut changed_user = base.clone();
        changed_user["entries"][0]["message"]["content"][0]["text"] = json!("beta-changed-text");
        assert_eq!(
            capture_settled_checkpoint(&attempt!(&changed_user)).err(),
            Some(CaptureError::SuffixMismatch)
        );

        // Роль ассистента в RPC подменена на системную при тех же id.
        let mut changed_role = base.clone();
        changed_role["entries"][1]["message"]["role"] = json!("system");
        assert_eq!(
            capture_settled_checkpoint(&attempt!(&changed_role)).err(),
            Some(CaptureError::SuffixMismatch)
        );

        // Итоговый текст и подпись ассистента в RPC не совпадают с файлом.
        let mut changed_text = base.clone();
        changed_text["entries"][1]["message"]["content"][0]["text"] = json!("answer forged");
        assert_eq!(
            capture_settled_checkpoint(&attempt!(&changed_text)).err(),
            Some(CaptureError::SuffixMismatch)
        );
        let mut changed_signature = base.clone();
        changed_signature["entries"][1]["message"]["content"][0]["textSignature"] =
            json!("{\"v\":1,\"id\":\"msg_other\"}");
        assert_eq!(
            capture_settled_checkpoint(&attempt!(&changed_signature)).err(),
            Some(CaptureError::SuffixMismatch)
        );

        // Ошибка остановки и инструмент только в RPC при неизменном файле.
        let mut changed_stop = base.clone();
        changed_stop["entries"][1]["message"]["stopReason"] = json!("error");
        changed_stop["entries"][1]["message"]["errorMessage"] = json!("boom");
        assert_eq!(
            capture_settled_checkpoint(&attempt!(&changed_stop)).err(),
            Some(CaptureError::SuffixMismatch)
        );
        let mut changed_tool = base.clone();
        changed_tool["entries"][1]["message"]["content"] = json!([
            {"type": "toolCall", "id": "call1", "name": "fake", "arguments": {}}
        ]);
        assert_eq!(
            capture_settled_checkpoint(&attempt!(&changed_tool)).err(),
            Some(CaptureError::SuffixMismatch)
        );

        // Другой порядок ключей объекта записи — то же значение: захват успешен.
        let mut reordered_keys = base.clone();
        let original = reordered_keys["entries"][0].as_object().unwrap().clone();
        let mut reversed = serde_json::Map::new();
        for (key, value) in original.iter().rev() {
            reversed.insert(key.clone(), value.clone());
        }
        reordered_keys["entries"][0] = Value::Object(reversed);
        assert!(capture_settled_checkpoint(&attempt!(&reordered_keys)).is_ok());

        // Несовпадающая метаданная преамбулы первого хода в RPC первого покоя.
        let first_entries = fx.entries_range(0..5, "a1");
        let mut changed_model = first_entries.clone();
        changed_model["entries"][0]["modelId"] = json!("other-model");
        let first_req = fx.request(
            &state,
            &changed_model,
            PreviousCursor::FirstInput,
            "alpha-secret-text",
        );
        let first_bytes = fx.bytes_of_first();
        fs::write(&fx.pinned, &first_bytes).unwrap();
        assert_eq!(
            capture_settled_checkpoint(&first_req).err(),
            Some(CaptureError::SuffixMismatch)
        );
    }

    #[test]
    fn lexical_path_aliases_and_exact_state_file_are_refused() {
        let fx = Fixture::new(alpha_beta_lines());
        let state = fx.state();
        let entries = fx.entries_data(5, "a2");
        let (len, sha) = fx.through(6);
        let previous = PreviousCursor::After {
            entry_id: "a1",
            byte_len: len,
            sha256: sha,
        };
        let root_text = fx.root.to_string_lossy().into_owned();

        // Корень с завершающим слэшем, точкой и двойным слэшем.
        for bad_root in [
            PathBuf::from(format!("{root_text}/")),
            fx.root.join("."),
            PathBuf::from(format!("//{}", root_text.trim_start_matches('/'))),
        ] {
            let mut req = fx.request(&state, &entries, previous, "beta-secret-text");
            req.session_root = &bad_root;
            assert_eq!(
                capture_settled_checkpoint(&req).err(),
                Some(CaptureError::InvalidInput)
            );
        }

        // Закреплённый путь с точкой, двойным слэшем и завершающим слэшем.
        for bad_pinned in [
            fx.root.join(".").join(NAME),
            PathBuf::from(format!("{root_text}//{NAME}")),
            PathBuf::from(format!("{root_text}/{NAME}/")),
        ] {
            let mut req = fx.request(&state, &entries, previous, "beta-secret-text");
            req.pinned_session_path = &bad_pinned;
            assert_eq!(
                capture_settled_checkpoint(&req).err(),
                Some(CaptureError::InvalidInput)
            );
        }

        // Физический cwd не в канонической лексической форме.
        for bad_cwd in ["/srv/pi-test/project/", "/srv/pi-test/./project"] {
            let mut req = fx.request(&state, &entries, previous, "beta-secret-text");
            req.cwd = bad_cwd;
            assert_eq!(
                capture_settled_checkpoint(&req).err(),
                Some(CaptureError::InvalidInput)
            );
        }

        // sessionFile в RPC обязан совпадать с закреплённым путём побайтово.
        for aliased in [
            format!("{root_text}/./{NAME}"),
            format!("{root_text}//{NAME}"),
            format!("{root_text}/{NAME}/"),
        ] {
            let mut aliased_state = fx.state();
            aliased_state["sessionFile"] = json!(aliased);
            let req = fx.request(&aliased_state, &entries, previous, "beta-secret-text");
            assert_eq!(
                capture_settled_checkpoint(&req).err(),
                Some(CaptureError::InvalidState)
            );
        }
    }

    #[test]
    fn debug_never_shows_path_like_id_canaries() {
        let fx = Fixture::new(alpha_beta_lines());
        let state = fx.state();
        let entries = fx.entries_data(5, "a2");
        let (len, sha) = fx.through(6);
        let mut req = fx.request(
            &state,
            &entries,
            PreviousCursor::After {
                entry_id: "a1",
                byte_len: len,
                sha256: sha,
            },
            "beta-secret-text",
        );
        req.session_id = "/srv/canary/secret-session-id";
        let shown = format!("{:?}", req);
        assert!(!shown.contains("canary"), "{shown}");
        let error = capture_settled_checkpoint(&req).unwrap_err();
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains("canary"), "{shown}");
    }
}
