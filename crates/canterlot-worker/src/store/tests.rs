use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};

use canterlot_proto::worker::v1::{CancelInput, command};
use tempfile::TempDir;

use super::*;

fn private_dir() -> TempDir {
    use std::os::unix::fs::PermissionsExt;
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AppendPoint {
    Inbox,
    Cj,
    Receipt,
    InboxAck,
    InboxCompact,
}

/// Точки обрыва при перезаписи журнала квитанций.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RewritePoint {
    BeforeRename,
    AfterOldMoved,
    AfterNewMoved,
}

thread_local! {
    static OPEN_CRASH_AFTER: Cell<Option<AppendPoint>> = const { Cell::new(None) };
}

pub(super) fn take_open_crash_point() -> Option<AppendPoint> {
    OPEN_CRASH_AFTER.take()
}

impl WorkerStore {
    pub(super) fn after_append(&self, point: AppendPoint) {
        assert_ne!(self.crash_after, Some(point), "simulated crash");
    }

    pub(super) fn after_rewrite_step(&self, point: RewritePoint) {
        assert_ne!(self.rewrite_crash, Some(point), "simulated rewrite crash");
    }
}

fn recover_after_crash(point: AppendPoint, rejected: bool, repair_crashes: &[AppendPoint]) {
    let dir = private_dir();
    let cmd = Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 3,
        kind: (!rejected).then(|| command::Kind::CancelInput(CancelInput::default())),
        ..Default::default()
    };
    let mut store = WorkerStore::open(dir.path()).unwrap();
    let journal_id = store.cj_journal_id().unwrap();
    store.crash_after = Some(point);
    assert!(catch_unwind(AssertUnwindSafe(|| store.accept_command(&cmd))).is_err());
    assert_eq!(store.inbox.last_seq(), u64::from(!rejected));
    assert_eq!(store.cj.last_seq(), u64::from(point != AppendPoint::Inbox));
    assert_eq!(
        store.receipts.last_seq(),
        u64::from(point == AppendPoint::Receipt)
    );
    drop(store);

    for &repair_point in repair_crashes {
        OPEN_CRASH_AFTER.set(Some(repair_point));
        assert!(catch_unwind(|| WorkerStore::open(dir.path())).is_err());
        assert_eq!(open_journal(&dir.path().join("cj")).unwrap().last_seq(), 1);
        assert_eq!(
            open_journal(&dir.path().join("receipts"))
                .unwrap()
                .last_seq(),
            u64::from(repair_point == AppendPoint::Receipt)
        );
    }

    let mut store = WorkerStore::open(dir.path()).unwrap();
    assert_eq!(store.cj_journal_id().unwrap(), journal_id);
    let facts = store.cj_records_from(1, usize::MAX).unwrap();
    assert_eq!(facts.len(), 1);
    assert_eq!(facts[0].seq, 1);
    if rejected {
        assert_eq!(
            facts[0].body.as_ref().unwrap().body,
            Some(record_body::Body::CommandRejected(CommandRejected {
                command_id: cmd.command_id.clone(),
                dispatch_attempt: cmd.dispatch_attempt,
                reason: "unsupported_command".into(),
            }))
        );
    } else {
        assert!(matches!(
            &facts[0].body.as_ref().unwrap().body,
            Some(record_body::Body::CommandStored(CommandStored { command_id, dispatch_attempt, machine_time_ms }))
                if command_id == &cmd.command_id && *dispatch_attempt == cmd.dispatch_attempt
                    && *machine_time_ms > 0 && *machine_time_ms <= super::machine_time_ms()
        ));
    }
    let receipts = store.receipts.read_from(1, usize::MAX).unwrap();
    assert_eq!(receipts.len(), 1);
    let receipt: ReceiptEntry =
        toml::from_str(std::str::from_utf8(&receipts[0].payload).unwrap()).unwrap();
    assert_eq!(receipt.command_id.to_string(), cmd.command_id);
    assert_eq!(receipt.attempt, cmd.dispatch_attempt);
    assert_eq!(matches!(receipt.class, ReceiptClass::Rejected), rejected);

    let mut redelivery = cmd.clone();

    redelivery.kind = if rejected {
        Some(command::Kind::CancelInput(CancelInput::default()))
    } else {
        None
    };
    assert_eq!(
        store.accept_command(&redelivery).unwrap(),
        Accept::Duplicate
    );
    assert_eq!(store.cj.last_seq(), 1);
    assert_eq!(store.receipts.last_seq(), 1);
    let inbox = store.inbox.read_from(1, usize::MAX).unwrap();
    assert_eq!(inbox.len(), usize::from(!rejected));
    if !rejected {
        assert_eq!(Command::decode(inbox[0].payload.as_slice()).unwrap(), cmd);
    }
    drop(store);

    let mut store = WorkerStore::open(dir.path()).unwrap();
    assert_eq!(store.cj.last_seq(), 1);
    assert_eq!(store.receipts.last_seq(), 1);
    store.on_cj_ack(1).unwrap();
    drop(store);
    let mut store = WorkerStore::open(dir.path()).unwrap();
    assert_eq!(
        store.accept_command(&redelivery).unwrap(),
        Accept::Duplicate
    );
    assert_eq!(store.cj.first_seq(), 2);
    assert_eq!(store.cj.last_seq(), 1);
    assert_eq!(store.inbox.last_seq(), u64::from(!rejected));
    assert_eq!(store.receipts.last_seq(), 1);
}

#[test]
fn crash_after_inbox_append_is_reconciled() {
    recover_after_crash(AppendPoint::Inbox, false, &[]);
}

#[test]
fn crash_after_stored_cj_append_is_reconciled() {
    recover_after_crash(AppendPoint::Cj, false, &[]);
}

#[test]
fn crash_after_stored_receipt_append_is_reconciled() {
    recover_after_crash(AppendPoint::Receipt, false, &[]);
}

#[test]
fn crash_after_rejected_cj_append_is_reconciled() {
    recover_after_crash(AppendPoint::Cj, true, &[]);
}

#[test]
fn crash_after_rejected_receipt_append_is_reconciled() {
    recover_after_crash(AppendPoint::Receipt, true, &[]);
}

#[test]
fn crash_after_reconciled_cj_append_is_reconciled() {
    recover_after_crash(AppendPoint::Inbox, false, &[AppendPoint::Cj]);
}

#[test]
fn crash_after_reconciled_inbox_receipt_append_is_reconciled() {
    recover_after_crash(AppendPoint::Inbox, false, &[AppendPoint::Receipt]);
}

#[test]
fn crash_after_reconciled_stored_cj_receipt_append_is_reconciled() {
    recover_after_crash(AppendPoint::Cj, false, &[AppendPoint::Receipt]);
}

#[test]
fn crash_after_reconciled_rejected_cj_receipt_append_is_reconciled() {
    recover_after_crash(AppendPoint::Cj, true, &[AppendPoint::Receipt]);
}

#[test]
fn repeated_reconciliation_crashes_are_reconciled() {
    recover_after_crash(
        AppendPoint::Inbox,
        false,
        &[AppendPoint::Cj, AppendPoint::Receipt],
    );
}

#[test]
fn write_failure_after_inbox_poison_all_calls_until_reopen() {
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    let cmd = Command {
        command_id: Uuid::now_v7().to_string(),
        kind: Some(command::Kind::CancelInput(CancelInput::default())),
        ..Default::default()
    };
    store.fail_after = Some(AppendPoint::Inbox);
    assert!(store.accept_command(&cmd).is_err());
    assert!(matches!(
        store.accept_command(&cmd),
        Err(StoreError::NeedsReopen)
    ));
    assert!(matches!(
        store.cj_journal_id(),
        Err(StoreError::NeedsReopen)
    ));
    assert!(matches!(store.cj_cursor(), Err(StoreError::NeedsReopen)));
    assert!(matches!(
        store.cj_records_from(1, 1024),
        Err(StoreError::NeedsReopen)
    ));
    assert!(matches!(store.on_cj_ack(0), Err(StoreError::NeedsReopen)));
    assert!(matches!(
        store.restore_generation(),
        Err(StoreError::NeedsReopen)
    ));
    assert!(matches!(
        store.set_restore_generation(Uuid::now_v7()),
        Err(StoreError::NeedsReopen)
    ));
    drop(store);
    let mut store = WorkerStore::open(dir.path()).unwrap();
    assert_eq!(store.cj_cursor().unwrap().last_seq, 1);
    assert_eq!(store.accept_command(&cmd).unwrap(), Accept::Duplicate);
}

#[test]
fn floor_witness_failure_after_hub_write_poisons_and_reopens() {
    let dir = private_dir();
    let generation = Uuid::now_v7();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    store.set_restore_generation(generation).unwrap();
    store.fail_floor_witness = true;
    assert!(store.ensure_bound_reader_floor().is_err());
    assert!(matches!(store.cj_cursor(), Err(StoreError::NeedsReopen)));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("hub.toml")).unwrap(),
        format!("restore_generation = {{ version = 2, uuid = \"{generation}\" }}\n")
    );
    assert!(!dir.path().join(".bound-reader-floor.toml").exists());
    drop(store);
    let mut reopened = WorkerStore::open(dir.path()).unwrap();
    assert_eq!(reopened.restore_generation().unwrap(), Some(generation));
    reopened.ensure_bound_reader_floor().unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".bound-reader-floor.toml")).unwrap(),
        "version = 2\n"
    );
}

#[test]
fn floor_witness_post_rename_failure_requires_sync_confirmation_after_reopen() {
    let dir = private_dir();
    let generation = Uuid::now_v7();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    store.set_restore_generation(generation).unwrap();
    store.fail_floor_witness_after_rename = true;
    assert!(store.ensure_bound_reader_floor().is_err());
    assert!(matches!(store.cj_cursor(), Err(StoreError::NeedsReopen)));
    let hub = std::fs::read_to_string(dir.path().join("hub.toml")).unwrap();
    assert_eq!(
        hub,
        format!("restore_generation = {{ version = 2, uuid = \"{generation}\" }}\n")
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".bound-reader-floor.toml")).unwrap(),
        "version = 2\n"
    );
    drop(store);

    let mut reopened = WorkerStore::open(dir.path()).unwrap();
    assert_eq!(reopened.restore_generation().unwrap(), Some(generation));
    reopened.fail_floor_confirm_sync = true;
    assert!(reopened.ensure_bound_reader_floor().is_err());
    assert!(matches!(reopened.cj_cursor(), Err(StoreError::NeedsReopen)));
    drop(reopened);

    let mut confirmed = WorkerStore::open(dir.path()).unwrap();
    confirmed.ensure_bound_reader_floor().unwrap();
    assert_eq!(confirmed.restore_generation().unwrap(), Some(generation));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("hub.toml")).unwrap(),
        hub
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".bound-reader-floor.toml")).unwrap(),
        "version = 2\n"
    );
}

#[test]
fn ack_beyond_end_is_not_store_loss_and_generation_errors_poison_the_store() {
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    // Ошибка протокола хаба: журнал не тронут, хранилище не закрыто.
    assert!(matches!(
        store.on_cj_ack(1),
        Err(StoreError::CjAckBeyondEnd)
    ));
    assert!(store.on_cj_ack(0).is_ok());
    assert!(store.restore_generation().is_ok());
    drop(store);
    let mut store = WorkerStore::open(dir.path()).unwrap();
    std::fs::create_dir(dir.path().join("hub.toml")).unwrap();
    assert!(store.set_restore_generation(Uuid::now_v7()).is_err());
    assert!(matches!(store.cj_cursor(), Err(StoreError::NeedsReopen)));
    drop(store);
    std::fs::remove_dir(dir.path().join("hub.toml")).unwrap();
    assert!(WorkerStore::open(dir.path()).unwrap().cj_cursor().is_ok());
}

#[test]
fn invalid_command_id_leaves_all_journals_and_receipts_unchanged() {
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    let mut cmd = Command {
        command_id: Uuid::now_v7().to_string(),
        kind: Some(command::Kind::CancelInput(CancelInput::default())),
        ..Default::default()
    };
    store.accept_command(&cmd).unwrap();
    let before = [&store.cj, &store.inbox, &store.receipts]
        .map(|journal| journal.read_from(1, usize::MAX).unwrap());
    for id in ["invalid".into(), "x".repeat(MAX_MESSAGE_BYTES)] {
        cmd.command_id = id;
        assert_eq!(
            store.accept_command(&cmd).unwrap(),
            Accept::DroppedInvalidId
        );
    }
    let after = [&store.cj, &store.inbox, &store.receipts]
        .map(|journal| journal.read_from(1, usize::MAX).unwrap());
    for (before, after) in before.iter().zip(&after) {
        assert_eq!(before.len(), after.len());
        for (before, after) in before.iter().zip(after) {
            assert_eq!(before.seq, after.seq);
            assert_eq!(before.payload, after.payload);
        }
    }
    assert_eq!(store.index.len(), 1);
    drop(store);
    let store = WorkerStore::open(dir.path()).unwrap();
    assert_eq!(store.index.len(), 1);
    assert_eq!(store.receipts.last_seq(), 1);
    assert_eq!(store.cj.last_seq(), 1);
    assert_eq!(store.inbox.last_seq(), 1);
}

#[test]
fn invalid_command_id_emits_one_warning_without_command_data() {
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct Output(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Output {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let output = Output(Arc::default());
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_target(false)
        .with_writer(move || writer.clone())
        .finish();
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    let cmd = Command {
        command_id: "private-invalid-id".into(),
        execution_id: "private-payload".into(),
        ..Default::default()
    };
    tracing::subscriber::with_default(subscriber, || {
        assert_eq!(
            store.accept_command(&cmd).unwrap(),
            Accept::DroppedInvalidId
        );
    });
    let log = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    assert_eq!(log.lines().count(), 1);
    assert!(log.contains("WARN"));
    assert!(log.contains("invalid_command_id"));
    assert!(!log.contains(&cmd.command_id));
    assert!(!log.contains(&cmd.execution_id));
}

fn assert_poisoned(store: &mut WorkerStore, cmd: &Command) {
    assert!(matches!(
        store.command_state(&cmd.command_id),
        Err(StoreError::NeedsReopen)
    ));
    assert!(matches!(
        store.inbox_command(&cmd.command_id, cmd.dispatch_attempt),
        Err(StoreError::NeedsReopen)
    ));
    assert!(matches!(
        store.mark_terminal(&cmd.command_id, cmd.dispatch_attempt),
        Err(StoreError::NeedsReopen)
    ));
    assert!(matches!(
        store.ownership_mut(),
        Err(StoreError::NeedsReopen)
    ));
    assert!(matches!(
        store.append_cj_fact(record_body::Body::CommandStored(CommandStored::default())),
        Err(StoreError::NeedsReopen)
    ));
    assert!(matches!(
        store.accept_command(cmd),
        Err(StoreError::NeedsReopen)
    ));
    assert!(matches!(store.cj_cursor(), Err(StoreError::NeedsReopen)));
}

#[test]
fn fact_and_terminal_write_failures_require_reopen() {
    use canterlot_proto::worker::v1::InputTransmissionStarted;
    for point in [AppendPoint::Cj, AppendPoint::Receipt] {
        let dir = private_dir();
        let cmd = Command {
            command_id: Uuid::now_v7().to_string(),
            kind: Some(command::Kind::CancelInput(CancelInput::default())),
            ..Default::default()
        };
        let mut store = WorkerStore::open(dir.path()).unwrap();
        store.accept_command(&cmd).unwrap();
        store.fail_after = Some(point);
        assert!(
            store
                .append_cj_fact(record_body::Body::TransmissionStarted(
                    InputTransmissionStarted {
                        command_id: cmd.command_id.clone(),
                        dispatch_attempt: cmd.dispatch_attempt,
                        machine_time_ms: 1,
                    }
                ))
                .is_err()
        );
        assert_poisoned(&mut store, &cmd);
        drop(store);
        let mut store = WorkerStore::open(dir.path()).unwrap();
        let mut next = cmd.clone();
        next.dispatch_attempt += 1;
        assert!(matches!(
            store.accept_command(&next).unwrap(),
            Accept::Rejected {
                reason: "already_transmitted",
                ..
            }
        ));
    }
    for point in [
        AppendPoint::Receipt,
        AppendPoint::InboxAck,
        AppendPoint::InboxCompact,
    ] {
        let dir = private_dir();
        let cmd = Command {
            command_id: Uuid::now_v7().to_string(),
            kind: Some(command::Kind::CancelInput(CancelInput::default())),
            ..Default::default()
        };
        let mut store = WorkerStore::open(dir.path()).unwrap();
        store.accept_command(&cmd).unwrap();
        store.fail_after = Some(point);
        assert!(
            store
                .mark_terminal(&cmd.command_id, cmd.dispatch_attempt)
                .is_err()
        );
        assert_poisoned(&mut store, &cmd);
        drop(store);
        let store = WorkerStore::open(dir.path()).unwrap();
        assert!(
            store
                .command_state(&cmd.command_id)
                .unwrap()
                .unwrap()
                .terminal
        );
        assert_eq!(store.inbox.acked_seq(), 1);
        assert_eq!(store.inbox.first_seq(), 2);
    }
}

#[test]
fn terminal_crashes_at_every_boundary_finish_compaction_on_open() {
    for point in [
        AppendPoint::Receipt,
        AppendPoint::InboxAck,
        AppendPoint::InboxCompact,
    ] {
        let dir = private_dir();
        let cmd = Command {
            command_id: Uuid::now_v7().to_string(),
            kind: Some(command::Kind::CancelInput(CancelInput::default())),
            ..Default::default()
        };
        let mut store = WorkerStore::open(dir.path()).unwrap();
        store.accept_command(&cmd).unwrap();
        store.crash_after = Some(point);
        assert!(
            catch_unwind(AssertUnwindSafe(
                || store.mark_terminal(&cmd.command_id, cmd.dispatch_attempt)
            ))
            .is_err()
        );
        drop(store);
        for repair in [AppendPoint::InboxAck, AppendPoint::InboxCompact] {
            OPEN_CRASH_AFTER.set(Some(repair));
            assert!(catch_unwind(|| WorkerStore::open(dir.path())).is_err());
        }
        let mut store = WorkerStore::open(dir.path()).unwrap();
        assert_eq!(store.inbox.acked_seq(), 1);
        assert_eq!(store.inbox.first_seq(), 2);
        assert!(
            store
                .command_state(&cmd.command_id)
                .unwrap()
                .unwrap()
                .terminal
        );
        assert_eq!(store.accept_command(&cmd).unwrap(), Accept::Duplicate);
    }
}

#[test]
fn ownership_append_error_poisons_parent_store() {
    use canterlot_proto::worker::ipc::Ownership;
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    let cmd = Command {
        command_id: Uuid::now_v7().to_string(),
        ..Default::default()
    };
    let record = Ownership {
        execution_id: Uuid::now_v7().to_string(),
        exec_dir: "x".repeat(MAX_MESSAGE_BYTES + 1),
        ..Default::default()
    };
    assert!(store.ownership_mut().unwrap().append(record).is_err());
    assert_poisoned(&mut store, &cmd);
    drop(store);
    let store = WorkerStore::open(dir.path()).unwrap();
    assert!(store.ownership().live().is_empty());
    assert_eq!(store.cj_cursor().unwrap().last_seq, 0);
}

#[test]
fn pilot_receipt_survives_crash_before_receipt_append() {
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    let cmd = Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        kind: Some(command::Kind::CancelInput(CancelInput::default())),
        ..Default::default()
    };
    store.crash_after = Some(AppendPoint::Inbox);
    assert!(
        catch_unwind(AssertUnwindSafe(
            || store.accept_command_with_pilot(&cmd, true)
        ))
        .is_err()
    );
    drop(store);
    let store = WorkerStore::open(dir.path()).unwrap();
    assert!(
        store
            .command_state(&cmd.command_id)
            .unwrap()
            .unwrap()
            .pilot_v1
    );
}

fn command_of(execution_id: &str) -> Command {
    Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: execution_id.into(),
        kind: Some(command::Kind::CancelInput(CancelInput::default())),
        ..Default::default()
    }
}

fn forget_command() -> Command {
    Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        kind: Some(command::Kind::ForgetConversation(Default::default())),
        ..Default::default()
    }
}

fn accept(store: &mut WorkerStore, command: &Command) {
    assert!(matches!(
        store.accept_command(command).unwrap(),
        Accept::Stored { .. }
    ));
}

