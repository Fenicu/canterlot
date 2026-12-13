//! Локальный durable interlock для защищённого создания нативной ветки и её
//! первой передачи.
//!
//! Модуль никуда не подключён: он только хранит монотонные записи фаз и
//! выдаёт разрешения на переход. Записи лежат в доверенном существующем
//! каталоге вызывающего (абсолютный путь, 0700, владелец — текущий uid, без
//! переходов по ссылкам), каждая фаза — отдельный файл без перезаписи:
//! `r1` (reserve) → `c1` (begin_create) → `v1` (verified) → `f1`
//! (begin_first_send). Файл фазы появляется только rename без замены из
//! временного файла с fsync файла и каталога, поэтому успешный возврат
//! означает durable-переход, а проигравший в гонке получает конфликт.
//!
//! Проверка копии привязана к исходной попытке создания: ручка хранит
//! одноразовый nonce, в записи `c1` лежит только SHA-256 от него, а
//! `verify` помечает ручку потреблённой до записи `v1`. Повторный вызов тем
//! же процессом на той же ручке невозможен, ручку из записи на диске не
//! восстановить. Переоткрытие (`open`/`inspect`) ручек и разрешений не
//! выдаёт — это только осмотр; единственное разрешение даёт успешная
//! no-clobber запись фазы.
//!
//! Граница доверия: записи защищают от случайных повторов и гонок, но не
//! от того же uid, который может переписать файлы. Отсутствие или порча
//! записей никогда не трактуется как «ещё не было»: цепочка просто не
//! продвигается. Право зарезервировать запись в этой копии выдаёт хаб;
//! локальный модуль отсутствие записи правом на создание не считает
//! (`open` отсутствующую запись не создаёт).

