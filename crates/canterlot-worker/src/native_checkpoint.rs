//! Долговечный неизменяемый манифест нативного чекпоинта.
//!
//! Модуль хранит только метаданные уже переданного обычного ввода: строгую
//! типизированную привязку машины, разговора, харнесса, нативного хранилища
//! и сессии, исполнений, команды и границы префикса. Тела снимков, сырой
//! текст сообщений и пути на диске здесь не хранятся: пути и содержимое
//! представлены только SHA-256 отпечатками, а вызов принимает доверенную
//! типизированную привязку, а не файлы или произвольные строки.
//!
//! Токен манифеста — `c2:<64 lowercase hex>`; отпечаток считается по
//! каноническим версионированным domain-separated данным. Каждый манифест —
//! отдельный файл в доверенном существующем приватном каталоге вызывающего
//! (абсолютный путь, 0700, владелец — текущий uid, без переходов по
//! ссылкам). Публикация идёт через временный файл, fsync файла и каталога и
//! rename без замены, поэтому успешный возврат означает durable-запись, а
//! существующий файл никогда не перезаписывается: повторная публикация той
//! же привязки идемпотентна, чужая или порча — отказ, а не замена.
//!
//! Манифест — не разрешение и не грант: он только доказывает, какая именно
//! привязка была зафиксирована. Переоткрытие сверяется с ожидаемой
//! доверенной привязкой; чужие ожидания и порча на диске отклоняются.

use std::{
    fmt,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use canterlot_proto::limits::MAX_INPUT_TEXT_BYTES;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::machine::nofollow;

const VERSION: &str = "native-checkpoint-c2-v1";
const DOMAIN: &[u8] = b"canterlot-native-checkpoint-c2-v1\0";
const TRANSMITTED_KIND: &str = "plain-text-v1";
const MAX_RECORD_BYTES: u64 = 2048;
const MAX_DISPATCH_ATTEMPT: u64 = i32::MAX as u64;
const MAX_GENERATION: u64 = i64::MAX as u64;
/// Реальный предел числа нативных записей в префиксе у обоих харнессов:
/// больше — отказ, не усечение.
const MAX_COUNT: u64 = 4096;
const MAX_TRANSMITTED_BYTES: u64 = MAX_INPUT_TEXT_BYTES as u64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    InvalidInput(&'static str),
    UntrustedDirectory,
    Missing,
    Conflict,
    Inconsistent(&'static str),
    Io,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "native checkpoint manifest: {self:?}")
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// Харнесс с единственной разрешённой версией: другие пары не конструируются.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeCheckpointHarness {
    Pi,
    OpenCode,
}

impl NativeCheckpointHarness {
    pub fn code(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::OpenCode => "opencode",
        }
    }

    pub fn version(self) -> &'static str {
        match self {
            Self::Pi => "1.10.0",
            Self::OpenCode => "2.4.6",
        }
    }

    fn from_pair(code: &str, version: &str) -> Option<Self> {
        match (code, version) {
            ("pi", "1.10.0") => Some(Self::Pi),
            ("opencode", "2.4.6") => Some(Self::OpenCode),
            _ => None,
        }
    }
}

/// Фактически переданное представление. В версии 1 — только обычный текст:
/// вложения и прочие формы в манифест не попадают и на чтении отклоняются.
#[derive(Clone, PartialEq, Eq)]
pub enum TransmittedRepresentation {
    PlainText { sha256: [u8; 32], byte_len: u64 },
}

impl fmt::Debug for TransmittedRepresentation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransmittedRepresentation")
            .finish_non_exhaustive()
    }
}

/// Упорядоченная граница префикса: отпечаток и число записей.
///
/// Единица счёта — нативные записи журнала (entries/records) префикса:
/// заголовок вызывающий не включает, пары «сообщение/ответ» не считаются.
/// Поэтому осевший префикс через якорь всегда минимум на две записи больше
/// префикса до якоря: сама пользовательская запись якоря и запись ответа
/// после неё; «+1» — только пользователь без осевшего ответа, и такое
/// состояние для settled-границы невозможно.
#[derive(Clone, PartialEq, Eq)]
pub struct PrefixBoundary {
    pub sha256: [u8; 32],
    pub count: u64,
}

impl fmt::Debug for PrefixBoundary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrefixBoundary").finish_non_exhaustive()
    }
}

/// Доверенная типизированная привязка чекпоинта. Сырых путей, текста и байтов
/// содержимого здесь нет: только UUID, дайджесты и ограниченные счётчики.
#[derive(Clone, PartialEq, Eq)]
pub struct CheckpointBinding {
    pub machine: Uuid,
    pub conversation: Uuid,
    pub harness: NativeCheckpointHarness,
    /// SHA-256 канонического пути нативного хранилища.
    pub native_store_sha256: [u8; 32],
    /// SHA-256 канонического рабочего каталога.
    pub cwd_sha256: [u8; 32],
    /// SHA-256 нативного идентификатора сессии.
    pub native_session_sha256: [u8; 32],
    pub creator_execution: Uuid,
    pub accepting_execution: Uuid,
    /// Поколение принимающего исполнения (bigint в БД, строго положительное).
    pub generation: u64,
    pub command: Uuid,
    /// Попытка отправки команды (uint32 в proto, integer в БД).
    pub dispatch_attempt: u64,
    pub transmitted: TransmittedRepresentation,
    /// SHA-256 нативного якоря пользовательского сообщения.
    pub user_anchor_sha256: [u8; 32],
    /// Префикс строго до якоря.
    pub prefix_before: PrefixBoundary,
    /// Префикс через якорь и осевшее после него: строго позже якоря.
    pub prefix_through: PrefixBoundary,
}