#[test]
fn forgetting_a_conversation_keeps_receipts_of_other_conversations() {
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    let first = command_of("exec-a");
    let second = command_of("exec-a");
    let other = command_of("exec-b");
    let forget = forget_command();
    for command in [&first, &second, &other, &forget] {
        accept(&mut store, command);
    }
    assert_eq!(store.accept_command(&first).unwrap(), Accept::Duplicate);

    let removed = store
        .forget_receipts(&["exec-a".into()], &forget.command_id)
        .unwrap();
    assert_eq!(removed, 2);
    for command in [&first, &second] {
        assert!(
            store.command_state(&command.command_id).unwrap().is_none(),
            "the forgotten conversation's receipt is gone from the index"
        );
    }
    assert!(store.command_state(&other.command_id).unwrap().is_some());
    assert!(
        store.command_state(&forget.command_id).unwrap().is_some(),
        "the forget command's own receipt stays"
    );
    assert_eq!(
        store.accept_command(&other).unwrap(),
        Accept::Duplicate,
        "another conversation still deduplicates"
    );
    let payloads = store.receipts.read_from(1, usize::MAX).unwrap();
    assert!(
        !payloads
            .iter()
            .any(|record| String::from_utf8_lossy(&record.payload).contains("exec-a")),
        "the forgotten execution is gone from disk"
    );

    drop(store);
    let mut store = WorkerStore::open(dir.path()).unwrap();
    for command in [&first, &second] {
        assert!(
            store.command_state(&command.command_id).unwrap().is_none(),
            "a forgotten receipt must not come back after a restart"
        );
    }
    assert!(store.command_state(&other.command_id).unwrap().is_some());
    assert!(store.command_state(&forget.command_id).unwrap().is_some());
    assert_eq!(store.accept_command(&other).unwrap(), Accept::Duplicate);
}

#[test]
fn a_forgotten_command_is_no_longer_a_duplicate() {
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    let command = command_of("exec-a");
    let forget = forget_command();
    accept(&mut store, &command);
    accept(&mut store, &forget);
    assert_eq!(
        store
            .forget_receipts(&["exec-a".into()], &forget.command_id)
            .unwrap(),
        1
    );
    assert!(store.command_state(&command.command_id).unwrap().is_none());
    assert!(
        matches!(
            store.accept_command(&command).unwrap(),
            Accept::Stored { .. } | Accept::Redelivered { .. }
        ),
        "without its receipt the command is not reported as a duplicate"
    );
}

#[test]
fn forgetting_the_same_conversation_twice_removes_nothing_more() {
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    let command = command_of("exec-a");
    let other = command_of("exec-b");
    let forget = forget_command();
    for item in [&command, &other, &forget] {
        accept(&mut store, item);
    }
    let first = store
        .forget_receipts(&["exec-a".into()], &forget.command_id)
        .unwrap();
    let second = store
        .forget_receipts(&["exec-a".into()], &forget.command_id)
        .unwrap();
    assert_eq!((first, second), (1, 0));
    assert!(store.command_state(&other.command_id).unwrap().is_some());
    assert!(store.command_state(&forget.command_id).unwrap().is_some());
}

#[test]
fn an_old_receipt_is_mapped_through_its_inbox_record() {
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    let command = command_of("exec-a");
    accept(&mut store, &command);
    // Запись старого формата: исполнения в ней ещё нет.
    let old = ReceiptEntry {
        command_id: command.command_id.clone(),
        attempt: command.dispatch_attempt,
        class: ReceiptClass::Stored,
        inbox_seq: Some(1),
        terminal: false,
        transmitted: false,
        pilot_v1: false,
        execution_id: None,
        forgotten: false,
        identity: None,
        pending_rejection: false,
        rejection_reason: None,
        post_store_rejection: None,
        native_handoff: false,
        native_input_control: NativeInputControlOutcome::default(),
        native_start_unissued: false,
        pending_post_store_rejection: false,
    };
    store
        .receipts
        .append(toml::to_string(&old).unwrap().as_bytes())
        .unwrap();
    drop(store);

    let mut store = WorkerStore::open(dir.path()).unwrap();
    assert!(store.command_state(&command.command_id).unwrap().is_some());
    assert!(
        store.index[&receipt_id(&command.command_id)]
            .execution_id
            .is_none()
    );
    let forget = forget_command();
    accept(&mut store, &forget);
    let removed = store
        .forget_receipts(&["exec-a".into()], &forget.command_id)
        .unwrap();
    assert_eq!(removed, 1, "the inbox record still names the execution");
    assert!(store.command_state(&command.command_id).unwrap().is_none());
}

#[test]
fn an_old_receipt_without_its_inbox_record_is_kept() {
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    let command_id = Uuid::now_v7().to_string();
    let old = ReceiptEntry {
        command_id: command_id.clone(),
        attempt: 1,
        class: ReceiptClass::Stored,
        inbox_seq: None,
        terminal: true,
        transmitted: false,
        pilot_v1: false,
        execution_id: None,
        forgotten: false,
        identity: None,
        pending_rejection: false,
        rejection_reason: None,
        post_store_rejection: None,
        native_handoff: false,
        native_input_control: NativeInputControlOutcome::default(),
        native_start_unissued: false,
        pending_post_store_rejection: false,
    };
    store
        .receipts
        .append(toml::to_string(&old).unwrap().as_bytes())
        .unwrap();
    drop(store);

    let mut store = WorkerStore::open(dir.path()).unwrap();
    assert!(store.command_state(&command_id).unwrap().is_some());
    let forget = forget_command();
    accept(&mut store, &forget);
    assert_eq!(
        store
            .forget_receipts(&["exec-a".into()], &forget.command_id)
            .unwrap(),
        0
    );
    assert!(
        store.command_state(&command_id).unwrap().is_some(),
        "a receipt that cannot be mapped is left as before"
    );
}

#[test]
fn a_crash_during_the_receipts_rewrite_keeps_live_receipts() {
    for point in [
        RewritePoint::BeforeRename,
        RewritePoint::AfterOldMoved,
        RewritePoint::AfterNewMoved,
    ] {
        let dir = private_dir();
        let mut store = WorkerStore::open(dir.path()).unwrap();
        let forgotten = command_of("exec-a");
        let kept = command_of("exec-b");
        let forget = forget_command();
        for command in [&forgotten, &kept, &forget] {
            accept(&mut store, command);
        }
        let forgotten_id = forgotten.command_id.clone();
        let kept_id = kept.command_id.clone();
        let forget_id = forget.command_id.clone();
        store.rewrite_crash = Some(point);
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                store.forget_receipts(&["exec-a".into()], &forget_id)
            }))
            .is_err()
        );
        drop(store);

        let store = WorkerStore::open(dir.path()).unwrap();
        assert!(
            store.command_state(&kept_id).unwrap().is_some(),
            "a live receipt was lost at {point:?}"
        );
        assert!(
            store.command_state(&forget_id).unwrap().is_some(),
            "the forget receipt was lost at {point:?}"
        );
        assert!(
            !dir.path().join("receipts.rewrite").exists(),
            "the rewrite staging stayed at {point:?}"
        );
        assert!(
            !dir.path().join("receipts.previous").exists(),
            "the previous journal stayed at {point:?}"
        );
        if point != RewritePoint::BeforeRename {
            assert!(
                store.command_state(&forgotten_id).unwrap().is_none(),
                "the forgotten receipt came back at {point:?}"
            );
        }
        drop(store);

        let store = WorkerStore::open(dir.path()).unwrap();
        assert!(
            store.command_state(&kept_id).unwrap().is_some(),
            "a second restart lost a live receipt at {point:?}"
        );
    }
}

#[test]
fn tombstones_leave_the_disk_once_cj_and_inbox_forget_the_commands() {
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    let forgotten = command_of("exec-a");
    let kept = command_of("exec-b");
    let forget = forget_command();
    for command in [&forgotten, &kept, &forget] {
        accept(&mut store, command);
    }
    let forgotten_id = forgotten.command_id.clone();
    store
        .forget_receipts(&["exec-a".into()], &forget.command_id)
        .unwrap();
    assert!(store.forgotten.contains_key(&receipt_id(&forgotten_id)));

    // Команды погашены, CJ подтверждён и сжат, inbox опустел: надгробию больше нечего
    // защищать от сверки.
    store
        .mark_terminal(&kept.command_id, kept.dispatch_attempt)
        .unwrap();
    store
        .mark_terminal(&forget.command_id, forget.dispatch_attempt)
        .unwrap();
    let last = store.cj.last_seq();
    store.on_cj_ack(last).unwrap();
    assert_eq!(store.inbox.first_seq(), store.inbox.last_seq() + 1);
    drop(store);

    let store = WorkerStore::open(dir.path()).unwrap();
    assert!(store.forgotten.is_empty());
    let payloads = store.receipts.read_from(1, usize::MAX).unwrap();
    assert!(
        !payloads
            .iter()
            .any(|record| String::from_utf8_lossy(&record.payload).contains(&forgotten_id)),
        "the tombstone is gone from disk"
    );
}

/// Синтетические квитанции для проверок перезаписи: без записи в журнал, чтобы
/// подготовка тысяч записей не стоила тысяч синхронизаций.
fn synthetic_receipts(count: u64) -> Vec<ReceiptEntry> {
    (0..count)
        .map(|index| ReceiptEntry {
            command_id: Uuid::from_u128(u128::from(index) + 1).to_string(),
            attempt: 1 + (index % 3) as u32,
            class: if index % 5 == 0 {
                ReceiptClass::Rejected
            } else {
                ReceiptClass::Stored
            },
            inbox_seq: (index % 2 == 0).then_some(index + 1),
            terminal: index % 5 == 0,
            transmitted: index % 3 == 0,
            pilot_v1: index % 7 == 0,
            execution_id: (index % 4 != 0)
                .then(|| Uuid::from_u128(u128::from(index) + 0x1000).to_string()),
            forgotten: index % 11 == 0,
            identity: None,
            pending_rejection: false,
            rejection_reason: None,
            post_store_rejection: None,
            native_handoff: false,
            native_input_control: NativeInputControlOutcome::default(),
            native_start_unissued: false,
            pending_post_store_rejection: false,
        })
        .collect()
}

fn expected_receipt_payloads(live: &[ReceiptEntry]) -> Vec<Vec<u8>> {
    let mut entries: Vec<&ReceiptEntry> = live.iter().collect();
    entries.sort_by(|left, right| left.command_id.cmp(&right.command_id));
    entries
        .into_iter()
        .map(|entry| toml::to_string(entry).unwrap().into_bytes())
        .collect()
}

fn staged_receipts_journal(dir: &std::path::Path) -> Journal {
    Journal::create(
        &dir.join("receipts"),
        JournalId(Uuid::now_v7()),
        JournalOptions::default(),
    )
    .unwrap()
}

#[test]
fn thousands_of_receipts_are_rewritten_in_bounded_batches() {
    let dir = private_dir();
    let live = synthetic_receipts(2000);
    let mut journal = staged_receipts_journal(dir.path());
    append_receipt_entries(&mut journal, &live).unwrap();
    let syncs = journal.sync_count();
    assert!(
        syncs <= 8,
        "{syncs} syncs for {} receipts: the rewrite still syncs per record",
        live.len()
    );
    assert_eq!(journal.last_seq(), live.len() as u64);
    drop(journal);

    let (journal, report) =
        Journal::open(&dir.path().join("receipts"), JournalOptions::default()).unwrap();
    assert!(report.corrupted_tail.is_none());
    assert_eq!(journal.last_seq(), live.len() as u64);
    let records = journal.read_from(1, usize::MAX).unwrap();
    let expected = expected_receipt_payloads(&live);
    assert_eq!(records.len(), expected.len());
    for (record, payload) in records.iter().zip(&expected) {
        assert_eq!(&record.payload, payload);
    }
}

#[test]
fn a_receipt_larger_than_a_batch_stays_one_record() {
    let dir = private_dir();
    let mut live = synthetic_receipts(2);
    let mut large = synthetic_receipts(1).remove(0);
    large.command_id = "z".repeat(300 * 1024);
    live.push(large);
    let mut journal = staged_receipts_journal(dir.path());
    append_receipt_entries(&mut journal, &live).unwrap();
    assert!(
        journal.sync_count() <= 3,
        "a large receipt must not be split or synced per record"
    );
    drop(journal);

    let (journal, _) =
        Journal::open(&dir.path().join("receipts"), JournalOptions::default()).unwrap();
    let records = journal.read_from(1, usize::MAX).unwrap();
    let expected = expected_receipt_payloads(&live);
    assert_eq!(records.len(), expected.len());
    for (record, payload) in records.iter().zip(&expected) {
        assert_eq!(&record.payload, payload);
    }
}

#[test]
fn an_oversized_receipt_is_rejected_without_a_partial_record() {
    let dir = private_dir();
    let mut live = synthetic_receipts(1);
    let mut huge = synthetic_receipts(1).remove(0);
    // Больше предела записи журнала: перезапись обязана вернуть ошибку, а не
    // записать обрезанную запись.
    huge.command_id = "z".repeat(JournalOptions::default().max_record_bytes as usize + 1);
    live.push(huge);
    let mut journal = staged_receipts_journal(dir.path());
    assert!(matches!(
        append_receipt_entries(&mut journal, &live),
        Err(StoreError::Journal(JournalError::RecordTooLarge { .. }))
    ));
    assert_eq!(journal.last_seq(), 1, "only the complete earlier batch");
    drop(journal);

    let (journal, report) =
        Journal::open(&dir.path().join("receipts"), JournalOptions::default()).unwrap();
    assert!(report.corrupted_tail.is_none());
    assert_eq!(journal.last_seq(), 1);
    assert_eq!(journal.read_from(1, usize::MAX).unwrap().len(), 1);
}

#[test]
fn emptying_the_receipts_journal_stays_valid() {
    let dir = private_dir();
    let mut journal = staged_receipts_journal(dir.path());
    append_receipt_entries(&mut journal, &[]).unwrap();
    assert_eq!(journal.sync_count(), 0);
    assert_eq!(journal.last_seq(), 0);
    drop(journal);
    let (journal, _) =
        Journal::open(&dir.path().join("receipts"), JournalOptions::default()).unwrap();
    assert_eq!(journal.last_seq(), 0);
}

#[test]
fn bulk_forgetting_rewrites_many_tombstones_and_restart_cleans_them_up() {
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    let mut live = synthetic_receipts(1200);
    let mut execution_ids = Vec::new();
    for receipt in &mut live {
        receipt.execution_id = Some(receipt.command_id.clone());
    }
    for receipt in live {
        execution_ids.push(receipt.execution_id.clone().unwrap());
        store.index.insert(receipt.command_id.clone(), receipt);
    }
    let removed = store
        .forget_receipts(&execution_ids, &Uuid::now_v7().to_string())
        .unwrap();
    assert_eq!(removed, execution_ids.len());
    assert!(store.index.is_empty());
    assert_eq!(store.forgotten.len(), execution_ids.len());
    assert_eq!(
        store
            .forget_receipts(&execution_ids, &Uuid::now_v7().to_string())
            .unwrap(),
        0
    );
    drop(store);

    // Ни `CJ`, ни inbox этих команд не помнят: при открытии надгробия уходят с диска.
    let store = WorkerStore::open(dir.path()).unwrap();
    assert!(store.index.is_empty());
    assert!(store.forgotten.is_empty());
    assert_eq!(store.receipts.last_seq(), 0);
}

#[test]
fn guarded_commands_are_rejected_as_unsupported_before_the_inbox() {
    use canterlot_proto::worker::v1::{
        DeliverInput, GuardedInput, GuardedStart, NativeChildBinding, StartExecution,
    };
    let binding = || NativeChildBinding {
        child_conversation_id: Uuid::now_v7().to_string(),
        recipe_sha256: vec![1; 32],
        payload_sha256: vec![2; 32],
    };
    for kind in [
        command::Kind::GuardedStart(GuardedStart {
            binding: Some(binding()),
            start: Some(StartExecution::default()),
        }),
        command::Kind::GuardedInput(GuardedInput {
            binding: Some(binding()),
            input: Some(DeliverInput::default()),
        }),
    ] {
        let dir = private_dir();
        let mut store = WorkerStore::open(dir.path()).unwrap();
        let cmd = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: Uuid::now_v7().to_string(),
            execution_generation: 1,
            kind: Some(kind),
        };
        let accepted = store.accept_command(&cmd).unwrap();
        assert!(
            matches!(
                accepted,
                Accept::Rejected {
                    reason: "unsupported_command",
                    ..
                }
            ),
            "{accepted:?}"
        );
        // В inbox действующей команды нет: ни записи, ни сохранённого списка,
        // ни читаемого payload; в CJ — только факт отказа.
        assert_eq!(store.inbox.last_seq(), 0);
        assert!(store.stored_commands().unwrap().is_empty());
        assert!(
            store
                .inbox_command(&cmd.command_id, cmd.dispatch_attempt)
                .unwrap()
                .is_none()
        );
        let state = store.command_state(&cmd.command_id).unwrap().unwrap();
        assert!(state.terminal);
        assert_eq!(state.class, ReceiptClass::Rejected);
        let facts = store.cj_records_from(1, usize::MAX).unwrap();
        assert!(facts.iter().any(|record| matches!(
            &record.body.as_ref().and_then(|b| b.body.as_ref()),
            Some(record_body::Body::CommandRejected(fact))
                if fact.command_id == cmd.command_id
                    && fact.dispatch_attempt == cmd.dispatch_attempt
                    && fact.reason == "unsupported_command"
        )));
        assert!(!facts.iter().any(|record| matches!(
            &record.body.as_ref().and_then(|b| b.body.as_ref()),
            Some(record_body::Body::CommandStored(_))
        )));
        // Повтор той же попытки — дубликат без новых записей; следующая
        // попытка снова отклоняется, а не становится действующей.
        let cj_after = store.cj.last_seq();
        assert_eq!(store.accept_command(&cmd).unwrap(), Accept::Duplicate);
        assert_eq!(store.cj.last_seq(), cj_after);
        assert_eq!(store.inbox.last_seq(), 0);
        let mut next = cmd.clone();
        next.dispatch_attempt += 1;
        assert!(matches!(
            store.accept_command(&next).unwrap(),
            Accept::Rejected {
                reason: "unsupported_command",
                ..
            }
        ));
        assert_eq!(store.inbox.last_seq(), 0);
        assert!(store.stored_commands().unwrap().is_empty());
    }
}

#[test]
fn go_named_commands_are_rejected_as_unsupported_before_the_inbox() {
    use canterlot_proto::worker::v1::{GoInput, GoStart, GoSteer};
    for kind in [
        command::Kind::GoStart(GoStart::default()),
        command::Kind::GoInput(GoInput::default()),
        command::Kind::GoSteer(GoSteer::default()),
    ] {
        let dir = private_dir();
        let mut store = WorkerStore::open(dir.path()).unwrap();
        let cmd = Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: Uuid::now_v7().to_string(),
            execution_generation: 1,
            kind: Some(kind),
        };
        let accepted = store.accept_command(&cmd).unwrap();
        assert!(
            matches!(
                accepted,
                Accept::Rejected {
                    reason: "unsupported_command",
                    ..
                }
            ),
            "{accepted:?}"
        );
        assert_eq!(store.inbox.last_seq(), 0);
        assert!(store.stored_commands().unwrap().is_empty());
        assert!(store.inbox_command(&cmd.command_id, 1).unwrap().is_none());
        let state = store.command_state(&cmd.command_id).unwrap().unwrap();
        assert!(state.terminal);
        assert_eq!(state.class, ReceiptClass::Rejected);
        let cj_before = store.cj.last_seq();
        let inbox_before = store.inbox.last_seq();
        let receipts_before = store.receipts.last_seq();
        assert_eq!(store.accept_command(&cmd).unwrap(), Accept::Collision);
        let mut next = cmd.clone();
        next.dispatch_attempt = 2;
        assert_eq!(store.accept_command(&next).unwrap(), Accept::Collision);
        assert_eq!(store.cj.last_seq(), cj_before);
        assert_eq!(store.inbox.last_seq(), inbox_before);
        assert_eq!(store.receipts.last_seq(), receipts_before);
        let state = store.command_state(&cmd.command_id).unwrap().unwrap();
        assert_eq!(state.attempt, 1);
        assert!(state.terminal);
    }
}

