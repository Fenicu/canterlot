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
