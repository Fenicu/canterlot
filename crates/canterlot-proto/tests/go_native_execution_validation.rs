use prost::Message;

use canterlot_proto::{
    go_native_execution::{
        CAPABILITY_GO_NATIVE_EXECUTION_V1, execution_capability, hub_accepts_offer,
        hub_worker_capability, is_native_command, valid_binding, valid_command, valid_compact,
        valid_input, valid_ipc_compact, valid_ipc_deliver, valid_ipc_start, valid_start,
        valid_steer, worker_supervisor_capability,
    },
    limits::{
        IPC_CAP_GO_NATIVE_EXECUTION_V1, IPC_CAPABILITIES, LimitError, MAX_ATTACHMENT_BYTES,
        MAX_INPUT_META_BYTES, MAX_INPUT_TEXT_BYTES, MAX_MESSAGE_BYTES, MAX_PRESET_TEXT_BYTES,
        check_deliver_input,
    },
    release::ReleaseGates,
    worker::{
        ipc::{self, control_to_supervisor},
        v1::{
            AttachmentRef, Command, CompactSession, ContentBlock, DeliverInput, GoNativeCompact,
            GoNativeExecutionBinding, GoNativeInput, GoNativeStart, GoNativeSteer, GoPricing,
            Instructions, SettingsOverride, StartExecution, SteerInput, TextBlock, command,
            content_block,
        },
    },
};

fn id(slot: u8) -> String {
    format!("00000000-0000-0000-0000-{slot:012x}")
}

fn binding(harness: &str) -> GoNativeExecutionBinding {
    let n = if harness == "opencode" { 0x20 } else { 0x40 };
    GoNativeExecutionBinding {
        profile_name: "open-launch".into(),
        harness: harness.into(),
        native_profile_id: id(n),
        native_revision: id(n + 1),
        usage_source: "reader-open".into(),
        source_profile_id: id(n + 2),
        source_binding_revision: id(n + 3),
        account_revision: i64::from(n) + 4,
        pair_generation: i64::from(n) + 5,
        approval_request_id: id(n + 6),
        restore_generation: id(0x10),
        target_machine_id: id(0x11),
        model: "opencode-go/mock-paid".into(),
        pricing: GoPricing::Paid as i32,
    }
}

const COMMAND: &str = "00000000-0000-0000-0000-000000000001";
const EXECUTION: &str = "00000000-0000-0000-0000-000000000002";
const CONVERSATION: &str = "00000000-0000-0000-0000-000000000003";
const INPUT: &str = "00000000-0000-0000-0000-000000000004";
const RUNNING: &str = "00000000-0000-0000-0000-000000000005";
const ATTEMPT: u32 = 3;
const GENERATION: u64 = 4;

fn start(binding: &GoNativeExecutionBinding) -> StartExecution {
    StartExecution {
        conversation_id: CONVERSATION.into(),
        harness: binding.harness.clone(),
        native_conversation_id: String::new(),
        model: binding.model.clone(),
        effort: "high".into(),
        ..Default::default()
    }
}

