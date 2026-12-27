use canterlot_proto::limits::{
    LimitError, MAX_EVENT_BATCH_BYTES, MAX_FILE_CHUNK_BYTES, MAX_INPUT_META_BYTES,
    MAX_INPUT_TEXT_BYTES, MAX_MESSAGE_BYTES, PROTOCOL_VERSION, check_deliver_input,
    check_record_batch,
};
use canterlot_proto::worker::v1::{
    BlockDelta, BlockStarted, Command, ContentBlock, CostSource, DeliverInput, Hello,
    InputDispatchDeferred, JournalCursor, JournalRecord, JournalRecords, ModelUsage, RecordBody,
    StartExecution, StreamKind, TextBlock, command, content_block, record_body,
};
use prost::Message;

fn deliver_input(text: String) -> Command {
    Command {
        command_id: "019a1b10-0000-7000-8000-000000000001".into(),
        dispatch_attempt: 2,
        execution_id: "019a1b10-0000-7000-8000-000000000002".into(),
        execution_generation: 3,
        kind: Some(command::Kind::DeliverInput(DeliverInput {
            input_id: "019a1b10-0000-7000-8000-000000000003".into(),
            conversation_id: "019a1b10-0000-7000-8000-000000000004".into(),
            content: vec![ContentBlock {
                block: Some(content_block::Block::Text(TextBlock { text })),
            }],
            ..Default::default()
        })),
    }
}

fn record_batch(append: String) -> JournalRecords {
    JournalRecords {
        journal_id: "019a1b10-0000-7000-8000-000000000005".into(),
        records: vec![JournalRecord {
            seq: 1,
            body: Some(RecordBody {
                body: Some(record_body::Body::BlockDelta(BlockDelta {
                    block_id: "019a1b10-0000-7000-8000-000000000006".into(),
                    base_rev: 1,
                    rev: 2,
                    append,
                })),
            }),
        }],
    }
}

#[test]
fn old_block_started_without_provenance_decodes_as_unconfirmed() {
    // Сообщение старого воркера: поля 1 (block_id), 2 (rev), 3 (kind), 5 (parent).
    let old = b"\x0a\x01b\x10\x03\x1a\x04text\x2a\x00";
    let decoded = BlockStarted::decode(old.as_slice()).unwrap();
    assert_eq!(decoded.block_id, "b");
    assert_eq!(decoded.rev, 3);
    assert_eq!(decoded.kind, "text");
    assert!(
        !decoded.main_assistant_text,
        "an old message without the field must stay unconfirmed"
    );
    assert_eq!(
        decoded.inline_suggestion_revision, 0,
        "an old message carries no installed consent revision"
    );
    // Поле уходит на провод только у подтверждённого текста.
    let confirmed = BlockStarted {
        block_id: "b".into(),
        rev: 3,
        kind: "text".into(),
        main_assistant_text: true,
        ..Default::default()
    };
    let encoded = confirmed.encode_to_vec();
    assert_ne!(encoded, old.to_vec());
    assert!(
        BlockStarted::decode(encoded.as_slice())
            .unwrap()
            .main_assistant_text
    );
}

#[test]
fn inline_suggestion_revision_roundtrips_in_both_directions() {
    let started = StartExecution {
        harness: "pi".into(),
        workdir: "/srv/work".into(),
        inline_suggestion_revision: 4,
        ..Default::default()
    };
    let decoded = StartExecution::decode(started.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded.inline_suggestion_revision, 4);
    assert_eq!(StartExecution::default().inline_suggestion_revision, 0);

    let block = BlockStarted {
        block_id: "b".into(),
        rev: 3,
        kind: "text".into(),
        main_assistant_text: true,
        inline_suggestion_revision: 4,
        ..Default::default()
    };
    let decoded = BlockStarted::decode(block.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded.inline_suggestion_revision, 4);
    assert!(decoded.main_assistant_text);
}

#[test]
fn command_roundtrip() {
    let command = deliver_input("Hello, world!".into());
    let decoded = Command::decode(command.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded, command);
}

#[test]
fn dispatch_deferred_record_roundtrip() {
    let deferred = InputDispatchDeferred {
        command_id: "019a1b10-0000-7000-8000-000000000001".into(),
        dispatch_attempt: 7,
        reason: "no_live_execution".into(),
    };
    let mut expected =
        b"\x0a\x24019a1b10-0000-7000-8000-000000000001\x10\x07\x1a\x11no_live_execution".to_vec();
    assert_eq!(deferred.encode_to_vec(), expected);
    let body = RecordBody {
        body: Some(record_body::Body::DispatchDeferred(deferred)),
    };
    let mut expected_body = vec![0x92, 0x01, expected.len() as u8];
    expected_body.append(&mut expected);
    assert_eq!(body.encode_to_vec(), expected_body);
    let record = JournalRecord {
        seq: 42,
        body: Some(body),
    };
    assert_eq!(
        JournalRecord::decode(record.encode_to_vec().as_slice()).unwrap(),
        record
    );
}

#[test]
fn unknown_command_kind_is_none_not_default() {
    let encoded = [
        0x0a, 0x06, b'f', b'u', b't', b'u', b'r', b'e', 0x9a, 0x06, 0x03, 0x08, 0x96, 0x01,
    ];
    let decoded = Command::decode(encoded.as_slice()).unwrap();
    assert!(decoded.kind.is_none());
    assert_eq!(decoded.command_id, "future");
}

#[test]
fn deliver_input_text_limit_is_bytes() {
    let text = "é".repeat(MAX_INPUT_TEXT_BYTES / 2);
    assert_eq!(text.len(), 262_144);
    assert!(text.chars().count() < text.len());
    assert_eq!(check_deliver_input(&deliver_input(text.clone())), Ok(()));

    let oversized = format!("{text}a");
    assert_eq!(oversized.len(), 262_145);
    assert_eq!(
        check_deliver_input(&deliver_input(oversized)),
        Err(LimitError::InputText { actual: 262_145 })
    );
}

#[test]
fn deliver_input_message_limit() {
    let mut command = deliver_input(String::new());
    let Some(command::Kind::DeliverInput(input)) = &mut command.kind else {
        unreachable!();
    };
    input.content = vec![ContentBlock::default(); MAX_MESSAGE_BYTES / 2];
    let actual = command.encoded_len();
    assert!(actual > 1_048_576);
    assert_eq!(
        check_deliver_input(&command),
        Err(LimitError::Message { actual })
    );
}

#[test]
fn hello_has_no_credential_field() {
    let hello = Hello {
        installation_id: "019a1b10-0000-7000-8000-000000000007".into(),
        machine_id: "019a1b10-0000-7000-8000-000000000008".into(),
        restore_generation: "019a1b10-0000-7000-8000-00000000000b".into(),
        protocol_version: PROTOCOL_VERSION,
        required_capabilities: vec!["journal_v1".into()],
        optional_capabilities: vec!["text_blocks_v1".into()],
        connection_id: "019a1b10-0000-7000-8000-000000000009".into(),
        cj_journal_id: "019a1b10-0000-7000-8000-000000000005".into(),
        cursors: vec![JournalCursor {
            journal_id: "019a1b10-0000-7000-8000-000000000005".into(),
            first_stored_seq: 1,
            last_seq: 10,
            acked_seq_known_to_worker: 9,
        }],
        boot_id: "019a1b10-0000-7000-8000-00000000000a".into(),
        stream_kind: StreamKind::Control as i32,
        ..Default::default()
    };
    assert_eq!(
        Hello::decode(hello.encode_to_vec().as_slice()).unwrap(),
        hello
    );
}

#[test]
fn data_incarnation_is_additive_and_omitted_from_debug() {
    use canterlot_proto::worker::v1::Accepted;

    const PROOF: &str = "00000000-0000-7000-8000-000000000001";
    let hello = Hello {
        data_incarnation: Some(PROOF.into()),
        ..Default::default()
    };
    let accepted = Accepted {
        data_incarnation: Some(PROOF.into()),
        ..Default::default()
    };
    assert_eq!(hello.encode_to_vec()[0], 15 << 3 | 2);
    assert_eq!(accepted.encode_to_vec()[0], 5 << 3 | 2);
    assert!(Hello::decode(&[][..]).unwrap().data_incarnation.is_none());
    assert!(
        Accepted::decode(&[][..])
            .unwrap()
            .data_incarnation
            .is_none()
    );
    assert!(!format!("{hello:?} {accepted:?}").contains(PROOF));
    assert_roundtrip(hello);
    assert_roundtrip(accepted);
}

#[test]
fn limits_match_contract() {
    assert_eq!(PROTOCOL_VERSION, 1);
    assert_eq!(MAX_MESSAGE_BYTES, 1_048_576);
    assert_eq!(MAX_INPUT_TEXT_BYTES, 262_144);
    assert_eq!(MAX_INPUT_META_BYTES, 65_536);
    assert_eq!(MAX_EVENT_BATCH_BYTES, 524_288);
    assert_eq!(MAX_FILE_CHUNK_BYTES, 131_072);
    assert_eq!(canterlot_proto::limits::IPC_MAX_MESSAGE_BYTES, 1_048_576);
    assert_eq!(canterlot_proto::limits::IPC_PROTOCOL_VERSION, 1);
    assert_eq!(canterlot_proto::limits::MAX_SJ_BATCH_RECORDS, 256);
    assert_eq!(canterlot_proto::limits::MAX_BLOCK_DELTA_BYTES, 16_384);
    assert_eq!(
        canterlot_proto::limits::BLOCK_FINAL_INLINE_MAX_BYTES,
        65_536
    );
}

#[test]
fn deliver_input_text_limit_sums_content_blocks() {
    let mut command = deliver_input("é".repeat(MAX_INPUT_TEXT_BYTES / 2));
    let Some(command::Kind::DeliverInput(input)) = &mut command.kind else {
        unreachable!();
    };
    input.content.push(ContentBlock {
        block: Some(content_block::Block::Text(TextBlock { text: "a".into() })),
    });
    assert_eq!(
        check_deliver_input(&command),
        Err(LimitError::InputText { actual: 262_145 })
    );
}

#[test]
fn deliver_input_metadata_limit_includes_wire_overhead() {
    let text = "é".repeat(100);
    let text_len = text.len();
    let mut command = deliver_input(text);
    command.command_id = "m".repeat(MAX_INPUT_META_BYTES - 1000);
    let padding = MAX_INPUT_META_BYTES - (command.encoded_len() - text_len);
    command.command_id.push_str(&"m".repeat(padding));
    assert_eq!(command.encoded_len() - text_len, 65_536);
    assert_eq!(check_deliver_input(&command), Ok(()));

    command.command_id.push('m');
    assert_eq!(command.encoded_len() - text_len, 65_537);
    assert_eq!(
        check_deliver_input(&command),
        Err(LimitError::InputMeta { actual: 65_537 })
    );
}

#[test]
fn message_limit_applies_to_other_command_kinds() {
    let mut command = Command {
        kind: Some(command::Kind::StartExecution(StartExecution {
            workdir: "x".repeat(MAX_MESSAGE_BYTES - 100),
            ..Default::default()
        })),
        ..Default::default()
    };
    let padding = MAX_MESSAGE_BYTES - command.encoded_len();
    let Some(command::Kind::StartExecution(start)) = &mut command.kind else {
        unreachable!();
    };
    start.workdir.push_str(&"x".repeat(padding));
    assert_eq!(command.encoded_len(), 1_048_576);
    assert_eq!(check_deliver_input(&command), Ok(()));

    let Some(command::Kind::StartExecution(start)) = &mut command.kind else {
        unreachable!();
    };
    start.workdir.push('x');
    assert_eq!(command.encoded_len(), 1_048_577);
    assert_eq!(
        check_deliver_input(&command),
        Err(LimitError::Message { actual: 1_048_577 })
    );
}

#[test]
fn record_batch_limit_includes_wire_overhead() {
    let batch = record_batch("x".repeat(MAX_EVENT_BATCH_BYTES - 1000));
    let append_len = MAX_EVENT_BATCH_BYTES - (batch.encoded_len() - (MAX_EVENT_BATCH_BYTES - 1000));
    let batch = record_batch("x".repeat(append_len));
    assert_eq!(batch.encoded_len(), 524_288);
    assert_eq!(check_record_batch(&batch), Ok(()));

    let batch = record_batch("x".repeat(append_len + 1));
    assert_eq!(batch.encoded_len(), 524_289);
    assert_eq!(
        check_record_batch(&batch),
        Err(LimitError::EventBatch { actual: 524_289 })
    );
}

#[test]
fn empty_messages_pass_size_checks() {
    assert_eq!(check_deliver_input(&Command::default()), Ok(()));
    assert_eq!(check_record_batch(&JournalRecords::default()), Ok(()));
}

#[test]
fn enum_names_are_type_prefixed_and_numbers_stay_stable() {
    use canterlot_proto::worker::v1::RejectReason;
    for (number, name) in [
        (0, "STREAM_KIND_UNSPECIFIED"),
        (1, "STREAM_KIND_CONTROL"),
        (2, "STREAM_KIND_DATA"),
    ] {
        assert_eq!(StreamKind::try_from(number).unwrap().as_str_name(), name);
        assert_eq!(StreamKind::from_str_name(name).unwrap() as i32, number);
    }
    for (number, name) in [
        "UNSPECIFIED",
        "CREDENTIAL_REVOKED",
        "INSTALLATION_MISMATCH",
        "PROTOCOL_INCOMPATIBLE",
        "UNKNOWN_REQUIRED_CAPABILITY",
        "IDENTITY_IN_USE",
        "CONNECTION_BINDING_MISMATCH",
        "HUB_NOT_OPERATIONAL",
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("REJECT_REASON_{name}");
        assert_eq!(
            RejectReason::try_from(number as i32).unwrap().as_str_name(),
            name
        );
        assert_eq!(
            RejectReason::from_str_name(&name).unwrap() as i32,
            number as i32
        );
    }
}

#[test]
fn controls_preserve_target_id_field_one_and_attempt_field_two() {
    use canterlot_proto::worker::v1::{CancelInput, WithdrawInput};
    let encoded = [0x0a, 1, b'x', 0x10, 7];
    assert_eq!(
        CancelInput::decode(encoded.as_slice())
            .unwrap()
            .encode_to_vec(),
        encoded
    );
    assert_eq!(
        WithdrawInput::decode(encoded.as_slice())
            .unwrap()
            .encode_to_vec(),
        encoded
    );
    let old = [0x0a, 1, b'x'];
    assert_eq!(
        CancelInput::decode(old.as_slice()).unwrap().encode_to_vec(),
        old
    );
    assert_eq!(
        WithdrawInput::decode(old.as_slice())
            .unwrap()
            .encode_to_vec(),
        old
    );
}

#[test]
fn debug_redacts_text_at_all_message_levels() {
    let marker = "PRIVATE_PROTO_MARKER_123";
    let command = deliver_input(marker.into());
    let Some(command::Kind::DeliverInput(input)) = &command.kind else {
        unreachable!()
    };
    let Some(content_block::Block::Text(text)) = &input.content[0].block else {
        unreachable!()
    };
    for value in [
        format!("{text:?}"),
        format!("{input:?}"),
        format!("{command:?}"),
    ] {
        assert!(!value.contains(marker));
        assert!(value.contains(&marker.len().to_string()));
    }
}

#[test]
fn local_state_reset_rejection_has_stable_wire_value() {
    use canterlot_proto::worker::v1::{RejectReason, Rejected};
    let reason = RejectReason::try_from(8).expect("local_state_reset enum value");
    assert_eq!(reason.as_str_name(), "REJECT_REASON_LOCAL_STATE_RESET");
    let rejected = Rejected {
        reason: 8,
        detail: String::new(),
        retryable: false,
    };
    assert_eq!(rejected.encode_to_vec(), [8, 8]);
    assert_eq!(Rejected::decode([8, 8].as_slice()).unwrap(), rejected);
}

fn assert_roundtrip<M>(message: M)
where
    M: Message + Default + PartialEq + std::fmt::Debug,
{
    assert_eq!(
        M::decode(message.encode_to_vec().as_slice()).unwrap(),
        message
    );
}

