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
        .activate_native_go_local_opt_in(NativeGoLocalOptInAuthorized::for_test())
        .unwrap();
}

fn admit(store: &mut WorkerStore, cmd: &Command) -> Result<Accept, StoreError> {
    let authorization = store
        .activate_native_go_local_opt_in(NativeGoLocalOptInAuthorized::for_test())?
        .admission()
        .expect("fixture has a confirmed native floor");
    store.accept_native_command_authorized(cmd, authorization, true)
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
        run_prior_reader(dir.path(), true);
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
            .forget_receipts(std::slice::from_ref(&cmd.execution_id), &id(12))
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
    assert_eq!(
        admit(&mut store, &cmd).unwrap(),
        Accept::NativeRetryBlocked {
            reason: "already_terminal"
        }
    );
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

fn run_prior_reader(data: &Path, blocked: bool) {
    if let Some(reader) = std::env::var_os("CANTERLOT_G2_312_OLD_READER") {
        let output = std::process::Command::new(reader)
            .args([
                "--exact",
                "g2_312_old_reader::open_synthetic_fixture",
                "--nocapture",
            ])
            .env("CANTERLOT_G2_312_FIXTURE", data)
            .env(
                "CANTERLOT_G2_312_EXPECT_BLOCKED",
                if blocked { "1" } else { "0" },
            )
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let expected = if blocked {
            "pinned V3 reader refused V4 primary before reconcile"
        } else {
            "pinned V3 reader opened V3 fixture"
        };
        assert!(
            output.status.success() && stdout.contains(expected),
            "old reader fixture blocked={blocked}: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        println!("{expected}");
    }
}

#[test]
fn t11_v4_primary_alone_fences_prior_reader_before_any_native_write() {
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    store
        .set_restore_generation(Uuid::parse_str(&id(8)).unwrap())
        .unwrap();
    store
        .activate_named_go_local_opt_in(NamedGoLocalOptInAuthorized::for_test())
        .unwrap();
    drop(store);
    run_prior_reader(dir.path(), false);

    let mut store = WorkerStore::open(dir.path()).unwrap();
    store.fail_floor_witness = true;
    assert!(matches!(
        store.activate_native_go_local_opt_in(NativeGoLocalOptInAuthorized::for_test()),
        Err(StoreError::ReaderFloor("injected witness write failure")),
    ));
    assert_eq!(store.inbox.last_seq(), 0);
    assert_eq!(store.cj.last_seq(), 0);
    assert_eq!(store.receipts.last_seq(), 0);
    drop(store);
    assert_eq!(
        fs::read(dir.path().join(READER_FLOOR_WITNESS)).unwrap(),
        b"version = 3\n"
    );
    run_prior_reader(dir.path(), true);

    let mut store = WorkerStore::open(dir.path()).unwrap();
    let generation = Uuid::parse_str(&id(8)).unwrap();
    store.set_restore_generation(generation).unwrap();
    store.ensure_bound_reader_floor().unwrap();
    assert!(
        store
            .activate_named_go_local_opt_in(NamedGoLocalOptInAuthorized::for_test())
            .unwrap()
            .admission()
            .is_some()
    );
    assert_eq!(
        fs::read(dir.path().join(READER_FLOOR_WITNESS)).unwrap(),
        b"version = 3\n"
    );

    let mut owner = canterlot_proto::worker::ipc::Ownership {
        execution_id: id(2),
        conversation_id: id(10),
        generation: 1,
        phase: OwnershipPhase::Attached as i32,
        ..Default::default()
    };
    store
        .ownership_mut()
        .unwrap()
        .append(owner.clone())
        .unwrap();
    let retry = store
        .activate_native_go_local_opt_in(NativeGoLocalOptInAuthorized::for_test())
        .unwrap();
    assert_eq!(
        retry.outcome,
        NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::ActiveOwnership)
    );
    assert!(retry.admission().is_none());
    owner.phase = OwnershipPhase::Released as i32;
    store.ownership_mut().unwrap().append(owner).unwrap();

    assert!(matches!(
        admit(&mut store, &native()).unwrap(),
        Accept::Stored { .. }
    ));
}

#[test]
fn t12_defers_for_active_ownership_then_retries() {
    let dir = private_dir();
    let mut store = WorkerStore::open(dir.path()).unwrap();
    store
        .set_restore_generation(Uuid::parse_str(&id(8)).unwrap())
        .unwrap();
    store
        .activate_named_go_local_opt_in(NamedGoLocalOptInAuthorized::for_test())
        .unwrap();
    let mut owner = canterlot_proto::worker::ipc::Ownership {
        execution_id: id(2),
        conversation_id: id(10),
        generation: 1,
        phase: OwnershipPhase::Attached as i32,
        ..Default::default()
    };
    store
        .ownership_mut()
        .unwrap()
        .append(owner.clone())
        .unwrap();
    let outcome = store
        .activate_native_go_local_opt_in(NativeGoLocalOptInAuthorized::for_test())
        .unwrap();
    assert_eq!(
        outcome.outcome,
        NamedGoLocalOptInOutcome::Deferred(NamedGoLocalOptInDeferral::ActiveOwnership)
    );
    assert!(outcome.admission().is_none());
    assert_eq!(store.hub.floor, ReaderFloorLevel::V3);
    owner.phase = OwnershipPhase::Released as i32;
    store.ownership_mut().unwrap().append(owner).unwrap();
    assert!(
        store
            .activate_native_go_local_opt_in(NativeGoLocalOptInAuthorized::for_test())
            .unwrap()
            .admission()
            .is_some()
    );
}

#[test]
fn t14_all_binding_pins_are_compared_before_retry() {
    let (_dir, mut store) = activated();
    let mut cmd = native();
    assert!(matches!(
        admit(&mut store, &cmd).unwrap(),
        Accept::Stored { .. }
    ));
    let mut mutations: [fn(&mut GoNativeExecutionBinding); 14] = [
        |binding| binding.profile_name = "demo-alternate".into(),
        |binding| binding.harness = "pi".into(),
        |binding| binding.native_profile_id = id(20),
        |binding| binding.native_revision = id(21),
        |binding| binding.usage_source = "other-reader".into(),
        |binding| binding.source_profile_id = id(22),
        |binding| binding.source_binding_revision = id(23),
        |binding| binding.account_revision += 1,
        |binding| binding.pair_generation += 1,
        |binding| binding.approval_request_id = id(24),
        |binding| binding.restore_generation = id(25),
        |binding| binding.target_machine_id = id(26),
        |binding| binding.model = "opencode-go/other".into(),
        |binding| binding.pricing = GoPricing::Free as i32,
    ];
    let before = (
        store.cj.last_seq(),
        store.inbox.last_seq(),
        store.receipts.last_seq(),
    );
    cmd.dispatch_attempt += 1;
    for mutate in &mut mutations {
        let mut changed = cmd.clone();
        let Some(command::Kind::GoNativeInput(input)) = &mut changed.kind else {
            unreachable!()
        };
        mutate(input.binding.as_mut().unwrap());
        assert!(canterlot_proto::go_native_execution::valid_command(
            &changed
        ));
        assert_eq!(admit(&mut store, &changed).unwrap(), Accept::Collision);
    }
    assert_eq!(
        (
            store.cj.last_seq(),
            store.inbox.last_seq(),
            store.receipts.last_seq()
        ),
        before
    );
    store.note_transmitted(&cmd.command_id).unwrap();
    assert_eq!(
        admit(&mut store, &cmd).unwrap(),
        Accept::NativeRetryBlocked {
            reason: "already_transmitted"
        }
    );
}

#[test]
fn t13_cross_family_collisions_leave_journals_unchanged() {
    fn family(cmd: &Command, family: usize) -> Command {
        let mut cmd = cmd.clone();
        let Some(command::Kind::GoNativeInput(native)) = cmd.kind.take() else {
            unreachable!();
        };
        cmd.kind = Some(match family {
            0 => command::Kind::DeliverInput(native.input.unwrap()),
            1 => command::Kind::GoInput(canterlot_proto::worker::v1::GoInput {
                binding: Some(GoExecutionBinding {
                    account: "demo-managed".into(),
                    profile_id: id(27),
                    binding_revision: id(28),
                    harness: "opencode".into(),
                    model: "opencode-go/deepseek-v4.1-flash".into(),
                    pricing: GoPricing::Paid as i32,
                }),
                input: native.input,
            }),
            2 => command::Kind::GoNativeInput(native),
            _ => unreachable!(),
        });
        cmd
    }

    fn send(store: &mut WorkerStore, cmd: &Command, family: usize) -> Accept {
        match family {
            0 => store.accept_command(cmd),
            1 => store.accept_named_command_authorized(cmd, NamedGoAdmissionAuthorized::for_test()),
            2 => admit(store, cmd),
            _ => unreachable!(),
        }
        .unwrap()
    }

    fn bytes(data: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        for journal in ["cj", "inbox", "receipts"] {
            for entry in fs::read_dir(data.join(journal)).unwrap() {
                let path = entry.unwrap().path();
                files.push((path.clone(), fs::read(path).unwrap()));
            }
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        files
    }

    for seed in 0..3 {
        for forgotten in [false, true] {
            let (dir, mut store) = activated();
            let mut cmd = native();
            cmd.dispatch_attempt = 2;
            assert!(matches!(
                send(&mut store, &family(&cmd, seed), seed),
                Accept::Stored { .. }
            ));
            if forgotten {
                store.mark_terminal(&cmd.command_id, 2).unwrap();
                assert_eq!(
                    store
                        .forget_receipts(std::slice::from_ref(&cmd.execution_id), &id(29))
                        .unwrap(),
                    1
                );
            }
            drop(store);
            let mut store = WorkerStore::open(dir.path()).unwrap();
            activate(&mut store);
            let before = bytes(dir.path());
            for incoming in (0..3).filter(|incoming| *incoming != seed) {
                for attempt in 1..=3 {
                    let mut collision = family(&cmd, incoming);
                    collision.dispatch_attempt = attempt;
                    assert_eq!(send(&mut store, &collision, incoming), Accept::Collision);
                    assert_eq!(bytes(dir.path()), before);
                }
            }
        }
    }
}

fn native_start_and_owner() -> (Command, canterlot_proto::worker::ipc::Ownership) {
    let mut start = native();
    let command::Kind::GoNativeInput(input) = start.kind.take().unwrap() else {
        unreachable!()
    };
    let binding = input.binding.unwrap();
    start.kind = Some(command::Kind::GoNativeStart(
        canterlot_proto::worker::v1::GoNativeStart {
            binding: Some(binding.clone()),
            start: Some(canterlot_proto::worker::v1::StartExecution {
                conversation_id: id(10),
                harness: binding.harness.clone(),
                model: binding.model.clone(),
                ..Default::default()
            }),
        },
    ));
    let owner = canterlot_proto::worker::ipc::Ownership {
        execution_id: start.execution_id.clone(),
        conversation_id: id(10),
        generation: start.execution_generation,
        phase: OwnershipPhase::Spawning as i32,
        go_native_binding: Some(binding),
        ..Default::default()
    };
    (start, owner)
}

#[test]
fn t11_native_ownership_requires_its_admitted_start_and_preserves_pins() {
    let (dir, mut store) = activated();
    let (start, owner) = native_start_and_owner();
    let authorization = store
        .activate_native_go_local_opt_in(NativeGoLocalOptInAuthorized::for_test())
        .unwrap()
        .admission()
        .unwrap();
    assert!(matches!(
        store.append_native_ownership_authorized(owner.clone(), authorization),
        Err(StoreError::ReaderFloor(
            "native ownership lacks an admitted start"
        ))
    ));
    assert!(matches!(
        admit(&mut store, &start).unwrap(),
        Accept::Stored { .. }
    ));
    store
        .append_native_ownership_authorized(owner.clone(), authorization)
        .unwrap();
    drop(store);
    let store = WorkerStore::open(dir.path()).unwrap();
    assert_eq!(
        store
            .ownership()
            .get(Uuid::parse_str(&start.execution_id).unwrap()),
        Some(&owner)
    );
    drop(store);
    fs::write(dir.path().join(READER_FLOOR_WITNESS), b"version = 3\n").unwrap();
    assert!(matches!(
        WorkerStore::open(dir.path()),
        Err(StoreError::ReaderFloor(_))
    ));
}

#[test]
fn t14_cj_transmission_crash_never_redelivers() {
    let (dir, mut store) = activated();
    let mut cmd = native();
    assert!(matches!(
        admit(&mut store, &cmd).unwrap(),
        Accept::Stored { .. }
    ));
    store.crash_after = Some(AppendPoint::Cj);
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            store
                .append_cj_fact(record_body::Body::TransmissionStarted(
                    canterlot_proto::worker::v1::InputTransmissionStarted {
                        command_id: cmd.command_id.clone(),
                        dispatch_attempt: cmd.dispatch_attempt,
                        machine_time_ms: 1,
                    },
                ))
                .unwrap();
        }))
        .is_err()
    );
    drop(store);
    let mut store = WorkerStore::open(dir.path()).unwrap();
    assert!(
        store
            .command_state(&cmd.command_id)
            .unwrap()
            .unwrap()
            .transmitted
    );
    cmd.dispatch_attempt += 1;
    assert_eq!(
        admit(&mut store, &cmd).unwrap(),
        Accept::NativeRetryBlocked {
            reason: "already_transmitted"
        }
    );
    assert_eq!(store.cj.last_seq(), 2);
    assert_eq!(store.inbox.last_seq(), 1);
}

