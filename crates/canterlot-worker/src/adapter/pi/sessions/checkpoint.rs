//! Проверенный снимок сессии Pi: чистая проверка байтов журнала без запуска Pi.
//! Доверенные ожидания (id/cwd, лист, курсор, якорь, отпечаток) даёт вызывающий:
//! байты сами по себе активную границу и покой процесса не доказывают.
//!
//! Применение следующим этапом: издатель на покое хода вызывает
//! [`validate_settled_snapshot`] или [`derive_prefix_before`], а [`verify_snapshot_again`]
//! и [`verify_prefix_again`] — повторно на тех же байтах копии перед публикацией.
//! Только после повторной проверки издатель копирует файл и запускает ребёнка:
//! для полного снимка — `--fork <снимок>`, для среза — RPC `fork` с
//! `anchor_entry_id` из [`PrefixCut`], затем сверяет заголовок и лист ребёнка до
//! первого ввода. Этот модуль файловых операций, RPC и рекламы возможностей не делает.
//!
//! Отказ без доказательства: неверная версия заголовка, сжатие и прочие типы
//! записей, не текстовые блоки (инструменты, карты, размышления), пустой текст
//! пользователя или ассистента, незавершённые пары пользователь/ассистент,
//! несколько цепочек, разрыв родительских связей, чужой лист, неоднозначный
//! курсор. Разрешённые доброкачественные записи — только `model_change` и
//! `thinking_level_change` с их полями, плюс системное сообщение строго до
//! первого ввода; прочие поля метаданных ассистента не проверяются, но
//! `stopReason: "stop"` обязателен явно, а `errorMessage` допустим только
//! отсутствующим, null или пустой строкой. Подписанный текст Responses
//! (`textSignature` v1 в текстовом блоке ассистента) допустим только у
//! Responses-api и только с фазой `final_answer` или без неё; у прочих ролей
//! подпись запрещена. Системное сообщение Pi 1.10.0 может нести строго
//! типизированные `sections` (имя секции -> строка или null).
//!
//! Пределы применяются до разбора лишнего: число строк считается по переводам
//! строк до десериализации, строки разбираются по одной, идентификаторы
//! ограничены 128 байтами без управляющих символов и пробелов. Курсор покоя
//! обязан стоять вне открытой пары; метаданные преамбулы допустимы.
//! [`derive_prefix_before`] выводит исторический срез (поздний суффикс допустим),
//! а [`resolve_anchor_at_settle`] дополнительно требует ровно одного
//! пользователя после курсора до доказанного листа.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt;

/// Предел размера журнала снимка: больше — отказ, не усечение.
pub const MAX_CHECKPOINT_BYTES: usize = 4 * 1024 * 1024;
/// Предел числа записей после заголовка.
pub const MAX_CHECKPOINT_ENTRIES: usize = 4096;
/// Единственная поддерживаемая версия заголовка Pi 1.10.0.
pub const SUPPORTED_HEADER_VERSION: u64 = 3;
/// Предел идентификатора: Pi пишет короткие hex id и UUID сессии.
const MAX_ID_BYTES: usize = 128;
/// Предел подписи текста Responses: v1-объект с коротким id и фазой.
const MAX_TEXT_SIGNATURE_BYTES: usize = 512;
/// Предел числа секций системного сообщения Pi 1.10.0.
const MAX_SYSTEM_SECTIONS: usize = 64;
/// Responses-api из общего pi-ai кода, пишущие `textSignature` v1.
const RESPONSES_APIS: [&str; 3] = [
    "openai-responses",
    "azure-openai-responses",
    "openai-codex-responses",
];

/// SHA-256 точного текста пользовательского ввода: конкатенация текстовых блоков.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UserInputFingerprint(pub [u8; 32]);

/// Отпечаток именно переданного текста; сверка идёт по записи якоря, не поиском по тексту.
pub fn user_input_fingerprint(text: &str) -> UserInputFingerprint {
    UserInputFingerprint(digest_of(text.as_bytes()))
}

fn valid_id(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_ID_BYTES
        && text
            .chars()
            .all(|ch| !ch.is_control() && !ch.is_whitespace())
}

fn digest_of(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Курсор добавления до целевого хода, захваченный на предыдущем покое.
/// `FirstInput` — явная первая граница: предыдущего покоя не было.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppendCursor<'a> {
    FirstInput,
    After(&'a str),
}

/// Доверенные ожидания к снимку: заголовок и текущий лист.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotExpectation<'a> {
    pub session_id: &'a str,
    pub cwd: &'a str,
    pub leaf_id: &'a str,
}

/// Известный вызывающему якорь: запись пользователя, её родитель и отпечаток ввода.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserAnchor<'a> {
    pub entry_id: &'a str,
    pub parent_id: Option<&'a str>,
    pub fingerprint: UserInputFingerprint,
}

/// Проверенный полный снимок завершённого хода.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettledSnapshot {
    pub session_id: String,
    pub cwd: String,
    pub leaf_id: String,
    pub entry_count: usize,
    pub pair_count: usize,
    pub byte_len: usize,
    pub sha256: [u8; 32],
}

/// Исключающий префикс строго до якоря: заголовок и записи до якоря в исходных байтах.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrefixCut {
    pub session_id: String,
    pub cwd: String,
    pub leaf_id: String,
    pub anchor_entry_id: String,
    pub anchor_parent_id: Option<String>,
    pub prefix_leaf_id: Option<String>,
    pub prefix_entry_count: usize,
    pub prefix_pair_count: usize,
    pub prefix_byte_len: usize,
    pub prefix_sha256: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckpointError {
    EmptyInput,
    OversizedInput,
    TooManyEntries,
    MalformedLine,
    BadHeader,
    UnsupportedHeaderVersion,
    SessionMismatch,
    CwdMismatch,
    MissingEntryId,
    DuplicateEntryId,
    ChainBroken,
    LeafMismatch,
    UnsupportedEntryType,
    UnsupportedRole,
    MisplacedSystemMessage,
    NotTextOnly,
    AssistantNotStopped,
    BlankMessageText,
    IncompletePair,
    AnchorNotFound,
    AnchorNotUser,
    AnchorParentMismatch,
    AnchorFingerprintMismatch,
    CursorNotFound,
    CursorAfterAnchor,
    CursorInsideOpenPair,
    DoubleCandidateAfterCursor,
    DigestMismatch,
    CutMismatch,
}

impl fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::EmptyInput => "pi checkpoint input is empty",
            Self::OversizedInput => "pi checkpoint input exceeds the byte limit",
            Self::TooManyEntries => "pi checkpoint input exceeds the entry limit",
            Self::MalformedLine => "pi checkpoint line is malformed",
            Self::BadHeader => "pi checkpoint header is malformed",
            Self::UnsupportedHeaderVersion => "pi checkpoint header version is unsupported",
            Self::SessionMismatch => "pi checkpoint session id does not match the expected id",
            Self::CwdMismatch => "pi checkpoint cwd does not match the expected cwd",
            Self::MissingEntryId => "pi checkpoint entry id is missing",
            Self::DuplicateEntryId => "pi checkpoint entry id is duplicated",
            Self::ChainBroken => "pi checkpoint entries do not form one append-order chain",
            Self::LeafMismatch => "pi checkpoint leaf does not match the expected leaf",
            Self::UnsupportedEntryType => "pi checkpoint entry type is unsupported",
            Self::UnsupportedRole => "pi checkpoint message role is unsupported",
            Self::MisplacedSystemMessage => "pi checkpoint system message is out of place",
            Self::NotTextOnly => "pi checkpoint message is not text-only",
            Self::AssistantNotStopped => "pi checkpoint assistant turn did not stop cleanly",
            Self::BlankMessageText => "pi checkpoint message text is blank",
            Self::IncompletePair => "pi checkpoint message pairs are incomplete",
            Self::AnchorNotFound => "pi checkpoint anchor entry is not found",
            Self::AnchorNotUser => "pi checkpoint anchor entry is not a user message",
            Self::AnchorParentMismatch => "pi checkpoint anchor parent does not match",
            Self::AnchorFingerprintMismatch => "pi checkpoint anchor fingerprint does not match",
            Self::CursorNotFound => "pi checkpoint append cursor is not found",
            Self::CursorAfterAnchor => "pi checkpoint append cursor is not before the anchor",
            Self::CursorInsideOpenPair => {
                "pi checkpoint append cursor is inside an open message pair"
            }
            Self::DoubleCandidateAfterCursor => {
                "pi checkpoint has another user candidate after the append cursor"
            }
            Self::DigestMismatch => "pi checkpoint digest does not match",
            Self::CutMismatch => "pi checkpoint cut does not match",
        })
    }
}

