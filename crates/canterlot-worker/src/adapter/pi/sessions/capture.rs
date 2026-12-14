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
use std::fs::File;
use std::io::Read as _;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use super::checkpoint::{
    AppendCursor, CheckpointError, MAX_CHECKPOINT_BYTES, MAX_CHECKPOINT_ENTRIES, PrefixCut,
    SettledSnapshot, SnapshotExpectation, UserAnchor, UserInputFingerprint,
    resolve_anchor_at_settle, validate_settled_snapshot, verify_prefix_again,
    verify_snapshot_again,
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

/// Доверенные ожидания вызывающего для прямого чтения закреплённого файла:
/// канонический корень исполнителя, прямой файл в нём, точный нативный id
/// сессии и фактический рабочий каталог запуска процесса. Пути из ответов
/// Pi селектором не становятся.
#[derive(Clone, Copy)]
pub struct PinnedSessionExpectation<'a> {
    pub session_root: &'a Path,
    pub pinned_session_path: &'a Path,
    pub session_id: &'a str,
    pub cwd: &'a str,
}

/// Факты запуска свежего процесса Pi в записи вызывающего: процесс создан
/// заново, без продолжения (`resume`/`--continue`), без форка от чужого
/// файла и без уже отправленного ввода. Положительное доказательство
/// первого хода — конъюнкция всех фактов, а не само отсутствие файла.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FreshSpawnFacts {
    pub fresh_process: bool,
    pub resumed: bool,
    pub forked: bool,
    pub earlier_input_sent: bool,
}

/// Привязка свежего процесса к точному нативному id. Вызывающий заполняет
/// её из собственной записи запуска; отсутствующий или неположительный
/// факт первый ход не доказывает.
#[derive(Clone)]
pub struct FreshProcessProof {
    session_id: String,
    facts: FreshSpawnFacts,
}

impl FreshProcessProof {
    pub fn new(session_id: &str, facts: FreshSpawnFacts) -> Self {
        Self {
            session_id: session_id.to_owned(),
            facts,
        }
    }

    fn proves_fresh_for(&self, session_id: &str) -> bool {
        self.session_id == session_id
            && valid_id(&self.session_id)
            && self.facts.fresh_process
            && !self.facts.resumed
            && !self.facts.forked
            && !self.facts.earlier_input_sent
    }
}

impl fmt::Debug for FreshProcessProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FreshProcessProof")
            .field("session_id", &"[REDACTED]")
            .field("fresh_process", &self.facts.fresh_process)
            .field("resumed", &self.facts.resumed)
            .field("forked", &self.facts.forked)
            .field("earlier_input_sent", &self.facts.earlier_input_sent)
            .finish()
    }
}

/// Стабильная часть идентичности файла и корня: устройство, inode и владелец.
/// Размер и времена для продолжающегося файла меняются обычным дописыванием,
/// поэтому в межходовую привязку они не входят.
type StatIdentity = (u64, u64, u32);

/// Курсор перед ходом: непрозрачное доказательство состояния закреплённого
/// файла в момент передачи. Для существующего файла — хвост проверенной
/// цепочки покоя с полной длиной и SHA-256 байтов и закреплённой
/// идентичностью; для отсутствующего — явная первая граница, допустимая
/// только при положительном доказательстве свежего процесса и проверенном
/// `ENOENT` финальной записи под дескриптором корня. Дескрипторы корня и
/// существующего файла удерживаются живыми в курсоре: открытая inode не
/// может быть переиспользована файловой системой для нового файла, поэтому
/// сверка свежего открытия с удержанным дескриптором закрывает пересоздание
/// с тем же номером, которое одни числа идентичности не различают. Исходный
/// канонический путь корня и файла привязан дословно: переименование корня
/// со свежим ожиданием по новому пути курсор не удовлетворяет. Сам файл
/// покой живого процесса не доказывает: неподвижность и отсутствие хода
/// до и после чтения обязан доказать вызывающий.
pub struct PreTurnCursor {
    first_input: bool,
    root_path: PathBuf,
    pinned_path: PathBuf,
    root_fd: OwnedFd,
    file_fd: Option<File>,
    file_name: String,
    session_id: String,
    cwd: String,
    root_identity: StatIdentity,
    pinned_identity: Option<StatIdentity>,
    leaf_id: Option<String>,
    byte_len: usize,
    sha256: [u8; 32],
}

impl PreTurnCursor {
    pub fn is_first_input(&self) -> bool {
        self.first_input
    }

    /// Предыдущий курсор для захвата снимка: первая граница либо хвост
    /// базовой цепочки с длиной и дайджестом полных байтов.
    pub fn previous_cursor(&self) -> PreviousCursor<'_> {
        match &self.leaf_id {
            Some(leaf_id) => PreviousCursor::After {
                entry_id: leaf_id,
                byte_len: self.byte_len,
                sha256: self.sha256,
            },
            None => PreviousCursor::FirstInput,
        }
    }

    /// Идентификатор последней записи базовой цепочки, если она была.
    pub fn leaf_id(&self) -> Option<&str> {
        self.leaf_id.as_deref()
    }

    pub fn byte_len(&self) -> usize {
        self.byte_len
    }

    pub fn sha256(&self) -> [u8; 32] {
        self.sha256
    }
}

impl fmt::Debug for PreTurnCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Пути, идентификаторы сессии и записей в отладку не попадают.
        f.debug_struct("PreTurnCursor")
            .field("first_input", &self.first_input)
            .field("byte_len", &self.byte_len)
            .field("has_leaf", &self.leaf_id.is_some())
            .field("has_pinned_identity", &self.pinned_identity.is_some())
            .finish()
    }
}

/// Проверенное состояние файла после хода: байты снимка, полная статическая
/// идентичность прочитанного файла, проверенная цепочка и срез префикса до
/// единственного ожидаемого пользователя после курсора. Дескрипторы корня
/// и файла удерживаются в самом доказательстве, независимо от времени
/// жизни курсора перед ходом, а исходные пути привязаны дословно.
/// Непрозрачна для отладки: пути, текст и идентификаторы записей наружу
/// не выходят.
pub struct SettledFileEvidence {
    bytes: Vec<u8>,
    settled: SettledSnapshot,
    cut: PrefixCut,
    fingerprint: UserInputFingerprint,
    first_input: bool,
    cursor_leaf_id: Option<String>,
    root_path: PathBuf,
    pinned_path: PathBuf,
    root_fd: OwnedFd,
    file_fd: File,
    file_name: String,
    session_id: String,
    cwd: String,
    root_identity: StatIdentity,
    pinned_identity: StatIdentity,
    full_identity: FileIdentity,
}

impl SettledFileEvidence {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn settled(&self) -> &SettledSnapshot {
        &self.settled
    }

    pub fn prefix_cut(&self) -> &PrefixCut {
        &self.cut
    }
}

