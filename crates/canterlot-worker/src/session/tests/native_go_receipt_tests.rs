use std::{collections::BTreeMap, fs, path::Path, time::Duration};

use canterlot_proto::{
    go_native_execution::valid_command,
    worker::v1::{
        Command, ContentBlock, ControlDown, DeliverInput, GoExecutionBinding, GoInput,
        GoNativeExecutionBinding, GoNativeInput, GoPricing, NamedGoCommandOutcomeKind, TextBlock,
        command, content_block, control_down, control_up, record_body::Body,
    },
};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use super::support::{Behavior, Observed, ProtocolHub};
use crate::{
    config::ExecutionConfig,
    exec::{ExecutionManager, NamedGoOutcome},
    session::{SessionState, Worker},
    session_store::StoreThread,
    store::{Accept, NamedGoAdmissionAuthorized, WorkerStore},
};

fn id(slot: u8) -> String {
    format!("00000000-0000-0000-0000-{slot:012x}")
}

fn ordinary_input() -> Command {
    Command {
        command_id: id(1),
        dispatch_attempt: 2,
        execution_id: id(2),
        execution_generation: 1,
        kind: Some(command::Kind::DeliverInput(DeliverInput {
            input_id: id(3),
            conversation_id: id(4),
            content: vec![ContentBlock {
                block: Some(content_block::Block::Text(TextBlock {
                    text: "Synthetic receipt test".into(),
                })),
            }],
            ..Default::default()
        })),
    }
}

fn managed_input() -> Command {
    let mut command = ordinary_input();
    let Some(command::Kind::DeliverInput(input)) = command.kind.take() else {
        unreachable!();
    };
    command.kind = Some(command::Kind::GoInput(GoInput {
        binding: Some(GoExecutionBinding {
            account: "demo-managed".into(),
            profile_id: id(5),
            binding_revision: id(6),
            harness: "opencode".into(),
            model: "opencode-go/deepseek-v4.1-flash".into(),
            pricing: GoPricing::Paid as i32,
        }),
        input: Some(input),
    }));
    command
}

fn native_input(attempt: u32) -> Command {
    let mut command = ordinary_input();
    let Some(command::Kind::DeliverInput(input)) = command.kind.take() else {
        unreachable!();
    };
    command.dispatch_attempt = attempt;
    command.kind = Some(command::Kind::GoNativeInput(GoNativeInput {
        binding: Some(GoNativeExecutionBinding {
            profile_name: "demo-native".into(),
            harness: "opencode".into(),
            native_profile_id: id(7),
            native_revision: id(8),
            usage_source: "demo-reader".into(),
            source_profile_id: id(9),
            source_binding_revision: id(10),
            account_revision: 1,
            pair_generation: 2,
            approval_request_id: id(11),
            restore_generation: id(12),
            target_machine_id: id(13),
            model: "opencode-go/deepseek-v4.1-flash".into(),
            pricing: GoPricing::Paid as i32,
        }),
        input: Some(input),
    }));
    assert!(valid_command(&command));
    command
}

fn seed_managed(data: &Path, generation: Uuid) -> (WorkerStore, Command) {
    fs::write(
        data.join("hub.toml"),
        format!("restore_generation = {{ version = 3, uuid = \"{generation}\" }}\n"),
    )
    .unwrap();
    fs::write(data.join(".bound-reader-floor.toml"), b"version = 3\n").unwrap();
    let mut store = WorkerStore::open(data).unwrap();
    store.ensure_bound_reader_floor().unwrap();
    let command = managed_input();
    let result = store
        .accept_named_command_authorized(&command, NamedGoAdmissionAuthorized::for_test())
        .unwrap();
    assert!(matches!(result, Accept::Stored { .. }));
    assert_eq!(
        store
            .inbox_command(&command.command_id, command.dispatch_attempt)
            .unwrap(),
        Some(command.clone())
    );
    (store, command)
}

fn journal_bytes(data: &Path, journal: &str) -> BTreeMap<std::ffi::OsString, Vec<u8>> {
    fs::read_dir(data.join(journal))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (entry.file_name(), fs::read(entry.path()).unwrap())
        })
        .collect()
}