use std::{
    fmt,
    io::{Read, Write},
    os::{fd::OwnedFd, unix::fs::MetadataExt},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::machine::nofollow;

const VERSION: &str = "native-child-v1";
const MAX_RECORD_BYTES: u64 = 1024;
const RESERVE_SUFFIX: &str = "r1";
const CREATE_SUFFIX: &str = "c1";
const VERIFIED_SUFFIX: &str = "v1";
const FIRST_SEND_SUFFIX: &str = "f1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    InvalidInput(&'static str),
    UntrustedDirectory,
    Missing,
    Conflict,
    Inconsistent(&'static str),
    HandleConsumed,
    Io,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "native child interlock: {self:?}")
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// Корень доверенных записей: дескриптор каталога, открытый без ссылок.
#[derive(Debug)]
pub struct NativeChildStore {
    dir: OwnedFd,
}

/// Reservation существующей durable записи. Идентичность и рецепт
/// неизменяемы снаружи: подменить их на живом объекте нельзя, только
/// переоткрыть запись с явной сверкой рецепта.
#[derive(Debug, Clone)]
pub struct Reservation {
    child: Uuid,
    recipe_sha256: [u8; 32],
    store: Arc<NativeChildStore>,
}

/// Одноразовая ручка исходной попытки создания. Не `Clone`: потребление
/// делает второй `verify` невозможным даже внутри одного процесса.
pub struct CreateHandle {
    store: Arc<NativeChildStore>,
    child: Uuid,
    recipe_sha256: [u8; 32],
    nonce: [u8; 32],
    consumed: AtomicBool,
}

impl fmt::Debug for CreateHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreateHandle")
            .field("child", &self.child)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstSendBinding {
    pub command: Uuid,
    pub dispatch_attempt: u64,
    pub execution: Uuid,
    pub generation: u64,
    pub payload_sha256: [u8; 32],
}

/// Разрешение на единственную первую передачу. Непрозрачно и не клонируется:
/// полей наружу нет, конструктора нет, из `Inspection` его не собрать.
/// Владение разрешением не заменяет грант хаба — оно лишь подтверждает, что
/// локальная durable-запись первой передачи только что создана этим вызовом.
#[derive(Debug)]
pub struct FirstSendPermit {
    child: Uuid,
    recipe_sha256: [u8; 32],
    binding: FirstSendBinding,
}

/// Граница `dispatch_attempt`: в proto это uint32, в хабе — integer.
pub const MAX_DISPATCH_ATTEMPT: u64 = i32::MAX as u64;
/// Граница generation: в хабе это bigint.
pub const MAX_GENERATION: u64 = i64::MAX as u64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Reserved,
    Creating {
        attempt: [u8; 32],
    },
    Verified {
        attempt: [u8; 32],
        evidence: [u8; 32],
    },
    FirstSend {
        attempt: [u8; 32],
        evidence: [u8; 32],
        binding: FirstSendBinding,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inspection {
    pub child: Uuid,
    pub recipe_sha256: [u8; 32],
    pub phase: Phase,
}

#[derive(Debug, Clone)]
pub struct VerifiedChild {
    child: Uuid,
    recipe_sha256: [u8; 32],
    evidence_sha256: [u8; 32],
    attempt: [u8; 32],
    store: Arc<NativeChildStore>,
}

struct ReserveRecord {
    recipe: [u8; 32],
}

struct CreateRecord {
    attempt: [u8; 32],
}

struct VerifiedRecord {
    attempt: [u8; 32],
    evidence: [u8; 32],
}

struct FirstSendRecord {
    attempt: [u8; 32],
    evidence: [u8; 32],
    binding: FirstSendBinding,
}

struct Chain {
    reserve: Option<ReserveRecord>,
    create: Option<CreateRecord>,
    verified: Option<VerifiedRecord>,
    first_send: Option<FirstSendRecord>,
}

impl Chain {
    fn is_empty(&self) -> bool {
        self.reserve.is_none()
            && self.create.is_none()
            && self.verified.is_none()
            && self.first_send.is_none()
    }
}

fn euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn validate_child(child: Uuid) -> Result<()> {
    if child.is_nil() {
        return Err(Error::InvalidInput("child uuid must be nonzero"));
    }
    Ok(())
}

fn validate_digest(digest: [u8; 32], message: &'static str) -> Result<()> {
    if digest == [0; 32] {
        return Err(Error::InvalidInput(message));
    }
    Ok(())
}

fn validate_binding(binding: &FirstSendBinding) -> Result<()> {
    if binding.command.is_nil() {
        return Err(Error::InvalidInput("command uuid must be nonzero"));
    }
    if binding.dispatch_attempt == 0 {
        return Err(Error::InvalidInput("dispatch attempt must be positive"));
    }
    if binding.dispatch_attempt > MAX_DISPATCH_ATTEMPT {
        return Err(Error::InvalidInput("dispatch attempt out of range"));
    }
    if binding.execution.is_nil() {
        return Err(Error::InvalidInput("execution uuid must be nonzero"));
    }
    if binding.generation == 0 {
        return Err(Error::InvalidInput("generation must be positive"));
    }
    if binding.generation > MAX_GENERATION {
        return Err(Error::InvalidInput("generation out of range"));
    }
    validate_digest(binding.payload_sha256, "payload digest must be nonzero")
}

fn open_trusted(dir: &Path) -> Result<Arc<NativeChildStore>> {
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
    Ok(Arc::new(NativeChildStore { dir: fd }))
}

fn file_name(child: Uuid, suffix: &str) -> String {
    format!("{child}.{suffix}")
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

fn parse_positive(text: &str) -> Option<u64> {
    let value: u64 = text.parse().ok()?;
    if value == 0 || value.to_string() != text {
        return None;
    }
    Some(value)
}

fn parse_positive_bounded(text: &str, max: u64) -> Option<u64> {
    let value = parse_positive(text)?;
    if value > max {
        return None;
    }
    Some(value)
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

struct ParsedCommon {
    recipe: [u8; 32],
}

fn parse_common(lines: &[&str], phase: &str, expected_child: Uuid) -> Option<ParsedCommon> {
    if field(lines, 1, "phase") != Some(phase) {
        return None;
    }
    let child = parse_uuid(field(lines, 2, "child")?)?;
    if child != expected_child {
        return None;
    }
    let recipe = hex_decode(field(lines, 3, "recipe")?)?;
    if recipe == [0; 32] {
        return None;
    }
    Some(ParsedCommon { recipe })
}

fn parse_reserve(bytes: &[u8], child: Uuid) -> Option<ReserveRecord> {
    let lines = record_lines(bytes)?;
    if lines.len() != 4 {
        return None;
    }
    let common = parse_common(&lines, "reserved", child)?;
    Some(ReserveRecord {
        recipe: common.recipe,
    })
}

fn parse_create(bytes: &[u8], child: Uuid) -> Option<(CreateRecord, [u8; 32])> {
    let lines = record_lines(bytes)?;
    if lines.len() != 5 {
        return None;
    }
    let common = parse_common(&lines, "creating", child)?;
    let attempt = hex_decode(field(&lines, 4, "attempt")?)?;
    if attempt == [0; 32] {
        return None;
    }
    Some((CreateRecord { attempt }, common.recipe))
}

fn parse_verified(bytes: &[u8], child: Uuid) -> Option<(VerifiedRecord, [u8; 32])> {
    let lines = record_lines(bytes)?;
    if lines.len() != 6 {
        return None;
    }
    let common = parse_common(&lines, "verified", child)?;
    let attempt = hex_decode(field(&lines, 4, "attempt")?)?;
    let evidence = hex_decode(field(&lines, 5, "evidence")?)?;
    if attempt == [0; 32] || evidence == [0; 32] {
        return None;
    }
    Some((VerifiedRecord { attempt, evidence }, common.recipe))
}

fn parse_first_send(bytes: &[u8], child: Uuid) -> Option<(FirstSendRecord, [u8; 32])> {
    let lines = record_lines(bytes)?;
    if lines.len() != 11 {
        return None;
    }
    let common = parse_common(&lines, "first-send", child)?;
    let attempt = hex_decode(field(&lines, 4, "attempt")?)?;
    let evidence = hex_decode(field(&lines, 5, "evidence")?)?;
    let binding = FirstSendBinding {
        command: parse_uuid(field(&lines, 6, "command")?)?,
        dispatch_attempt: parse_positive_bounded(
            field(&lines, 7, "dispatch")?,
            MAX_DISPATCH_ATTEMPT,
        )?,
        execution: parse_uuid(field(&lines, 8, "execution")?)?,
        generation: parse_positive_bounded(field(&lines, 9, "generation")?, MAX_GENERATION)?,
        payload_sha256: hex_decode(field(&lines, 10, "payload")?)?,
    };
    if attempt == [0; 32] || evidence == [0; 32] || binding.payload_sha256 == [0; 32] {
        return None;
    }
    Some((
        FirstSendRecord {
            attempt,
            evidence,
            binding,
        },
        common.recipe,
    ))
}

fn read_record<T>(
    store: &NativeChildStore,
    name: &str,
    torn: &'static str,
    parse: impl Fn(&[u8]) -> Option<T>,
) -> Result<Option<T>> {
    let file = match nofollow::open_file(&store.dir, name) {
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
    parse(&bytes).map(Some).ok_or(Error::Inconsistent(torn))
}

fn load_chain(store: &NativeChildStore, child: Uuid, recipe: [u8; 32]) -> Result<Chain> {
    let reserve = read_record(
        store,
        &file_name(child, RESERVE_SUFFIX),
        "reserve record is torn or malformed",
        |b| parse_reserve(b, child),
    )?;
    let create_raw = read_record(
        store,
        &file_name(child, CREATE_SUFFIX),
        "create record is torn or malformed",
        |b| parse_create(b, child),
    )?;
    let verified_raw = read_record(
        store,
        &file_name(child, VERIFIED_SUFFIX),
        "verified record is torn or malformed",
        |b| parse_verified(b, child),
    )?;
    let first_raw = read_record(
        store,
        &file_name(child, FIRST_SEND_SUFFIX),
        "first-send record is torn or malformed",
        |b| parse_first_send(b, child),
    )?;
    for record_recipe in [
        reserve.as_ref().map(|r| r.recipe),
        create_raw.as_ref().map(|(_, r)| *r),
        verified_raw.as_ref().map(|(_, r)| *r),
        first_raw.as_ref().map(|(_, r)| *r),
    ]
    .into_iter()
    .flatten()
    {
        if record_recipe != recipe {
            return Err(Error::Conflict);
        }
    }
    let chain = Chain {
        reserve,
        create: create_raw.map(|(record, _)| record),
        verified: verified_raw.map(|(record, _)| record),
        first_send: first_raw.map(|(record, _)| record),
    };
    if chain.create.is_some() && chain.reserve.is_none() {
        return Err(Error::Inconsistent("create record without reserve"));
    }
    if chain.verified.is_some() && chain.create.is_none() {
        return Err(Error::Inconsistent("verified record without create"));
    }
    if chain.first_send.is_some() && chain.verified.is_none() {
        return Err(Error::Inconsistent("first-send record without verified"));
    }
    if let (Some(create), Some(verified)) = (&chain.create, &chain.verified)
        && create.attempt != verified.attempt
    {
        return Err(Error::Inconsistent(
            "verified record does not match create attempt",
        ));
    }
    if let (Some(first), Some(verified)) = (&chain.first_send, &chain.verified)
        && (first.attempt != verified.attempt || first.evidence != verified.evidence)
    {
        return Err(Error::Inconsistent(
            "first-send record does not match verified record",
        ));
    }
    Ok(chain)
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_record(store: &NativeChildStore, child: Uuid, suffix: &str, content: &str) -> Result<()> {
    debug_assert!((content.len() as u64) <= MAX_RECORD_BYTES);
    for _ in 0..32 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temporary = format!(".{child}.{suffix}.tmp-{}-{counter}", std::process::id());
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
        match nofollow::rename_noreplace(&store.dir, &temporary, &file_name(child, suffix)) {
            Ok(()) => {
                return nofollow::sync_dir(&store.dir).map_err(|_| Error::Io);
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

fn fresh_nonce() -> [u8; 32] {
    loop {
        let mut nonce = [0u8; 32];
        nonce[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        nonce[16..].copy_from_slice(Uuid::new_v4().as_bytes());
        if nonce != [0; 32] {
            return nonce;
        }
    }
}

impl NativeChildStore {
    /// Свежая reservation: запись создаётся один раз, повтор (даже с тем же
    /// рецептом) — конфликт. Вызывать можно только после выдачи права хабом.
    pub fn reserve(dir: &Path, child: Uuid, recipe_sha256: [u8; 32]) -> Result<Reservation> {
        validate_child(child)?;
        validate_digest(recipe_sha256, "recipe digest must be nonzero")?;
        let store = open_trusted(dir)?;
        let chain = load_chain(&store, child, recipe_sha256)?;
        if !chain.is_empty() {
            return Err(Error::Conflict);
        }
        let content = format!(
            "{VERSION}\nphase=reserved\nchild={child}\nrecipe={}\n",
            hex_encode(&recipe_sha256)
        );
        write_record(&store, child, RESERVE_SUFFIX, &content)?;
        Ok(Reservation {
            child,
            recipe_sha256,
            store,
        })
    }

    /// Переоткрытие существующей записи. Отсутствие записи — `Missing`:
    /// метод ничего не создаёт и права на создание не восстанавливает.
    pub fn open(dir: &Path, child: Uuid, recipe_sha256: [u8; 32]) -> Result<Reservation> {
        validate_child(child)?;
        validate_digest(recipe_sha256, "recipe digest must be nonzero")?;
        let store = open_trusted(dir)?;
        let reserve = read_record(
            &store,
            &file_name(child, RESERVE_SUFFIX),
            "reserve record is torn or malformed",
            |bytes| parse_reserve(bytes, child),
        )?;
        let Some(reserve) = reserve else {
            return Err(Error::Missing);
        };
        if reserve.recipe != recipe_sha256 {
            return Err(Error::Conflict);
        }
        load_chain(&store, child, recipe_sha256)?;
        Ok(Reservation {
            child,
            recipe_sha256,
            store,
        })
    }

    /// Только чтение состояния цепочки; никаких разрешений не выдаёт.
    pub fn inspect(dir: &Path, child: Uuid, recipe_sha256: [u8; 32]) -> Result<Inspection> {
        validate_child(child)?;
        validate_digest(recipe_sha256, "recipe digest must be nonzero")?;
        let store = open_trusted(dir)?;
        let chain = load_chain(&store, child, recipe_sha256)?;
        let phase = if let Some(first) = chain.first_send {
            Phase::FirstSend {
                attempt: first.attempt,
                evidence: first.evidence,
                binding: first.binding,
            }
        } else if let Some(verified) = chain.verified {
            Phase::Verified {
                attempt: verified.attempt,
                evidence: verified.evidence,
            }
        } else if let Some(create) = chain.create {
            Phase::Creating {
                attempt: create.attempt,
            }
        } else if chain.reserve.is_some() {
            Phase::Reserved
        } else {
            return Err(Error::Missing);
        };
        Ok(Inspection {
            child,
            recipe_sha256,
            phase,
        })
    }
}

impl Reservation {
    pub fn child(&self) -> Uuid {
        self.child
    }

    pub fn recipe_sha256(&self) -> [u8; 32] {
        self.recipe_sha256
    }

    /// Необратимо занять создание копии. Вызывать строго до любой мутации
    /// CLI: успешный возврат означает, что запись `c1` durable. Второй
    /// вызов (даже после потери ручки) — конфликт, а не новая попытка.
    pub fn begin_create(&self) -> Result<CreateHandle> {
        let chain = load_chain(&self.store, self.child, self.recipe_sha256)?;
        if chain.reserve.is_none() {
            return Err(Error::Missing);
        }
        if chain.create.is_some() || chain.verified.is_some() || chain.first_send.is_some() {
            return Err(Error::Conflict);
        }
        let nonce = fresh_nonce();
        let attempt: [u8; 32] = Sha256::digest(nonce).into();
        let content = format!(
            "{VERSION}\nphase=creating\nchild={}\nrecipe={}\nattempt={}\n",
            self.child,
            hex_encode(&self.recipe_sha256),
            hex_encode(&attempt),
        );
        write_record(&self.store, self.child, CREATE_SUFFIX, &content)?;
        Ok(CreateHandle {
            store: Arc::clone(&self.store),
            child: self.child,
            recipe_sha256: self.recipe_sha256,
            nonce,
            consumed: AtomicBool::new(false),
        })
    }

    /// Восстановить описание подтверждённой копии по записям после
    /// переоткрытия. Само по себе разрешение не даёт: его выдаёт только
    /// успешная запись `begin_first_send`.
    pub fn load_verified(&self) -> Result<VerifiedChild> {
        let chain = load_chain(&self.store, self.child, self.recipe_sha256)?;
        let (Some(create), Some(verified)) = (chain.create, chain.verified) else {
            return Err(Error::Missing);
        };
        Ok(VerifiedChild {
            child: self.child,
            recipe_sha256: self.recipe_sha256,
            evidence_sha256: verified.evidence,
            attempt: create.attempt,
            store: Arc::clone(&self.store),
        })
    }
}

impl CreateHandle {
    /// Подтвердить созданную копию digest-ом evidence. Ручка одноразовая:
    /// первый вызов с валидным evidence потребляет её до записи `v1`, так
    /// что повтор и гонка двух писателей не могут оба подтвердить копию.
    pub fn verify(&self, evidence_sha256: [u8; 32]) -> Result<VerifiedChild> {
        validate_digest(evidence_sha256, "evidence digest must be nonzero")?;
        if self.consumed.swap(true, Ordering::AcqRel) {
            return Err(Error::HandleConsumed);
        }
        let attempt: [u8; 32] = Sha256::digest(self.nonce).into();
        let chain = load_chain(&self.store, self.child, self.recipe_sha256)?;
        if chain.reserve.is_none() || chain.create.is_none() {
            return Err(Error::Missing);
        }
        if chain.create.as_ref().is_some_and(|c| c.attempt != attempt) {
            return Err(Error::Inconsistent("handle does not match create attempt"));
        }
        if chain.verified.is_some() || chain.first_send.is_some() {
            return Err(Error::Conflict);
        }
        let content = format!(
            "{VERSION}\nphase=verified\nchild={}\nrecipe={}\nattempt={}\nevidence={}\n",
            self.child,
            hex_encode(&self.recipe_sha256),
            hex_encode(&attempt),
            hex_encode(&evidence_sha256),
        );
        write_record(&self.store, self.child, VERIFIED_SUFFIX, &content)?;
        Ok(VerifiedChild {
            child: self.child,
            recipe_sha256: self.recipe_sha256,
            evidence_sha256,
            attempt,
            store: Arc::clone(&self.store),
        })
    }
}

impl VerifiedChild {
    pub fn child(&self) -> Uuid {
        self.child
    }

    pub fn recipe_sha256(&self) -> [u8; 32] {
        self.recipe_sha256
    }

    pub fn evidence_sha256(&self) -> [u8; 32] {
        self.evidence_sha256
    }

    /// Durable отметка перед первой передачей. Permit возвращается только
    /// после успешной no-clobber записи `f1`; повтор с той же или другой
    /// привязкой — конфликт, а не второе разрешение.
    pub fn begin_first_send(&self, binding: FirstSendBinding) -> Result<FirstSendPermit> {
        validate_binding(&binding)?;
        let chain = load_chain(&self.store, self.child, self.recipe_sha256)?;
        let Some(verified) = chain.verified else {
            return Err(Error::Missing);
        };
        if verified.attempt != self.attempt || verified.evidence != self.evidence_sha256 {
            return Err(Error::Inconsistent(
                "verified record does not match this child",
            ));
        }
        if chain.first_send.is_some() {
            return Err(Error::Conflict);
        }
        let content = format!(
            "{VERSION}\nphase=first-send\nchild={}\nrecipe={}\nattempt={}\nevidence={}\ncommand={}\ndispatch={}\nexecution={}\ngeneration={}\npayload={}\n",
            self.child,
            hex_encode(&self.recipe_sha256),
            hex_encode(&self.attempt),
            hex_encode(&self.evidence_sha256),
            binding.command,
            binding.dispatch_attempt,
            binding.execution,
            binding.generation,
            hex_encode(&binding.payload_sha256),
        );
        write_record(&self.store, self.child, FIRST_SEND_SUFFIX, &content)?;
        Ok(FirstSendPermit {
            child: self.child,
            recipe_sha256: self.recipe_sha256,
            binding,
        })
    }
}

impl FirstSendPermit {
    pub fn child(&self) -> Uuid {
        self.child
    }

    pub fn recipe_sha256(&self) -> [u8; 32] {
        self.recipe_sha256
    }

    pub fn binding(&self) -> &FirstSendBinding {
        &self.binding
    }

    /// Единственное потребление разрешения: будущая передача забирает
    /// привязку этим вызовом, и разрешение после этого не существует.
    /// Повторную выдачу после потери permit локально не восстановить.
    pub fn into_binding(self) -> FirstSendBinding {
        self.binding
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{self, OpenOptions},
        io::Write,
        os::unix::{fs::DirBuilderExt, fs::OpenOptionsExt, fs::PermissionsExt},
        path::PathBuf,
        sync::Barrier,
    };

    const RECIPE: [u8; 32] = [7; 32];
    const EVIDENCE: [u8; 32] = [9; 32];
    const PAYLOAD: [u8; 32] = [3; 32];

    fn child(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn binding() -> FirstSendBinding {
        FirstSendBinding {
            command: child(0x1001),
            dispatch_attempt: 2,
            execution: child(0x2002),
            generation: 1,
            payload_sha256: PAYLOAD,
        }
    }

    fn trusted_dir() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("ledger");
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        (root, dir)
    }

    fn verified(dir: &Path, id: Uuid) -> VerifiedChild {
        let reservation = NativeChildStore::reserve(dir, id, RECIPE).unwrap();
        let handle = reservation.begin_create().unwrap();
        handle.verify(EVIDENCE).unwrap()
    }

    #[test]
    fn happy_path_reserve_create_verify_first_send_and_reopen_each_phase() {
        let (_root, dir) = trusted_dir();
        let id = child(1);
        let reservation = NativeChildStore::reserve(&dir, id, RECIPE).unwrap();
        assert_eq!(
            NativeChildStore::inspect(&dir, id, RECIPE).unwrap().phase,
            Phase::Reserved
        );
        let handle = reservation.begin_create().unwrap();
        let creating = NativeChildStore::inspect(&dir, id, RECIPE).unwrap();
        assert!(matches!(creating.phase, Phase::Creating { .. }));
        let child_verified = handle.verify(EVIDENCE).unwrap();
        assert_eq!(child_verified.evidence_sha256(), EVIDENCE);
        assert!(matches!(
            NativeChildStore::inspect(&dir, id, RECIPE).unwrap().phase,
            Phase::Verified { .. }
        ));
        // Переоткрытие после подтверждённой копии не даёт нового разрешения
        // само по себе, но позволяет продолжить цепочку строго по записям.
        let reopened = NativeChildStore::open(&dir, id, RECIPE).unwrap();
        let reloaded = reopened.load_verified().unwrap();
        let permit = reloaded.begin_first_send(binding()).unwrap();
        assert_eq!(permit.binding(), &binding());
        assert!(matches!(
            NativeChildStore::inspect(&dir, id, RECIPE).unwrap().phase,
            Phase::FirstSend { .. }
        ));
        assert_eq!(permit.into_binding(), binding());
        let _ = child_verified;
    }

    #[test]
    fn reopen_missing_never_creates_and_reserve_conflicts_on_repeat_and_new_recipe() {
        let (_root, dir) = trusted_dir();
        let id = child(2);
        assert_eq!(
            NativeChildStore::open(&dir, id, RECIPE).unwrap_err(),
            Error::Missing
        );
        assert!(!dir.join(file_name(id, "r1")).exists());
        NativeChildStore::reserve(&dir, id, RECIPE).unwrap();
        assert_eq!(
            NativeChildStore::reserve(&dir, id, RECIPE).unwrap_err(),
            Error::Conflict
        );
        assert_eq!(
            NativeChildStore::reserve(&dir, id, [8; 32]).unwrap_err(),
            Error::Conflict
        );
        assert_eq!(
            NativeChildStore::open(&dir, id, [8; 32]).unwrap_err(),
            Error::Conflict
        );
    }

    #[test]
    fn out_of_range_counters_are_rejected_without_burning_the_attempt() {
        let (_root, dir) = trusted_dir();
        let v = verified(&dir, child(21));
        for bad in [
            FirstSendBinding {
                dispatch_attempt: u64::from(u32::try_from(i32::MAX).unwrap()) + 1,
                ..binding()
            },
            FirstSendBinding {
                generation: u64::try_from(i64::MAX).unwrap() + 1,
                ..binding()
            },
            FirstSendBinding {
                dispatch_attempt: u64::MAX,
                ..binding()
            },
            FirstSendBinding {
                generation: u64::MAX,
                ..binding()
            },
        ] {
            assert!(
                matches!(v.begin_first_send(bad).unwrap_err(), Error::InvalidInput(_)),
                "out-of-range counter must be rejected before any durable record"
            );
        }
        // Отказ ввода не сжигает попытку: валидная привязка проходит.
        assert!(matches!(
            NativeChildStore::inspect(&dir, child(21), RECIPE)
                .unwrap()
                .phase,
            Phase::Verified { .. }
        ));
        let v = verified(&dir, child(22));
        let _ = v
            .begin_first_send(FirstSendBinding {
                dispatch_attempt: u64::from(u32::try_from(i32::MAX).unwrap()),
                generation: u64::try_from(i64::MAX).unwrap(),
                ..binding()
            })
            .unwrap();
    }

    #[test]
    fn corrupted_first_send_record_with_impossible_counters_never_reissues() {
        let (_root, dir) = trusted_dir();
        for (id, from, to) in [
            (child(23), "dispatch=2\n", "dispatch=3000000000\n"),
            (
                child(24),
                "generation=1\n",
                "generation=9999999999999999999\n",
            ),
        ] {
            let v = verified(&dir, id);
            let _permit = v.begin_first_send(binding()).unwrap();
            let path = dir.join(file_name(id, "f1"));
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains(from), "record fixture: {text}");
            fs::write(&path, text.replacen(from, to, 1)).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(matches!(
                NativeChildStore::inspect(&dir, id, RECIPE).unwrap_err(),
                Error::Inconsistent(_)
            ));
            // Переоткрытие той же цепочки тоже неработоспособно: permit
            // через load_verified/begin_first_send получить неоткуда.
            assert!(matches!(
                NativeChildStore::open(&dir, id, RECIPE).unwrap_err(),
                Error::Inconsistent(_)
            ));
        }
    }

    #[test]
    fn dropped_permit_cannot_be_reissued_after_reopen() {
        let (_root, dir) = trusted_dir();
        let id = child(25);
        let v = verified(&dir, id);
        {
            let _permit = v.begin_first_send(binding()).unwrap();
        }
        let reopened = NativeChildStore::open(&dir, id, RECIPE).unwrap();
        assert_eq!(
            reopened
                .load_verified()
                .unwrap()
                .begin_first_send(binding())
                .unwrap_err(),
            Error::Conflict
        );
    }

    #[test]
    fn concurrent_reserve_exactly_one_wins() {
        let (_root, dir) = trusted_dir();
        let id = child(3);
        let barrier = Barrier::new(8);
        let results: Vec<_> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                let barrier = &barrier;
                let dir = &dir;
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    NativeChildStore::reserve(dir, id, RECIPE)
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(
            results
                .iter()
                .filter(|r| r.is_err())
                .all(|r| r.as_ref().unwrap_err() == &Error::Conflict)
        );
    }

    #[test]
    fn repeated_begin_create_conflicts_even_identical_and_lost_handle_cannot_recreate() {
        let (_root, dir) = trusted_dir();
        let id = child(4);
        let reservation = NativeChildStore::reserve(&dir, id, RECIPE).unwrap();
        let handle = reservation.begin_create().unwrap();
        assert_eq!(reservation.begin_create().unwrap_err(), Error::Conflict);
        drop(handle);
        // Потерянный ответ после durable-перехода: создать заново нельзя.
        let reopened = NativeChildStore::open(&dir, id, RECIPE).unwrap();
        assert_eq!(reopened.begin_create().unwrap_err(), Error::Conflict);
        assert!(matches!(
            NativeChildStore::inspect(&dir, id, RECIPE).unwrap().phase,
            Phase::Creating { .. }
        ));
        assert_eq!(reopened.load_verified().unwrap_err(), Error::Missing);
    }

    #[test]
    fn concurrent_begin_create_exactly_one_wins() {
        let (_root, dir) = trusted_dir();
        let id = child(5);
        let reservation = NativeChildStore::reserve(&dir, id, RECIPE).unwrap();
        let barrier = Barrier::new(8);
        let results: Vec<_> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                let barrier = &barrier;
                let reservation = &reservation;
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    reservation.begin_create()
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    }

    #[test]
    fn verify_is_bound_to_one_handle_and_cannot_replay() {
        let (_root, dir) = trusted_dir();
        let a = child(6);
        let b = child(7);
        let ra = NativeChildStore::reserve(&dir, a, RECIPE).unwrap();
        let rb = NativeChildStore::reserve(&dir, b, RECIPE).unwrap();
        let ha = ra.begin_create().unwrap();
        let hb = rb.begin_create().unwrap();
        let va = ha.verify(EVIDENCE).unwrap();
        assert_eq!(va.child(), a);
        assert_eq!(ha.verify(EVIDENCE).unwrap_err(), Error::HandleConsumed);
        // Ручка другой копии не подтверждает первую и работает только со своей.
        let vb = hb.verify([11; 32]).unwrap();
        assert_eq!(vb.child(), b);
        assert_eq!(vb.evidence_sha256(), [11; 32]);
        assert_eq!(hb.verify(EVIDENCE).unwrap_err(), Error::HandleConsumed);
    }

    #[test]
    fn zero_evidence_is_rejected_without_consuming_the_attempt() {
        let (_root, dir) = trusted_dir();
        let id = child(8);
        let reservation = NativeChildStore::reserve(&dir, id, RECIPE).unwrap();
        let handle = reservation.begin_create().unwrap();
        assert_eq!(
            handle.verify([0; 32]).unwrap_err(),
            Error::InvalidInput("evidence digest must be nonzero")
        );
        handle.verify(EVIDENCE).unwrap();
    }

    #[test]
    fn concurrent_verify_exactly_one_wins() {
        let (_root, dir) = trusted_dir();
        let id = child(9);
        let reservation = NativeChildStore::reserve(&dir, id, RECIPE).unwrap();
        let handle = reservation.begin_create().unwrap();
        let barrier = Barrier::new(8);
        let results: Vec<_> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                let barrier = &barrier;
                let handle = &handle;
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    handle.verify(EVIDENCE)
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    }

    #[test]
    fn first_send_only_after_verified_and_only_once_even_identical() {
        let (_root, dir) = trusted_dir();
        let id = child(10);
        let reservation = NativeChildStore::reserve(&dir, id, RECIPE).unwrap();
        reservation.begin_create().unwrap();
        // До подтверждённой копии permit получить неоткуда: ручки нет.
        assert_eq!(reservation.load_verified().unwrap_err(), Error::Missing);
        let v = verified(&dir, child(11));
        let permit = v.begin_first_send(binding()).unwrap();
        assert_eq!(permit.child(), child(11));
        assert_eq!(v.begin_first_send(binding()).unwrap_err(), Error::Conflict);
        let mut other = binding();
        other.execution = child(0x9999);
        assert_eq!(v.begin_first_send(other).unwrap_err(), Error::Conflict);
        let reopened = NativeChildStore::open(&dir, child(11), RECIPE).unwrap();
        assert_eq!(
            reopened
                .load_verified()
                .unwrap()
                .begin_first_send(binding())
                .unwrap_err(),
            Error::Conflict
        );
    }

    #[test]
    fn invalid_bindings_and_identifiers_are_rejected() {
        let (_root, dir) = trusted_dir();
        assert_eq!(
            NativeChildStore::reserve(&dir, Uuid::nil(), RECIPE).unwrap_err(),
            Error::InvalidInput("child uuid must be nonzero")
        );
        assert_eq!(
            NativeChildStore::reserve(&dir, child(12), [0; 32]).unwrap_err(),
            Error::InvalidInput("recipe digest must be nonzero")
        );
        let v = verified(&dir, child(13));
        for bad in [
            FirstSendBinding {
                command: Uuid::nil(),
                ..binding()
            },
            FirstSendBinding {
                dispatch_attempt: 0,
                ..binding()
            },
            FirstSendBinding {
                execution: Uuid::nil(),
                ..binding()
            },
            FirstSendBinding {
                generation: 0,
                ..binding()
            },
            FirstSendBinding {
                payload_sha256: [0; 32],
                ..binding()
            },
        ] {
            assert!(matches!(
                v.begin_first_send(bad).unwrap_err(),
                Error::InvalidInput(_)
            ));
        }
        // Все отказы ввода не продвинули цепочку.
        assert!(matches!(
            NativeChildStore::inspect(&dir, child(13), RECIPE)
                .unwrap()
                .phase,
            Phase::Verified { .. }
        ));
    }

    #[test]
    fn torn_and_orphan_records_never_authorize() {
        let (_root, dir) = trusted_dir();
        let id = child(14);
        let path = dir.join(file_name(id, "r1"));
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        file.write_all(b"native-child-v1\nphase=reserved\n")
            .unwrap();
        drop(file);
        assert_eq!(
            NativeChildStore::open(&dir, id, RECIPE).unwrap_err(),
            Error::Inconsistent("reserve record is torn or malformed")
        );
        assert_eq!(
            NativeChildStore::reserve(&dir, id, RECIPE).unwrap_err(),
            Error::Inconsistent("reserve record is torn or malformed")
        );
        // Осиротевшая поздняя фаза без предыдущих записей — не основание.
        let orphan = child(15);
        let vpath = dir.join(file_name(orphan, "v1"));
        assert!(fs::write(&vpath, b"x").is_ok());
        fs::set_permissions(&vpath, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            NativeChildStore::open(&dir, orphan, RECIPE).unwrap_err(),
            Error::Missing
        );
        assert!(matches!(
            NativeChildStore::inspect(&dir, orphan, RECIPE).unwrap_err(),
            Error::Inconsistent(_)
        ));
    }

    #[test]
    fn untrusted_directory_forms_are_rejected() {
        let (_root, dir) = trusted_dir();
        let id = child(16);
        // Относительный путь.
        assert_eq!(
            NativeChildStore::reserve(Path::new("ledger"), id, RECIPE).unwrap_err(),
            Error::InvalidInput("directory must be absolute")
        );
        // Ссылка вместо каталога и путь с `..`.
        let link = _root.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert_eq!(
            NativeChildStore::reserve(&link, id, RECIPE).unwrap_err(),
            Error::UntrustedDirectory
        );
        assert_eq!(
            NativeChildStore::reserve(&dir.join("..").join("ledger"), id, RECIPE).unwrap_err(),
            Error::UntrustedDirectory
        );
        // Несуществующий каталог не создаётся.
        let absent = _root.path().join("absent");
        assert_eq!(
            NativeChildStore::reserve(&absent, id, RECIPE).unwrap_err(),
            Error::UntrustedDirectory
        );
        assert!(!absent.exists());
        // Режим шире 0700.
        let wide = _root.path().join("wide");
        fs::DirBuilder::new().mode(0o755).create(&wide).unwrap();
        assert_eq!(
            NativeChildStore::reserve(&wide, id, RECIPE).unwrap_err(),
            Error::UntrustedDirectory
        );
    }

    #[test]
    fn linked_fifo_and_loose_record_files_are_rejected() {
        let (_root, dir) = trusted_dir();
        let id = child(17);
        let reservation = NativeChildStore::reserve(&dir, id, RECIPE).unwrap();
        reservation.begin_create().unwrap();
        let reserve_path = dir.join(file_name(id, "r1"));
        let hard = dir.join("hardlink");
        fs::hard_link(&reserve_path, &hard).unwrap();
        assert!(matches!(
            NativeChildStore::inspect(&dir, id, RECIPE).unwrap_err(),
            Error::Inconsistent(_)
        ));
        fs::remove_file(&hard).unwrap();
        fs::set_permissions(&reserve_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            NativeChildStore::inspect(&dir, id, RECIPE).unwrap_err(),
            Error::Inconsistent(_)
        ));
        fs::set_permissions(&reserve_path, fs::Permissions::from_mode(0o600)).unwrap();
        // FIFO на месте записи не должен блокировать чтение.
        let fifo_id = child(18);
        let fifo_path = dir.join(file_name(fifo_id, "r1"));
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(matches!(
            NativeChildStore::inspect(&dir, fifo_id, RECIPE).unwrap_err(),
            Error::Inconsistent(_)
        ));
        // Ссылка на месте записи.
        let link_id = child(19);
        std::os::unix::fs::symlink(dir.join("whatever"), dir.join(file_name(link_id, "r1")))
            .unwrap();
        assert!(matches!(
            NativeChildStore::inspect(&dir, link_id, RECIPE).unwrap_err(),
            Error::Inconsistent(_)
        ));
    }

    #[test]
    fn concurrent_first_send_exactly_one_wins() {
        let (_root, dir) = trusted_dir();
        let v = verified(&dir, child(20));
        let barrier = Barrier::new(8);
        let results: Vec<_> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                let barrier = &barrier;
                let v = &v;
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    v.begin_first_send(binding())
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(
            results
                .iter()
                .filter(|r| r.is_err())
                .all(|r| r.as_ref().unwrap_err() == &Error::Conflict)
        );
    }
}