#[test]
fn t15_forgotten_post_store_rejection_never_recovers_an_inbox_command() {
    let (dir, mut store) = activated();
    let mut cmd = native();
    assert!(matches!(
        admit(&mut store, &cmd).unwrap(),
        Accept::Stored { .. }
    ));
    store
        .append_cj_fact(record_body::Body::CommandRejected(CommandRejected {
            command_id: cmd.command_id.clone(),
            dispatch_attempt: cmd.dispatch_attempt,
            reason: "local_native_source_changed".into(),
        }))
        .unwrap();
    cmd.dispatch_attempt += 1;
    assert_eq!(
        admit(&mut store, &cmd).unwrap(),
        Accept::NativeRetryBlocked {
            reason: "already_terminal"
        }
    );
    assert_eq!(
        store
            .forget_receipts(std::slice::from_ref(&cmd.execution_id), &id(12))
            .unwrap(),
        1,
    );
    drop(store);
    let mut store = WorkerStore::open(dir.path()).unwrap();
    assert_eq!(store.cj.last_seq(), 2);
    assert_eq!(admit(&mut store, &cmd).unwrap(), Accept::Collision);
    assert!(store.command_state(&cmd.command_id).unwrap().is_none());
}

fn crash_at_first_native_inbox(store: &mut WorkerStore, cmd: &Command) -> u64 {
    let before = store.inbox.last_seq();
    store.crash_after = Some(AppendPoint::Inbox);
    assert!(catch_unwind(AssertUnwindSafe(|| admit(store, cmd))).is_err());
    assert_eq!(store.inbox.last_seq(), before + 1);
    assert!(store.command_state(&cmd.command_id).unwrap().is_none());
    before + 1
}