impl fmt::Debug for CheckpointBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CheckpointBinding").finish_non_exhaustive()
    }
}

impl CheckpointBinding {
    /// Канонический токен `c2:<hex>` для этой привязки.
    pub fn token(&self) -> Result<CheckpointToken> {
        validate_binding(self)?;
        Ok(CheckpointToken::from_digest(compute_digest(self)))
    }
}

/// Токен чекпоинта: строго `c2:` и 64 строчных шестнадцатеричных цифры.
#[derive(Clone, PartialEq, Eq)]
pub struct CheckpointToken {
    text: String,
    digest: [u8; 32],
}

impl CheckpointToken {
    pub fn parse(text: &str) -> Result<Self> {
        let hex = text
            .strip_prefix("c2:")
            .ok_or(Error::InvalidInput("checkpoint token must use c2 prefix"))?;
        let digest =
            hex_decode(hex)
                .filter(|digest| *digest != [0; 32])
                .ok_or(Error::InvalidInput(
                    "checkpoint token must be 64 lowercase hex digits, nonzero",
                ))?;
        // Канон: пересобранная строка обязана совпасть с входной в точности.
        if Self::from_digest(digest).text != text {
            return Err(Error::InvalidInput(
                "checkpoint token must be 64 lowercase hex digits, nonzero",
            ));
        }
        Ok(Self {
            text: text.to_owned(),
            digest,
        })
    }

    fn from_digest(digest: [u8; 32]) -> Self {
        Self {
            text: format!("c2:{}", hex_encode(&digest)),
            digest,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }
}

impl fmt::Debug for CheckpointToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CheckpointToken").finish_non_exhaustive()
    }
}

/// Опубликованный или прочитанный манифест: привязка и её канонический токен.
#[derive(Clone, PartialEq, Eq)]
pub struct CheckpointManifest {
    binding: CheckpointBinding,
    token: CheckpointToken,
}

impl CheckpointManifest {
    pub fn binding(&self) -> &CheckpointBinding {
        &self.binding
    }

    pub fn token(&self) -> &CheckpointToken {
        &self.token
    }
}

impl fmt::Debug for CheckpointManifest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CheckpointManifest").finish_non_exhaustive()
    }
}

/// Хранилище манифестов в доверенном каталоге вызывающего.
#[derive(Debug)]
pub struct NativeCheckpointStore {
    dir: std::os::fd::OwnedFd,
}

fn euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn validate_uuid(id: Uuid, message: &'static str) -> Result<()> {
    if id.is_nil() {
        return Err(Error::InvalidInput(message));
    }
    Ok(())
}

fn validate_digest(digest: [u8; 32], message: &'static str) -> Result<()> {
    if digest == [0; 32] {
        return Err(Error::InvalidInput(message));
    }
    Ok(())
}

fn validate_boundary(boundary: &PrefixBoundary, message: &'static str) -> Result<()> {
    validate_digest(boundary.sha256, message)?;
    if boundary.count > MAX_COUNT {
        return Err(Error::InvalidInput("prefix count out of range"));
    }
    Ok(())
}

fn validate_binding(binding: &CheckpointBinding) -> Result<()> {
    validate_uuid(binding.machine, "machine uuid must be nonzero")?;
    validate_uuid(binding.conversation, "conversation uuid must be nonzero")?;
    validate_digest(
        binding.native_store_sha256,
        "native store digest must be nonzero",
    )?;
    validate_digest(binding.cwd_sha256, "cwd digest must be nonzero")?;
    validate_digest(
        binding.native_session_sha256,
        "native session digest must be nonzero",
    )?;
    validate_uuid(
        binding.creator_execution,
        "creator execution uuid must be nonzero",
    )?;
    validate_uuid(
        binding.accepting_execution,
        "accepting execution uuid must be nonzero",
    )?;
    if binding.generation == 0 || binding.generation > MAX_GENERATION {
        return Err(Error::InvalidInput("generation out of range"));
    }
    validate_uuid(binding.command, "command uuid must be nonzero")?;
    if binding.dispatch_attempt == 0 || binding.dispatch_attempt > MAX_DISPATCH_ATTEMPT {
        return Err(Error::InvalidInput("dispatch attempt out of range"));
    }
    let TransmittedRepresentation::PlainText {
        sha256: transmitted_sha256,
        byte_len,
    } = binding.transmitted;
    validate_digest(transmitted_sha256, "transmitted digest must be nonzero")?;
    // В plain-text-only версии файлов нет, а пустой обычный ввод якорём и
    // переданным представлением быть не может: длина строго положительна.
    if byte_len == 0 || byte_len > MAX_TRANSMITTED_BYTES {
        return Err(Error::InvalidInput("transmitted byte length out of range"));
    }
    validate_digest(
        binding.user_anchor_sha256,
        "user anchor digest must be nonzero",
    )?;
    validate_boundary(
        &binding.prefix_before,
        "prefix-before digest must be nonzero",
    )?;
    validate_boundary(
        &binding.prefix_through,
        "prefix-through digest must be nonzero",
    )?;
    // Через якорь минимум на две записи больше, чем до него: якорь — запись
    // пользователя, а за ней в settled-through обязана быть запись ответа.
    // «+1» означал бы только пользователя без осевшего ответа — невозможно
    // для settled-границы, и подменить якорь предком тоже нельзя.
    if binding.prefix_through.count < binding.prefix_before.count + 2 {
        return Err(Error::InvalidInput(
            "prefix-through count must exceed prefix-before count by at least two",
        ));
    }
    Ok(())
}