fn managed_receipt_survives_native_higher_attempt(negotiated: bool) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("store");
    drop(WorkerStore::open(&data).unwrap());
    let (mut store, managed) = seed_managed(&data, Uuid::parse_str(&id(12)).unwrap());
    let command_id = &managed.command_id;
    let before_state = store.command_state(command_id).unwrap().unwrap();
    assert!(!before_state.terminal && !before_state.transmitted);
    let journals = ["cj", "inbox", "receipts"];
    let before = journals.map(|journal| journal_bytes(&data, journal));

    let result = store
        .accept_native_command(&native_input(managed.dispatch_attempt + 1), negotiated)
        .unwrap();
    let after_state = store.command_state(command_id).unwrap();
    let after = journals.map(|journal| journal_bytes(&data, journal));
    // Старый путь должен по-прежнему видеть доказательство именованной квитанции.
    let mut legacy = ordinary_input();
    legacy.dispatch_attempt = managed.dispatch_attempt + 2;
    drop(store);
    let reopened = WorkerStore::open(&data);
    let reopen_error = reopened.as_ref().err().map(ToString::to_string);
    let unchanged = before
        .iter()
        .zip(&after)
        .map(|(a, b)| a == b)
        .collect::<Vec<_>>();
    assert_eq!(
        (
            matches!(result, Accept::Collision),
            after_state.as_ref(),
            unchanged.as_slice(),
            reopen_error.as_deref()
        ),
        (true, Some(&before_state), &[true, true, true][..], None),
        "native result {result:?}; journal equality in CJ/inbox/receipts order"
    );
    let mut reopened = reopened.unwrap();
    reopened.ensure_bound_reader_floor().unwrap();
    assert_eq!(
        reopened
            .accept_named_command_authorized(&managed, NamedGoAdmissionAuthorized::for_test())
            .unwrap(),
        Accept::Duplicate
    );
    assert_eq!(reopened.accept_command(&legacy).unwrap(), Accept::Collision);
    assert_eq!(
        reopened
            .inbox_command(command_id, managed.dispatch_attempt)
            .unwrap(),
        Some(managed)
    );
}

#[test]
fn default_off_native_higher_attempt_preserves_managed_receipt() {
    managed_receipt_survives_native_higher_attempt(false);
}

#[test]
fn negotiated_native_higher_attempt_preserves_managed_receipt() {
    managed_receipt_survives_native_higher_attempt(true);
}

#[test]
fn stale_and_forgotten_native_frames_leave_receipts_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("store");
    drop(WorkerStore::open(&data).unwrap());
    let (mut store, managed) = seed_managed(&data, Uuid::parse_str(&id(12)).unwrap());
    let journals = ["cj", "inbox", "receipts"];
    let before = journals.map(|name| journal_bytes(&data, name));
    let stale = store
        .accept_native_command(&native_input(managed.dispatch_attempt - 1), false)
        .unwrap();
    assert!(matches!(stale, Accept::Stale | Accept::Collision));
    assert!(before == journals.map(|name| journal_bytes(&data, name)));

    store
        .mark_terminal(&managed.command_id, managed.dispatch_attempt)
        .unwrap();
    assert_eq!(
        store
            .forget_receipts(&[managed.execution_id], &id(14))
            .unwrap(),
        1
    );
    assert!(store.command_state(&managed.command_id).unwrap().is_none());
    let before = journals.map(|name| journal_bytes(&data, name));
    drop(store);
    let mut reopened = WorkerStore::open(&data).unwrap();
    assert_eq!(
        reopened
            .accept_native_command(&native_input(managed.dispatch_attempt + 1), true)
            .unwrap(),
        Accept::Collision
    );
    assert!(
        reopened
            .command_state(&managed.command_id)
            .unwrap()
            .is_none()
    );
    assert!(before == journals.map(|name| journal_bytes(&data, name)));
}

#[test]
fn fresh_native_ids_get_only_a_negative_fact_in_both_gate_states() {
    for (negotiated, reason) in [(false, "capability_missing"), (true, "unsupported_command")] {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("store");
        let mut store = WorkerStore::open(&data).unwrap();
        let command = native_input(1);
        let inbox = journal_bytes(&data, "inbox");
        let result = store.accept_native_command(&command, negotiated).unwrap();
        assert_eq!(result, Accept::Rejected { cj_seq: 1, reason });
        let facts = store.cj_records_from(1, usize::MAX).unwrap();
        assert_eq!(facts.len(), 1);
        assert!(matches!(
            facts[0].body.as_ref().and_then(|b| b.body.as_ref()),
            Some(Body::CommandRejected(fact)) if fact.command_id == command.command_id
                && fact.dispatch_attempt == 1 && fact.reason == reason
        ));
        assert!(inbox == journal_bytes(&data, "inbox"));
        drop(store);
        let reopened = WorkerStore::open(&data).unwrap();
        assert!(
            reopened
                .inbox_command(&command.command_id, 1)
                .unwrap()
                .is_none()
        );
        assert!(
            reopened
                .ownership()
                .get(Uuid::parse_str(&command.execution_id).unwrap())
                .is_none()
        );
    }
}