#[test]
fn exec_records_roundtrip() {
    use canterlot_proto::limits::{
        BLOCK_FINAL_INLINE_MAX_BYTES, MAX_BLOCK_DELTA_BYTES, MAX_SJ_BATCH_RECORDS,
    };
    use canterlot_proto::worker::v1::{
        AdapterDiagnostic, BlockFinal, BlockStarted, CommandStored, ExecutionState, InputAccepted,
        InputTransmissionStarted, InterruptState, InterruptStatus, JournalOpened, WithdrawRefused,
    };

    let variants = [
        (
            19,
            record_body::Body::JournalOpened(JournalOpened {
                execution_id: "execution".into(),
                generation: 2,
                supervisor_protocol_version: 1,
            }),
        ),
        (
            20,
            record_body::Body::InterruptStatus(InterruptStatus {
                command_id: "command".into(),
                dispatch_attempt: 3,
                state: InterruptState::SentToAgent as i32,
            }),
        ),
        (
            21,
            record_body::Body::WithdrawRefused(WithdrawRefused {
                command_id: "command".into(),
                dispatch_attempt: 3,
                reason: "too_late".into(),
            }),
        ),
        (
            22,
            record_body::Body::AdapterDiagnostic(AdapterDiagnostic {
                execution_id: "execution".into(),
                kind: "unknown_optional_event".into(),
                event_type: "future".into(),
                ..Default::default()
            }),
        ),
    ];
    for (tag, variant) in variants {
        let body = RecordBody {
            body: Some(variant),
        };
        let encoded = body.encode_to_vec();
        assert_eq!(&encoded[..2], &[((tag << 3 | 2) & 0x7f) as u8 | 0x80, 1]);
        assert_roundtrip(body);
    }
    assert_roundtrip(ExecutionState {
        execution_id: "execution".into(),
        generation: 2,
        state: "running".into(),
        outcome: String::new(),
        native_conversation_id: "native".into(),
        fresh_fork: false,
        canonical_workdir: "/h/work/p".into(),
        canonical_source: "/h/work/src".into(),
        interrupted_git: None,
    });
    assert_roundtrip(BlockStarted {
        block_id: "block".into(),
        rev: 1,
        kind: "text".into(),
        input_command_id: "command".into(),
        parent_block_id: "parent".into(),
        ..Default::default()
    });
    assert_roundtrip(CommandStored {
        command_id: "command".into(),
        dispatch_attempt: 3,
        machine_time_ms: 1000,
    });
    assert_roundtrip(InputTransmissionStarted {
        command_id: "command".into(),
        dispatch_attempt: 3,
        machine_time_ms: 1001,
    });
    assert_roundtrip(InputAccepted {
        command_id: "command".into(),
        dispatch_attempt: 3,
        machine_time_ms: 1002,
        fork_cut: None,
    });

    let final_block = BlockFinal {
        block_id: "block".into(),
        rev: 3,
        text: String::new(),
        checksum: "a".repeat(64),
        text_omitted: true,
        ..Default::default()
    };
    assert_roundtrip(final_block.clone());
    let mut batch = record_batch("é".repeat(MAX_BLOCK_DELTA_BYTES / 2));
    batch.records.push(JournalRecord {
        seq: 2,
        body: Some(RecordBody {
            body: Some(record_body::Body::BlockFinal(final_block)),
        }),
    });
    while batch.records.len() < MAX_SJ_BATCH_RECORDS {
        batch.records.push(JournalRecord {
            seq: batch.records.len() as u64 + 1,
            body: Some(RecordBody {
                body: Some(record_body::Body::BlockDelta(BlockDelta {
                    block_id: "block".into(),
                    base_rev: 1,
                    rev: 2,
                    append: "x".into(),
                })),
            }),
        });
    }
    assert_eq!(batch.records.len(), 256);
    assert!(batch.encoded_len() <= MAX_EVENT_BATCH_BYTES);
    assert_eq!(check_record_batch(&batch), Ok(()));
    assert_roundtrip(batch.clone());
    let mut inline_batch = batch;
    inline_batch.records[1].body = Some(RecordBody {
        body: Some(record_body::Body::BlockFinal(BlockFinal {
            text: "x".repeat(BLOCK_FINAL_INLINE_MAX_BYTES),
            text_omitted: false,
            ..Default::default()
        })),
    });
    assert_eq!(check_record_batch(&inline_batch), Ok(()));
    assert_roundtrip(inline_batch);
    for (number, name) in [
        "INTERRUPT_STATE_UNSPECIFIED",
        "SENT_TO_AGENT",
        "ACKNOWLEDGED",
        "COMPLETED",
        "NOT_APPLICABLE",
        "SUPERSEDED",
        "REJECTED_STALE",
        "TURN_MISMATCH",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            InterruptState::try_from(number as i32)
                .unwrap()
                .as_str_name(),
            name
        );
    }
}

/// Поле `goal` управляющего сообщения сменило тип с `GoalCommand` на `GoalRequest`.
/// Сопровождение и воркер разных выпусков читают друг друга: общие поля совпадают
/// по проводу, ключ команды старое сопровождение пропускает.
#[test]
fn goal_request_is_wire_compatible_with_goal_command() {
    use canterlot_proto::worker::{ipc, v1::GoalCommand};
    let request = ipc::GoalRequest {
        action: "set".into(),
        objective: "ship it".into(),
        token_budget: Some(500),
        command_id: "0190abcd-0000-7000-8000-000000000000".into(),
        dispatch_attempt: 3,
    };
    let old = GoalCommand::decode(request.encode_to_vec().as_slice()).unwrap();
    assert_eq!(
        (
            old.action.as_str(),
            old.objective.as_str(),
            old.token_budget
        ),
        ("set", "ship it", Some(500))
    );
    let new = ipc::GoalRequest::decode(old.encode_to_vec().as_slice()).unwrap();
    assert_eq!(
        (
            new.action.as_str(),
            new.objective.as_str(),
            new.token_budget
        ),
        ("set", "ship it", Some(500))
    );
    assert!(new.command_id.is_empty());
    assert_eq!(new.dispatch_attempt, 0);
    assert!(!format!("{request:?}").contains("ship it"));
}

#[test]
fn ipc_messages_roundtrip_and_limit() {
    use canterlot_proto::limits::{IPC_MAX_MESSAGE_BYTES, IPC_PROTOCOL_VERSION, check_ipc_message};
    use canterlot_proto::worker::{
        ipc,
        v1::{CancelInput, WithdrawInput},
    };
    let messages = [
        ipc::control_to_supervisor::Msg::Attach(ipc::Attach {
            go_native_input_reconcile_v1: None,
            protocol_version: IPC_PROTOCOL_VERSION,
            secret: vec![42; 32],
            execution_id: "execution".into(),
            generation: 3,
        }),
        ipc::control_to_supervisor::Msg::StartCli(ipc::StartCli {
            profile: "synthetic".into(),
            workdir: "/tmp/w".into(),
            native_conversation_id: "native".into(),
            ..Default::default()
        }),
        ipc::control_to_supervisor::Msg::Deliver(ipc::Deliver {
            command: Some(deliver_input("hello".into())),
            ..Default::default()
        }),
        ipc::control_to_supervisor::Msg::Cancel(CancelInput {
            target_command_id: "command".into(),
            target_dispatch_attempt: 3,
        }),
        ipc::control_to_supervisor::Msg::Withdraw(WithdrawInput {
            target_command_id: "command".into(),
            target_dispatch_attempt: 3,
        }),
        ipc::control_to_supervisor::Msg::Interrupt(ipc::InterruptRequest {
            command_id: "command".into(),
            dispatch_attempt: 3,
            expected_turn_id: "turn".into(),
            progress_checkpoint: 42,
        }),
        ipc::control_to_supervisor::Msg::Stop(ipc::StopRequest {
            command_id: "command".into(),
            dispatch_attempt: 3,
            force: true,
            ..Default::default()
        }),
        ipc::control_to_supervisor::Msg::ShipFrom(ipc::ShipFrom { committed_seq: 7 }),
        ipc::control_to_supervisor::Msg::SjAck(ipc::SjAck { up_to_seq: 8 }),
    ];
    for (index, msg) in messages.into_iter().enumerate() {
        let message = ipc::ControlToSupervisor { msg: Some(msg) };
        assert_eq!(message.encode_to_vec()[0], ((index + 1) << 3 | 2) as u8);
        assert_eq!(check_ipc_message(&message), Ok(()));
        assert_roundtrip(message);
    }
    let messages = [
        ipc::supervisor_to_control::Msg::Attached(ipc::Attached {
            protocol_version: 1,
            pid: 123,
            start_ticks: 456,
            sj_journal_id: "sj".into(),
            last_sj_seq: 8,
            acked_sj_seq: 7,
            received: vec![ipc::ReceivedInput {
                command_id: "command".into(),
                dispatch_attempt: 3,
                state: "received".into(),
            }],
            ipc_capabilities: vec!["compact_v1".into()],
        }),
        ipc::supervisor_to_control::Msg::CliStarted(ipc::CliStarted {
            pid: 124,
            start_ticks: 457,
            native_conversation_id: "native".into(),
        }),
        ipc::supervisor_to_control::Msg::DeliverAck(ipc::DeliverAck {
            command_id: "command".into(),
            dispatch_attempt: 3,
            result: "accepted_for_gate".into(),
        }),
        ipc::supervisor_to_control::Msg::SjBatch(ipc::SjBatch {
            journal_id: "sj".into(),
            records: record_batch("delta".into()).records,
        }),
        ipc::supervisor_to_control::Msg::Exited(ipc::Exited {
            reason: "normal_exit".into(),
        }),
    ];
    for (index, msg) in messages.into_iter().enumerate() {
        let message = ipc::SupervisorToControl { msg: Some(msg) };
        assert_eq!(message.encode_to_vec()[0], ((index + 1) << 3 | 2) as u8);
        assert_eq!(check_ipc_message(&message), Ok(()));
        assert_roundtrip(message);
    }
    let mut deliver = ipc::Deliver {
        command: Some(deliver_input("x".repeat(IPC_MAX_MESSAGE_BYTES - 1000))),
        ..Default::default()
    };
    let padding = IPC_MAX_MESSAGE_BYTES - deliver.encoded_len();
    let Some(command::Kind::DeliverInput(input)) = &mut deliver.command.as_mut().unwrap().kind
    else {
        unreachable!()
    };
    let Some(content_block::Block::Text(text)) = &mut input.content[0].block else {
        unreachable!()
    };
    text.text.push_str(&"x".repeat(padding));
    assert_eq!(deliver.encoded_len(), 1_048_576);
    assert_eq!(check_ipc_message(&deliver), Ok(()));
    assert_roundtrip(deliver.clone());
    let envelope = ipc::ControlToSupervisor {
        msg: Some(ipc::control_to_supervisor::Msg::Deliver(deliver.clone())),
    };
    assert_eq!(
        check_ipc_message(&envelope),
        Err(LimitError::Message {
            actual: envelope.encoded_len()
        })
    );
    let Some(command::Kind::DeliverInput(input)) = &mut deliver.command.as_mut().unwrap().kind
    else {
        unreachable!()
    };
    let Some(content_block::Block::Text(text)) = &mut input.content[0].block else {
        unreachable!()
    };
    text.text.push('x');
    assert_eq!(deliver.encoded_len(), 1_048_577);
    assert_eq!(
        check_ipc_message(&deliver),
        Err(LimitError::Message { actual: 1_048_577 })
    );
}

#[test]
fn block_and_deliver_payloads_are_redacted_in_debug() {
    use canterlot_proto::worker::{ipc, v1::BlockFinal};
    let marker = "PRIVATE_é_PAYLOAD";
    let delta = BlockDelta {
        append: marker.into(),
        ..Default::default()
    };
    let final_block = BlockFinal {
        text: marker.into(),
        ..Default::default()
    };
    let deliver = ipc::Deliver {
        command: Some(deliver_input(marker.into())),
        ..Default::default()
    };
    assert_eq!(
        format!("{delta:?}"),
        format!("BlockDelta {{ append_bytes: {} }}", marker.len())
    );
    assert_eq!(
        format!("{final_block:?}"),
        format!("BlockFinal {{ text_bytes: {} }}", marker.len())
    );
    assert_eq!(
        format!("{deliver:?}"),
        format!(
            "Deliver {{ command_bytes: {}, text_bytes: {} }}",
            deliver.command.as_ref().unwrap().encoded_len(),
            marker.len()
        )
    );
    for debug in [
        format!("{delta:?}"),
        format!("{final_block:?}"),
        format!("{deliver:?}"),
    ] {
        assert!(!debug.contains(marker));
        assert!(debug.contains(&marker.len().to_string()));
        assert!(debug.contains("bytes"));
    }
    for body in [
        record_body::Body::BlockDelta(delta),
        record_body::Body::BlockFinal(final_block),
    ] {
        let batch = JournalRecords {
            journal_id: "sj".into(),
            records: vec![JournalRecord {
                seq: 1,
                body: Some(RecordBody { body: Some(body) }),
            }],
        };
        assert!(!format!("{batch:?}").contains(marker));
        let envelope = ipc::SupervisorToControl {
            msg: Some(ipc::supervisor_to_control::Msg::SjBatch(ipc::SjBatch {
                journal_id: batch.journal_id,
                records: batch.records,
            })),
        };
        assert!(!format!("{envelope:?}").contains(marker));
    }
    let envelope = ipc::ControlToSupervisor {
        msg: Some(ipc::control_to_supervisor::Msg::Deliver(deliver)),
    };
    assert!(!format!("{envelope:?}").contains(marker));
}

#[test]
fn reconcile_report_roundtrip() {
    use canterlot_proto::worker::v1::{
        Accepted, ControlUp, ExecutionObservation, ReconcileReport, control_up,
    };
    let report = ReconcileReport {
        executions: vec![ExecutionObservation {
            execution_id: "execution".into(),
            generation: 3,
            state: "running".into(),
            outcome: "normal_exit".into(),
            supervisor_attached: true,
            sj_journal_id: "sj".into(),
        }],
    };
    assert_roundtrip(report.clone());
    let message = ControlUp {
        msg: Some(control_up::Msg::ReconcileReport(report)),
    };
    assert_eq!(message.encode_to_vec()[0], 0x22);
    assert_roundtrip(message);
    assert_roundtrip(Accepted {
        restore_generation: "generation".into(),
        committed: vec![],
        capabilities: vec!["exec_v1".into()],
        hub_version: "1.2.3".into(),
        data_incarnation: None,
    });
    let empty = Accepted::decode([].as_slice()).unwrap();
    assert!(empty.capabilities.is_empty());
    // Хаб старше поля его не шлёт: пустая строка значит «версия неизвестна».
    assert!(empty.hub_version.is_empty());
}

#[test]
fn ownership_roundtrip() {
    use canterlot_proto::worker::ipc::{Ownership, OwnershipPhase};
    assert_roundtrip(Ownership {
        execution_id: "execution".into(),
        generation: 3,
        conversation_id: "conversation".into(),
        boot_id: "boot".into(),
        exec_dir: "/tmp/execution".into(),
        supervisor_pid: 123,
        supervisor_start_ticks: 456,
        cli_pid: 124,
        cli_start_ticks: 457,
        ipc_socket: "/tmp/execution/ipc.sock".into(),
        secret_sha256: vec![42; 32],
        sj_journal_id: "sj".into(),
        ipc_protocol_version: 1,
        phase: OwnershipPhase::Attached as i32,
        released_reason: "normal_exit".into(),
        reclaimed_cj_seq: 7,
        native_conversation_id: "019a1b10-0000-7000-8000-000000000008".into(),
        go_binding: None,
        go_native_binding: None,
    });
    for (number, name) in ["UNSPECIFIED", "SPAWNING", "ATTACHED", "RELEASED"]
        .into_iter()
        .enumerate()
    {
        assert_eq!(
            OwnershipPhase::try_from(number as i32)
                .unwrap()
                .as_str_name(),
            format!("OWNERSHIP_PHASE_{name}")
        );
    }
}

#[test]
fn ipc_authentication_debug_redacts_secret_and_verifier() {
    use canterlot_proto::worker::ipc::{Attach, Ownership};
    let secret = b"PRIVATE_IPC_SECRET".to_vec();
    let attach = Attach {
        secret: secret.clone(),
        ..Default::default()
    };
    let ownership = Ownership {
        secret_sha256: secret.clone(),
        ..Default::default()
    };
    for debug in [format!("{attach:?}"), format!("{ownership:?}")] {
        assert!(!debug.contains("PRIVATE_IPC_SECRET"));
        assert!(!debug.contains(&format!("{secret:?}")));
        assert!(debug.contains(&secret.len().to_string()));
    }
}

