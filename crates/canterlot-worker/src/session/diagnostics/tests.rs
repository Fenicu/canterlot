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