#[tokio::test]
async fn same_attempt_native_input_cannot_terminalize_pending_ordinary_input_through_manager() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("store");
    let mut store = WorkerStore::open(&data).unwrap();
    let ordinary = ordinary_input();
    assert!(matches!(
        store.accept_command(&ordinary).unwrap(),
        Accept::Stored { .. }
    ));
    let before = store.command_state(&ordinary.command_id).unwrap().unwrap();
    assert!(!before.terminal && !before.transmitted);
    let journals = ["cj", "inbox", "receipts"];
    let bytes = journals.map(|name| journal_bytes(&data, name));
    let native = native_input(ordinary.dispatch_attempt);
    let result = store.accept_native_command(&native, false).unwrap();
    let thread = StoreThread::new(store);
    let (relay, mut events) = mpsc::channel(1);
    let manager = ExecutionManager::new_with_runtime_dir(
        ExecutionConfig::default(),
        thread.client(),
        relay,
        Some(root.path().join("runtime")),
    );
    let outcome = manager.handle_with_outcome(native, result).await.unwrap();
    manager.shutdown().await;
    thread.close().await.unwrap();

    let reopened = WorkerStore::open(&data).unwrap();
    let state = reopened.command_state(&ordinary.command_id).unwrap();
    let pending = reopened
        .inbox_command(&ordinary.command_id, ordinary.dispatch_attempt)
        .unwrap();
    let unchanged = journals.map(|name| journal_bytes(&data, name)) == bytes;
    assert!(events.try_recv().is_err());
    assert!(
        reopened
            .ownership()
            .get(Uuid::parse_str(&ordinary.execution_id).unwrap())
            .is_none()
    );
    assert_eq!(
        (state, pending == Some(ordinary), unchanged),
        (Some(before), true, true),
        "native duplicate routed by manager or wrote on behalf of the prior input; outcome {outcome:?}"
    );
    assert!(matches!(
        outcome,
        NamedGoOutcome::NotNamed | NamedGoOutcome::Collision
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn forgotten_managed_collision_does_not_emit_managed_outcome_for_native_frame() {
    let (mut hub, initial) = ProtocolHub::start(Behavior {
        capabilities: vec!["exec_v1".into(), "go_execution_v1".into()],
        ..Default::default()
    })
    .await;
    let data = hub.config.data_dir.clone();
    drop(initial);
    let (mut store, mut managed) = seed_managed(&data, hub.config.restore_generation);
    store
        .mark_terminal(&managed.command_id, managed.dispatch_attempt)
        .unwrap();
    assert_eq!(
        store
            .forget_receipts(std::slice::from_ref(&managed.execution_id), &id(14))
            .unwrap(),
        1
    );
    let native = native_input(managed.dispatch_attempt + 1);
    let mut fresh = native_input(1);
    fresh.command_id = id(15);
    managed.dispatch_attempt = native.dispatch_attempt + 1;
    let mut worker = Worker::new(hub.config.clone(), store);
    // У тестового хаба нет локального профиля. Воспроизводим допуск уже
    // подтверждённого хранилища, чтобы согласовать прежний именованный канал.
    worker.named_go_authorization = Some(NamedGoAdmissionAuthorized::for_test());
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    tokio::time::timeout(Duration::from_secs(10), async {
        while *state.borrow_and_update() != SessionState::Live {
            state.changed().await.unwrap();
        }
    })
    .await
    .expect("worker live");

    let hello = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Observed::Hello(hello, _) = hub.event().await
                && hello.stream_kind == canterlot_proto::worker::v1::StreamKind::Control as i32
            {
                break hello;
            }
        }
    })
    .await
    .expect("control hello");
    for capability in ["exec_v1", "go_execution_v1"] {
        assert!(
            hello
                .optional_capabilities
                .iter()
                .any(|cap| cap == capability)
        );
    }

    for command in [native, fresh.clone(), managed.clone()] {
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(command)),
        })
        .await;
    }
    // Последующий именованный конфликт проходит через ту же очередь исходов.
    // Он доказывает обработку предыдущей команды даже при отсутствии её ответа.
    let mut outcomes = Vec::new();
    let mut managed_marker = false;
    let mut stored = false;
    let mut rejected = false;
    let observed = tokio::time::timeout(Duration::from_secs(10), async {
        while !managed_marker || !rejected {
            let Observed::Control(message) = hub.event().await else {
                continue;
            };
            match message.msg {
                Some(control_up::Msg::NamedGoCommandOutcome(outcome)) => {
                    managed_marker |= outcome.command_id == managed.command_id
                        && outcome.dispatch_attempt == managed.dispatch_attempt
                        && outcome.kind == NamedGoCommandOutcomeKind::Collision as i32;
                    outcomes.push((outcome.command_id, outcome.dispatch_attempt, outcome.kind));
                }
                Some(control_up::Msg::CjRecords(batch)) => {
                    for record in batch.records {
                        match record.body.and_then(|b| b.body) {
                            Some(Body::CommandRejected(fact))
                                if fact.command_id == fresh.command_id =>
                            {
                                rejected |= fact.dispatch_attempt == fresh.dispatch_attempt
                                    && fact.reason == "capability_missing";
                            }
                            Some(Body::CommandStored(fact))
                                if fact.command_id == fresh.command_id =>
                            {
                                stored = true;
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    })
    .await;
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(10), join)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    assert!(
        observed.is_ok(),
        "fresh native refusal={rejected}, managed control collision={managed_marker}, outcomes={outcomes:?}"
    );
    let reopened = WorkerStore::open(&data).unwrap();
    assert!(!stored && rejected);
    assert!(
        reopened
            .command_state(&managed.command_id)
            .unwrap()
            .is_none()
    );
    assert!(
        reopened
            .inbox_command(&fresh.command_id, fresh.dispatch_attempt)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        outcomes,
        [(
            managed.command_id,
            managed.dispatch_attempt,
            NamedGoCommandOutcomeKind::Collision as i32
        )],
        "native frame leaked a managed outcome"
    );
}