impl std::error::Error for CheckpointError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryKind {
    User(UserInputFingerprint),
    Assistant,
    System,
    Benign,
}

struct ParsedEntry {
    start: usize,
    id: String,
    parent_id: Option<String>,
    kind: EntryKind,
}

struct ParsedSnapshot {
    session_id: String,
    cwd: String,
    leaf_id: String,
    entries: Vec<ParsedEntry>,
    pair_count: usize,
}

fn object_of(value: &Value) -> Result<&Map<String, Value>, CheckpointError> {
    value.as_object().ok_or(CheckpointError::MalformedLine)
}

fn non_empty_str<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    error: CheckpointError,
) -> Result<&'a str, CheckpointError> {
    let text = map
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or(error)?;
    Ok(text)
}

fn check_keys(
    map: &Map<String, Value>,
    allowed: &[&str],
    error: CheckpointError,
) -> Result<(), CheckpointError> {
    if map.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(error);
    }
    Ok(())
}

/// Присутствующая фаза разбирается как строка: явный null не сливается
/// с отсутствующим полем, а отклоняется ошибкой разбора.
fn deserialize_present_phase<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    String::deserialize(deserializer).map(Some)
}

/// Строгая форма подписи текста Pi 1.10.0: только `v`, `id` и необязательная
/// `phase`; derive отклоняет неизвестные и дублирующиеся поля.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TextSignatureV1 {
    v: u64,
    id: String,
    #[serde(default, deserialize_with = "deserialize_present_phase")]
    phase: Option<String>,
}

/// Подпись обязана быть компактным v1-объектом с валидным id; фаза — только
/// `final_answer` или отсутствует (промежуточный `commentary` — отказ).
fn validate_text_signature(value: &Value) -> Result<(), CheckpointError> {
    use serde::Deserialize as _;
    let signature = value.as_str().ok_or(CheckpointError::NotTextOnly)?;
    // Энкодер пишет литеральный объект без пробелов: массив и ведущий
    // пробел derive пропустил бы, но строгая форма их не предусматривает.
    if !signature.starts_with('{') || signature.len() > MAX_TEXT_SIGNATURE_BYTES {
        return Err(CheckpointError::NotTextOnly);
    }
    let mut deserializer = serde_json::Deserializer::from_str(signature);
    let parsed = TextSignatureV1::deserialize(&mut deserializer)
        .map_err(|_| CheckpointError::NotTextOnly)?;
    deserializer
        .end()
        .map_err(|_| CheckpointError::NotTextOnly)?;
    if parsed.v != 1 || !valid_id(&parsed.id) {
        return Err(CheckpointError::NotTextOnly);
    }
    match parsed.phase.as_deref() {
        None | Some("final_answer") => Ok(()),
        Some(_) => Err(CheckpointError::NotTextOnly),
    }
}

/// Имя секции системного промпта Pi: `^[a-z][a-z0-9_-]*$` в жёстких границах.
fn valid_section_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase())
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
}

/// `sections` системного сообщения: объект «имя секции -> строка или null».
fn validate_system_sections(value: &Value) -> Result<(), CheckpointError> {
    let sections = value.as_object().ok_or(CheckpointError::MalformedLine)?;
    if sections.is_empty() || sections.len() > MAX_SYSTEM_SECTIONS {
        return Err(CheckpointError::MalformedLine);
    }
    for (name, section) in sections {
        if !valid_section_name(name) {
            return Err(CheckpointError::MalformedLine);
        }
        match section {
            Value::String(_) | Value::Null => {}
            _ => return Err(CheckpointError::MalformedLine),
        }
    }
    Ok(())
}

/// Текст из строки или текстовых блоков; любой иной вид содержимого — отказ.
/// Подпись текста разрешена вызывающим только ассистенту Responses-api.
fn text_of_content(
    content: &Value,
    allow_string: bool,
    allow_signature: bool,
) -> Result<String, CheckpointError> {
    if allow_string && let Some(text) = content.as_str() {
        return Ok(text.to_owned());
    }
    let blocks = content.as_array().ok_or(CheckpointError::NotTextOnly)?;
    if blocks.is_empty() {
        return Err(CheckpointError::NotTextOnly);
    }
    let mut text = String::new();
    for block in blocks {
        let block = block.as_object().ok_or(CheckpointError::NotTextOnly)?;
        if allow_signature {
            check_keys(
                block,
                &["type", "text", "textSignature"],
                CheckpointError::NotTextOnly,
            )?;
            if let Some(signature) = block.get("textSignature") {
                validate_text_signature(signature)?;
            }
        } else {
            check_keys(block, &["type", "text"], CheckpointError::NotTextOnly)?;
        }
        if block.get("type").and_then(Value::as_str) != Some("text") {
            return Err(CheckpointError::NotTextOnly);
        }
        let part = block
            .get("text")
            .and_then(Value::as_str)
            .ok_or(CheckpointError::NotTextOnly)?;
        text.push_str(part);
    }
    Ok(text)
}

fn check_header(
    header: &Value,
    expected: &SnapshotExpectation<'_>,
) -> Result<(String, String), CheckpointError> {
    let map = object_of(header)?;
    check_keys(
        map,
        &["type", "version", "id", "timestamp", "cwd", "parentSession"],
        CheckpointError::BadHeader,
    )?;
    if map.get("type").and_then(Value::as_str) != Some("session") {
        return Err(CheckpointError::BadHeader);
    }
    let version = map
        .get("version")
        .and_then(Value::as_u64)
        .ok_or(CheckpointError::BadHeader)?;
    if version != SUPPORTED_HEADER_VERSION {
        return Err(CheckpointError::UnsupportedHeaderVersion);
    }
    let session_id = non_empty_str(map, "id", CheckpointError::BadHeader)?;
    if !valid_id(session_id) {
        return Err(CheckpointError::BadHeader);
    }
    if session_id != expected.session_id {
        return Err(CheckpointError::SessionMismatch);
    }
    let cwd = non_empty_str(map, "cwd", CheckpointError::BadHeader)?;
    if cwd != expected.cwd {
        return Err(CheckpointError::CwdMismatch);
    }
    non_empty_str(map, "timestamp", CheckpointError::BadHeader)?;
    if map.contains_key("parentSession") {
        non_empty_str(map, "parentSession", CheckpointError::BadHeader)?;
    }
    if expected.session_id.is_empty() || expected.cwd.is_empty() {
        return Err(CheckpointError::BadHeader);
    }
    Ok((session_id.to_owned(), cwd.to_owned()))
}

fn message_kind(entry: &Map<String, Value>) -> Result<EntryKind, CheckpointError> {
    check_keys(
        entry,
        &["type", "id", "parentId", "timestamp", "message"],
        CheckpointError::MalformedLine,
    )?;
    let message = entry.get("message").ok_or(CheckpointError::MalformedLine)?;
    let message = object_of(message)?;
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .ok_or(CheckpointError::UnsupportedRole)?;
    let content = message
        .get("content")
        .ok_or(CheckpointError::MalformedLine)?;
    match role {
        "user" => {
            check_keys(
                message,
                &["role", "content", "timestamp"],
                CheckpointError::MalformedLine,
            )?;
            let text = text_of_content(content, true, false)?;
            if text.trim().is_empty() {
                return Err(CheckpointError::BlankMessageText);
            }
            Ok(EntryKind::User(UserInputFingerprint(digest_of(
                text.as_bytes(),
            ))))
        }
        "system" => {
            check_keys(
                message,
                &["role", "content", "timestamp", "sections"],
                CheckpointError::MalformedLine,
            )?;
            if let Some(sections) = message.get("sections") {
                validate_system_sections(sections)?;
            }
            text_of_content(content, true, false)?;
            Ok(EntryKind::System)
        }
        "assistant" => {
            for forbidden in ["toolCalls", "tool_calls", "images"] {
                if message.contains_key(forbidden) {
                    return Err(CheckpointError::NotTextOnly);
                }
            }
            // Подпись текста пишет только общий Responses-код pi-ai: без
            // подтверждённого Responses-api она не может быть легитимной.
            let allow_signature = matches!(message.get("api").and_then(Value::as_str), Some(api) if RESPONSES_APIS.contains(&api));
            let text = text_of_content(content, false, allow_signature)?;
            if text.trim().is_empty() {
                return Err(CheckpointError::BlankMessageText);
            }
            // Pi 1.10.0 всегда пишет stopReason: явный "stop" обязателен.
            if message.get("stopReason").and_then(Value::as_str) != Some("stop") {
                return Err(CheckpointError::AssistantNotStopped);
            }
            match message.get("errorMessage") {
                None | Some(Value::Null) => {}
                Some(Value::String(error)) if error.is_empty() => {}
                Some(_) => return Err(CheckpointError::AssistantNotStopped),
            }
            Ok(EntryKind::Assistant)
        }
        _ => Err(CheckpointError::UnsupportedRole),
    }
}