impl fmt::Debug for SettledFileEvidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SettledFileEvidence")
            .field("byte_len", &self.settled.byte_len)
            .field("entry_count", &self.settled.entry_count)
            .field("pair_count", &self.settled.pair_count)
            .finish_non_exhaustive()
    }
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
    UnprovenFreshProcess,
    FileIdentityChanged,
    EvidenceMismatch,
    Checkpoint(CheckpointError),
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
            Self::UnprovenFreshProcess => "pi capture fresh process is not proven",
            Self::FileIdentityChanged => "pi capture session file identity changed",
            Self::EvidenceMismatch => "pi capture settled file changed since the evidence",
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

/// Лексические ожидания прямого закреплённого файла: точный нативный id,
/// канонический физический cwd, корень уже раскрыт и существует, файл —
/// прямой ребёнок корня и назван той же сессией. Содержимое файла и RPC
/// здесь не смотрится: пути из них селектором не становятся.
fn validate_pinned_expectation(
    expectation: &PinnedSessionExpectation<'_>,
) -> Result<String, CaptureError> {
    if !valid_id(expectation.session_id) || !lexical_canonical_absolute(expectation.cwd) {
        return Err(CaptureError::InvalidInput);
    }
    let root = expectation.session_root;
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
    let pinned = expectation.pinned_session_path;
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
        || session_id_from_path(pinned).as_deref() != Some(expectation.session_id)
    {
        return Err(CaptureError::InvalidInput);
    }
    Ok(name.to_owned())
}

