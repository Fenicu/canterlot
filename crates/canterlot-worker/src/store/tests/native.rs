use super::*;
use canterlot_proto::worker::v1::{
    DeliverInput, GoNativeExecutionBinding, GoNativeInput, GoPricing,
};

fn id(slot: u8) -> String {
    format!("00000000-0000-0000-0000-{slot:012x}")
}

fn native() -> Command {
    Command {
        command_id: id(1),
        dispatch_attempt: 1,
        execution_id: id(2),
        execution_generation: 1,
        kind: Some(command::Kind::GoNativeInput(GoNativeInput {
            binding: Some(GoNativeExecutionBinding {
                profile_name: "demo-native".into(),
                harness: "opencode".into(),
                native_profile_id: id(3),
                native_revision: id(4),
                usage_source: "demo-reader".into(),
                source_profile_id: id(5),
                source_binding_revision: id(6),
                account_revision: 1,
                pair_generation: 2,
                approval_request_id: id(7),
                restore_generation: id(8),
                target_machine_id: id(9),
                model: "opencode-go/deepseek-v4.1-flash".into(),
                pricing: GoPricing::Paid as i32,
            }),
            input: Some(DeliverInput {
                conversation_id: id(10),
                input_id: id(11),
                ..Default::default()
            }),
        })),
    }
}

fn activated() -> (TempDir, WorkerStore) {
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    store
        .set_restore_generation(Uuid::parse_str(&id(8)).unwrap())
        .unwrap();
    activate(&mut store);
    (dir, store)
}

fn activate(store: &mut WorkerStore) {
    store
        .activate_named_go_local_opt_in(NamedGoLocalOptInAuthorized::for_test())
        .unwrap();
}

fn admit(store: &mut WorkerStore, cmd: &Command) -> Result<Accept, StoreError> {
    store.accept_native_command(cmd, true)
}

#[test]
fn t11_native_store_recovers_every_append_boundary() {
    for point in [AppendPoint::Inbox, AppendPoint::Cj, AppendPoint::Receipt] {
        let (dir, mut store) = activated();
        let cmd = native();
        assert!(canterlot_proto::go_native_execution::valid_command(&cmd));
        store.crash_after = Some(point);
        assert!(catch_unwind(AssertUnwindSafe(|| admit(&mut store, &cmd))).is_err());
        assert_eq!(
            store.inbox.last_seq(),
            1,
            "{point:?} never reached the native inbox"
        );
        drop(store);
        let mut store = WorkerStore::open(dir.path()).unwrap();
        assert_eq!(store.cj.last_seq(), 1);
        assert_eq!(
            store.inbox_command(&cmd.command_id, 1).unwrap(),
            Some(cmd.clone())
        );
        assert_eq!(admit(&mut store, &cmd).unwrap(), Accept::Duplicate);
    }
}

#[test]
fn t12_native_opt_in_requires_drain_and_leaves_v4_barrier() {
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    let generation = Uuid::parse_str(&id(8)).unwrap();
    store.set_restore_generation(generation).unwrap();
    let marker = dir.path().join(READER_ROLLBACK_INTENT);
    fs::write(&marker, "").unwrap();
    let before = fs::read(dir.path().join("hub.toml")).unwrap();
    activate(&mut store);
    assert_eq!(fs::read(dir.path().join("hub.toml")).unwrap(), before);
    fs::remove_file(marker).unwrap();
    let mut ordinary = native();
    ordinary.kind = Some(command::Kind::CancelInput(CancelInput::default()));
    assert!(matches!(
        store.accept_command(&ordinary).unwrap(),
        Accept::Stored { .. }
    ));
    activate(&mut store);
    assert_eq!(fs::read(dir.path().join("hub.toml")).unwrap(), before);
    store.mark_terminal(&ordinary.command_id, 1).unwrap();
    activate(&mut store);
    assert_eq!(
        fs::read_to_string(dir.path().join("hub.toml")).unwrap(),
        format!("restore_generation = {{ version = 4, uuid = \"{generation}\" }}\n")
    );
    assert_eq!(
        fs::read(dir.path().join(READER_FLOOR_WITNESS)).unwrap(),
        b"version = 4\n"
    );
}

