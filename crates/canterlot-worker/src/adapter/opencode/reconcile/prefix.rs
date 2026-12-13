//! Полная проверка истории для нативного ответвления: отдельный путь поверх `tail_within`.

use serde_json::Value;
use std::fmt;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRecord {
    pub id: String,
    pub kind: RecordKind,
    pub content_digest: [u8; 32],
    pub command_id: Option<String>,
    pub completed: bool,
    pub idle_outcome: Option<IdleOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullHistory {
    pub session_id: String,
    pub records: Vec<HistoryRecord>,
    pub digest: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedCut {
    pub session_id: String,
    pub command_id: String,
    pub message_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCut {
    pub cut_id: String,
    pub prefix_ids: Vec<String>,
    pub prefix_digest: [u8; 32],
    pub prefix_len: usize,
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
        }
    }
}

impl fmt::Display for PrefixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for PrefixError {}

pub struct HistoryAccumulator {
    session_id: String,
    budgets: HistoryBudgets,
    order: PageOrder,
    complete: bool,
}

impl HistoryAccumulator {
    pub fn new(session_id: impl Into<String>, budgets: HistoryBudgets, order: PageOrder) -> Self {
        Self {
            session_id: session_id.into(),
            budgets,
            order,
            complete: false,
        }
    }

    pub fn is_complete(&self) -> bool {
        self.complete
    }

    pub fn push_page(&mut self, _page: PageInput<'_>) -> Result<(), PrefixError> {
        let _ = (&self.session_id, &self.budgets, self.order);
        Err(PrefixError::UnsupportedRecord)
    }

    pub fn finish(self) -> Result<FullHistory, PrefixError> {
        Err(PrefixError::UnsupportedRecord)
    }
}

pub fn resolve_settled_cut(
    _history: &FullHistory,
    _trusted: &TrustedCut,
) -> Result<VerifiedCut, PrefixError> {
    Err(PrefixError::UnsupportedRecord)
}

pub fn verify_busy_cut(
    _first: &FullHistory,
    _second: &FullHistory,
    _trusted: &TrustedCut,
    _parent_active: Option<bool>,
) -> Result<VerifiedCut, PrefixError> {
    Err(PrefixError::UnsupportedRecord)
}

pub fn assert_stable(first: &FullHistory, second: &FullHistory) -> Result<[u8; 32], PrefixError> {
    let _ = (first, second);
    Err(PrefixError::UnsupportedRecord)
}

pub fn verify_child_prefix(
    _source: &FullHistory,
    _cut: &VerifiedCut,
    _child: &FullHistory,
    _evidence: &ForkEvidence,
) -> Result<ChildVerification, PrefixError> {
    Err(PrefixError::UnsupportedRecord)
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
            "cost": 0.001, "finish": "stop",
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
        match next {
            Some(next) => json!({"data": data, "cursor": {"next": next}}),
            None => json!({"data": data}),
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
        if chunks.is_empty() || chunks.last().is_some_and(|chunk| chunk.len() == size) {
            chunks.push(Vec::new());
        }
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

    fn trusted(session: &str, command: &str, message: Option<&str>) -> TrustedCut {
        TrustedCut {
            session_id: session.into(),
            command_id: command.into(),
            message_id: message.map(str::to_owned),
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
        assert_eq!(history.records.len(), 9);
        let cut = resolve_settled_cut(
            &history,
            &trusted("ses-parent", "cmd-0003", Some("m3-user")),
        )
        .unwrap();
        assert_eq!(cut.cut_id, "m3-user");
        assert_eq!(cut.prefix_len, 6);
        assert_eq!(cut.prefix_ids.len(), 6);
    }

    #[test]
    fn ascending_pagination_matches_descending_digest() {
        let records = three_turns();
        let desc = accumulate(&records, PageOrder::Descending, 4, "ses-parent").unwrap();
        let asc = accumulate(&records, PageOrder::Ascending, 4, "ses-parent").unwrap();
        assert_eq!(desc.digest, asc.digest);
        assert_eq!(assert_stable(&desc, &asc), Ok(desc.digest));
    }

    #[test]
    fn duplicate_identical_text_is_resolved_by_command_binding() {
        let history = accumulate(&three_turns(), PageOrder::Descending, 100, "ses-parent").unwrap();
        let cut = resolve_settled_cut(&history, &trusted("ses-parent", "cmd-0002", None)).unwrap();
        assert_eq!(cut.cut_id, "m2-user");
        assert_eq!(cut.prefix_len, 3);
    }

    #[test]
    fn cut_before_first_turn_is_empty_prefix() {
        let history = accumulate(&three_turns(), PageOrder::Ascending, 3, "ses-parent").unwrap();
        let cut = resolve_settled_cut(
            &history,
            &trusted("ses-parent", "cmd-0001", Some("m1-user")),
        )
        .unwrap();
        assert_eq!(cut.prefix_len, 0);
        assert!(cut.prefix_ids.is_empty());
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
            &trusted("ses-parent", "cmd-0001", Some("m1-user")),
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
        let reply = page(wire, None);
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
            &trusted("ses-parent", "cmd-9999", Some("m2-user")),
        )
        .unwrap_err();
        assert_eq!(error.code(), "tampered_binding");
    }

    #[test]
    fn duplicate_command_metadata_is_ambiguous() {
        let mut records = three_turns();
        records[0]["metadata"]["canterlot_command"] = json!("cmd-0002");
        let history = accumulate(&records, PageOrder::Ascending, 100, "ses-parent").unwrap();
        let error =
            resolve_settled_cut(&history, &trusted("ses-parent", "cmd-0002", None)).unwrap_err();
        assert_eq!(error.code(), "ambiguous_provenance");
    }

    #[test]
    fn non_user_hint_is_a_wrong_cut() {
        let history = accumulate(&three_turns(), PageOrder::Ascending, 100, "ses-parent").unwrap();
        let error = resolve_settled_cut(
            &history,
            &trusted("ses-parent", "cmd-0002", Some("m1-assistant")),
        )
        .unwrap_err();
        assert_eq!(error.code(), "wrong_cut");
    }

    #[test]
    fn untrusted_empty_binding_is_rejected() {
        let history = accumulate(&three_turns(), PageOrder::Ascending, 100, "ses-parent").unwrap();
        let mut binding = trusted("ses-parent", "", None);
        assert_eq!(
            resolve_settled_cut(&history, &binding).unwrap_err().code(),
            "untrusted_binding"
        );
        binding.command_id = "cmd-0002".into();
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
            &trusted("ses-parent", "cmd-1002", Some("b-user")),
            Some(true),
        )
        .unwrap();
        assert_eq!(cut.cut_id, "b-user");
        assert_eq!(cut.prefix_len, 3);
        // Активность второго сервера ничего не доказывает.
        assert_eq!(
            verify_busy_cut(
                &first,
                &second,
                &trusted("ses-parent", "cmd-1002", Some("b-user")),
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
                &trusted("ses-parent", "cmd-1002", Some("b-user")),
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
                &trusted("ses-parent", "cmd-1002", Some("b-user")),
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
                &trusted("ses-parent", "cmd-1002", Some("b-user")),
                Some(true)
            )
            .unwrap_err()
            .code(),
            "missing_succeeded_idle"
        );

        let mut after = turn("a", "settled text", "cmd-1001", 10);
        after.push(user("b-user", "busy text", Some("cmd-1002"), 20));
        after.extend(turn("c", "later text", "cmd-1003", 30));
        // Граница занятого пути обязана быть последней записью.
        let history = accumulate(&after, PageOrder::Ascending, 100, "ses-parent").unwrap();
        assert_eq!(
            verify_busy_cut(
                &history,
                &history,
                &trusted("ses-parent", "cmd-1002", Some("b-user")),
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
        let cut = resolve_settled_cut(&source, &trusted("ses-parent", "cmd-0003", Some("m3-user")))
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
        let cut = resolve_settled_cut(&source, &trusted("ses-parent", "cmd-0003", Some("m3-user")))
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
        let cut = resolve_settled_cut(&source, &trusted("ses-parent", "cmd-0003", Some("m3-user")))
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
    fn refork_resolves_by_metadata_when_old_hint_is_absent() {
        let records = three_turns();
        let source = accumulate(&records, PageOrder::Ascending, 100, "ses-parent").unwrap();
        let first_cut =
            resolve_settled_cut(&source, &trusted("ses-parent", "cmd-0002", Some("m2-user")))
                .unwrap();
        let mut gen_records = renamed(&records[..3], "gen1");
        gen_records[0]["metadata"]["canterlot_command"] = json!("cmd-0001");
        gen_records.extend(turn("g1m2", "own text", "cmd-2002", 40));
        let gen1 = accumulate(&gen_records, PageOrder::Ascending, 2, "ses-gen1").unwrap();
        // Старый id родителя в этом поколении отсутствует: решает только метаданная привязка.
        let cut =
            resolve_settled_cut(&gen1, &trusted("ses-gen1", "cmd-2002", Some("m2-user"))).unwrap();
        assert_eq!(cut.cut_id, "g1m2-user");
        assert_eq!(cut.prefix_len, 3);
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
}