fn input(binding: &GoNativeExecutionBinding) -> DeliverInput {
    DeliverInput {
        input_id: INPUT.into(),
        conversation_id: CONVERSATION.into(),
        content: vec![ContentBlock {
            block: Some(content_block::Block::Text(TextBlock {
                text: "Synthetic input".into(),
            })),
        }],
        settings: Some(SettingsOverride {
            model: binding.model.clone(),
            effort: "medium".into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn steer(binding: &GoNativeExecutionBinding) -> SteerInput {
    let input = input(binding);
    SteerInput {
        input_id: input.input_id,
        conversation_id: input.conversation_id,
        content: input.content,
        settings: input.settings,
        expected_running_command_id: RUNNING.into(),
    }
}

fn native_command(kind: command::Kind) -> Command {
    Command {
        command_id: COMMAND.into(),
        dispatch_attempt: ATTEMPT,
        execution_id: EXECUTION.into(),
        execution_generation: GENERATION,
        kind: Some(kind),
    }
}

fn native_start(binding: &GoNativeExecutionBinding) -> Command {
    native_command(command::Kind::GoNativeStart(GoNativeStart {
        binding: Some(binding.clone()),
        start: Some(start(binding)),
    }))
}

fn native_input(binding: &GoNativeExecutionBinding) -> Command {
    native_command(command::Kind::GoNativeInput(GoNativeInput {
        binding: Some(binding.clone()),
        input: Some(input(binding)),
    }))
}

fn native_steer(binding: &GoNativeExecutionBinding) -> Command {
    native_command(command::Kind::GoNativeSteer(GoNativeSteer {
        binding: Some(binding.clone()),
        steer: Some(steer(binding)),
    }))
}

fn native_compact(binding: &GoNativeExecutionBinding) -> Command {
    native_command(command::Kind::GoNativeCompact(GoNativeCompact {
        binding: Some(binding.clone()),
        compact: Some(CompactSession {}),
    }))
}

fn start_cli(start: &StartExecution) -> ipc::StartCli {
    ipc::StartCli {
        profile: start.harness.clone(),
        workdir: start.workdir.clone(),
        native_conversation_id: start.native_conversation_id.clone(),
        model: start.model.clone(),
        effort: start.effort.clone(),
        permission_mode: start.permission_mode.clone(),
        instructions: start.instructions.clone(),
        isolate_mcp: start.isolate_mcp,
        fork_from_native: start.fork_from_native.clone(),
        canterlot_mcp: start.canterlot_mcp.clone(),
        disable_claude_auto_memory: start.disable_claude_auto_memory,
        fork_recipe: start.fork_recipe.clone(),
        fork_at_v1: start.fork_at,
        ..Default::default()
    }
}

fn ipc_start(binding: &GoNativeExecutionBinding) -> ipc::GoNativeStart {
    let command = native_start(binding);
    let start_execution = match &command.kind {
        Some(command::Kind::GoNativeStart(value)) => value.start.clone().unwrap(),
        _ => unreachable!(),
    };
    ipc::GoNativeStart {
        binding: Some(binding.clone()),
        start: Some(start_cli(&start_execution)),
        command: Some(command),
    }
}

fn ipc_deliver(binding: &GoNativeExecutionBinding, command: Command) -> ipc::GoNativeDeliver {
    ipc::GoNativeDeliver {
        binding: Some(binding.clone()),
        deliver: Some(ipc::Deliver {
            command: Some(command),
            files: Vec::new(),
        }),
    }
}

fn ipc_compact(binding: &GoNativeExecutionBinding) -> ipc::GoNativeCompact {
    ipc::GoNativeCompact {
        binding: Some(binding.clone()),
        compact: Some(ipc::CompactRequest {
            command_id: COMMAND.into(),
            dispatch_attempt: ATTEMPT,
        }),
        command: Some(native_compact(binding)),
    }
}

fn attachment() -> AttachmentRef {
    AttachmentRef {
        attachment_id: id(0x30),
        name: "note.txt".into(),
        mime: "text/plain".into(),
        size: 12,
        sha256: "a".repeat(64),
        image: false,
    }
}

#[test]
fn native_binding_rejects_invalid_fields() {
    let good = binding("opencode");
    assert!(valid_binding(&good));
    assert!(valid_binding(&binding("pi")));

    macro_rules! reject {
        ($field:ident, $value:expr) => {{
            let mut bad = good.clone();
            bad.$field = $value;
            assert!(
                !valid_binding(&bad),
                "field {} accepted {:?}",
                stringify!($field),
                bad.$field
            );
        }};
    }
    reject!(profile_name, String::new());
    reject!(profile_name, "Bad".into());
    reject!(profile_name, "a".repeat(41));
    reject!(harness, "claude_code".into());
    reject!(native_profile_id, "BAD-ID".into());
    reject!(
        native_profile_id,
        format!("00000000-0000-0000-0000-{:012x}", 0)
    );
    reject!(native_profile_id, id(0x2a).to_uppercase());
    reject!(native_revision, "not-a-uuid".into());
    reject!(usage_source, "Bad".into());
    reject!(source_profile_id, "short".into());
    reject!(source_binding_revision, "short".into());
    reject!(account_revision, 0);
    reject!(account_revision, -1);
    reject!(pair_generation, 0);
    reject!(pair_generation, -5);
    reject!(approval_request_id, String::new());
    reject!(restore_generation, "x".into());
    reject!(target_machine_id, "x".into());
    reject!(model, "gpt-5".into());
    reject!(model, "opencode-go/a/b".into());
    reject!(model, "opencode-go/*".into());
    reject!(pricing, GoPricing::Unspecified as i32);
    reject!(pricing, 99);

    assert!(!valid_binding(&GoNativeExecutionBinding::default()));
}

#[test]
fn native_operations_validate_inner_shape_and_effective_model() {
    let b = binding("opencode");
    assert!(valid_start(&GoNativeStart {
        binding: Some(b.clone()),
        start: Some(start(&b)),
    }));
    assert!(valid_input(&GoNativeInput {
        binding: Some(b.clone()),
        input: Some(input(&b)),
    }));
    assert!(valid_steer(&GoNativeSteer {
        binding: Some(b.clone()),
        steer: Some(steer(&b)),
    }));
    assert!(valid_compact(&GoNativeCompact {
        binding: Some(b.clone()),
        compact: Some(CompactSession {}),
    }));

    assert!(!valid_start(&GoNativeStart {
        binding: None,
        start: Some(start(&b)),
    }));
    assert!(!valid_start(&GoNativeStart {
        binding: Some(b.clone()),
        start: None,
    }));
    let mut mismatched = start(&b);
    mismatched.harness = "pi".into();
    assert!(!valid_start(&GoNativeStart {
        binding: Some(b.clone()),
        start: Some(mismatched),
    }));
    let mut mismatched = start(&b);
    mismatched.model = "opencode-go/other".into();
    assert!(!valid_start(&GoNativeStart {
        binding: Some(b.clone()),
        start: Some(mismatched),
    }));
    let mut mismatched = start(&b);
    mismatched.conversation_id = "not-a-uuid".into();
    assert!(!valid_start(&GoNativeStart {
        binding: Some(b.clone()),
        start: Some(mismatched),
    }));
    assert!(!valid_input(&GoNativeInput {
        binding: Some(b.clone()),
        input: None,
    }));
    let mut wrong_model = input(&b);
    wrong_model.settings.as_mut().unwrap().model = "opencode-go/other".into();
    assert!(!valid_input(&GoNativeInput {
        binding: Some(b.clone()),
        input: Some(wrong_model),
    }));
    let mut bad_settings = input(&b);
    bad_settings.settings = Some(SettingsOverride {
        instructions: Some(Instructions {
            text: "x".repeat(MAX_PRESET_TEXT_BYTES + 1),
            ..Default::default()
        }),
        ..Default::default()
    });
    assert!(!valid_input(&GoNativeInput {
        binding: Some(b.clone()),
        input: Some(bad_settings),
    }));
    assert!(!valid_steer(&GoNativeSteer {
        binding: Some(b.clone()),
        steer: None,
    }));
    let mut bad_steer = steer(&b);
    bad_steer.expected_running_command_id = String::new();
    assert!(!valid_steer(&GoNativeSteer {
        binding: Some(b.clone()),
        steer: Some(bad_steer),
    }));
    assert!(!valid_compact(&GoNativeCompact {
        binding: Some(b.clone()),
        compact: None,
    }));
    assert!(!valid_compact(&GoNativeCompact {
        binding: None,
        compact: Some(CompactSession {}),
    }));
}

#[test]
fn native_content_attachments_and_sizes_are_bounded() {
    let b = binding("opencode");
    let mut with_attachment = input(&b);
    let reference = attachment();
    with_attachment.content.push(ContentBlock {
        block: Some(content_block::Block::Attachment(reference.clone())),
    });
    assert!(valid_input(&GoNativeInput {
        binding: Some(b.clone()),
        input: Some(with_attachment.clone()),
    }));

    for bad in [
        AttachmentRef {
            attachment_id: "bad".into(),
            ..reference.clone()
        },
        AttachmentRef {
            name: String::new(),
            ..reference.clone()
        },
        AttachmentRef {
            name: "x".repeat(256),
            ..reference.clone()
        },
        AttachmentRef {
            mime: "TEXT/PLAIN".into(),
            ..reference.clone()
        },
        AttachmentRef {
            size: MAX_ATTACHMENT_BYTES + 1,
            ..reference.clone()
        },
        AttachmentRef {
            sha256: "a".repeat(63),
            ..reference.clone()
        },
        AttachmentRef {
            sha256: "A".repeat(64),
            ..reference.clone()
        },
    ] {
        let mut bad_input = input(&b);
        bad_input.content = vec![ContentBlock {
            block: Some(content_block::Block::Attachment(bad)),
        }];
        assert!(!valid_input(&GoNativeInput {
            binding: Some(b.clone()),
            input: Some(bad_input),
        }));
    }
    let mut too_many = input(&b);
    too_many.content = (0..=10)
        .map(|_| ContentBlock {
            block: Some(content_block::Block::Attachment(reference.clone())),
        })
        .collect();
    assert!(!valid_input(&GoNativeInput {
        binding: Some(b.clone()),
        input: Some(too_many),
    }));
    let mut none_block = input(&b);
    none_block.content = vec![ContentBlock::default()];
    assert!(!valid_input(&GoNativeInput {
        binding: Some(b.clone()),
        input: Some(none_block),
    }));
    assert!(!valid_command(&Command {
        command_id: "bad".into(),
        ..native_input(&b)
    }));
    assert!(!valid_command(&Command {
        dispatch_attempt: 0,
        ..native_input(&b)
    }));
    assert!(!valid_command(&Command {
        dispatch_attempt: u32::MAX,
        ..native_input(&b)
    }));
    assert!(!valid_command(&Command {
        execution_id: "bad".into(),
        ..native_input(&b)
    }));
    assert!(!valid_command(&Command {
        execution_generation: 0,
        ..native_input(&b)
    }));
    assert!(!valid_command(&Command {
        kind: None,
        ..native_input(&b)
    }));
    assert!(!valid_command(&Command {
        kind: Some(command::Kind::DeliverInput(input(&b))),
        ..native_input(&b)
    }));
    assert!(is_native_command(&native_start(&b)));
    assert!(is_native_command(&native_compact(&b)));
    assert!(!is_native_command(&Command {
        kind: Some(command::Kind::DeliverInput(input(&b))),
        ..native_input(&b)
    }));
}

#[test]
fn native_limits_include_wrapped_text_instructions_meta_and_message() {
    let b = binding("opencode");
    let mut cmd = native_start(&b);
    let Some(command::Kind::GoNativeStart(value)) = &mut cmd.kind else {
        unreachable!()
    };
    value.start.as_mut().unwrap().instructions = Some(Instructions {
        text: "z".repeat(MAX_PRESET_TEXT_BYTES + 1),
        ..Default::default()
    });
    assert_eq!(
        check_deliver_input(&cmd),
        Err(LimitError::InstructionsText {
            actual: MAX_PRESET_TEXT_BYTES + 1
        })
    );

    for mut cmd in [native_input(&b), native_steer(&b)] {
        {
            let (content, _) = match &mut cmd.kind {
                Some(command::Kind::GoNativeInput(value)) => {
                    let input = value.input.as_mut().unwrap();
                    (&mut input.content, &mut input.settings)
                }
                Some(command::Kind::GoNativeSteer(value)) => {
                    let steer = value.steer.as_mut().unwrap();
                    (&mut steer.content, &mut steer.settings)
                }
                _ => unreachable!(),
            };
            *content = vec![ContentBlock {
                block: Some(content_block::Block::Text(TextBlock {
                    text: "x".repeat(MAX_INPUT_TEXT_BYTES + 1),
                })),
            }];
        }
        assert_eq!(
            check_deliver_input(&cmd),
            Err(LimitError::InputText {
                actual: MAX_INPUT_TEXT_BYTES + 1
            })
        );
        {
            let (content, settings) = match &mut cmd.kind {
                Some(command::Kind::GoNativeInput(value)) => {
                    let input = value.input.as_mut().unwrap();
                    (&mut input.content, &mut input.settings)
                }
                Some(command::Kind::GoNativeSteer(value)) => {
                    let steer = value.steer.as_mut().unwrap();
                    (&mut steer.content, &mut steer.settings)
                }
                _ => unreachable!(),
            };
            *content = vec![ContentBlock {
                block: Some(content_block::Block::Text(TextBlock { text: "ok".into() })),
            }];
            *settings = Some(SettingsOverride {
                instructions: Some(Instructions {
                    text: "y".repeat(MAX_PRESET_TEXT_BYTES + 1),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        assert_eq!(
            check_deliver_input(&cmd),
            Err(LimitError::InstructionsText {
                actual: MAX_PRESET_TEXT_BYTES + 1
            })
        );
    }

    let mut cmd = native_input(&b);
    let Some(command::Kind::GoNativeInput(value)) = &mut cmd.kind else {
        unreachable!()
    };
    value.input.as_mut().unwrap().content = vec![ContentBlock {
        block: Some(content_block::Block::Text(TextBlock { text: "abc".into() })),
    }];
    cmd.command_id = "c".repeat(MAX_INPUT_META_BYTES);
    let actual = cmd.encoded_len() - 3;
    assert!(actual > MAX_INPUT_META_BYTES);
    assert_eq!(
        check_deliver_input(&cmd),
        Err(LimitError::InputMeta { actual })
    );

    let mut cmd = native_start(&b);
    let Some(command::Kind::GoNativeStart(value)) = &mut cmd.kind else {
        unreachable!()
    };
    value.start.as_mut().unwrap().workdir = "w".repeat(MAX_MESSAGE_BYTES);
    let actual = cmd.encoded_len();
    assert!(actual > MAX_MESSAGE_BYTES);
    assert_eq!(
        check_deliver_input(&cmd),
        Err(LimitError::Message { actual })
    );

    assert_eq!(check_deliver_input(&native_start(&b)), Ok(()));
    assert_eq!(check_deliver_input(&native_input(&b)), Ok(()));
    assert_eq!(check_deliver_input(&native_steer(&b)), Ok(()));
    assert_eq!(check_deliver_input(&native_compact(&b)), Ok(()));
}

#[test]
fn native_ipc_start_checks_binding_identity_projection_and_envelope_size() {
    let b = binding("opencode");
    let good = ipc_start(&b);
    assert!(valid_ipc_start(&good));
    assert!(good.command.as_ref().unwrap().kind.is_some());

    let mut bad = good.clone();
    bad.binding = Some(binding("pi"));
    assert!(!valid_ipc_start(&bad));
    let mut bad = good.clone();
    bad.binding = None;
    assert!(!valid_ipc_start(&bad));
    let mut bad = good.clone();
    bad.start = None;
    assert!(!valid_ipc_start(&bad));
    let mut bad = good.clone();
    bad.command = None;
    assert!(!valid_ipc_start(&bad));
    let mut bad = good.clone();
    bad.command = Some(native_input(&b));
    assert!(!valid_ipc_start(&bad));
    let mut bad = good.clone();
    let Some(command::Kind::GoNativeStart(value)) = &mut bad.command.as_mut().unwrap().kind else {
        unreachable!()
    };
    value.binding = Some(binding("pi"));
    assert!(!valid_ipc_start(&bad));
    let mut bad = good.clone();
    let Some(command::Kind::GoNativeStart(value)) = &mut bad.command.as_mut().unwrap().kind else {
        unreachable!()
    };
    value.start.as_mut().unwrap().model = "opencode-go/other".into();
    assert!(!valid_ipc_start(&bad));

    let cases: &[fn(&mut ipc::StartCli)] = &[
        |cli| cli.profile = "pi".into(),
        |cli| cli.workdir = "/changed".into(),
        |cli| cli.native_conversation_id = id(0x99),
        |cli| cli.model = "opencode-go/other".into(),
        |cli| cli.effort = "low".into(),
        |cli| cli.permission_mode = "read_only".into(),
        |cli| cli.instructions = Some(Instructions::default()),
        |cli| cli.isolate_mcp = true,
        |cli| cli.fork_from_native = id(0x98),
        |cli| cli.canterlot_mcp = "side".into(),
        |cli| cli.disable_claude_auto_memory = true,
        |cli| cli.fork_recipe = Some(canterlot_proto::worker::v1::ForkRecipe::default()),
        |cli| cli.fork_at_v1 = true,
        |cli| cli.source_workdir = "/src".into(),
        |cli| cli.pilot_v1 = true,
        |cli| cli.todo_v1 = true,
        |cli| cli.compact_v1 = true,
        |cli| cli.background_v1 = true,
        |cli| cli.session_tools_v1 = true,
        |cli| cli.mcp_servers_v1 = true,
        |cli| cli.send_now_v1 = true,
        |cli| cli.prompt_suggestions = true,
        |cli| cli.inline_suggestion_revision = 7,
        |cli| cli.multiple_choice_root = true,
    ];
    for change in cases {
        let mut bad = good.clone();
        change(bad.start.as_mut().unwrap());
        assert!(!valid_ipc_start(&bad));
    }

    let mut flagged = good.clone();
    let start_execution = match &mut flagged.command.as_mut().unwrap().kind {
        Some(command::Kind::GoNativeStart(value)) => value.start.as_mut().unwrap(),
        _ => unreachable!(),
    };
    start_execution.capabilities = vec!["pilot_v1".into(), "compact_v1".into()];
    flagged.start.as_mut().unwrap().pilot_v1 = true;
    flagged.start.as_mut().unwrap().compact_v1 = true;
    assert!(valid_ipc_start(&flagged));

    let mut oversized = good.clone();
    let start_execution = match &mut oversized.command.as_mut().unwrap().kind {
        Some(command::Kind::GoNativeStart(value)) => value.start.as_mut().unwrap(),
        _ => unreachable!(),
    };
    start_execution.fork_from_native = "x".repeat(600_000);
    oversized.start.as_mut().unwrap().fork_from_native = "x".repeat(600_000);
    assert!(valid_command(oversized.command.as_ref().unwrap()));
    assert!(!valid_ipc_start(&oversized));
    assert!(oversized.encoded_len() > 1_048_576);
}

#[test]
fn native_ipc_deliver_and_compact_check_files_binding_and_identity() {
    let b = binding("opencode");
    let input = native_input(&b);
    let good = ipc_deliver(&b, input.clone());
    assert!(valid_ipc_deliver(&good));
    assert!(valid_ipc_deliver(&ipc_deliver(&b, native_steer(&b))));

    let mut bad = good.clone();
    bad.binding = Some(binding("pi"));
    assert!(!valid_ipc_deliver(&bad));
    let mut bad = good.clone();
    bad.deliver.as_mut().unwrap().command = Some(native_compact(&b));
    assert!(!valid_ipc_deliver(&bad));
    let mut bad = good.clone();
    bad.deliver.as_mut().unwrap().command = Some(command_without_kind(&input));
    assert!(!valid_ipc_deliver(&bad));
    let mut bad = good.clone();
    bad.deliver.as_mut().unwrap().files = vec![ipc::LocalFile {
        path: "/tmp/a".into(),
        name: "note.txt".into(),
        mime: "text/plain".into(),
        size: 12,
        image: false,
    }];
    assert!(!valid_ipc_deliver(&bad));

    let reference = attachment();
    let mut attached = input.clone();
    let Some(command::Kind::GoNativeInput(value)) = &mut attached.kind else {
        unreachable!()
    };
    value.input.as_mut().unwrap().content.push(ContentBlock {
        block: Some(content_block::Block::Attachment(reference.clone())),
    });
    let mut with_file = ipc_deliver(&b, attached.clone());
    with_file.deliver.as_mut().unwrap().files = vec![ipc::LocalFile {
        path: "/tmp/note.txt".into(),
        name: reference.name.clone(),
        mime: reference.mime.clone(),
        size: reference.size,
        image: reference.image,
    }];
    assert!(valid_ipc_deliver(&with_file));
    for bad_file in [
        ipc::LocalFile {
            path: String::new(),
            ..with_file.deliver.as_ref().unwrap().files[0].clone()
        },
        ipc::LocalFile {
            name: "other.txt".into(),
            ..with_file.deliver.as_ref().unwrap().files[0].clone()
        },
        ipc::LocalFile {
            mime: "text/html".into(),
            ..with_file.deliver.as_ref().unwrap().files[0].clone()
        },
        ipc::LocalFile {
            size: 13,
            ..with_file.deliver.as_ref().unwrap().files[0].clone()
        },
        ipc::LocalFile {
            size: MAX_ATTACHMENT_BYTES + 1,
            ..with_file.deliver.as_ref().unwrap().files[0].clone()
        },
    ] {
        let mut bad = with_file.clone();
        bad.deliver.as_mut().unwrap().files[0] = bad_file;
        assert!(!valid_ipc_deliver(&bad));
    }

    let good_compact = ipc_compact(&b);
    assert!(valid_ipc_compact(&good_compact));
    let mut bad = good_compact.clone();
    bad.compact.as_mut().unwrap().command_id = id(0x77);
    assert!(!valid_ipc_compact(&bad));
    let mut bad = good_compact.clone();
    bad.compact.as_mut().unwrap().dispatch_attempt += 1;
    assert!(!valid_ipc_compact(&bad));
    let mut bad = good_compact.clone();
    bad.command = Some(native_start(&b));
    assert!(!valid_ipc_compact(&bad));
    let mut bad = good_compact.clone();
    bad.binding = Some(binding("pi"));
    assert!(!valid_ipc_compact(&bad));
    let mut bad = good_compact.clone();
    bad.compact = None;
    assert!(!valid_ipc_compact(&bad));
}

fn command_without_kind(base: &Command) -> Command {
    Command {
        kind: None,
        ..base.clone()
    }
}

#[test]
fn native_debug_redacts_binding_text_paths_instructions_and_commands() {
    let canary = "NATIVE_DEBUG_CANARY";
    let mut b = binding("opencode");
    b.profile_name = "canary-profile".into();
    b.native_profile_id = format!("{canary}-native-id");
    b.usage_source = "canary-usage".into();
    b.model = "opencode-go/canary-model".into();
    let mut start = start(&b);
    start.workdir = format!("/srv/{canary}/work");
    start.instructions = Some(Instructions {
        text: format!("{canary}-instructions"),
        ..Default::default()
    });
    let mut input_value = input(&b);
    input_value.content = vec![ContentBlock {
        block: Some(content_block::Block::Text(TextBlock {
            text: format!("{canary}-text"),
        })),
    }];
    input_value.settings.as_mut().unwrap().instructions = Some(Instructions {
        text: format!("{canary}-settings"),
        ..Default::default()
    });
    let mut steer_value = steer(&b);
    steer_value.content = input_value.content.clone();
    let command = native_command(command::Kind::GoNativeStart(GoNativeStart {
        binding: Some(b.clone()),
        start: Some(start.clone()),
    }));
    let mut ipc_start = ipc_start(&b);
    ipc_start.command = Some(command.clone());
    let mut ipc_deliver = ipc_deliver(
        &b,
        native_command(command::Kind::GoNativeInput(GoNativeInput {
            binding: Some(b.clone()),
            input: Some(input_value),
        })),
    );
    ipc_deliver.deliver.as_mut().unwrap().files = vec![ipc::LocalFile {
        path: format!("/srv/{canary}/file"),
        name: format!("{canary}.txt"),
        mime: "text/plain".into(),
        size: 7,
        image: false,
    }];
    let compact = native_command(command::Kind::GoNativeSteer(GoNativeSteer {
        binding: Some(b.clone()),
        steer: Some(steer_value),
    }));
    let debug = format!(
        "{command:?} {ipc_start:?} {ipc_deliver:?} {compact:?} {:?}",
        ipc_compact(&b),
    );
    assert!(!debug.contains(canary), "{debug}");
    assert!(!debug.contains("opencode-go/canary-model"), "{debug}");
    assert!(!debug.contains("/srv/"), "{debug}");
    let compact_debug = format!(
        "{:?}",
        native_command(command::Kind::GoNativeCompact(GoNativeCompact {
            binding: Some(b),
            compact: Some(CompactSession {}),
        }))
    );
    assert!(!compact_debug.contains("canary"));
    let control = control_to_supervisor::Msg::GoNativeStart(ipc_start);
    assert!(!format!("{control:?}").contains(canary));
}

#[test]
fn released_native_capability_requires_both_current_links() {
    assert!(ReleaseGates::RELEASE.go_native_execution());
    assert!(IPC_CAPABILITIES.contains(&IPC_CAP_GO_NATIVE_EXECUTION_V1));
    assert_eq!(
        CAPABILITY_GO_NATIVE_EXECUTION_V1,
        IPC_CAP_GO_NATIVE_EXECUTION_V1
    );
    assert!(!hub_accepts_offer(false, true));
    assert!(!hub_accepts_offer(true, false));
    assert!(hub_accepts_offer(true, true));

    let native = vec![CAPABILITY_GO_NATIVE_EXECUTION_V1.to_owned()];
    let release = ReleaseGates::RELEASE;
    assert!(hub_worker_capability(release, true, &native));
    assert!(worker_supervisor_capability(release, &native));
    assert!(execution_capability(release, true, &native, &native));
    assert!(!execution_capability(release, false, &native, &native));
    assert!(!execution_capability(release, true, &[], &native));
    assert!(!execution_capability(release, true, &native, &[]));
}

#[cfg(feature = "test-seams")]
#[test]
fn enabled_native_capability_requires_both_current_links() {
    use canterlot_proto::{
        go_native_execution::PRIOR_GO_CAPABILITIES,
        limits::{IPC_CAP_COMPACT, IPC_CAP_GO_EXECUTION_V1, IPC_CAP_STEER},
    };

    let old: Vec<String> = PRIOR_GO_CAPABILITIES
        .iter()
        .map(|value| (*value).to_owned())
        .collect();
    let old_ipc = vec![
        IPC_CAP_GO_EXECUTION_V1.to_owned(),
        IPC_CAP_COMPACT.to_owned(),
        IPC_CAP_STEER.to_owned(),
    ];
    let native = vec![CAPABILITY_GO_NATIVE_EXECUTION_V1.to_owned()];
    let both = vec![
        "go_execution_v1".to_owned(),
        "go_native_catalog_v1".to_owned(),
        "compact_v1".to_owned(),
        "steer_v1".to_owned(),
        CAPABILITY_GO_NATIVE_EXECUTION_V1.to_owned(),
    ];
    let previous = ReleaseGates::tests_without_go_native_execution();
    assert!(!hub_worker_capability(previous, true, &native));
    assert!(!worker_supervisor_capability(previous, &native));
    assert!(!execution_capability(previous, true, &native, &native));
    let native_only = ReleaseGates::tests_with_go_native_execution();

    assert!(!hub_worker_capability(native_only, true, &old));
    assert!(!hub_worker_capability(native_only, false, &native));
    assert!(hub_worker_capability(native_only, true, &native));
    assert!(hub_worker_capability(native_only, true, &both));
    assert!(!worker_supervisor_capability(native_only, &old_ipc));
    assert!(worker_supervisor_capability(native_only, &native));
    assert!(!worker_supervisor_capability(native_only, &both[..4]));

    assert!(!execution_capability(native_only, true, &native, &old_ipc));
    assert!(!execution_capability(native_only, true, &old, &native));
    assert!(execution_capability(native_only, true, &native, &native));
}

#[path = "readiness/cases.rs"]
mod readiness;

#[path = "readiness/reconcile.rs"]
mod reconcile;