#[test]
fn pilot_records_roundtrip() {
    use canterlot_proto::worker::v1::*;
    let observation = LimitObservation {
        provider: "claude".into(),
        window: LimitWindow::FiveHour as i32,
        used_permille: 954,
        resets_at_ms: 123456,
        observed_machine_ms: 123000,
        ..Default::default()
    };
    for (tag, body) in [
        (23, record_body::Body::LimitObserved(observation.clone())),
        (
            24,
            record_body::Body::LimitReached(LimitReached {
                execution_id: "execution".into(),
                provider: "claude".into(),
                window: LimitWindow::Weekly as i32,
                resets_at_ms: 456789,
                input_command_id: "input".into(),
                account: "b-opencode".into(),
                model: "opencode/deepseek-v4.1-flash-free".into(),
            }),
        ),
        (
            25,
            record_body::Body::AttachmentReady(AttachmentReady {
                command_id: "command".into(),
                dispatch_attempt: 2,
                attachment_id: "attachment".into(),
            }),
        ),
        (
            26,
            record_body::Body::AttachmentFailed(AttachmentFailed {
                command_id: "command".into(),
                dispatch_attempt: 3,
                attachment_id: "attachment".into(),
                reason: "hub_unreachable".into(),
                retryable: true,
            }),
        ),
    ] {
        let record = RecordBody { body: Some(body) };
        assert_eq!(
            &record.encode_to_vec()[..2],
            &[((tag << 3 | 2) & 127) as u8 | 128, 1]
        );
        assert_roundtrip(record);
    }
    // Поле 47: ключ oneof — два байта varint (378), поэтому проверка отдельная.
    let credential = ProviderCredential {
        provider: "claude".into(),
        expires_at_ms: 1_797_000_000_000,
        observed_machine_ms: 123000,
    };
    let record = RecordBody {
        body: Some(record_body::Body::ProviderCredential(credential.clone())),
    };
    assert_eq!(&record.encode_to_vec()[..2], &[0xFA, 0x02]);
    assert_roundtrip(record);
    let credits = ProviderCredits {
        provider: "codex".into(),
        observed_machine_ms: 1_700_000_000_000,
        resets_known: true,
        reset_count: 2,
        resets: vec![ResetCredit {
            title: "Full reset (Weekly + 5 hr)".into(),
            expires_at_ms: 1_797_000_000_000,
            granted_at_ms: 1_796_000_000_000,
        }],
    };
    let report = MachineReport {
        worker_version: "0.1.0".into(),
        allowed_roots: vec!["/tmp/w".into()],
        harnesses: vec![HarnessInfo {
            harness: "claude_code".into(),
            provider: "claude".into(),
            title: "Клод".into(),
            images: true,
            settings_midsession: true,
            settings_midsession_effort: Some(true),
            permission_modes: vec!["bypass".into()],
            models: vec![ModelInfo {
                id: "model".into(),
                title: "Модель".into(),
                efforts: vec!["high".into()],
                images: Some(true),
                context_window: Some(1_048_576),
                free: Some(true),
            }],
            ..Default::default()
        }],
        max_attachment_bytes: 104_857_600,
        max_attachments_per_input: 10,
        containment: "process_group".into(),
        os: "Debian 13 · 6.12".into(),
        home_dir: "/home/owner".into(),
        worktree_root: "/data/worktrees".into(),
        memory_work_roots: vec!["/h/work".into()],
        jobs_max_running: 4,
        missing_clis: vec![MissingCli {
            harness: "codex".into(),
            title: "Codex".into(),
            error: "npm install: exit status: 1".into(),
        }],

        go_declarations: None,
        go_native_catalog: None,
    };
    let metrics = MachineMetrics {
        machine_time_ms: 123456,
        cpu_cores: 8,
        cpu_permille: 125,
        mem_total_bytes: 16000,
        mem_available_bytes: 8000,
        disks: vec![DiskUsage {
            label: "data".into(),
            total_bytes: 10000,
            free_bytes: 5000,
        }],
        load1_centi: 123,
        load5_centi: 45,
        load15_centi: 67,
        executions: vec![ExecutionProcess {
            execution_id: "execution".into(),
            alive: true,
            cpu_permille: 80,
            rss_bytes: 1000,
            descendants: Some(2),
            cpu_valid: Some(true),
            cli_alive: Some(true),
        }],
    };
    let limits = LimitsReport {
        observations: vec![observation],
        absent: vec![canterlot_proto::worker::v1::LimitAbsence {
            provider: "claude".into(),
            window: LimitWindow::FiveHour as i32,
            observed_machine_ms: 1_700_000_000_000,
            account: "b-opencode".into(),
        }],
        credentials: vec![credential],
        provider_credits: vec![credits],
        plans: vec![canterlot_proto::worker::v1::ProviderPlan {
            provider: "claude".into(),
            account: "b-opencode".into(),
            plan: "Claude Max 20x".into(),
            observed_machine_ms: 1_700_000_000_000,
        }],
    };
    assert_roundtrip(report.clone());
    assert_roundtrip(metrics.clone());
    assert_roundtrip(limits.clone());
    for (tag, msg) in [
        (5, control_up::Msg::MachineReport(report)),
        (6, control_up::Msg::MachineMetrics(metrics)),
        (7, control_up::Msg::LimitsReport(limits)),
    ] {
        let message = ControlUp { msg: Some(msg) };
        assert_eq!(message.encode_to_vec()[0], tag << 3 | 2);
        assert_roundtrip(message);
    }
    let poll = PollLimits {
        provider: "codex".into(),
        owner_refresh: true,
        account: "b-opencode".into(),
    };
    assert_roundtrip(poll.clone());
    let message = ControlDown {
        msg: Some(control_down::Msg::PollLimits(poll)),
    };
    assert_eq!(message.encode_to_vec()[0], 5 << 3 | 2);
    assert_roundtrip(message);
    assert_roundtrip(FetchAttachmentRequest {
        attachment_id: "attachment".into(),
        offset: 131072,
    });
    for (number, name) in [
        (0, "LIMIT_WINDOW_UNSPECIFIED"),
        (1, "LIMIT_WINDOW_FIVE_HOUR"),
        (2, "LIMIT_WINDOW_WEEKLY"),
        (3, "LIMIT_WINDOW_MONTHLY"),
        (4, "LIMIT_WINDOW_WEEKLY_FABLE"),
    ] {
        assert_eq!(LimitWindow::try_from(number).unwrap().as_str_name(), name);
    }
}

#[test]
fn attachment_chunk_and_refs_fit_message_limits() {
    use canterlot_proto::{limits::*, worker::v1::*};
    assert_eq!(MAX_ATTACHMENT_BYTES, 104_857_600);
    assert_eq!(MAX_ATTACHMENTS_PER_INPUT, 10);
    assert_eq!(MAX_ATTACHMENT_NAME_BYTES, 255);
    assert_eq!(MAX_METRICS_EXECUTIONS, 256);
    let chunk = AttachmentChunk {
        offset: 131072,
        data: vec![42; MAX_FILE_CHUNK_BYTES],
        last: true,
    };
    assert!(chunk.encoded_len() <= MAX_MESSAGE_BYTES);
    assert_roundtrip(chunk);
    let mut command = deliver_input("é".repeat(MAX_INPUT_TEXT_BYTES / 2));
    let Some(command::Kind::DeliverInput(input)) = &mut command.kind else {
        unreachable!()
    };
    input
        .content
        .extend((0..MAX_ATTACHMENTS_PER_INPUT).map(|_| ContentBlock {
            block: Some(content_block::Block::Attachment(AttachmentRef {
                attachment_id: "019a1b10-0000-7000-8000-000000000001".into(),
                name: "x".repeat(MAX_ATTACHMENT_NAME_BYTES),
                mime: "application/octet-stream".into(),
                size: MAX_ATTACHMENT_BYTES,
                sha256: "a".repeat(64),
                image: false,
            })),
        }));
    input.settings = Some(SettingsOverride {
        model: "model".into(),
        effort: "high".into(),
        permission_mode: "bypass".into(),
        instructions: None,
    });
    assert_eq!(check_deliver_input(&command), Ok(()));
    assert_roundtrip(command);
}

#[test]
fn pilot_payloads_are_redacted_in_debug() {
    use canterlot_proto::worker::{ipc, v1::*};
    let marker = "PRIVATE_PILOT_MARKER_123";
    let attachment = AttachmentRef {
        attachment_id: marker.into(),
        name: marker.into(),
        mime: marker.into(),
        size: 987654,
        sha256: marker.into(),
        image: true,
    };
    let chunk = AttachmentChunk {
        data: marker.as_bytes().to_vec(),
        ..Default::default()
    };
    let file = ipc::LocalFile {
        path: marker.into(),
        name: marker.into(),
        mime: marker.into(),
        size: 987654,
        image: true,
    };
    for debug in [
        format!("{attachment:?}"),
        format!("{chunk:?}"),
        format!("{file:?}"),
    ] {
        assert!(!debug.contains(marker));
        assert!(debug.contains("987654") || debug.contains(&marker.len().to_string()));
    }
    let deliver = ipc::Deliver {
        command: None,
        files: vec![file],
    };
    assert_roundtrip(deliver.clone());
    assert!(!format!("{deliver:?}").contains(marker));
    for debug in [
        format!(
            "{:?}",
            BlockStarted {
                summary: marker.into(),
                tool_name: marker.into(),
                agent: marker.into(),
                model: marker.into(),
                ..Default::default()
            }
        ),
        format!(
            "{:?}",
            BlockFinal {
                summary: marker.into(),
                text: marker.into(),
                ..Default::default()
            }
        ),
        format!(
            "{:?}",
            PhaseChanged {
                summary: marker.into(),
                tool_name: marker.into(),
                ..Default::default()
            }
        ),
    ] {
        assert!(!debug.contains(marker));
    }
}

#[test]
fn resolved_fork_cut_is_an_optional_field_12() {
    use canterlot_proto::worker::v1::{ForkCut, ResolvedForkCut, RunFinished};
    #[derive(Clone, PartialEq, Message)]
    struct OldRunFinished {
        #[prost(string, tag = "1")]
        execution_id: String,
        #[prost(string, tag = "2")]
        input_command_id: String,
    }
    let empty = RunFinished {
        resolved_fork_cut: Some(ResolvedForkCut::default()),
        ..Default::default()
    };
    assert_eq!(empty.encode_to_vec(), [0x62, 0x00], "field 12, length 0");
    let full = RunFinished {
        execution_id: "execution".into(),
        input_command_id: "input".into(),
        resolved_fork_cut: Some(ResolvedForkCut {
            cut: Some(ForkCut {
                harness: "opencode".into(),
                execution_id: "execution".into(),
                native_session_id: "native".into(),
                cut: "cut".into(),
            }),
            dispatch_attempt: 3,
        }),
        ..Default::default()
    };
    assert_eq!(
        OldRunFinished::decode(full.encode_to_vec().as_slice()).unwrap(),
        OldRunFinished {
            execution_id: "execution".into(),
            input_command_id: "input".into(),
        },
        "an old decoder skips the late binding"
    );
    assert_roundtrip(full);
}

#[test]
fn n_minus_one_decoders_skip_new_fields() {
    use canterlot_proto::worker::v1::*;
    #[derive(Clone, PartialEq, Message)]
    struct OldRunFinished {
        #[prost(string, tag = "1")]
        execution_id: String,
        #[prost(string, tag = "2")]
        input_command_id: String,
    }
    #[derive(Clone, PartialEq, Message)]
    struct OldBlockStarted {
        #[prost(string, tag = "1")]
        block_id: String,
        #[prost(uint64, tag = "2")]
        rev: u64,
        #[prost(string, tag = "3")]
        kind: String,
        #[prost(string, tag = "4")]
        input_command_id: String,
        #[prost(string, tag = "5")]
        parent_block_id: String,
    }
    #[derive(Clone, PartialEq, Message)]
    struct OldStartExecution {
        #[prost(string, tag = "1")]
        conversation_id: String,
        #[prost(string, tag = "2")]
        harness: String,
        #[prost(string, tag = "3")]
        workdir: String,
        #[prost(string, tag = "4")]
        native_conversation_id: String,
    }
    let old = OldRunFinished {
        execution_id: "execution".into(),
        input_command_id: "input".into(),
    };
    let new = RunFinished {
        adopted: false,
        execution_id: old.execution_id.clone(),
        input_command_id: old.input_command_id.clone(),
        usage: vec![ModelUsage {
            model: "model".into(),
            agent: "main".into(),
            input_tokens: 100,
            output_tokens: 30,
            cache_read_tokens: 10,
            cache_write_tokens: 5,
            cost_micro_usd: Some(620_000),
            cost_source: CostSource::Cli as i32,
        }],
        context_tokens: 1000,
        context_window_tokens: 200000,
        duration_ms: 1234,
        machine_time_ms: 123456,
        git: None,
        end: canterlot_proto::worker::v1::RunEnd::Completed as i32,
        error_category: "overloaded".into(),
        resolved_fork_cut: None,
    };
    assert_eq!(
        OldRunFinished::decode(new.encode_to_vec().as_slice()).unwrap(),
        old
    );
    assert_roundtrip(new);
    let old = OldBlockStarted {
        block_id: "block".into(),
        rev: 2,
        kind: "tool".into(),
        input_command_id: "input".into(),
        parent_block_id: "parent".into(),
    };
    let new = BlockStarted {
        block_id: old.block_id.clone(),
        rev: old.rev,
        kind: old.kind.clone(),
        input_command_id: old.input_command_id.clone(),
        parent_block_id: old.parent_block_id.clone(),
        agent: "main".into(),
        model: "model".into(),
        tool_name: "shell".into(),
        summary: "Проверка".into(),
        approved_by: String::new(),
        main_assistant_text: false,
        inline_suggestion_revision: 0,
    };
    assert_eq!(
        OldBlockStarted::decode(new.encode_to_vec().as_slice()).unwrap(),
        old
    );
    assert_roundtrip(new);
    let old = OldStartExecution {
        conversation_id: "conversation".into(),
        harness: "codex".into(),
        workdir: "/tmp/w".into(),
        native_conversation_id: "native".into(),
    };
    let new = StartExecution {
        conversation_id: old.conversation_id.clone(),
        harness: old.harness.clone(),
        workdir: old.workdir.clone(),
        native_conversation_id: old.native_conversation_id.clone(),
        model: "model".into(),
        effort: "high".into(),
        permission_mode: "bypass".into(),
        instructions: None,
        capabilities: vec!["pilot_v1".into()],
        worktree: None,
        isolate_mcp: false,
        prompt_suggestions: true,
        fork_from_native: String::new(),
        canterlot_mcp: String::new(),
        disable_claude_auto_memory: true,
        remote: true,
        delegate_mcp: None,
        fork_recipe: Some(ForkRecipe {
            harness: "claude_code".into(),
            native_session_id: "source".into(),
            cut: "cut".into(),
        }),
        fork_at: true,
        inline_suggestion_revision: 0,
        multiple_choice_root: false,
    };
    assert_eq!(
        OldStartExecution::decode(new.encode_to_vec().as_slice()).unwrap(),
        old
    );
    assert_roundtrip(new);
    #[derive(Clone, PartialEq, Message)]
    struct OldInputAccepted {
        #[prost(string, tag = "1")]
        command_id: String,
        #[prost(uint32, tag = "2")]
        dispatch_attempt: u32,
        #[prost(uint64, tag = "3")]
        machine_time_ms: u64,
    }
    let old = OldInputAccepted {
        command_id: "command".into(),
        dispatch_attempt: 3,
        machine_time_ms: 1002,
    };
    let new = InputAccepted {
        command_id: old.command_id.clone(),
        dispatch_attempt: old.dispatch_attempt,
        machine_time_ms: old.machine_time_ms,
        fork_cut: Some(ForkCut {
            harness: "claude_code".into(),
            execution_id: "execution".into(),
            native_session_id: "native".into(),
            cut: "cut".into(),
        }),
    };
    assert_eq!(
        OldInputAccepted::decode(new.encode_to_vec().as_slice()).unwrap(),
        old
    );
    assert_roundtrip(new);
    #[derive(Clone, PartialEq, Message)]
    struct OldModelInfo {
        #[prost(string, tag = "1")]
        id: String,
        #[prost(string, tag = "2")]
        title: String,
        #[prost(string, repeated, tag = "3")]
        efforts: Vec<String>,
        #[prost(bool, optional, tag = "4")]
        images: Option<bool>,
        #[prost(uint64, optional, tag = "5")]
        context_window: Option<u64>,
    }
    let old = OldModelInfo {
        id: "openrouter/vendor/zero:free".into(),
        title: "Zero".into(),
        efforts: vec!["default".into()],
        images: Some(false),
        context_window: Some(32_000),
    };
    let new = ModelInfo {
        id: old.id.clone(),
        title: old.title.clone(),
        efforts: old.efforts.clone(),
        images: old.images,
        context_window: old.context_window,
        free: Some(true),
    };
    assert_eq!(
        OldModelInfo::decode(new.encode_to_vec().as_slice()).unwrap(),
        old
    );
    // Старый воркер поля не шлёт: это «неизвестно», а не «платная».
    assert_eq!(
        ModelInfo::decode(old.encode_to_vec().as_slice())
            .unwrap()
            .free,
        None
    );
    assert_roundtrip(new);
}

#[test]
fn provider_table_maps_harnesses() {
    use canterlot_proto::harness::*;
    assert_eq!(provider_of("synthetic-codex"), Some("codex"));
    assert_eq!(provider_of("unknown"), None);
    assert_eq!(
        harnesses_of("claude"),
        ["claude_code", "synthetic", "synthetic-exit-on-interrupt"]
    );
    assert_eq!(harnesses_of("codex"), ["codex", "synthetic-codex"]);
    assert_eq!(provider_of("opencode"), Some("opencode"));
    assert_eq!(harnesses_of("opencode"), ["opencode", "synthetic-opencode"]);
    assert!(harnesses_of("unknown").is_empty());
    for &(harness, provider) in HARNESS_PROVIDERS {
        assert_eq!(provider_of(harness), Some(provider));
    }
}

#[test]
fn harness_info_cli_versions_roundtrip_and_old_worker_is_empty() {
    use canterlot_proto::worker::v1::*;
    let harness = HarnessInfo {
        harness: "codex".into(),
        installed_version: "0.164.0".into(),
        latest_version: "0.167.0".into(),
        min_version: "0.164.0".into(),
        update_command: "npm i -g @openai/codex@latest".into(),
        ..Default::default()
    };
    assert_roundtrip(harness.clone());
    // Пустые поля добавляют ноль байт: старый воркер шлёт прежние провода.
    let mut old = harness;
    old.installed_version.clear();
    old.latest_version.clear();
    old.min_version.clear();
    old.update_command.clear();
    let old_encoded = old.encode_to_vec();
    let bare = HarnessInfo {
        harness: "codex".into(),
        ..Default::default()
    };
    assert_eq!(old_encoded, bare.encode_to_vec());
}

