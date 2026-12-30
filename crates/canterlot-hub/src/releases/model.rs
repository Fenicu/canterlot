//! Чистые типы и проверки обещаний выпуска. В историю и снимки попадают только
//! явные поля выпуска; тексты чата и заметки доски сюда не передаются.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::session_tools::{ToolError, ToolErrorCode};

pub const MAX_MEMBERS: usize = 100;
pub const MAX_PROMISE_BYTES: usize = 32768;
pub const MAX_HISTORY: i64 = 200;
/// Ограниченный запас для финализации решений и терминальных переходов.
pub const MAX_FINAL_HISTORY: i64 = MAX_HISTORY + 4;
pub const MAX_HISTORY_LIMIT: i64 = 50;
pub const DEFAULT_HISTORY_LIMIT: i64 = 20;
pub const MAX_HISTORY_BYTES: usize = 32768;
pub const MAX_EVIDENCE_PER_REVISION: i64 = 200;
pub const MAX_REASON_CHARS: usize = 512;
pub const MAX_NOTE_BYTES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseState {
    Draft,
    Agreed,
    InProgress,
    Ready,
    Published,
    Closed,
    Cancelled,
}

impl ReleaseState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Agreed => "agreed",
            Self::InProgress => "in_progress",
            Self::Ready => "ready",
            Self::Published => "published",
            Self::Closed => "closed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "draft" => Self::Draft,
            "agreed" => Self::Agreed,
            "in_progress" => Self::InProgress,
            "ready" => Self::Ready,
            "published" => Self::Published,
            "closed" => Self::Closed,
            "cancelled" => Self::Cancelled,
            _ => return None,
        })
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Closed | Self::Cancelled)
    }

    pub fn allows_promise_change(self) -> bool {
        matches!(
            self,
            Self::Draft | Self::Agreed | Self::InProgress | Self::Ready
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberSnapshot {
    pub title: String,
    #[serde(default)]
    pub acceptance: Option<String>,
    #[serde(default)]
    pub task_id: Option<Uuid>,
    #[serde(default)]
    pub revision: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromiseSnapshot {
    pub version: String,
    pub goal: String,
    #[serde(default)]
    pub tasks: Vec<MemberSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberInput {
    pub title: String,
    #[serde(default)]
    pub acceptance: Option<String>,
    #[serde(default)]
    pub task_id: Option<Uuid>,
    #[serde(default)]
    pub revision: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalOperation {
    Freeze,
    Change,
}

impl ProposalOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Freeze => "freeze",
            Self::Change => "change",
        }
    }
}

/// Точная карточка решения владельца: до и после обещания и их разница.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseProposal {
    pub release_id: Uuid,
    pub operation: ProposalOperation,
    pub base_revision: i64,
    pub reason: String,
    #[serde(default)]
    pub before: Option<PromiseSnapshot>,
    pub after: PromiseSnapshot,
    pub diff: Value,
    pub content_hash: String,
}

pub fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::with_message(ToolErrorCode::InvalidArguments, message)
}

pub fn conflict(message: impl Into<String>) -> ToolError {
    ToolError::with_message(ToolErrorCode::ReleaseConflict, message)
}

pub fn hidden() -> ToolError {
    ToolError::new(ToolErrorCode::ReleaseNotFound)
}

pub fn normalize_line(text: &str) -> Result<String, ToolError> {
    let value: String = text.trim().nfc().collect();
    if value.is_empty() || value.chars().count() > 200 || value.chars().any(char::is_control) {
        return Err(invalid(
            "Expected a single-line version or title (1-200 characters)",
        ));
    }
    Ok(value)
}

pub fn normalize_build_id(text: &str) -> Result<String, ToolError> {
    let value: String = text.trim().nfc().collect();
    if value.is_empty() || value.chars().count() > 200 || value.chars().any(char::is_control) {
        return Err(invalid(
            "Expected a single-line build id (1-200 characters)",
        ));
    }
    Ok(value)
}

pub fn normalize_prose(text: &str, max: usize) -> Result<String, ToolError> {
    let value = text.trim();
    if value.is_empty() || value.len() > max || value.contains('\0') {
        return Err(invalid("Empty, invalid or oversized goal or acceptance"));
    }
    Ok(value.to_owned())
}

pub fn normalize_note(text: &str) -> Result<String, ToolError> {
    let value = text.trim();
    if value.is_empty() || value.len() > MAX_NOTE_BYTES || value.contains('\0') {
        return Err(invalid("Empty, invalid or oversized evidence note"));
    }
    Ok(value.to_owned())
}

pub fn normalize_reason(text: Option<&str>) -> Result<String, ToolError> {
    let Some(text) = text else {
        return Ok(String::new());
    };
    let value = text.trim();
    if value.contains('\0') || value.chars().count() > MAX_REASON_CHARS {
        return Err(invalid(
            "The reason is invalid or longer than 512 characters",
        ));
    }
    Ok(value.to_owned())
}

pub fn validate_key(key: &str) -> Result<(), ToolError> {
    if key.trim().is_empty() || key.len() > 256 {
        return Err(invalid("Expected a key of 1-256 bytes"));
    }
    Ok(())
}