/// Лексические ожидания вызывающего захвата: попытка и команда не пустые
/// поверх общих ожиданий закреплённого файла.
fn validate_scalar_inputs(request: &CaptureRequest<'_>) -> Result<String, CaptureError> {
    if request.attempt == 0
        || request.attempt > i32::MAX as u32
        || request.command_id == Uuid::nil()
        || request.prompt_fingerprint.0 == [0u8; 32]
    {
        return Err(CaptureError::InvalidInput);
    }
    if let PreviousCursor::After { entry_id, .. } = request.previous
        && !valid_id(entry_id)
    {
        return Err(CaptureError::InvalidInput);
    }
    validate_pinned_expectation(&PinnedSessionExpectation {
        session_root: request.session_root,
        pinned_session_path: request.pinned_session_path,
        session_id: request.session_id,
        cwd: request.cwd,
    })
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

/// Прочитанный файл вместе с дескрипторами, под которыми он читался:
/// вызывающие фазы удерживают их живыми, чтобы поздняя сверка шла с тем
/// же открытым объектом, а не только с числами когда-то виденной записи.
struct PinnedRead {
    bytes: Vec<u8>,
    root_identity: StatIdentity,
    pinned_identity: StatIdentity,
    full_identity: FileIdentity,
    root_fd: OwnedFd,
    file_fd: File,
}

enum PinnedProbe {
    Present(PinnedRead),
    Absent {
        root_identity: StatIdentity,
        root_fd: OwnedFd,
    },
}

fn root_identity_of(stat: &rustix::fs::Stat) -> StatIdentity {
    (stat.st_dev, stat.st_ino, stat.st_uid)
}

fn root_fd_identity(root_fd: &OwnedFd) -> Result<StatIdentity, CaptureError> {
    let stat = rustix::fs::fstat(root_fd).map_err(|_| CaptureError::Unreadable)?;
    Ok(root_identity_of(&stat))
}

fn file_fd_identity(file: &File) -> Result<StatIdentity, CaptureError> {
    let meta = file.metadata().map_err(|_| CaptureError::Unreadable)?;
    Ok((meta.dev(), meta.ino(), meta.uid()))
}

/// Проверка финальной записи под уже открытым дескриптором корня. Только
/// повторное `ENOENT` при неизменной идентичности корня даёт отсутствие:
/// ошибка открытия корня, ссылка или иной путь сюда не доходят. Дескриптор
/// возвращается вызывающему, чтобы первая граница удерживала именно тот
/// каталог, под которым отсутствие было проверено.
fn probe_absent_entry(
    root_fd: OwnedFd,
    root_identity: StatIdentity,
    name: &str,
) -> Result<PinnedProbe, CaptureError> {
    match rustix::fs::statat(&root_fd, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
        Err(rustix::io::Errno::NOENT) => {}
        Ok(_) => return Err(CaptureError::ChangedDuringRead),
        Err(error) => return Err(stat_entry_error(error)),
    }
    if root_fd_identity(&root_fd)? != root_identity {
        return Err(CaptureError::ChangedDuringRead);
    }
    match rustix::fs::statat(&root_fd, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
        Err(rustix::io::Errno::NOENT) => Ok(PinnedProbe::Absent {
            root_identity,
            root_fd,
        }),
        Ok(_) => Err(CaptureError::ChangedDuringRead),
        Err(error) => Err(stat_entry_error(error)),
    }
}

/// Чтение только под дескриптором корня: запись каталога и открытый файл
/// сверяются до и после чтения, размер ограничен до чтения. Отсутствие
/// возвращается отдельным исходом и нигде автоматически не становится
/// первым ходом вызывающего кода.
fn probe_pinned_file(root: &Path, name: &str) -> Result<PinnedProbe, CaptureError> {
    let root_fd = nofollow::open_dir(root).map_err(stat_entry_error)?;
    let root_stat = rustix::fs::fstat(&root_fd).map_err(|_| CaptureError::Unreadable)?;
    if rustix::fs::FileType::from_raw_mode(root_stat.st_mode) != rustix::fs::FileType::Directory
        || root_stat.st_uid != rustix::process::getuid().as_raw()
    {
        return Err(CaptureError::UnsafeFile);
    }
    let root_identity = root_identity_of(&root_stat);
    let pre_entry = match rustix::fs::statat(&root_fd, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
    {
        Ok(entry) => entry,
        Err(rustix::io::Errno::NOENT) => return probe_absent_entry(root_fd, root_identity, name),
        Err(error) => return Err(stat_entry_error(error)),
    };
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
    let pinned_identity = (pre_entry.st_dev, pre_entry.st_ino, pre_entry.st_uid);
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
    Ok(PinnedProbe::Present(PinnedRead {
        bytes,
        root_identity,
        pinned_identity,
        full_identity: pre_identity,
        root_fd,
        file_fd: file,
    }))
}

/// Байты существующего закреплённого файла: отсутствующий файл — ошибка,
/// а не пустой снимок.
fn read_pinned_file(root: &Path, name: &str) -> Result<Vec<u8>, CaptureError> {
    match probe_pinned_file(root, name)? {
        PinnedProbe::Present(read) => Ok(read.bytes),
        PinnedProbe::Absent { .. } => Err(CaptureError::MissingFile),
    }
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

/// Идентичности строк с предварительным ограничением числа строк: журнал
/// в пределах байтового лимита не должен превращаться в неограниченный
/// список записей до проверки валидатором снимка.
fn bounded_file_entries(bytes: &[u8]) -> Result<Vec<FileEntry>, CaptureError> {
    if bytes.len() > MAX_CHECKPOINT_BYTES {
        return Err(CaptureError::OversizedInput);
    }
    let line_count = bytes.iter().filter(|byte| **byte == b'\n').count();
    if line_count > MAX_CHECKPOINT_ENTRIES + 1 {
        return Err(CaptureError::Checkpoint(CheckpointError::TooManyEntries));
    }
    file_entries(bytes)
}

/// Проверенная базовая цепочка покоя: валидатор снимка требует точный
/// заголовок сессии и каталога, одну цепочку, завершённые пары и хвост
/// в виде листа; неоднозначный или незавершённый хвост сюда не проходит.
fn validate_settled_baseline(
    bytes: &[u8],
    session_id: &str,
    cwd: &str,
) -> Result<SettledSnapshot, CaptureError> {
    let entries = bounded_file_entries(bytes)?;
    let leaf_id = entries
        .last()
        .map(|entry| entry.id.clone())
        .ok_or(CaptureError::Checkpoint(CheckpointError::IncompletePair))?;
    let expectation = SnapshotExpectation {
        session_id,
        cwd,
        leaf_id: &leaf_id,
    };
    validate_settled_snapshot(bytes, &expectation).map_err(CaptureError::Checkpoint)
}

/// Захватить курсор перед ходом под дескриптором доверенного корня.
///
/// Существующий файл обязан быть проверенной цепочкой покоя: курсор —
/// её хвост с полной длиной и SHA-256 и закреплённой идентичностью файла
/// и корня. Отсутствующий файл становится первой границей только при
/// положительном доказательстве свежего процесса без продолжения, форка
/// и более раннего ввода, связанном с точным нативным id, и повторном
/// `ENOENT` финальной записи под открытым корнем; отсутствующий корень,
/// ссылки, ошибки пути и потерянный файл продолжения первым ходом не
/// становятся. Дескриптор корня (и файла существующей базы) удерживается
/// в курсоре вместе с дословным исходным путём: позднее сверка идёт с
/// этим открытым объектом и путём, а не только с числами идентичности.
/// Вызывающий обязан отдельно доказать неподвижность живого процесса:
/// байты покоя сами по себе не доказывают.
pub fn capture_pre_turn_cursor(
    expectation: &PinnedSessionExpectation<'_>,
    fresh_proof: Option<&FreshProcessProof>,
) -> Result<PreTurnCursor, CaptureError> {
    let name = validate_pinned_expectation(expectation)?;
    match probe_pinned_file(expectation.session_root, &name)? {
        PinnedProbe::Absent {
            root_identity,
            root_fd,
        } => {
            let proven =
                fresh_proof.is_some_and(|proof| proof.proves_fresh_for(expectation.session_id));
            if !proven {
                return Err(CaptureError::UnprovenFreshProcess);
            }
            Ok(PreTurnCursor {
                first_input: true,
                root_path: expectation.session_root.to_path_buf(),
                pinned_path: expectation.pinned_session_path.to_path_buf(),
                root_fd,
                file_fd: None,
                file_name: name,
                session_id: expectation.session_id.to_owned(),
                cwd: expectation.cwd.to_owned(),
                root_identity,
                pinned_identity: None,
                leaf_id: None,
                byte_len: 0,
                sha256: digest_of(&[]),
            })
        }
        PinnedProbe::Present(read) => {
            let settled =
                validate_settled_baseline(&read.bytes, expectation.session_id, expectation.cwd)?;
            Ok(PreTurnCursor {
                first_input: false,
                root_path: expectation.session_root.to_path_buf(),
                pinned_path: expectation.pinned_session_path.to_path_buf(),
                root_fd: read.root_fd,
                file_fd: Some(read.file_fd),
                file_name: name,
                session_id: expectation.session_id.to_owned(),
                cwd: expectation.cwd.to_owned(),
                root_identity: read.root_identity,
                pinned_identity: Some(read.pinned_identity),
                leaf_id: Some(settled.leaf_id.clone()),
                byte_len: settled.byte_len,
                sha256: settled.sha256,
            })
        }
    }
}

/// Пользователи после индекса базовой записи в уже проверенных байтах:
/// разбирается по одной строке, значения строк не накапливаются.
fn users_after_cursor(
    bytes: &[u8],
    start_index: usize,
) -> Result<Vec<(String, Option<String>)>, CaptureError> {
    let malformed = || CaptureError::Checkpoint(CheckpointError::MalformedLine);
    let mut users = Vec::new();
    for (index, chunk) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
        if index == 0 || index - 1 < start_index {
            continue;
        }
        let line = std::str::from_utf8(line_without_eol(chunk)).map_err(|_| malformed())?;
        let value: Value = serde_json::from_str(line).map_err(|_| malformed())?;
        if value.get("type").and_then(Value::as_str) != Some("message")
            || value
                .get("message")
                .and_then(|message| message.get("role"))
                .and_then(Value::as_str)
                != Some("user")
        {
            continue;
        }
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| valid_id(id))
            .ok_or_else(malformed)?
            .to_owned();
        let parent_id = match value.get("parentId") {
            Some(Value::Null) => None,
            Some(Value::String(text)) if valid_id(text) => Some(text.clone()),
            _ => return Err(malformed()),
        };
        users.push((id, parent_id));
    }
    Ok(users)
}

fn expectation_matches(
    expectation: &PinnedSessionExpectation<'_>,
    root_path: &Path,
    pinned_path: &Path,
    name: &str,
    session_id: &str,
    cwd: &str,
) -> Result<(), CaptureError> {
    let checked_name = validate_pinned_expectation(expectation)?;
    // Исходный канонический путь корня и файла привязан дословно:
    // переименованный корень по новому пути старое доказательство
    // не удовлетворяет, даже если его inode тот же самый.
    if checked_name != name
        || expectation.session_root != root_path
        || expectation.pinned_session_path != pinned_path
        || expectation.session_id != session_id
        || expectation.cwd != cwd
    {
        return Err(CaptureError::InvalidInput);
    }
    Ok(())
}

/// Проверить файл после хода против курсора перед ходом и вернуть
/// непрозрачное доказательство стабильного состояния.
///
/// Для продолжающегося хода идентичность файла (устройство, inode,
/// владелец) обязана остаться прежней при допустимом обычном росте от
/// дописывания, а старый префикс — совпасть по длине, границе строки,
/// длине и SHA-256; свежее открытие сверяется также с дескрипторами,
/// удержанными курсором, и с его дословным исходным путём. Для первого
/// хода появление файла — ожидаемый переход от проверенного отсутствия,
/// а доказательство удерживает собственные дескрипторы этого чтения.
/// Новая цепочка ограничена теми же 4 МиБ / 4096 записей, проверяется
/// валидатором снимка по точному
/// нативному id и фактическому каталогу запуска, и после курсора обязан
/// быть ровно один пользователь с ожидаемым отпечатком. Файл при этом
/// покой живого процесса, его лист в памяти и простаивание не доказывает:
/// вызывающий подтверждает их своим ходом между этой проверкой и
/// [`confirm_settled_file`].
pub fn verify_settled_after_turn(
    cursor: &PreTurnCursor,
    expectation: &PinnedSessionExpectation<'_>,
    prompt_fingerprint: UserInputFingerprint,
) -> Result<SettledFileEvidence, CaptureError> {
    if prompt_fingerprint.0 == [0u8; 32] {
        return Err(CaptureError::InvalidInput);
    }
    let name = validate_pinned_expectation(expectation)?;
    if name != cursor.file_name
        || expectation.session_root != cursor.root_path.as_path()
        || expectation.pinned_session_path != cursor.pinned_path.as_path()
        || expectation.session_id != cursor.session_id
        || expectation.cwd != cursor.cwd
    {
        return Err(CaptureError::InvalidInput);
    }
    let read = match probe_pinned_file(expectation.session_root, &name)? {
        PinnedProbe::Present(read) => read,
        PinnedProbe::Absent { .. } => return Err(CaptureError::MissingFile),
    };
    // Свежее открытие обязано совпасть и с сохранёнными числами, и с
    // удержанными дескрипторами: пока они открыты, inode исходных объектов
    // не может достаться пересозданному файлу или другому каталогу.
    if read.root_identity != cursor.root_identity
        || root_fd_identity(&cursor.root_fd)? != read.root_identity
    {
        return Err(CaptureError::FileIdentityChanged);
    }
    if !cursor.first_input {
        let retained_file = cursor
            .file_fd
            .as_ref()
            .ok_or(CaptureError::FileIdentityChanged)?;
        if file_fd_identity(retained_file)? != read.pinned_identity {
            return Err(CaptureError::FileIdentityChanged);
        }
    }
    if let Some(pinned_identity) = cursor.pinned_identity
        && read.pinned_identity != pinned_identity
    {
        return Err(CaptureError::FileIdentityChanged);
    }
    let settled = validate_settled_baseline(&read.bytes, &cursor.session_id, &cursor.cwd)?;
    let entries = bounded_file_entries(&read.bytes)?;
    let start_index = match &cursor.leaf_id {
        None => 0,
        Some(leaf_id) => {
            if cursor.byte_len == 0
                || cursor.byte_len > read.bytes.len()
                || digest_of(&read.bytes[..cursor.byte_len]) != cursor.sha256
            {
                return Err(CaptureError::PreviousPrefixMismatch);
            }
            let cursor_index = entries
                .iter()
                .position(|entry| &entry.id == leaf_id)
                .ok_or(CaptureError::PreviousPrefixMismatch)?;
            if entries[cursor_index].end != cursor.byte_len {
                return Err(CaptureError::PreviousPrefixMismatch);
            }
            cursor_index + 1
        }
    };
    let users = users_after_cursor(&read.bytes, start_index)?;
    let (anchor_id, anchor_parent) = match users.as_slice() {
        [] => {
            return Err(CaptureError::Checkpoint(CheckpointError::AnchorNotFound));
        }
        [user] => user.clone(),
        _ => {
            return Err(CaptureError::Checkpoint(
                CheckpointError::DoubleCandidateAfterCursor,
            ));
        }
    };
    let snapshot_expectation = SnapshotExpectation {
        session_id: &cursor.session_id,
        cwd: &cursor.cwd,
        leaf_id: &settled.leaf_id,
    };
    let append_cursor = match &cursor.leaf_id {
        None => AppendCursor::FirstInput,
        Some(leaf_id) => AppendCursor::After(leaf_id),
    };
    let anchor = UserAnchor {
        entry_id: &anchor_id,
        parent_id: anchor_parent.as_deref(),
        fingerprint: prompt_fingerprint,
    };
    let cut = resolve_anchor_at_settle(&read.bytes, &snapshot_expectation, append_cursor, &anchor)
        .map_err(CaptureError::Checkpoint)?;
    Ok(SettledFileEvidence {
        bytes: read.bytes,
        settled,
        cut,
        fingerprint: prompt_fingerprint,
        first_input: cursor.first_input,
        cursor_leaf_id: cursor.leaf_id.clone(),
        root_path: cursor.root_path.clone(),
        pinned_path: cursor.pinned_path.clone(),
        root_fd: read.root_fd,
        file_fd: read.file_fd,
        file_name: name,
        session_id: cursor.session_id.clone(),
        cwd: cursor.cwd.clone(),
        root_identity: read.root_identity,
        pinned_identity: read.pinned_identity,
        full_identity: read.full_identity,
    })
}

/// Повторно прочитать файл и подтвердить, что он остался тем же самым, что
/// в доказательстве после хода: путь — дословно исходный, корень и файл —
/// по идентичности и по дескрипторам, удержанным доказательством, байты —
/// целиком, метаданные — полным статическим совпадением, снимок и срез —
/// повторной проверкой валидаторов. Замена с тем же содержимым, изменённый
/// префикс и дописывание между чтениями подтверждение не проходят.
pub fn confirm_settled_file(
    evidence: &SettledFileEvidence,
    expectation: &PinnedSessionExpectation<'_>,
) -> Result<(), CaptureError> {
    expectation_matches(
        expectation,
        &evidence.root_path,
        &evidence.pinned_path,
        &evidence.file_name,
        &evidence.session_id,
        &evidence.cwd,
    )?;
    let read = match probe_pinned_file(expectation.session_root, &evidence.file_name)? {
        PinnedProbe::Present(read) => read,
        PinnedProbe::Absent { .. } => return Err(CaptureError::EvidenceMismatch),
    };
    // Независимо от курсора: свежее чтение сверяется с дескрипторами,
    // удержанными самим доказательством, и с сохранёнными числами.
    if read.root_identity != evidence.root_identity
        || root_fd_identity(&evidence.root_fd)? != read.root_identity
        || read.pinned_identity != evidence.pinned_identity
        || file_fd_identity(&evidence.file_fd)? != read.pinned_identity
    {
        return Err(CaptureError::FileIdentityChanged);
    }
    if read.full_identity != evidence.full_identity || read.bytes != evidence.bytes {
        return Err(CaptureError::EvidenceMismatch);
    }
    verify_snapshot_again(&read.bytes, &evidence.settled).map_err(CaptureError::Checkpoint)?;
    let snapshot_expectation = SnapshotExpectation {
        session_id: &evidence.session_id,
        cwd: &evidence.cwd,
        leaf_id: &evidence.settled.leaf_id,
    };
    let append_cursor = match &evidence.cursor_leaf_id {
        None => AppendCursor::FirstInput,
        Some(leaf_id) => AppendCursor::After(leaf_id),
    };
    let anchor = UserAnchor {
        entry_id: &evidence.cut.anchor_entry_id,
        parent_id: evidence.cut.anchor_parent_id.as_deref(),
        fingerprint: evidence.fingerprint,
    };
    if evidence.first_input && evidence.cursor_leaf_id.is_some() {
        return Err(CaptureError::EvidenceMismatch);
    }
    verify_prefix_again(
        &read.bytes,
        &snapshot_expectation,
        append_cursor,
        &anchor,
        &evidence.cut,
    )
    .map_err(CaptureError::Checkpoint)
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

    impl Fixture {
        fn expectation(&self) -> PinnedSessionExpectation<'_> {
            PinnedSessionExpectation {
                session_root: &self.root,
                pinned_session_path: &self.pinned,
                session_id: SID,
                cwd: CWD,
            }
        }

        fn fresh_facts() -> FreshSpawnFacts {
            FreshSpawnFacts {
                fresh_process: true,
                resumed: false,
                forked: false,
                earlier_input_sent: false,
            }
        }

        fn fresh_proof(&self) -> FreshProcessProof {
            FreshProcessProof::new(SID, Self::fresh_facts())
        }

        /// Заменить закреплённый файл новым inode с теми же байтами: второй
        /// файл существует одновременно с первым, поэтому inode заведомо
        /// другой, а rename ставит его на место без промежуточного отсутствия.
        fn replace_same_content(&self, bytes: &[u8]) {
            let swap = self.root.join("replacement-swap.jsonl");
            fs::write(&swap, bytes).unwrap();
            fs::rename(&swap, &self.pinned).unwrap();
        }

        /// Базовый курсор после a1 и доказательство хода beta на нём же.
        fn beta_evidence(&self) -> (PreTurnCursor, SettledFileEvidence) {
            fs::write(&self.pinned, bytes_of(&self.lines[..6])).unwrap();
            let expectation = self.expectation();
            let cursor = capture_pre_turn_cursor(&expectation, None).unwrap();
            fs::write(&self.pinned, &self.bytes).unwrap();
            let evidence = verify_settled_after_turn(
                &cursor,
                &expectation,
                user_input_fingerprint("beta-secret-text"),
            )
            .unwrap();
            (cursor, evidence)
        }
    }

    #[test]
    fn fresh_absent_file_becomes_first_input_only_with_positive_proof() {
        let fx = Fixture::new(alpha_beta_lines());
        fs::remove_file(&fx.pinned).unwrap();
        let expectation = fx.expectation();
        let proof = fx.fresh_proof();
        let cursor = capture_pre_turn_cursor(&expectation, Some(&proof)).unwrap();
        assert!(cursor.is_first_input());
        assert_eq!(cursor.leaf_id(), None);
        assert_eq!(cursor.byte_len(), 0);
        assert_eq!(cursor.previous_cursor(), PreviousCursor::FirstInput);

        // Pi создаёт файл только на первом ходу; отсутствие до него —
        // проверенное отсутствие, а не доказательство само по себе.
        let first = fx.bytes_of_first();
        fs::write(&fx.pinned, &first).unwrap();
        let evidence = verify_settled_after_turn(
            &cursor,
            &expectation,
            user_input_fingerprint("alpha-secret-text"),
        )
        .unwrap();
        assert_eq!(evidence.bytes(), first.as_slice());
        assert_eq!(evidence.settled().leaf_id, "a1");
        assert_eq!(evidence.settled().pair_count, 1);
        assert_eq!(evidence.prefix_cut().anchor_entry_id, "u1");
        assert_eq!(evidence.prefix_cut().prefix_pair_count, 0);
        assert_eq!(confirm_settled_file(&evidence, &expectation), Ok(()));

        // Повторная проверка без изменений даёт то же доказательство.
        let again = verify_settled_after_turn(
            &cursor,
            &expectation,
            user_input_fingerprint("alpha-secret-text"),
        )
        .unwrap();
        assert_eq!(again.settled(), evidence.settled());
        assert_eq!(again.bytes(), evidence.bytes());
    }

    #[test]
    fn fresh_absent_file_without_positive_proof_never_becomes_first_input() {
        let fx = Fixture::new(alpha_beta_lines());
        fs::remove_file(&fx.pinned).unwrap();
        let expectation = fx.expectation();

        assert_eq!(
            capture_pre_turn_cursor(&expectation, None).err(),
            Some(CaptureError::UnprovenFreshProcess)
        );
        let positive = Fixture::fresh_facts();
        let bad_facts = [
            FreshSpawnFacts {
                fresh_process: false,
                ..positive
            },
            FreshSpawnFacts {
                resumed: true,
                ..positive
            },
            FreshSpawnFacts {
                forked: true,
                ..positive
            },
            FreshSpawnFacts {
                earlier_input_sent: true,
                ..positive
            },
        ];
        for facts in bad_facts {
            let proof = FreshProcessProof::new(SID, facts);
            assert_eq!(
                capture_pre_turn_cursor(&expectation, Some(&proof)).err(),
                Some(CaptureError::UnprovenFreshProcess)
            );
        }
        // Доказательство чужой сессии первый ход этой сессии не открывает.
        let foreign = FreshProcessProof::new(
            "00000000-0000-0000-0000-000000000002",
            Fixture::fresh_facts(),
        );
        assert_eq!(
            capture_pre_turn_cursor(&expectation, Some(&foreign)).err(),
            Some(CaptureError::UnprovenFreshProcess)
        );

        // Ссылка на месте финала: путь не разыменовывается.
        let target = fx.root.join("real-target.jsonl");
        fs::write(&target, &fx.bytes).unwrap();
        std::os::unix::fs::symlink(&target, &fx.pinned).unwrap();
        let proof = fx.fresh_proof();
        assert_eq!(
            capture_pre_turn_cursor(&expectation, Some(&proof)).err(),
            Some(CaptureError::UnsafeFile)
        );
        fs::remove_file(&fx.pinned).unwrap();

        // Каталог вместо файла первого хода не создаёт.
        fs::create_dir(&fx.pinned).unwrap();
        assert_eq!(
            capture_pre_turn_cursor(&expectation, Some(&proof)).err(),
            Some(CaptureError::UnsafeFile)
        );
        fs::remove_dir(&fx.pinned).unwrap();

        // Отсутствующий корень — ошибка пути, а не ENOENT финальной записи.
        let missing_root = fx.root.join("missing-root");
        let missing_pinned = missing_root.join(NAME);
        let missing_expectation = PinnedSessionExpectation {
            session_root: &missing_root,
            pinned_session_path: &missing_pinned,
            session_id: SID,
            cwd: CWD,
        };
        assert_eq!(
            capture_pre_turn_cursor(&missing_expectation, Some(&proof)).err(),
            Some(CaptureError::InvalidInput)
        );
    }

    #[test]
    fn continuing_turn_cursor_pins_settled_baseline_then_verifies_append() {
        let fx = Fixture::new(alpha_beta_lines());
        let baseline = bytes_of(&fx.lines[..6]);
        fs::write(&fx.pinned, &baseline).unwrap();
        let expectation = fx.expectation();
        let cursor = capture_pre_turn_cursor(&expectation, None).unwrap();
        assert!(!cursor.is_first_input());
        assert_eq!(cursor.leaf_id(), Some("a1"));
        assert_eq!(cursor.byte_len(), baseline.len());
        assert_eq!(cursor.sha256(), digest_of(&baseline));
        assert_eq!(
            cursor.previous_cursor(),
            PreviousCursor::After {
                entry_id: "a1",
                byte_len: baseline.len(),
                sha256: digest_of(&baseline),
            }
        );

        // Обычный ход дописывает пару в тот же файл: размер вправе вырасти.
        fs::write(&fx.pinned, &fx.bytes).unwrap();
        let evidence = verify_settled_after_turn(
            &cursor,
            &expectation,
            user_input_fingerprint("beta-secret-text"),
        )
        .unwrap();
        assert_eq!(evidence.settled().leaf_id, "a2");
        assert_eq!(evidence.settled().entry_count, 7);
        assert_eq!(evidence.settled().pair_count, 2);
        assert_eq!(evidence.prefix_cut().anchor_entry_id, "u2");
        assert_eq!(evidence.prefix_cut().prefix_pair_count, 1);
        assert_eq!(confirm_settled_file(&evidence, &expectation), Ok(()));
    }

    #[test]
    fn settled_baseline_rejects_incomplete_wrong_session_and_wrong_cwd() {
        let fx = Fixture::new(alpha_beta_lines());
        let expectation = fx.expectation();

        // Незавершённая пара (пользователь без ассистента) курсором не становится.
        fs::write(&fx.pinned, bytes_of(&fx.lines[..7])).unwrap();
        assert_eq!(
            capture_pre_turn_cursor(&expectation, None).err(),
            Some(CaptureError::Checkpoint(CheckpointError::IncompletePair))
        );

        // Заголовок называет другую сессию при имени файла этой сессии.
        let mut wrong_session = fx.lines.clone();
        wrong_session[0] = header("00000000-0000-0000-0000-000000000002", CWD);
        fs::write(&fx.pinned, bytes_of(&wrong_session)).unwrap();
        assert_eq!(
            capture_pre_turn_cursor(&expectation, None).err(),
            Some(CaptureError::Checkpoint(CheckpointError::SessionMismatch))
        );

        // Фактический каталог запуска не равен каталогу заголовка.
        fs::write(&fx.pinned, &fx.bytes).unwrap();
        let wrong_cwd = PinnedSessionExpectation {
            cwd: "/srv/pi-test/other",
            ..expectation
        };
        assert_eq!(
            capture_pre_turn_cursor(&wrong_cwd, None).err(),
            Some(CaptureError::Checkpoint(CheckpointError::CwdMismatch))
        );

        // Имя файла называет другую сессию, а нативный id ожидания — чужой.
        let wrong_name = fx
            .root
            .join("2026-12-02T05-47-05-674Z_00000000-0000-0000-0000-000000000002.jsonl");
        fs::write(&wrong_name, &fx.bytes).unwrap();
        let wrong_file = PinnedSessionExpectation {
            pinned_session_path: &wrong_name,
            ..expectation
        };
        assert_eq!(
            capture_pre_turn_cursor(&wrong_file, None).err(),
            Some(CaptureError::InvalidInput)
        );
        let wrong_id = PinnedSessionExpectation {
            session_id: "00000000-0000-0000-0000-000000000002",
            ..expectation
        };
        assert_eq!(
            capture_pre_turn_cursor(&wrong_id, None).err(),
            Some(CaptureError::InvalidInput)
        );
    }

    #[test]
    fn post_turn_rejects_changed_prefix_wrong_fingerprint_and_extra_user() {
        let fx = Fixture::new(alpha_beta_lines());
        fs::write(&fx.pinned, bytes_of(&fx.lines[..6])).unwrap();
        let expectation = fx.expectation();
        let cursor = capture_pre_turn_cursor(&expectation, None).unwrap();

        // Чужой ожидаемый текст при годной цепочке.
        fs::write(&fx.pinned, &fx.bytes).unwrap();
        assert_eq!(
            verify_settled_after_turn(
                &cursor,
                &expectation,
                user_input_fingerprint("alpha-secret-text"),
            )
            .err(),
            Some(CaptureError::Checkpoint(
                CheckpointError::AnchorFingerprintMismatch
            ))
        );

        // Префикс той же длины подменён до курсора при валидной паре после.
        let mut tampered = fx.lines.clone();
        tampered[1] = tampered[1].replace("fake-model", "fake-modeX");
        fs::write(&fx.pinned, bytes_of(&tampered)).unwrap();
        assert_eq!(
            verify_settled_after_turn(
                &cursor,
                &expectation,
                user_input_fingerprint("beta-secret-text"),
            )
            .err(),
            Some(CaptureError::PreviousPrefixMismatch)
        );

        // Файл потерян после хода: доказательства нет.
        fs::write(&fx.pinned, bytes_of(&fx.lines[..6])).unwrap();
        let fresh_cursor = capture_pre_turn_cursor(&expectation, None).unwrap();
        fs::remove_file(&fx.pinned).unwrap();
        assert_eq!(
            verify_settled_after_turn(
                &fresh_cursor,
                &expectation,
                user_input_fingerprint("beta-secret-text"),
            )
            .err(),
            Some(CaptureError::MissingFile)
        );

        // Два пользователя после курсора при том же тексте: неоднозначно.
        let fx2 = Fixture::new(aba_lines());
        fs::write(&fx2.pinned, bytes_of(&fx2.lines[..6])).unwrap();
        let expectation2 = fx2.expectation();
        let cursor2 = capture_pre_turn_cursor(&expectation2, None).unwrap();
        fs::write(&fx2.pinned, &fx2.bytes).unwrap();
        assert_eq!(
            verify_settled_after_turn(
                &cursor2,
                &expectation2,
                user_input_fingerprint("same-text"),
            )
            .err(),
            Some(CaptureError::Checkpoint(
                CheckpointError::DoubleCandidateAfterCursor
            ))
        );
    }

    #[test]
    fn same_content_replacement_after_cursor_is_refused_by_identity() {
        let fx = Fixture::new(alpha_beta_lines());
        fs::write(&fx.pinned, bytes_of(&fx.lines[..6])).unwrap();
        let expectation = fx.expectation();
        let cursor = capture_pre_turn_cursor(&expectation, None).unwrap();

        // Байты хода верны, но файл — новый inode: закрепление нарушено.
        fx.replace_same_content(&fx.bytes);
        assert_eq!(
            verify_settled_after_turn(
                &cursor,
                &expectation,
                user_input_fingerprint("beta-secret-text"),
            )
            .err(),
            Some(CaptureError::FileIdentityChanged)
        );
    }

    #[test]
    fn confirm_refuses_same_content_replacement_prefix_change_append_and_loss() {
        use std::io::Write as _;

        // Контроль: неизменённый файл подтверждается.
        let fx = Fixture::new(alpha_beta_lines());
        let (_, evidence) = fx.beta_evidence();
        assert_eq!(confirm_settled_file(&evidence, &fx.expectation()), Ok(()));

        // Замена новым inode с теми же байтами между чтениями.
        let fx = Fixture::new(alpha_beta_lines());
        let (_, evidence) = fx.beta_evidence();
        fx.replace_same_content(&fx.bytes);
        assert_eq!(
            confirm_settled_file(&evidence, &fx.expectation()),
            Err(CaptureError::FileIdentityChanged)
        );

        // Подменённый префикс при том же inode (перезапись на месте).
        let fx = Fixture::new(alpha_beta_lines());
        let (_, evidence) = fx.beta_evidence();
        let mut tampered = fx.lines.clone();
        tampered[1] = tampered[1].replace("fake-model", "fake-modeX");
        fs::write(&fx.pinned, bytes_of(&tampered)).unwrap();
        assert_eq!(
            confirm_settled_file(&evidence, &fx.expectation()),
            Err(CaptureError::EvidenceMismatch)
        );

        // Дописывание между чтениями меняет размер и метаданные.
        let fx = Fixture::new(alpha_beta_lines());
        let (_, evidence) = fx.beta_evidence();
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&fx.pinned)
            .unwrap();
        writeln!(file, "{}", model_change("x9", Some("a2"))).unwrap();
        drop(file);
        assert_eq!(
            confirm_settled_file(&evidence, &fx.expectation()),
            Err(CaptureError::EvidenceMismatch)
        );

        // Файл исчез между чтениями.
        let fx = Fixture::new(alpha_beta_lines());
        let (_, evidence) = fx.beta_evidence();
        fs::remove_file(&fx.pinned).unwrap();
        assert_eq!(
            confirm_settled_file(&evidence, &fx.expectation()),
            Err(CaptureError::EvidenceMismatch)
        );
    }

    #[test]
    fn post_turn_and_confirm_require_the_same_root_session_and_cwd() {
        let fx = Fixture::new(alpha_beta_lines());
        let (cursor, evidence) = fx.beta_evidence();
        let expectation = fx.expectation();

        let wrong_id = PinnedSessionExpectation {
            session_id: "00000000-0000-0000-0000-000000000002",
            ..expectation
        };
        assert_eq!(
            verify_settled_after_turn(
                &cursor,
                &wrong_id,
                user_input_fingerprint("beta-secret-text"),
            )
            .err(),
            Some(CaptureError::InvalidInput)
        );
        assert_eq!(
            confirm_settled_file(&evidence, &wrong_id),
            Err(CaptureError::InvalidInput)
        );

        let wrong_cwd = PinnedSessionExpectation {
            cwd: "/srv/pi-test/other",
            ..expectation
        };
        assert_eq!(
            verify_settled_after_turn(
                &cursor,
                &wrong_cwd,
                user_input_fingerprint("beta-secret-text"),
            )
            .err(),
            Some(CaptureError::InvalidInput)
        );
        assert_eq!(
            confirm_settled_file(&evidence, &wrong_cwd),
            Err(CaptureError::InvalidInput)
        );

        // Другой корень с дословной копией файла: путь не исходный, поэтому
        // ожидание отклоняется до всякого чтения по нему.
        let other_dir = TempDir::new().unwrap();
        let other_root = fs::canonicalize(other_dir.path()).unwrap();
        let other_pinned = other_root.join(NAME);
        fs::write(&other_pinned, &fx.bytes).unwrap();
        let other_root_expectation = PinnedSessionExpectation {
            session_root: &other_root,
            pinned_session_path: &other_pinned,
            ..expectation
        };
        assert_eq!(
            verify_settled_after_turn(
                &cursor,
                &other_root_expectation,
                user_input_fingerprint("beta-secret-text"),
            )
            .err(),
            Some(CaptureError::InvalidInput)
        );
        assert_eq!(
            confirm_settled_file(&evidence, &other_root_expectation),
            Err(CaptureError::InvalidInput)
        );
    }

    #[test]
    fn pre_turn_and_post_turn_respect_the_4mib_and_4096_limits() {
        let fx = Fixture::new(alpha_beta_lines());
        let expectation = fx.expectation();
        let mut huge = vec![b'x'; MAX_CHECKPOINT_BYTES + 1];
        huge[0] = b'{';
        fs::write(&fx.pinned, &huge).unwrap();
        assert_eq!(
            capture_pre_turn_cursor(&expectation, None).err(),
            Some(CaptureError::OversizedInput)
        );

        // 4097 доброкачественных записей одной цепочкой — сверх предела.
        let mut many_lines = vec![header(SID, CWD)];
        for index in 0..=MAX_CHECKPOINT_ENTRIES {
            let id = format!("e{index}");
            let parent = (index > 0).then(|| format!("e{}", index - 1));
            many_lines.push(model_change(&id, parent.as_deref()));
        }
        fs::write(&fx.pinned, bytes_of(&many_lines)).unwrap();
        assert_eq!(
            capture_pre_turn_cursor(&expectation, None).err(),
            Some(CaptureError::Checkpoint(CheckpointError::TooManyEntries))
        );

        // После годного курсора выросший сверх предела файл не проходит.
        fs::write(&fx.pinned, bytes_of(&fx.lines[..6])).unwrap();
        let cursor = capture_pre_turn_cursor(&expectation, None).unwrap();
        fs::write(&fx.pinned, &huge).unwrap();
        assert_eq!(
            verify_settled_after_turn(
                &cursor,
                &expectation,
                user_input_fingerprint("beta-secret-text"),
            )
            .err(),
            Some(CaptureError::OversizedInput)
        );
    }

    #[test]
    fn new_cursor_evidence_and_proof_debug_never_show_paths_or_text() {
        let fx = Fixture::new(alpha_beta_lines());
        let (cursor, evidence) = fx.beta_evidence();
        let canary_proof = FreshProcessProof::new("/srv/canary/secret-session-id", {
            FreshSpawnFacts {
                fresh_process: true,
                resumed: false,
                forked: false,
                earlier_input_sent: false,
            }
        });
        let root_text = fx.root.to_string_lossy().into_owned();
        for shown in [
            format!("{:?}", cursor),
            format!("{:?}", evidence),
            format!("{:?}", canary_proof),
        ] {
            assert!(!shown.contains("canary"), "{shown}");
            assert!(!shown.contains(CWD), "{shown}");
            assert!(!shown.contains(&root_text), "{shown}");
            assert!(!shown.contains(SID), "{shown}");
            assert!(!shown.contains("alpha-secret-text"), "{shown}");
            assert!(!shown.contains("beta-secret-text"), "{shown}");
        }
        let error = CaptureError::UnprovenFreshProcess;
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains("canary"), "{shown}");
    }

    #[test]
    fn retained_cursor_pin_still_reads_unlinked_original_and_refuses_recreate() {
        use std::os::unix::fs::FileExt as _;

        let fx = Fixture::new(alpha_beta_lines());
        let baseline = bytes_of(&fx.lines[..6]);
        fs::write(&fx.pinned, &baseline).unwrap();
        let expectation = fx.expectation();
        let cursor = capture_pre_turn_cursor(&expectation, None).unwrap();
        assert_eq!(root_fd_identity(&cursor.root_fd), Ok(cursor.root_identity));

        // После отцепления имени удержанный дескриптор всё ещё читает
        // исходную базу: номер inode при этом никому не переиспользуется.
        fs::remove_file(&fx.pinned).unwrap();
        let retained = cursor.file_fd.as_ref().unwrap();
        let mut prefix = vec![0u8; baseline.len()];
        retained.read_exact_at(&mut prefix, 0).unwrap();
        assert_eq!(prefix, baseline);

        // Новый файл по тому же пути с содержимым завершённого хода —
        // другой открытый объект, а не продолжение закреплённого.
        fs::write(&fx.pinned, &fx.bytes).unwrap();
        assert_eq!(
            verify_settled_after_turn(
                &cursor,
                &expectation,
                user_input_fingerprint("beta-secret-text"),
            )
            .err(),
            Some(CaptureError::FileIdentityChanged)
        );
    }

    #[test]
    fn evidence_retains_its_own_pin_after_cursor_is_dropped() {
        use std::os::unix::fs::FileExt as _;

        let fx = Fixture::new(alpha_beta_lines());
        let (cursor, evidence) = fx.beta_evidence();
        drop(cursor);
        let expectation = fx.expectation();
        assert_eq!(confirm_settled_file(&evidence, &expectation), Ok(()));

        // Доказательство удерживает собственный дескриптор файла:
        // после отцепления имени он всё ещё читает подтверждённые байты.
        fs::remove_file(&fx.pinned).unwrap();
        let mut retained = vec![0u8; evidence.bytes().len()];
        evidence.file_fd.read_exact_at(&mut retained, 0).unwrap();
        assert_eq!(retained.as_slice(), evidence.bytes());

        // Пересозданный по тому же пути файл с теми же байтами
        // подтверждению по удержанному дескриптору не удовлетворяет.
        fs::write(&fx.pinned, &fx.bytes).unwrap();
        assert_eq!(
            confirm_settled_file(&evidence, &expectation),
            Err(CaptureError::FileIdentityChanged)
        );
    }

    #[test]
    fn renamed_root_with_new_expectation_cannot_satisfy_old_cursor_or_evidence() {
        let fx = Fixture::new(alpha_beta_lines());
        let subroot = fx.root.join("sessions");
        fs::create_dir(&subroot).unwrap();
        let pinned = subroot.join(NAME);
        fs::write(&pinned, bytes_of(&fx.lines[..6])).unwrap();
        let expectation = PinnedSessionExpectation {
            session_root: &subroot,
            pinned_session_path: &pinned,
            session_id: SID,
            cwd: CWD,
        };
        let cursor = capture_pre_turn_cursor(&expectation, None).unwrap();
        fs::write(&pinned, &fx.bytes).unwrap();
        let evidence = verify_settled_after_turn(
            &cursor,
            &expectation,
            user_input_fingerprint("beta-secret-text"),
        )
        .unwrap();

        // Тот же каталог под новым именем: inode прежний, путь — нет.
        let renamed = fx.root.join("sessions-renamed");
        let renamed_pinned = renamed.join(NAME);
        fs::rename(&subroot, &renamed).unwrap();
        assert_eq!(root_fd_identity(&cursor.root_fd), Ok(cursor.root_identity));
        let renamed_expectation = PinnedSessionExpectation {
            session_root: &renamed,
            pinned_session_path: &renamed_pinned,
            session_id: SID,
            cwd: CWD,
        };
        assert_eq!(
            verify_settled_after_turn(
                &cursor,
                &renamed_expectation,
                user_input_fingerprint("beta-secret-text"),
            )
            .err(),
            Some(CaptureError::InvalidInput)
        );
        assert_eq!(
            confirm_settled_file(&evidence, &renamed_expectation),
            Err(CaptureError::InvalidInput)
        );

        // Исходный путь восстановлен — то же доказательство снова годно.
        fs::rename(&renamed, &subroot).unwrap();
        assert_eq!(confirm_settled_file(&evidence, &expectation), Ok(()));
    }

    #[test]
    fn first_input_cursor_retains_root_descriptor_and_exact_root_path() {
        let fx = Fixture::new(alpha_beta_lines());
        let subroot = fx.root.join("sessions");
        fs::create_dir(&subroot).unwrap();
        let pinned = subroot.join(NAME);
        let expectation = PinnedSessionExpectation {
            session_root: &subroot,
            pinned_session_path: &pinned,
            session_id: SID,
            cwd: CWD,
        };
        let proof = fx.fresh_proof();
        let cursor = capture_pre_turn_cursor(&expectation, Some(&proof)).unwrap();
        assert!(cursor.is_first_input());
        assert!(cursor.file_fd.is_none());
        assert_eq!(root_fd_identity(&cursor.root_fd), Ok(cursor.root_identity));

        // Первый ход создаёт файл в удержанном корне; доказательство
        // появляется уже со своими дескрипторами файла и корня.
        let first = fx.bytes_of_first();
        fs::write(&pinned, &first).unwrap();
        let evidence = verify_settled_after_turn(
            &cursor,
            &expectation,
            user_input_fingerprint("alpha-secret-text"),
        )
        .unwrap();

        let renamed = fx.root.join("sessions-renamed");
        let renamed_pinned = renamed.join(NAME);
        fs::rename(&subroot, &renamed).unwrap();
        let renamed_expectation = PinnedSessionExpectation {
            session_root: &renamed,
            pinned_session_path: &renamed_pinned,
            session_id: SID,
            cwd: CWD,
        };
        assert_eq!(
            verify_settled_after_turn(
                &cursor,
                &renamed_expectation,
                user_input_fingerprint("alpha-secret-text"),
            )
            .err(),
            Some(CaptureError::InvalidInput)
        );
        assert_eq!(
            confirm_settled_file(&evidence, &renamed_expectation),
            Err(CaptureError::InvalidInput)
        );

        fs::rename(&renamed, &subroot).unwrap();
        assert_eq!(confirm_settled_file(&evidence, &expectation), Ok(()));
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