#[test]
fn harness_info_catalog_roundtrip_and_old_worker_sends_no_bytes() {
    use canterlot_proto::worker::v1::*;
    let harness = HarnessInfo {
        harness: "claude_code".into(),
        catalog: vec![
            CatalogEntry {
                name: "review".into(),
                description: "Review changes".into(),
                kind: "command".into(),
                argument_hint: "[file]".into(),
            },
            CatalogEntry {
                name: "brainstorming".into(),
                description: "Think first".into(),
                kind: "skill".into(),
                argument_hint: String::new(),
            },
        ],
        ..Default::default()
    };
    assert_roundtrip(harness.clone());
    // Пустой каталог добавляет ноль байт: формат старых сторон не меняется.
    let mut old = harness;
    old.catalog.clear();
    let bare = HarnessInfo {
        harness: "claude_code".into(),
        ..Default::default()
    };
    assert_eq!(old.encode_to_vec(), bare.encode_to_vec());
}

#[test]
fn start_execution_capabilities_machine_report_os_and_limits_snapshot_roundtrip() {
    use canterlot_proto::worker::{ipc, v1::*};
    let start = StartExecution {
        capabilities: vec!["pilot_v1".into()],
        ..Default::default()
    };
    assert_eq!(start.encode_to_vec(), b"\x4a\x08pilot_v1");
    assert_roundtrip(start);
    let report = MachineReport {
        os: "Debian 13 · 6.12".into(),
        ..Default::default()
    };
    assert_eq!(report.encode_to_vec()[0], 8 << 3 | 2);
    assert_roundtrip(report);
    let report = MachineReport {
        home_dir: "/home/owner".into(),
        ..Default::default()
    };
    assert_eq!(report.encode_to_vec()[0], 9 << 3 | 2);
    assert_roundtrip(report);
    let suggest = SuggestWorkdirs {
        request_id: "request".into(),
        path: "/home/owner/private-name".into(),
    };
    assert_roundtrip(suggest.clone());
    assert!(!format!("{suggest:?}").contains("private-name"));
    let message = ControlDown {
        msg: Some(control_down::Msg::SuggestWorkdirs(suggest)),
    };
    assert_eq!(message.encode_to_vec()[0], 7 << 3 | 2);
    assert_roundtrip(message);
    let suggestions = WorkdirSuggestions {
        request_id: "request".into(),
        directories: vec!["/home/owner/private-name".into()],
    };
    assert_roundtrip(suggestions.clone());
    assert!(!format!("{suggestions:?}").contains("private-name"));
    let message = ControlUp {
        msg: Some(control_up::Msg::WorkdirSuggestions(suggestions)),
    };
    assert_eq!(message.encode_to_vec()[0], 8 << 3 | 2);
    assert_roundtrip(message);
    let read = ReadOwnerInstructions {
        request_id: "request".into(),
        kind: "memory_file".into(),
        project: "secret-project".into(),
        name: "MEMORY.md".into(),
    };
    assert_roundtrip(read.clone());
    assert!(!format!("{read:?}").contains("secret-project"));
    let message = ControlDown {
        msg: Some(control_down::Msg::ReadOwner(read)),
    };
    assert_eq!(message.encode_to_vec()[0], 8 << 3 | 2);
    assert_roundtrip(message);
    let file = OwnerInstructionsFile {
        request_id: "request".into(),
        kind: "claude_user".into(),
        path: "/home/owner/.claude/CLAUDE.md".into(),
        content: "private-name".into(),
        ..Default::default()
    };
    assert_roundtrip(file.clone());
    assert!(!format!("{file:?}").contains("private-name"));
    let message = ControlUp {
        msg: Some(control_up::Msg::OwnerFile(file)),
    };
    assert_eq!(message.encode_to_vec()[0], 10 << 3 | 2);
    assert_roundtrip(message);
    let overview = OwnerInstructionsOverview {
        request_id: "request".into(),
        ..Default::default()
    };
    assert_roundtrip(overview.clone());
    let message = ControlUp {
        msg: Some(control_up::Msg::OwnerOverview(overview)),
    };
    assert_eq!(message.encode_to_vec()[0], 9 << 3 | 2);
    assert_roundtrip(message);
    let snapshot = LimitsSnapshot {
        provider: "claude".into(),
        current: vec![LimitObservation {
            provider: "claude".into(),
            window: LimitWindow::Weekly as i32,
            used_permille: 954,
            resets_at_ms: 123456,
            observed_machine_ms: 123000,
            account: "b-opencode".into(),
            ..Default::default()
        }],
        weekly_reserve_active: true,
        account: "b-opencode".into(),
    };
    assert_roundtrip(snapshot.clone());
    let message = ControlDown {
        msg: Some(control_down::Msg::LimitsSnapshot(snapshot)),
    };
    assert_eq!(message.encode_to_vec()[0], 6 << 3 | 2);
    assert_roundtrip(message);
    assert_roundtrip(ipc::StartCli {
        profile: "synthetic".into(),
        workdir: "/tmp/w".into(),
        native_conversation_id: "native".into(),
        model: "model".into(),
        effort: "high".into(),
        permission_mode: "bypass".into(),
        instructions: None,
        pilot_v1: true,
        todo_v1: true,
        compact_v1: true,
        background_v1: true,
        session_tools_v1: true,
        isolate_mcp: true,
        send_now_v1: true,
        prompt_suggestions: true,
        fork_from_native: String::new(),
        canterlot_mcp: String::new(),
        disable_claude_auto_memory: true,
        source_workdir: "/h/work/src".into(),
        mcp_servers_v1: true,
        fork_recipe: Some(ForkRecipe {
            harness: "claude_code".into(),
            native_session_id: "source".into(),
            cut: "cut".into(),
        }),
        fork_at_v1: true,
        inline_suggestion_revision: 7,
        multiple_choice_root: true,
    });
    assert_roundtrip(ipc::CompactRequest {
        command_id: "command".into(),
        dispatch_attempt: 2,
    });
    assert_roundtrip(PhaseChanged {
        execution_id: "execution".into(),
        phase: "executing_tool".into(),
        tool_name: "shell".into(),
        summary: "Проверка".into(),
        retry: None,
    });
    assert_roundtrip(PhaseChanged {
        execution_id: "execution".into(),
        phase: "generating".into(),
        summary: "retry 2/10".into(),
        retry: Some(RetryInfo {
            attempt: 2,
            max_retries: 10,
            delay_ms: 8000,
            http_status: 529,
            category: "overloaded".into(),
            no_response_waited_ms: 185_000,
        }),
        ..Default::default()
    });
    assert_roundtrip(BlockFinal {
        summary: "Готово".into(),
        ..Default::default()
    });
}

#[test]
fn opencode_login_messages_roundtrip_and_hide_the_url() {
    use canterlot_proto::worker::v1::*;
    let state = OpenCodeLoginState {
        request_id: "request".into(),
        state: "pending".into(),
        url: "https://opencode.ai/auth/device?user_code=AB12-CD34".into(),
        user_code: "AB12-CD34".into(),
        expires_at_ms: 1_797_000_000_000,
        account_label: String::new(),
        reason: String::new(),
    };
    let debug = format!("{state:?}");
    assert!(!debug.contains("opencode.ai"), "{debug}");
    assert!(!debug.contains("AB12-CD34"), "{debug}");
    assert!(debug.contains("url_bytes"), "{debug}");
    assert_roundtrip(state.clone());
    let message = ControlUp {
        msg: Some(control_up::Msg::OpencodeLogin(state)),
    };
    assert_eq!(&message.encode_to_vec()[..2], &[0xD2, 0x01]);
    assert_roundtrip(message);

    let start = ControlDown {
        msg: Some(control_down::Msg::RequestOpencodeLogin(
            RequestOpenCodeLogin {
                request_id: "request".into(),
            },
        )),
    };
    assert_eq!(&start.encode_to_vec()[..2], &[0xC2, 0x01]);
    assert_roundtrip(start);
    let cancel = ControlDown {
        msg: Some(control_down::Msg::CancelOpencodeLogin(
            CancelOpenCodeLogin {
                request_id: "request".into(),
            },
        )),
    };
    assert_eq!(&cancel.encode_to_vec()[..2], &[0xCA, 0x01]);
    assert_roundtrip(cancel);

    let harness = HarnessInfo {
        harness: "opencode".into(),
        auth_required: vec![ProviderAuthRequirement {
            provider: "opencode-go".into(),
            reason: "sso_required".into(),
        }],
        ..Default::default()
    };
    assert_roundtrip(harness.clone());
    let message = ControlUp {
        msg: Some(control_up::Msg::MachineReport(MachineReport {
            harnesses: vec![harness],
            ..Default::default()
        })),
    };
    assert!(message.encoded_len() > 0);
    let empty = HarnessInfo {
        harness: "opencode".into(),
        ..Default::default()
    };
    assert_eq!(empty.auth_required.len(), 0);
}

#[test]
fn session_catalog_messages_roundtrip_and_hide_names_and_ids() {
    use canterlot_proto::worker::v1::*;
    let canary_name = "canary-skill-name";
    let canary_selection = "11111111-1111-4111-8111-111111111111";
    let canary_snapshot = "22222222-2222-4222-8222-222222222222";
    let canary_harness = "canary-harness-value";
    let request = RequestSessionCatalog {
        request_id: "33333333-3333-4333-8333-333333333333".into(),
        conversation_id: "44444444-4444-4444-8444-444444444444".into(),
        execution_id: "55555555-5555-4555-8555-555555555555".into(),
        execution_generation: 7,
        harness: canary_harness.into(),
    };
    let down = ControlDown {
        msg: Some(control_down::Msg::RequestSessionCatalog(request.clone())),
    };
    assert_eq!(&down.encode_to_vec()[..2], &[0xD2, 0x01]);
    assert_roundtrip(down.clone());
    let reply = SessionCatalogReply {
        request: Some(request),
        status: SessionCatalogStatus::Ready as i32,
        snapshot_id: canary_snapshot.into(),
        entries: vec![SessionCatalogEntry {
            selection_id: canary_selection.into(),
            kind: SessionCatalogEntryKind::CodexProjectSkill as i32,
            name: canary_name.into(),
        }],
    };
    for debug in [
        format!("{reply:?}"),
        format!("{:?}", reply.entries[0]),
        format!("{:?}", reply.request.as_ref().expect("request")),
        format!("{down:?}"),
        format!(
            "{:?}",
            ControlUp {
                msg: Some(control_up::Msg::SessionCatalog(reply.clone())),
            }
        ),
    ] {
        assert!(!debug.contains(canary_name), "{debug}");
        assert!(!debug.contains(canary_selection), "{debug}");
        assert!(!debug.contains(canary_snapshot), "{debug}");
        assert!(!debug.contains(canary_harness), "{debug}");
    }
    let up = ControlUp {
        msg: Some(control_up::Msg::SessionCatalog(reply)),
    };
    assert_eq!(&up.encode_to_vec()[..2], &[0xDA, 0x01]);
    assert_roundtrip(up);
    // IPC arms carry the same request/reply types.
    let ipc_down = canterlot_proto::worker::ipc::ControlToSupervisor {
        msg: Some(
            canterlot_proto::worker::ipc::control_to_supervisor::Msg::RequestSessionCatalog(
                RequestSessionCatalog {
                    request_id: "33333333-3333-4333-8333-333333333333".into(),
                    conversation_id: "44444444-4444-4444-8444-444444444444".into(),
                    execution_id: "55555555-5555-4555-8555-555555555555".into(),
                    execution_generation: 7,
                    harness: "opencode".into(),
                },
            ),
        ),
    };
    assert_eq!(&ipc_down.encode_to_vec()[..2], &[0x92, 0x01]);
    assert_roundtrip(ipc_down);
    let opencode_reply = SessionCatalogReply {
        request: Some(RequestSessionCatalog {
            request_id: "33333333-3333-4333-8333-333333333333".into(),
            conversation_id: "44444444-4444-4444-8444-444444444444".into(),
            execution_id: "55555555-5555-4555-8555-555555555555".into(),
            execution_generation: 7,
            harness: "opencode".into(),
        }),
        status: SessionCatalogStatus::Ready as i32,
        snapshot_id: "66666666-6666-4666-8666-666666666666".into(),
        entries: vec![SessionCatalogEntry {
            selection_id: "77777777-7777-4777-8777-777777777777".into(),
            kind: SessionCatalogEntryKind::OpencodeProjectSkill as i32,
            name: "review".into(),
        }],
    };
    assert_eq!(SessionCatalogEntryKind::OpencodeProjectSkill as i32, 3);
    let encoded = ControlUp {
        msg: Some(control_up::Msg::SessionCatalog(opencode_reply)),
    };
    assert_roundtrip(encoded);
}

#[test]
fn hello_and_heartbeat_carry_machine_time_and_old_decoders_skip_it() {
    use canterlot_proto::worker::v1::Heartbeat;
    #[derive(Clone, PartialEq, Message)]
    struct OldHello {
        #[prost(string, tag = "1")]
        installation_id: String,
        #[prost(string, tag = "2")]
        machine_id: String,
        #[prost(string, tag = "3")]
        restore_generation: String,
        #[prost(uint32, tag = "4")]
        protocol_version: u32,
        #[prost(string, repeated, tag = "5")]
        required_capabilities: Vec<String>,
        #[prost(string, repeated, tag = "6")]
        optional_capabilities: Vec<String>,
        #[prost(string, tag = "7")]
        connection_id: String,
        #[prost(string, tag = "8")]
        cj_journal_id: String,
        #[prost(message, repeated, tag = "9")]
        cursors: Vec<JournalCursor>,
        #[prost(string, tag = "10")]
        boot_id: String,
        #[prost(enumeration = "StreamKind", tag = "11")]
        stream_kind: i32,
    }
    #[derive(Clone, PartialEq, Message)]
    struct OldHeartbeat {
        #[prost(uint64, tag = "1")]
        seq: u64,
    }
    for stream_kind in [StreamKind::Control, StreamKind::Data] {
        let old = OldHello {
            installation_id: "installation".into(),
            machine_id: "machine".into(),
            restore_generation: "restore".into(),
            protocol_version: 1,
            required_capabilities: vec!["journal_v1".into()],
            optional_capabilities: vec!["pilot_v1".into()],
            connection_id: "connection".into(),
            cj_journal_id: "cj".into(),
            cursors: vec![JournalCursor {
                journal_id: "sj".into(),
                first_stored_seq: 1,
                last_seq: 3,
                acked_seq_known_to_worker: 2,
            }],
            boot_id: "boot".into(),
            stream_kind: stream_kind as i32,
        };
        let mut bytes = old.encode_to_vec();
        bytes.extend([0x60, 0x96, 0x01]);
        let hello = Hello::decode(bytes.as_slice()).unwrap();
        assert_eq!(hello.machine_time_ms, 150);
        assert_eq!(
            OldHello::decode(hello.encode_to_vec().as_slice()).unwrap(),
            old
        );
        assert_roundtrip(hello);
    }
    let heartbeat = Heartbeat {
        seq: 9,
        machine_time_ms: 150,
    };
    assert_eq!(heartbeat.encode_to_vec(), [8, 9, 16, 150, 1]);
    assert_eq!(
        OldHeartbeat::decode(heartbeat.encode_to_vec().as_slice()).unwrap(),
        OldHeartbeat { seq: 9 }
    );
    assert_eq!(
        Heartbeat::decode([8, 9].as_slice())
            .unwrap()
            .machine_time_ms,
        0
    );
    assert_roundtrip(heartbeat);
}