#[test]
fn t13_native_receipt_and_tombstone_block_ordinary_collision() {
    let (dir, mut store) = activated();
    let cmd = native();
    assert!(matches!(
        admit(&mut store, &cmd).unwrap(),
        Accept::Stored { .. }
    ));
    let mut ordinary = cmd.clone();
    ordinary.kind = Some(command::Kind::CancelInput(CancelInput::default()));
    for attempt in [1, 2] {
        ordinary.dispatch_attempt = attempt;
        assert_eq!(store.accept_command(&ordinary).unwrap(), Accept::Collision);
    }
    store.mark_terminal(&cmd.command_id, 1).unwrap();
    assert_eq!(
        store
            .forget_receipts(&[cmd.execution_id.clone()], &id(12))
            .unwrap(),
        1
    );
    drop(store);
    let mut store = WorkerStore::open(dir.path()).unwrap();
    assert_eq!(store.accept_command(&ordinary).unwrap(), Accept::Collision);
    assert_eq!(admit(&mut store, &cmd).unwrap(), Accept::Collision);
}

#[test]
fn t14_native_retry_pins_and_terminal_state_are_immutable() {
    let (dir, mut store) = activated();
    let mut cmd = native();
    assert!(matches!(
        admit(&mut store, &cmd).unwrap(),
        Accept::Stored { .. }
    ));
    cmd.dispatch_attempt = 2;
    let mut changed = cmd.clone();
    changed.execution_id = id(19);
    assert_eq!(admit(&mut store, &changed).unwrap(), Accept::Collision);
    changed.execution_id = cmd.execution_id.clone();
    changed.execution_generation += 1;
    assert_eq!(admit(&mut store, &changed).unwrap(), Accept::Collision);
    assert!(matches!(
        admit(&mut store, &cmd).unwrap(),
        Accept::Redelivered { .. }
    ));
    store.mark_terminal(&cmd.command_id, 2).unwrap();
    cmd.dispatch_attempt = 3;
    assert!(!matches!(
        admit(&mut store, &cmd).unwrap(),
        Accept::Redelivered { .. }
    ));
    drop(store);
    let store = WorkerStore::open(dir.path()).unwrap();
    assert_eq!(store.cj.last_seq(), 2);
    assert!(store.inbox_command(&cmd.command_id, 3).unwrap().is_none());
}

#[test]
fn t15_native_pending_rejection_is_repaired_once() {
    for post_store in [false, true] {
        let (dir, mut store) = activated();
        let mut cmd = native();
        let reason = if post_store {
            assert!(matches!(
                admit(&mut store, &cmd).unwrap(),
                Accept::Stored { .. }
            ));
            "local_native_source_changed"
        } else {
            cmd.execution_generation = 0;
            "unsupported_command"
        };
        store.crash_after = Some(AppendPoint::Receipt);
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                if post_store {
                    store
                        .append_cj_fact(record_body::Body::CommandRejected(CommandRejected {
                            command_id: cmd.command_id.clone(),
                            dispatch_attempt: 1,
                            reason: reason.into(),
                        }))
                        .unwrap();
                } else {
                    admit(&mut store, &cmd).unwrap();
                }
            }))
            .is_err()
        );
        assert_eq!(store.cj.last_seq(), u64::from(post_store));
        drop(store);
        for _ in 0..2 {
            let reopened = WorkerStore::open(dir.path()).unwrap();
            let records = reopened.cj_records_from(1, MAX_MESSAGE_BYTES).unwrap();
            assert_eq!(records.len(), 1 + usize::from(post_store));
            assert!(matches!(
                records.last().unwrap().body.as_ref().and_then(|b| b.body.as_ref()),
                Some(record_body::Body::CommandRejected(fact)) if fact.reason == reason
            ));
            assert!(
                reopened
                    .command_state(&cmd.command_id)
                    .unwrap()
                    .unwrap()
                    .terminal
            );
        }
    }
}