#[test]
fn go_named_collision_never_returns_duplicate_or_stale_or_mutates_legacy_receipt() {
    use canterlot_proto::worker::v1::{GoInput, GoStart, GoSteer};
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    let command_id = Uuid::now_v7().to_string();
    let legacy = Command {
        command_id: command_id.clone(),
        dispatch_attempt: 5,
        execution_id: Uuid::now_v7().to_string(),
        execution_generation: 1,
        kind: Some(command::Kind::CancelInput(CancelInput {
            target_command_id: Uuid::now_v7().to_string(),
            target_dispatch_attempt: 2,
        })),
    };
    assert!(matches!(
        store.accept_command(&legacy).unwrap(),
        Accept::Stored { .. }
    ));
    let cj_before = store.cj.last_seq();
    let inbox_before = store.inbox.last_seq();
    let receipts_before = store.receipts.last_seq();
    let state_before = store.command_state(&command_id).unwrap().unwrap();
    let stored_before = store.stored_commands().unwrap();

    let named = |attempt: u32, kind: command::Kind| Command {
        command_id: command_id.clone(),
        dispatch_attempt: attempt,
        execution_id: legacy.execution_id.clone(),
        execution_generation: 1,
        kind: Some(kind),
    };
    for command in [
        named(4, command::Kind::GoInput(GoInput::default())),
        named(5, command::Kind::GoStart(GoStart::default())),
        named(6, command::Kind::GoSteer(GoSteer::default())),
    ] {
        assert_eq!(store.accept_command(&command).unwrap(), Accept::Collision);
        assert_eq!(store.cj.last_seq(), cj_before);
        assert_eq!(store.inbox.last_seq(), inbox_before);
        assert_eq!(store.receipts.last_seq(), receipts_before);
        assert_eq!(
            store.command_state(&command_id).unwrap().unwrap(),
            state_before
        );
        assert_eq!(store.stored_commands().unwrap(), stored_before);
    }
    drop(store);

    let mut reopened = WorkerStore::open(dir.path()).unwrap();
    let higher = named(7, command::Kind::GoInput(GoInput::default()));
    assert_eq!(reopened.accept_command(&higher).unwrap(), Accept::Collision);
    assert_eq!(
        reopened.command_state(&command_id).unwrap().unwrap(),
        state_before
    );
    assert_eq!(reopened.stored_commands().unwrap(), stored_before);
}

fn floor_three_hub_text(generation: Uuid) -> String {
    format!("restore_generation = {{ version = 3, uuid = \"{generation}\" }}\n")
}

#[test]
fn floor_three_stale_witness_repair_write_failure_preserves_stale_witness() {
    let dir = private_dir();
    let generation = Uuid::now_v7();
    let hub_path = dir.path().join("hub.toml");
    let witness_path = dir.path().join(".bound-reader-floor.toml");
    let hub = floor_three_hub_text(generation);
    std::fs::write(&hub_path, &hub).unwrap();
    std::fs::write(&witness_path, b"version = 2\n").unwrap();

    let mut store = WorkerStore::open(dir.path()).unwrap();
    store.fail_floor_witness = true;
    assert!(store.ensure_bound_reader_floor().is_err());
    assert!(matches!(store.cj_cursor(), Err(StoreError::NeedsReopen)));
    assert_eq!(std::fs::read_to_string(&hub_path).unwrap(), hub);
    assert_eq!(std::fs::read(&witness_path).unwrap(), b"version = 2\n");
    drop(store);

    let mut reopened = WorkerStore::open(dir.path()).unwrap();
    reopened.ensure_bound_reader_floor().unwrap();
    assert_eq!(reopened.restore_generation().unwrap(), Some(generation));
    assert_eq!(std::fs::read_to_string(&hub_path).unwrap(), hub);
    assert_eq!(std::fs::read(&witness_path).unwrap(), b"version = 3\n");
}

#[test]
fn floor_three_stale_witness_repair_post_rename_failure_requires_confirmation() {
    let dir = private_dir();
    let generation = Uuid::now_v7();
    let hub_path = dir.path().join("hub.toml");
    let witness_path = dir.path().join(".bound-reader-floor.toml");
    let hub = floor_three_hub_text(generation);
    std::fs::write(&hub_path, &hub).unwrap();
    std::fs::write(&witness_path, b"version = 2\n").unwrap();

    let mut store = WorkerStore::open(dir.path()).unwrap();
    store.fail_floor_witness_after_rename = true;
    assert!(store.ensure_bound_reader_floor().is_err());
    assert!(matches!(store.cj_cursor(), Err(StoreError::NeedsReopen)));
    assert_eq!(std::fs::read_to_string(&hub_path).unwrap(), hub);
    assert_eq!(std::fs::read(&witness_path).unwrap(), b"version = 3\n");
    drop(store);

    let mut reopened = WorkerStore::open(dir.path()).unwrap();
    assert_eq!(reopened.restore_generation().unwrap(), Some(generation));
    reopened.fail_floor_confirm_sync = true;
    assert!(reopened.ensure_bound_reader_floor().is_err());
    assert!(matches!(reopened.cj_cursor(), Err(StoreError::NeedsReopen)));
    drop(reopened);

    let mut confirmed = WorkerStore::open(dir.path()).unwrap();
    confirmed.ensure_bound_reader_floor().unwrap();
    assert_eq!(confirmed.restore_generation().unwrap(), Some(generation));
    assert_eq!(std::fs::read_to_string(&hub_path).unwrap(), hub);
    assert_eq!(std::fs::read(&witness_path).unwrap(), b"version = 3\n");
}

mod named_go_assignment_red {
    use super::{AppendPoint, OPEN_CRASH_AFTER, private_dir};
    use crate::store::{
        Accept, CommandState, NamedAssignmentV1, NamedBindingV1, NamedCommandKindV1,
        NamedGoAdmissionAuthorized, NamedGoLocalOptInAuthorized, NamedGoLocalOptInDeferral,
        NamedGoLocalOptInOutcome, ReaderFloorLevel, ReceiptClass, ReceiptEntry, ReceiptIdentity,
        StoreError, WorkerStore, open_journal, receipt_id,
    };
    use canterlot_journal::{Journal, JournalId, JournalOptions, TruncationDecision};
    use canterlot_proto::limits::{MAX_INPUT_TEXT_BYTES, MAX_MESSAGE_BYTES};
    use canterlot_proto::worker::ipc::{Ownership, OwnershipPhase};
    use canterlot_proto::worker::v1::{
        Command, CommandRejected, CommandStored, ContentBlock, DeliverInput, GoExecutionBinding,
        GoInput, GoPricing, GoStart, GoSteer, InputAccepted, InputTransmissionStarted, RecordBody,
        RequestClosed, RequestOpened, SettingsOverride, StartExecution, SteerInput, TextBlock,
        command, content_block, record_body,
    };
    use prost::Message;
    use std::io::Write as _;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use tempfile::TempDir;
    use uuid::Uuid;

    const MODEL_PAID: &str = "opencode-go/deepseek-v4.1-flash";
    const MODEL_FREE: &str = "opencode-go/subq-savant-1.4-free";
    const CANARY_TEXT: &str = "PRIVATE_NAMED_REPLAY_CANARY";

    #[derive(Clone, Copy)]
    struct NamedAdmissionAuthorized;

    #[derive(Clone)]
    struct NamedFixture {
        execution_id: String,
        generation: u64,
        binding: GoExecutionBinding,
        settings_model: Option<String>,
        text: String,
        expected_running_command_id: String,
    }

    impl Default for NamedFixture {
        fn default() -> Self {
            Self {
                execution_id: id(200),
                generation: 2,
                binding: paid_binding(),
                settings_model: None,
                text: "named command".into(),
                expected_running_command_id: id(220),
            }
        }
    }

    fn id(last: u32) -> String {
        format!("00000000-0000-0000-0000-{last:012}")
    }

    fn paid_binding() -> GoExecutionBinding {
        GoExecutionBinding {
            account: "go-primary".into(),
            profile_id: id(202),
            binding_revision: id(203),
            harness: "opencode".into(),
            model: MODEL_PAID.into(),
            pricing: GoPricing::Paid as i32,
        }
    }

    fn pi_free_binding() -> GoExecutionBinding {
        GoExecutionBinding {
            account: "go-primary".into(),
            profile_id: id(202),
            binding_revision: id(203),
            harness: "pi".into(),
            model: MODEL_FREE.into(),
            pricing: GoPricing::Free as i32,
        }
    }