fn hex_encode(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn hex_decode(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64
        || !text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let mut out = [0u8; 32];
    for (index, pair) in text.as_bytes().chunks(2).enumerate() {
        let pair = std::str::from_utf8(pair).ok()?;
        out[index] = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}

fn parse_uuid(text: &str) -> Option<Uuid> {
    let uuid = Uuid::parse_str(text).ok()?;
    if uuid.is_nil() || uuid.to_string() != text {
        return None;
    }
    Some(uuid)
}

fn parse_u64_canonical(text: &str) -> Option<u64> {
    let value: u64 = text.parse().ok()?;
    if value.to_string() != text {
        return None;
    }
    Some(value)
}

fn canonical_text(binding: &CheckpointBinding) -> String {
    let TransmittedRepresentation::PlainText {
        sha256: transmitted_sha256,
        byte_len,
    } = binding.transmitted;
    format!(
        "{VERSION}\n\
machine={machine}\n\
conversation={conversation}\n\
harness={harness}\n\
harness_version={harness_version}\n\
native_store_sha256={native_store}\n\
cwd_sha256={cwd}\n\
native_session_sha256={native_session}\n\
creator_execution={creator}\n\
accepting_execution={accepting}\n\
generation={generation}\n\
command={command}\n\
dispatch_attempt={dispatch_attempt}\n\
transmitted_kind={transmitted_kind}\n\
transmitted_sha256={transmitted_sha256}\n\
transmitted_bytes={byte_len}\n\
user_anchor_sha256={anchor}\n\
prefix_before_sha256={before_sha}\n\
prefix_before_count={before_count}\n\
prefix_through_sha256={through_sha}\n\
prefix_through_count={through_count}\n",
        machine = binding.machine,
        conversation = binding.conversation,
        harness = binding.harness.code(),
        harness_version = binding.harness.version(),
        native_store = hex_encode(&binding.native_store_sha256),
        cwd = hex_encode(&binding.cwd_sha256),
        native_session = hex_encode(&binding.native_session_sha256),
        creator = binding.creator_execution,
        accepting = binding.accepting_execution,
        generation = binding.generation,
        command = binding.command,
        dispatch_attempt = binding.dispatch_attempt,
        transmitted_kind = TRANSMITTED_KIND,
        transmitted_sha256 = hex_encode(&transmitted_sha256),
        anchor = hex_encode(&binding.user_anchor_sha256),
        before_sha = hex_encode(&binding.prefix_before.sha256),
        before_count = binding.prefix_before.count,
        through_sha = hex_encode(&binding.prefix_through.sha256),
        through_count = binding.prefix_through.count,
    )
}

fn compute_digest(binding: &CheckpointBinding) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(DOMAIN);
    hasher.update(canonical_text(binding).as_bytes());
    hasher.finalize().into()
}

fn record_content(binding: &CheckpointBinding, token: &CheckpointToken) -> String {
    format!("{}cut={}\n", canonical_text(binding), token.as_str())
}

fn open_trusted(dir: &Path) -> Result<NativeCheckpointStore> {
    if !dir.is_absolute() {
        return Err(Error::InvalidInput("directory must be absolute"));
    }
    let canonical = dir.canonicalize().map_err(|_| Error::UntrustedDirectory)?;
    if canonical != dir {
        return Err(Error::UntrustedDirectory);
    }
    let fd = nofollow::open_dir(&canonical).map_err(|error| {
        if nofollow::is_link_error(error) {
            Error::UntrustedDirectory
        } else {
            Error::Io
        }
    })?;
    let meta = rustix::fs::fstat(&fd).map_err(|_| Error::Io)?;
    if rustix::fs::FileType::from_raw_mode(meta.st_mode) != rustix::fs::FileType::Directory
        || meta.st_mode & 0o7777 != 0o700
        || meta.st_uid != euid()
    {
        return Err(Error::UntrustedDirectory);
    }
    Ok(NativeCheckpointStore { dir: fd })
}

fn file_name(token: &CheckpointToken) -> String {
    format!("{}.c2", hex_encode(&token.digest))
}

fn record_lines(bytes: &[u8]) -> Option<Vec<&str>> {
    let text = std::str::from_utf8(bytes).ok()?;
    if text.is_empty() || !text.ends_with('\n') || text.contains('\r') {
        return None;
    }
    let lines: Vec<&str> = text[..text.len() - 1].split('\n').collect();
    if lines.first() != Some(&VERSION) || lines.iter().any(|line| line.is_empty()) {
        return None;
    }
    Some(lines)
}

fn field<'a>(lines: &[&'a str], index: usize, key: &str) -> Option<&'a str> {
    lines.get(index)?.strip_prefix(&format!("{key}="))
}

fn parse_digest_field(lines: &[&str], index: usize, key: &str) -> Option<[u8; 32]> {
    let digest = hex_decode(field(lines, index, key)?)?;
    if digest == [0; 32] {
        return None;
    }
    Some(digest)
}