fn parse_snapshot(
    bytes: &[u8],
    expected: &SnapshotExpectation<'_>,
) -> Result<ParsedSnapshot, CheckpointError> {
    if bytes.is_empty() {
        return Err(CheckpointError::EmptyInput);
    }
    if bytes.len() > MAX_CHECKPOINT_BYTES {
        return Err(CheckpointError::OversizedInput);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| CheckpointError::MalformedLine)?;
    if !text.ends_with('\n') {
        return Err(CheckpointError::MalformedLine);
    }
    // Предел записей проверяем подсчётом переводов строк до разбора:
    // жадный журнал не должен превращаться в огромный массив объектов.
    let line_count = text
        .as_bytes()
        .iter()
        .filter(|byte| **byte == b'\n')
        .count();
    if line_count - 1 > MAX_CHECKPOINT_ENTRIES {
        return Err(CheckpointError::TooManyEntries);
    }

    // Строки разбираем по одной и сразу сворачиваем в запись: сырые значения не копим.
    let mut session_cwd: Option<(String, String)> = None;
    let mut entries: Vec<ParsedEntry> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut offset = 0usize;
    for chunk in text.split_inclusive('\n') {
        let start = offset;
        offset += chunk.len();
        let line = chunk.strip_suffix('\n').unwrap_or(chunk);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            return Err(CheckpointError::MalformedLine);
        }
        if session_cwd.is_none() {
            let value: Value =
                serde_json::from_str(line).map_err(|_| CheckpointError::MalformedLine)?;
            if !value.is_object() {
                return Err(CheckpointError::MalformedLine);
            }
            session_cwd = Some(check_header(&value, expected)?);
            continue;
        }
        if entries.len() >= MAX_CHECKPOINT_ENTRIES {
            return Err(CheckpointError::TooManyEntries);
        }
        let raw: Value = serde_json::from_str(line).map_err(|_| CheckpointError::MalformedLine)?;
        let map = object_of(&raw)?;
        let entry_type = map
            .get("type")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .ok_or(CheckpointError::MalformedLine)?;
        let id_text = non_empty_str(map, "id", CheckpointError::MissingEntryId)?;
        if !valid_id(id_text) {
            return Err(CheckpointError::MalformedLine);
        }
        let id = id_text.to_owned();
        non_empty_str(map, "timestamp", CheckpointError::MalformedLine)?;
        if !map.contains_key("parentId") {
            return Err(CheckpointError::MalformedLine);
        }
        let parent_id = match map.get("parentId") {
            Some(Value::Null) => None,
            Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
            _ => return Err(CheckpointError::MalformedLine),
        };
        if !seen.insert(id.clone()) {
            return Err(CheckpointError::DuplicateEntryId);
        }
        // Одна цепочка в порядке добавления: родитель — ровно предыдущая запись.
        let expected_parent = entries.last().map(|entry: &ParsedEntry| entry.id.as_str());
        if parent_id.as_deref() != expected_parent {
            return Err(CheckpointError::ChainBroken);
        }
        let kind = match entry_type {
            "message" => message_kind(map)?,
            "model_change" => {
                check_keys(
                    map,
                    &["type", "id", "parentId", "timestamp", "provider", "modelId"],
                    CheckpointError::MalformedLine,
                )?;
                non_empty_str(map, "provider", CheckpointError::MalformedLine)?;
                non_empty_str(map, "modelId", CheckpointError::MalformedLine)?;
                EntryKind::Benign
            }
            "thinking_level_change" => {
                check_keys(
                    map,
                    &["type", "id", "parentId", "timestamp", "thinkingLevel"],
                    CheckpointError::MalformedLine,
                )?;
                non_empty_str(map, "thinkingLevel", CheckpointError::MalformedLine)?;
                EntryKind::Benign
            }
            _ => return Err(CheckpointError::UnsupportedEntryType),
        };
        entries.push(ParsedEntry {
            start,
            id,
            parent_id,
            kind,
        });
    }
    let (session_id, cwd) = session_cwd.ok_or(CheckpointError::MalformedLine)?;

    if entries.is_empty() {
        return Err(CheckpointError::IncompletePair);
    }
    let leaf_id = entries[entries.len() - 1].id.clone();
    if leaf_id != expected.leaf_id {
        return Err(CheckpointError::LeafMismatch);
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Phase {
        Preamble,
        OpenUser,
        ClosedPair,
    }
    let mut phase = Phase::Preamble;
    let mut pair_count = 0usize;
    for entry in &entries {
        match entry.kind {
            EntryKind::Benign => {}
            EntryKind::System => {
                if phase != Phase::Preamble {
                    return Err(CheckpointError::MisplacedSystemMessage);
                }
            }
            EntryKind::User(_) => {
                if phase == Phase::OpenUser {
                    return Err(CheckpointError::IncompletePair);
                }
                phase = Phase::OpenUser;
            }
            EntryKind::Assistant => {
                if phase != Phase::OpenUser {
                    return Err(CheckpointError::IncompletePair);
                }
                pair_count += 1;
                phase = Phase::ClosedPair;
            }
        }
    }
    if phase == Phase::OpenUser || pair_count == 0 {
        return Err(CheckpointError::IncompletePair);
    }

    Ok(ParsedSnapshot {
        session_id,
        cwd,
        leaf_id,
        entries,
        pair_count,
    })
}

/// Проверить снимок завершённого хода: одна активная цепочка, только текст, пары завершены.
/// Полный снимок тем самым годен как контрольная точка бокового хода.
pub fn validate_settled_snapshot(
    bytes: &[u8],
    expected: &SnapshotExpectation<'_>,
) -> Result<SettledSnapshot, CheckpointError> {
    let parsed = parse_snapshot(bytes, expected)?;
    Ok(SettledSnapshot {
        session_id: parsed.session_id,
        cwd: parsed.cwd,
        leaf_id: parsed.leaf_id,
        entry_count: parsed.entries.len(),
        pair_count: parsed.pair_count,
        byte_len: bytes.len(),
        sha256: digest_of(bytes),
    })
}

/// Вывести исключающий префикс до якоря из проверенного снимка.
/// Исторический срез: завершённый суффикс после якоря на результат не влияет.
pub fn derive_prefix_before(
    bytes: &[u8],
    expected: &SnapshotExpectation<'_>,
    cursor: AppendCursor<'_>,
    anchor: &UserAnchor<'_>,
) -> Result<PrefixCut, CheckpointError> {
    derive_cut(bytes, expected, cursor, anchor, false)
}