    fn floor_three_store() -> (TempDir, WorkerStore, Uuid) {
        let dir = private_dir();
        let generation = Uuid::now_v7();
        std::fs::write(
            dir.path().join("hub.toml"),
            format!("restore_generation = {{ version = 3, uuid = \"{generation}\" }}\n"),
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".bound-reader-floor.toml"),
            b"version = 3\n",
        )
        .unwrap();
        let mut store = WorkerStore::open(dir.path()).unwrap();
        store.ensure_bound_reader_floor().unwrap();
        assert!(
            store.restore_generation().unwrap() == Some(generation),
            "floor three restore generation mismatch"
        );
        assert!(
            store.hub.floor == ReaderFloorLevel::V3,
            "floor three was not imposed"
        );
        assert!(
            store.hub.floor_witness_synced == Some(ReaderFloorLevel::V3),
            "floor three witness was not confirmed"
        );
        (dir, store, generation)
    }

    fn admit_named_opt_in(
        store: &mut WorkerStore,
        _authorization: NamedAdmissionAuthorized,
        cmd: &Command,
    ) -> Result<Accept, StoreError> {
        // Временный шов RED: будущий приватный вход потребует явного разрешения
        // и подтверждённого барьера; сейчас вызов проходит в текущий отказующий accept.
        assert!(
            store.hub.floor == ReaderFloorLevel::V3,
            "named opt-in requires floor three"
        );
        assert!(
            store.hub.floor_witness_synced == Some(ReaderFloorLevel::V3),
            "named opt-in requires confirmed witness"
        );
        store.accept_named_command_authorized(cmd, NamedGoAdmissionAuthorized::for_test())
    }

    fn legacy_command(command_id: &str, attempt: u32, execution_id: &str) -> Command {
        Command {
            command_id: command_id.into(),
            dispatch_attempt: attempt,
            execution_id: execution_id.into(),
            execution_generation: 2,
            kind: Some(command::Kind::DeliverInput(DeliverInput {
                input_id: id(901),
                conversation_id: id(401),
                content: vec![ContentBlock {
                    block: Some(content_block::Block::Text(TextBlock {
                        text: "legacy input".into(),
                    })),
                }],
                ..Default::default()
            })),
        }
    }

    fn go_start_command(command_id: &str, attempt: u32, fixture: &NamedFixture) -> Command {
        let binding = &fixture.binding;
        Command {
            command_id: command_id.into(),
            dispatch_attempt: attempt,
            execution_id: fixture.execution_id.clone(),
            execution_generation: fixture.generation,
            kind: Some(command::Kind::GoStart(GoStart {
                binding: Some(binding.clone()),
                start: Some(StartExecution {
                    conversation_id: id(401),
                    harness: binding.harness.clone(),
                    workdir: "/srv/work".into(),
                    model: binding.model.clone(),
                    effort: "high".into(),
                    permission_mode: "bypass".into(),
                    ..Default::default()
                }),
            })),
        }
    }

    fn go_input_command(command_id: &str, attempt: u32, fixture: &NamedFixture) -> Command {
        Command {
            command_id: command_id.into(),
            dispatch_attempt: attempt,
            execution_id: fixture.execution_id.clone(),
            execution_generation: fixture.generation,
            kind: Some(command::Kind::GoInput(GoInput {
                binding: Some(fixture.binding.clone()),
                input: Some(DeliverInput {
                    input_id: id(501),
                    conversation_id: id(401),
                    content: vec![ContentBlock {
                        block: Some(content_block::Block::Text(TextBlock {
                            text: fixture.text.clone(),
                        })),
                    }],
                    settings: fixture
                        .settings_model
                        .as_deref()
                        .map(|model| SettingsOverride {
                            model: model.into(),
                            effort: "high".into(),
                            permission_mode: "bypass".into(),
                            instructions: None,
                        }),
                    ..Default::default()
                }),
            })),
        }
    }

    fn go_steer_command(command_id: &str, attempt: u32, fixture: &NamedFixture) -> Command {
        Command {
            command_id: command_id.into(),
            dispatch_attempt: attempt,
            execution_id: fixture.execution_id.clone(),
            execution_generation: fixture.generation,
            kind: Some(command::Kind::GoSteer(GoSteer {
                binding: Some(fixture.binding.clone()),
                steer: Some(SteerInput {
                    input_id: id(502),
                    conversation_id: id(401),
                    content: vec![ContentBlock {
                        block: Some(content_block::Block::Text(TextBlock {
                            text: fixture.text.clone(),
                        })),
                    }],
                    settings: fixture
                        .settings_model
                        .as_deref()
                        .map(|model| SettingsOverride {
                            model: model.into(),
                            effort: "high".into(),
                            permission_mode: "bypass".into(),
                            instructions: None,
                        }),
                    expected_running_command_id: fixture.expected_running_command_id.clone(),
                }),
            })),
        }
    }

    fn cursors(store: &WorkerStore) -> (u64, u64, u64) {
        (
            store.cj.last_seq(),
            store.inbox.last_seq(),
            store.receipts.last_seq(),
        )
    }

    fn assert_conflict_without_mutation(
        store: &mut WorkerStore,
        command: &Command,
        baseline_cursors: (u64, u64, u64),
        baseline_state: &CommandState,
        baseline_stored: &[Command],
        label: &'static str,
    ) {
        let result = admit_named_opt_in(store, NamedAdmissionAuthorized, command).unwrap();
        assert!(
            matches!(result, Accept::Collision),
            "{label}: conflicting command must be refused as a collision"
        );
        assert!(
            !matches!(result, Accept::Duplicate | Accept::Stale),
            "{label}: conflict must never look duplicate or stale"
        );
        assert!(
            cursors(store) == baseline_cursors,
            "{label}: conflict changed journal cursors"
        );
        assert!(
            store.command_state(&command.command_id).unwrap().as_ref() == Some(baseline_state),
            "{label}: conflict changed original receipt"
        );
        assert!(
            store.stored_commands().unwrap().as_slice() == baseline_stored,
            "{label}: conflict changed stored commands"
        );
    }

    fn live_receipts(store: &WorkerStore) -> Vec<toml::Value> {
        let first = store.receipts.first_seq();
        let last = store.receipts.last_seq();
        if first > last {
            return Vec::new();
        }
        store
            .receipts
            .read_from(first, MAX_MESSAGE_BYTES)
            .unwrap()
            .into_iter()
            .map(|record| {
                let Ok(text) = std::str::from_utf8(&record.payload) else {
                    panic!("receipt journal entry is not UTF-8");
                };
                let Ok(value) = toml::from_str(text) else {
                    panic!("receipt journal entry is not valid TOML");
                };
                value
            })
            .collect()
    }

    fn assert_live_named_receipt(store: &WorkerStore, command_id: &str, canary: &str) {
        let receipts = live_receipts(store);
        assert!(!receipts.is_empty(), "live receipt journal is empty");
        let mut found = false;
        for record in &receipts {
            let rendered = toml::to_string(record).unwrap();
            assert!(
                !rendered.contains(canary),
                "live receipt retained named command content"
            );
            if record.get("command_id").and_then(toml::Value::as_str) == Some(command_id) {
                found = true;
                assert!(
                    record.get("forgotten").and_then(toml::Value::as_bool) != Some(true),
                    "live named receipt was already forgotten"
                );
            }
        }
        assert!(found, "live named receipt is missing before forgetting");
    }

    fn assert_minimal_named_tombstone(store: &WorkerStore, command_id: &str, forbidden: &[&str]) {
        let receipts = live_receipts(store);
        assert!(!receipts.is_empty(), "receipt journal has no tombstone");
        let mut found = false;
        for record in &receipts {
            let rendered = toml::to_string(record).unwrap();
            if record.get("command_id").and_then(toml::Value::as_str) != Some(command_id) {
                continue;
            }
            assert!(
                record.get("forgotten").and_then(toml::Value::as_bool) == Some(true),
                "named tombstone was not retained"
            );
            found = true;
            for key in [
                "account",
                "profile_id",
                "binding_revision",
                "execution_id",
                "input_id",
                "conversation_id",
                "content",
                "payload",
                "model",
                "settings",
                "harness",
                "pricing",
                "expected_running_command_id",
            ] {
                assert!(
                    record.get(key).is_none(),
                    "named tombstone retained a private binding or payload field"
                );
            }
            for value in forbidden {
                assert!(
                    !rendered.contains(value),
                    "named tombstone retained private value"
                );
            }
        }
        assert!(found, "retained named tombstone is missing");
    }

    #[test]
    fn named_opt_in_requires_explicit_authorization_and_confirmed_floor() {
        let (_dir, mut store, _) = floor_three_store();
        // Контроли прежнего пути вызывают реальный accept_command без опции напрямую.
        let legacy = legacy_command(&id(301), 1, &id(201));
        let result = store.accept_command(&legacy).unwrap();
        assert!(
            matches!(result, Accept::Stored { .. }),
            "legacy command was not stored"
        );

        let named = go_input_command(&id(302), 3, &NamedFixture::default());
        let inbox_before = store.inbox.last_seq();
        let result = store.accept_command(&named).unwrap();
        assert!(
            matches!(
                result,
                Accept::Rejected {
                    reason: "unsupported_command",
                    ..
                }
            ),
            "unopted named command was not refused"
        );
        assert!(
            store.inbox.last_seq() == inbox_before,
            "unopted named command entered inbox"
        );
        assert!(
            !store
                .stored_commands()
                .unwrap()
                .iter()
                .any(|command| command.command_id == named.command_id),
            "unopted named command was stored"
        );

        let unconfirmed = private_dir();
        std::fs::write(
            unconfirmed.path().join("hub.toml"),
            format!(
                "restore_generation = {{ version = 3, uuid = \"{}\" }}\n",
                Uuid::now_v7()
            ),
        )
        .unwrap();
        let mut unconfirmed_store = WorkerStore::open(unconfirmed.path()).unwrap();
        assert!(
            unconfirmed_store.hub.floor == ReaderFloorLevel::V3,
            "unconfirmed floor three metadata was not read"
        );
        assert!(
            unconfirmed_store.hub.floor_witness_synced.is_none(),
            "missing witness was treated as confirmed"
        );
        let named_unconfirmed = go_input_command(&id(303), 3, &NamedFixture::default());
        let result = unconfirmed_store
            .accept_command(&named_unconfirmed)
            .unwrap();
        assert!(
            matches!(
                result,
                Accept::Rejected {
                    reason: "unsupported_command",
                    ..
                }
            ),
            "unconfirmed floor allowed named command"
        );
        assert!(
            unconfirmed_store.inbox.last_seq() == 0,
            "named command entered unconfirmed inbox"
        );
        drop(unconfirmed_store);
        assert!(
            !unconfirmed.path().join(".bound-reader-floor.toml").exists(),
            "mere open finished missing witness"
        );
    }

    #[test]
    fn malformed_named_pins_are_rejected_before_inbox_on_confirmed_floor() {
        let (_dir, mut store, _) = floor_three_store();
        let mut zero_pricing = paid_binding();
        zero_pricing.pricing = GoPricing::Unspecified as i32;
        let mut unknown_pricing = paid_binding();
        unknown_pricing.pricing = 99;
        let mut bad_harness = paid_binding();
        bad_harness.harness = "codex".into();
        let mut bad_account = paid_binding();
        bad_account.account = "UPPER".into();
        let mut bad_profile = paid_binding();
        bad_profile.profile_id = "has space".into();
        let zero_fixture = NamedFixture {
            binding: zero_pricing,
            ..NamedFixture::default()
        };
        let unknown_fixture = NamedFixture {
            binding: unknown_pricing,
            ..NamedFixture::default()
        };
        let harness_fixture = NamedFixture {
            binding: bad_harness,
            ..NamedFixture::default()
        };
        let account_fixture = NamedFixture {
            binding: bad_account,
            ..NamedFixture::default()
        };
        let profile_fixture = NamedFixture {
            binding: bad_profile,
            ..NamedFixture::default()
        };
        let mismatched_fixture = NamedFixture {
            settings_model: Some(MODEL_FREE.into()),
            ..NamedFixture::default()
        };
        let malformed = vec![
            ("zero pricing", go_start_command(&id(310), 1, &zero_fixture)),
            (
                "unknown pricing",
                go_input_command(&id(311), 1, &unknown_fixture),
            ),
            (
                "bad harness",
                go_start_command(&id(312), 1, &harness_fixture),
            ),
            (
                "bad account",
                go_input_command(&id(313), 1, &account_fixture),
            ),
            (
                "bad profile",
                go_input_command(&id(314), 1, &profile_fixture),
            ),
            (
                "missing start binding",
                Command {
                    command_id: id(315),
                    dispatch_attempt: 1,
                    execution_id: id(210),
                    execution_generation: 1,
                    kind: Some(command::Kind::GoStart(GoStart {
                        binding: None,
                        start: Some(StartExecution::default()),
                    })),
                },
            ),
            (
                "missing input",
                Command {
                    command_id: id(316),
                    dispatch_attempt: 1,
                    execution_id: id(210),
                    execution_generation: 1,
                    kind: Some(command::Kind::GoInput(GoInput {
                        binding: Some(paid_binding()),
                        input: None,
                    })),
                },
            ),
            (
                "mismatched settings model",
                go_input_command(&id(317), 1, &mismatched_fixture),
            ),
            (
                "missing steer",
                Command {
                    command_id: id(318),
                    dispatch_attempt: 1,
                    execution_id: id(210),
                    execution_generation: 1,
                    kind: Some(command::Kind::GoSteer(GoSteer {
                        binding: Some(paid_binding()),
                        steer: None,
                    })),
                },
            ),
        ];
        for (label, command) in malformed {
            let inbox_before = store.inbox.last_seq();
            let result =
                admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &command).unwrap();
            assert!(
                matches!(
                    result,
                    Accept::Rejected {
                        reason: "unsupported_command",
                        ..
                    }
                ),
                "{label}: malformed named pin was not rejected"
            );
            assert!(
                store.inbox.last_seq() == inbox_before,
                "{label}: malformed named pin entered inbox"
            );
            assert!(
                !store
                    .stored_commands()
                    .unwrap()
                    .iter()
                    .any(|stored| stored.command_id == command.command_id),
                "{label}: malformed named pin was stored"
            );
            let state = store
                .command_state(&command.command_id)
                .unwrap()
                .expect("rejected receipt");
            assert!(state.terminal, "{label}: rejection is not terminal");
        }
    }

    #[test]
    fn legacy_receipt_collision_with_named_attempt_does_not_mutate() {
        let (_dir, mut store, _) = floor_three_store();
        let command_id = id(320);
        let execution = id(220);
        let legacy = legacy_command(&command_id, 5, &execution);
        let result = store.accept_command(&legacy).unwrap();
        assert!(
            matches!(result, Accept::Stored { .. }),
            "legacy control was not stored"
        );
        let baseline_cursors = cursors(&store);
        let baseline_state = store.command_state(&command_id).unwrap().unwrap();
        let baseline_inbox = store.inbox_command(&command_id, 5).unwrap();
        let baseline_stored = store.stored_commands().unwrap();
        let fixture = NamedFixture {
            execution_id: execution,
            ..NamedFixture::default()
        };
        for command in [
            go_start_command(&command_id, 4, &fixture),
            go_input_command(&command_id, 5, &fixture),
            go_steer_command(&command_id, 6, &fixture),
        ] {
            let result =
                admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &command).unwrap();
            assert!(
                matches!(result, Accept::Collision),
                "named over legacy must collide"
            );
            assert!(
                !matches!(result, Accept::Duplicate | Accept::Stale),
                "named over legacy must not look duplicate or stale"
            );
            assert!(
                cursors(&store) == baseline_cursors,
                "named over legacy changed cursors"
            );
            assert!(
                store.command_state(&command_id).unwrap().unwrap() == baseline_state,
                "named over legacy changed original receipt"
            );
            assert!(
                store.inbox_command(&command_id, 5).unwrap() == baseline_inbox,
                "named over legacy changed legacy inbox"
            );
            assert!(
                store.stored_commands().unwrap() == baseline_stored,
                "named over legacy changed stored commands"
            );
        }
    }

    #[test]
    fn g2_313_named_attachment_permission_uses_the_stored_assignment() {
        let (dir, mut store, _) = floor_three_store();
        let input = go_input_command(&id(330), 1, &NamedFixture::default());
        assert!(matches!(
            admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &input).unwrap(),
            Accept::Stored { .. }
        ));
        drop(store);
        let store = WorkerStore::open(dir.path()).unwrap();
        assert!(
            !store
                .command_state(&input.command_id)
                .unwrap()
                .unwrap()
                .pilot_v1
        );
        assert!(store.attachment_delivery_allowed(&input).unwrap());
        let mut different = input.clone();
        different.execution_generation += 1;
        assert!(!store.attachment_delivery_allowed(&different).unwrap());
    }

    #[test]
    fn named_go_start_input_and_steer_store_exact_payloads_on_confirmed_floor() {
        let (_dir, mut store, _) = floor_three_store();
        let execution = id(230);
        let start_id = id(330);
        let input_id = id(331);
        let steer_id = id(332);
        let start_fixture = NamedFixture {
            execution_id: execution.clone(),
            generation: 1,
            ..NamedFixture::default()
        };
        let input_fixture = NamedFixture {
            execution_id: execution.clone(),
            generation: 1,
            settings_model: Some(MODEL_PAID.into()),
            text: "combined named input".into(),
            ..NamedFixture::default()
        };
        let steer_fixture = NamedFixture {
            execution_id: execution,
            generation: 1,
            settings_model: Some(MODEL_PAID.into()),
            expected_running_command_id: start_id.clone(),
            text: "exact named steer".into(),
            ..NamedFixture::default()
        };
        let start = go_start_command(&start_id, 1, &start_fixture);
        let input = go_input_command(&input_id, 2, &input_fixture);
        let steer = go_steer_command(&steer_id, 3, &steer_fixture);
        for (label, command) in [("start", &start), ("input", &input), ("steer", &steer)] {
            let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, command).unwrap();
            assert!(
                matches!(result, Accept::Stored { .. }),
                "{label}: named command was not stored"
            );
            assert!(
                store
                    .inbox_command(&command.command_id, command.dispatch_attempt)
                    .unwrap()
                    .as_ref()
                    == Some(command),
                "{label}: stored command payload changed"
            );
        }
        assert!(
            store.stored_commands().unwrap() == vec![start.clone(), input.clone(), steer.clone()],
            "stored command list differs"
        );
        let Some(command::Kind::GoInput(go_input)) = input.kind.as_ref() else {
            unreachable!()
        };
        assert!(
            go_input
                .input
                .as_ref()
                .and_then(|input| input.settings.as_ref())
                .map(|settings| settings.model.as_str())
                == Some(MODEL_PAID),
            "combined input model setting was not preserved"
        );
        let Some(command::Kind::GoSteer(go_steer)) = steer.kind.as_ref() else {
            unreachable!()
        };
        let steer_payload = go_steer.steer.as_ref().unwrap();
        assert!(
            steer_payload.expected_running_command_id == start_id,
            "steer running target was not preserved"
        );
        assert!(
            steer_payload.settings.is_some(),
            "steer settings were not preserved"
        );
    }

    #[test]
    fn named_same_identity_retries_follow_existing_attempt_rules() {
        let (_dir, mut store, _) = floor_three_store();
        let command_id = id(340);
        let fixture = NamedFixture {
            execution_id: id(240),
            settings_model: Some(MODEL_PAID.into()),
            text: "same identity".into(),
            ..NamedFixture::default()
        };
        let command = go_input_command(&command_id, 3, &fixture);
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &command).unwrap();
        assert!(
            matches!(result, Accept::Stored { .. }),
            "named command was not stored"
        );
        let stored_cursors = cursors(&store);
        let state = store.command_state(&command_id).unwrap().unwrap();

        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &command).unwrap();
        assert!(
            matches!(result, Accept::Duplicate),
            "same identity equal attempt must be duplicate"
        );
        assert!(
            cursors(&store) == stored_cursors,
            "duplicate changed cursors"
        );
        assert!(
            store.command_state(&command_id).unwrap().unwrap() == state,
            "duplicate changed receipt"
        );

        let mut lower = command.clone();
        lower.dispatch_attempt = 2;
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &lower).unwrap();
        assert!(
            matches!(result, Accept::Stale),
            "same identity lower attempt must be stale"
        );
        assert!(cursors(&store) == stored_cursors, "stale changed cursors");
        assert!(
            store.command_state(&command_id).unwrap().unwrap() == state,
            "stale changed receipt"
        );

        let mut higher = command.clone();
        higher.dispatch_attempt = 4;
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &higher).unwrap();
        assert!(
            matches!(result, Accept::Redelivered { .. }),
            "same identity higher attempt must be redelivered"
        );
        assert!(
            store.inbox_command(&command_id, 4).unwrap().as_ref() == Some(&higher),
            "higher attempt stored payload changed"
        );
        assert!(
            store.inbox_command(&command_id, 3).unwrap().is_none(),
            "old attempt stayed active after higher retry"
        );
        assert!(
            store.command_state(&command_id).unwrap().unwrap().attempt == 4,
            "higher attempt receipt was not recorded"
        );
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &higher).unwrap();
        assert!(
            matches!(result, Accept::Duplicate),
            "repeated higher attempt must be duplicate"
        );
    }

    #[test]
    fn named_changed_binding_conflicts_without_mutating_for_all_attempts() {
        let (_dir, mut store, _) = floor_three_store();
        let command_id = id(350);
        let execution = id(250);
        let original = go_input_command(
            &command_id,
            3,
            &NamedFixture {
                execution_id: execution.clone(),
                ..NamedFixture::default()
            },
        );
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &original).unwrap();
        assert!(
            matches!(result, Accept::Stored { .. }),
            "named command was not stored"
        );
        let baseline_cursors = cursors(&store);
        let baseline_state = store.command_state(&command_id).unwrap().unwrap();
        let baseline_stored = store.stored_commands().unwrap();

        let mut changed_binding = paid_binding();
        changed_binding.binding_revision = id(251);
        let changed_fixture = NamedFixture {
            execution_id: execution.clone(),
            binding: changed_binding,
            ..NamedFixture::default()
        };
        for attempt in [2, 3, 4] {
            let changed = go_input_command(&command_id, attempt, &changed_fixture);
            assert_conflict_without_mutation(
                &mut store,
                &changed,
                baseline_cursors,
                &baseline_state,
                &baseline_stored,
                "changed binding attempt",
            );
        }
        let changed_harness = go_input_command(
            &command_id,
            5,
            &NamedFixture {
                execution_id: execution,
                binding: pi_free_binding(),
                ..NamedFixture::default()
            },
        );
        assert_conflict_without_mutation(
            &mut store,
            &changed_harness,
            baseline_cursors,
            &baseline_state,
            &baseline_stored,
            "changed harness",
        );
    }

    #[test]
    fn named_retargeting_same_id_conflicts_without_mutating() {
        let (_dir, mut store, _) = floor_three_store();
        let command_id = id(360);
        let execution = id(260);
        let running = id(361);
        let original_fixture = NamedFixture {
            execution_id: execution.clone(),
            settings_model: Some(MODEL_PAID.into()),
            expected_running_command_id: running.clone(),
            text: "original steer".into(),
            ..NamedFixture::default()
        };
        let original = go_steer_command(&command_id, 3, &original_fixture);
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &original).unwrap();
        assert!(
            matches!(result, Accept::Stored { .. }),
            "named steer was not stored"
        );
        let baseline_cursors = cursors(&store);
        let baseline_state = store.command_state(&command_id).unwrap().unwrap();
        let baseline_stored = store.stored_commands().unwrap();

        let cases = vec![
            (
                "changed steer goal",
                go_steer_command(
                    &command_id,
                    4,
                    &NamedFixture {
                        expected_running_command_id: id(362),
                        ..original_fixture.clone()
                    },
                ),
            ),
            (
                "changed execution",
                go_steer_command(
                    &command_id,
                    5,
                    &NamedFixture {
                        execution_id: id(261),
                        ..original_fixture.clone()
                    },
                ),
            ),
            (
                "changed generation",
                go_steer_command(
                    &command_id,
                    6,
                    &NamedFixture {
                        generation: 3,
                        ..original_fixture.clone()
                    },
                ),
            ),
            (
                "changed kind",
                go_input_command(
                    &command_id,
                    7,
                    &NamedFixture {
                        settings_model: None,
                        text: "changed kind".into(),
                        ..original_fixture
                    },
                ),
            ),
        ];
        for (label, command) in cases {
            assert_conflict_without_mutation(
                &mut store,
                &command,
                baseline_cursors,
                &baseline_state,
                &baseline_stored,
                label,
            );
        }
    }

    #[test]
    fn named_transmitted_state_survives_conflict_and_retry_rules() {
        let (_dir, mut store, _) = floor_three_store();
        let command_id = id(370);
        let execution = id(270);
        let original = go_input_command(
            &command_id,
            3,
            &NamedFixture {
                execution_id: execution.clone(),
                text: "transmitted named input".into(),
                ..NamedFixture::default()
            },
        );
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &original).unwrap();
        assert!(
            matches!(result, Accept::Stored { .. }),
            "named command was not stored"
        );
        store.note_transmitted(&command_id).unwrap();
        let baseline_cursors = cursors(&store);
        let baseline_state = store.command_state(&command_id).unwrap().unwrap();
        assert!(
            baseline_state.transmitted,
            "transmission state was not recorded"
        );
        let baseline_stored = store.stored_commands().unwrap();

        let mut changed_binding = paid_binding();
        changed_binding.binding_revision = id(271);
        let changed = go_input_command(
            &command_id,
            4,
            &NamedFixture {
                execution_id: execution.clone(),
                binding: changed_binding.clone(),
                text: "changed binding after transmission".into(),
                ..NamedFixture::default()
            },
        );
        assert_conflict_without_mutation(
            &mut store,
            &changed,
            baseline_cursors,
            &baseline_state,
            &baseline_stored,
            "changed binding after transmission",
        );

        let mut retry = original.clone();
        retry.dispatch_attempt = 4;
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &retry).unwrap();
        assert!(
            matches!(
                result,
                Accept::Rejected {
                    reason: "already_transmitted",
                    ..
                }
            ),
            "transmitted higher retry must keep existing rejection"
        );
        let after_retry = store.command_state(&command_id).unwrap().unwrap();
        assert!(
            after_retry.attempt == 4 && after_retry.transmitted && after_retry.terminal,
            "transmitted retry receipt changed incorrectly"
        );

        let after_retry_cursors = cursors(&store);
        let after_retry_stored = store.stored_commands().unwrap();
        let late_changed = go_input_command(
            &command_id,
            5,
            &NamedFixture {
                execution_id: execution,
                binding: changed_binding,
                text: "late changed binding".into(),
                ..NamedFixture::default()
            },
        );
        assert_conflict_without_mutation(
            &mut store,
            &late_changed,
            after_retry_cursors,
            &after_retry,
            &after_retry_stored,
            "late changed binding",
        );
    }

    #[test]
    fn named_terminal_state_survives_compaction_and_reopen() {
        let (dir, mut store, _) = floor_three_store();
        let command_id = id(375);
        let execution = id(275);
        let original = go_input_command(
            &command_id,
            3,
            &NamedFixture {
                execution_id: execution.clone(),
                text: "terminal named input".into(),
                ..NamedFixture::default()
            },
        );
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &original).unwrap();
        assert!(
            matches!(result, Accept::Stored { .. }),
            "named command was not stored"
        );
        store.mark_terminal(&command_id, 3).unwrap();
        let last_cj = store.cj.last_seq();
        store.on_cj_ack(last_cj).unwrap();
        let state_before = store.command_state(&command_id).unwrap().unwrap();
        assert!(state_before.terminal, "named receipt was not terminal");
        drop(store);

        let mut reopened = WorkerStore::open(dir.path()).unwrap();
        reopened.ensure_bound_reader_floor().unwrap();
        assert!(
            reopened.command_state(&command_id).unwrap().unwrap() == state_before,
            "terminal state did not survive compaction reopen"
        );
        let result =
            admit_named_opt_in(&mut reopened, NamedAdmissionAuthorized, &original).unwrap();
        assert!(
            matches!(result, Accept::Duplicate),
            "terminal named retry must be duplicate"
        );
        let baseline_cursors = cursors(&reopened);
        let baseline_stored = reopened.stored_commands().unwrap();
        assert!(
            baseline_stored.is_empty(),
            "terminal named command stayed stored"
        );
        let mut changed_binding = paid_binding();
        changed_binding.binding_revision = id(276);
        let changed = go_input_command(
            &command_id,
            3,
            &NamedFixture {
                execution_id: execution,
                binding: changed_binding,
                text: "changed binding on terminal".into(),
                ..NamedFixture::default()
            },
        );
        assert_conflict_without_mutation(
            &mut reopened,
            &changed,
            baseline_cursors,
            &state_before,
            &baseline_stored,
            "changed binding on terminal after compaction",
        );
    }

    #[test]
    fn named_receipt_collision_with_legacy_attempt_does_not_mutate() {
        let (_dir, mut store, _) = floor_three_store();
        let command_id = id(380);
        let execution = id(280);
        let named = go_input_command(
            &command_id,
            3,
            &NamedFixture {
                execution_id: execution.clone(),
                text: "named before legacy collision".into(),
                ..NamedFixture::default()
            },
        );
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &named).unwrap();
        assert!(
            matches!(result, Accept::Stored { .. }),
            "named command was not stored"
        );
        let baseline_cursors = cursors(&store);
        let baseline_state = store.command_state(&command_id).unwrap().unwrap();
        let baseline_stored = store.stored_commands().unwrap();
        for attempt in [2, 3, 4] {
            let legacy = legacy_command(&command_id, attempt, &execution);
            let result = store.accept_command(&legacy).unwrap();
            assert!(
                matches!(result, Accept::Collision),
                "legacy attempt must collide with named identity"
            );
            assert!(
                !matches!(result, Accept::Duplicate | Accept::Stale),
                "legacy collision must never look duplicate or stale"
            );
            assert!(
                cursors(&store) == baseline_cursors,
                "legacy collision changed cursors"
            );
            assert!(
                store.command_state(&command_id).unwrap().unwrap() == baseline_state,
                "legacy collision changed original receipt"
            );
            assert!(
                store.inbox_command(&command_id, 3).unwrap().as_ref() == Some(&named),
                "legacy collision changed named inbox"
            );
            assert!(
                store.stored_commands().unwrap() == baseline_stored,
                "legacy collision changed stored commands"
            );
        }
    }

    #[test]
    fn named_replay_after_forgetting_stays_blocked_after_compaction() {
        let (dir, mut store, _) = floor_three_store();
        let command_id = id(390);
        let execution = id(290);
        let named = go_input_command(
            &command_id,
            3,
            &NamedFixture {
                execution_id: execution.clone(),
                text: CANARY_TEXT.into(),
                ..NamedFixture::default()
            },
        );
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &named).unwrap();
        assert!(
            matches!(result, Accept::Stored { .. }),
            "named command was not stored"
        );
        assert_live_named_receipt(&store, &command_id, CANARY_TEXT);
        store.mark_terminal(&command_id, 3).unwrap();
        let last_cj = store.cj.last_seq();
        store.on_cj_ack(last_cj).unwrap();
        let removed = store
            .forget_receipts(std::slice::from_ref(&execution), &id(391))
            .unwrap();
        assert!(removed >= 1, "named receipt was not forgotten");
        let profile_id = id(202);
        let binding_revision = id(203);
        let input_id = id(501);
        let conversation_id = id(401);
        let forbidden = [
            CANARY_TEXT,
            "go-primary",
            &profile_id,
            &binding_revision,
            &execution,
            &input_id,
            &conversation_id,
            MODEL_PAID,
        ];
        assert_minimal_named_tombstone(&store, &command_id, &forbidden);
        drop(store);

        let mut reopened = WorkerStore::open(dir.path()).unwrap();
        reopened.ensure_bound_reader_floor().unwrap();
        assert_minimal_named_tombstone(&reopened, &command_id, &forbidden);
        let baseline_cursors = cursors(&reopened);
        let replay = admit_named_opt_in(&mut reopened, NamedAdmissionAuthorized, &named).unwrap();
        assert!(
            matches!(replay, Accept::Collision),
            "forgotten named replay must collide"
        );
        assert!(
            !matches!(replay, Accept::Duplicate | Accept::Stale),
            "forgotten named replay must never look duplicate or stale"
        );
        assert!(
            cursors(&reopened) == baseline_cursors,
            "forgotten named replay changed cursors"
        );
        assert!(
            reopened.stored_commands().unwrap().is_empty(),
            "forgotten named replay was stored again"
        );

        let mut changed_attempt = named.clone();
        changed_attempt.dispatch_attempt = 4;
        let replay_higher =
            admit_named_opt_in(&mut reopened, NamedAdmissionAuthorized, &changed_attempt).unwrap();
        assert!(
            matches!(replay_higher, Accept::Collision),
            "forgotten higher replay must collide"
        );
        assert!(
            cursors(&reopened) == baseline_cursors,
            "forgotten higher replay changed cursors"
        );

        let legacy_replay = legacy_command(&command_id, 5, &execution);
        let result = reopened.accept_command(&legacy_replay).unwrap();
        assert!(
            matches!(result, Accept::Collision),
            "legacy replay after named forgetting must collide"
        );
        assert!(
            cursors(&reopened) == baseline_cursors,
            "legacy replay after forgetting changed cursors"
        );
        assert!(
            reopened.stored_commands().unwrap().is_empty(),
            "legacy replay after forgetting was stored again"
        );
    }

    #[test]
    fn named_admission_refuses_unready_floor_and_rollback_intent_without_writes() {
        let command = go_input_command(
            &id(400),
            3,
            &NamedFixture {
                execution_id: id(400),
                ..NamedFixture::default()
            },
        );
        let authorization = NamedGoAdmissionAuthorized::for_test();

        let absent = private_dir();
        let mut store = WorkerStore::open(absent.path()).unwrap();
        let before = cursors(&store);
        let result = store.accept_named_command_authorized(&command, authorization);
        assert!(
            matches!(result, Err(StoreError::ReaderFloor(_))),
            "absent floor admitted named command"
        );
        assert!(cursors(&store) == before, "absent floor writes occurred");
        assert!(
            !absent.path().join("hub.toml").exists(),
            "absent floor metadata appeared"
        );
        assert!(
            !absent.path().join(".bound-reader-floor.toml").exists(),
            "absent floor witness appeared"
        );
        assert!(
            store.restore_generation().is_ok(),
            "floor refusal poisoned absent store"
        );
        drop(store);

        let floor_two = private_dir();
        let generation = Uuid::now_v7();
        let mut store = WorkerStore::open(floor_two.path()).unwrap();
        store.set_restore_generation(generation).unwrap();
        store.ensure_bound_reader_floor().unwrap();
        let hub_before = std::fs::read(floor_two.path().join("hub.toml")).unwrap();
        let witness_before =
            std::fs::read(floor_two.path().join(".bound-reader-floor.toml")).unwrap();
        let before = cursors(&store);
        let result = store.accept_named_command_authorized(&command, authorization);
        assert!(
            matches!(result, Err(StoreError::ReaderFloor(_))),
            "floor two admitted named command"
        );
        assert!(cursors(&store) == before, "floor two writes occurred");
        assert!(
            std::fs::read(floor_two.path().join("hub.toml")).unwrap() == hub_before,
            "floor two primary changed"
        );
        assert!(
            std::fs::read(floor_two.path().join(".bound-reader-floor.toml")).unwrap()
                == witness_before,
            "floor two witness changed"
        );
        assert!(
            store.restore_generation().is_ok(),
            "floor refusal poisoned floor two store"
        );
        drop(store);

        let unconfirmed = private_dir();
        let generation = Uuid::now_v7();
        std::fs::write(
            unconfirmed.path().join("hub.toml"),
            format!("restore_generation = {{ version = 3, uuid = \"{generation}\" }}\n"),
        )
        .unwrap();
        let hub_before = std::fs::read(unconfirmed.path().join("hub.toml")).unwrap();
        let mut store = WorkerStore::open(unconfirmed.path()).unwrap();
        assert!(
            store.hub.floor_witness_synced.is_none(),
            "unconfirmed witness was assumed synced"
        );
        let before = cursors(&store);
        let result = store.accept_named_command_authorized(&command, authorization);
        assert!(
            matches!(result, Err(StoreError::ReaderFloor(_))),
            "unconfirmed floor three admitted named command"
        );
        assert!(
            cursors(&store) == before,
            "unconfirmed floor wrote named records"
        );
        assert!(
            std::fs::read(unconfirmed.path().join("hub.toml")).unwrap() == hub_before,
            "unconfirmed floor primary changed"
        );
        assert!(
            !unconfirmed.path().join(".bound-reader-floor.toml").exists(),
            "unconfirmed admission confirmed witness"
        );
        assert!(
            store.restore_generation().is_ok(),
            "floor refusal poisoned unconfirmed store"
        );
        drop(store);

        let (rollback_dir, mut store, _) = floor_three_store();
        let intent = rollback_dir.path().join(".bound-reader-rollback.toml");
        std::fs::write(&intent, b"version = 1\n").unwrap();
        let hub_before = std::fs::read(rollback_dir.path().join("hub.toml")).unwrap();
        let witness_before =
            std::fs::read(rollback_dir.path().join(".bound-reader-floor.toml")).unwrap();
        let before = cursors(&store);
        let result = store.accept_named_command_authorized(&command, authorization);
        assert!(
            matches!(result, Err(StoreError::ReaderFloorBlocked)),
            "rollback intent admitted named command"
        );
        assert!(
            cursors(&store) == before,
            "rollback intent wrote named records"
        );
        assert!(
            std::fs::read(rollback_dir.path().join("hub.toml")).unwrap() == hub_before,
            "rollback intent changed primary"
        );
        assert!(
            std::fs::read(rollback_dir.path().join(".bound-reader-floor.toml")).unwrap()
                == witness_before,
            "rollback intent changed witness"
        );
        assert!(intent.exists(), "rollback intent disappeared");
        assert!(
            store.restore_generation().is_ok(),
            "rollback refusal poisoned store"
        );
    }

    #[test]
    fn oversized_named_input_is_rejected_before_inbox_on_confirmed_floor() {
        let (_dir, mut store, _) = floor_three_store();
        let command = go_input_command(
            &id(405),
            1,
            &NamedFixture {
                execution_id: id(405),
                text: "x".repeat(MAX_INPUT_TEXT_BYTES + 1),
                ..NamedFixture::default()
            },
        );
        let inbox_before = store.inbox.last_seq();
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &command).unwrap();
        assert!(
            matches!(
                result,
                Accept::Rejected {
                    reason: "unsupported_command",
                    ..
                }
            ),
            "oversized named input was not rejected"
        );
        assert!(
            store.inbox.last_seq() == inbox_before,
            "oversized named input entered inbox"
        );
        assert!(
            store.stored_commands().unwrap().is_empty(),
            "oversized named input was stored"
        );
    }

    #[test]
    fn named_stored_crash_boundaries_reconcile_identity_without_duplicate_cj() {
        let scenarios = [
            (
                AppendPoint::Inbox,
                &[AppendPoint::Cj, AppendPoint::Receipt][..],
            ),
            (AppendPoint::Cj, &[AppendPoint::Receipt][..]),
            (AppendPoint::Receipt, &[][..]),
        ];
        for (point, repairs) in scenarios {
            let dir = private_dir();
            let generation = Uuid::now_v7();
            std::fs::write(
                dir.path().join("hub.toml"),
                format!("restore_generation = {{ version = 3, uuid = \"{generation}\" }}\n"),
            )
            .unwrap();
            std::fs::write(
                dir.path().join(".bound-reader-floor.toml"),
                b"version = 3\n",
            )
            .unwrap();
            let mut store = WorkerStore::open(dir.path()).unwrap();
            store.ensure_bound_reader_floor().unwrap();
            let command = go_input_command(
                &id(410),
                3,
                &NamedFixture {
                    execution_id: id(410),
                    text: "stored crash".into(),
                    ..NamedFixture::default()
                },
            );
            let authorization = NamedGoAdmissionAuthorized::for_test();
            store.crash_after = Some(point);
            let crashed = catch_unwind(AssertUnwindSafe(|| {
                store.accept_named_command_authorized(&command, authorization)
            }));
            assert!(crashed.is_err(), "named stored crash did not interrupt");
            assert!(
                store.inbox.last_seq() == 1,
                "named stored crash lost inbox evidence"
            );
            drop(store);

            for repair in repairs {
                OPEN_CRASH_AFTER.set(Some(*repair));
                assert!(
                    catch_unwind(|| WorkerStore::open(dir.path())).is_err(),
                    "named stored repair crash did not interrupt"
                );
            }
            let mut reopened = WorkerStore::open(dir.path()).unwrap();
            reopened.ensure_bound_reader_floor().unwrap();
            let facts = reopened.cj_records_from(1, MAX_MESSAGE_BYTES).unwrap();
            assert!(
                facts
                    .iter()
                    .filter(|record| {
                        matches!(
                            record.body.as_ref().and_then(|body| body.body.as_ref()),
                            Some(record_body::Body::CommandStored(_))
                        )
                    })
                    .count()
                    == 1,
                "named stored recovery duplicated CJ fact"
            );
            assert!(
                reopened
                    .command_state(&command.command_id)
                    .unwrap()
                    .is_some_and(|state| state.attempt == 3 && !state.terminal),
                "named stored recovery lost stored state"
            );
            assert!(
                reopened
                    .inbox_command(&command.command_id, 3)
                    .unwrap()
                    .as_ref()
                    == Some(&command),
                "named stored recovery lost inbox command"
            );
            let before = cursors(&reopened);
            let result =
                admit_named_opt_in(&mut reopened, NamedAdmissionAuthorized, &command).unwrap();
            assert!(
                matches!(result, Accept::Duplicate),
                "named stored recovery lost duplicate state"
            );
            assert!(
                cursors(&reopened) == before,
                "named stored duplicate wrote records"
            );
            let mut changed_binding = paid_binding();
            changed_binding.binding_revision = id(411);
            let changed = go_input_command(
                &command.command_id,
                3,
                &NamedFixture {
                    execution_id: id(410),
                    binding: changed_binding,
                    text: "stored crash changed".into(),
                    ..NamedFixture::default()
                },
            );
            let result =
                admit_named_opt_in(&mut reopened, NamedAdmissionAuthorized, &changed).unwrap();
            assert!(
                matches!(result, Accept::Collision),
                "named stored recovery lost immutable identity"
            );
            assert!(
                cursors(&reopened) == before,
                "named stored recovery conflict wrote records"
            );
        }
    }

    #[test]
    fn named_rejection_crash_boundaries_reconcile_proof_without_duplicate_cj() {
        let scenarios = [
            (AppendPoint::Cj, &[AppendPoint::Receipt][..]),
            (
                AppendPoint::Receipt,
                &[AppendPoint::Cj, AppendPoint::Receipt][..],
            ),
        ];
        for (point, repairs) in scenarios {
            let dir = private_dir();
            let generation = Uuid::now_v7();
            std::fs::write(
                dir.path().join("hub.toml"),
                format!("restore_generation = {{ version = 3, uuid = \"{generation}\" }}\n"),
            )
            .unwrap();
            std::fs::write(
                dir.path().join(".bound-reader-floor.toml"),
                b"version = 3\n",
            )
            .unwrap();
            let mut store = WorkerStore::open(dir.path()).unwrap();
            store.ensure_bound_reader_floor().unwrap();
            let mut bad_binding = paid_binding();
            bad_binding.pricing = GoPricing::Unspecified as i32;
            let execution = id(420);
            let command = go_input_command(
                &id(420),
                3,
                &NamedFixture {
                    execution_id: execution.clone(),
                    binding: bad_binding,
                    text: CANARY_TEXT.into(),
                    ..NamedFixture::default()
                },
            );
            let authorization = NamedGoAdmissionAuthorized::for_test();
            store.crash_after = Some(point);
            let crashed = catch_unwind(AssertUnwindSafe(|| {
                store.accept_named_command_authorized(&command, authorization)
            }));
            assert!(crashed.is_err(), "named rejection crash did not interrupt");
            assert!(store.inbox.last_seq() == 0, "named rejection entered inbox");
            drop(store);

            for repair in repairs {
                OPEN_CRASH_AFTER.set(Some(*repair));
                assert!(
                    catch_unwind(|| WorkerStore::open(dir.path())).is_err(),
                    "named rejection repair crash did not interrupt"
                );
            }
            let mut reopened = WorkerStore::open(dir.path()).unwrap();
            reopened.ensure_bound_reader_floor().unwrap();
            let facts = reopened.cj_records_from(1, MAX_MESSAGE_BYTES).unwrap();
            assert!(
                facts
                    .iter()
                    .filter(|record| {
                        matches!(
                            record.body.as_ref().and_then(|body| body.body.as_ref()),
                            Some(record_body::Body::CommandRejected(_))
                        )
                    })
                    .count()
                    == 1,
                "named rejection recovery duplicated CJ fact"
            );
            assert!(
                reopened.inbox.last_seq() == 0,
                "named rejection recovery created inbox record"
            );
            let state = reopened
                .command_state(&command.command_id)
                .unwrap()
                .expect("named rejection state missing");
            assert!(
                state.attempt == 3 && state.terminal,
                "named rejection recovery lost terminal state"
            );
            let receipts = live_receipts(&reopened);
            assert!(
                !receipts.is_empty(),
                "named rejection recovery lost proof receipt"
            );
            for record in &receipts {
                assert!(
                    !toml::to_string(record).unwrap().contains(CANARY_TEXT),
                    "named rejection proof retained command content"
                );
            }
            let before = cursors(&reopened);
            let legacy = legacy_command(&command.command_id, 4, &execution);
            let result = reopened.accept_command(&legacy).unwrap();
            assert!(
                matches!(result, Accept::Collision),
                "named rejection proof allowed legacy retry"
            );
            assert!(
                cursors(&reopened) == before,
                "named rejection legacy retry wrote records"
            );
            let valid = go_input_command(
                &command.command_id,
                5,
                &NamedFixture {
                    execution_id: execution,
                    text: "new valid retry".into(),
                    ..NamedFixture::default()
                },
            );
            let result =
                admit_named_opt_in(&mut reopened, NamedAdmissionAuthorized, &valid).unwrap();
            assert!(
                matches!(result, Accept::Collision),
                "named rejection proof allowed new named retry"
            );
            assert!(
                cursors(&reopened) == before,
                "named rejection named retry wrote records"
            );
        }
    }

    fn assignment(execution_id: &str) -> NamedAssignmentV1 {
        NamedAssignmentV1 {
            kind: NamedCommandKindV1::Input,
            execution_id: execution_id.into(),
            execution_generation: 2,
            input_id: Some(id(501)),
            conversation_id: id(401),
            expected_running_command_id: None,
            binding: NamedBindingV1 {
                account: "go-primary".into(),
                profile_id: id(202),
                binding_revision: id(203),
                harness: "opencode".into(),
                model: MODEL_PAID.into(),
                pricing: GoPricing::Paid as i32,
            },
        }
    }

    fn receipt_for(
        command_id: &str,
        attempt: u32,
        identity: Option<ReceiptIdentity>,
    ) -> ReceiptEntry {
        let execution_id = match &identity {
            Some(ReceiptIdentity::Named(assignment)) => Some(assignment.execution_id.clone()),
            _ => None,
        };
        ReceiptEntry {
            command_id: command_id.into(),
            attempt,
            class: ReceiptClass::Stored,
            inbox_seq: None,
            terminal: false,
            transmitted: false,
            pilot_v1: false,
            execution_id,
            forgotten: false,
            identity,
            pending_rejection: false,
            rejection_reason: None,
            post_store_rejection: None,
            native_handoff: false,
            native_input_control: NativeInputControlOutcome::default(),
            native_start_unissued: false,
            pending_post_store_rejection: false,
        }
    }

    fn append_receipt_record(store: &mut WorkerStore, entry: &ReceiptEntry) {
        store
            .receipts
            .append(toml::to_string(entry).unwrap().as_bytes())
            .unwrap();
    }

    fn disk_cursors(dir: &std::path::Path) -> (u64, u64, u64) {
        (
            open_journal(&dir.join("cj")).unwrap().last_seq(),
            open_journal(&dir.join("inbox")).unwrap().last_seq(),
            open_journal(&dir.join("receipts")).unwrap().last_seq(),
        )
    }

    fn append_cj_record(dir: &std::path::Path, body: record_body::Body) {
        let mut cj = open_journal(&dir.join("cj")).unwrap();
        cj.append(&RecordBody { body: Some(body) }.encode_to_vec())
            .unwrap();
    }

    fn append_torn_cj_tail(dir: &std::path::Path) {
        let mut segments: Vec<_> = std::fs::read_dir(dir.join("cj"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
            .collect();
        segments.sort();
        let segment = segments.pop().unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(segment)
            .unwrap();
        file.write_all(b"torn tail").unwrap();
        file.sync_all().unwrap();
    }

    #[test]
    fn named_reconcile_rejects_contradictory_receipt_history() {
        for mode in [
            "different_binding_higher",
            "legacy_envelope_higher",
            "stale_tail_lower",
            "same_attempt_different_binding",
            "transmission_regression",
        ] {
            let (dir, mut store, _) = floor_three_store();
            let command_id = id(500);
            let execution = id(500);
            let command = go_input_command(
                &command_id,
                3,
                &NamedFixture {
                    execution_id: execution.clone(),
                    text: "history".into(),
                    ..NamedFixture::default()
                },
            );
            let result =
                admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &command).unwrap();
            assert!(matches!(result, Accept::Stored { .. }), "{mode}: setup");
            match mode {
                "different_binding_higher" => {
                    let mut changed = assignment(&execution);
                    changed.binding.binding_revision = id(504);
                    append_receipt_record(
                        &mut store,
                        &receipt_for(
                            &command_id,
                            4,
                            Some(ReceiptIdentity::Named(Box::new(changed))),
                        ),
                    );
                }
                "legacy_envelope_higher" => {
                    let mut legacy = receipt_for(&command_id, 4, None);
                    legacy.execution_id = Some(execution.clone());
                    append_receipt_record(&mut store, &legacy);
                }
                "stale_tail_lower" => {
                    append_receipt_record(
                        &mut store,
                        &receipt_for(
                            &command_id,
                            2,
                            Some(ReceiptIdentity::Named(Box::new(assignment(&execution)))),
                        ),
                    );
                }
                "same_attempt_different_binding" => {
                    let mut changed = assignment(&execution);
                    changed.binding.binding_revision = id(505);
                    let mut entry = receipt_for(
                        &command_id,
                        3,
                        Some(ReceiptIdentity::Named(Box::new(changed))),
                    );
                    entry.inbox_seq = Some(1);
                    append_receipt_record(&mut store, &entry);
                }
                "transmission_regression" => {
                    store.note_transmitted(&command_id).unwrap();
                    let mut entry = store.index[&command_id].clone();
                    entry.transmitted = false;
                    append_receipt_record(&mut store, &entry);
                }
                other => panic!("unexpected mode {other}"),
            }
            drop(store);
            let before = disk_cursors(dir.path());
            assert!(
                WorkerStore::open(dir.path()).is_err(),
                "{mode}: contradictory receipt history was accepted"
            );
            assert_eq!(
                disk_cursors(dir.path()),
                before,
                "{mode}: failed reconcile wrote journals"
            );
        }
    }

    #[test]
    fn named_reconcile_keeps_blocked_tombstone_against_live_tail() {
        let (dir, mut store, _) = floor_three_store();
        let command_id = id(506);
        let execution = id(506);
        let command = go_input_command(
            &command_id,
            3,
            &NamedFixture {
                execution_id: execution.clone(),
                text: CANARY_TEXT.into(),
                ..NamedFixture::default()
            },
        );
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &command).unwrap();
        assert!(matches!(result, Accept::Stored { .. }));
        let identity = store.index[&command_id].identity.clone().unwrap();
        store.mark_terminal(&command_id, 3).unwrap();
        let last = store.cj.last_seq();
        store.on_cj_ack(last).unwrap();
        store
            .forget_receipts(std::slice::from_ref(&execution), &id(507))
            .unwrap();
        append_receipt_record(&mut store, &receipt_for(&command_id, 3, Some(identity)));
        drop(store);
        let before = disk_cursors(dir.path());
        assert!(
            WorkerStore::open(dir.path()).is_err(),
            "live tail overwrote blocked named tombstone"
        );
        assert_eq!(disk_cursors(dir.path()), before);
    }

    #[test]
    fn named_reconcile_rejects_invalid_named_proofs_before_repair() {
        let invalid_raw = vec![
            (
                "unknown_type",
                format!(
                    "command_id = \"{}\"\nattempt = 1\nclass = \"stored\"\nidentity = {{ version = 1, type = \"unknown\" }}\n",
                    id(510)
                ),
            ),
            (
                "unknown_version",
                format!(
                    "command_id = \"{}\"\nattempt = 1\nclass = \"stored\"\nidentity = {{ version = 2, type = \"blocked\" }}\n",
                    id(510)
                ),
            ),
            (
                "extra_identity_field",
                format!(
                    "command_id = \"{}\"\nattempt = 1\nclass = \"stored\"\nidentity = {{ version = 1, type = \"blocked\", extra = \"x\" }}\n",
                    id(510)
                ),
            ),
        ];
        for (label, text) in invalid_raw {
            let (dir, mut store, _) = floor_three_store();
            store.receipts.append(text.as_bytes()).unwrap();
            drop(store);
            let before = disk_cursors(dir.path());
            assert!(
                WorkerStore::open(dir.path()).is_err(),
                "{label}: invalid identity was accepted"
            );
            assert_eq!(disk_cursors(dir.path()), before, "{label}: wrote records");
        }

        let mut invalid_entries = Vec::new();
        invalid_entries.push(("noncanonical_identity_execution", {
            let mut entry = receipt_for(
                &id(511),
                1,
                Some(ReceiptIdentity::Named(Box::new(assignment("not-a-uuid")))),
            );
            entry.execution_id = Some("not-a-uuid".into());
            entry
        }));
        invalid_entries.push(("execution_id_disagrees", {
            let mut entry = receipt_for(
                &id(512),
                1,
                Some(ReceiptIdentity::Named(Box::new(assignment(&id(513))))),
            );
            entry.execution_id = Some(id(514));
            entry
        }));
        invalid_entries.push((
            "rejected_form_on_stored",
            receipt_for(
                &id(515),
                1,
                Some(ReceiptIdentity::Rejected(NamedCommandKindV1::Input)),
            ),
        ));
        invalid_entries.push(("blocked_not_forgotten", {
            receipt_for(&id(516), 1, Some(ReceiptIdentity::Blocked))
        }));
        invalid_entries.push(("untrusted_rejection_reason", {
            let mut entry = receipt_for(
                &id(517),
                1,
                Some(ReceiptIdentity::Rejected(NamedCommandKindV1::Input)),
            );
            entry.class = ReceiptClass::Rejected;
            entry.terminal = true;
            entry.pending_rejection = true;
            entry.rejection_reason = Some("not_a_stable_reason".into());
            entry
        }));
        for (label, entry) in invalid_entries {
            let (dir, mut store, _) = floor_three_store();
            append_receipt_record(&mut store, &entry);
            drop(store);
            let before = disk_cursors(dir.path());
            assert!(
                WorkerStore::open(dir.path()).is_err(),
                "{label}: invalid proof was accepted"
            );
            assert_eq!(disk_cursors(dir.path()), before, "{label}: wrote records");
        }

        let (dir, mut store, _) = floor_three_store();
        let command_id = id(518);
        let execution = id(518);
        let command = go_input_command(
            &command_id,
            3,
            &NamedFixture {
                execution_id: execution.clone(),
                text: "named without proof".into(),
                ..NamedFixture::default()
            },
        );
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &command).unwrap();
        assert!(matches!(result, Accept::Stored { .. }));
        drop(store);
        append_cj_record(
            dir.path(),
            record_body::Body::CommandStored(CommandStored {
                command_id: command_id.clone(),
                dispatch_attempt: 4,
                machine_time_ms: 1,
            }),
        );
        let before = disk_cursors(dir.path());
        assert!(
            WorkerStore::open(dir.path()).is_err(),
            "named stored CJ fact without inbox proof was accepted"
        );
        assert_eq!(disk_cursors(dir.path()), before);

        let (dir, store, _) = floor_three_store();
        drop(store);
        let command_id = id(519);
        let named = go_input_command(
            &command_id,
            3,
            &NamedFixture {
                execution_id: id(519),
                ..NamedFixture::default()
            },
        );
        let mut inbox = open_journal(&dir.path().join("inbox")).unwrap();
        inbox.append(&named.encode_to_vec()).unwrap();
        drop(inbox);
        let legacy = receipt_for(&command_id, 3, None);
        let mut receipts = open_journal(&dir.path().join("receipts")).unwrap();
        receipts
            .append(toml::to_string(&legacy).unwrap().as_bytes())
            .unwrap();
        drop(receipts);
        let before = disk_cursors(dir.path());
        assert!(
            WorkerStore::open(dir.path()).is_err(),
            "legacy receipt contradicted active named inbox evidence"
        );
        assert_eq!(disk_cursors(dir.path()), before);

        let (dir, mut store, _) = floor_three_store();
        let command_id = id(520);
        let command = go_input_command(
            &command_id,
            3,
            &NamedFixture {
                execution_id: id(520),
                ..NamedFixture::default()
            },
        );
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &command).unwrap();
        assert!(matches!(result, Accept::Stored { .. }));
        drop(store);
        append_cj_record(
            dir.path(),
            record_body::Body::CommandRejected(CommandRejected {
                command_id,
                dispatch_attempt: 3,
                reason: "unsupported_command".into(),
            }),
        );
        let before = disk_cursors(dir.path());
        assert!(
            WorkerStore::open(dir.path()).is_err(),
            "mixed stored and rejected named CJ facts were accepted"
        );
        assert_eq!(disk_cursors(dir.path()), before);
    }

    #[test]
    fn legacy_stored_command_accepts_later_rejected_cj_fact() {
        let dir = private_dir();
        let mut store = WorkerStore::open(dir.path()).unwrap();
        let command_id = Uuid::now_v7().to_string();
        let execution_id = Uuid::now_v7().to_string();
        let command = legacy_command(&command_id, 1, &execution_id);
        assert!(matches!(
            store.accept_command(&command).unwrap(),
            Accept::Stored { .. }
        ));
        store.mark_terminal(&command_id, 1).unwrap();
        drop(store);
        append_cj_record(
            dir.path(),
            record_body::Body::CommandRejected(CommandRejected {
                command_id: command_id.clone(),
                dispatch_attempt: 1,
                reason: "hub_capability_missing".into(),
            }),
        );
        let reopened = WorkerStore::open(dir.path()).unwrap();
        let state = reopened.command_state(&command_id).unwrap().unwrap();
        assert!(state.terminal);
        assert_eq!(state.class, ReceiptClass::Stored);
    }

    #[test]
    fn named_reconcile_requires_durable_floor_and_never_promotes_on_open() {
        let (dir, mut store, generation) = floor_three_store();
        let command = go_input_command(
            &id(530),
            1,
            &NamedFixture {
                execution_id: id(530),
                text: "durable floor".into(),
                ..NamedFixture::default()
            },
        );
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &command).unwrap();
        assert!(matches!(result, Accept::Stored { .. }));
        drop(store);

        let hub_path = dir.path().join("hub.toml");
        let witness_path = dir.path().join(".bound-reader-floor.toml");
        let hub_bytes = std::fs::read(&hub_path).unwrap();
        let witness_bytes = std::fs::read(&witness_path).unwrap();
        for (label, hub, witness) in [
            (
                "downgraded_v2",
                Some(format!(
                    "restore_generation = {{ version = 2, uuid = \"{generation}\" }}\n"
                )),
                Some("version = 2\n".to_string()),
            ),
            ("missing_witness", None, None),
            ("stale_witness", None, Some("version = 2\n".to_string())),
            (
                "plain_generation",
                Some(format!("restore_generation = \"{generation}\"\n")),
                None,
            ),
        ] {
            match &hub {
                Some(text) => std::fs::write(&hub_path, text).unwrap(),
                None => std::fs::write(&hub_path, &hub_bytes).unwrap(),
            }
            match &witness {
                Some(text) => std::fs::write(&witness_path, text).unwrap(),
                None => {
                    if witness_path.exists() {
                        std::fs::remove_file(&witness_path).unwrap();
                    }
                }
            }
            let before = disk_cursors(dir.path());
            let hub_before = std::fs::read(&hub_path).unwrap();
            let witness_present = witness_path.exists();
            let witness_before = witness_present.then(|| std::fs::read(&witness_path).unwrap());
            assert!(
                WorkerStore::open(dir.path()).is_err(),
                "{label}: named evidence opened beneath incompatible metadata"
            );
            assert_eq!(disk_cursors(dir.path()), before, "{label}: wrote journals");
            assert_eq!(std::fs::read(&hub_path).unwrap(), hub_before);
            assert_eq!(witness_path.exists(), witness_present);
            assert_eq!(
                witness_path
                    .exists()
                    .then(|| std::fs::read(&witness_path).unwrap()),
                witness_before
            );
            std::fs::write(&hub_path, &hub_bytes).unwrap();
            std::fs::write(&witness_path, &witness_bytes).unwrap();
        }

        let (dir, mut store, _) = floor_three_store();
        let command_id = id(531);
        let command = go_input_command(
            &command_id,
            3,
            &NamedFixture {
                execution_id: id(531),
                ..NamedFixture::default()
            },
        );
        store.crash_after = Some(AppendPoint::Inbox);
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                store.accept_named_command_authorized(
                    &command,
                    NamedGoAdmissionAuthorized::for_test(),
                )
            }))
            .is_err()
        );
        assert_eq!(store.inbox.last_seq(), 1);
        assert_eq!(store.cj.last_seq(), 0);
        assert_eq!(store.receipts.last_seq(), 0);
        drop(store);
        let generation = Uuid::now_v7();
        std::fs::write(
            dir.path().join("hub.toml"),
            format!("restore_generation = \"{generation}\"\n"),
        )
        .unwrap();
        std::fs::remove_file(dir.path().join(".bound-reader-floor.toml")).unwrap();
        let before = disk_cursors(dir.path());
        assert!(
            WorkerStore::open(dir.path()).is_err(),
            "named inbox evidence was repaired beneath plain metadata"
        );
        assert_eq!(disk_cursors(dir.path()), before);

        let (dir, mut store, _) = floor_three_store();
        let command_id = id(532);
        let command = go_input_command(
            &command_id,
            3,
            &NamedFixture {
                execution_id: id(532),
                text: "valid reopen".into(),
                ..NamedFixture::default()
            },
        );
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &command).unwrap();
        assert!(matches!(result, Accept::Stored { .. }));
        drop(store);
        let mut reopened = WorkerStore::open(dir.path()).unwrap();
        assert!(reopened.hub.floor_witness_synced.is_none());
        let before = cursors(&reopened);
        let result = reopened
            .accept_named_command_authorized(&command, NamedGoAdmissionAuthorized::for_test());
        assert!(
            matches!(result, Err(StoreError::ReaderFloor(_))),
            "reopen promoted witness sync without explicit confirmation"
        );
        assert_eq!(cursors(&reopened), before);
        reopened.ensure_bound_reader_floor().unwrap();
        let result = reopened
            .accept_named_command_authorized(&command, NamedGoAdmissionAuthorized::for_test())
            .unwrap();
        assert!(matches!(result, Accept::Duplicate));
        assert_eq!(cursors(&reopened), before);
    }

    #[test]
    fn named_admission_rechecks_durable_metadata_before_writes() {
        for mode in [
            "missing_generation",
            "changed_generation",
            "missing_witness",
            "downgraded_floor",
            "stale_witness",
        ] {
            let (dir, mut store, generation) = floor_three_store();
            let command = go_input_command(
                &id(540),
                1,
                &NamedFixture {
                    execution_id: id(540),
                    ..NamedFixture::default()
                },
            );
            let hub_path = dir.path().join("hub.toml");
            let witness_path = dir.path().join(".bound-reader-floor.toml");
            match mode {
                "missing_generation" => std::fs::remove_file(&hub_path).unwrap(),
                "changed_generation" => std::fs::write(
                    &hub_path,
                    format!(
                        "restore_generation = {{ version = 3, uuid = \"{}\" }}\n",
                        Uuid::now_v7()
                    ),
                )
                .unwrap(),
                "missing_witness" => std::fs::remove_file(&witness_path).unwrap(),
                "downgraded_floor" => {
                    std::fs::write(
                        &hub_path,
                        format!(
                            "restore_generation = {{ version = 2, uuid = \"{generation}\" }}\n"
                        ),
                    )
                    .unwrap();
                    std::fs::write(&witness_path, b"version = 2\n").unwrap();
                }
                "stale_witness" => std::fs::write(&witness_path, b"version = 2\n").unwrap(),
                other => panic!("unexpected mode {other}"),
            }
            let before = cursors(&store);
            let hub_before = std::fs::read(&hub_path).ok();
            let witness_before = std::fs::read(&witness_path).ok();
            let result = store
                .accept_named_command_authorized(&command, NamedGoAdmissionAuthorized::for_test());
            assert!(
                result.is_err(),
                "{mode}: stale metadata admitted named command"
            );
            assert_eq!(
                cursors(&store),
                before,
                "{mode}: stale metadata guard wrote records"
            );
            assert_eq!(std::fs::read(&hub_path).ok(), hub_before);
            assert_eq!(std::fs::read(&witness_path).ok(), witness_before);
            assert!(
                store.restore_generation().is_ok(),
                "{mode}: guard poisoned store"
            );
            let result = store
                .accept_named_command_authorized(&command, NamedGoAdmissionAuthorized::for_test());
            assert!(result.is_err(), "{mode}: stale metadata became usable");
            assert_eq!(cursors(&store), before);
            drop(store);
        }
    }

    #[test]
    fn named_validation_rejects_noncanonical_and_overflow_pins_before_persistence() {
        let (dir, mut store, _) = floor_three_store();
        let nil_id = Uuid::nil().to_string();
        let simple = |raw: &str| Uuid::parse_str(raw).unwrap().simple().to_string();
        let mut bad_model = paid_binding();
        bad_model.model = "anthropic/claude".into();
        let mut bad_model_settings = paid_binding();
        bad_model_settings.model = "anthropic/claude".into();
        let mut empty_model_suffix = paid_binding();
        empty_model_suffix.model = "opencode-go/".into();
        let mut slash_model = paid_binding();
        slash_model.model = "opencode-go/a/b".into();
        let mut wildcard_model = paid_binding();
        wildcard_model.model = "opencode-go/*".into();
        let mut bad_profile = paid_binding();
        bad_profile.profile_id = simple(&id(202));
        let mut nil_profile = paid_binding();
        nil_profile.profile_id = nil_id.clone();
        let mut bad_revision = paid_binding();
        bad_revision.binding_revision = simple(&id(203));
        let mut nil_revision = paid_binding();
        nil_revision.binding_revision = nil_id.clone();

        let mut commands = vec![
            ("noncanonical_command_id", {
                let mut command = go_input_command(
                    &id(600),
                    1,
                    &NamedFixture {
                        execution_id: id(600),
                        ..NamedFixture::default()
                    },
                );
                command.command_id = simple(&id(600));
                command
            }),
            (
                "noncanonical_profile",
                go_input_command(
                    &id(601),
                    1,
                    &NamedFixture {
                        execution_id: id(601),
                        binding: bad_profile,
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "nil_profile",
                go_input_command(
                    &id(602),
                    1,
                    &NamedFixture {
                        execution_id: id(602),
                        binding: nil_profile,
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "noncanonical_revision",
                go_input_command(
                    &id(603),
                    1,
                    &NamedFixture {
                        execution_id: id(603),
                        binding: bad_revision,
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "nil_revision",
                go_input_command(
                    &id(604),
                    1,
                    &NamedFixture {
                        execution_id: id(604),
                        binding: nil_revision,
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "noncanonical_execution",
                go_input_command(
                    &id(605),
                    1,
                    &NamedFixture {
                        execution_id: simple(&id(605)),
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "nil_execution",
                go_input_command(
                    &id(606),
                    1,
                    &NamedFixture {
                        execution_id: nil_id.clone(),
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "zero_generation",
                go_input_command(
                    &id(607),
                    1,
                    &NamedFixture {
                        execution_id: id(607),
                        generation: 0,
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "overflow_generation",
                go_input_command(
                    &id(608),
                    1,
                    &NamedFixture {
                        execution_id: id(608),
                        generation: u64::MAX,
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "zero_attempt",
                go_input_command(
                    &id(609),
                    0,
                    &NamedFixture {
                        execution_id: id(609),
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "non_go_model",
                go_start_command(
                    &id(610),
                    1,
                    &NamedFixture {
                        execution_id: id(610),
                        binding: bad_model,
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "non_go_model_in_settings",
                go_input_command(
                    &id(611),
                    1,
                    &NamedFixture {
                        execution_id: id(611),
                        binding: bad_model_settings,
                        settings_model: Some("anthropic/claude".into()),
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "empty_model_suffix",
                go_input_command(
                    &id(612),
                    1,
                    &NamedFixture {
                        execution_id: id(612),
                        binding: empty_model_suffix,
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "slash_model",
                go_input_command(
                    &id(613),
                    1,
                    &NamedFixture {
                        execution_id: id(613),
                        binding: slash_model,
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "wildcard_model",
                go_input_command(
                    &id(614),
                    1,
                    &NamedFixture {
                        execution_id: id(614),
                        binding: wildcard_model,
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "overlong_steer_target",
                go_steer_command(
                    &id(615),
                    1,
                    &NamedFixture {
                        execution_id: id(615),
                        expected_running_command_id: "x".repeat(129),
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "noncanonical_steer_target",
                go_steer_command(
                    &id(616),
                    1,
                    &NamedFixture {
                        execution_id: id(616),
                        expected_running_command_id: simple(&id(616)),
                        ..NamedFixture::default()
                    },
                ),
            ),
            (
                "nil_steer_target",
                go_steer_command(
                    &id(617),
                    1,
                    &NamedFixture {
                        execution_id: id(617),
                        expected_running_command_id: nil_id.clone(),
                        ..NamedFixture::default()
                    },
                ),
            ),
        ];
        let mut altered_conversation = go_input_command(
            &id(618),
            1,
            &NamedFixture {
                execution_id: id(618),
                ..NamedFixture::default()
            },
        );
        if let Some(command::Kind::GoInput(go)) = &mut altered_conversation.kind {
            go.input.as_mut().unwrap().conversation_id = simple(&id(401));
        }
        commands.push(("noncanonical_conversation", altered_conversation));
        let mut nil_conversation = go_input_command(
            &id(619),
            1,
            &NamedFixture {
                execution_id: id(619),
                ..NamedFixture::default()
            },
        );
        if let Some(command::Kind::GoInput(go)) = &mut nil_conversation.kind {
            go.input.as_mut().unwrap().conversation_id = nil_id.clone();
        }
        commands.push(("nil_conversation", nil_conversation));
        let mut altered_input = go_input_command(
            &id(620),
            1,
            &NamedFixture {
                execution_id: id(620),
                ..NamedFixture::default()
            },
        );
        if let Some(command::Kind::GoInput(go)) = &mut altered_input.kind {
            go.input.as_mut().unwrap().input_id = simple(&id(501));
        }
        commands.push(("noncanonical_input", altered_input));
        let mut nil_input = go_input_command(
            &id(621),
            1,
            &NamedFixture {
                execution_id: id(621),
                ..NamedFixture::default()
            },
        );
        if let Some(command::Kind::GoInput(go)) = &mut nil_input.kind {
            go.input.as_mut().unwrap().input_id = nil_id.clone();
        }
        commands.push(("nil_input", nil_input));

        let mut rejected_ids = Vec::new();
        for (label, command) in &commands {
            let inbox_before = store.inbox.last_seq();
            let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, command).unwrap();
            assert!(
                matches!(
                    result,
                    Accept::Rejected {
                        reason: "unsupported_command",
                        ..
                    }
                ),
                "{label}: malformed named pin was admitted"
            );
            assert_eq!(
                store.inbox.last_seq(),
                inbox_before,
                "{label}: entered inbox"
            );
            rejected_ids.push(receipt_id(&command.command_id));
        }
        assert!(store.stored_commands().unwrap().is_empty());
        let before = cursors(&store);
        let nil_command = go_input_command(
            &id(622),
            1,
            &NamedFixture {
                execution_id: id(622),
                ..NamedFixture::default()
            },
        );
        let mut nil_command = nil_command;
        nil_command.command_id = nil_id;
        assert_eq!(
            admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &nil_command).unwrap(),
            Accept::DroppedInvalidId
        );
        assert_eq!(cursors(&store), before);
        drop(store);

        let mut reopened = WorkerStore::open(dir.path()).unwrap();
        reopened.ensure_bound_reader_floor().unwrap();
        for command_id in rejected_ids {
            let state = reopened
                .command_state(&command_id)
                .unwrap()
                .expect("rejected named pin receipt");
            assert!(state.terminal && state.class == ReceiptClass::Rejected);
        }
    }

    #[test]
    fn named_retry_allows_changed_content_with_same_identity() {
        let (dir, mut store, _) = floor_three_store();
        let command_id = id(630);
        let execution = id(630);
        let first = go_input_command(
            &command_id,
            3,
            &NamedFixture {
                execution_id: execution.clone(),
                text: "first payload".into(),
                ..NamedFixture::default()
            },
        );
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &first).unwrap();
        assert!(matches!(result, Accept::Stored { .. }));
        let changed = go_input_command(
            &command_id,
            4,
            &NamedFixture {
                execution_id: execution,
                settings_model: Some(MODEL_PAID.into()),
                text: "second payload".into(),
                ..NamedFixture::default()
            },
        );
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &changed).unwrap();
        assert!(matches!(result, Accept::Redelivered { .. }));
        assert_eq!(
            store.inbox_command(&command_id, 4).unwrap().as_ref(),
            Some(&changed)
        );
        let before = cursors(&store);
        assert_eq!(
            admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &changed).unwrap(),
            Accept::Duplicate
        );
        assert_eq!(
            admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &first).unwrap(),
            Accept::Stale
        );
        assert_eq!(cursors(&store), before);
        drop(store);
        let mut reopened = WorkerStore::open(dir.path()).unwrap();
        reopened.ensure_bound_reader_floor().unwrap();
        let state = reopened.command_state(&command_id).unwrap().unwrap();
        assert_eq!(state.attempt, 4);
        assert_eq!(
            reopened.inbox_command(&command_id, 4).unwrap().as_ref(),
            Some(&changed)
        );
    }

    #[test]
    fn named_empty_steer_target_is_allowed_and_legacy_uuid_formats_work() {
        let (dir, mut store, _) = floor_three_store();
        let command = go_steer_command(
            &id(631),
            1,
            &NamedFixture {
                execution_id: id(631),
                expected_running_command_id: String::new(),
                text: "empty target".into(),
                ..NamedFixture::default()
            },
        );
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &command).unwrap();
        assert!(matches!(result, Accept::Stored { .. }));
        assert_eq!(
            store.inbox_command(&id(631), 1).unwrap().as_ref(),
            Some(&command)
        );
        let simple_command = Uuid::parse_str(&id(632)).unwrap().simple().to_string();
        let simple_execution = Uuid::parse_str(&id(633)).unwrap().simple().to_string();
        let legacy = legacy_command(&simple_command, 1, &simple_execution);
        assert!(matches!(
            store.accept_command(&legacy).unwrap(),
            Accept::Stored { .. }
        ));
        assert_eq!(store.accept_command(&legacy).unwrap(), Accept::Duplicate);
        let mut retry = legacy.clone();
        retry.dispatch_attempt = 2;
        assert!(matches!(
            store.accept_command(&retry).unwrap(),
            Accept::Redelivered { .. }
        ));
        drop(store);
        let mut reopened = WorkerStore::open(dir.path()).unwrap();
        reopened.ensure_bound_reader_floor().unwrap();
        assert_eq!(
            reopened.inbox_command(&simple_command, 2).unwrap().as_ref(),
            Some(&retry)
        );
        let steer_state = reopened.command_state(&id(631)).unwrap().unwrap();
        assert_eq!(steer_state.attempt, 1);
        assert_eq!(steer_state.class, ReceiptClass::Stored);
    }

    #[test]
    fn named_pending_rejection_waits_for_cj_truncation_reconciliation() {
        let (dir, mut store, _) = floor_three_store();
        let mut bad_binding = paid_binding();
        bad_binding.pricing = GoPricing::Unspecified as i32;
        let command = go_input_command(
            &id(640),
            3,
            &NamedFixture {
                execution_id: id(640),
                binding: bad_binding,
                text: CANARY_TEXT.into(),
                ..NamedFixture::default()
            },
        );
        store.crash_after = Some(AppendPoint::Receipt);
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                store.accept_named_command_authorized(
                    &command,
                    NamedGoAdmissionAuthorized::for_test(),
                )
            }))
            .is_err()
        );
        assert_eq!(store.inbox.last_seq(), 0);
        assert_eq!(store.cj.last_seq(), 0);
        drop(store);

        append_torn_cj_tail(dir.path());
        let mut reopened = WorkerStore::open(dir.path()).unwrap();
        assert!(reopened.cj_pending_truncation().unwrap().is_some());
        assert_eq!(reopened.cj.last_seq(), 0);
        assert_eq!(reopened.inbox.last_seq(), 0);
        let receipts = live_receipts(&reopened);
        let pending_receipt = receipts
            .iter()
            .find(|record| record.get("command_id").and_then(toml::Value::as_str) == Some(&id(640)))
            .expect("pending named rejection receipt");
        assert_eq!(
            pending_receipt
                .get("pending_rejection")
                .and_then(toml::Value::as_bool),
            Some(true),
            "pending rejection was cleared before CJ reconciliation"
        );
        let cut = reopened
            .cj_pending_truncation()
            .unwrap()
            .unwrap()
            .last_intact_seq;
        reopened
            .resolve_cj_truncation(TruncationDecision::Resume, cut)
            .unwrap();
        assert_eq!(reopened.cj.last_seq(), 1);
        let facts = reopened.cj_records_from(1, MAX_MESSAGE_BYTES).unwrap();
        assert_eq!(
            facts
                .iter()
                .filter(|record| {
                    matches!(
                        record.body.as_ref().and_then(|body| body.body.as_ref()),
                        Some(record_body::Body::CommandRejected(_))
                    )
                })
                .count(),
            1
        );
        let state = reopened.command_state(&id(640)).unwrap().unwrap();
        assert!(state.terminal && state.class == ReceiptClass::Rejected);
        let receipts = live_receipts(&reopened);
        let last = receipts
            .iter()
            .rev()
            .find(|record| record.get("command_id").and_then(toml::Value::as_str) == Some(&id(640)))
            .unwrap();
        assert_ne!(
            last.get("pending_rejection").and_then(toml::Value::as_bool),
            Some(true)
        );
    }

    fn minimal_tombstone_forbidden(execution: &str) -> Vec<String> {
        vec![
            CANARY_TEXT.to_owned(),
            "go-primary".into(),
            id(202),
            id(203),
            execution.to_owned(),
            id(501),
            id(401),
            MODEL_PAID.to_owned(),
        ]
    }

    fn assert_blocked_tombstone(
        store: &WorkerStore,
        command_id: &str,
        attempt: u32,
        execution: &str,
    ) {
        assert!(
            store.command_state(command_id).unwrap().is_none(),
            "blocked tombstone must stay out of live receipts"
        );
        let entry = store.forgotten.get(command_id).expect("blocked tombstone");
        assert!(entry.forgotten);
        assert_eq!(entry.attempt, attempt);
        assert_eq!(entry.identity, Some(ReceiptIdentity::Blocked));
        let forbidden = minimal_tombstone_forbidden(execution);
        let refs: Vec<&str> = forbidden.iter().map(String::as_str).collect();
        assert_minimal_named_tombstone(store, command_id, &refs);
    }

    #[test]
    fn named_forgotten_transmitted_retry_tombstone_survives_retained_cj() {
        let (dir, mut store, _) = floor_three_store();
        let command_id = id(650);
        let execution = id(651);
        let fixture = NamedFixture {
            execution_id: execution.clone(),
            text: CANARY_TEXT.into(),
            ..NamedFixture::default()
        };
        let original = go_input_command(&command_id, 3, &fixture);
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &original).unwrap();
        assert!(matches!(result, Accept::Stored { .. }));
        store.note_transmitted(&command_id).unwrap();
        store
            .append_cj_fact(record_body::Body::TransmissionStarted(
                canterlot_proto::worker::v1::InputTransmissionStarted {
                    command_id: command_id.clone(),
                    dispatch_attempt: 3,
                    machine_time_ms: 1,
                },
            ))
            .unwrap();
        let retry = go_input_command(&command_id, 4, &fixture);
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &retry).unwrap();
        assert!(
            matches!(
                result,
                Accept::Rejected {
                    reason: "already_transmitted",
                    ..
                }
            ),
            "transmitted retry must stay refused"
        );
        let state = store.command_state(&command_id).unwrap().unwrap();
        assert!(state.attempt == 4 && state.terminal && state.transmitted);
        let cj_before = store.cj.last_seq();
        assert_eq!(
            store
                .forget_receipts(std::slice::from_ref(&execution), &id(652))
                .unwrap(),
            1
        );
        assert_eq!(store.cj.last_seq(), cj_before);
        assert_eq!(live_receipts(&store).len(), 1);
        assert_blocked_tombstone(&store, &command_id, 4, &execution);
        drop(store);

        let mut reopened = WorkerStore::open(dir.path()).unwrap();
        reopened.ensure_bound_reader_floor().unwrap();
        assert_blocked_tombstone(&reopened, &command_id, 4, &execution);
        let before = cursors(&reopened);
        assert_eq!(
            admit_named_opt_in(&mut reopened, NamedAdmissionAuthorized, &retry).unwrap(),
            Accept::Collision
        );
        let legacy = legacy_command(&command_id, 5, &execution);
        assert_eq!(reopened.accept_command(&legacy).unwrap(), Accept::Collision);
        assert_eq!(cursors(&reopened), before);
        let last = reopened.cj.last_seq();
        reopened.on_cj_ack(last).unwrap();
        drop(reopened);

        let mut reopened = WorkerStore::open(dir.path()).unwrap();
        reopened.ensure_bound_reader_floor().unwrap();
        assert_blocked_tombstone(&reopened, &command_id, 4, &execution);
        assert_eq!(
            admit_named_opt_in(&mut reopened, NamedAdmissionAuthorized, &retry).unwrap(),
            Accept::Collision
        );
    }

    #[test]
    fn named_forgotten_oversized_rejection_tombstone_survives_retained_cj() {
        let (dir, mut store, _) = floor_three_store();
        let command_id = id(655);
        let execution = id(656);
        let command = go_input_command(
            &command_id,
            1,
            &NamedFixture {
                execution_id: execution.clone(),
                text: "x".repeat(MAX_INPUT_TEXT_BYTES + 1),
                ..NamedFixture::default()
            },
        );
        let result = admit_named_opt_in(&mut store, NamedAdmissionAuthorized, &command).unwrap();
        assert!(
            matches!(
                result,
                Accept::Rejected {
                    reason: "unsupported_command",
                    ..
                }
            ),
            "oversized named input must be refused"
        );
        let state = store.command_state(&command_id).unwrap().unwrap();
        assert!(state.terminal && state.class == ReceiptClass::Rejected);
        let cj_before = store.cj.last_seq();
        assert_eq!(
            store
                .forget_receipts(std::slice::from_ref(&execution), &id(657))
                .unwrap(),
            1
        );
        assert_eq!(store.cj.last_seq(), cj_before);
        assert_eq!(live_receipts(&store).len(), 1);
        assert_blocked_tombstone(&store, &command_id, 1, &execution);
        drop(store);

        let mut reopened = WorkerStore::open(dir.path()).unwrap();
        reopened.ensure_bound_reader_floor().unwrap();
        assert_blocked_tombstone(&reopened, &command_id, 1, &execution);
        let before = cursors(&reopened);
        assert_eq!(
            admit_named_opt_in(&mut reopened, NamedAdmissionAuthorized, &command).unwrap(),
            Accept::Collision
        );
        let legacy = legacy_command(&command_id, 2, &execution);
        assert_eq!(reopened.accept_command(&legacy).unwrap(), Accept::Collision);
        assert_eq!(cursors(&reopened), before);
        let last = reopened.cj.last_seq();
        reopened.on_cj_ack(last).unwrap();
        drop(reopened);

        let mut reopened = WorkerStore::open(dir.path()).unwrap();
        reopened.ensure_bound_reader_floor().unwrap();
        assert_blocked_tombstone(&reopened, &command_id, 1, &execution);
        assert_eq!(
            admit_named_opt_in(&mut reopened, NamedAdmissionAuthorized, &command).unwrap(),
            Accept::Collision
        );
    }

    #[test]
    fn named_pending_rejection_contradiction_fails_before_repair_writes() {
        for (label, stored_cj) in [
            ("different_rejected_reason", false),
            ("stored_cj_fact", true),
        ] {
            let (dir, mut store, _) = floor_three_store();
            let mut bad_binding = paid_binding();
            bad_binding.pricing = GoPricing::Unspecified as i32;
            let command = go_input_command(
                &id(660),
                3,
                &NamedFixture {
                    execution_id: id(661),
                    binding: bad_binding,
                    text: CANARY_TEXT.into(),
                    ..NamedFixture::default()
                },
            );
            store.crash_after = Some(AppendPoint::Receipt);
            assert!(
                catch_unwind(AssertUnwindSafe(|| {
                    store.accept_named_command_authorized(
                        &command,
                        NamedGoAdmissionAuthorized::for_test(),
                    )
                }))
                .is_err()
            );
            assert_eq!(store.inbox.last_seq(), 0);
            assert_eq!(store.cj.last_seq(), 0);
            drop(store);

            append_cj_record(
                dir.path(),
                record_body::Body::ExecutionState(canterlot_proto::worker::v1::ExecutionState {
                    execution_id: id(662),
                    generation: 1,
                    state: "stopped".into(),
                    outcome: "start_cancelled".into(),
                    ..Default::default()
                }),
            );
            if stored_cj {
                append_cj_record(
                    dir.path(),
                    record_body::Body::CommandStored(CommandStored {
                        command_id: id(660),
                        dispatch_attempt: 3,
                        machine_time_ms: 1,
                    }),
                );
            } else {
                append_cj_record(
                    dir.path(),
                    record_body::Body::CommandRejected(CommandRejected {
                        command_id: id(660),
                        dispatch_attempt: 3,
                        reason: "already_transmitted".into(),
                    }),
                );
            }
            let before = disk_cursors(dir.path());
            assert!(
                WorkerStore::open(dir.path()).is_err(),
                "{label}: contradictory pending rejection was accepted"
            );
            assert_eq!(disk_cursors(dir.path()), before, "{label}: wrote journals");
            assert!(
                !dir.path().join("cancelled_starts.toml").exists(),
                "{label}: repair wrote cancelled-starts state before pending check"
            );
        }
    }
    fn floor_two_store() -> (TempDir, WorkerStore, Uuid) {
        let dir = private_dir();
        let generation = Uuid::now_v7();
        let mut store = WorkerStore::open(dir.path()).unwrap();
        store.set_restore_generation(generation).unwrap();
        store.ensure_bound_reader_floor().unwrap();
        (dir, store, generation)
    }

    fn open_local_opt_in(store: &mut WorkerStore) -> NamedGoAdmissionAuthorized {
        let activation = store
            .activate_named_go_local_opt_in(NamedGoLocalOptInAuthorized::for_test())
            .unwrap();
        assert_eq!(activation.outcome, NamedGoLocalOptInOutcome::Activated);
        activation.admission().expect("activated admission")
    }

    #[test]
    fn local_named_go_opt_in_promotes_floor_three_preserving_generation() {
        let dir = private_dir();
        let generation = Uuid::now_v7();
        let mut store = WorkerStore::open(dir.path()).unwrap();
        store.set_restore_generation(generation).unwrap();
        drop(store);
        let mut store = WorkerStore::open(dir.path()).unwrap();
        assert_eq!(store.hub.floor, ReaderFloorLevel::Legacy);
        assert!(!dir.path().join(".bound-reader-floor.toml").exists());
        let admission = open_local_opt_in(&mut store);
        assert_eq!(store.restore_generation().unwrap(), Some(generation));
        assert_eq!(store.hub.floor, ReaderFloorLevel::V3);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("hub.toml")).unwrap(),
            format!("restore_generation = {{ version = 3, uuid = \"{generation}\" }}\n")
        );
        assert_eq!(
            std::fs::read(dir.path().join(".bound-reader-floor.toml")).unwrap(),
            b"version = 3\n"
        );
        let command = go_input_command(
            &id(700),
            1,
            &NamedFixture {
                execution_id: id(700),
                ..NamedFixture::default()
            },
        );
        let result = store
            .accept_named_command_authorized(&command, admission)
            .unwrap();
        assert!(matches!(result, Accept::Stored { .. }));
        drop(store);
        let mut reopened = WorkerStore::open(dir.path()).unwrap();
        reopened.ensure_bound_reader_floor().unwrap();
        assert_eq!(reopened.restore_generation().unwrap(), Some(generation));
        let result = reopened
            .accept_named_command_authorized(&command, NamedGoAdmissionAuthorized::for_test())
            .unwrap();
        assert_eq!(result, Accept::Duplicate);
    }

    #[test]
    fn local_named_go_opt_in_defers_for_active_ambiguous_and_live_ownership_without_writes() {
        // Активное владение: переход откладывается, обычная команда продолжает работать.
        let (dir, mut store, generation) = floor_two_store();
        let active = Ownership {
            execution_id: id(710),
            generation: 1,
            conversation_id: id(711),
            phase: OwnershipPhase::Spawning as i32,
            ..Default::default()
        };
        store.ownership_mut().unwrap().append(active).unwrap();
        let hub_before = std::fs::read(dir.path().join("hub.toml")).unwrap();
        let witness_before = std::fs::read(dir.path().join(".bound-reader-floor.toml")).unwrap();
        let before = cursors(&store);
        let activation = store
            .activate_named_go_local_opt_in(NamedGoLocalOptInAuthorized::for_test())
            .unwrap();
        assert_eq!(
            activation.outcome,
            NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::ActiveOwnership)
        );
        assert!(activation.admission().is_none());
        assert_eq!(cursors(&store), before);
        assert_eq!(
            std::fs::read(dir.path().join("hub.toml")).unwrap(),
            hub_before
        );
        assert_eq!(
            std::fs::read(dir.path().join(".bound-reader-floor.toml")).unwrap(),
            witness_before
        );
        assert_eq!(store.restore_generation().unwrap(), Some(generation));
        let legacy = legacy_command(&id(712), 1, &id(713));
        assert!(matches!(
            store.accept_command(&legacy).unwrap(),
            Accept::Stored { .. }
        ));

        // Неизвестная фаза владения неоднозначна: тоже только отсрочка.
        let (dir, mut store, _) = floor_two_store();
        store
            .ownership_mut()
            .unwrap()
            .append(Ownership {
                execution_id: id(714),
                generation: 1,
                conversation_id: id(715),
                phase: 99,
                ..Default::default()
            })
            .unwrap();
        let hub_before = std::fs::read(dir.path().join("hub.toml")).unwrap();
        let activation = store
            .activate_named_go_local_opt_in(NamedGoLocalOptInAuthorized::for_test())
            .unwrap();
        assert_eq!(
            activation.outcome,
            NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::AmbiguousOwnership)
        );
        assert_eq!(
            std::fs::read(dir.path().join("hub.toml")).unwrap(),
            hub_before
        );

        // Освобождённая запись с живым процессом — тоже активная работа.
        let (dir, mut store, _) = floor_two_store();
        let pid = std::process::id();
        let ticks = crate::containment::start_ticks(pid).unwrap();
        store
            .ownership_mut()
            .unwrap()
            .append(Ownership {
                execution_id: id(716),
                generation: 1,
                conversation_id: id(717),
                phase: OwnershipPhase::Released as i32,
                supervisor_pid: pid,
                supervisor_start_ticks: ticks,
                ..Default::default()
            })
            .unwrap();
        let hub_before = std::fs::read(dir.path().join("hub.toml")).unwrap();
        let activation = store
            .activate_named_go_local_opt_in(NamedGoLocalOptInAuthorized::for_test())
            .unwrap();
        assert_eq!(
            activation.outcome,
            NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::ActiveOwnership)
        );
        assert_eq!(
            std::fs::read(dir.path().join("hub.toml")).unwrap(),
            hub_before
        );
    }

    #[test]
    fn local_named_go_opt_in_defers_for_rollback_marker_and_unfinished_journal() {
        let (dir, mut store, _) = floor_two_store();
        let intent = dir.path().join(".bound-reader-rollback.toml");
        std::fs::write(&intent, b"version = 1\n").unwrap();
        let hub_before = std::fs::read(dir.path().join("hub.toml")).unwrap();
        let witness_before = std::fs::read(dir.path().join(".bound-reader-floor.toml")).unwrap();
        let activation = store
            .activate_named_go_local_opt_in(NamedGoLocalOptInAuthorized::for_test())
            .unwrap();
        assert_eq!(
            activation.outcome,
            NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::RollbackIntent)
        );
        assert_eq!(
            std::fs::read(dir.path().join("hub.toml")).unwrap(),
            hub_before
        );
        assert_eq!(
            std::fs::read(dir.path().join(".bound-reader-floor.toml")).unwrap(),
            witness_before
        );
        assert!(intent.exists());
        let legacy = legacy_command(&id(720), 1, &id(721));
        assert!(matches!(
            store.accept_command(&legacy).unwrap(),
            Accept::Stored { .. }
        ));

        let (dir, store, generation) = floor_two_store();
        drop(store);
        append_torn_cj_tail(dir.path());
        let mut store = WorkerStore::open(dir.path()).unwrap();
        assert!(store.cj_pending_truncation().unwrap().is_some());
        let hub_before = std::fs::read(dir.path().join("hub.toml")).unwrap();
        let activation = store
            .activate_named_go_local_opt_in(NamedGoLocalOptInAuthorized::for_test())
            .unwrap();
        assert_eq!(
            activation.outcome,
            NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::UnfinishedJournal)
        );
        assert_eq!(
            std::fs::read(dir.path().join("hub.toml")).unwrap(),
            hub_before
        );
        assert_eq!(store.restore_generation().unwrap(), Some(generation));
    }

    fn sj_journal_for(dir: &TempDir, execution: &str) -> (Journal, std::path::PathBuf) {
        let exec_dir = dir.path().join("executions").join(execution);
        std::fs::create_dir_all(&exec_dir).unwrap();
        let journal = Journal::create(
            &exec_dir.join("sj"),
            JournalId(Uuid::now_v7()),
            JournalOptions::default(),
        )
        .unwrap();
        (journal, exec_dir)
    }

    fn append_sj_body(journal: &mut Journal, body: record_body::Body) -> u64 {
        journal
            .append(&RecordBody { body: Some(body) }.encode_to_vec())
            .unwrap()
    }

    fn activation_outcome(store: &mut WorkerStore) -> NamedGoLocalOptInOutcome {
        store
            .activate_named_go_local_opt_in(NamedGoLocalOptInAuthorized::for_test())
            .unwrap()
            .outcome
    }

    #[test]
    fn local_named_go_opt_in_allows_absent_and_fully_drained_history() {
        let (dir, mut store, generation) = floor_two_store();
        // Законное отсутствие CLI и уже завершённый процесс с нулевыми полями.
        store
            .ownership_mut()
            .unwrap()
            .append(Ownership {
                execution_id: id(740),
                generation: 1,
                conversation_id: id(741),
                phase: OwnershipPhase::Released as i32,
                released_reason: "user_stop".into(),
                ..Default::default()
            })
            .unwrap();
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        let ticks = crate::containment::start_ticks(pid).unwrap();
        let _ = child.kill();
        let _ = child.wait();
        store
            .ownership_mut()
            .unwrap()
            .append(Ownership {
                execution_id: id(742),
                generation: 1,
                conversation_id: id(743),
                phase: OwnershipPhase::Released as i32,
                released_reason: "user_stop".into(),
                supervisor_pid: pid,
                supervisor_start_ticks: ticks,
                ..Default::default()
            })
            .unwrap();
        // Полностью подтверждённый исторический журнал SJ не мешает переходу.
        let (mut journal, exec_dir) = sj_journal_for(&dir, &id(744));
        let seq = append_sj_body(
            &mut journal,
            record_body::Body::PhaseChanged(Default::default()),
        );
        journal.ack(seq).unwrap();
        drop(journal);
        let lock = exec_dir.join("sj").join("lock");
        std::fs::remove_file(&lock).unwrap();
        assert_eq!(
            activation_outcome(&mut store),
            NamedGoLocalOptInOutcome::Activated
        );
        assert_eq!(store.restore_generation().unwrap(), Some(generation));
        assert!(
            !lock.exists(),
            "the probe created a lock file in a drained historical journal"
        );
    }

    #[test]
    fn local_named_go_opt_in_defers_for_locked_old_supervisor_and_unfinished_work() {
        let (dir, mut store, _) = floor_two_store();
        let (mut journal, _exec_dir) = sj_journal_for(&dir, &id(750));
        let seq = append_sj_body(
            &mut journal,
            record_body::Body::PhaseChanged(Default::default()),
        );
        let hub_before = std::fs::read(dir.path().join("hub.toml")).unwrap();
        let witness_before = std::fs::read(dir.path().join(".bound-reader-floor.toml")).unwrap();
        assert_eq!(
            activation_outcome(&mut store),
            NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::ActiveOwnership)
        );
        assert_eq!(
            std::fs::read(dir.path().join("hub.toml")).unwrap(),
            hub_before
        );
        assert_eq!(
            std::fs::read(dir.path().join(".bound-reader-floor.toml")).unwrap(),
            witness_before
        );
        drop(journal);

        // Разблокированный, но не подтверждённый журнал — незавершённая работа.
        assert_eq!(
            activation_outcome(&mut store),
            NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::UnfinishedJournal)
        );
        let (mut journal, _) = (
            Journal::open(
                &dir.path().join("executions").join(id(750)).join("sj"),
                JournalOptions::default(),
            )
            .unwrap()
            .0,
            (),
        );
        journal.ack(seq).unwrap();
        // Открытый запрос и начатая передача удерживают переход даже при полном ACK.
        let opened = append_sj_body(
            &mut journal,
            record_body::Body::RequestOpened(RequestOpened {
                request_id: "request-1".into(),
                ..Default::default()
            }),
        );
        journal.ack(opened).unwrap();
        drop(journal);
        assert_eq!(
            activation_outcome(&mut store),
            NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::UnfinishedJournal)
        );
        let (mut journal, _) = (
            Journal::open(
                &dir.path().join("executions").join(id(750)).join("sj"),
                JournalOptions::default(),
            )
            .unwrap()
            .0,
            (),
        );
        let closed = append_sj_body(
            &mut journal,
            record_body::Body::RequestClosed(RequestClosed {
                request_id: "request-1".into(),
                reason: String::new(),
            }),
        );
        journal.ack(closed).unwrap();
        let started = append_sj_body(
            &mut journal,
            record_body::Body::TransmissionStarted(InputTransmissionStarted {
                command_id: id(751),
                dispatch_attempt: 1,
                machine_time_ms: 1,
            }),
        );
        journal.ack(started).unwrap();
        drop(journal);
        assert_eq!(
            activation_outcome(&mut store),
            NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::UnfinishedJournal)
        );
        let (mut journal, _) = (
            Journal::open(
                &dir.path().join("executions").join(id(750)).join("sj"),
                JournalOptions::default(),
            )
            .unwrap()
            .0,
            (),
        );
        let accepted = append_sj_body(
            &mut journal,
            record_body::Body::InputAccepted(InputAccepted {
                command_id: id(751),
                dispatch_attempt: 1,
                machine_time_ms: 2,
                fork_cut: None,
            }),
        );
        journal.ack(accepted).unwrap();
        drop(journal);
        assert_eq!(
            activation_outcome(&mut store),
            NamedGoLocalOptInOutcome::Activated
        );
    }

    #[test]
    fn local_named_go_opt_in_defers_for_pending_command_and_live_child_without_stopping_it() {
        let (_dir, mut store, _) = floor_two_store();
        let command_id = id(760);
        let command = legacy_command(&command_id, 1, &id(761));
        assert!(matches!(
            store.accept_command(&command).unwrap(),
            Accept::Stored { .. }
        ));
        assert_eq!(
            activation_outcome(&mut store),
            NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::UnfinishedJournal)
        );
        store.mark_terminal(&command_id, 1).unwrap();
        assert_eq!(
            activation_outcome(&mut store),
            NamedGoLocalOptInOutcome::Activated
        );

        let (_dir, mut store, _) = floor_two_store();
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "read x"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let ticks = crate::containment::start_ticks(pid).unwrap();
        store
            .ownership_mut()
            .unwrap()
            .append(Ownership {
                execution_id: id(762),
                generation: 1,
                conversation_id: id(763),
                phase: OwnershipPhase::Released as i32,
                released_reason: "user_stop".into(),
                supervisor_pid: pid,
                supervisor_start_ticks: ticks,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            activation_outcome(&mut store),
            NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::ActiveOwnership)
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "the activation probe stopped a live process"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn local_named_go_opt_in_fails_closed_on_ambiguous_identity_and_malformed_links() {
        // Повреждённые или неоднозначные личности процесса.
        for (pid, ticks) in [
            (0, 1),
            (u32::MAX, 1),
            (std::process::id(), 0),
            (std::process::id(), u64::MAX),
        ] {
            let (_dir, mut store, _) = floor_two_store();
            store
                .ownership_mut()
                .unwrap()
                .append(Ownership {
                    execution_id: id(770),
                    generation: 1,
                    conversation_id: id(771),
                    phase: OwnershipPhase::Released as i32,
                    supervisor_pid: pid,
                    supervisor_start_ticks: ticks,
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(
                activation_outcome(&mut store),
                NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::AmbiguousOwnership),
                "identity {pid}/{ticks} was not ambiguous"
            );
        }

        // Ссылка на месте замка не должна открываться на запись.
        let (dir, mut store, _) = floor_two_store();
        let (mut journal, exec_dir) = sj_journal_for(&dir, &id(772));
        let seq = append_sj_body(
            &mut journal,
            record_body::Body::PhaseChanged(Default::default()),
        );
        journal.ack(seq).unwrap();
        drop(journal);
        let lock = exec_dir.join("sj").join("lock");
        std::fs::remove_file(&lock).unwrap();
        let outside = dir.path().join("outside-lock");
        std::fs::write(&outside, b"KEEP").unwrap();
        std::os::unix::fs::symlink(&outside, &lock).unwrap();
        assert_eq!(
            activation_outcome(&mut store),
            NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::AmbiguousOwnership)
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"KEEP");

        // Ссылки в каталоге исполнений и на месте журнала не создают файлов по цели.
        let (dir, mut store, _) = floor_two_store();
        let executions = dir.path().join("executions");
        std::fs::create_dir_all(&executions).unwrap();
        let target = dir.path().join("outside-exec");
        let (mut journal, _) = sj_journal_for(&dir, &id(773));
        let seq = append_sj_body(
            &mut journal,
            record_body::Body::PhaseChanged(Default::default()),
        );
        journal.ack(seq).unwrap();
        drop(journal);
        let real_sj = dir.path().join("executions").join(id(773)).join("sj");
        std::fs::remove_file(real_sj.join("lock")).unwrap();
        std::fs::rename(dir.path().join("executions").join(id(773)), &target).unwrap();
        std::os::unix::fs::symlink(&target, executions.join(id(774))).unwrap();
        assert_eq!(
            activation_outcome(&mut store),
            NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::AmbiguousOwnership)
        );
        assert!(
            !target.join("sj").join("lock").exists(),
            "probe created a lock through an execution symlink"
        );

        // Неизвестный или повреждённый журнал не считается пустым.
        let (dir, mut store, _) = floor_two_store();
        let broken = dir.path().join("executions").join(id(775)).join("sj");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("header"), b"bad").unwrap();
        std::fs::write(broken.join("ack"), b"bad").unwrap();
        assert_eq!(
            activation_outcome(&mut store),
            NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::AmbiguousOwnership)
        );
        assert!(!broken.join("lock").exists());
        assert!(
            std::fs::read_to_string(dir.path().join("hub.toml"))
                .unwrap()
                .contains("version = 2")
        );
    }

    #[test]
    fn process_identity_classifier_rejects_malformed_and_unknown_readings() {
        fn proc_text(state: &str, ticks: &str) -> String {
            let fields: Vec<String> = (0..20)
                .map(|index| match index {
                    0 => state.to_owned(),
                    19 => ticks.to_owned(),
                    _ => "1".to_owned(),
                })
                .collect();
            format!("123 (synthetic) {}\n", fields.join(" "))
        }
        use super::super::{
            ProcessIdentityState, classify_process_identity, process_identity_state,
        };
        assert_eq!(process_identity_state(0, 0), ProcessIdentityState::Dead);
        assert_eq!(
            process_identity_state(0, 1),
            ProcessIdentityState::Ambiguous
        );
        assert_eq!(
            process_identity_state(u32::MAX, 1),
            ProcessIdentityState::Ambiguous
        );
        assert_eq!(
            process_identity_state(123, 0),
            ProcessIdentityState::Ambiguous
        );
        let expected = 123u64;
        assert_eq!(
            classify_process_identity(expected, Ok(proc_text("S", "123"))),
            ProcessIdentityState::Alive
        );
        assert_eq!(
            classify_process_identity(expected, Ok(proc_text("Z", "123"))),
            ProcessIdentityState::Dead
        );
        assert_eq!(
            classify_process_identity(expected, Ok(proc_text("S", "124"))),
            ProcessIdentityState::Dead
        );
        for bad in ["0", "18446744073709551616", "  ", "x"] {
            assert_eq!(
                classify_process_identity(expected, Ok(proc_text("S", bad))),
                ProcessIdentityState::Ambiguous,
                "bad ticks {bad:?}"
            );
        }
        assert_eq!(
            classify_process_identity(
                expected,
                Ok(proc_text("S", &(i64::MAX as u64 + 1).to_string()))
            ),
            ProcessIdentityState::Ambiguous
        );
        assert_eq!(
            classify_process_identity(expected, Ok("no delimiter".into())),
            ProcessIdentityState::Ambiguous
        );
        assert_eq!(
            classify_process_identity(
                expected,
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            ),
            ProcessIdentityState::Dead
        );
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::Other,
        ] {
            assert_eq!(
                classify_process_identity(expected, Err(std::io::Error::from(kind))),
                ProcessIdentityState::Ambiguous,
                "read error {kind:?}"
            );
        }
    }

    #[test]
    fn local_named_go_opt_in_interruption_and_retry_preserves_generation() {
        // Обрыв перед записью свидетельства: основной барьер уже durable, UUID сохранён.
        let (dir, mut store, generation) = floor_two_store();
        store.fail_floor_witness = true;
        assert!(
            store
                .activate_named_go_local_opt_in(NamedGoLocalOptInAuthorized::for_test())
                .is_err()
        );
        let hub_v3 = format!("restore_generation = {{ version = 3, uuid = \"{generation}\" }}\n");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("hub.toml")).unwrap(),
            hub_v3
        );
        assert_eq!(
            std::fs::read(dir.path().join(".bound-reader-floor.toml")).unwrap(),
            b"version = 2\n"
        );
        drop(store);
        let mut reopened = WorkerStore::open(dir.path()).unwrap();
        assert_eq!(reopened.restore_generation().unwrap(), Some(generation));
        assert_eq!(
            activation_outcome(&mut reopened),
            NamedGoLocalOptInOutcome::Activated
        );
        assert_eq!(
            std::fs::read(dir.path().join(".bound-reader-floor.toml")).unwrap(),
            b"version = 3\n"
        );

        // Обрыв после rename свидетельства: каталог ещё не подтверждён sync, повтор дочищает.
        let (dir, mut store, generation) = floor_two_store();
        store.fail_floor_witness_after_rename = true;
        assert!(
            store
                .activate_named_go_local_opt_in(NamedGoLocalOptInAuthorized::for_test())
                .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("hub.toml")).unwrap(),
            format!("restore_generation = {{ version = 3, uuid = \"{generation}\" }}\n")
        );
        assert_eq!(
            std::fs::read(dir.path().join(".bound-reader-floor.toml")).unwrap(),
            b"version = 3\n"
        );
        drop(store);
        let mut reopened = WorkerStore::open(dir.path()).unwrap();
        reopened.fail_floor_confirm_sync = true;
        assert!(
            reopened
                .activate_named_go_local_opt_in(NamedGoLocalOptInAuthorized::for_test())
                .is_err()
        );
        assert_eq!(
            std::fs::read(dir.path().join(".bound-reader-floor.toml")).unwrap(),
            b"version = 3\n"
        );
        drop(reopened);
        let mut confirmed = WorkerStore::open(dir.path()).unwrap();
        assert_eq!(
            activation_outcome(&mut confirmed),
            NamedGoLocalOptInOutcome::Activated
        );
        assert_eq!(confirmed.restore_generation().unwrap(), Some(generation));
    }

    #[test]
    fn release_gate_authorizes_local_opt_in_only_when_go_execution_enabled() {
        assert!(
            NamedGoLocalOptInAuthorized::from_release_gate(
                canterlot_proto::release::ReleaseGates::RELEASE
            )
            .is_some()
        );
        assert!(
            NamedGoLocalOptInAuthorized::from_release_gate(
                canterlot_proto::release::ReleaseGates::tests_with_go_off()
            )
            .is_none()
        );
        assert!(
            NamedGoLocalOptInAuthorized::from_release_gate(
                canterlot_proto::release::ReleaseGates::tests_with_project_skills_catalog()
            )
            .is_none()
        );
        assert!(
            NamedGoLocalOptInAuthorized::from_release_gate(
                canterlot_proto::release::ReleaseGates::tests_with_go_execution()
            )
            .is_some()
        );
    }

    #[test]
    fn post_store_named_rejection_repairs_mixed_cj_and_keeps_immutable_receipt() {
        for crash_point in [None, Some(AppendPoint::Receipt), Some(AppendPoint::Cj)] {
            let (dir, mut store, _) = floor_three_store();
            let command_id = id(730);
            let execution = id(731);
            let fixture = NamedFixture {
                execution_id: execution.clone(),
                text: "stored named before rejection".into(),
                ..NamedFixture::default()
            };
            let command = go_input_command(&command_id, 3, &fixture);
            let authorization = NamedGoAdmissionAuthorized::for_test();
            let result = store
                .accept_named_command_authorized(&command, authorization)
                .unwrap();
            assert!(matches!(result, Accept::Stored { .. }));
            let rejection = record_body::Body::CommandRejected(CommandRejected {
                command_id: command_id.clone(),
                dispatch_attempt: 3,
                reason: "capability_missing".into(),
            });
            if let Some(point) = crash_point {
                store.crash_after = Some(point);
                assert!(
                    catch_unwind(AssertUnwindSafe(|| store.append_cj_fact(rejection.clone())))
                        .is_err(),
                    "{point:?}: simulated crash did not interrupt"
                );
                drop(store);
            } else {
                store.append_cj_fact(rejection.clone()).unwrap();
                let before = store.cj.last_seq();
                store.append_cj_fact(rejection.clone()).unwrap();
                assert_eq!(
                    store.cj.last_seq(),
                    before,
                    "settled post-store rejection must be idempotent"
                );
                drop(store);
            }
            let mut reopened = WorkerStore::open(dir.path()).unwrap();
            reopened.ensure_bound_reader_floor().unwrap();
            let facts = reopened.cj_records_from(1, MAX_MESSAGE_BYTES).unwrap();
            assert_eq!(
                facts
                    .iter()
                    .filter(|record| {
                        matches!(
                            record.body.as_ref().and_then(|body| body.body.as_ref()),
                            Some(record_body::Body::CommandRejected(fact))
                                if fact.command_id == command_id && fact.dispatch_attempt == 3
                        )
                    })
                    .count(),
                1,
                "{crash_point:?}: rejected CJ fact duplicated or lost"
            );
            let state = reopened.command_state(&command_id).unwrap().unwrap();
            assert!(state.terminal && state.class == ReceiptClass::Stored);
            let before = cursors(&reopened);
            assert_eq!(
                reopened
                    .accept_named_command_authorized(
                        &command,
                        NamedGoAdmissionAuthorized::for_test(),
                    )
                    .unwrap(),
                Accept::Duplicate
            );
            let mut changed = paid_binding();
            changed.binding_revision = id(732);
            let changed_command = go_input_command(
                &command_id,
                3,
                &NamedFixture {
                    execution_id: execution.clone(),
                    binding: changed,
                    text: "changed after rejection".into(),
                    ..NamedFixture::default()
                },
            );
            assert_eq!(
                reopened
                    .accept_named_command_authorized(
                        &changed_command,
                        NamedGoAdmissionAuthorized::for_test(),
                    )
                    .unwrap(),
                Accept::Collision
            );
            assert_eq!(cursors(&reopened), before);
            drop(reopened);
            let reopened = WorkerStore::open(dir.path()).unwrap();
            let state_after = reopened.command_state(&command_id).unwrap().unwrap();
            assert_eq!(state_after, state);
        }
    }
}

mod native;