fn parse_manifest(bytes: &[u8], expected: &CheckpointToken) -> Option<CheckpointBinding> {
    let lines = record_lines(bytes)?;
    if lines.len() != 22 {
        return None;
    }
    let harness = NativeCheckpointHarness::from_pair(
        field(&lines, 3, "harness")?,
        field(&lines, 4, "harness_version")?,
    )?;
    if field(&lines, 13, "transmitted_kind")? != TRANSMITTED_KIND {
        return None;
    }
    let binding = CheckpointBinding {
        machine: parse_uuid(field(&lines, 1, "machine")?)?,
        conversation: parse_uuid(field(&lines, 2, "conversation")?)?,
        harness,
        native_store_sha256: parse_digest_field(&lines, 5, "native_store_sha256")?,
        cwd_sha256: parse_digest_field(&lines, 6, "cwd_sha256")?,
        native_session_sha256: parse_digest_field(&lines, 7, "native_session_sha256")?,
        creator_execution: parse_uuid(field(&lines, 8, "creator_execution")?)?,
        accepting_execution: parse_uuid(field(&lines, 9, "accepting_execution")?)?,
        generation: parse_u64_canonical(field(&lines, 10, "generation")?)?,
        command: parse_uuid(field(&lines, 11, "command")?)?,
        dispatch_attempt: parse_u64_canonical(field(&lines, 12, "dispatch_attempt")?)?,
        transmitted: TransmittedRepresentation::PlainText {
            sha256: parse_digest_field(&lines, 14, "transmitted_sha256")?,
            byte_len: parse_u64_canonical(field(&lines, 15, "transmitted_bytes")?)?,
        },
        user_anchor_sha256: parse_digest_field(&lines, 16, "user_anchor_sha256")?,
        prefix_before: PrefixBoundary {
            sha256: parse_digest_field(&lines, 17, "prefix_before_sha256")?,
            count: parse_u64_canonical(field(&lines, 18, "prefix_before_count")?)?,
        },
        prefix_through: PrefixBoundary {
            sha256: parse_digest_field(&lines, 19, "prefix_through_sha256")?,
            count: parse_u64_canonical(field(&lines, 20, "prefix_through_count")?)?,
        },
    };
    // Строка токена обязана совпасть с ожидаемой, а пересчитанный отпечаток —
    // с токеном: любая правка тела без полной пересборки не проходит.
    if field(&lines, 21, "cut")? != expected.as_str() {
        return None;
    }
    validate_binding(&binding).ok()?;
    if compute_digest(&binding) != expected.digest {
        return None;
    }
    Some(binding)
}