fn derive_cut(
    bytes: &[u8],
    expected: &SnapshotExpectation<'_>,
    cursor: AppendCursor<'_>,
    anchor: &UserAnchor<'_>,
    at_settle: bool,
) -> Result<PrefixCut, CheckpointError> {
    let parsed = parse_snapshot(bytes, expected)?;
    let anchor_index = parsed
        .entries
        .iter()
        .position(|entry| entry.id == anchor.entry_id)
        .ok_or(CheckpointError::AnchorNotFound)?;
    let anchor_entry = &parsed.entries[anchor_index];
    let fingerprint = match anchor_entry.kind {
        EntryKind::User(fingerprint) => fingerprint,
        _ => return Err(CheckpointError::AnchorNotUser),
    };
    if anchor_entry.parent_id.as_deref() != anchor.parent_id {
        return Err(CheckpointError::AnchorParentMismatch);
    }
    if fingerprint != anchor.fingerprint {
        return Err(CheckpointError::AnchorFingerprintMismatch);
    }
    let cursor_index = match cursor {
        AppendCursor::FirstInput => {
            let has_earlier_user = parsed.entries[..anchor_index]
                .iter()
                .any(|entry| matches!(entry.kind, EntryKind::User(_)));
            if has_earlier_user {
                return Err(CheckpointError::DoubleCandidateAfterCursor);
            }
            None
        }
        AppendCursor::After(cursor_id) => {
            let cursor_index = parsed
                .entries
                .iter()
                .position(|entry| entry.id == cursor_id)
                .ok_or(CheckpointError::CursorNotFound)?;
            if cursor_index >= anchor_index {
                return Err(CheckpointError::CursorAfterAnchor);
            }
            // Курсор покоя не может стоять внутри открытой пары: доброкачественные
            // записи преамбулы допустимы, а между пользователем и ассистентом — нет.
            let mut pair_open = false;
            for entry in &parsed.entries[..=cursor_index] {
                match entry.kind {
                    EntryKind::User(_) => pair_open = true,
                    EntryKind::Assistant => pair_open = false,
                    EntryKind::Benign | EntryKind::System => {}
                }
            }
            if pair_open {
                return Err(CheckpointError::CursorInsideOpenPair);
            }
            let has_other_user = parsed.entries[cursor_index + 1..anchor_index]
                .iter()
                .any(|entry| matches!(entry.kind, EntryKind::User(_)));
            if has_other_user {
                return Err(CheckpointError::DoubleCandidateAfterCursor);
            }
            Some(cursor_index)
        }
    };
    if at_settle {
        // В момент покоя якорь — единственный пользователь после курсора до листа.
        let users_after_cursor = match cursor_index {
            None => parsed
                .entries
                .iter()
                .filter(|entry| matches!(entry.kind, EntryKind::User(_)))
                .count(),
            Some(index) => parsed.entries[index + 1..]
                .iter()
                .filter(|entry| matches!(entry.kind, EntryKind::User(_)))
                .count(),
        };
        if users_after_cursor != 1 {
            return Err(CheckpointError::DoubleCandidateAfterCursor);
        }
    }

    let prefix_entry_count = anchor_index;
    let prefix_pair_count = parsed.entries[..anchor_index]
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::User(_)))
        .count();
    let prefix_byte_len = anchor_entry.start;
    Ok(PrefixCut {
        session_id: parsed.session_id,
        cwd: parsed.cwd,
        leaf_id: parsed.leaf_id,
        anchor_entry_id: anchor_entry.id.clone(),
        anchor_parent_id: anchor_entry.parent_id.clone(),
        prefix_leaf_id: anchor_entry.parent_id.clone(),
        prefix_entry_count,
        prefix_pair_count,
        prefix_byte_len,
        prefix_sha256: digest_of(&bytes[..prefix_byte_len]),
    })
}

/// Разрешить якорь в момент покоя: после доверенного курсора до доказанного листа
/// ровно один пользователь, и это якорь. Исторический срез с поздним суффиксом
/// остаётся у [`derive_prefix_before`].
pub fn resolve_anchor_at_settle(
    bytes: &[u8],
    expected: &SnapshotExpectation<'_>,
    cursor: AppendCursor<'_>,
    anchor: &UserAnchor<'_>,
) -> Result<PrefixCut, CheckpointError> {
    derive_cut(bytes, expected, cursor, anchor, true)
}

/// Издатель повторно проверяет снимок этими байтами сразу перед публикацией и запуском.
pub fn verify_snapshot_again(
    bytes: &[u8],
    snapshot: &SettledSnapshot,
) -> Result<(), CheckpointError> {
    let expected = SnapshotExpectation {
        session_id: &snapshot.session_id,
        cwd: &snapshot.cwd,
        leaf_id: &snapshot.leaf_id,
    };
    let revalidated = validate_settled_snapshot(bytes, &expected)?;
    if revalidated.sha256 != snapshot.sha256 {
        return Err(CheckpointError::DigestMismatch);
    }
    if revalidated != *snapshot {
        return Err(CheckpointError::CutMismatch);
    }
    Ok(())
}