#[test]
fn media_messages_roundtrip_fit_limits_and_redact_bytes() {
    use canterlot_proto::{
        limits::{MAX_MEDIA_BYTES, MEDIA_MIMES, check_ipc_message},
        worker::{ipc, v1::*},
    };
    assert_eq!(MAX_MEDIA_BYTES, 20 * 1024 * 1024);
    assert_eq!(
        MEDIA_MIMES,
        ["image/png", "image/jpeg", "image/webp", "image/gif"]
    );
    let marker = b"PRIVATE_MEDIA_MARKER_123";
    let header = MediaChunk {
        part: Some(media_chunk::Part::Header(MediaHeader {
            media_id: "019a1b10-0000-7000-8000-000000000001".into(),
            execution_id: "019a1b10-0000-7000-8000-000000000002".into(),
            block_id: "019a1b10-0000-7000-8000-000000000003".into(),
            mime: "image/png".into(),
            size: MAX_MEDIA_BYTES,
            sha256: "a".repeat(64),
            ..Default::default()
        })),
    };
    let data = MediaChunk {
        part: Some(media_chunk::Part::Data(vec![7; MAX_FILE_CHUNK_BYTES])),
    };
    assert!(data.encoded_len() <= MAX_MESSAGE_BYTES);
    assert_roundtrip(header.clone());
    assert_roundtrip(data);
    assert_roundtrip(MediaStored {
        media_id: "m".into(),
    });
    let secret = MediaChunk {
        part: Some(media_chunk::Part::Data(marker.to_vec())),
    };
    let debug = format!("{secret:?}");
    assert!(!debug.contains("PRIVATE_MEDIA_MARKER"), "{debug}");
    assert!(debug.contains(&marker.len().to_string()));
    assert!(format!("{header:?}").contains("20971520"));
    let record = RecordBody {
        body: Some(record_body::Body::BlockMedia(BlockMedia {
            block_id: "b".into(),
            media_id: "m".into(),
            mime: "image/webp".into(),
            size: 42,
            sha256: "b".repeat(64),
            width: 640,
            height: 480,
        })),
    };
    assert_roundtrip(record.clone());
    // Декодер без поля 27 видит пустое тело, а не другое событие.
    #[derive(Clone, PartialEq, Message)]
    struct OldRecordBody {
        #[prost(message, optional, tag = "1")]
        command_stored: Option<canterlot_proto::worker::v1::CommandStored>,
    }
    assert_eq!(
        OldRecordBody::decode(record.encode_to_vec().as_slice()).unwrap(),
        OldRecordBody::default()
    );
    let upload = ipc::SupervisorToControl {
        msg: Some(ipc::supervisor_to_control::Msg::MediaUpload(
            ipc::MediaUpload {
                media_id: "m".into(),
                block_id: "b".into(),
                mime: "image/gif".into(),
                size: 9,
                sha256: "c".repeat(64),
            },
        )),
    };
    let result = ipc::ControlToSupervisor {
        msg: Some(ipc::control_to_supervisor::Msg::MediaResult(
            ipc::MediaResult {
                media_id: "m".into(),
                stored: false,
                reason: "conflict".into(),
            },
        )),
    };
    assert_eq!(check_ipc_message(&upload), Ok(()));
    assert_eq!(check_ipc_message(&result), Ok(()));
    assert_roundtrip(upload);
    assert_roundtrip(result);
}