fn read_manifest(
    store: &NativeCheckpointStore,
    token: &CheckpointToken,
) -> Result<Option<CheckpointManifest>> {
    let torn = "checkpoint record is torn or malformed";
    let file = match nofollow::open_file(&store.dir, &file_name(token)) {
        Ok(file) => file,
        Err(error) if error == rustix::io::Errno::NOENT => return Ok(None),
        Err(_) => return Err(Error::Inconsistent(torn)),
    };
    let meta = file.metadata().map_err(|_| Error::Io)?;
    if !meta.is_file()
        || meta.mode() & 0o7777 != 0o600
        || meta.uid() != euid()
        || meta.nlink() != 1
        || meta.len() > MAX_RECORD_BYTES
    {
        return Err(Error::Inconsistent(torn));
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::Io)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(Error::Inconsistent(torn));
    }
    let binding = parse_manifest(&bytes, token).ok_or(Error::Inconsistent(torn))?;
    Ok(Some(CheckpointManifest {
        binding,
        token: token.clone(),
    }))
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl NativeCheckpointStore {
    /// Опубликовать манифест. Повтор той же привязки возвращает тот же
    /// манифест без перезаписи; файл с тем же именем, но другой привязкой
    /// или порчей — конфликт/несоответствие, а не замена.
    pub fn publish(dir: &Path, binding: &CheckpointBinding) -> Result<CheckpointManifest> {
        Self::publish_inner(dir, binding, &sync_dir_real, &|| {})
    }

    /// Публикация с явным барьером каталога. Барьер обязан выполнить каждый
    /// успешный путь, включая идемпотентное переоткрытие и проигранную гонку
    /// rename: чужой rename ещё не означает, что его издатель успел сбросить
    /// каталог, и сообщать durable-успех до своего fsync нельзя.
    fn publish_inner(
        dir: &Path,
        binding: &CheckpointBinding,
        sync_dir: &dyn Fn(&NativeCheckpointStore, &[u8; 32]) -> Result<()>,
        before_write: &dyn Fn(),
    ) -> Result<CheckpointManifest> {
        let token = binding.token()?;
        let store = open_trusted(dir)?;
        if let Some(existing) = read_manifest(&store, &token)? {
            if existing.binding == *binding {
                sync_dir(&store, &token.digest)?;
                return Ok(existing);
            }
            return Err(Error::Conflict);
        }
        before_write();
        let content = record_content(binding, &token);
        let published = write_record(&store, &token, &content, sync_dir);
        match published {
            Ok(()) => Ok(CheckpointManifest {
                binding: binding.clone(),
                token,
            }),
            Err(Error::Conflict) => {
                // Гонка с писателем того же токена: rename без замены уже
                // случился, но барьер каталога мог не выполниться. Сначала
                // сверяем привязку, затем ставим собственный барьер — и
                // только потом сообщаем успех.
                match read_manifest(&store, &token)? {
                    Some(existing) if existing.binding == *binding => {
                        sync_dir(&store, &token.digest)?;
                        Ok(existing)
                    }
                    Some(_) => Err(Error::Conflict),
                    None => Err(Error::Io),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Прочитать манифест по строгому токену. Тело пересчитывается и
    /// сверяется с токеном; порча и подмена отклоняются.
    pub fn read(dir: &Path, token: &CheckpointToken) -> Result<CheckpointManifest> {
        let store = open_trusted(dir)?;
        read_manifest(&store, token)?.ok_or(Error::Missing)
    }

    /// Переоткрыть манифест против ожидаемой доверенной привязки. Чужая
    /// привязка не совпадает с именем файла и телом — отказ.
    pub fn open(dir: &Path, expected: &CheckpointBinding) -> Result<CheckpointManifest> {
        let token = expected.token()?;
        let store = open_trusted(dir)?;
        let manifest = read_manifest(&store, &token)?.ok_or(Error::Missing)?;
        if manifest.binding != *expected {
            return Err(Error::Conflict);
        }
        Ok(manifest)
    }
}

fn sync_dir_real(store: &NativeCheckpointStore, _digest: &[u8; 32]) -> Result<()> {
    nofollow::sync_dir(&store.dir).map_err(|_| Error::Io)
}

fn write_record(
    store: &NativeCheckpointStore,
    token: &CheckpointToken,
    content: &str,
    sync_dir: &dyn Fn(&NativeCheckpointStore, &[u8; 32]) -> Result<()>,
) -> Result<()> {
    debug_assert!((content.len() as u64) <= MAX_RECORD_BYTES);
    for _ in 0..32 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temporary = format!(
            ".{}.c2.tmp-{}-{counter}",
            hex_encode(&token.digest),
            std::process::id()
        );
        let mut file = match nofollow::create_file(&store.dir, &temporary) {
            Ok(file) => file,
            Err(error) if error == rustix::io::Errno::EXIST => continue,
            Err(_) => return Err(Error::Io),
        };
        let written = nofollow::set_mode(&file, 0o600)
            .map_err(|_| Error::Io)
            .and_then(|()| file.write_all(content.as_bytes()).map_err(|_| Error::Io))
            .and_then(|()| file.sync_all().map_err(|_| Error::Io));
        if let Err(error) = written {
            nofollow::unlink_at(&store.dir, &temporary);
            return Err(error);
        }
        drop(file);
        match nofollow::rename_noreplace(&store.dir, &temporary, &file_name(token)) {
            Ok(()) => {
                // Файл уже виден после rename, но durable он только после
                // барьера каталога: ошибка здесь — не успех, файл не трогаем,
                // повтор публикации пройдёт идемпотентным путём с барьером.
                return sync_dir(store, &token.digest);
            }
            Err(error) if error == rustix::io::Errno::EXIST => {
                nofollow::unlink_at(&store.dir, &temporary);
                return Err(Error::Conflict);
            }
            Err(_) => {
                nofollow::unlink_at(&store.dir, &temporary);
                return Err(Error::Io);
            }
        }
    }
    Err(Error::Io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::{fs::DirBuilderExt, fs::PermissionsExt},
        path::PathBuf,
        sync::{
            Arc, Barrier,
            atomic::{AtomicBool, AtomicU64},
        },
    };

    const FIXTURE_TOKEN: &str =
        "c2:f64a784628447e570297657604cd131b85f9f19ac5575a5d6a227a98ebf4b8a2";

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn binding() -> CheckpointBinding {
        CheckpointBinding {
            machine: id(1),
            conversation: id(2),
            harness: NativeCheckpointHarness::Pi,
            native_store_sha256: [1; 32],
            cwd_sha256: [2; 32],
            native_session_sha256: [3; 32],
            creator_execution: id(3),
            accepting_execution: id(4),
            generation: 7,
            command: id(5),
            dispatch_attempt: 3,
            transmitted: TransmittedRepresentation::PlainText {
                sha256: [4; 32],
                byte_len: 11,
            },
            user_anchor_sha256: [5; 32],
            prefix_before: PrefixBoundary {
                sha256: [6; 32],
                count: 2,
            },
            prefix_through: PrefixBoundary {
                sha256: [7; 32],
                count: 5,
            },
        }
    }

    fn trusted_dir() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("checkpoints");
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        (root, dir)
    }

    fn stored_path(dir: &Path, token: &CheckpointToken) -> PathBuf {
        dir.join(file_name(token))
    }

    #[test]
    fn canonical_fixture_token_is_stable() {
        assert_eq!(binding().token().unwrap().as_str(), FIXTURE_TOKEN);
        assert_eq!(
            CheckpointToken::parse(FIXTURE_TOKEN).unwrap().digest(),
            binding().token().unwrap().digest()
        );
    }

    #[test]
    fn publish_read_open_roundtrip_and_restart() {
        let (_root, dir) = trusted_dir();
        let published = NativeCheckpointStore::publish(&dir, &binding()).unwrap();
        assert_eq!(published.binding(), &binding());
        assert_eq!(published.token().as_str(), FIXTURE_TOKEN);
        // Переоткрытие новым вызовом (имитация рестарта процесса).
        let reopened = NativeCheckpointStore::open(&dir, &binding()).unwrap();
        assert_eq!(reopened, published);
        let read = NativeCheckpointStore::read(&dir, published.token()).unwrap();
        assert_eq!(read, published);
        // Файл манифеста содержит только канонические строки и токен.
        let text = fs::read_to_string(stored_path(&dir, published.token())).unwrap();
        assert!(text.starts_with("native-checkpoint-c2-v1\n"));
        assert!(text.ends_with(&format!("cut={FIXTURE_TOKEN}\n")));
        assert_eq!(text.lines().count(), 22);
    }

    #[test]
    fn publish_is_exactly_idempotent_and_never_rewrites() {
        let (_root, dir) = trusted_dir();
        let first = NativeCheckpointStore::publish(&dir, &binding()).unwrap();
        let path = stored_path(&dir, first.token());
        let before = fs::read(&path).unwrap();
        let second = NativeCheckpointStore::publish(&dir, &binding()).unwrap();
        assert_eq!(first, second);
        assert_eq!(fs::read(&path).unwrap(), before);
        let files: Vec<_> = fs::read_dir(&dir).unwrap().collect();
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn failed_directory_sync_after_rename_blocks_success_until_retry_barrier() {
        let (_root, dir) = trusted_dir();
        let calls = Arc::new(AtomicU64::new(0));
        let fail_next = Arc::new(AtomicBool::new(true));
        let sync = {
            let calls = Arc::clone(&calls);
            let fail_next = Arc::clone(&fail_next);
            move |_: &NativeCheckpointStore, _: &[u8; 32]| -> Result<()> {
                calls.fetch_add(1, Ordering::SeqCst);
                if fail_next.swap(false, Ordering::SeqCst) {
                    Err(Error::Io)
                } else {
                    Ok(())
                }
            }
        };
        let fixture = binding();
        let token = fixture.token().unwrap();
        // Первый барьер каталога после rename падает: успех сообщать нельзя,
        // хотя имя файла уже видно.
        assert_eq!(
            NativeCheckpointStore::publish_inner(&dir, &fixture, &sync, &|| {}).unwrap_err(),
            Error::Io
        );
        assert!(stored_path(&dir, &token).exists());
        // Повтор той же привязки проходит идемпотентным путём — но только
        // после собственного барьера по существующей записи.
        let manifest = NativeCheckpointStore::publish_inner(&dir, &fixture, &sync, &|| {}).unwrap();
        assert_eq!(manifest.binding(), &fixture);
        assert_eq!(manifest.token(), &token);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn eexist_path_establishes_own_directory_barrier_before_success() {
        let (_root, dir) = trusted_dir();
        let fixture = binding();
        let token = fixture.token().unwrap();
        let content = record_content(&fixture, &token);
        let calls = Arc::new(AtomicU64::new(0));
        let sync = {
            let calls = Arc::clone(&calls);
            move |_: &NativeCheckpointStore, _: &[u8; 32]| -> Result<()> {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        };
        // Гонщик успел сделать rename, но не барьер каталога: в точке между
        // проверкой отсутствующего файла и записью появляется готовый файл.
        // Дальше наш rename получает EEXIST — успех допустим только после
        // собственного барьера сверенной записи, ровно один вызов здесь.
        let dir_for_hook = dir.clone();
        let before_write = move || {
            let store = open_trusted(&dir_for_hook).unwrap();
            let failed_sync =
                |_: &NativeCheckpointStore, _: &[u8; 32]| -> Result<()> { Err(Error::Io) };
            let _ = write_record(&store, &token, &content, &failed_sync);
        };
        let manifest =
            NativeCheckpointStore::publish_inner(&dir, &fixture, &sync, &before_write).unwrap();
        assert_eq!(manifest.binding(), &fixture);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn wrong_expected_binding_fails_on_reopen() {
        let (_root, dir) = trusted_dir();
        NativeCheckpointStore::publish(&dir, &binding()).unwrap();
        for mutated in [
            CheckpointBinding {
                generation: 8,
                ..binding()
            },
            CheckpointBinding {
                cwd_sha256: [9; 32],
                ..binding()
            },
            CheckpointBinding {
                prefix_through: PrefixBoundary {
                    sha256: [7; 32],
                    count: 6,
                },
                ..binding()
            },
            CheckpointBinding {
                harness: NativeCheckpointHarness::OpenCode,
                ..binding()
            },
        ] {
            assert!(
                matches!(
                    NativeCheckpointStore::open(&dir, &mutated),
                    Err(Error::Missing) | Err(Error::Conflict)
                ),
                "wrong expectation must fail closed"
            );
        }
        let absent = CheckpointToken::parse(&format!("c2:{}", "11".repeat(32))).unwrap();
        assert_eq!(
            NativeCheckpointStore::read(&dir, &absent).unwrap_err(),
            Error::Missing
        );
    }

    #[test]
    fn opencode_pair_roundtrips_with_its_own_version() {
        let (_root, dir) = trusted_dir();
        let mut oc = binding();
        oc.harness = NativeCheckpointHarness::OpenCode;
        let manifest = NativeCheckpointStore::publish(&dir, &oc).unwrap();
        assert_ne!(manifest.token().as_str(), FIXTURE_TOKEN);
        let text = fs::read_to_string(stored_path(&dir, manifest.token())).unwrap();
        assert!(text.contains("harness=opencode\nharness_version=2.4.6\n"));
        assert_eq!(NativeCheckpointStore::open(&dir, &oc).unwrap(), manifest);
    }

    #[test]
    fn invalid_bindings_are_rejected_without_writing() {
        let (_root, dir) = trusted_dir();
        let empty_digest: [u8; 32] = Sha256::digest(b"").into();
        let cases: Vec<(&str, CheckpointBinding)> = vec![
            (
                "nil machine",
                CheckpointBinding {
                    machine: Uuid::nil(),
                    ..binding()
                },
            ),
            (
                "nil conversation",
                CheckpointBinding {
                    conversation: Uuid::nil(),
                    ..binding()
                },
            ),
            (
                "zero store digest",
                CheckpointBinding {
                    native_store_sha256: [0; 32],
                    ..binding()
                },
            ),
            (
                "zero cwd digest",
                CheckpointBinding {
                    cwd_sha256: [0; 32],
                    ..binding()
                },
            ),
            (
                "zero session digest",
                CheckpointBinding {
                    native_session_sha256: [0; 32],
                    ..binding()
                },
            ),
            (
                "nil creator",
                CheckpointBinding {
                    creator_execution: Uuid::nil(),
                    ..binding()
                },
            ),
            (
                "nil accepting",
                CheckpointBinding {
                    accepting_execution: Uuid::nil(),
                    ..binding()
                },
            ),
            (
                "generation zero",
                CheckpointBinding {
                    generation: 0,
                    ..binding()
                },
            ),
            (
                "generation overflow",
                CheckpointBinding {
                    generation: MAX_GENERATION + 1,
                    ..binding()
                },
            ),
            (
                "nil command",
                CheckpointBinding {
                    command: Uuid::nil(),
                    ..binding()
                },
            ),
            (
                "attempt zero",
                CheckpointBinding {
                    dispatch_attempt: 0,
                    ..binding()
                },
            ),
            (
                "attempt overflow",
                CheckpointBinding {
                    dispatch_attempt: MAX_DISPATCH_ATTEMPT + 1,
                    ..binding()
                },
            ),
            (
                "zero transmitted digest",
                CheckpointBinding {
                    transmitted: TransmittedRepresentation::PlainText {
                        sha256: [0; 32],
                        byte_len: 11,
                    },
                    ..binding()
                },
            ),
            (
                "transmitted too long",
                CheckpointBinding {
                    transmitted: TransmittedRepresentation::PlainText {
                        sha256: [4; 32],
                        byte_len: MAX_TRANSMITTED_BYTES + 1,
                    },
                    ..binding()
                },
            ),
            (
                "zero-length transmitted",
                CheckpointBinding {
                    transmitted: TransmittedRepresentation::PlainText {
                        sha256: empty_digest,
                        byte_len: 0,
                    },
                    ..binding()
                },
            ),
            (
                "zero anchor digest",
                CheckpointBinding {
                    user_anchor_sha256: [0; 32],
                    ..binding()
                },
            ),
            (
                "zero before digest",
                CheckpointBinding {
                    prefix_before: PrefixBoundary {
                        sha256: [0; 32],
                        count: 2,
                    },
                    ..binding()
                },
            ),
            (
                "through equals before",
                CheckpointBinding {
                    prefix_through: PrefixBoundary {
                        sha256: [7; 32],
                        count: 2,
                    },
                    ..binding()
                },
            ),
            (
                "through before before",
                CheckpointBinding {
                    prefix_through: PrefixBoundary {
                        sha256: [7; 32],
                        count: 1,
                    },
                    ..binding()
                },
            ),
            (
                "through is before plus one user entry only",
                CheckpointBinding {
                    prefix_through: PrefixBoundary {
                        sha256: [7; 32],
                        count: 3,
                    },
                    ..binding()
                },
            ),
            (
                "count overflow",
                CheckpointBinding {
                    prefix_through: PrefixBoundary {
                        sha256: [7; 32],
                        count: MAX_COUNT + 1,
                    },
                    ..binding()
                },
            ),
        ];
        for (label, bad) in cases {
            assert!(
                matches!(
                    NativeCheckpointStore::publish(&dir, &bad),
                    Err(Error::InvalidInput(_))
                ),
                "{label} must be rejected"
            );
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        // Граничные валидные значения проходят: максимальная длина текста,
        // предел записей 4096 и ровно две записи от before до through.
        let edge = CheckpointBinding {
            generation: MAX_GENERATION,
            dispatch_attempt: MAX_DISPATCH_ATTEMPT,
            transmitted: TransmittedRepresentation::PlainText {
                sha256: [4; 32],
                byte_len: MAX_TRANSMITTED_BYTES,
            },
            prefix_through: PrefixBoundary {
                sha256: [7; 32],
                count: MAX_COUNT,
            },
            ..binding()
        };
        NativeCheckpointStore::publish(&dir, &edge).unwrap();
    }

    #[test]
    fn malformed_tokens_are_rejected() {
        for bad in [
            "",
            "f64a784628447e570297657604cd131b85f9f19ac5575a5d6a227a98ebf4b8a2",
            "c1:f64a784628447e570297657604cd131b85f9f19ac5575a5d6a227a98ebf4b8a2",
            "c2:F64A784628447E570297657604CD131B85F9F19AC5575A5D6A227A98EBF4B8A2",
            "c2:f64a7846",
            "c2:zz4a784628447e570297657604cd131b85f9f19ac5575a5d6a227a98ebf4b8a2",
            "c2:0000000000000000000000000000000000000000000000000000000000000000",
            "c2:f64a784628447e570297657604cd131b85f9f19ac5575a5d6a227a98ebf4b8a2ff",
            " c2:f64a784628447e570297657604cd131b85f9f19ac5575a5d6a227a98ebf4b8a2",
            "c2:f64a784628447e570297657604cd131b85f9f19ac5575a5d6a227a98ebf4b8a\0",
        ] {
            assert!(
                matches!(CheckpointToken::parse(bad), Err(Error::InvalidInput(_))),
                "token {bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn concurrent_identical_publish_all_succeed_one_file() {
        let (_root, dir) = trusted_dir();
        let barrier = Barrier::new(8);
        let results: Vec<_> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                let barrier = &barrier;
                let dir = &dir;
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    NativeCheckpointStore::publish(dir, &binding())
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(results.iter().all(|r| r.is_ok()), "{results:?}");
        assert!(
            results
                .iter()
                .all(|r| r.as_ref().unwrap() == results[0].as_ref().unwrap())
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn tampered_torn_oversize_records_never_authorize_and_never_rewrite() {
        let (_root, dir) = trusted_dir();
        let manifest = NativeCheckpointStore::publish(&dir, &binding()).unwrap();
        let path = stored_path(&dir, manifest.token());
        let original = fs::read(&path).unwrap();

        let assert_inconsistent = |bytes: &[u8], label: &str| {
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(
                matches!(
                    NativeCheckpointStore::read(&dir, manifest.token()),
                    Err(Error::Inconsistent(_))
                ),
                "{label} must be inconsistent"
            );
            assert!(
                matches!(
                    NativeCheckpointStore::publish(&dir, &binding()),
                    Err(Error::Inconsistent(_))
                ),
                "{label} must not be overwritten by publish"
            );
            assert_eq!(fs::read(&path).unwrap(), bytes, "{label} file unchanged");
        };

        // Правка поля без пересборки токена.
        let text = String::from_utf8(original.clone()).unwrap();
        assert_inconsistent(
            text.replacen("generation=7\n", "generation=8\n", 1)
                .as_bytes(),
            "field tamper",
        );
        // Правка токена в файле.
        assert_inconsistent(
            text.replacen(FIXTURE_TOKEN, &format!("c2:{}", "22".repeat(32)), 1)
                .as_bytes(),
            "token tamper",
        );
        // Чужая версия харнесса.
        assert_inconsistent(
            text.replacen("harness_version=1.10.0\n", "harness_version=9.9.9\n", 1)
                .as_bytes(),
            "harness version tamper",
        );
        // Чужой вид передачи (вложения в v1 недопустимы).
        assert_inconsistent(
            text.replacen(
                "transmitted_kind=plain-text-v1\n",
                "transmitted_kind=with-attachment\n",
                1,
            )
            .as_bytes(),
            "transmitted kind tamper",
        );
        // Невозможный счётчик на диске.
        assert_inconsistent(
            text.replacen("generation=7\n", "generation=99999999999999999999\n", 1)
                .as_bytes(),
            "counter tamper",
        );
        // Обрыв и лишняя строка.
        assert_inconsistent(&original[..original.len() / 2], "torn record");
        let mut extra = original.clone();
        extra.extend_from_slice(b"extra=1\n");
        assert_inconsistent(&extra, "extra line");
        // Превышение размера.
        assert_inconsistent(
            &vec![b'x'; MAX_RECORD_BYTES as usize + 1],
            "oversize record",
        );
    }

    #[test]
    fn substitution_and_loose_files_are_rejected() {
        let (_root, dir) = trusted_dir();
        let manifest = NativeCheckpointStore::publish(&dir, &binding()).unwrap();
        let path = stored_path(&dir, manifest.token());
        // Ссылка на месте записи.
        let other_manifest = {
            let mut alt = binding();
            alt.generation = 9;
            NativeCheckpointStore::publish(&dir, &alt).unwrap()
        };
        let alt_path = stored_path(&dir, other_manifest.token());
        fs::rename(&path, dir.join("kept")).unwrap();
        std::os::unix::fs::symlink(&alt_path, &path).unwrap();
        assert!(matches!(
            NativeCheckpointStore::read(&dir, manifest.token()),
            Err(Error::Inconsistent(_))
        ));
        fs::remove_file(&path).unwrap();
        fs::rename(dir.join("kept"), &path).unwrap();
        // Жёсткая ссылка: nlink != 1.
        let hard = dir.join("hardlink");
        fs::hard_link(&path, &hard).unwrap();
        assert!(matches!(
            NativeCheckpointStore::read(&dir, manifest.token()),
            Err(Error::Inconsistent(_))
        ));
        fs::remove_file(&hard).unwrap();
        // Свободный режим файла.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            NativeCheckpointStore::read(&dir, manifest.token()),
            Err(Error::Inconsistent(_))
        ));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(NativeCheckpointStore::read(&dir, manifest.token()).is_ok());
        // FIFO на месте записи не должен блокировать чтение.
        let fifo_token = CheckpointToken::parse(&format!("c2:{}", "33".repeat(32))).unwrap();
        let fifo_path = stored_path(&dir, &fifo_token);
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(matches!(
            NativeCheckpointStore::read(&dir, &fifo_token),
            Err(Error::Inconsistent(_))
        ));
    }

    #[test]
    fn untrusted_directories_are_rejected() {
        let (_root, dir) = trusted_dir();
        assert_eq!(
            NativeCheckpointStore::publish(Path::new("checkpoints"), &binding()).unwrap_err(),
            Error::InvalidInput("directory must be absolute")
        );
        let link = _root.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert_eq!(
            NativeCheckpointStore::publish(&link, &binding()).unwrap_err(),
            Error::UntrustedDirectory
        );
        assert_eq!(
            NativeCheckpointStore::publish(&dir.join("..").join("checkpoints"), &binding())
                .unwrap_err(),
            Error::UntrustedDirectory
        );
        let absent = _root.path().join("absent");
        assert_eq!(
            NativeCheckpointStore::publish(&absent, &binding()).unwrap_err(),
            Error::UntrustedDirectory
        );
        assert!(!absent.exists());
        let wide = _root.path().join("wide");
        fs::DirBuilder::new().mode(0o755).create(&wide).unwrap();
        assert_eq!(
            NativeCheckpointStore::publish(&wide, &binding()).unwrap_err(),
            Error::UntrustedDirectory
        );
    }

    #[test]
    fn debug_output_does_not_leak_digests() {
        let (_root, dir) = trusted_dir();
        let manifest = NativeCheckpointStore::publish(&dir, &binding()).unwrap();
        for rendered in [
            format!("{:?}", binding()),
            format!("{:?}", manifest),
            format!("{:?}", manifest.token()),
            format!("{:?}", binding().transmitted),
            format!("{:?}", binding().prefix_before),
        ] {
            assert!(!rendered.contains(&hex_encode(&[4; 32])), "{rendered}");
            assert!(!rendered.contains("f64a7846"), "{rendered}");
        }
    }
}