fn tear_cj_tail(data: &Path) {
    let segment = fs::read_dir(data.join("cj"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
        .max()
        .unwrap();
    let mut file = OpenOptions::new().append(true).open(segment).unwrap();
    file.write_all(b"torn tail").unwrap();
    file.sync_all().unwrap();
}

fn assert_deferred_inbox(store: &WorkerStore, seq: u64, cmd: &Command) {
    assert!(
        store.inbox.acked_seq() < seq,
        "an inbox-only native record was acknowledged before CJ resolution"
    );
    let records = store.inbox.read_from(seq, MAX_MESSAGE_BYTES).unwrap();
    let record = records
        .first()
        .expect("deferred inbox record was compacted");
    assert_eq!(record.seq, seq);
    assert_eq!(Command::decode(record.payload.as_slice()).unwrap(), *cmd);
    assert!(
        store
            .pilot_marker(&cmd.command_id, cmd.dispatch_attempt)
            .is_file()
    );
    assert!(store.command_state(&cmd.command_id).unwrap().is_none());
}

#[test]
fn review_323_torn_cj_resume_preserves_deferred_native_inbox_and_pilot() {
    let (dir, mut store) = activated();
    let mut ordinary = native();
    let Some(command::Kind::GoNativeInput(input)) = ordinary.kind.take() else {
        unreachable!();
    };
    ordinary.command_id = id(30);
    ordinary.execution_id = id(31);
    ordinary.kind = Some(command::Kind::DeliverInput(input.input.unwrap()));
    assert!(matches!(
        store.accept_command(&ordinary).unwrap(),
        Accept::Stored { .. }
    ));

    let cmd = native();
    let seq = crash_at_first_native_inbox(&mut store, &cmd);
    drop(store);
    tear_cj_tail(dir.path());

    for _ in 0..2 {
        let mut store = WorkerStore::open(dir.path()).unwrap();
        let pending = store.cj_pending_truncation().unwrap().unwrap();
        assert_eq!(pending.last_intact_seq, 1);
        store
            .mark_terminal(&ordinary.command_id, ordinary.dispatch_attempt)
            .unwrap();
        store
            .forget_receipts(std::slice::from_ref(&ordinary.execution_id), &id(32))
            .unwrap();
        store.on_cj_ack(pending.last_intact_seq).unwrap();
        let mut collision = ordinary.clone();
        collision.command_id = cmd.command_id.clone();
        assert_eq!(store.accept_command(&collision).unwrap(), Accept::Collision);
        assert!(matches!(
            admit(&mut store, &cmd),
            Err(StoreError::Journal(JournalError::Truncated { last_seq: 1 }))
        ));
        assert!(matches!(
            store.set_restore_generation(Uuid::parse_str(&id(34)).unwrap()),
            Err(StoreError::NativeRestoreGenerationMismatch)
        ));
        assert_deferred_inbox(&store, seq, &cmd);
    }

    let mut store = WorkerStore::open(dir.path()).unwrap();
    set_disk_generation(dir.path(), &id(34));
    assert!(matches!(
        store.resolve_cj_truncation(TruncationDecision::Resume, 1),
        Err(StoreError::NativeRestoreGenerationMismatch)
    ));
    assert_eq!(store.cj.truncated_from(), Some(1));
    assert_eq!(store.cj.last_seq(), 1);
    assert!(
        store
            .pilot_marker(&cmd.command_id, cmd.dispatch_attempt)
            .is_file()
    );
    drop(store);
    set_disk_generation(dir.path(), &id(8));
    let mut store = WorkerStore::open(dir.path()).unwrap();
    store
        .resolve_cj_truncation(TruncationDecision::Resume, 1)
        .unwrap();
    assert!(store.cj_pending_truncation().unwrap().is_none());
    assert_eq!(store.cj.last_seq(), 2);
    assert_eq!(
        store
            .inbox_command(&cmd.command_id, cmd.dispatch_attempt)
            .unwrap(),
        Some(cmd.clone()),
    );
    assert!(
        store
            .command_state(&cmd.command_id)
            .unwrap()
            .unwrap()
            .pilot_v1
    );
    assert!(
        !store
            .pilot_marker(&cmd.command_id, cmd.dispatch_attempt)
            .exists()
    );
    drop(store);
    let mut store = WorkerStore::open(dir.path()).unwrap();
    assert_eq!(admit(&mut store, &cmd).unwrap(), Accept::Duplicate);
    assert_eq!(store.cj.last_seq(), 2);
}

#[test]
fn review_323_torn_cj_seal_retains_evidence_and_never_admits_it() {
    let (dir, mut store) = activated();
    let cmd = native();
    let seq = crash_at_first_native_inbox(&mut store, &cmd);
    drop(store);
    tear_cj_tail(dir.path());

    let mut store = WorkerStore::open(dir.path()).unwrap();
    assert!(store.cj_pending_truncation().unwrap().is_some());
    store
        .resolve_cj_truncation(TruncationDecision::Seal, 0)
        .unwrap();
    assert!(store.cj.is_sealed().is_some());
    store.mark_terminal(&id(33), 1).unwrap();
    assert_deferred_inbox(&store, seq, &cmd);
    assert_eq!(store.cj.last_seq(), 0);
    assert!(matches!(
        store.resolve_cj_truncation(TruncationDecision::Resume, 0),
        Err(StoreError::CjSealed)
    ));
    drop(store);
    assert!(matches!(
        WorkerStore::open(dir.path()),
        Err(StoreError::CjSealed)
    ));
}

fn set_disk_generation(data: &Path, generation: &str) {
    fs::write(
        data.join("hub.toml"),
        format!("restore_generation = {{ version = 4, uuid = \"{generation}\" }}\n"),
    )
    .unwrap();
}

fn journal_contents(data: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    for journal in ["cj", "inbox", "receipts", "ownership"] {
        for entry in fs::read_dir(data.join(journal)).unwrap() {
            let path = entry.unwrap().path();
            files.push((path.clone(), fs::read(path).unwrap()));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

fn assert_stale_generation_fenced(data: &Path) {
    let before = journal_contents(data);
    set_disk_generation(data, &id(34));
    let opened = WorkerStore::open(data);
    let error = opened.as_ref().err().map(ToString::to_string);
    drop(opened);
    assert!(
        journal_contents(data) == before,
        "generation mismatch modified durable evidence before reporting {error:?}"
    );
    assert!(
        error.is_some_and(|error| error.contains("native") && error.contains("restore generation"))
    );
    set_disk_generation(data, &id(8));
}

#[test]
fn review_323_stale_generation_fences_inbox_only_recovery() {
    let (dir, mut store) = activated();
    let cmd = native();
    crash_at_first_native_inbox(&mut store, &cmd);
    drop(store);
    assert_stale_generation_fenced(dir.path());
    let mut store = WorkerStore::open(dir.path()).unwrap();
    assert_eq!(store.cj.last_seq(), 1);
    assert_eq!(admit(&mut store, &cmd).unwrap(), Accept::Duplicate);
}

#[test]
fn review_323_stale_generation_fences_a_terminal_native_receipt_without_inbox() {
    let (dir, mut store) = activated();
    let cmd = native();
    assert!(matches!(
        admit(&mut store, &cmd).unwrap(),
        Accept::Stored { .. }
    ));
    store
        .mark_terminal(&cmd.command_id, cmd.dispatch_attempt)
        .unwrap();
    assert!(store.inbox.first_seq() > store.inbox.last_seq());
    drop(store);
    assert_stale_generation_fenced(dir.path());
    let store = WorkerStore::open(dir.path()).unwrap();
    assert!(
        store
            .command_state(&cmd.command_id)
            .unwrap()
            .unwrap()
            .terminal
    );
}

#[test]
fn review_323_stale_generation_fences_ownership_after_forgetting_its_start() {
    let (dir, mut store) = activated();
    let (cmd, owner) = native_start_and_owner();
    let authorization = store
        .activate_native_go_local_opt_in(NativeGoLocalOptInAuthorized::for_test())
        .unwrap()
        .admission()
        .unwrap();
    assert!(matches!(
        admit(&mut store, &cmd).unwrap(),
        Accept::Stored { .. }
    ));
    store
        .append_native_ownership_authorized(owner.clone(), authorization)
        .unwrap();
    store
        .mark_terminal(&cmd.command_id, cmd.dispatch_attempt)
        .unwrap();
    assert_eq!(
        store
            .forget_receipts(std::slice::from_ref(&cmd.execution_id), &id(35))
            .unwrap(),
        1
    );
    assert!(store.command_state(&cmd.command_id).unwrap().is_none());
    drop(store);
    assert_stale_generation_fenced(dir.path());
    let store = WorkerStore::open(dir.path()).unwrap();
    assert_eq!(
        store
            .ownership()
            .get(Uuid::parse_str(&cmd.execution_id).unwrap()),
        Some(&owner)
    );
}

#[test]
fn review_323_live_generation_change_cannot_strand_native_evidence() {
    let (dir, mut store) = activated();
    let original = Uuid::parse_str(&id(8)).unwrap();
    let changed = Uuid::parse_str(&id(34)).unwrap();
    store.set_restore_generation(changed).unwrap();
    store.set_restore_generation(original).unwrap();

    let cmd = native();
    assert!(matches!(
        admit(&mut store, &cmd).unwrap(),
        Accept::Stored { .. }
    ));
    store
        .mark_terminal(&cmd.command_id, cmd.dispatch_attempt)
        .unwrap();
    let before = fs::read(dir.path().join("hub.toml")).unwrap();
    assert!(store.set_restore_generation(changed).is_err());
    assert_eq!(fs::read(dir.path().join("hub.toml")).unwrap(), before);
    assert_eq!(store.restore_generation().unwrap(), Some(original));
    assert!(
        store
            .command_state(&cmd.command_id)
            .unwrap()
            .unwrap()
            .terminal
    );
    store.set_restore_generation(original).unwrap();
}

#[test]
fn g2_313_native_ownership_cannot_resurrect_after_release_and_compaction() {
    use canterlot_proto::worker::ipc::OwnershipPhase;
    for phase in [OwnershipPhase::Spawning, OwnershipPhase::Attached] {
        let (dir, mut store) = activated();
        let (start, mut owner) = native_start_and_owner();
        let authorization = store
            .activate_native_go_local_opt_in(NativeGoLocalOptInAuthorized::for_test())
            .unwrap()
            .admission()
            .unwrap();
        assert!(matches!(
            admit(&mut store, &start).unwrap(),
            Accept::Stored { .. }
        ));
        owner.exec_dir = dir
            .path()
            .join("removed-execution")
            .to_string_lossy()
            .into_owned();
        owner.phase = OwnershipPhase::Spawning as i32;
        store
            .append_native_ownership_authorized(owner.clone(), authorization)
            .unwrap();
        owner.phase = OwnershipPhase::Attached as i32;
        store
            .append_native_ownership_authorized(owner.clone(), authorization)
            .unwrap();
        owner.phase = OwnershipPhase::Released as i32;
        store
            .append_native_ownership_authorized(owner.clone(), authorization)
            .unwrap();
        let mut successor_start = start.clone();
        successor_start.command_id = id(36);
        successor_start.execution_id = id(37);
        successor_start.execution_generation += 1;
        let mut successor = owner.clone();
        successor.execution_id = successor_start.execution_id.clone();
        successor.generation = successor_start.execution_generation;
        successor.phase = OwnershipPhase::Spawning as i32;
        assert!(matches!(
            admit(&mut store, &successor_start).unwrap(),
            Accept::Stored { .. }
        ));
        store
            .append_native_ownership_authorized(successor.clone(), authorization)
            .unwrap();
        store.ownership_mut().unwrap().compact().unwrap();
        drop(store);
        let mut store = WorkerStore::open(dir.path()).unwrap();
        assert_eq!(
            store.ownership().max_generation(&owner.conversation_id),
            successor.generation
        );
        owner.phase = phase as i32;
        assert!(matches!(
            store.append_native_ownership_authorized(owner, authorization),
            Err(StoreError::ReaderFloor(_))
        ));
    }
}

#[test]
fn g2_313_native_attachment_permission_and_closure_survive_reopen() {
    use canterlot_proto::worker::v1::{
        AttachmentRef, ContentBlock, InputAcceptanceUnconfirmed, content_block,
    };
    let (dir, mut store) = activated();
    let authorization = store
        .activate_native_go_local_opt_in(NativeGoLocalOptInAuthorized::for_test())
        .unwrap()
        .admission()
        .unwrap();
    let mut input = native();
    let Some(command::Kind::GoNativeInput(go)) = &mut input.kind else {
        unreachable!()
    };
    go.input.as_mut().unwrap().content.push(ContentBlock {
        block: Some(content_block::Block::Attachment(AttachmentRef {
            attachment_id: id(31),
            name: "fixture.txt".into(),
            mime: "text/plain".into(),
            size: 1,
            sha256: "a".repeat(64),
            image: false,
        })),
    });
    let mut no_pilot = input.clone();
    no_pilot.command_id = id(32);
    for (command, pilot) in [(&input, true), (&no_pilot, false)] {
        assert!(matches!(
            store
                .accept_native_command_authorized(command, authorization, pilot)
                .unwrap(),
            Accept::Stored { .. }
        ));
    }
    drop(store);
    let mut store = WorkerStore::open(dir.path()).unwrap();
    assert!(store.attachment_delivery_allowed(&input).unwrap());
    assert!(!store.attachment_delivery_allowed(&no_pilot).unwrap());
    let mut stale = input.clone();
    stale.dispatch_attempt += 1;
    assert!(!store.attachment_delivery_allowed(&stale).unwrap());
    store
        .append_cj_fact(record_body::Body::AcceptanceUnconfirmed(
            InputAcceptanceUnconfirmed {
                command_id: input.command_id.clone(),
                dispatch_attempt: input.dispatch_attempt,
                reason: "supervisor_died".into(),
            },
        ))
        .unwrap();
    // Граница между записью исхода в CJ и терминальной квитанцией.
    assert!(
        !store
            .command_state(&input.command_id)
            .unwrap()
            .unwrap()
            .terminal
    );
    drop(store);
    let mut store = WorkerStore::open(dir.path()).unwrap();
    assert!(
        store
            .command_state(&input.command_id)
            .unwrap()
            .unwrap()
            .terminal
    );
    assert!(!store.attachment_delivery_allowed(&input).unwrap());
    assert_eq!(
        store
            .accept_native_command_authorized(&stale, authorization, true)
            .unwrap(),
        Accept::NativeRetryBlocked {
            reason: "already_terminal"
        },
    );
    assert_eq!(store.cj.last_seq(), 3);
}