#[test]
fn instructions_and_agent_call_messages_are_stable() {
    use canterlot_proto::{
        limits::{MAX_AGENT_CALL_BYTES, MAX_PRESET_TEXT_BYTES},
        worker::{ipc, v1::*},
    };
    assert_eq!(MAX_PRESET_TEXT_BYTES, 65_536);
    assert_eq!(MAX_AGENT_CALL_BYTES, 262_144);
    // Instructions: mode=1, text=2, preset_id=3, revision=4, title=5.
    let instructions = Instructions {
        mode: "preset".into(),
        text: "текст".into(),
        preset_id: "id".into(),
        revision: 2,
        title: "T".into(),
    };
    let bytes = instructions.encode_to_vec();
    assert_eq!(&bytes[..7], &[0x0a, 6, b'p', b'r', b'e', b's', b'e']);
    assert!(bytes.windows(2).any(|w| w == [0x2a, 1]));
    assert_roundtrip(instructions.clone());
    // StartExecution.instructions=10, SettingsOverride.instructions=4.
    let start = StartExecution {
        instructions: Some(instructions.clone()),
        ..Default::default()
    };
    assert!(start.encode_to_vec().contains(&0x52));
    assert_roundtrip(start);
    let settings = SettingsOverride {
        instructions: Some(instructions),
        ..Default::default()
    };
    assert!(settings.encode_to_vec().contains(&0x22));
    assert_roundtrip(settings);
    // AgentCallRequest 1..=5, AgentCallResponse 1..=3.
    let request = AgentCallRequest {
        execution_id: "execution".into(),
        generation: 3,
        call_id: "call".into(),
        tool: "canterlot_presets_list".into(),
        arguments_json: "{}".into(),
    };
    let bytes = request.encode_to_vec();
    assert_eq!(&bytes[..11], b"\x0a\x09execution");
    assert!(bytes.windows(2).any(|w| w == [0x1a, 4]));
    assert_roundtrip(request);
    assert_roundtrip(AgentCallResponse {
        result_json: "{}".into(),
        error_code: "hub_timeout".into(),
        error_message: "превышено ожидание".into(),
    });
    // ipc: StartCli.instructions=9, AgentCall 1..=3, AgentCallResult 1..=4.
    let start_cli = ipc::StartCli {
        instructions: Some(Instructions {
            mode: "clean".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(start_cli.encode_to_vec().contains(&0x4a));
    assert_roundtrip(start_cli);
    assert_roundtrip(ipc::AgentCall {
        call_id: "call".into(),
        tool: "t".into(),
        arguments_json: "{}".into(),
    });
    assert_roundtrip(ipc::AgentCallResult {
        call_id: "call".into(),
        result_json: "{}".into(),
        error_code: "hub_timeout".into(),
        error_message: String::new(),
    });
    // SupervisorToControl.agent_call=9, ControlToSupervisor.agent_call_result=12.
    let up = ipc::SupervisorToControl {
        msg: Some(ipc::supervisor_to_control::Msg::AgentCall(ipc::AgentCall {
            call_id: "call".into(),
            ..Default::default()
        })),
    };
    assert_eq!(up.encode_to_vec()[0], 0x4a);
    assert_roundtrip(up);
    let down = ipc::ControlToSupervisor {
        msg: Some(ipc::control_to_supervisor::Msg::AgentCallResult(
            ipc::AgentCallResult::default(),
        )),
    };
    assert_eq!(down.encode_to_vec()[0], 0x62);
    assert_roundtrip(down);
}

#[test]
fn prompt_suggested_is_record_42_and_debug_hides_the_text() {
    use canterlot_proto::worker::v1::{PromptSuggested, RecordBody, record_body};
    let marker = "PRIVATE_SUGGESTION_MARKER";
    let fact = PromptSuggested {
        execution_id: "e".into(),
        generation: 2,
        text: marker.into(),
        input_command_id: "c".into(),
    };
    let body = RecordBody {
        body: Some(record_body::Body::PromptSuggested(fact.clone())),
    };
    let encoded = body.encode_to_vec();
    assert_eq!(&encoded[..2], &[0xD2, 0x02], "field 42, length-delimited");
    assert_eq!(RecordBody::decode(encoded.as_slice()).unwrap(), body);
    for debug in [format!("{fact:?}"), format!("{body:?}")] {
        assert!(!debug.contains(marker), "{debug}");
        assert!(
            debug.contains(&format!("text_bytes: {}", marker.len())),
            "{debug}"
        );
        assert!(debug.contains("input_command_id"), "{debug}");
    }
    let start = StartExecution {
        prompt_suggestions: true,
        ..Default::default()
    };
    assert_eq!(
        start.encode_to_vec(),
        vec![0x68, 1],
        "StartExecution field 13"
    );
    let cli = canterlot_proto::worker::ipc::StartCli {
        prompt_suggestions: true,
        ..Default::default()
    };
    assert_eq!(
        cli.encode_to_vec(),
        vec![0x80, 0x01, 1],
        "StartCli field 16"
    );
}

#[test]
fn todo_updated_roundtrips_as_record_34_and_debug_hides_the_text() {
    use canterlot_proto::worker::v1::{RecordBody, TodoItem, TodoStatus, TodoUpdated, record_body};
    let marker = "PRIVATE_TODO_MARKER";
    let fact = TodoUpdated {
        execution_id: "e".into(),
        generation: 3,
        revision: 41,
        lane_block_id: "b".into(),
        items: vec![TodoItem {
            text: marker.into(),
            status: TodoStatus::InProgress as i32,
        }],
        omitted: 7,
    };
    let body = RecordBody {
        body: Some(record_body::Body::TodoUpdated(fact.clone())),
    };
    let encoded = body.encode_to_vec();
    // Поле 34 с длиной: варинт тега занимает два байта.
    assert_eq!(&encoded[..2], &[0x92, 0x02]);
    assert_eq!(RecordBody::decode(encoded.as_slice()).unwrap(), body);
    for debug in [
        format!("{fact:?}"),
        format!("{body:?}"),
        format!("{:?}", fact.items[0]),
    ] {
        assert!(!debug.contains(marker), "{debug}");
    }
    assert!(format!("{fact:?}").contains("items: 1"));
}

#[test]
fn compaction_records_keep_their_numbers() {
    use canterlot_proto::worker::v1::{
        CompactSession, CompactionState, CompactionStatus, SessionStuck, TodoStatus, command,
    };
    assert_roundtrip(SessionStuck {
        execution_id: "execution".into(),
        generation: 3,
    });
    assert_roundtrip(CompactionStatus {
        command_id: "command".into(),
        dispatch_attempt: 1,
        state: CompactionState::SentToAgent as i32,
    });
    for (number, name) in [
        "UNSPECIFIED",
        "SENT_TO_AGENT",
        "COMPLETED",
        "FAILED",
        "NOT_APPLICABLE",
        "SUPERSEDED",
        "REJECTED_STALE",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            CompactionState::try_from(number as i32)
                .unwrap()
                .as_str_name(),
            format!("COMPACTION_STATE_{name}")
        );
    }
    assert_eq!(TodoStatus::Cancelled as i32, 4);
    let debug = format!("{:?}", command::Kind::CompactSession(CompactSession {}));
    assert!(debug.starts_with("CompactSession"));
}

#[test]
fn adapter_diagnostic_field_names_are_additive() {
    use canterlot_proto::worker::v1::AdapterDiagnostic;
    let old = AdapterDiagnostic {
        execution_id: "execution".into(),
        kind: "unknown_optional_event".into(),
        event_type: "future".into(),
        ..Default::default()
    };
    let old_wire = old.encode_to_vec();
    let decoded = AdapterDiagnostic::decode(old_wire.as_slice()).unwrap();
    assert!(decoded.field_names.is_empty());
    let new = AdapterDiagnostic {
        field_names: vec!["alpha".into(), "beta".into()],
        ..old.clone()
    };
    assert_roundtrip(new.clone());
    // Новое поле четвёртое: старый разбор пропускает его, а старые записи читаются без него.
    assert_eq!(&new.encode_to_vec()[..old_wire.len()], old_wire.as_slice());
}

// Новое поле `RecordBody` читается только согласованным хабом: номер и форма неизменны.
#[test]
fn background_work_changed_keeps_its_wire_shape() {
    use canterlot_proto::worker::v1::{
        BackgroundTask, BackgroundTaskKind, BackgroundTaskState, BackgroundWorkChanged, RecordBody,
        record_body,
    };
    use prost::Message;
    let fact = BackgroundWorkChanged {
        execution_id: "execution".into(),
        generation: 2,
        revision: 3,
        machine_time_ms: 4,
        tasks: vec![BackgroundTask {
            task_id: "a1".into(),
            kind: BackgroundTaskKind::Agent as i32,
            block_id: "block".into(),
            parent_task_id: "parent".into(),
            description: "секретное описание".into(),
            state: BackgroundTaskState::Running as i32,
        }],
        omitted: 1,
        wake_turn: true,
    };
    let body = RecordBody {
        body: Some(record_body::Body::BackgroundWorkChanged(fact.clone())),
    };
    assert_eq!(body.encode_to_vec()[..2], [0xAA, 0x02], "field 37");
    assert_eq!(RecordBody::decode(&body.encode_to_vec()[..]).unwrap(), body);
    assert_eq!(BackgroundTaskState::Stopped as i32, 4);
    assert_eq!(BackgroundTaskKind::Bash as i32, 2);
    assert!(
        !format!("{fact:?}").contains("секретное"),
        "the description is message-level data"
    );
}

// Поля межсессионных инструментов читаются только согласованным хабом: номера и формы неизменны.
#[test]
fn session_tools_messages_are_stable() {
    use canterlot_proto::worker::v1::{
        BranchMerge, GitCommit, GitFacts, GitFile, MachineReport, RemoveWorktree, RunFinished,
        WorktreeRemoved, WorktreeSpec,
    };

    let spec = WorktreeSpec {
        source_workdir: "/secret/repo".into(),
        branch: "canterlot/0190abcd".into(),
        base: "HEAD".into(),
    };
    assert_eq!(spec.encode_to_vec()[0], 0x0A, "source_workdir is field 1");
    assert_eq!(
        spec.encode_to_vec()[14..16],
        [0x12, 18],
        "branch is field 2"
    );
    assert_roundtrip(spec.clone());
    let start = StartExecution {
        worktree: Some(spec.clone()),
        ..Default::default()
    };
    assert_eq!(
        start.encode_to_vec()[0],
        0x5A,
        "StartExecution.worktree is field 11"
    );
    assert_roundtrip(start.clone());
    // Старый хаб и старый воркер пропускают незнакомое поле и читают остальное.
    let old_wire = StartExecution {
        harness: "synthetic".into(),
        ..Default::default()
    }
    .encode_to_vec();
    let new_wire = StartExecution {
        harness: "synthetic".into(),
        worktree: Some(spec.clone()),
        ..Default::default()
    }
    .encode_to_vec();
    assert_eq!(&new_wire[..old_wire.len()], old_wire.as_slice());

    let report = MachineReport {
        worktree_root: "/data/worktrees".into(),
        ..Default::default()
    };
    assert_eq!(
        report.encode_to_vec()[0],
        0x52,
        "MachineReport.worktree_root is field 10"
    );
    assert_roundtrip(report);

    let remove = RemoveWorktree {
        source_workdir: "/secret/repo".into(),
        path: "/secret/worktrees/one".into(),
        branch: "canterlot/0190abcd".into(),
        force: true,
    };
    let command = Command {
        command_id: "command".into(),
        kind: Some(command::Kind::RemoveWorktree(remove.clone())),
        ..Default::default()
    };
    let wire = command.encode_to_vec();
    let tag = wire
        .iter()
        .position(|byte| *byte == 0x92)
        .expect("field 18");
    assert_eq!(wire[tag + 1], 0x01, "Command.remove_worktree is field 18");
    assert_roundtrip(command.clone());
    assert_eq!(remove.encode_to_vec()[0], 0x0A, "source_workdir is field 1");
    assert_eq!(
        remove.encode_to_vec()[14..16],
        [0x12, 21],
        "path is field 2"
    );
    assert_eq!(
        *remove.encode_to_vec().last().unwrap(),
        1,
        "force is field 4"
    );

    let removed = WorktreeRemoved {
        command_id: "command".into(),
        dispatch_attempt: 2,
        outcome: "dirty".into(),
        detail: "uncommitted".into(),
        branch_kept: true,
    };
    let body = RecordBody {
        body: Some(record_body::Body::WorktreeRemoved(removed.clone())),
    };
    assert_eq!(body.encode_to_vec()[..2], [0xB2, 0x02], "field 38");
    assert_eq!(RecordBody::decode(&body.encode_to_vec()[..]).unwrap(), body);
    assert_eq!(removed.encode_to_vec()[0], 0x0A);
    assert_eq!(
        removed.encode_to_vec()[9],
        0x10,
        "dispatch_attempt is field 2"
    );
    assert_eq!(
        *removed.encode_to_vec().last().unwrap(),
        1,
        "branch_kept is field 5"
    );

    let facts = GitFacts {
        available: true,
        head_before: "1a2b3c4".into(),
        head_after: "5d6e7f8".into(),
        dirty: true,
        truncated: true,
        commits: vec![GitCommit {
            sha: "5d6e7f8".into(),
            subject: "секретная тема".into(),
            committed_at_ms: 0,
        }],
        files: vec![GitFile {
            path: "secret/path.rs".into(),
            status: "M".into(),
        }],
        merges: vec![BranchMerge {
            branch: "canterlot/0190abcd".into(),
            tip: "5d6e7f8".into(),
            unmerged: 2,
            missing: false,
        }],
    };
    let bytes = facts.encode_to_vec();
    assert_eq!(bytes[0], 0x08, "available is field 1");
    assert!(bytes.contains(&0x42), "merges is field 8");
    assert!(bytes.contains(&0x32), "commits is field 6");
    assert!(bytes.contains(&0x3A), "files is field 7");
    assert_roundtrip(facts.clone());
    let finished = RunFinished {
        git: Some(facts.clone()),
        ..Default::default()
    };
    assert_eq!(
        finished.encode_to_vec()[0],
        0x4A,
        "RunFinished.git is field 9"
    );
    assert_roundtrip(finished.clone());

    for text in [
        format!("{spec:?}"),
        format!("{start:?}"),
        format!("{command:?}"),
        format!("{remove:?}"),
        format!("{facts:?}"),
        format!("{finished:?}"),
    ] {
        for secret in ["secret", "секрет", "canterlot/0190abcd"] {
            assert!(!text.contains(secret), "{secret} leaked into {text}");
        }
    }
}

#[test]
fn run_finished_debug_has_no_paths() {
    use canterlot_proto::worker::v1::{GitCommit, GitFacts, GitFile, RunFinished};

    let finished = RunFinished {
        git: Some(GitFacts {
            available: true,
            head_before: "1a2b3c4".into(),
            head_after: "5d6e7f8".into(),
            commits: vec![GitCommit {
                sha: "5d6e7f8".into(),
                subject: "private subject".into(),
                committed_at_ms: 0,
            }],
            files: vec![GitFile {
                path: "private/dir/file.rs".into(),
                status: "M".into(),
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    let body = record_body::Body::RunFinished(finished.clone());
    for text in [format!("{finished:?}"), format!("{body:?}")] {
        for secret in ["private", "file.rs", "5d6e7f8"] {
            assert!(!text.contains(secret), "{secret} leaked into {text}");
        }
    }
}

#[test]
fn isolate_mcp_is_additive_on_both_hops() {
    use canterlot_proto::worker::ipc;
    let start = StartExecution {
        isolate_mcp: true,
        ..Default::default()
    };
    assert_eq!(
        start.encode_to_vec(),
        [0x60, 1],
        "StartExecution.isolate_mcp is field 12"
    );
    assert_roundtrip(start);
    let cli = ipc::StartCli {
        isolate_mcp: true,
        ..Default::default()
    };
    assert_eq!(
        cli.encode_to_vec(),
        [0x70, 1],
        "StartCli.isolate_mcp is field 14"
    );
    assert_roundtrip(cli);
    // Старый получатель пропускает незнакомое поле; флаг по умолчанию не занимает байтов.
    assert!(StartExecution::default().encode_to_vec().is_empty());
    assert!(ipc::StartCli::default().encode_to_vec().is_empty());
    assert_eq!(
        ipc::StartCli {
            send_now_v1: true,
            ..Default::default()
        }
        .encode_to_vec(),
        [0x78, 1],
        "StartCli.send_now_v1 is field 15"
    );
}

#[test]
fn disable_claude_auto_memory_is_field_16_and_19() {
    let start = StartExecution {
        disable_claude_auto_memory: true,
        ..Default::default()
    };
    assert_eq!(start.encode_to_vec(), vec![0x80, 0x01, 1]);
    let cli = canterlot_proto::worker::ipc::StartCli {
        disable_claude_auto_memory: true,
        ..Default::default()
    };
    assert_eq!(cli.encode_to_vec(), vec![0x98, 0x01, 1]);
}

#[test]
fn start_execution_remote_is_field_17_and_costs_nothing_when_unset() {
    let start = StartExecution {
        remote: true,
        ..Default::default()
    };
    assert_eq!(start.encode_to_vec(), vec![0x88, 0x01, 1]);
    assert_roundtrip(start);
    // Старый получатель пропускает поле; у обычного запуска его нет в байтах.
    assert!(StartExecution::default().encode_to_vec().is_empty());
}

#[test]
fn side_chat_fields_are_additive_on_both_hops() {
    use canterlot_proto::worker::{
        ipc,
        v1::{ExecutionState, GitFacts},
    };
    // Неизвестное поле старый получатель пропускает, а его отсутствие значит обычный запуск.
    let start = StartExecution {
        fork_from_native: "parent".into(),
        canterlot_mcp: "side".into(),
        ..Default::default()
    };
    let wire = start.encode_to_vec();
    assert_eq!(
        &wire[..3],
        [0x72, 6, b'p'],
        "StartExecution.fork_from_native is field 14"
    );
    assert!(
        wire.windows(2).any(|w| w == [0x7a, 4]),
        "StartExecution.canterlot_mcp is field 15"
    );
    assert_roundtrip(start);
    let old_wire = StartExecution {
        harness: "synthetic".into(),
        ..Default::default()
    }
    .encode_to_vec();
    let new_wire = StartExecution {
        harness: "synthetic".into(),
        fork_from_native: "parent".into(),
        canterlot_mcp: "side".into(),
        ..Default::default()
    }
    .encode_to_vec();
    assert_eq!(&new_wire[..old_wire.len()], old_wire.as_slice());
    let cli = ipc::StartCli {
        fork_from_native: "parent".into(),
        canterlot_mcp: "side".into(),
        ..Default::default()
    };
    let wire = cli.encode_to_vec();
    assert!(
        wire.windows(3).any(|w| w == [0x8a, 0x01, 6]),
        "StartCli.fork_from_native is field 17"
    );
    assert!(
        wire.windows(3).any(|w| w == [0x92, 0x01, 4]),
        "StartCli.canterlot_mcp is field 18"
    );
    assert_roundtrip(cli);
    assert!(StartExecution::default().encode_to_vec().is_empty());
    assert!(ipc::StartCli::default().encode_to_vec().is_empty());
    let state = ExecutionState {
        fresh_fork: true,
        ..Default::default()
    };
    assert_eq!(
        state.encode_to_vec(),
        [0x30, 1],
        "ExecutionState.fresh_fork is field 6"
    );
    assert_roundtrip(state);

    // memory_scope_v1: старое поле остаётся на месте, новое добавляется хвостом.
    let old_wire = ExecutionState {
        fresh_fork: true,
        ..Default::default()
    }
    .encode_to_vec();
    let state = ExecutionState {
        fresh_fork: true,
        canonical_workdir: "/h/work".into(),
        ..Default::default()
    };
    let wire = state.encode_to_vec();
    assert_eq!(&wire[..old_wire.len()], old_wire.as_slice());
    assert_eq!(
        &wire[old_wire.len()..],
        [&[0x3a, 7][..], b"/h/work"].concat(),
        "ExecutionState.canonical_workdir is field 7"
    );
    assert_roundtrip(state);

    // Источник изолированной копии: поле 8, тоже хвостом.
    let old_wire = ExecutionState {
        canonical_workdir: "/h/wt".into(),
        ..Default::default()
    }
    .encode_to_vec();
    let state = ExecutionState {
        canonical_workdir: "/h/wt".into(),
        canonical_source: "/h/work".into(),
        ..Default::default()
    };
    let wire = state.encode_to_vec();
    assert_eq!(&wire[..old_wire.len()], old_wire.as_slice());
    assert_eq!(
        &wire[old_wire.len()..],
        [&[0x42, 7][..], b"/h/work"].concat(),
        "ExecutionState.canonical_source is field 8"
    );
    assert_roundtrip(state);

    // Факты git прерванного хода: поле 9, хвостом; без них запись прежняя байт в байт.
    let old_wire = ExecutionState {
        state: "failed".into(),
        ..Default::default()
    }
    .encode_to_vec();
    let git = GitFacts {
        available: true,
        head_after: "abc".into(),
        dirty: true,
        ..Default::default()
    };
    let state = ExecutionState {
        state: "failed".into(),
        interrupted_git: Some(git.clone()),
        ..Default::default()
    };
    let wire = state.encode_to_vec();
    assert_eq!(&wire[..old_wire.len()], old_wire.as_slice());
    let git_wire = git.encode_to_vec();
    assert_eq!(
        &wire[old_wire.len()..],
        [&[0x4a, git_wire.len() as u8][..], &git_wire].concat(),
        "ExecutionState.interrupted_git is field 9"
    );
    assert_roundtrip(state);

    let report = canterlot_proto::worker::v1::MachineReport {
        memory_work_roots: vec!["/h/work".into(), "/h/job".into()],
        ..Default::default()
    };
    let wire = report.encode_to_vec();
    assert_eq!(wire[0], 0x5a, "MachineReport.memory_work_roots is field 11");
    assert_eq!(wire.iter().filter(|b| **b == 0x5a).count(), 2);
    assert_roundtrip(report);
}

#[test]
fn path_probe_uses_new_control_fields_and_old_decoders_skip_them() {
    use canterlot_proto::worker::v1::*;
    let request = ProbePath {
        request_id: "request".into(),
        path: "/tmp/private-gate.rc".into(),
        read_head_bytes: 256,
    };
    assert_roundtrip(request.clone());
    // Путь — данные уровня сообщения: в Debug остаётся только длина.
    assert!(!format!("{request:?}").contains("private-gate"));
    let message = ControlDown {
        msg: Some(control_down::Msg::ProbePath(request)),
    };
    assert_eq!(message.encode_to_vec()[0], 10 << 3 | 2);
    assert_roundtrip(message);

    let reply = PathProbe {
        request_id: "request".into(),
        outcome: Some(path_probe::Outcome::Exists(PathProbeExists {
            size: 2,
            mtime_ms: 1_762_345_260_000,
            head: "0".into(),
            head_omitted: String::new(),
            canonical_path: "/h/f".into(),
        })),
        now_ms: 1_762_345_300_000,
    };
    assert_roundtrip(reply.clone());
    assert!(!format!("{reply:?}").contains("\"0\""));
    // Часы воркера — поле 6: старые декодеры его пропускают, новые читают.
    assert_eq!(
        PathProbe {
            now_ms: 42,
            ..Default::default()
        }
        .encode_to_vec(),
        [0x30, 42],
        "PathProbe.now_ms is field 6"
    );
    let message = ControlUp {
        msg: Some(control_up::Msg::PathProbe(reply)),
    };
    assert_eq!(message.encode_to_vec()[0], 12 << 3 | 2);
    assert_roundtrip(message);

    // Форма ControlDown до этой правки: поля до 9, десятого нет. Незнакомое
    // сообщение пропускается, как и раньше, и сеанс не рвётся.
    #[derive(Clone, PartialEq, prost::Message)]
    struct OldListClaudeHistories {
        #[prost(string, tag = "1")]
        request_id: String,
        #[prost(string, tag = "2")]
        workdir: String,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    struct OldControlDown {
        #[prost(message, optional, tag = "9")]
        list_claude_histories: Option<OldListClaudeHistories>,
    }
    let encoded = ControlDown {
        msg: Some(control_down::Msg::ProbePath(ProbePath {
            request_id: "request".into(),
            path: "/tmp/gate.rc".into(),
            read_head_bytes: 0,
        })),
    }
    .encode_to_vec();
    let old = OldControlDown::decode(encoded.as_slice()).unwrap();
    assert!(old.list_claude_histories.is_none());
}

#[test]
fn lease_state_uses_control_up_field_13_and_old_decoders_skip_it() {
    use canterlot_proto::worker::v1::*;
    let entry = LeaseEntry {
        lease_id: "lease".into(),
        kind: "gate".into(),
        weight: 2,
        label: "check.sh --all".into(),
        execution_id: "0190a000-0000-7000-8000-000000000001".into(),
        holder: "execution".into(),
        since_ms: 1_762_345_300_000,
        requested_at_ms: 1_762_345_200_000,
        position: 0,
        dir: "canterlot".into(),
    };
    assert_eq!(
        LeaseEntry {
            dir: "d".into(),
            ..Default::default()
        }
        .encode_to_vec(),
        [10 << 3 | 2, 1, b'd'],
        "LeaseEntry.dir is field 10"
    );
    let state = LeaseState {
        slots: 2,
        holders: vec![entry.clone()],
        waiters: vec![LeaseEntry {
            position: 1,
            since_ms: 0,
            ..entry
        }],
        observed_at_ms: 1_762_345_300_001,
    };
    assert_roundtrip(state.clone());
    let message = ControlUp {
        msg: Some(control_up::Msg::LeaseState(state)),
    };
    assert_eq!(message.encode_to_vec()[0], 13 << 3 | 2);
    assert_roundtrip(message.clone());

    // ControlUp до этой правки: поля до 12. Незнакомое сообщение пропускается.
    #[derive(Clone, PartialEq, prost::Message)]
    struct OldControlUp {
        #[prost(message, optional, tag = "12")]
        path_probe: Option<PathProbe>,
    }
    let old = OldControlUp::decode(message.encode_to_vec().as_slice()).unwrap();
    assert!(old.path_probe.is_none());
}

#[test]
fn machine_watch_uses_field_14_and_old_decoders_skip_it() {
    use canterlot_proto::worker::v1::*;
    let watch = MachineWatch {
        hotspots: vec![DiskHotspot {
            path: "/home/owner/private-project/target".into(),
            kind: "target".into(),
            bytes: 77_000_000_000,
            incremental_bytes: 31_000_000_000,
            newest_ms: 1_762_345_260_000,
            measured_at_ms: 1_762_345_300_000,
            conversation_id: String::new(),
        }],
        leaked: vec![LeakedProcess {
            execution_id: "019a0000-0000-7000-8000-000000000000".into(),
            pid: 42,
            comm: "cargo".into(),
            rss_bytes: 1 << 30,
            age_s: 600,
        }],
        unleased_count: 2,
        observed_at_ms: 1_762_345_300_000,
    };
    assert_roundtrip(watch.clone());
    // Путь — данные уровня сообщения: в Debug остаётся только длина.
    assert!(!format!("{watch:?}").contains("private-project"));
    let message = ControlUp {
        msg: Some(control_up::Msg::MachineWatch(watch)),
    };
    assert_eq!(message.encode_to_vec()[0], 14 << 3 | 2);
    assert_roundtrip(message.clone());

    // Старый получатель без поля 14 пропускает сообщение целиком.
    #[derive(Clone, PartialEq, prost::Message)]
    struct OldControlUp {
        #[prost(message, optional, tag = "6")]
        machine_metrics: Option<MachineMetrics>,
    }
    let old = OldControlUp::decode(message.encode_to_vec().as_slice()).unwrap();
    assert!(old.machine_metrics.is_none());
}

#[test]
fn prompt_suggestion_is_trimmed_and_capped_on_a_char_boundary() {
    use canterlot_proto::limits::{MAX_PROMPT_SUGGESTION_BYTES, bound_prompt_suggestion};
    assert_eq!(
        bound_prompt_suggestion("  add tests \n").as_deref(),
        Some("add tests")
    );
    assert_eq!(bound_prompt_suggestion(" \n\t "), None);
    assert_eq!(bound_prompt_suggestion("a\0b").as_deref(), Some("ab"));
    let long = "я".repeat(MAX_PROMPT_SUGGESTION_BYTES);
    let bounded = bound_prompt_suggestion(&long).unwrap();
    assert_eq!(bounded.len(), MAX_PROMPT_SUGGESTION_BYTES);
    let odd = format!("x{long}");
    let bounded = bound_prompt_suggestion(&odd).unwrap();
    assert_eq!(bounded.len(), MAX_PROMPT_SUGGESTION_BYTES - 1);
    assert!(bounded.starts_with('x'));
}

// Значение секрета живёт только в одном сообщении: номера полей неизменны, а `Debug`
// его не печатает, иначе значение утекло бы в первый же журнал.
#[test]
fn secret_messages_keep_their_wire_shape_and_hide_the_value() {
    use canterlot_proto::worker::v1::{
        ControlDown, SecretDeliver, SecretDelivered, SecretFailed, SecretRemoveFailed,
        SecretRemoved, command, control_down, record_body,
    };
    const VALUE: &str = "canterlot-secret-PROBE-value";

    let deliver = SecretDeliver {
        request_id: "request".into(),
        conversation_id: "conversation".into(),
        value: VALUE.as_bytes().to_vec(),
        generation: 3,
        expires_at_ms: 7,
    };
    let down = ControlDown {
        msg: Some(control_down::Msg::SecretDeliver(deliver.clone())),
    };
    assert!(
        !format!("{down:?}").contains(VALUE),
        "value must stay out of Debug"
    );
    assert!(matches!(
        ControlDown::decode(&down.encode_to_vec()[..]).unwrap().msg,
        Some(control_down::Msg::SecretDeliver(_))
    ));
    let wire = down.encode_to_vec();
    assert_eq!(
        wire[..2],
        [0x5A, wire[1]],
        "ControlDown.secret_deliver is field 11"
    );
    assert_eq!(SecretDeliver::default().value, Vec::<u8>::new());
    assert_roundtrip(down);

    let revoke = canterlot_proto::worker::v1::RevokeSecret {
        request_id: "request".into(),
        conversation_id: "conversation".into(),
        up_to: 3,
        reason: "revoked".into(),
        max_expires_at_ms: 7,
    };
    let wire = revoke.encode_to_vec();
    assert!(
        wire.windows(2).any(|pair| pair == [0x18, 0x03]),
        "RevokeSecret.up_to is field 3"
    );
    assert!(!format!("{revoke:?}").contains(VALUE));
    let command = Command {
        command_id: "command".into(),
        kind: Some(command::Kind::RevokeSecret(revoke)),
        ..Default::default()
    };
    let wire = command.encode_to_vec();
    let tag = wire
        .iter()
        .position(|byte| *byte == 0xAA)
        .expect("field 21");
    assert_eq!(wire[tag + 1], 0x01, "Command.revoke_secret is field 21");
    assert_roundtrip(command);

    // Забыть разговор: поле 30 команды и поле 59 записи журнала.
    let forget = Command {
        command_id: "command".into(),
        kind: Some(command::Kind::ForgetConversation(
            canterlot_proto::worker::v1::ForgetConversation {
                thread_ids: vec!["thread".into()],
                execution_ids: vec!["execution".into()],
            },
        )),
        ..Default::default()
    };
    let wire = forget.encode_to_vec();
    assert!(
        wire.windows(2).any(|pair| pair == [0xF2, 0x01]),
        "Command.forget_conversation is field 30"
    );
    assert_roundtrip(forget);
    let forgotten = RecordBody {
        body: Some(record_body::Body::ConversationForgotten(
            canterlot_proto::worker::v1::ConversationForgotten {
                command_id: "command".into(),
                dispatch_attempt: 2,
                outcome: "forgotten".into(),
                removed: 1,
                skipped: 0,
            },
        )),
    };
    let wire = forgotten.encode_to_vec();
    assert!(
        wire.windows(2).any(|pair| pair == [0xDA, 0x03]),
        "RecordBody.conversation_forgotten is field 59"
    );
    assert_roundtrip(forgotten);

    let delivered = SecretDelivered {
        request_id: "request".into(),
        conversation_id: "conversation".into(),
        generation: 3,
        path: "/run/canterlot-secrets/c/one".into(),
        expires_at_ms: 7,
    };
    let body = RecordBody {
        body: Some(record_body::Body::SecretDelivered(delivered.clone())),
    };
    let wire = body.encode_to_vec();
    assert_eq!(wire[..2], [0xDA, 0x02], "field 43");
    assert_roundtrip(body);
    assert!(!format!("{delivered:?}").contains(VALUE));

    let failed = SecretFailed {
        request_id: "request".into(),
        conversation_id: "conversation".into(),
        generation: 3,
        reason: "not_tmpfs".into(),
    };
    let body = RecordBody {
        body: Some(record_body::Body::SecretFailed(failed.clone())),
    };
    assert_eq!(body.encode_to_vec()[..2], [0xE2, 0x02], "field 44");
    assert!(!format!("{failed:?}").contains(VALUE));

    let removed = SecretRemoved {
        request_id: "request".into(),
        conversation_id: "conversation".into(),
        cap: 3,
        reason: "revoked".into(),
    };
    let body = RecordBody {
        body: Some(record_body::Body::SecretRemoved(removed.clone())),
    };
    assert_eq!(body.encode_to_vec()[..2], [0xEA, 0x02], "field 45");
    assert!(!format!("{removed:?}").contains(VALUE));

    let remove_failed = SecretRemoveFailed {
        request_id: "request".into(),
        conversation_id: "conversation".into(),
        cap: 3,
        reason: "io".into(),
    };
    let body = RecordBody {
        body: Some(record_body::Body::SecretRemoveFailed(remove_failed.clone())),
    };
    assert_eq!(body.encode_to_vec()[..2], [0xF2, 0x02], "field 46");
    assert!(!format!("{remove_failed:?}").contains(VALUE));
}

#[test]
fn phase_changed_without_retry_decodes_from_the_old_wire_form() {
    use canterlot_proto::worker::v1::{PhaseChanged, RetryInfo};
    // Старый воркер не знает поля 5: его кадр читается новым хабом с пустым `retry`.
    let old = [
        0x0a, 0x01, b'e', // execution_id
        0x12, 0x0a, b'g', b'e', b'n', b'e', b'r', b'a', b't', b'i', b'n', b'g', // phase
    ];
    let decoded = PhaseChanged::decode(old.as_slice()).unwrap();
    assert_eq!(decoded.phase, "generating");
    assert!(decoded.retry.is_none());
    // Новый кадр читается старым хабом: поле 5 — неизвестное и пропускается.
    let new = PhaseChanged {
        execution_id: "e".into(),
        phase: "generating".into(),
        retry: Some(RetryInfo {
            attempt: 1,
            ..Default::default()
        }),
        ..Default::default()
    }
    .encode_to_vec();
    assert!(new.starts_with(&old));
}

#[test]
fn model_usage_cost_is_optional_in_both_directions() {
    #[derive(Clone, PartialEq, Message)]
    struct OldModelUsage {
        #[prost(string, tag = "1")]
        model: String,
        #[prost(string, tag = "2")]
        agent: String,
        #[prost(uint64, tag = "3")]
        input_tokens: u64,
    }
    let old = OldModelUsage {
        model: "m".into(),
        agent: "main".into(),
        input_tokens: 7,
    };
    let from_old = ModelUsage::decode(old.encode_to_vec().as_slice()).unwrap();
    assert_eq!(from_old.cost_micro_usd, None);
    assert_eq!(from_old.cost_source, CostSource::Unspecified as i32);
    let free = ModelUsage {
        cost_micro_usd: Some(0),
        cost_source: CostSource::Cli as i32,
        ..from_old
    };
    let decoded = ModelUsage::decode(free.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded.cost_micro_usd, Some(0));
    assert_eq!(
        OldModelUsage::decode(free.encode_to_vec().as_slice()).unwrap(),
        old
    );
}

#[test]
fn in_place_job_messages_keep_their_wire_shape_and_hide_the_command() {
    use canterlot_proto::worker::v1::{
        CancelInPlaceJob, ControlUp, JobDispatched, JobEnvVar, JobFinished, JobLease, JobLogChunk,
        JobOutcome, JobPhase, JobSnapshot, JobStarted, JobWaitingLease, JobsReport, MachineReport,
        MediaHeader, StartInPlaceJob, control_up,
    };
    const SECRET_LOOKING: &str = "hunter2-in-a-command";

    let start = StartInPlaceJob {
        job_id: "job".into(),
        attempt: 1,
        workdir: "/h/u/proj".into(),
        shell: format!("deploy --token {SECRET_LOOKING}"),
        env: vec![JobEnvVar {
            name: "MODE".into(),
            value: SECRET_LOOKING.into(),
        }],
        timeout_seconds: 60,
        lease: JobLease::Gate as i32,
    };
    let debug = format!("{start:?}");
    assert!(!debug.contains(SECRET_LOOKING), "{debug}");
    assert!(
        debug.contains("/h/u/proj") && debug.contains("MODE"),
        "{debug}"
    );
    let command = Command {
        command_id: "command".into(),
        kind: Some(command::Kind::StartInPlaceJob(start)),
        ..Default::default()
    };
    assert!(!format!("{command:?}").contains(SECRET_LOOKING));
    let wire = command.encode_to_vec();
    let tag = wire.iter().position(|b| *b == 0xBA).expect("field 23");
    assert_eq!(
        wire[tag + 1],
        0x01,
        "Command.start_in_place_job is field 23"
    );
    assert_roundtrip(command);
    let cancel = Command {
        command_id: "command".into(),
        kind: Some(command::Kind::CancelInPlaceJob(CancelInPlaceJob {
            job_id: "job".into(),
            attempt: 1,
        })),
        ..Default::default()
    };
    let wire = cancel.encode_to_vec();
    let tag = wire.iter().position(|b| *b == 0xC2).expect("field 24");
    assert_eq!(
        wire[tag + 1],
        0x01,
        "Command.cancel_in_place_job is field 24"
    );
    assert_roundtrip(cancel);

    for (body, prefix) in [
        (
            record_body::Body::JobDispatched(JobDispatched {
                job_id: "job".into(),
                attempt: 1,
                command_id: "command".into(),
                dispatch_attempt: 1,
            }),
            [0x8A, 0x03],
        ),
        (
            record_body::Body::JobWaitingLease(JobWaitingLease {
                job_id: "job".into(),
                attempt: 1,
                lease: JobLease::Build as i32,
            }),
            [0x92, 0x03],
        ),
        (
            record_body::Body::JobStarted(JobStarted {
                job_id: "job".into(),
                attempt: 1,
                pid: 42,
                start_time: 99,
                started_at_ms: 7,
            }),
            [0x9A, 0x03],
        ),
        (
            record_body::Body::JobFinished(JobFinished {
                job_id: "job".into(),
                attempt: 1,
                outcome: JobOutcome::TimedOut as i32,
                exit_code: Some(124),
                duration_ms: 5,
                log_bytes: 6,
                tail: b"tail".to_vec(),
                truncated: true,
            }),
            [0xA2, 0x03],
        ),
    ] {
        let record = RecordBody { body: Some(body) };
        assert_eq!(record.encode_to_vec()[..2], prefix);
        assert_roundtrip(record);
    }
    let finished = JobFinished {
        outcome: JobOutcome::Canceled as i32,
        exit_code: None,
        ..Default::default()
    };
    assert_eq!(
        JobFinished::decode(finished.encode_to_vec().as_slice())
            .unwrap()
            .exit_code,
        None,
        "a missing exit code stays missing instead of becoming 0"
    );
    assert_eq!(JobOutcome::LaunchInterrupted as i32, 5);
    assert_eq!(JobOutcome::WorkdirRefused as i32, 6);

    let report = ControlUp {
        msg: Some(control_up::Msg::JobsReport(JobsReport {
            jobs: vec![JobSnapshot {
                job_id: "job".into(),
                attempt: 1,
                phase: JobPhase::Running as i32,
                pid: 42,
                start_time: 99,
                ..Default::default()
            }],
            observed_at_ms: 3,
        })),
    };
    assert_eq!(
        report.encode_to_vec()[..2],
        [0x82, 0x01],
        "ControlUp field 16"
    );
    assert_roundtrip(report);
    let chunk = ControlUp {
        msg: Some(control_up::Msg::JobLogChunk(JobLogChunk {
            job_id: "job".into(),
            attempt: 1,
            offset: 9,
            data: b"out".to_vec(),
        })),
    };
    assert_eq!(
        chunk.encode_to_vec()[..2],
        [0x8A, 0x01],
        "ControlUp field 17"
    );
    assert_roundtrip(chunk);
    assert_eq!(MachineReport::default().jobs_max_running, 0);
    let header = MediaHeader {
        job_id: "job".into(),
        job_attempt: 2,
        ..Default::default()
    };
    assert_roundtrip(header);
}

// Раннеры как машины (`runners_v1`): номера полей неизменны, а токен раннера живёт только в
// одном сообщении и не попадает в `Debug`.
#[test]
fn runner_messages_keep_their_wire_shape_and_hide_the_token() {
    use canterlot_proto::worker::v1::{
        AssignedRunner, ControlDown, ControlUp, RunnerObservation, RunnerToken, RunnerTokenRefused,
        RunnerTokenRequest, RunnersAssigned, control_down, control_up,
    };
    const TOKEN: &str = "canterlot-runner-token-PROBE-value";

    let assigned = ControlDown {
        msg: Some(control_down::Msg::RunnersAssigned(RunnersAssigned {
            runners: vec![AssignedRunner {
                machine_id: "runner".into(),
                name: "runner-a".into(),
                root_dir: "/srv/runner".into(),
            }],
        })),
    };
    assert_eq!(assigned.encode_to_vec()[0], 0x6A, "ControlDown field 13");
    assert_roundtrip(assigned);

    let token = RunnerToken {
        machine_id: "runner".into(),
        installation_id: "installation".into(),
        restore_generation: "1".into(),
        token: TOKEN.into(),
    };
    assert!(
        !format!("{token:?}").contains(TOKEN),
        "token must stay out of Debug"
    );
    let down = ControlDown {
        msg: Some(control_down::Msg::RunnerToken(token)),
    };
    assert!(
        !format!("{down:?}").contains(TOKEN),
        "token must stay out of the Debug of the envelope"
    );
    assert_eq!(down.encode_to_vec()[0], 0x72, "ControlDown field 14");
    assert_roundtrip(down);

    let refused = ControlDown {
        msg: Some(control_down::Msg::RunnerTokenRefused(RunnerTokenRefused {
            machine_id: "runner".into(),
            code: "not_carrier".into(),
        })),
    };
    assert_eq!(refused.encode_to_vec()[0], 0x7A, "ControlDown field 15");
    assert_roundtrip(refused);

    let request = ControlUp {
        msg: Some(control_up::Msg::RunnerTokenRequest(RunnerTokenRequest {
            machine_id: "runner".into(),
            reset_local_state: true,
        })),
    };
    assert_eq!(
        request.encode_to_vec()[..2],
        [0x92, 0x01],
        "ControlUp field 18"
    );
    assert_roundtrip(request);

    let observation = ControlUp {
        msg: Some(control_up::Msg::RunnerObservation(RunnerObservation {
            machine_id: "runner".into(),
            reachable: false,
            consecutive_failures: 3,
            observed_at: 1_700_000_000_000,
        })),
    };
    assert_eq!(
        observation.encode_to_vec()[..2],
        [0x9A, 0x01],
        "ControlUp field 19"
    );
    assert_roundtrip(observation);
}

#[test]
fn enroll_messages_keep_field_numbers() {
    use canterlot_proto::enroll::v1::{GetCaResponse, JoinRequest, JoinResponse};
    // Поле 1 `bytes` (тег 0x0a): сертификат CA в DER.
    let ca = [0x0a, 2, 0x30, 0x00];
    assert_eq!(
        GetCaResponse::decode(ca.as_slice()).unwrap().ca_der,
        [0x30, 0x00]
    );
    let request = JoinRequest {
        code: "c".into(),
        hostname: "h".into(),
        worker_version: "v".into(),
    };
    assert_eq!(
        request.encode_to_vec(),
        [0x0a, 1, b'c', 0x12, 1, b'h', 0x1a, 1, b'v']
    );
    let response = JoinResponse {
        machine_id: "m".into(),
        installation_id: "i".into(),
        restore_generation: "r".into(),
        token: "t".into(),
        ca_der: vec![0x30],
        grpc_endpoint: "e".into(),
    };
    assert_eq!(
        response.encode_to_vec(),
        [
            0x0a, 1, b'm', 0x12, 1, b'i', 0x1a, 1, b'r', 0x22, 1, b't', 0x2a, 1, 0x30, 0x32, 1,
            b'e'
        ]
    );
}

#[test]
fn enroll_debug_redacts_code_and_token() {
    use canterlot_proto::enroll::v1::{JoinRequest, JoinResponse};
    let request = JoinRequest {
        code: "SECRETCODE".into(),
        hostname: "workstation".into(),
        worker_version: "1.0.0".into(),
    };
    let response = JoinResponse {
        token: "SECRETTOKEN".into(),
        ..JoinResponse::default()
    };
    assert!(!format!("{request:?}").contains("SECRETCODE"));
    assert!(!format!("{response:?}").contains("SECRETTOKEN"));
}

#[test]
fn multiple_choice_transport_fields_are_additive_and_default_false() {
    use canterlot_proto::worker::ipc;
    let start = StartExecution {
        multiple_choice_root: true,
        ..Default::default()
    };
    assert_eq!(start.encode_to_vec(), [0xB0, 0x01, 1]);
    assert_roundtrip(start);
    let cli = ipc::StartCli {
        multiple_choice_root: true,
        ..Default::default()
    };
    assert_eq!(cli.encode_to_vec(), [0xC8, 0x01, 1]);
    assert_roundtrip(cli);
    let input = DeliverInput {
        direct_owner_input: true,
        ..Default::default()
    };
    assert_eq!(input.encode_to_vec(), [0x30, 1]);
    assert_roundtrip(input);
    assert!(StartExecution::default().encode_to_vec().is_empty());
    assert!(ipc::StartCli::default().encode_to_vec().is_empty());
    assert!(DeliverInput::default().encode_to_vec().is_empty());
}

#[test]
fn the_negotiated_fork_flag_is_start_execution_20_and_start_cli_23() {
    use canterlot_proto::worker::ipc;
    let start = StartExecution {
        fork_at: true,
        ..Default::default()
    };
    assert_eq!(start.encode_to_vec(), [0xA0, 0x01, 1]);
    assert_roundtrip(start);
    let cli = ipc::StartCli {
        fork_at_v1: true,
        ..Default::default()
    };
    assert_eq!(cli.encode_to_vec(), [0xB8, 0x01, 1]);
    assert_roundtrip(cli);
    // Старый получатель пропускает поле, а отсутствие флага — прежнее поведение.
    assert!(StartExecution::default().encode_to_vec().is_empty());
    assert!(ipc::StartCli::default().encode_to_vec().is_empty());
}

fn guarded_binding() -> canterlot_proto::worker::v1::NativeChildBinding {
    canterlot_proto::worker::v1::NativeChildBinding {
        child_conversation_id: "019a1b10-0000-7000-8000-000000000004".into(),
        recipe_sha256: vec![1; 32],
        payload_sha256: vec![2; 32],
    }
}

fn guarded_start_command() -> Command {
    Command {
        command_id: "019a1b10-0000-7000-8000-000000000001".into(),
        dispatch_attempt: 1,
        execution_id: "019a1b10-0000-7000-8000-000000000002".into(),
        execution_generation: 1,
        kind: Some(command::Kind::GuardedStart(
            canterlot_proto::worker::v1::GuardedStart {
                binding: Some(guarded_binding()),
                start: Some(StartExecution::default()),
            },
        )),
    }
}

fn guarded_input_command() -> Command {
    Command {
        command_id: "019a1b10-0000-7000-8000-000000000001".into(),
        dispatch_attempt: 1,
        execution_id: "019a1b10-0000-7000-8000-000000000002".into(),
        execution_generation: 1,
        kind: Some(command::Kind::GuardedInput(
            canterlot_proto::worker::v1::GuardedInput {
                binding: Some(guarded_binding()),
                input: Some(DeliverInput::default()),
            },
        )),
    }
}

fn len_field(tag: u32, payload: &[u8]) -> Vec<u8> {
    fn varint(mut value: u64, out: &mut Vec<u8>) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }
    let mut out = Vec::new();
    varint(u64::from(tag) << 3 | 2, &mut out);
    varint(payload.len() as u64, &mut out);
    out.extend_from_slice(payload);
    out
}

/// Замороженный прежний получатель `Command`: все прежние поля oneof как
/// отдельные необязательные сообщения; незнакомые номера он пропускает.
#[derive(Clone, PartialEq, Message)]
struct OldCommand {
    #[prost(string, tag = "1")]
    command_id: String,
    #[prost(uint32, tag = "2")]
    dispatch_attempt: u32,
    #[prost(string, tag = "3")]
    execution_id: String,
    #[prost(uint64, tag = "4")]
    execution_generation: u64,
    #[prost(message, optional, tag = "10")]
    f10: Option<OldEmpty>,
    #[prost(message, optional, tag = "11")]
    f11: Option<OldEmpty>,
    #[prost(message, optional, tag = "12")]
    f12: Option<OldEmpty>,
    #[prost(message, optional, tag = "13")]
    f13: Option<OldEmpty>,
    #[prost(message, optional, tag = "14")]
    f14: Option<OldEmpty>,
    #[prost(message, optional, tag = "15")]
    f15: Option<OldEmpty>,
    #[prost(message, optional, tag = "16")]
    f16: Option<OldEmpty>,
    #[prost(message, optional, tag = "17")]
    f17: Option<OldEmpty>,
    #[prost(message, optional, tag = "18")]
    f18: Option<OldEmpty>,
    #[prost(message, optional, tag = "19")]
    f19: Option<OldEmpty>,
    #[prost(message, optional, tag = "20")]
    f20: Option<OldEmpty>,
    #[prost(message, optional, tag = "21")]
    f21: Option<OldEmpty>,
    #[prost(message, optional, tag = "22")]
    f22: Option<OldEmpty>,
    #[prost(message, optional, tag = "23")]
    f23: Option<OldEmpty>,
    #[prost(message, optional, tag = "24")]
    f24: Option<OldEmpty>,
    #[prost(message, optional, tag = "25")]
    f25: Option<OldEmpty>,
    #[prost(message, optional, tag = "26")]
    f26: Option<OldEmpty>,
    #[prost(message, optional, tag = "27")]
    f27: Option<OldEmpty>,
    #[prost(message, optional, tag = "28")]
    f28: Option<OldEmpty>,
    #[prost(message, optional, tag = "29")]
    f29: Option<OldEmpty>,
    #[prost(message, optional, tag = "30")]
    f30: Option<OldEmpty>,
}

#[derive(Clone, PartialEq, Message)]
struct OldEmpty {}

/// Замороженный прежний получатель `ControlToSupervisor`: поля 1–15.
#[derive(Clone, PartialEq, Message)]
struct OldControlToSupervisor {
    #[prost(message, optional, tag = "1")]
    f1: Option<OldEmpty>,
    #[prost(message, optional, tag = "2")]
    f2: Option<OldEmpty>,
    #[prost(message, optional, tag = "3")]
    f3: Option<OldEmpty>,
    #[prost(message, optional, tag = "4")]
    f4: Option<OldEmpty>,
    #[prost(message, optional, tag = "5")]
    f5: Option<OldEmpty>,
    #[prost(message, optional, tag = "6")]
    f6: Option<OldEmpty>,
    #[prost(message, optional, tag = "7")]
    f7: Option<OldEmpty>,
    #[prost(message, optional, tag = "8")]
    f8: Option<OldEmpty>,
    #[prost(message, optional, tag = "9")]
    f9: Option<OldEmpty>,
    #[prost(message, optional, tag = "10")]
    f10: Option<OldEmpty>,
    #[prost(message, optional, tag = "11")]
    f11: Option<OldEmpty>,
    #[prost(message, optional, tag = "12")]
    f12: Option<OldEmpty>,
    #[prost(message, optional, tag = "13")]
    f13: Option<OldEmpty>,
    #[prost(message, optional, tag = "14")]
    f14: Option<OldEmpty>,
    #[prost(message, optional, tag = "15")]
    f15: Option<OldEmpty>,
}

fn old_command_has(old: &OldCommand, tag: u32) -> bool {
    match tag {
        10 => old.f10.is_some(),
        11 => old.f11.is_some(),
        12 => old.f12.is_some(),
        13 => old.f13.is_some(),
        14 => old.f14.is_some(),
        15 => old.f15.is_some(),
        16 => old.f16.is_some(),
        17 => old.f17.is_some(),
        18 => old.f18.is_some(),
        19 => old.f19.is_some(),
        20 => old.f20.is_some(),
        21 => old.f21.is_some(),
        22 => old.f22.is_some(),
        23 => old.f23.is_some(),
        24 => old.f24.is_some(),
        25 => old.f25.is_some(),
        26 => old.f26.is_some(),
        27 => old.f27.is_some(),
        28 => old.f28.is_some(),
        29 => old.f29.is_some(),
        30 => old.f30.is_some(),
        _ => false,
    }
}

fn old_ipc_has(old: &OldControlToSupervisor, tag: u32) -> bool {
    match tag {
        1 => old.f1.is_some(),
        2 => old.f2.is_some(),
        3 => old.f3.is_some(),
        4 => old.f4.is_some(),
        5 => old.f5.is_some(),
        6 => old.f6.is_some(),
        7 => old.f7.is_some(),
        8 => old.f8.is_some(),
        9 => old.f9.is_some(),
        10 => old.f10.is_some(),
        11 => old.f11.is_some(),
        12 => old.f12.is_some(),
        13 => old.f13.is_some(),
        14 => old.f14.is_some(),
        15 => old.f15.is_some(),
        _ => false,
    }
}

#[test]
fn frozen_old_command_decoder_sees_no_guarded_arms_but_sees_every_legacy_tag() {
    // Новые номера 31 и 32 старый получатель пропускает целиком: ни один
    // прежний вариант не заполняется, остальные поля читаются как раньше.
    for command in [guarded_start_command(), guarded_input_command()] {
        let old = OldCommand::decode(command.encode_to_vec().as_slice()).unwrap();
        assert_eq!(old.command_id, command.command_id);
        assert_eq!(old.dispatch_attempt, command.dispatch_attempt);
        assert_eq!(old.execution_id, command.execution_id);
        assert_eq!(old.execution_generation, command.execution_generation);
        for tag in 10..=30 {
            assert!(!old_command_has(&old, tag), "tag {tag}");
        }
    }
    // Контроль: каждый прежний номер старый получатель по-прежнему видит.
    for tag in 10..=30 {
        let old = OldCommand::decode(len_field(tag, &[]).as_slice()).unwrap();
        assert!(old_command_has(&old, tag), "tag {tag}");
    }
    // Контроль обратного направления: прежние 10 и 14 новый получатель
    // по-прежнему различает, а не читает как защищённые.
    let legacy10 = Command::decode(len_field(10, &[]).as_slice()).unwrap();
    assert!(matches!(
        legacy10.kind,
        Some(command::Kind::DeliverInput(_))
    ));
    let legacy14 = Command::decode(len_field(14, &[]).as_slice()).unwrap();
    assert!(matches!(
        legacy14.kind,
        Some(command::Kind::StartExecution(_))
    ));
}

#[test]
fn frozen_old_ipc_decoder_sees_no_guarded_arms_but_sees_every_legacy_tag() {
    use canterlot_proto::worker::ipc::{self, control_to_supervisor};
    let start = ipc::ControlToSupervisor {
        msg: Some(control_to_supervisor::Msg::GuardedStart(
            ipc::GuardedStart {
                command: Some(guarded_start_command()),
                grant_nonce: vec![7; 32],
                start_cli: Some(ipc::StartCli::default()),
            },
        )),
    };
    let start_bytes = start.encode_to_vec();
    assert_eq!(&start_bytes[..2], &[0x82, 0x01], "IPC field 16");
    let input = ipc::ControlToSupervisor {
        msg: Some(control_to_supervisor::Msg::GuardedInput(
            ipc::GuardedInput {
                command: Some(guarded_input_command()),
                grant_nonce: vec![7; 32],
            },
        )),
    };
    let input_bytes = input.encode_to_vec();
    assert_eq!(&input_bytes[..2], &[0x8a, 0x01], "IPC field 17");
    for bytes in [start_bytes, input_bytes] {
        let old = OldControlToSupervisor::decode(bytes.as_slice()).unwrap();
        for tag in 1..=15 {
            assert!(!old_ipc_has(&old, tag), "tag {tag}");
        }
    }
    for tag in 1..=15 {
        let old = OldControlToSupervisor::decode(len_field(tag, &[]).as_slice()).unwrap();
        assert!(old_ipc_has(&old, tag), "tag {tag}");
    }
    // Контроль: прежние StartCli (2) и Deliver (3) новый получатель видит.
    let legacy2 = ipc::ControlToSupervisor::decode(len_field(2, &[]).as_slice()).unwrap();
    assert!(matches!(
        legacy2.msg,
        Some(control_to_supervisor::Msg::StartCli(_))
    ));
    let legacy3 = ipc::ControlToSupervisor::decode(len_field(3, &[]).as_slice()).unwrap();
    assert!(matches!(
        legacy3.msg,
        Some(control_to_supervisor::Msg::Deliver(_))
    ));
    // Свои круги тоже целы: защищённые конверты декодируются обратно.
    assert_roundtrip(start);
    assert_roundtrip(input);
}

#[test]
fn guarded_command_wire_numbers_are_31_and_32() {
    let mut start_only = guarded_start_command();
    start_only.command_id.clear();
    start_only.execution_id.clear();
    start_only.dispatch_attempt = 0;
    start_only.execution_generation = 0;
    assert_eq!(&start_only.encode_to_vec()[..2], &[0xfa, 0x01]);
    let mut input_only = guarded_input_command();
    input_only.command_id.clear();
    input_only.execution_id.clear();
    input_only.dispatch_attempt = 0;
    input_only.execution_generation = 0;
    assert_eq!(&input_only.encode_to_vec()[..2], &[0x82, 0x02]);
    assert_roundtrip(guarded_start_command());
    assert_roundtrip(guarded_input_command());
}

#[test]
fn guarded_limits_cover_nested_text_instructions_meta_and_message() {
    use canterlot_proto::limits::MAX_PRESET_TEXT_BYTES;
    use canterlot_proto::worker::v1::{GuardedInput, Instructions, SettingsOverride};
    // Вложенный текст ввода: предел тот же, что у прежнего DeliverInput.
    let mut command = guarded_input_command();
    let Some(command::Kind::GuardedInput(GuardedInput { input, .. })) = &mut command.kind else {
        unreachable!()
    };
    let input = input.as_mut().unwrap();
    input.content = vec![ContentBlock {
        block: Some(content_block::Block::Text(TextBlock {
            text: "x".repeat(MAX_INPUT_TEXT_BYTES + 1),
        })),
    }];
    assert_eq!(
        check_deliver_input(&command),
        Err(LimitError::InputText {
            actual: MAX_INPUT_TEXT_BYTES + 1
        })
    );
    // Инструкции внутри настроек ввода.
    let mut command = guarded_input_command();
    let Some(command::Kind::GuardedInput(GuardedInput { input, .. })) = &mut command.kind else {
        unreachable!()
    };
    let input = input.as_mut().unwrap();
    input.settings = Some(SettingsOverride {
        instructions: Some(Instructions {
            text: "y".repeat(MAX_PRESET_TEXT_BYTES + 1),
            ..Default::default()
        }),
        ..Default::default()
    });
    assert_eq!(
        check_deliver_input(&command),
        Err(LimitError::InstructionsText {
            actual: MAX_PRESET_TEXT_BYTES + 1
        })
    );
    // Мета включает всю обёртку: привязку и конверт команды.
    let mut command = guarded_input_command();
    let Some(command::Kind::GuardedInput(guarded)) = &mut command.kind else {
        unreachable!()
    };
    let text_len = 3;
    guarded.input.as_mut().unwrap().content = vec![ContentBlock {
        block: Some(content_block::Block::Text(TextBlock { text: "abc".into() })),
    }];
    guarded.binding.as_mut().unwrap().child_conversation_id = "c".repeat(MAX_INPUT_META_BYTES);
    let actual = command.encoded_len() - text_len;
    assert!(actual > MAX_INPUT_META_BYTES);
    assert_eq!(
        check_deliver_input(&command),
        Err(LimitError::InputMeta { actual })
    );
    // Инструкции защищённого старта.
    let mut command = guarded_start_command();
    let Some(command::Kind::GuardedStart(guarded)) = &mut command.kind else {
        unreachable!()
    };
    guarded.start.as_mut().unwrap().instructions = Some(Instructions {
        text: "z".repeat(MAX_PRESET_TEXT_BYTES + 1),
        ..Default::default()
    });
    assert_eq!(
        check_deliver_input(&command),
        Err(LimitError::InstructionsText {
            actual: MAX_PRESET_TEXT_BYTES + 1
        })
    );
    // Общий предел сообщения по всей защищённой команде.
    let mut command = guarded_start_command();
    let Some(command::Kind::GuardedStart(guarded)) = &mut command.kind else {
        unreachable!()
    };
    guarded.start.as_mut().unwrap().workdir = "w".repeat(MAX_MESSAGE_BYTES);
    let actual = command.encoded_len();
    assert!(actual > MAX_MESSAGE_BYTES);
    assert_eq!(
        check_deliver_input(&command),
        Err(LimitError::Message { actual })
    );
    // Маленькие защищённые предложения предел проходят.
    assert_eq!(check_deliver_input(&guarded_start_command()), Ok(()));
    assert_eq!(check_deliver_input(&guarded_input_command()), Ok(()));
}

#[test]
fn guarded_debug_redacts_canaries_at_every_level() {
    use canterlot_proto::worker::ipc::{self, control_to_supervisor};
    use canterlot_proto::worker::v1::{GuardedInput, GuardedStart, Instructions};
    let child = "GUARDED_CHILD_CANARY";
    let digest = b"GUARDED_DIGEST_CANARY".to_vec();
    let payload_digest = b"GUARDED_PAYLOAD_CANARY".to_vec();
    let nonce = b"GUARDED_NONCE_CANARY".to_vec();
    let text = "GUARDED_TEXT_CANARY";
    let instructions = "GUARDED_INSTRUCTIONS_CANARY";
    let workdir = "/private/GUARDED_WORKDIR_CANARY";
    let profile = "GUARDED_PROFILE_CANARY";
    let binding = canterlot_proto::worker::v1::NativeChildBinding {
        child_conversation_id: child.into(),
        recipe_sha256: digest.clone(),
        payload_sha256: payload_digest.clone(),
    };
    let guarded_start = GuardedStart {
        binding: Some(binding.clone()),
        start: Some(StartExecution {
            workdir: workdir.into(),
            instructions: Some(Instructions {
                text: instructions.into(),
                ..Default::default()
            }),
            ..Default::default()
        }),
    };
    let start_command = Command {
        command_id: "019a1b10-0000-7000-8000-000000000001".into(),
        kind: Some(command::Kind::GuardedStart(guarded_start.clone())),
        ..Default::default()
    };
    let guarded_input = GuardedInput {
        binding: Some(binding.clone()),
        input: Some(DeliverInput {
            content: vec![ContentBlock {
                block: Some(content_block::Block::Text(TextBlock { text: text.into() })),
            }],
            settings: Some(canterlot_proto::worker::v1::SettingsOverride {
                instructions: Some(Instructions {
                    text: instructions.into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
    };
    let input_command = Command {
        command_id: "019a1b10-0000-7000-8000-000000000001".into(),
        kind: Some(command::Kind::GuardedInput(guarded_input.clone())),
        ..Default::default()
    };
    let ipc_start = ipc::GuardedStart {
        command: Some(start_command.clone()),
        grant_nonce: nonce.clone(),
        start_cli: Some(ipc::StartCli {
            profile: profile.into(),
            workdir: workdir.into(),
            ..Default::default()
        }),
    };
    let ipc_envelope_start = ipc::ControlToSupervisor {
        msg: Some(control_to_supervisor::Msg::GuardedStart(ipc_start.clone())),
    };
    let ipc_input = ipc::GuardedInput {
        command: Some(input_command.clone()),
        grant_nonce: nonce.clone(),
    };
    let ipc_envelope_input = ipc::ControlToSupervisor {
        msg: Some(control_to_supervisor::Msg::GuardedInput(ipc_input.clone())),
    };
    let digest_debug = format!("{digest:?}");
    let payload_debug = format!("{payload_digest:?}");
    let nonce_debug = format!("{nonce:?}");
    for debug in [
        format!("{binding:?}"),
        format!("{guarded_start:?}"),
        format!("{guarded_input:?}"),
        format!("{start_command:?}"),
        format!("{input_command:?}"),
        format!("{ipc_start:?}"),
        format!("{ipc_input:?}"),
        format!("{ipc_envelope_start:?}"),
        format!("{ipc_envelope_input:?}"),
    ] {
        for canary in [child, text, instructions, workdir, profile, "GUARDED"] {
            assert!(!debug.contains(canary), "{canary} leaked into {debug}");
        }
        assert!(!debug.contains(&digest_debug), "digest leaked into {debug}");
        assert!(
            !debug.contains(&payload_debug),
            "payload digest leaked into {debug}"
        );
        assert!(!debug.contains(&nonce_debug), "nonce leaked into {debug}");
        assert!(debug.contains("_bytes"), "lengths are shown in {debug}");
    }
}