/// Повторно вывести префикс и сверить все поля с ранее выведенным срезом.
pub fn verify_prefix_again(
    bytes: &[u8],
    expected: &SnapshotExpectation<'_>,
    cursor: AppendCursor<'_>,
    anchor: &UserAnchor<'_>,
    cut: &PrefixCut,
) -> Result<(), CheckpointError> {
    let rederived = derive_prefix_before(bytes, expected, cursor, anchor)?;
    if rederived.prefix_sha256 != cut.prefix_sha256 {
        return Err(CheckpointError::DigestMismatch);
    }
    if rederived != *cut {
        return Err(CheckpointError::CutMismatch);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    const SID: &str = "00000000-0000-0000-0000-000000000001";
    const CWD: &str = "/srv/pi-test/project";

    fn digest_of(bytes: &[u8]) -> [u8; 32] {
        let digest = Sha256::digest(bytes);
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }

    fn header_line() -> String {
        json!({
            "type": "session",
            "version": 3,
            "id": SID,
            "timestamp": "2026-12-02T05:47:05.674Z",
            "cwd": CWD,
        })
        .to_string()
    }

    fn parent(value: Option<&str>) -> Value {
        match value {
            Some(id) => json!(id),
            None => Value::Null,
        }
    }

    fn model_change(id: &str, parent_id: Option<&str>) -> String {
        json!({
            "type": "model_change", "id": id, "parentId": parent(parent_id),
            "timestamp": "2026-12-02T05:47:05.674Z",
            "provider": "fake-provider", "modelId": "fake-model",
        })
        .to_string()
    }

    fn thinking_change(id: &str, parent_id: Option<&str>) -> String {
        json!({
            "type": "thinking_level_change", "id": id, "parentId": parent(parent_id),
            "timestamp": "2026-12-02T05:47:05.674Z", "thinkingLevel": "high",
        })
        .to_string()
    }

    fn user(id: &str, parent_id: Option<&str>, text: &str) -> String {
        json!({
            "type": "message", "id": id, "parentId": parent(parent_id),
            "timestamp": "2026-12-02T05:47:05.674Z",
            "message": {"role": "user", "content": [{"type": "text", "text": text}]},
        })
        .to_string()
    }

    fn system_msg(id: &str, parent_id: Option<&str>, text: &str) -> String {
        json!({
            "type": "message", "id": id, "parentId": parent(parent_id),
            "timestamp": "2026-12-02T05:47:05.674Z",
            "message": {"role": "system", "content": [{"type": "text", "text": text}]},
        })
        .to_string()
    }

    fn assistant(id: &str, parent_id: Option<&str>, text: &str) -> String {
        assistant_stop(id, parent_id, text, "stop")
    }

    fn assistant_stop(id: &str, parent_id: Option<&str>, text: &str, stop: &str) -> String {
        json!({
            "type": "message", "id": id, "parentId": parent(parent_id),
            "timestamp": "2026-12-02T05:47:06.674Z",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": text}],
                "api": "openai-completions", "provider": "fake-provider",
                "model": "fake-model", "stopReason": stop,
            },
        })
        .to_string()
    }

    fn assistant_terminal(text: &str, stop: Option<&str>, error: Option<Value>) -> String {
        let mut message = json!({
            "role": "assistant",
            "content": [{"type": "text", "text": text}],
            "api": "openai-completions", "provider": "fake-provider",
            "model": "fake-model",
        });
        if let Some(stop) = stop {
            message["stopReason"] = json!(stop);
        }
        if let Some(error) = error {
            message["errorMessage"] = error;
        }
        json!({
            "type": "message", "id": "a1", "parentId": "u1",
            "timestamp": "2026-12-02T05:47:06.674Z",
            "message": message,
        })
        .to_string()
    }

    fn signature_v1(id: &str, phase: Option<&str>) -> String {
        let mut value = json!({"v": 1, "id": id});
        if let Some(phase) = phase {
            value["phase"] = json!(phase);
        }
        value.to_string()
    }

    fn assistant_signed(
        id: &str,
        parent_id: Option<&str>,
        text: &str,
        api: &str,
        signature: Value,
    ) -> String {
        json!({
            "type": "message", "id": id, "parentId": parent(parent_id),
            "timestamp": "2026-12-02T05:47:06.674Z",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": text, "textSignature": signature}],
                "api": api, "provider": "fake-provider",
                "model": "fake-model", "stopReason": "stop",
                "timestamp": 1760000001000i64,
            },
        })
        .to_string()
    }

    fn assistant_responses(
        id: &str,
        parent_id: Option<&str>,
        text: &str,
        msg_id: &str,
        phase: Option<&str>,
    ) -> String {
        assistant_signed(
            id,
            parent_id,
            text,
            "openai-responses",
            json!(signature_v1(msg_id, phase)),
        )
    }

    fn system_msg_sections(id: &str, parent_id: Option<&str>) -> String {
        json!({
            "type": "message", "id": id, "parentId": parent(parent_id),
            "timestamp": "2026-12-02T05:47:05.674Z",
            "message": {
                "role": "system", "content": "",
                "sections": {
                    "preamble": "system prompt",
                    "tools": "<tools>\n(none)\n</tools>",
                    "rules": "<rules>\n- Be concise\n</rules>",
                    "docs": "<docs>\nPi documentation\n</docs>",
                    "model": "<model>\nYou are powered by the model fake-model (provider: fake-provider).\n</model>",
                    "cwd": "<cwd>\n/srv/pi-test/project\n</cwd>",
                },
                "timestamp": 1760000000000i64,
            },
        })
        .to_string()
    }

    fn responses_two_turn_lines() -> Vec<String> {
        vec![
            header_line(),
            model_change("m1", None),
            thinking_change("t1", Some("m1")),
            system_msg_sections("s1", Some("t1")),
            user("u1", Some("s1"), "alpha"),
            assistant_responses(
                "a1",
                Some("u1"),
                "answer alpha",
                "msg_fixture1",
                Some("final_answer"),
            ),
            user("u2", Some("a1"), "beta"),
            assistant_responses("a2", Some("u2"), "answer beta", "msg_fixture2", None),
        ]
    }

    fn bytes_of(lines: &[String]) -> Vec<u8> {
        let mut text = lines.join("\n");
        text.push('\n');
        text.into_bytes()
    }

    /// Преамбула как в образцах с одной цепочкой, затем пара u1/a1.
    fn first_turn_lines() -> Vec<String> {
        vec![
            header_line(),
            model_change("m1", None),
            thinking_change("t1", Some("m1")),
            system_msg("s1", Some("t1"), "system prompt"),
            user("u1", Some("s1"), "alpha"),
            assistant("a1", Some("u1"), "answer alpha"),
        ]
    }

    fn expectation(leaf: &str) -> SnapshotExpectation<'_> {
        SnapshotExpectation {
            session_id: SID,
            cwd: CWD,
            leaf_id: leaf,
        }
    }

    fn anchor<'a>(id: &'a str, parent_id: Option<&'a str>, text: &str) -> UserAnchor<'a> {
        UserAnchor {
            entry_id: id,
            parent_id,
            fingerprint: user_input_fingerprint(text),
        }
    }

    #[test]
    fn settled_snapshot_validates_preamble_and_digest() {
        let bytes = bytes_of(&first_turn_lines());
        let snapshot = validate_settled_snapshot(&bytes, &expectation("a1")).unwrap();
        assert_eq!(snapshot.session_id, SID);
        assert_eq!(snapshot.cwd, CWD);
        assert_eq!(snapshot.leaf_id, "a1");
        assert_eq!(snapshot.entry_count, 5);
        assert_eq!(snapshot.pair_count, 1);
        assert_eq!(snapshot.byte_len, bytes.len());
        assert_eq!(snapshot.sha256, digest_of(&bytes));
        assert_eq!(verify_snapshot_again(&bytes, &snapshot), Ok(()));
        assert_ne!(
            user_input_fingerprint("alpha"),
            user_input_fingerprint("beta")
        );
    }

    #[test]
    fn prefix_before_first_input_is_empty_message_prefix() {
        // Без преамбулы: первый ввод — первая запись, префикс — только заголовок.
        let lines = vec![
            header_line(),
            user("u1", None, "alpha-secret-text"),
            assistant("a1", Some("u1"), "answer"),
        ];
        let bytes = bytes_of(&lines);
        let cut = derive_prefix_before(
            &bytes,
            &expectation("a1"),
            AppendCursor::FirstInput,
            &anchor("u1", None, "alpha-secret-text"),
        )
        .unwrap();
        assert_eq!(cut.prefix_entry_count, 0);
        assert_eq!(cut.prefix_pair_count, 0);
        assert_eq!(cut.prefix_leaf_id, None);
        assert_eq!(cut.anchor_parent_id, None);
        assert_eq!(cut.prefix_byte_len, lines[0].len() + 1);
        assert_eq!(
            cut.prefix_sha256,
            digest_of(format!("{}\n", lines[0]).as_bytes())
        );
    }

    #[test]
    fn prefix_before_first_input_with_preamble_has_no_pairs() {
        let bytes = bytes_of(&first_turn_lines());
        let cut = derive_prefix_before(
            &bytes,
            &expectation("a1"),
            AppendCursor::FirstInput,
            &anchor("u1", Some("s1"), "alpha"),
        )
        .unwrap();
        assert_eq!(cut.prefix_entry_count, 3);
        assert_eq!(cut.prefix_pair_count, 0);
        assert_eq!(cut.prefix_leaf_id.as_deref(), Some("s1"));
    }

    #[test]
    fn same_text_in_different_turns_is_cut_by_id_and_chain() {
        // A/B/A: одинаковый текст в разных ходах различается только id и цепочкой.
        let lines = vec![
            header_line(),
            user("u1", None, "same"),
            assistant("a1", Some("u1"), "first"),
            user("u2", Some("a1"), "same"),
            assistant("a2", Some("u2"), "second"),
            user("u3", Some("a2"), "same"),
            assistant("a3", Some("u3"), "third"),
        ];
        let bytes = bytes_of(&lines);

        let before_two = derive_prefix_before(
            &bytes,
            &expectation("a3"),
            AppendCursor::After("a1"),
            &anchor("u2", Some("a1"), "same"),
        )
        .unwrap();
        assert_eq!(before_two.prefix_pair_count, 1);
        assert_eq!(before_two.prefix_entry_count, 2);
        assert_eq!(before_two.prefix_leaf_id.as_deref(), Some("a1"));
        assert!(before_two.prefix_byte_len < bytes.len());

        let before_three = derive_prefix_before(
            &bytes,
            &expectation("a3"),
            AppendCursor::After("a2"),
            &anchor("u3", Some("a2"), "same"),
        )
        .unwrap();
        assert_eq!(before_three.prefix_pair_count, 2);
        assert_eq!(before_three.prefix_leaf_id.as_deref(), Some("a2"));
        assert_ne!(before_two.prefix_sha256, before_three.prefix_sha256);
        assert_eq!(
            verify_prefix_again(
                &bytes,
                &expectation("a3"),
                AppendCursor::After("a2"),
                &anchor("u3", Some("a2"), "same"),
                &before_three,
            ),
            Ok(())
        );
    }

    #[test]
    fn tampered_session_cwd_leaf_and_parent_are_rejected() {
        let bytes = bytes_of(&first_turn_lines());
        let wrong_session = SnapshotExpectation {
            session_id: "00000000-0000-0000-0000-000000000002",
            cwd: CWD,
            leaf_id: "a1",
        };
        assert_eq!(
            validate_settled_snapshot(&bytes, &wrong_session),
            Err(CheckpointError::SessionMismatch)
        );
        let wrong_cwd = SnapshotExpectation {
            session_id: SID,
            cwd: "/srv/pi-test/other",
            leaf_id: "a1",
        };
        assert_eq!(
            validate_settled_snapshot(&bytes, &wrong_cwd),
            Err(CheckpointError::CwdMismatch)
        );
        assert_eq!(
            validate_settled_snapshot(&bytes, &expectation("u1")),
            Err(CheckpointError::LeafMismatch)
        );
        assert_eq!(
            derive_prefix_before(
                &bytes,
                &expectation("a1"),
                AppendCursor::FirstInput,
                &anchor("u1", Some("m1"), "alpha"),
            ),
            Err(CheckpointError::AnchorParentMismatch)
        );

        // Подменённый родитель в середине цепочки рвёт единственную цепочку.
        let mut lines = first_turn_lines();
        lines[5] = assistant("a1", Some("s1"), "answer alpha");
        assert_eq!(
            validate_settled_snapshot(&bytes_of(&lines), &expectation("a1")),
            Err(CheckpointError::ChainBroken)
        );
    }

    #[test]
    fn tampered_bytes_fail_digest_reverification() {
        let bytes = bytes_of(&first_turn_lines());
        let snapshot = validate_settled_snapshot(&bytes, &expectation("a1")).unwrap();

        let mut tampered = first_turn_lines();
        tampered[5] = assistant("a1", Some("u1"), "answer alphX");
        assert_eq!(
            verify_snapshot_again(&bytes_of(&tampered), &snapshot),
            Err(CheckpointError::DigestMismatch)
        );

        let cut = derive_prefix_before(
            &bytes,
            &expectation("a1"),
            AppendCursor::FirstInput,
            &anchor("u1", Some("s1"), "alpha"),
        )
        .unwrap();
        let mut cut_tampered = cut.clone();
        cut_tampered.prefix_entry_count = 99;
        assert_eq!(
            verify_prefix_again(
                &bytes,
                &expectation("a1"),
                AppendCursor::FirstInput,
                &anchor("u1", Some("s1"), "alpha"),
                &cut_tampered,
            ),
            Err(CheckpointError::CutMismatch)
        );
        let mut prefix_tampered = first_turn_lines();
        prefix_tampered[1] = model_change("m1", None).replace("fake-model", "fake-modeX");
        assert_eq!(
            verify_prefix_again(
                &bytes_of(&prefix_tampered),
                &expectation("a1"),
                AppendCursor::FirstInput,
                &anchor("u1", Some("s1"), "alpha"),
                &cut,
            ),
            Err(CheckpointError::DigestMismatch)
        );
    }

    #[test]
    fn off_branch_anchor_is_refused_even_with_matching_fingerprint() {
        // Покинутая ветка: запись дописана после a1, но родитель — u1.
        let lines = vec![
            header_line(),
            user("u1", None, "same"),
            assistant("a1", Some("u1"), "answer"),
            user("ux", Some("u1"), "same"),
        ];
        let bytes = bytes_of(&lines);
        assert_eq!(
            derive_prefix_before(
                &bytes,
                &expectation("ux"),
                AppendCursor::After("a1"),
                &anchor("ux", Some("u1"), "same"),
            ),
            Err(CheckpointError::ChainBroken)
        );
    }

    #[test]
    fn unsound_user_mapping_is_rejected_without_leaking_text() {
        let lines = vec![
            header_line(),
            user("u1", None, "alpha-secret-text"),
            assistant("a1", Some("u1"), "answer"),
            user("u2", Some("a1"), "beta"),
            assistant("a2", Some("u2"), "answer two"),
            user("u3", Some("a2"), "gamma"),
            assistant("a3", Some("u3"), "answer three"),
        ];
        let bytes = bytes_of(&lines);
        let expected = expectation("a3");

        assert_eq!(
            derive_prefix_before(
                &bytes,
                &expected,
                AppendCursor::After("missing0"),
                &anchor("u2", Some("a1"), "beta"),
            ),
            Err(CheckpointError::CursorNotFound)
        );
        assert_eq!(
            derive_prefix_before(
                &bytes,
                &expected,
                AppendCursor::After("a2"),
                &anchor("u2", Some("a1"), "beta"),
            ),
            Err(CheckpointError::CursorAfterAnchor)
        );
        // Курсор после a1 при якоре u3: между курсором и якорем есть ещё u2.
        assert_eq!(
            derive_prefix_before(
                &bytes,
                &expected,
                AppendCursor::After("a1"),
                &anchor("u3", Some("a2"), "gamma"),
            ),
            Err(CheckpointError::DoubleCandidateAfterCursor)
        );
        assert_eq!(
            derive_prefix_before(
                &bytes,
                &expected,
                AppendCursor::FirstInput,
                &anchor("u2", Some("a1"), "beta"),
            ),
            Err(CheckpointError::DoubleCandidateAfterCursor)
        );
        assert_eq!(
            derive_prefix_before(
                &bytes,
                &expected,
                AppendCursor::After("a1"),
                &anchor("missing1", Some("a1"), "beta"),
            ),
            Err(CheckpointError::AnchorNotFound)
        );
        assert_eq!(
            derive_prefix_before(
                &bytes,
                &expected,
                AppendCursor::After("a1"),
                &anchor("a2", Some("u2"), "answer two"),
            ),
            Err(CheckpointError::AnchorNotUser)
        );
        let mismatch = derive_prefix_before(
            &bytes,
            &expected,
            AppendCursor::FirstInput,
            &anchor("u1", None, "different-text"),
        )
        .unwrap_err();
        assert_eq!(mismatch, CheckpointError::AnchorFingerprintMismatch);
        assert!(!mismatch.to_string().contains("alpha-secret-text"));
        assert!(!mismatch.to_string().contains("different-text"));
    }

    #[test]
    fn malformed_and_unsupported_entries_are_rejected() {
        let good = first_turn_lines();
        let case = |lines: Vec<String>, leaf: &str| {
            validate_settled_snapshot(&bytes_of(&lines), &expectation(leaf))
        };

        assert_eq!(
            validate_settled_snapshot(b"", &expectation("a1")),
            Err(CheckpointError::EmptyInput)
        );
        assert_eq!(
            validate_settled_snapshot(b"not json\n", &expectation("a1")),
            Err(CheckpointError::MalformedLine)
        );
        // Последняя запись без завершающего перевода строки — оборванная запись.
        let unterminated = bytes_of(&good)[..bytes_of(&good).len() - 1].to_vec();
        assert_eq!(
            validate_settled_snapshot(&unterminated, &expectation("a1")),
            Err(CheckpointError::MalformedLine)
        );

        let mut bad_header = good.clone();
        bad_header[0] = json!({
            "type": "session", "version": 2, "id": SID,
            "timestamp": "2026-12-02T05:47:05.674Z", "cwd": CWD,
        })
        .to_string();
        assert_eq!(
            case(bad_header, "a1"),
            Err(CheckpointError::UnsupportedHeaderVersion)
        );

        let mut missing_id = good.clone();
        missing_id[4] = json!({
            "type": "message", "parentId": "s1",
            "timestamp": "2026-12-02T05:47:05.674Z",
            "message": {"role": "user", "content": [{"type": "text", "text": "alpha"}]},
        })
        .to_string();
        assert_eq!(case(missing_id, "a1"), Err(CheckpointError::MissingEntryId));

        let mut duplicate = good.clone();
        duplicate[5] = assistant("u1", Some("u1"), "answer alpha");
        assert_eq!(
            case(duplicate, "u1"),
            Err(CheckpointError::DuplicateEntryId)
        );

        let mut compaction = good.clone();
        compaction[5] = json!({
            "type": "compaction", "id": "a1", "parentId": "u1",
            "timestamp": "2026-12-02T05:47:06.674Z", "summary": "old",
            "firstKeptEntryId": "u1",
        })
        .to_string();
        assert_eq!(
            case(compaction, "a1"),
            Err(CheckpointError::UnsupportedEntryType)
        );

        let mut mixed_user = good.clone();
        mixed_user[4] = json!({
            "type": "message", "id": "u1", "parentId": "s1",
            "timestamp": "2026-12-02T05:47:05.674Z",
            "message": {"role": "user", "content": [
                {"type": "text", "text": "alpha"},
                {"type": "image", "data": "AA==", "mimeType": "image/png"},
            ]},
        })
        .to_string();
        assert_eq!(case(mixed_user, "a1"), Err(CheckpointError::NotTextOnly));

        let mut tool_turn = good.clone();
        tool_turn[5] = json!({
            "type": "message", "id": "a1", "parentId": "u1",
            "timestamp": "2026-12-02T05:47:06.674Z",
            "message": {"role": "assistant", "content": [
                {"type": "toolCall", "id": "call1", "name": "read", "arguments": {}},
            ], "stopReason": "toolUse"},
        })
        .to_string();
        assert_eq!(case(tool_turn, "a1"), Err(CheckpointError::NotTextOnly));

        let mut aborted = good.clone();
        aborted[5] = assistant_stop("a1", Some("u1"), "answer alpha", "aborted");
        assert_eq!(
            case(aborted, "a1"),
            Err(CheckpointError::AssistantNotStopped)
        );

        let trailing_user = vec![
            header_line(),
            user("u1", None, "alpha"),
            assistant("a1", Some("u1"), "answer"),
            user("u2", Some("a1"), "beta"),
        ];
        assert_eq!(
            case(trailing_user, "u2"),
            Err(CheckpointError::IncompletePair)
        );

        let leading_assistant = vec![header_line(), assistant("a1", None, "answer")];
        assert_eq!(
            case(leading_assistant, "a1"),
            Err(CheckpointError::IncompletePair)
        );

        let late_system = vec![
            header_line(),
            user("u1", None, "alpha"),
            assistant("a1", Some("u1"), "answer"),
            system_msg("s2", Some("a1"), "late"),
            user("u2", Some("s2"), "beta"),
            assistant("a2", Some("u2"), "answer two"),
        ];
        assert_eq!(
            case(late_system, "a2"),
            Err(CheckpointError::MisplacedSystemMessage)
        );
    }

    #[test]
    fn oversized_history_is_rejected_without_truncation() {
        let huge = "x".repeat(MAX_CHECKPOINT_BYTES);
        let lines = vec![
            header_line(),
            user("u1", None, "alpha"),
            assistant("a1", Some("u1"), &huge),
        ];
        assert_eq!(
            validate_settled_snapshot(&bytes_of(&lines), &expectation("a1")),
            Err(CheckpointError::OversizedInput)
        );

        let mut lines = vec![header_line()];
        let mut previous: Option<String> = None;
        for index in 0..(MAX_CHECKPOINT_ENTRIES + 1) {
            let id = format!("m{index:05}");
            lines.push(model_change(&id, previous.as_deref()));
            previous = Some(id);
        }
        let leaf = previous.unwrap();
        assert_eq!(
            validate_settled_snapshot(&bytes_of(&lines), &expectation(&leaf)),
            Err(CheckpointError::TooManyEntries)
        );
    }

    #[test]
    fn blank_text_and_unproven_terminal_status_are_rejected() {
        let case = |assistant_line: String| {
            let mut lines = first_turn_lines();
            lines[5] = assistant_line;
            validate_settled_snapshot(&bytes_of(&lines), &expectation("a1"))
        };
        // Pi 1.10.0 всегда пишет stopReason: отсутствие — не доказанный покой.
        assert_eq!(
            case(assistant_terminal("answer alpha", None, None)),
            Err(CheckpointError::AssistantNotStopped)
        );
        assert_eq!(
            case(assistant_terminal(
                "answer alpha",
                Some("stop"),
                Some(json!("boom")),
            )),
            Err(CheckpointError::AssistantNotStopped)
        );
        assert_eq!(
            case(assistant_terminal(
                "answer alpha",
                Some("stop"),
                Some(json!(42)),
            )),
            Err(CheckpointError::AssistantNotStopped)
        );
        assert!(
            case(assistant_terminal(
                "answer alpha",
                Some("stop"),
                Some(json!("")),
            ))
            .is_ok()
        );
        assert!(
            case(assistant_terminal(
                "answer alpha",
                Some("stop"),
                Some(Value::Null),
            ))
            .is_ok()
        );
        assert_eq!(
            case(assistant_terminal("   ", Some("stop"), None)),
            Err(CheckpointError::BlankMessageText)
        );
        assert_eq!(
            case(assistant_terminal("", Some("stop"), None)),
            Err(CheckpointError::BlankMessageText)
        );

        for blank in ["", "  \t "] {
            let lines = vec![
                header_line(),
                user("u1", None, blank),
                assistant("a1", Some("u1"), "answer"),
            ];
            assert_eq!(
                validate_settled_snapshot(&bytes_of(&lines), &expectation("a1")),
                Err(CheckpointError::BlankMessageText)
            );
        }
    }

    #[test]
    fn entry_cap_is_enforced_before_deserializing_later_lines() {
        // Битый хвост за пределом: предел срабатывает раньше его разбора.
        let mut text = format!("{}\n", header_line());
        for _ in 0..MAX_CHECKPOINT_ENTRIES {
            text.push_str("{}\n");
        }
        text.push_str("not json\n");
        assert_eq!(
            validate_settled_snapshot(text.as_bytes(), &expectation("a1")),
            Err(CheckpointError::TooManyEntries)
        );
    }

    #[test]
    fn entry_ids_with_whitespace_control_or_excess_size_are_rejected() {
        for bad_id in ["bad id", "bad\u{0001}id", &"x".repeat(129)] {
            let lines = vec![
                header_line(),
                user(bad_id, None, "alpha"),
                assistant("a1", Some(bad_id), "answer"),
            ];
            assert_eq!(
                validate_settled_snapshot(&bytes_of(&lines), &expectation("a1")),
                Err(CheckpointError::MalformedLine),
                "id case must be rejected"
            );
        }
        let ok_id = "x".repeat(128);
        let lines = vec![
            header_line(),
            user(&ok_id, None, "alpha"),
            assistant("a1", Some(&ok_id), "answer"),
        ];
        assert!(validate_settled_snapshot(&bytes_of(&lines), &expectation("a1")).is_ok());
    }

    #[test]
    fn cursor_inside_open_pair_is_rejected_but_preamble_cursor_is_allowed() {
        let lines = vec![
            header_line(),
            user("u1", None, "alpha"),
            assistant("a1", Some("u1"), "answer"),
            user("u2", Some("a1"), "beta"),
            assistant("a2", Some("u2"), "answer two"),
        ];
        let bytes = bytes_of(&lines);
        assert_eq!(
            derive_prefix_before(
                &bytes,
                &expectation("a2"),
                AppendCursor::After("u1"),
                &anchor("u2", Some("a1"), "beta"),
            ),
            Err(CheckpointError::CursorInsideOpenPair)
        );

        // Доброкачественная запись между пользователем и ассистентом — всё ещё открытая пара.
        let lines = vec![
            header_line(),
            user("u1", None, "alpha"),
            model_change("mx", Some("u1")),
            assistant("a1", Some("mx"), "answer"),
            user("u2", Some("a1"), "beta"),
            assistant("a2", Some("u2"), "answer two"),
        ];
        let bytes = bytes_of(&lines);
        assert_eq!(
            derive_prefix_before(
                &bytes,
                &expectation("a2"),
                AppendCursor::After("mx"),
                &anchor("u2", Some("a1"), "beta"),
            ),
            Err(CheckpointError::CursorInsideOpenPair)
        );

        // Метаданные преамбулы до первого ввода — законный курсор покоя.
        let bytes = bytes_of(&first_turn_lines());
        for cursor in ["t1", "s1"] {
            let cut = derive_prefix_before(
                &bytes,
                &expectation("a1"),
                AppendCursor::After(cursor),
                &anchor("u1", Some("s1"), "alpha"),
            )
            .unwrap();
            assert_eq!(cut.prefix_pair_count, 0);
            assert_eq!(cut.prefix_entry_count, 3);
        }
    }

    #[test]
    fn settle_resolution_requires_single_user_after_cursor() {
        let lines = vec![
            header_line(),
            user("u1", None, "same"),
            assistant("a1", Some("u1"), "first"),
            user("u2", Some("a1"), "same"),
            assistant("a2", Some("u2"), "second"),
            user("u3", Some("a2"), "same"),
            assistant("a3", Some("u3"), "third"),
        ];
        let bytes = bytes_of(&lines);

        // Исторический срез до u2 при уже завершённом суффиксе остаётся доступным.
        assert!(
            derive_prefix_before(
                &bytes,
                &expectation("a3"),
                AppendCursor::After("a1"),
                &anchor("u2", Some("a1"), "same"),
            )
            .is_ok()
        );
        // В момент покоя после курсора обязан быть ровно один пользователь: якорь.
        assert_eq!(
            resolve_anchor_at_settle(
                &bytes,
                &expectation("a3"),
                AppendCursor::After("a1"),
                &anchor("u2", Some("a1"), "same"),
            ),
            Err(CheckpointError::DoubleCandidateAfterCursor)
        );
        let cut = resolve_anchor_at_settle(
            &bytes,
            &expectation("a3"),
            AppendCursor::After("a2"),
            &anchor("u3", Some("a2"), "same"),
        )
        .unwrap();
        assert_eq!(cut.prefix_pair_count, 2);
        assert_eq!(
            resolve_anchor_at_settle(
                &bytes,
                &expectation("a3"),
                AppendCursor::FirstInput,
                &anchor("u1", None, "same"),
            ),
            Err(CheckpointError::DoubleCandidateAfterCursor)
        );

        let single = bytes_of(&first_turn_lines());
        let cut = resolve_anchor_at_settle(
            &single,
            &expectation("a1"),
            AppendCursor::FirstInput,
            &anchor("u1", Some("s1"), "alpha"),
        )
        .unwrap();
        assert_eq!(cut.prefix_pair_count, 0);
    }

    #[test]
    fn responses_signed_two_turn_snapshot_prefix_and_digest() {
        // Реалистичная форма Pi 1.10.0 (probe): системные sections, подписанный
        // text с final_answer в первом ходе и без phase во втором.
        let lines = responses_two_turn_lines();
        let bytes = bytes_of(&lines);
        let snapshot = validate_settled_snapshot(&bytes, &expectation("a2")).unwrap();
        assert_eq!(snapshot.pair_count, 2);
        assert_eq!(snapshot.entry_count, 7);
        assert_eq!(snapshot.sha256, digest_of(&bytes));
        assert_eq!(verify_snapshot_again(&bytes, &snapshot), Ok(()));

        let cut = derive_prefix_before(
            &bytes,
            &expectation("a2"),
            AppendCursor::After("a1"),
            &anchor("u2", Some("a1"), "beta"),
        )
        .unwrap();
        assert_eq!(cut.prefix_pair_count, 1);
        assert_eq!(cut.prefix_leaf_id.as_deref(), Some("a1"));
        assert_eq!(
            verify_prefix_again(
                &bytes,
                &expectation("a2"),
                AppendCursor::After("a1"),
                &anchor("u2", Some("a1"), "beta"),
                &cut,
            ),
            Ok(())
        );
        let settled = resolve_anchor_at_settle(
            &bytes,
            &expectation("a2"),
            AppendCursor::After("a1"),
            &anchor("u2", Some("a1"), "beta"),
        )
        .unwrap();
        assert_eq!(settled.prefix_pair_count, 1);

        // Изменённая подпись за пределами префикса ломает дайджест снимка.
        let mut tampered_leaf = lines.clone();
        tampered_leaf[7] =
            assistant_responses("a2", Some("u2"), "answer beta", "msg_fixtureX", None);
        assert_eq!(
            verify_snapshot_again(&bytes_of(&tampered_leaf), &snapshot),
            Err(CheckpointError::DigestMismatch)
        );
        // Изменённая подпись внутри префикса ломает дайджест среза.
        let mut tampered_prefix = lines.clone();
        tampered_prefix[5] = assistant_responses(
            "a1",
            Some("u1"),
            "answer alpha",
            "msg_fixtureX",
            Some("final_answer"),
        );
        assert_eq!(
            verify_prefix_again(
                &bytes_of(&tampered_prefix),
                &expectation("a2"),
                AppendCursor::After("a1"),
                &anchor("u2", Some("a1"), "beta"),
                &cut,
            ),
            Err(CheckpointError::DigestMismatch)
        );
    }

    #[test]
    fn responses_signature_is_strictly_validated() {
        let case = |assistant_line: String| {
            let lines = vec![header_line(), user("u1", None, "alpha"), assistant_line];
            validate_settled_snapshot(&bytes_of(&lines), &expectation("a1"))
        };
        let signed = |api: &str, signature: Value| {
            assistant_signed("a1", Some("u1"), "answer", api, signature)
        };

        // Все три Responses-api из общего pi-ai кода пишут эту подпись.
        for api in [
            "openai-responses",
            "azure-openai-responses",
            "openai-codex-responses",
        ] {
            assert!(
                case(signed(
                    api,
                    json!(signature_v1("msg_fixture1", Some("final_answer")))
                ))
                .is_ok(),
                "api must accept a valid signature: {api}"
            );
            assert!(
                case(signed(api, json!(signature_v1("msg_fixture1", None)))).is_ok(),
                "api must accept a signature without phase: {api}"
            );
        }

        let rejected: Vec<Value> = vec![
            // commentary и прочие фазы — не финальный ответ.
            json!(signature_v1("msg_fixture1", Some("commentary"))),
            json!(signature_v1("msg_fixture1", Some("analysis"))),
            json!(signature_v1("msg_fixture1", Some(""))),
            // Неизвестная версия и лишние поля.
            json!(json!({"v": 2, "id": "msg_fixture1"}).to_string()),
            json!(json!({"v": 1, "id": "msg_fixture1", "extra": true}).to_string()),
            json!(json!({"v": "1", "id": "msg_fixture1"}).to_string()),
            json!(json!({"id": "msg_fixture1"}).to_string()),
            // Недопустимые идентификаторы.
            json!(signature_v1("", None)),
            json!(signature_v1("bad id", None)),
            json!(signature_v1(&"x".repeat(129), None)),
            json!(json!({"v": 1, "id": "bad\u{0001}id"}).to_string()),
            // Дублирующееся поле внутри подписи.
            json!("{\"v\":1,\"v\":1,\"id\":\"msg_fixture1\"}"),
            // Легаси-строка без версии и битый JSON.
            json!("msg_fixture1"),
            json!("{"),
            json!("not json"),
            // Подпись обязана быть строкой.
            json!(42),
            json!(null),
            // Сериализованный массив derive принял бы за struct: нужен литерал-объект.
            json!(json!([1, "msg_a", "final_answer"]).to_string()),
            // Пробел перед объектом: энкодер пишет компактный JSON без него.
            json!(format!(" {}", signature_v1("msg_a", Some("final_answer")))),
            // Явный null вместо отсутствующей фазы — не та же форма.
            json!(json!({"v": 1, "id": "msg_a", "phase": null}).to_string()),
        ];
        for signature in rejected {
            assert_eq!(
                case(signed("openai-responses", signature.clone())),
                Err(CheckpointError::NotTextOnly),
                "signature must be rejected: {signature}"
            );
        }

        // Подпись допустима только у Responses-api ассистента.
        for api in ["openai-completions", "anthropic-messages", ""] {
            assert_eq!(
                case(signed(api, json!(signature_v1("msg_fixture1", None)))),
                Err(CheckpointError::NotTextOnly),
                "non-responses api must reject signature: {api}"
            );
        }
        let missing_api = json!({
            "type": "message", "id": "a1", "parentId": "u1",
            "timestamp": "2026-12-02T05:47:06.674Z",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "answer",
                             "textSignature": signature_v1("msg_fixture1", None)}],
                "stopReason": "stop",
            },
        })
        .to_string();
        assert_eq!(case(missing_api), Err(CheckpointError::NotTextOnly));
    }

    #[test]
    fn signature_on_user_or_system_is_rejected() {
        let signature = signature_v1("msg_fixture1", Some("final_answer"));
        let signed_block = json!({"type": "text", "text": "alpha", "textSignature": signature});

        let user_signed = vec![
            header_line(),
            json!({
                "type": "message", "id": "u1", "parentId": null,
                "timestamp": "2026-12-02T05:47:05.674Z",
                "message": {"role": "user", "content": [signed_block.clone()]},
            })
            .to_string(),
            assistant("a1", Some("u1"), "answer"),
        ];
        assert_eq!(
            validate_settled_snapshot(&bytes_of(&user_signed), &expectation("a1")),
            Err(CheckpointError::NotTextOnly)
        );

        let system_signed = vec![
            header_line(),
            json!({
                "type": "message", "id": "s1", "parentId": null,
                "timestamp": "2026-12-02T05:47:05.674Z",
                "message": {"role": "system", "content": [signed_block]},
            })
            .to_string(),
            user("u1", Some("s1"), "alpha"),
            assistant("a1", Some("u1"), "answer"),
        ];
        assert_eq!(
            validate_settled_snapshot(&bytes_of(&system_signed), &expectation("a1")),
            Err(CheckpointError::NotTextOnly)
        );
    }

    #[test]
    fn system_sections_are_narrowly_typed() {
        let with_sections = |sections: Value, role: &str, content: Value| {
            let mut message = json!({"role": role, "content": content});
            if !sections.is_null() {
                message["sections"] = sections;
            }
            vec![
                header_line(),
                json!({
                    "type": "message", "id": "s1", "parentId": null,
                    "timestamp": "2026-12-02T05:47:05.674Z",
                    "message": message,
                })
                .to_string(),
                user("u1", Some("s1"), "alpha"),
                assistant("a1", Some("u1"), "answer"),
            ]
        };

        // Строковые значения и null (patch удаления секции) допустимы.
        assert!(
            validate_settled_snapshot(
                &bytes_of(&with_sections(
                    json!({"preamble": "system prompt", "tools": null}),
                    "system",
                    json!(""),
                )),
                &expectation("a1"),
            )
            .is_ok()
        );
        for sections in [
            json!("sections"),
            json!([]),
            json!({}),
            json!({"preamble": 42}),
            json!({"preamble": {"nested": true}}),
            json!({"Bad Key": "text"}),
            json!({"1abc": "text"}),
            json!({"": "text"}),
        ] {
            assert_eq!(
                validate_settled_snapshot(
                    &bytes_of(&with_sections(sections.clone(), "system", json!(""))),
                    &expectation("a1"),
                ),
                Err(CheckpointError::MalformedLine),
                "sections must be rejected: {sections}"
            );
        }
        // sections на пользователе недопустимы.
        let user_sections = vec![
            header_line(),
            json!({
                "type": "message", "id": "u1", "parentId": null,
                "timestamp": "2026-12-02T05:47:05.674Z",
                "message": {
                    "role": "user", "content": [{"type": "text", "text": "alpha"}],
                    "sections": {"preamble": "system prompt"},
                },
            })
            .to_string(),
            assistant("a1", Some("u1"), "answer"),
        ];
        assert_eq!(
            validate_settled_snapshot(&bytes_of(&user_sections), &expectation("a1")),
            Err(CheckpointError::MalformedLine)
        );
    }
}
