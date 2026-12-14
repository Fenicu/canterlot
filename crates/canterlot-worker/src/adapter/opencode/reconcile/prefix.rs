//! Полная проверка истории для нативного ответвления: отдельный путь поверх `tail_within`.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fmt,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryBudgets {
    pub max_bytes: usize,
    pub max_items: usize,
    pub max_pages: usize,
}

impl Default for HistoryBudgets {
    fn default() -> Self {
        Self {
            max_bytes: 4 * 1024 * 1024,
            max_items: 4096,
            max_pages: 64,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageOrder {
    Ascending,
    Descending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordKind {
    User,
    Assistant,
    Idle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleOutcome {
    Succeeded,
    Failed,
}

const MAX_ID_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRecord {
    pub id: String,
    pub kind: RecordKind,
    pub content_digest: [u8; 32],
    pub text_digest: Option<[u8; 32]>,
    pub command_id: Option<String>,
    pub completed: bool,
    pub idle_outcome: Option<IdleOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullHistory {
    session_id: String,
    records: Vec<HistoryRecord>,
    digest: [u8; 32],
    settled: bool,
}

impl FullHistory {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn records(&self) -> &[HistoryRecord] {
        &self.records
    }

    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }

    pub fn settled(&self) -> bool {
        self.settled
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedCut {
    pub session_id: String,
    pub command_id: String,
    pub message_id: String,
    pub user_text_digest: [u8; 32],
}

/// Отпечаток точных байтов UTF-8 переданного текста пользователя.
pub fn user_text_digest(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCut {
    source_session_id: String,
    cut_id: String,
    prefix_ids: Vec<String>,
    prefix_digest: [u8; 32],
    prefix_len: usize,
}

impl VerifiedCut {
    pub fn source_session_id(&self) -> &str {
        &self.source_session_id
    }

    pub fn cut_id(&self) -> &str {
        &self.cut_id
    }

    pub fn prefix_ids(&self) -> &[String] {
        &self.prefix_ids
    }

    pub fn prefix_digest(&self) -> [u8; 32] {
        self.prefix_digest
    }

    pub fn prefix_len(&self) -> usize {
        self.prefix_len
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkEvidence {
    pub source_session_id: String,
    pub child_session_id: String,
    pub before_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildVerification {
    pub mapping: Vec<(String, String)>,
    pub digest: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageInput<'a> {
    pub reply: &'a Value,
    pub bytes: usize,
    pub requested: usize,
    pub using_cursor: Option<&'a str>,
    pub order: PageOrder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefixError {
    UntrustedBinding,
    WrongSession,
    MalformedPage,
    MissingCursor,
    LoopingCursor,
    IncompletePagination,
    AlreadyComplete,
    BudgetExceeded,
    DuplicateId,
    WrongOrder,
    UnsupportedRecord,
    PartialRecord,
    UnknownField,
    AmbiguousProvenance,
    TamperedBinding,
    CutNotFound,
    WrongCut,
    MissingSucceededIdle,
    ActivityUnknown,
    UnstableHistory,
    ChildMismatch,
    NonInjectiveRename,
    Poisoned,
}

impl PrefixError {
    pub fn code(self) -> &'static str {
        match self {
            Self::UntrustedBinding => "untrusted_binding",
            Self::WrongSession => "wrong_session",
            Self::MalformedPage => "malformed_page",
            Self::MissingCursor => "missing_cursor",
            Self::LoopingCursor => "looping_cursor",
            Self::IncompletePagination => "incomplete_pagination",
            Self::AlreadyComplete => "already_complete",
            Self::BudgetExceeded => "budget_exceeded",
            Self::DuplicateId => "duplicate_id",
            Self::WrongOrder => "wrong_order",
            Self::UnsupportedRecord => "unsupported_record",
            Self::PartialRecord => "partial_record",
            Self::UnknownField => "unknown_field",
            Self::AmbiguousProvenance => "ambiguous_provenance",
            Self::TamperedBinding => "tampered_binding",
            Self::CutNotFound => "cut_not_found",
            Self::WrongCut => "wrong_cut",
            Self::MissingSucceededIdle => "missing_succeeded_idle",
            Self::ActivityUnknown => "activity_unknown",
            Self::UnstableHistory => "unstable_history",
            Self::ChildMismatch => "child_mismatch",
            Self::NonInjectiveRename => "non_injective_rename",
            Self::Poisoned => "poisoned_accumulator",
        }
    }
}

impl fmt::Display for PrefixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for PrefixError {}

struct ParsedRecord {
    record: HistoryRecord,
    created: u64,
}

fn kind_tag(kind: RecordKind) -> u8 {
    match kind {
        RecordKind::User => 1,
        RecordKind::Assistant => 2,
        RecordKind::Idle => 3,
    }
}

fn push_field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        canonical_json(&Value::String((*key).clone())),
                        canonical_json(&map[*key])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        other => other.to_string(),
    }
}

fn content_digest(normalized: &Value) -> [u8; 32] {
    let mut hasher = Sha256::new();
    push_field(&mut hasher, canonical_json(normalized).as_bytes());
    hasher.finalize().into()
}

fn check_keys(map: &serde_json::Map<String, Value>, allowed: &[&str]) -> Result<(), PrefixError> {
    if map.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(PrefixError::UnknownField);
    }
    Ok(())
}

fn required_string(map: &serde_json::Map<String, Value>, key: &str) -> Result<String, PrefixError> {
    let value = map
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or(PrefixError::UnsupportedRecord)?;
    Ok(value.to_owned())
}

fn parse_time(value: Option<&Value>, allowed: &[&str]) -> Result<(Value, u64), PrefixError> {
    let Some(Value::Object(map)) = value else {
        return Err(PrefixError::UnsupportedRecord);
    };
    check_keys(map, allowed)?;
    let created = map
        .get("created")
        .and_then(Value::as_u64)
        .ok_or(PrefixError::UnsupportedRecord)?;
    for key in allowed.iter().skip(1) {
        if let Some(field) = map.get(*key)
            && field.as_u64().is_none()
        {
            return Err(PrefixError::UnsupportedRecord);
        }
    }
    Ok((value.cloned().unwrap_or(Value::Null), created))
}

fn parse_record(raw: &Value, session_id: &str) -> Result<ParsedRecord, PrefixError> {
    let Some(map) = raw.as_object() else {
        return Err(PrefixError::UnsupportedRecord);
    };
    let id = required_string(map, "id")?;
    if id.len() > MAX_ID_BYTES {
        return Err(PrefixError::UnsupportedRecord);
    }
    if let Some(owner) = map.get("sessionID") {
        let owner = owner.as_str().ok_or(PrefixError::UnsupportedRecord)?;
        if owner.len() > MAX_ID_BYTES {
            return Err(PrefixError::UnsupportedRecord);
        }
        if owner != session_id {
            return Err(PrefixError::WrongSession);
        }
    }
    let record_type = required_string(map, "type")?;
    match record_type.as_str() {
        "user" => {
            check_keys(
                map,
                &["id", "type", "text", "time", "metadata", "sessionID"],
            )?;
            let text = map
                .get("text")
                .and_then(Value::as_str)
                .ok_or(PrefixError::UnsupportedRecord)?;
            let (time, created) = parse_time(map.get("time"), &["created"])?;
            let mut command_id = None;
            let mut metadata = Value::Null;
            if let Some(raw_metadata) = map.get("metadata") {
                let Some(metadata_map) = raw_metadata.as_object() else {
                    return Err(PrefixError::UnsupportedRecord);
                };
                check_keys(metadata_map, &["canterlot_command"])?;
                if let Some(command) = metadata_map.get("canterlot_command") {
                    let command = command
                        .as_str()
                        .filter(|text| !text.is_empty() && text.len() <= MAX_ID_BYTES)
                        .ok_or(PrefixError::UnsupportedRecord)?;
                    command_id = Some(command.to_owned());
                }
                metadata = raw_metadata.clone();
            }
            let normalized = serde_json::json!({
                "kind": "user", "text": text, "time": time, "metadata": metadata,
            });
            Ok(ParsedRecord {
                record: HistoryRecord {
                    id,
                    kind: RecordKind::User,
                    content_digest: content_digest(&normalized),
                    text_digest: Some(user_text_digest(text)),
                    command_id,
                    completed: false,
                    idle_outcome: None,
                },
                created,
            })
        }
        "assistant" => {
            check_keys(
                map,
                &[
                    "id",
                    "type",
                    "agent",
                    "content",
                    "cost",
                    "finish",
                    "rawFinish",
                    "model",
                    "time",
                    "tokens",
                    "sessionID",
                ],
            )?;
            let agent = required_string(map, "agent")?;
            let finish = required_string(map, "finish")?;
            if finish != "stop" {
                return Err(PrefixError::UnsupportedRecord);
            }
            // В снятом потоке единственное безопасное значение — stop. null, пустая
            // строка и любое другое значение завершение не доказывают.
            let raw_finish = match map.get("rawFinish") {
                None => None,
                Some(Value::String(text)) if text == "stop" => Some((*text).clone()),
                Some(_) => return Err(PrefixError::UnsupportedRecord),
            };
            map.get("cost")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite() && *value >= 0.0)
                .ok_or(PrefixError::UnsupportedRecord)?;
            let (time, created) = parse_time(
                map.get("time"),
                &["created", "firstToken", "streamed", "completed"],
            )?;
            let completed = time.get("completed").and_then(Value::as_u64);
            if completed.is_some_and(|done| done < created) {
                return Err(PrefixError::UnsupportedRecord);
            }
            let Some(content) = map.get("content").and_then(Value::as_array) else {
                return Err(PrefixError::UnsupportedRecord);
            };
            if content.is_empty() {
                return Err(PrefixError::UnsupportedRecord);
            }
            for part in content {
                let Some(part_map) = part.as_object() else {
                    return Err(PrefixError::UnsupportedRecord);
                };
                check_keys(part_map, &["type", "text"])?;
                if part_map.get("type").and_then(Value::as_str) != Some("text") {
                    return Err(PrefixError::UnsupportedRecord);
                }
                if part_map.get("text").and_then(Value::as_str).is_none() {
                    return Err(PrefixError::UnsupportedRecord);
                }
            }
            let Some(model) = map.get("model") else {
                return Err(PrefixError::UnsupportedRecord);
            };
            let Some(model_map) = model.as_object() else {
                return Err(PrefixError::UnsupportedRecord);
            };
            check_keys(model_map, &["id", "providerID", "variant"])?;
            required_string(model_map, "id")?;
            required_string(model_map, "providerID")?;
            if let Some(variant) = model_map.get("variant")
                && !(variant.is_string() || variant.is_null())
            {
                return Err(PrefixError::UnsupportedRecord);
            }
            let Some(tokens) = map.get("tokens") else {
                return Err(PrefixError::UnsupportedRecord);
            };
            let Some(tokens_map) = tokens.as_object() else {
                return Err(PrefixError::UnsupportedRecord);
            };
            check_keys(tokens_map, &["input", "output", "reasoning", "cache"])?;
            for key in ["input", "output"] {
                if tokens_map.get(key).and_then(Value::as_u64).is_none() {
                    return Err(PrefixError::UnsupportedRecord);
                }
            }
            if let Some(reasoning) = tokens_map.get("reasoning")
                && reasoning.as_u64().is_none()
            {
                return Err(PrefixError::UnsupportedRecord);
            }
            if let Some(cache) = tokens_map.get("cache") {
                let Some(cache_map) = cache.as_object() else {
                    return Err(PrefixError::UnsupportedRecord);
                };
                check_keys(cache_map, &["read", "write"])?;
                for key in ["read", "write"] {
                    if let Some(field) = cache_map.get(key)
                        && field.as_u64().is_none()
                    {
                        return Err(PrefixError::UnsupportedRecord);
                    }
                }
            }
            let mut normalized = serde_json::json!({
                "kind": "assistant", "agent": agent, "content": map["content"],
                "cost": map["cost"], "finish": finish, "model": model,
                "time": time, "tokens": tokens,
            });
            // Присутствие поля входит в отпечаток: запись без rawFinish не равна
            // записи с ним, иначе подмена поля не ломает сверку префикса.
            if let Some(raw_finish) = raw_finish {
                normalized["rawFinish"] = Value::String(raw_finish);
            }
            Ok(ParsedRecord {
                record: HistoryRecord {
                    id,
                    kind: RecordKind::Assistant,
                    content_digest: content_digest(&normalized),
                    text_digest: None,
                    command_id: None,
                    completed: completed.is_some(),
                    idle_outcome: None,
                },
                created,
            })
        }
        "idle" => {
            check_keys(
                map,
                &["id", "type", "outcome", "time", "error", "sessionID"],
            )?;
            let outcome = match map.get("outcome").and_then(Value::as_str) {
                Some("succeeded") => IdleOutcome::Succeeded,
                Some("failed") => IdleOutcome::Failed,
                _ => return Err(PrefixError::UnsupportedRecord),
            };
            if outcome == IdleOutcome::Succeeded && map.contains_key("error") {
                return Err(PrefixError::UnknownField);
            }
            let (time, created) = parse_time(map.get("time"), &["created"])?;
            let normalized = serde_json::json!({
                "kind": "idle",
                "outcome": if outcome == IdleOutcome::Succeeded { "succeeded" } else { "failed" },
                "error": map.get("error").cloned().unwrap_or(Value::Null),
                "time": time,
            });
            Ok(ParsedRecord {
                record: HistoryRecord {
                    id,
                    kind: RecordKind::Idle,
                    content_digest: content_digest(&normalized),
                    text_digest: None,
                    command_id: None,
                    completed: false,
                    idle_outcome: Some(outcome),
                },
                created,
            })
        }
        _ => Err(PrefixError::UnsupportedRecord),
    }
}

pub struct HistoryAccumulator {
    session_id: String,
    budgets: HistoryBudgets,
    order: PageOrder,
    complete: bool,
    wire: Vec<ParsedRecord>,
    seen_ids: HashSet<String>,
    issued_cursors: HashSet<String>,
    seen_next: HashSet<String>,
    used_cursors: HashSet<String>,
    pages: usize,
    bytes_spent: usize,
    items: usize,
    poisoned: bool,
}

#[derive(Debug, PartialEq)]
enum TurnState {
    Boundary,
    AfterUser {
        assistants: usize,
        all_completed: bool,
    },
    AfterAssistant {
        assistants: usize,
        all_completed: bool,
    },
}

impl HistoryAccumulator {
    pub fn new(session_id: impl Into<String>, budgets: HistoryBudgets, order: PageOrder) -> Self {
        Self {
            session_id: session_id.into(),
            budgets,
            order,
            complete: false,
            wire: Vec::new(),
            seen_ids: HashSet::new(),
            issued_cursors: HashSet::new(),
            seen_next: HashSet::new(),
            used_cursors: HashSet::new(),
            pages: 0,
            bytes_spent: 0,
            items: 0,
            poisoned: false,
        }
    }

    pub fn is_complete(&self) -> bool {
        self.complete
    }

    pub fn push_page(&mut self, page: PageInput<'_>) -> Result<(), PrefixError> {
        if self.poisoned {
            return Err(PrefixError::Poisoned);
        }
        match self.push_page_inner(page) {
            Ok(()) => Ok(()),
            Err(error) => {
                // Любая ошибка страницы отравляет накопитель: долечивание повтором запрещено.
                self.poisoned = true;
                Err(error)
            }
        }
    }

    fn push_page_inner(&mut self, page: PageInput<'_>) -> Result<(), PrefixError> {
        if self.session_id.is_empty() || self.session_id.len() > MAX_ID_BYTES {
            return Err(PrefixError::WrongSession);
        }
        if self.complete {
            return Err(PrefixError::AlreadyComplete);
        }
        if page.order != self.order || page.requested == 0 {
            return Err(if page.order != self.order {
                PrefixError::WrongOrder
            } else {
                PrefixError::MalformedPage
            });
        }
        if self.pages >= self.budgets.max_pages {
            return Err(PrefixError::BudgetExceeded);
        }
        let effective_bytes = page.bytes.max(page.reply.to_string().len());
        let new_bytes = self
            .bytes_spent
            .checked_add(effective_bytes)
            .ok_or(PrefixError::BudgetExceeded)?;
        if new_bytes > self.budgets.max_bytes {
            return Err(PrefixError::BudgetExceeded);
        }
        if let Some(cursor) = page.using_cursor {
            if cursor.is_empty() || !self.issued_cursors.contains(cursor) {
                return Err(PrefixError::MalformedPage);
            }
            if self.used_cursors.contains(cursor) {
                return Err(PrefixError::LoopingCursor);
            }
        } else if self.pages > 0 {
            return Err(PrefixError::MalformedPage);
        }
        let Some(reply_map) = page.reply.as_object() else {
            return Err(PrefixError::MalformedPage);
        };
        check_keys(reply_map, &["data", "cursor"])?;
        let Some(data) = reply_map.get("data").and_then(Value::as_array) else {
            return Err(PrefixError::MalformedPage);
        };
        if data.len() > page.requested {
            return Err(PrefixError::MalformedPage);
        }
        if self.items + data.len() > self.budgets.max_items {
            return Err(PrefixError::BudgetExceeded);
        }
        let next: Option<String> = match reply_map.get("cursor") {
            None | Some(Value::Null) => {
                // Явная пара null — единственный признанный конец. Без неё страница
                // исчерпание истории не доказывает, даже если она пуста.
                if data.is_empty() {
                    return Err(PrefixError::MalformedPage);
                }
                return Err(PrefixError::MissingCursor);
            }
            Some(cursor) => {
                let Some(cursor_map) = cursor.as_object() else {
                    return Err(PrefixError::MalformedPage);
                };
                check_keys(cursor_map, &["previous", "next"])?;
                if data.is_empty() {
                    // Конец истории — только пустая страница с обоими null. Прочее
                    // (в том числе next) терминатором не считается.
                    let terminal = cursor_map.get("previous").is_some_and(Value::is_null)
                        && cursor_map.get("next").is_some_and(Value::is_null);
                    if !terminal {
                        return Err(PrefixError::MalformedPage);
                    }
                    None
                } else {
                    // 2.4.6 даёт оба курсора на любой непустой странице, включая
                    // короткую; длина страницы о полноте ничего не говорит.
                    // previous непрозрачен: он проверяется на форму и не читается.
                    cursor_map
                        .get("previous")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .ok_or(PrefixError::MalformedPage)?;
                    Some(
                        cursor_map
                            .get("next")
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                            .ok_or(PrefixError::MissingCursor)?
                            .to_owned(),
                    )
                }
            }
        };
        if let Some(next) = &next
            && (page.using_cursor == Some(next.as_str()) || self.seen_next.contains(next))
        {
            return Err(PrefixError::LoopingCursor);
        }
        // Страница принимается целиком или никак: сначала разбор и проверка дублей без мутации.
        let mut staged: Vec<ParsedRecord> = Vec::with_capacity(data.len());
        let mut staged_ids: HashSet<String> = HashSet::new();
        for raw in data {
            let parsed = parse_record(raw, &self.session_id)?;
            if self.seen_ids.contains(&parsed.record.id)
                || !staged_ids.insert(parsed.record.id.clone())
            {
                return Err(PrefixError::DuplicateId);
            }
            staged.push(parsed);
        }
        if let Some(cursor) = page.using_cursor {
            self.used_cursors.insert(cursor.to_owned());
        }
        for parsed in staged {
            self.seen_ids.insert(parsed.record.id.clone());
            self.wire.push(parsed);
        }
        self.items += data.len();
        self.pages += 1;
        self.bytes_spent = new_bytes;
        if let Some(next) = next {
            self.seen_next.insert(next.clone());
            self.issued_cursors.insert(next);
        } else {
            self.complete = true;
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<FullHistory, PrefixError> {
        if self.poisoned {
            return Err(PrefixError::Poisoned);
        }
        if self.session_id.is_empty() || self.session_id.len() > MAX_ID_BYTES {
            return Err(PrefixError::WrongSession);
        }
        if !self.complete {
            return Err(PrefixError::IncompletePagination);
        }
        if self.order == PageOrder::Descending {
            self.wire.reverse();
        }
        if self
            .wire
            .windows(2)
            .any(|pair| pair[0].created > pair[1].created)
        {
            return Err(PrefixError::WrongOrder);
        }
        let mut state = TurnState::Boundary;
        for parsed in &self.wire {
            state = match (&state, parsed.record.kind) {
                (TurnState::Boundary, RecordKind::User) => TurnState::AfterUser {
                    assistants: 0,
                    all_completed: true,
                },
                (
                    TurnState::AfterUser {
                        assistants,
                        all_completed,
                    }
                    | TurnState::AfterAssistant {
                        assistants,
                        all_completed,
                    },
                    RecordKind::Assistant,
                ) => TurnState::AfterAssistant {
                    assistants: assistants + 1,
                    all_completed: *all_completed && parsed.record.completed,
                },
                (TurnState::AfterUser { assistants, .. }, RecordKind::Idle)
                | (TurnState::AfterAssistant { assistants, .. }, RecordKind::Idle) => {
                    let all_completed = match &state {
                        TurnState::AfterUser { all_completed, .. }
                        | TurnState::AfterAssistant { all_completed, .. } => *all_completed,
                        TurnState::Boundary => false,
                    };
                    if *assistants == 0 {
                        return Err(PrefixError::WrongOrder);
                    }
                    if !all_completed {
                        return Err(PrefixError::PartialRecord);
                    }
                    TurnState::Boundary
                }
                _ => return Err(PrefixError::WrongOrder),
            };
        }
        let settled = state == TurnState::Boundary;
        let records: Vec<HistoryRecord> =
            self.wire.into_iter().map(|parsed| parsed.record).collect();
        let digest = id_bound_digest_of(&records);
        Ok(FullHistory {
            digest,
            session_id: self.session_id,
            settled,
            records,
        })
    }
}

fn resolve_index(history: &FullHistory, trusted: &TrustedCut) -> Result<usize, PrefixError> {
    // Привязка текущего поколения обязательна целиком: id, команда и отпечаток текста.
    if trusted.session_id.is_empty()
        || trusted.session_id.len() > MAX_ID_BYTES
        || trusted.command_id.is_empty()
        || trusted.command_id.len() > MAX_ID_BYTES
        || trusted.message_id.is_empty()
        || trusted.message_id.len() > MAX_ID_BYTES
    {
        return Err(PrefixError::UntrustedBinding);
    }
    if trusted.session_id != history.session_id {
        return Err(PrefixError::WrongSession);
    }
    let index = history
        .records
        .iter()
        .position(|record| record.id == trusted.message_id)
        .ok_or(PrefixError::CutNotFound)?;
    let record = &history.records[index];
    if record.kind != RecordKind::User {
        return Err(PrefixError::WrongCut);
    }
    if record.command_id.as_deref() != Some(trusted.command_id.as_str()) {
        return Err(PrefixError::TamperedBinding);
    }
    let metadata_matches = history
        .records
        .iter()
        .filter(|record| {
            record.kind == RecordKind::User
                && record.command_id.as_deref() == Some(trusted.command_id.as_str())
        })
        .count();
    if metadata_matches > 1 {
        return Err(PrefixError::AmbiguousProvenance);
    }
    if record.text_digest != Some(trusted.user_text_digest) {
        return Err(PrefixError::TamperedBinding);
    }
    Ok(index)
}

/// Отпечаток среза истории без идентификаторов: им связаны префикс до хода и ход сквозь.
pub fn prefix_digest_of(records: &[HistoryRecord]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for record in records {
        hasher.update([kind_tag(record.kind)]);
        push_field(&mut hasher, &record.content_digest);
    }
    hasher.finalize().into()
}

/// Тот же расчёт, что у `FullHistory::digest`, но для произвольного среза: порядок,
/// идентификаторы, виды и содержимое каждой записи источника связаны целиком.
/// Ребёнок с переименованными записями этим отпечатком не сверяется.
pub fn id_bound_digest_of(records: &[HistoryRecord]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for record in records {
        push_field(&mut hasher, record.id.as_bytes());
        hasher.update([kind_tag(record.kind)]);
        push_field(&mut hasher, &record.content_digest);
    }
    hasher.finalize().into()
}

fn verified_cut(history: &FullHistory, index: usize) -> VerifiedCut {
    VerifiedCut {
        source_session_id: history.session_id.clone(),
        cut_id: history.records[index].id.clone(),
        prefix_ids: history.records[..index]
            .iter()
            .map(|record| record.id.clone())
            .collect(),
        prefix_digest: prefix_digest_of(&history.records[..index]),
        prefix_len: index,
    }
}

fn check_settled_prefix(history: &FullHistory, index: usize) -> Result<(), PrefixError> {
    let prefix = &history.records[..index];
    if prefix
        .iter()
        .any(|record| record.kind == RecordKind::Assistant && !record.completed)
    {
        return Err(PrefixError::PartialRecord);
    }
    if !prefix.is_empty()
        && !matches!(
            prefix.last().map(|record| record.kind),
            Some(RecordKind::Idle)
        )
    {
        return Err(PrefixError::PartialRecord);
    }
    Ok(())
}

pub fn resolve_settled_cut(
    history: &FullHistory,
    trusted: &TrustedCut,
) -> Result<VerifiedCut, PrefixError> {
    let index = resolve_index(history, trusted)?;
    // Незавершённый хвост после якоря означает, что источник не устоялся.
    if !history.settled {
        return Err(PrefixError::PartialRecord);
    }
    check_settled_prefix(history, index)?;
    Ok(verified_cut(history, index))
}

pub fn verify_busy_cut(
    first: &FullHistory,
    second: &FullHistory,
    trusted: &TrustedCut,
    parent_active: Option<bool>,
) -> Result<VerifiedCut, PrefixError> {
    // Активность обязана прийти от сервера-владельца родителя; вид чужого сервера не учитывается.
    if parent_active != Some(true) {
        return Err(PrefixError::ActivityUnknown);
    }
    assert_stable(first, second)?;
    let index = resolve_index(first, trusted)?;
    if index + 1 != first.records.len() {
        return Err(PrefixError::WrongCut);
    }
    if index == 0 {
        return Err(PrefixError::MissingSucceededIdle);
    }
    let preceding = &first.records[index - 1];
    if preceding.kind != RecordKind::Idle || preceding.idle_outcome != Some(IdleOutcome::Succeeded)
    {
        return Err(PrefixError::MissingSucceededIdle);
    }
    if index < 2 {
        return Err(PrefixError::PartialRecord);
    }
    let settled = &first.records[index - 2];
    if settled.kind != RecordKind::Assistant || !settled.completed {
        return Err(PrefixError::PartialRecord);
    }
    check_settled_prefix(first, index)?;
    Ok(verified_cut(first, index))
}

pub fn assert_stable(first: &FullHistory, second: &FullHistory) -> Result<[u8; 32], PrefixError> {
    if first.session_id != second.session_id {
        return Err(PrefixError::WrongSession);
    }
    let stable = first.records.len() == second.records.len()
        && first.records.iter().zip(&second.records).all(|(a, b)| {
            a.id == b.id
                && a.kind == b.kind
                && a.content_digest == b.content_digest
                && a.text_digest == b.text_digest
                && a.command_id == b.command_id
                && a.completed == b.completed
                && a.idle_outcome == b.idle_outcome
        });
    if !stable {
        return Err(PrefixError::UnstableHistory);
    }
    Ok(first.digest)
}

pub fn verify_child_prefix(
    source: &FullHistory,
    cut: &VerifiedCut,
    child: &FullHistory,
    evidence: &ForkEvidence,
) -> Result<ChildVerification, PrefixError> {
    if evidence.source_session_id.is_empty()
        || evidence.source_session_id.len() > MAX_ID_BYTES
        || evidence.child_session_id.is_empty()
        || evidence.child_session_id.len() > MAX_ID_BYTES
        || evidence.source_session_id != source.session_id
        || evidence.child_session_id != child.session_id
        || cut.source_session_id != source.session_id
        || source.session_id == child.session_id
        || source.session_id.is_empty()
        || child.session_id.is_empty()
    {
        return Err(PrefixError::WrongSession);
    }
    // Граница из метаданных необходима, но сама по себе ничего не доказывает: ниже сверяется содержимое.
    if evidence.before_id.is_empty()
        || evidence.before_id.len() > MAX_ID_BYTES
        || evidence.before_id != cut.cut_id
    {
        return Err(PrefixError::TamperedBinding);
    }
    if cut.prefix_len >= source.records.len() {
        return Err(PrefixError::WrongCut);
    }
    let anchor = &source.records[cut.prefix_len];
    if anchor.id != cut.cut_id || anchor.kind != RecordKind::User {
        return Err(PrefixError::WrongCut);
    }
    let prefix = &source.records[..cut.prefix_len];
    let expected_ids: Vec<&str> = prefix.iter().map(|record| record.id.as_str()).collect();
    let cut_ids: Vec<&str> = cut.prefix_ids.iter().map(String::as_str).collect();
    if cut_ids != expected_ids {
        return Err(PrefixError::WrongCut);
    }
    if prefix_digest_of(prefix) != cut.prefix_digest {
        return Err(PrefixError::TamperedBinding);
    }
    if child.records.len() != prefix.len() {
        return Err(PrefixError::ChildMismatch);
    }
    let source_positions: HashMap<&str, usize> = source
        .records
        .iter()
        .enumerate()
        .map(|(index, record)| (record.id.as_str(), index))
        .collect();
    let mut child_seen: HashSet<&str> = HashSet::new();
    let mut mapping = Vec::with_capacity(prefix.len());
    let mut hasher = Sha256::new();
    for (index, (source_record, child_record)) in prefix.iter().zip(&child.records).enumerate() {
        if source_record.kind != child_record.kind
            || source_record.content_digest != child_record.content_digest
        {
            return Err(PrefixError::ChildMismatch);
        }
        if !child_seen.insert(child_record.id.as_str()) {
            return Err(PrefixError::NonInjectiveRename);
        }
        if child_record.id == cut.cut_id {
            return Err(PrefixError::NonInjectiveRename);
        }
        if let Some(position) = source_positions.get(child_record.id.as_str())
            && *position != index
        {
            return Err(PrefixError::NonInjectiveRename);
        }
        push_field(&mut hasher, source_record.id.as_bytes());
        push_field(&mut hasher, child_record.id.as_bytes());
        push_field(&mut hasher, &source_record.content_digest);
        mapping.push((source_record.id.clone(), child_record.id.clone()));
    }
    Ok(ChildVerification {
        mapping,
        digest: hasher.finalize().into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(id: &str, text: &str, command: Option<&str>, created: u64) -> Value {
        let mut value =
            json!({"id": id, "type": "user", "text": text, "time": {"created": created}});
        if let Some(command) = command {
            value["metadata"] = json!({"canterlot_command": command});
        }
        value
    }

    fn assistant(id: &str, text: &str, created: u64, completed: bool) -> Value {
        let mut time = json!({"created": created});
        if completed {
            time["completed"] = (created + 2).into();
        }
        json!({
            "id": id, "type": "assistant", "agent": "synthetic-agent",
            "content": [{"type": "text", "text": text}],
            "cost": 0.001, "finish": "stop", "rawFinish": "stop",
            "model": {"id": "synthetic-model", "providerID": "synthetic-provider", "variant": "default"},
            "time": time,
            "tokens": {"input": 11, "output": 7, "reasoning": 0, "cache": {"read": 0, "write": 0}},
        })
    }

    fn idle(id: &str, outcome: &str, created: u64) -> Value {
        json!({"id": id, "type": "idle", "outcome": outcome, "time": {"created": created}})
    }

    fn turn(ids: &str, text: &str, command: &str, start: u64) -> Vec<Value> {
        vec![
            user(&format!("{ids}-user"), text, Some(command), start),
            assistant(
                &format!("{ids}-assistant"),
                &format!("answer:{text}"),
                start + 1,
                true,
            ),
            idle(&format!("{ids}-idle"), "succeeded", start + 3),
        ]
    }

    fn three_turns() -> Vec<Value> {
        let mut records = turn("m1", "same text", "cmd-0001", 10);
        records.extend(turn("m2", "same text", "cmd-0002", 20));
        records.extend(turn("m3", "third text", "cmd-0003", 30));
        records
    }

    fn page(data: Vec<Value>, next: Option<&str>) -> Value {
        if data.is_empty() {
            // Терминатор по протоколу 2.4.6: пустая страница и оба значения null.
            json!({"data": [], "cursor": {"previous": null, "next": null}})
        } else {
            let next = next.expect("nonempty page must carry next");
            json!({"data": data, "cursor": {"previous": "opaque-previous", "next": next}})
        }
    }

    fn accumulate(
        records: &[Value],
        order: PageOrder,
        size: usize,
        session: &str,
    ) -> Result<FullHistory, PrefixError> {
        accumulate_budgets(records, order, size, session, HistoryBudgets::default())
    }

    fn accumulate_budgets(
        records: &[Value],
        order: PageOrder,
        size: usize,
        session: &str,
        budgets: HistoryBudgets,
    ) -> Result<FullHistory, PrefixError> {
        let wire: Vec<Value> = match order {
            PageOrder::Ascending => records.to_vec(),
            PageOrder::Descending => records.iter().rev().cloned().collect(),
        };
        let mut chunks: Vec<Vec<Value>> = wire.chunks(size).map(<[Value]>::to_vec).collect();
        // Настоящий сервер всегда отдаёт завершающую пустую страницу.
        chunks.push(Vec::new());
        let last = chunks.len() - 1;
        let mut acc = HistoryAccumulator::new(session, budgets, order);
        let mut using: Option<String> = None;
        for (index, chunk) in chunks.iter().enumerate() {
            let next = (index < last).then(|| format!("cursor-{index}"));
            let reply = page(chunk.clone(), next.as_deref());
            let bytes = reply.to_string().len();
            acc.push_page(PageInput {
                reply: &reply,
                bytes,
                requested: size,
                using_cursor: using.as_deref(),
                order,
            })?;
            using = next;
        }
        acc.finish()
    }

    fn trusted(session: &str, command: &str, message_id: &str, text: &str) -> TrustedCut {
        TrustedCut {
            session_id: session.into(),
            command_id: command.into(),
            message_id: message_id.into(),
            user_text_digest: user_text_digest(text),
        }
    }

    fn renamed(records: &[Value], prefix_ids: &str) -> Vec<Value> {
        records
            .iter()
            .enumerate()
            .map(|(index, record)| {
                let mut copy = record.clone();
                copy["id"] = json!(format!("{prefix_ids}-{index}"));
                copy
            })
            .collect()
    }

    #[test]
    fn desc_pagination_beyond_second_idle_proves_full_prefix() {
        let history = accumulate(&three_turns(), PageOrder::Descending, 2, "ses-parent").unwrap();
        assert_eq!(history.records().len(), 9);
        let cut = resolve_settled_cut(
            &history,
            &trusted("ses-parent", "cmd-0003", "m3-user", "third text"),
        )
        .unwrap();
        assert_eq!(cut.cut_id(), "m3-user");
        assert_eq!(cut.prefix_len(), 6);
        assert_eq!(cut.prefix_ids().len(), 6);
    }

    #[test]
    fn ascending_pagination_matches_descending_digest() {
        let records = three_turns();
        let desc = accumulate(&records, PageOrder::Descending, 4, "ses-parent").unwrap();
        let asc = accumulate(&records, PageOrder::Ascending, 4, "ses-parent").unwrap();
        assert_eq!(desc.digest(), asc.digest());
        assert_eq!(assert_stable(&desc, &asc), Ok(desc.digest()));
    }

    #[test]
    fn duplicate_identical_text_is_resolved_by_command_binding() {
        let history = accumulate(&three_turns(), PageOrder::Descending, 100, "ses-parent").unwrap();
        let cut = resolve_settled_cut(
            &history,
            &trusted("ses-parent", "cmd-0002", "m2-user", "same text"),
        )
        .unwrap();
        assert_eq!(cut.cut_id(), "m2-user");
        assert_eq!(cut.prefix_len(), 3);
    }

    #[test]
    fn cut_before_first_turn_is_empty_prefix() {
        let history = accumulate(&three_turns(), PageOrder::Ascending, 3, "ses-parent").unwrap();
        let cut = resolve_settled_cut(
            &history,
            &trusted("ses-parent", "cmd-0001", "m1-user", "same text"),
        )
        .unwrap();
        assert_eq!(cut.prefix_len(), 0);
        assert!(cut.prefix_ids().is_empty());
        let child = accumulate(&[], PageOrder::Ascending, 3, "ses-child").unwrap();
        let evidence = ForkEvidence {
            source_session_id: "ses-parent".into(),
            child_session_id: "ses-child".into(),
            before_id: "m1-user".into(),
        };
        let verified = verify_child_prefix(&history, &cut, &child, &evidence).unwrap();
        assert!(verified.mapping.is_empty());
    }

    #[test]
    fn tail_only_history_cannot_prove_an_earlier_cut() {
        let mut tail = turn("m3", "third text", "cmd-0003", 30);
        tail[0]["id"] = json!("m3-user");
        let history = accumulate(&tail, PageOrder::Descending, 100, "ses-parent").unwrap();
        let error = resolve_settled_cut(
            &history,
            &trusted("ses-parent", "cmd-0001", "m1-user", "same text"),
        )
        .unwrap_err();
        assert_eq!(error.code(), "cut_not_found");
    }

    #[test]
    fn full_page_without_cursor_is_not_known_complete() {
        let records = three_turns();
        let mut acc = HistoryAccumulator::new(
            "ses-parent",
            HistoryBudgets::default(),
            PageOrder::Descending,
        );
        let wire: Vec<Value> = records.iter().rev().take(2).cloned().collect();
        let reply = json!({"data": wire, "cursor": {"previous": "opaque-previous"}});
        let bytes = reply.to_string().len();
        let error = acc
            .push_page(PageInput {
                reply: &reply,
                bytes,
                requested: 2,
                using_cursor: None,
                order: PageOrder::Descending,
            })
            .unwrap_err();
        assert_eq!(error.code(), "missing_cursor");
    }

    #[test]
    fn looping_cursor_is_rejected() {
        let records = three_turns();
        let wire: Vec<Value> = records.iter().rev().cloned().collect();
        let mut acc = HistoryAccumulator::new(
            "ses-parent",
            HistoryBudgets::default(),
            PageOrder::Descending,
        );
        let first = page(wire[..2].to_vec(), Some("cursor-0"));
        acc.push_page(PageInput {
            reply: &first,
            bytes: first.to_string().len(),
            requested: 2,
            using_cursor: None,
            order: PageOrder::Descending,
        })
        .unwrap();
        let second = page(wire[2..4].to_vec(), Some("cursor-0"));
        let error = acc
            .push_page(PageInput {
                reply: &second,
                bytes: second.to_string().len(),
                requested: 2,
                using_cursor: Some("cursor-0"),
                order: PageOrder::Descending,
            })
            .unwrap_err();
        assert_eq!(error.code(), "looping_cursor");
    }

    #[test]
    fn unfinished_pagination_is_rejected_at_finish() {
        let records = three_turns();
        let wire: Vec<Value> = records.iter().rev().cloned().collect();
        let mut acc = HistoryAccumulator::new(
            "ses-parent",
            HistoryBudgets::default(),
            PageOrder::Descending,
        );
        let reply = page(wire[..2].to_vec(), Some("cursor-0"));
        acc.push_page(PageInput {
            reply: &reply,
            bytes: reply.to_string().len(),
            requested: 2,
            using_cursor: None,
            order: PageOrder::Descending,
        })
        .unwrap();
        assert_eq!(acc.finish().unwrap_err().code(), "incomplete_pagination");
    }

    #[test]
    fn budgets_bound_pages_items_and_bytes() {
        let records = three_turns();
        let few_pages = HistoryBudgets {
            max_bytes: 1_000_000,
            max_items: 4096,
            max_pages: 1,
        };
        assert_eq!(
            accumulate_budgets(&records, PageOrder::Descending, 2, "ses-parent", few_pages)
                .unwrap_err()
                .code(),
            "budget_exceeded"
        );
        let few_items = HistoryBudgets {
            max_bytes: 1_000_000,
            max_items: 4,
            max_pages: 64,
        };
        assert_eq!(
            accumulate_budgets(
                &records,
                PageOrder::Descending,
                100,
                "ses-parent",
                few_items
            )
            .unwrap_err()
            .code(),
            "budget_exceeded"
        );
        let few_bytes = HistoryBudgets {
            max_bytes: 16,
            max_items: 4096,
            max_pages: 64,
        };
        assert_eq!(
            accumulate_budgets(
                &records,
                PageOrder::Descending,
                100,
                "ses-parent",
                few_bytes
            )
            .unwrap_err()
            .code(),
            "budget_exceeded"
        );
    }

    #[test]
    fn duplicate_id_across_pages_is_rejected() {
        let mut records = three_turns();
        records[3]["id"] = records[0]["id"].clone();
        assert_eq!(
            accumulate(&records, PageOrder::Ascending, 2, "ses-parent")
                .unwrap_err()
                .code(),
            "duplicate_id"
        );
    }

    #[test]
    fn unknown_field_and_nontext_part_are_rejected() {
        let mut with_extra = three_turns();
        with_extra[1]["surprise"] = json!("altered content");
        assert_eq!(
            accumulate(&with_extra, PageOrder::Ascending, 100, "ses-parent")
                .unwrap_err()
                .code(),
            "unknown_field"
        );
        let mut with_tool = three_turns();
        with_tool[1]["content"][0]["type"] = json!("tool");
        assert_eq!(
            accumulate(&with_tool, PageOrder::Ascending, 100, "ses-parent")
                .unwrap_err()
                .code(),
            "unsupported_record"
        );
    }

    #[test]
    fn wrong_session_field_is_rejected() {
        let mut records = three_turns();
        records[0]["sessionID"] = json!("ses-other");
        assert_eq!(
            accumulate(&records, PageOrder::Ascending, 100, "ses-parent")
                .unwrap_err()
                .code(),
            "wrong_session"
        );
    }

    #[test]
    fn wrong_role_order_is_rejected() {
        let mut records = three_turns();
        records.swap(0, 1);
        assert_eq!(
            accumulate(&records, PageOrder::Ascending, 100, "ses-parent")
                .unwrap_err()
                .code(),
            "wrong_order"
        );
    }

    #[test]
    fn incomplete_assistant_in_closed_turn_is_rejected() {
        let mut records = three_turns();
        records[1] = assistant("m1-assistant", "answer:same text", 11, false);
        assert_eq!(
            accumulate(&records, PageOrder::Ascending, 100, "ses-parent")
                .unwrap_err()
                .code(),
            "partial_record"
        );
    }

    #[test]
    fn tampered_metadata_against_trusted_hint_is_rejected() {
        let history = accumulate(&three_turns(), PageOrder::Ascending, 100, "ses-parent").unwrap();
        let error = resolve_settled_cut(
            &history,
            &trusted("ses-parent", "cmd-9999", "m2-user", "same text"),
        )
        .unwrap_err();
        assert_eq!(error.code(), "tampered_binding");
    }

    #[test]
    fn duplicate_command_metadata_is_ambiguous() {
        let mut records = three_turns();
        records[0]["metadata"]["canterlot_command"] = json!("cmd-0002");
        let history = accumulate(&records, PageOrder::Ascending, 100, "ses-parent").unwrap();
        let error = resolve_settled_cut(
            &history,
            &trusted("ses-parent", "cmd-0002", "m2-user", "same text"),
        )
        .unwrap_err();
        assert_eq!(error.code(), "ambiguous_provenance");
    }

    #[test]
    fn non_user_hint_is_a_wrong_cut() {
        let history = accumulate(&three_turns(), PageOrder::Ascending, 100, "ses-parent").unwrap();
        let error = resolve_settled_cut(
            &history,
            &trusted("ses-parent", "cmd-0002", "m1-assistant", "same text"),
        )
        .unwrap_err();
        assert_eq!(error.code(), "wrong_cut");
    }

    #[test]
    fn untrusted_empty_binding_is_rejected() {
        let history = accumulate(&three_turns(), PageOrder::Ascending, 100, "ses-parent").unwrap();
        let mut binding = trusted("ses-parent", "", "", "");
        assert_eq!(
            resolve_settled_cut(&history, &binding).unwrap_err().code(),
            "untrusted_binding"
        );
        binding.command_id = "cmd-0002".into();
        binding.message_id = "m2-user".into();
        binding.session_id = "ses-other".into();
        assert_eq!(
            resolve_settled_cut(&history, &binding).unwrap_err().code(),
            "wrong_session"
        );
    }

    #[test]
    fn busy_cut_needs_stable_reads_owned_activity_and_succeeded_idle() {
        let mut records = turn("a", "settled text", "cmd-1001", 10);
        records.push(user("b-user", "busy text", Some("cmd-1002"), 20));
        let first = accumulate(&records, PageOrder::Descending, 2, "ses-parent").unwrap();
        let second = accumulate(&records, PageOrder::Descending, 3, "ses-parent").unwrap();
        let cut = verify_busy_cut(
            &first,
            &second,
            &trusted("ses-parent", "cmd-1002", "b-user", "busy text"),
            Some(true),
        )
        .unwrap();
        assert_eq!(cut.cut_id(), "b-user");
        assert_eq!(cut.prefix_len(), 3);
        // Активность второго сервера ничего не доказывает.
        assert_eq!(
            verify_busy_cut(
                &first,
                &second,
                &trusted("ses-parent", "cmd-1002", "b-user", "busy text"),
                None
            )
            .unwrap_err()
            .code(),
            "activity_unknown"
        );
        assert_eq!(
            verify_busy_cut(
                &first,
                &second,
                &trusted("ses-parent", "cmd-1002", "b-user", "busy text"),
                Some(false)
            )
            .unwrap_err()
            .code(),
            "activity_unknown"
        );
        // Неустойчивое чтение: тот же id, другой текст.
        let mut changed = records.clone();
        changed[1]["content"][0]["text"] = json!("changed answer");
        let unstable = accumulate(&changed, PageOrder::Ascending, 100, "ses-parent").unwrap();
        assert_eq!(
            verify_busy_cut(
                &first,
                &unstable,
                &trusted("ses-parent", "cmd-1002", "b-user", "busy text"),
                Some(true)
            )
            .unwrap_err()
            .code(),
            "unstable_history"
        );
    }

    #[test]
    fn busy_cut_rejects_failed_idle_and_records_after_busy_user() {
        let mut failed = turn("a", "settled text", "cmd-1001", 10);
        failed[2] = idle("a-idle", "failed", 13);
        failed.push(user("b-user", "busy text", Some("cmd-1002"), 20));
        let first = accumulate(&failed, PageOrder::Ascending, 100, "ses-parent").unwrap();
        assert_eq!(
            verify_busy_cut(
                &first,
                &first,
                &trusted("ses-parent", "cmd-1002", "b-user", "busy text"),
                Some(true)
            )
            .unwrap_err()
            .code(),
            "missing_succeeded_idle"
        );

        let mut after = turn("a", "settled text", "cmd-1001", 10);
        after.push(user("b-user", "busy text", Some("cmd-1002"), 20));
        after.push(assistant("b-assistant", "answer:busy text", 21, true));
        after.push(idle("b-idle", "succeeded", 23));
        after.extend(turn("c", "later text", "cmd-1003", 30));
        // Граница занятого пути обязана быть последней записью.
        let history = accumulate(&after, PageOrder::Ascending, 100, "ses-parent").unwrap();
        assert_eq!(
            verify_busy_cut(
                &history,
                &history,
                &trusted("ses-parent", "cmd-1002", "b-user", "busy text"),
                Some(true)
            )
            .unwrap_err()
            .code(),
            "wrong_cut"
        );
    }

    #[test]
    fn child_prefix_with_renames_and_duplicate_text_verifies_positionally() {
        let records = three_turns();
        let source = accumulate(&records, PageOrder::Descending, 2, "ses-parent").unwrap();
        let cut = resolve_settled_cut(
            &source,
            &trusted("ses-parent", "cmd-0003", "m3-user", "third text"),
        )
        .unwrap();
        let child_records = renamed(&records[..6], "child");
        let child = accumulate(&child_records, PageOrder::Ascending, 4, "ses-child").unwrap();
        let evidence = ForkEvidence {
            source_session_id: "ses-parent".into(),
            child_session_id: "ses-child".into(),
            before_id: "m3-user".into(),
        };
        let verified = verify_child_prefix(&source, &cut, &child, &evidence).unwrap();
        assert_eq!(verified.mapping.len(), 6);
        assert_eq!(verified.mapping[0], ("m1-user".into(), "child-0".into()));
        assert_eq!(verified.mapping[3], ("m2-user".into(), "child-3".into()));
    }

    #[test]
    fn child_extra_missing_changed_and_bad_boundary_are_rejected() {
        let records = three_turns();
        let source = accumulate(&records, PageOrder::Ascending, 100, "ses-parent").unwrap();
        let cut = resolve_settled_cut(
            &source,
            &trusted("ses-parent", "cmd-0003", "m3-user", "third text"),
        )
        .unwrap();
        let evidence = |before: &str| ForkEvidence {
            source_session_id: "ses-parent".into(),
            child_session_id: "ses-child".into(),
            before_id: before.into(),
        };
        // Лишняя запись в ребёнке.
        let mut extra = renamed(&records[..6], "child");
        extra.push(user("child-extra", "extra", Some("cmd-extra"), 90));
        let child = accumulate(&extra, PageOrder::Ascending, 100, "ses-child").unwrap();
        assert_eq!(
            verify_child_prefix(&source, &cut, &child, &evidence("m3-user"))
                .unwrap_err()
                .code(),
            "child_mismatch"
        );
        // Пропущенная запись: вторая одинаковая пара исчезла.
        let child = accumulate(
            &renamed(&records[..3], "child"),
            PageOrder::Ascending,
            100,
            "ses-child",
        )
        .unwrap();
        assert_eq!(
            verify_child_prefix(&source, &cut, &child, &evidence("m3-user"))
                .unwrap_err()
                .code(),
            "child_mismatch"
        );
        // Подменённый текст под тем же новым id при верной границе: метаданные не доказательство.
        let mut tampered = renamed(&records[..6], "child");
        tampered[4]["content"][0]["text"] = json!("forged answer");
        let child = accumulate(&tampered, PageOrder::Ascending, 100, "ses-child").unwrap();
        assert_eq!(
            verify_child_prefix(&source, &cut, &child, &evidence("m3-user"))
                .unwrap_err()
                .code(),
            "child_mismatch"
        );
        // Верный ребёнок, но чужая граница в метаданных.
        let child = accumulate(
            &renamed(&records[..6], "child"),
            PageOrder::Ascending,
            100,
            "ses-child",
        )
        .unwrap();
        assert_eq!(
            verify_child_prefix(&source, &cut, &child, &evidence("m2-user"))
                .unwrap_err()
                .code(),
            "tampered_binding"
        );
    }

    #[test]
    fn child_id_collision_with_cut_is_rejected() {
        let records = three_turns();
        let source = accumulate(&records, PageOrder::Ascending, 100, "ses-parent").unwrap();
        let cut = resolve_settled_cut(
            &source,
            &trusted("ses-parent", "cmd-0003", "m3-user", "third text"),
        )
        .unwrap();
        let mut child_records = renamed(&records[..6], "child");
        child_records[0]["id"] = json!("m3-user");
        let child = accumulate(&child_records, PageOrder::Ascending, 100, "ses-child").unwrap();
        let evidence = ForkEvidence {
            source_session_id: "ses-parent".into(),
            child_session_id: "ses-child".into(),
            before_id: "m3-user".into(),
        };
        assert_eq!(
            verify_child_prefix(&source, &cut, &child, &evidence)
                .unwrap_err()
                .code(),
            "non_injective_rename"
        );
    }

    #[test]
    fn refork_uses_fresh_current_generation_binding() {
        let records = three_turns();
        let source = accumulate(&records, PageOrder::Ascending, 100, "ses-parent").unwrap();
        let first_cut = resolve_settled_cut(
            &source,
            &trusted("ses-parent", "cmd-0002", "m2-user", "same text"),
        )
        .unwrap();
        let mut gen_records = renamed(&records[..3], "gen1");
        gen_records[0]["metadata"]["canterlot_command"] = json!("cmd-0001");
        gen_records.extend(turn("g1m2", "own text", "cmd-2002", 40));
        let gen1 = accumulate(&gen_records, PageOrder::Ascending, 2, "ses-gen1").unwrap();
        // Унаследованная граница в новом поколении адресуется свежим id из проверенного отображения.
        let inherited = resolve_settled_cut(
            &gen1,
            &trusted("ses-gen1", "cmd-0001", "gen1-0", "same text"),
        )
        .unwrap();
        assert_eq!(inherited.prefix_len(), 0);
        let cut = resolve_settled_cut(
            &gen1,
            &trusted("ses-gen1", "cmd-2002", "g1m2-user", "own text"),
        )
        .unwrap();
        assert_eq!(cut.cut_id(), "g1m2-user");
        assert_eq!(cut.prefix_len(), 3);
        let _ = first_cut;
        let child_records = renamed(&gen_records[..3], "gen2");
        let child = accumulate(&child_records, PageOrder::Ascending, 100, "ses-gen2").unwrap();
        let evidence = ForkEvidence {
            source_session_id: "ses-gen1".into(),
            child_session_id: "ses-gen2".into(),
            before_id: "g1m2-user".into(),
        };
        let verified = verify_child_prefix(&gen1, &cut, &child, &evidence).unwrap();
        assert_eq!(verified.mapping.len(), 3);
    }

    #[test]
    fn stale_message_id_fails_even_when_metadata_matches() {
        let gen_records = renamed(&three_turns(), "gen1");
        let history = accumulate(&gen_records, PageOrder::Ascending, 100, "ses-gen1").unwrap();
        // Id родительского поколения здесь отсутствует: метаданные сами по себе границу не дают.
        let error = resolve_settled_cut(
            &history,
            &trusted("ses-gen1", "cmd-0002", "m2-user", "same text"),
        )
        .unwrap_err();
        assert_eq!(error.code(), "cut_not_found");
    }

    #[test]
    fn same_id_and_command_but_changed_user_text_fails() {
        let mut records = three_turns();
        records[3]["text"] = json!("altered text");
        let history = accumulate(&records, PageOrder::Ascending, 100, "ses-parent").unwrap();
        let error = resolve_settled_cut(
            &history,
            &trusted("ses-parent", "cmd-0002", "m2-user", "same text"),
        )
        .unwrap_err();
        assert_eq!(error.code(), "tampered_binding");
    }

    #[test]
    fn empty_message_binding_fails() {
        let history = accumulate(&three_turns(), PageOrder::Ascending, 100, "ses-parent").unwrap();
        let error = resolve_settled_cut(
            &history,
            &trusted("ses-parent", "cmd-0002", "", "same text"),
        )
        .unwrap_err();
        assert_eq!(error.code(), "untrusted_binding");
    }

    #[test]
    fn settled_cut_rejects_dangling_tail_after_valid_anchor() {
        let mut records = turn("m1", "same text", "cmd-0001", 10);
        records.push(user("m2-user", "same text", Some("cmd-0002"), 20));
        let history = accumulate(&records, PageOrder::Ascending, 100, "ses-parent").unwrap();
        assert!(!history.settled());
        // Якорь валиден, но после него висячий ход: завершённого источника нет.
        let error = resolve_settled_cut(
            &history,
            &trusted("ses-parent", "cmd-0002", "m2-user", "same text"),
        )
        .unwrap_err();
        assert_eq!(error.code(), "partial_record");
    }

    #[test]
    fn cut_from_other_source_with_same_ids_fails_child_verification() {
        let records = three_turns();
        let source = accumulate(&records, PageOrder::Ascending, 100, "ses-parent").unwrap();
        let cut = resolve_settled_cut(
            &source,
            &trusted("ses-parent", "cmd-0003", "m3-user", "third text"),
        )
        .unwrap();
        // Тот же session id и те же id, но другое содержимое ассистента.
        let mut other_records = three_turns();
        other_records[1]["content"][0]["text"] = json!("answer:other text");
        let other = accumulate(&other_records, PageOrder::Ascending, 100, "ses-parent").unwrap();
        let child_records = renamed(&other_records[..6], "child");
        let child = accumulate(&child_records, PageOrder::Ascending, 100, "ses-child").unwrap();
        let evidence = ForkEvidence {
            source_session_id: "ses-parent".into(),
            child_session_id: "ses-child".into(),
            before_id: "m3-user".into(),
        };
        assert_eq!(
            verify_child_prefix(&other, &cut, &child, &evidence)
                .unwrap_err()
                .code(),
            "tampered_binding"
        );
        // И тот же префикс под чужим session id границу первого источника не наследует.
        let foreign = accumulate(&records, PageOrder::Ascending, 100, "ses-foreign").unwrap();
        let good_child = accumulate(
            &renamed(&records[..6], "child"),
            PageOrder::Ascending,
            100,
            "ses-child",
        )
        .unwrap();
        let evidence = ForkEvidence {
            source_session_id: "ses-foreign".into(),
            child_session_id: "ses-child".into(),
            before_id: "m3-user".into(),
        };
        assert_eq!(
            verify_child_prefix(&foreign, &cut, &good_child, &evidence)
                .unwrap_err()
                .code(),
            "wrong_session"
        );
    }

    #[test]
    fn fabricated_empty_cut_fails_child_verification() {
        let source = accumulate(&three_turns(), PageOrder::Ascending, 100, "ses-parent").unwrap();
        let child = accumulate(&[], PageOrder::Ascending, 100, "ses-child").unwrap();
        let fabricated = VerifiedCut {
            source_session_id: "ses-parent".into(),
            cut_id: "fabricated-user".into(),
            prefix_ids: Vec::new(),
            prefix_digest: user_text_digest(""),
            prefix_len: 0,
        };
        let evidence = ForkEvidence {
            source_session_id: "ses-parent".into(),
            child_session_id: "ses-child".into(),
            before_id: "fabricated-user".into(),
        };
        assert_eq!(
            verify_child_prefix(&source, &fabricated, &child, &evidence)
                .unwrap_err()
                .code(),
            "wrong_cut"
        );
        // Якорь совпал, но отпечаток префикса выдуман.
        let mut forged = fabricated.clone();
        forged.cut_id = "m1-user".into();
        forged.prefix_digest = [0u8; 32];
        let mut evidence = evidence.clone();
        evidence.before_id = "m1-user".into();
        assert_eq!(
            verify_child_prefix(&source, &forged, &child, &evidence)
                .unwrap_err()
                .code(),
            "tampered_binding"
        );
    }

    #[test]
    fn malformed_page_poisons_accumulator_so_retry_cannot_complete() {
        let mut acc = HistoryAccumulator::new(
            "ses-parent",
            HistoryBudgets::default(),
            PageOrder::Ascending,
        );
        let mut bad = assistant("m1-assistant", "answer:same text", 11, true);
        bad["surprise"] = json!("altered content");
        let first = page(
            vec![user("m1-user", "same text", Some("cmd-0001"), 10), bad],
            Some("cursor-0"),
        );
        let error = acc
            .push_page(PageInput {
                reply: &first,
                bytes: first.to_string().len(),
                requested: 2,
                using_cursor: None,
                order: PageOrder::Ascending,
            })
            .unwrap_err();
        assert_eq!(error.code(), "unknown_field");
        // Повтор пустой завершающей страницы не должен «долечить» частичную историю.
        let terminal = page(Vec::new(), None);
        let retry = acc.push_page(PageInput {
            reply: &terminal,
            bytes: terminal.to_string().len(),
            requested: 2,
            using_cursor: None,
            order: PageOrder::Ascending,
        });
        assert_eq!(retry.unwrap_err().code(), "poisoned_accumulator");
        assert_eq!(acc.finish().unwrap_err().code(), "poisoned_accumulator");
    }

    #[test]
    fn oversized_identifier_is_rejected() {
        let mut records = three_turns();
        records[0]["id"] = json!("x".repeat(200));
        assert_eq!(
            accumulate(&records, PageOrder::Ascending, 100, "ses-parent")
                .unwrap_err()
                .code(),
            "unsupported_record"
        );
    }

    fn push_dec(
        acc: &mut HistoryAccumulator,
        reply: &Value,
        requested: usize,
        using: Option<&str>,
    ) -> Result<(), PrefixError> {
        acc.push_page(PageInput {
            reply,
            bytes: reply.to_string().len(),
            requested,
            using_cursor: using,
            order: PageOrder::Descending,
        })
    }

    #[test]
    fn nonempty_page_without_next_is_not_complete_even_when_short() {
        let records = three_turns();
        let wire: Vec<Value> = records.iter().rev().cloned().collect();
        for data in [wire[..2].to_vec(), wire[..1].to_vec()] {
            for cursor in [
                json!({"previous": "opaque-previous"}),
                json!({"previous": "opaque-previous", "next": null}),
                json!({"previous": "opaque-previous", "next": ""}),
            ] {
                let mut acc = HistoryAccumulator::new(
                    "ses-parent",
                    HistoryBudgets::default(),
                    PageOrder::Descending,
                );
                let reply = json!({"data": data.clone(), "cursor": cursor});
                assert_eq!(
                    push_dec(&mut acc, &reply, 2, None).unwrap_err().code(),
                    "missing_cursor"
                );
            }
        }
        // Объекта cursor нет вовсе: конец всё равно не доказан.
        let mut acc = HistoryAccumulator::new(
            "ses-parent",
            HistoryBudgets::default(),
            PageOrder::Descending,
        );
        let reply = json!({"data": wire[..1].to_vec()});
        assert_eq!(
            push_dec(&mut acc, &reply, 2, None).unwrap_err().code(),
            "missing_cursor"
        );
    }

    #[test]
    fn nonempty_page_without_previous_cursor_is_malformed() {
        let records = three_turns();
        let wire: Vec<Value> = records.iter().rev().cloned().collect();
        for cursor in [
            json!({"next": "cursor-0"}),
            json!({"previous": null, "next": "cursor-0"}),
            json!({"previous": "", "next": "cursor-0"}),
        ] {
            let mut acc = HistoryAccumulator::new(
                "ses-parent",
                HistoryBudgets::default(),
                PageOrder::Descending,
            );
            let reply = json!({"data": wire[..2].to_vec(), "cursor": cursor});
            assert_eq!(
                push_dec(&mut acc, &reply, 2, None).unwrap_err().code(),
                "malformed_page"
            );
        }
        // Лишний ключ в объекте курсора протокол не допускает.
        let mut acc = HistoryAccumulator::new(
            "ses-parent",
            HistoryBudgets::default(),
            PageOrder::Descending,
        );
        let reply = json!({
            "data": wire[..2].to_vec(),
            "cursor": {"previous": "opaque-previous", "next": "cursor-0", "order": "desc"},
        });
        assert_eq!(
            push_dec(&mut acc, &reply, 2, None).unwrap_err().code(),
            "unknown_field"
        );
    }

    #[test]
    fn empty_page_proves_completion_only_with_both_null_cursors() {
        let cases = [
            (
                json!({"data": [], "cursor": {"previous": null, "next": null}}),
                None,
            ),
            (
                json!({"data": [], "cursor": {"previous": "opaque-previous", "next": null}}),
                Some("malformed_page"),
            ),
            (
                json!({"data": [], "cursor": {"previous": null, "next": "cursor-0"}}),
                Some("malformed_page"),
            ),
            (
                json!({"data": [], "cursor": {"previous": "opaque-previous", "next": "cursor-0"}}),
                Some("malformed_page"),
            ),
            (json!({"data": []}), Some("malformed_page")),
            (json!({"data": [], "cursor": null}), Some("malformed_page")),
        ];
        for (reply, expected) in cases {
            let mut acc = HistoryAccumulator::new(
                "ses-parent",
                HistoryBudgets::default(),
                PageOrder::Descending,
            );
            match expected {
                None => {
                    push_dec(&mut acc, &reply, 2, None).unwrap();
                    assert!(acc.is_complete());
                    assert!(acc.finish().unwrap().records().is_empty());
                }
                Some(code) => {
                    assert_eq!(
                        push_dec(&mut acc, &reply, 2, None).unwrap_err().code(),
                        code
                    );
                    assert_eq!(acc.finish().unwrap_err().code(), "poisoned_accumulator");
                }
            }
        }
    }

    #[test]
    fn terminal_empty_page_counts_toward_page_budget() {
        let records = three_turns();
        let exact = HistoryBudgets {
            max_pages: 4,
            ..HistoryBudgets::default()
        };
        assert_eq!(
            accumulate_budgets(&records, PageOrder::Descending, 3, "ses-parent", exact)
                .unwrap()
                .records()
                .len(),
            9
        );
        let short = HistoryBudgets {
            max_pages: 3,
            ..HistoryBudgets::default()
        };
        assert_eq!(
            accumulate_budgets(&records, PageOrder::Descending, 3, "ses-parent", short)
                .unwrap_err()
                .code(),
            "budget_exceeded"
        );
    }

    #[test]
    fn raw_finish_must_be_captured_stop_when_present() {
        let records = three_turns();
        for raw in [json!(null), json!(""), json!("length"), json!(7)] {
            let mut changed = records.clone();
            changed[1]["rawFinish"] = raw;
            assert_eq!(
                accumulate(&changed, PageOrder::Ascending, 100, "ses-parent")
                    .unwrap_err()
                    .code(),
                "unsupported_record"
            );
        }
        // finish по-прежнему обязан быть stop: rawFinish его не заменяет.
        let mut changed = records.clone();
        changed[1]["finish"] = json!("length");
        assert_eq!(
            accumulate(&changed, PageOrder::Ascending, 100, "ses-parent")
                .unwrap_err()
                .code(),
            "unsupported_record"
        );
    }

    #[test]
    fn raw_finish_presence_and_value_are_bound_in_the_digest() {
        let records = three_turns();
        let with = accumulate(&records, PageOrder::Descending, 2, "ses-parent").unwrap();
        let mut without_records = records.clone();
        let _ = without_records[1]
            .as_object_mut()
            .unwrap()
            .remove("rawFinish");
        let without = accumulate(&without_records, PageOrder::Descending, 2, "ses-parent").unwrap();
        assert_ne!(with.digest(), without.digest());

        let cut = resolve_settled_cut(
            &with,
            &trusted("ses-parent", "cmd-0003", "m3-user", "third text"),
        )
        .unwrap();
        let child = accumulate(
            &renamed(&without_records[..6], "child"),
            PageOrder::Ascending,
            100,
            "ses-child",
        )
        .unwrap();
        let evidence = ForkEvidence {
            source_session_id: "ses-parent".into(),
            child_session_id: "ses-child".into(),
            before_id: "m3-user".into(),
        };
        assert_eq!(
            verify_child_prefix(&with, &cut, &child, &evidence)
                .unwrap_err()
                .code(),
            "child_mismatch"
        );
    }
}
