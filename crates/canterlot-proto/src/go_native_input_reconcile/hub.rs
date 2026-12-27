//! У хаба нет позиции Ready в SJ. Эти границы применимы только к ответу
//! Control и не дают хабу проверять IPC от имени воркера.

use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalMinimum {
    pub journal_id: String,
    pub last_seq: u64,
}

impl JournalMinimum {
    pub fn from_launch(
        journal_id: String,
        applied: i64,
        hello: Option<&JournalCursor>,
    ) -> Option<Self> {
        if applied <= 0 || !canonical_uuid(&journal_id) {
            return None;
        }
        let mut last_seq = u64::try_from(applied).ok()?;
        if let Some(cursor) = hello {
            if cursor.journal_id != journal_id || !valid_cursor(cursor) {
                return None;
            }
            last_seq = last_seq.max(cursor.last_seq);
        }
        Some(Self {
            journal_id,
            last_seq,
        })
    }
}

/// Сохранённая копия Hello должна согласовываться с ответом на этот же
/// поток. Подтверждение хаба не заменяет отсутствие курсора у воркера.
pub fn hello_consistent(cursor: &JournalCursor, committed: u64) -> bool {
    valid_cursor(cursor)
        && (cursor.acked_seq_known_to_worker..=cursor.last_seq).contains(&committed)
}

pub struct HubObservation {
    inner: Observation,
    cj_minimum: u64,
}

impl HubObservation {
    pub fn new(
        release: ReleaseGates,
        original: Original<'_, &JournalMinimum>,
        cj_minimum: &JournalMinimum,
        current: Negotiation<'_>,
        observation_id: &str,
    ) -> Option<Self> {
        let sj = original.sj;
        if cj_minimum.journal_id != original.cj.journal_id
            || cj_minimum.last_seq < original.cj.last_seq
            || [cj_minimum.last_seq, sj.last_seq]
                .iter()
                .any(|&seq| seq == 0 || i64::try_from(seq).is_err())
        {
            return None;
        }
        Some(Self {
            inner: Observation::build(
                release,
                original,
                current,
                observation_id,
                &sj.journal_id,
                sj.last_seq,
            )?,
            cj_minimum: cj_minimum.last_seq,
        })
    }

    pub fn matches_control_request(&self, request: &GoNativeInputReconcileRequest) -> bool {
        self.inner.matches_control_request(request)
    }

    pub fn control_reply(&self, reply: &GoNativeInputReconcileReply) -> Option<Disposition> {
        if reply
            .cj
            .as_ref()
            .is_some_and(|cj| cj.last_seq < self.cj_minimum)
        {
            return None;
        }
        self.inner.control_reply(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applied_minimum_does_not_invent_or_replace_a_snapshot() {
        let id = "00000000-0000-0000-0000-000000000001".to_owned();
        let cursor = JournalCursor {
            journal_id: id.clone(),
            first_stored_seq: 4,
            last_seq: 7,
            acked_seq_known_to_worker: 3,
        };
        assert!(!hello_consistent(&cursor, 2));
        assert!(hello_consistent(&cursor, 3));
        assert!(!hello_consistent(&cursor, 8));
        let bound = |seq| JournalMinimum::from_launch(id.clone(), seq, Some(&cursor));
        assert!(bound(0).is_none());
        assert_eq!(bound(4).unwrap().last_seq, 7);
        assert_eq!(bound(9).unwrap().last_seq, 9);
        assert_eq!(cursor.last_seq, 7);
        assert!(JournalMinimum::from_launch(id.clone(), -1, None).is_none());
        assert_eq!(
            JournalMinimum::from_launch(id, 3, None).unwrap().last_seq,
            3
        );
    }
}
