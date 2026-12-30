use super::*;
use canterlot_proto::worker::v1::DiagnosticCode;

#[test]
fn reopening_an_idle_worker_retires_expired_facts_on_disk() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Outbox::new(Uuid::now_v7(), Uuid::now_v7());
    let origin = Uuid::now_v7();
    let now = crate::machine::now_ms();
    for at in [1, now] {
        store.record(origin, DiagnosticCode::JournalWithheld, 1, at);
    }
    store.publish(root.path()).unwrap();
    sweep(root.path()).unwrap();
    let reopened = load(root.path()).unwrap().unwrap();
    assert_eq!(reopened.lost, 1);
    assert_eq!(reopened.facts.len(), 1);
    assert_eq!(reopened.facts[0].observed_at_ms, now);
}
#[test]
fn bounded_backlog_does_not_change_the_inflight_count() {
    let a = Uuid::now_v7();
    let mut store = Outbox::new(Uuid::now_v7(), Uuid::now_v7());
    store.record(a, DiagnosticCode::Connected, 1, 1);
    let first = store.prepare(a).unwrap();
    for _ in 0..LIMIT + 2 {
        store.record(a, DiagnosticCode::JournalWithheld, 3, 1);
    }
    assert_eq!(store.facts.len(), LIMIT);
    assert_eq!(store.prepare(a).unwrap(), first);
    store.ack(
        a,
        &DiagnosticAck {
            connection_id: a.to_string(),
            seq: first.seq,
            accepted: true,
        },
    );
    let next = store.prepare(a).unwrap();
    assert_eq!(next.lost, 6);
    assert_eq!(next.seq, first.seq + 1);
    assert_eq!(next, store.prepare(a).unwrap());
}

#[test]
fn expired_pending_conserves_sequence_and_losses_without_reusing_stale_origin() {
    let a = Uuid::now_v7();
    let b = Uuid::now_v7();
    let mut store = Outbox::new(Uuid::now_v7(), Uuid::now_v7());
    store.lost = 2;
    store.record(a, DiagnosticCode::JournalRefused, 7, 1);
    let first = store.prepare(a).unwrap();
    assert!(store.expire());
    let gap = store.prepare(b).unwrap();
    assert_eq!(gap.seq, first.seq);
    assert_eq!(gap.code(), DiagnosticCode::Gap);
    assert_eq!(gap.origin, b.to_string());
    assert_eq!(gap.lost, 9);
    assert!(!store.expire());
}

#[test]
fn ack_from_replaced_link_does_not_consume_current_batch() {
    let mut store = Outbox::new(Uuid::now_v7(), Uuid::now_v7());
    let a = Uuid::now_v7();
    let b = Uuid::now_v7();
    store.record(a, DiagnosticCode::Connected, 1, 1);
    let first = store.prepare(a).unwrap();
    let ack = DiagnosticAck {
        connection_id: a.to_string(),
        seq: first.seq,
        accepted: true,
    };
    store.ack(b, &ack);
    let next = store.prepare(b).unwrap();
    assert_eq!(next.origin, first.origin);
    assert_eq!(next.seq, first.seq);
    assert_ne!(next.connection_id, first.connection_id);
    store.ack(
        b,
        &DiagnosticAck {
            connection_id: b.to_string(),
            ..ack
        },
    );
    assert!(store.prepare(b).is_none());
}
