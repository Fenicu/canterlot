//! Проверенный снимок сессии Pi: чистая проверка байтов журнала без запуска Pi.
//! Доверенные ожидания (id/cwd, лист, курсор, якорь, отпечаток) даёт вызывающий:
//! байты сами по себе активную границу и покой процесса не доказывают.

use std::fmt;

/// Предел размера журнала снимка: больше — отказ, не усечение.
pub const MAX_CHECKPOINT_BYTES: usize = 4 * 1024 * 1024;
/// Предел числа записей после заголовка.
pub const MAX_CHECKPOINT_ENTRIES: usize = 4096;
/// Единственная поддерживаемая версия заголовка Pi 1.10.0.
pub const SUPPORTED_HEADER_VERSION: u64 = 3;

/// SHA-256 точного текста пользовательского ввода: конкатенация текстовых блоков.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UserInputFingerprint(pub [u8; 32]);

/// Отпечаток именно переданного текста; сверка идёт по записи якоря, не поиском по тексту.
pub fn user_input_fingerprint(_text: &str) -> UserInputFingerprint {
    UserInputFingerprint([0; 32])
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
    IncompletePair,
    AnchorNotFound,
    AnchorNotUser,
    AnchorParentMismatch,
    AnchorFingerprintMismatch,
    CursorNotFound,
    CursorAfterAnchor,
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
            Self::IncompletePair => "pi checkpoint message pairs are incomplete",
            Self::AnchorNotFound => "pi checkpoint anchor entry is not found",
            Self::AnchorNotUser => "pi checkpoint anchor entry is not a user message",
            Self::AnchorParentMismatch => "pi checkpoint anchor parent does not match",
            Self::AnchorFingerprintMismatch => "pi checkpoint anchor fingerprint does not match",
            Self::CursorNotFound => "pi checkpoint append cursor is not found",
            Self::CursorAfterAnchor => "pi checkpoint append cursor is not before the anchor",
            Self::DoubleCandidateAfterCursor => {
                "pi checkpoint has another user candidate after the append cursor"
            }
            Self::DigestMismatch => "pi checkpoint digest does not match",
            Self::CutMismatch => "pi checkpoint cut does not match",
        })
    }
}

impl std::error::Error for CheckpointError {}

/// Проверить снимок завершённого хода: одна активная цепочка, только текст, пары завершены.
pub fn validate_settled_snapshot(
    _bytes: &[u8],
    _expected: &SnapshotExpectation<'_>,
) -> Result<SettledSnapshot, CheckpointError> {
    Err(CheckpointError::MalformedLine)
}

/// Вывести исключающий префикс до якоря из проверенного снимка.
pub fn derive_prefix_before(
    _bytes: &[u8],
    _expected: &SnapshotExpectation<'_>,
    _cursor: AppendCursor<'_>,
    _anchor: &UserAnchor<'_>,
) -> Result<PrefixCut, CheckpointError> {
    Err(CheckpointError::MalformedLine)
}

/// Полная SettledSnapshot уже есть полный контрольный снимок для бокового хода:
/// издатель повторно проверяет её этими байтами сразу перед публикацией и запуском.
pub fn verify_snapshot_again(
    _bytes: &[u8],
    _snapshot: &SettledSnapshot,
) -> Result<(), CheckpointError> {
    Err(CheckpointError::DigestMismatch)
}

/// Повторно вывести префикс и сверить все поля с ранее выведенным срезом.
pub fn verify_prefix_again(
    _bytes: &[u8],
    _expected: &SnapshotExpectation<'_>,
    _cursor: AppendCursor<'_>,
    _anchor: &UserAnchor<'_>,
    _cut: &PrefixCut,
) -> Result<(), CheckpointError> {
    Err(CheckpointError::DigestMismatch)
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
}