pub fn normalize_member(input: &MemberInput) -> Result<MemberSnapshot, ToolError> {
    Ok(MemberSnapshot {
        title: normalize_line(&input.title)?,
        acceptance: input
            .acceptance
            .as_deref()
            .map(|text| normalize_prose(text, 2048))
            .transpose()?,
        task_id: input.task_id,
        revision: input.revision,
    })
}

/// Проверяет форму обещания и возвращает точный снимок в пределах общего лимита.
pub fn build_snapshot(
    project_id: Option<Uuid>,
    version: &str,
    goal: &str,
    members: &[MemberInput],
) -> Result<PromiseSnapshot, ToolError> {
    if members.len() > MAX_MEMBERS {
        return Err(invalid("At most 100 tasks"));
    }
    let mut seen = BTreeSet::new();
    let mut tasks = Vec::with_capacity(members.len());
    for member in members {
        let mut normalized = normalize_member(member)?;
        match (normalized.task_id, normalized.revision) {
            (None, None) => (),
            (Some(id), Some(rev)) if rev > 0 && project_id.is_some() => {
                if !seen.insert(id) {
                    return Err(invalid("Duplicate task_id"));
                }
            }
            _ => {
                return Err(invalid(
                    "A board link requires project_id, task_id and revision",
                ));
            }
        }
        normalized.title = normalize_line(&normalized.title)?;
        tasks.push(normalized);
    }
    let snapshot = PromiseSnapshot {
        version: normalize_line(version)?,
        goal: normalize_prose(goal, 4096)?,
        tasks,
    };
    check_snapshot_size(&snapshot)?;
    Ok(snapshot)
}

pub fn check_snapshot_size(snapshot: &PromiseSnapshot) -> Result<(), ToolError> {
    if snapshot.tasks.len() > MAX_MEMBERS {
        return Err(invalid("At most 100 tasks"));
    }
    let bytes =
        serde_json::to_vec(snapshot).map_err(|_| ToolError::new(ToolErrorCode::Internal))?;
    if bytes.len() > MAX_PROMISE_BYTES {
        return Err(invalid(format!(
            "Release promise is larger than {MAX_PROMISE_BYTES} bytes"
        )));
    }
    Ok(())
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn same_member(left: &MemberSnapshot, right: &MemberSnapshot) -> bool {
    left.title == right.title
        && left.acceptance == right.acceptance
        && left.task_id == right.task_id
        && left.revision == right.revision
}

fn task_changes(before: &[MemberSnapshot], after: &[MemberSnapshot]) -> Vec<Value> {
    let mut used = vec![false; before.len()];
    let mut changes = Vec::new();
    for (after_position, new) in after.iter().enumerate() {
        let key_matches = |old: &MemberSnapshot| match (old.task_id, new.task_id) {
            (Some(left), Some(right)) => left == right,
            (None, None) => old.title == new.title,
            _ => false,
        };
        let exact = before
            .iter()
            .enumerate()
            .position(|(index, old)| !used[index] && key_matches(old) && same_member(old, new));
        let found = exact.or_else(|| {
            before
                .iter()
                .enumerate()
                .position(|(index, old)| !used[index] && key_matches(old))
        });
        match found {
            Some(index) => {
                used[index] = true;
                let old = &before[index];
                if !same_member(old, new) {
                    changes.push(json!({
                        "change": "changed",
                        "before": old,
                        "after": new,
                        "before_position": index,
                        "after_position": after_position,
                    }));
                } else if index != after_position {
                    changes.push(json!({
                        "change": "moved",
                        "before": old,
                        "after": new,
                        "before_position": index,
                        "after_position": after_position,
                    }));
                }
            }
            None => changes.push(json!({
                "change": "added",
                "after": new,
                "after_position": after_position,
            })),
        }
    }
    for (index, old) in before.iter().enumerate() {
        if !used[index] {
            changes.push(json!({
                "change": "removed",
                "before": old,
                "before_position": index,
            }));
        }
    }
    changes
}

pub fn diff_payload(before: Option<&PromiseSnapshot>, after: &PromiseSnapshot) -> Value {
    let old_tasks: &[MemberSnapshot] = before.map_or(&[], |snapshot| snapshot.tasks.as_slice());
    json!({
        "version": {
            "before": before.map(|snapshot| snapshot.version.clone()),
            "after": after.version,
        },
        "goal": {
            "before": before.map(|snapshot| snapshot.goal.clone()),
            "after": after.goal,
        },
        "tasks": task_changes(old_tasks, &after.tasks),
    })
}

pub fn proposal_hash(
    operation: ProposalOperation,
    base_revision: i64,
    before: Option<&PromiseSnapshot>,
    after: &PromiseSnapshot,
) -> Result<String, ToolError> {
    let bytes = serde_json::to_vec(&(operation, base_revision, before, after))
        .map_err(|_| ToolError::new(ToolErrorCode::Internal))?;
    Ok(sha256_hex(&bytes))
}

pub fn history_limit(value: Option<i64>) -> Result<i64, ToolError> {
    let limit = value.unwrap_or(DEFAULT_HISTORY_LIMIT);
    if !(1..=MAX_HISTORY_LIMIT).contains(&limit) {
        return Err(invalid(format!(
            "history_limit must be between 1 and {MAX_HISTORY_LIMIT}"
        )));
    }
    Ok(limit)
}
