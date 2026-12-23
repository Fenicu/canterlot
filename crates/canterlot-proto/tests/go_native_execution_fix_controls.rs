use canterlot_proto::{
    go_native_execution::{valid_command, valid_ipc_deliver, valid_ipc_start},
    limits::MAX_ATTACHMENT_NAME_BYTES,
    worker::{
        ipc::{self, control_to_supervisor},
        v1::{
            AttachmentRef, Command, ContentBlock, DeliverInput, GoNativeExecutionBinding,
            GoNativeInput, GoNativeStart, GoPricing, StartExecution, WorktreeSpec, command,
            content_block,
        },
    },
};

fn id(slot: u8) -> String {
    format!("00000000-0000-0000-0000-{slot:012x}")
}

fn binding(harness: &str) -> GoNativeExecutionBinding {
    GoNativeExecutionBinding {
        profile_name: "demo-native".into(),
        harness: harness.into(),
        native_profile_id: id(1),
        native_revision: id(2),
        usage_source: "demo-reader".into(),
        source_profile_id: id(3),
        source_binding_revision: id(4),
        account_revision: 1,
        pair_generation: 2,
        approval_request_id: id(5),
        restore_generation: id(6),
        target_machine_id: id(7),
        model: "opencode-go/demo".into(),
        pricing: GoPricing::Paid as i32,
    }
}

fn command(kind: command::Kind) -> Command {
    Command {
        command_id: id(8),
        execution_id: id(9),
        dispatch_attempt: 1,
        execution_generation: 1,
        kind: Some(kind),
    }
}

fn launch(harness: &str, native_id: &str) -> ipc::GoNativeStart {
    let binding = binding(harness);
    let start = StartExecution {
        conversation_id: id(10),
        harness: harness.into(),
        workdir: "/srv/demo".into(),
        native_conversation_id: native_id.into(),
        model: binding.model.clone(),
        ..Default::default()
    };
    ipc::GoNativeStart {
        start: Some(ipc::StartCli {
            profile: start.harness.clone(),
            workdir: start.workdir.clone(),
            native_conversation_id: start.native_conversation_id.clone(),
            model: start.model.clone(),
            ..Default::default()
        }),
        command: Some(command(command::Kind::GoNativeStart(GoNativeStart {
            binding: Some(binding.clone()),
            start: Some(start),
        }))),
        binding: Some(binding),
    }
}

fn accepted(harness: &str, native: &str) -> (bool, bool) {
    let value = launch(harness, native);
    (
        valid_command(value.command.as_ref().unwrap()),
        valid_ipc_start(&value),
    )
}

#[test]
fn native_resume_ids_reject_traversal_controls_and_bad_shapes() {
    for bad in [
        "/srv/sessions/../t_demo.jsonl",
        "/srv/./t_demo.jsonl",
        "relative/t_demo.jsonl",
        "/srv//t_demo.jsonl",
        "/srv/sessions/t_demo.jsonl/",
        "/srv/sessions/t_demo\u{7}.jsonl",
        "/srv/sessions/t_demo.jsonl\u{1b}",
        "/srv/sessions/t\\demo.jsonl",
    ] {
        assert_eq!(accepted("pi", bad), (false, false), "{bad:?}");
    }
    assert_eq!(accepted("pi", "/srv/sessions/t_demo.jsonl"), (true, true));
    let long = format!("ses_{}", "a".repeat(201));
    for bad in [
        "ses_",
        "ses_bad/path",
        "ses_bad?path",
        "ses_demo.uuid",
        long.as_str(),
    ] {
        assert_eq!(accepted("opencode", bad), (false, false), "{bad:?}");
    }
    assert_eq!(accepted("opencode", "ses_demo"), (true, true));
}

fn delivery(ref_name: &str, file_name: &str) -> ipc::GoNativeDeliver {
    let binding = binding("opencode");
    let reference = AttachmentRef {
        attachment_id: id(12),
        name: ref_name.into(),
        mime: "text/plain".into(),
        sha256: "a".repeat(64),
        size: 12,
        image: false,
    };
    let file = ipc::LocalFile {
        path: "/srv/cache/demo.txt".into(),
        name: file_name.into(),
        mime: reference.mime.clone(),
        size: reference.size,
        image: reference.image,
    };
    let input = DeliverInput {
        input_id: id(13),
        conversation_id: id(10),
        content: vec![ContentBlock {
            block: Some(content_block::Block::Attachment(reference)),
        }],
        ..Default::default()
    };
    ipc::GoNativeDeliver {
        binding: Some(binding.clone()),
        deliver: Some(ipc::Deliver {
            command: Some(command(command::Kind::GoNativeInput(GoNativeInput {
                binding: Some(binding),
                input: Some(input),
            }))),
            files: vec![file],
        }),
    }
}

fn accepted_delivery(ref_name: &str, file_name: &str) -> (bool, bool) {
    let value = delivery(ref_name, file_name);
    let command = value.deliver.as_ref().unwrap().command.as_ref().unwrap();
    (valid_command(command), valid_ipc_deliver(&value))
}

#[test]
fn local_file_name_is_checked_independently_as_a_normalized_basename() {
    assert_eq!(accepted_delivery("demo.txt", "demo.txt"), (true, true));
    let max = "a".repeat(MAX_ATTACHMENT_NAME_BYTES);
    assert_eq!(accepted_delivery(&max, &max), (true, true));
    for bad in ["../a", r"dir\a", "a/b", "."] {
        assert_eq!(accepted_delivery("demo.txt", bad), (true, false), "{bad:?}");
        assert_eq!(accepted_delivery(bad, bad), (false, false), "{bad:?}");
    }
    let overlong = format!("{}/a", "x".repeat(MAX_ATTACHMENT_NAME_BYTES + 1));
    assert_eq!(accepted_delivery("demo.txt", &overlong), (true, false));
    let too_long = "a".repeat(MAX_ATTACHMENT_NAME_BYTES + 1);
    assert_eq!(accepted_delivery("demo.txt", &too_long), (true, false));
}

#[test]
fn worktree_starts_are_withheld_in_the_disabled_native_protocol() {
    let mut value = launch("opencode", "");
    value.start.as_mut().unwrap().session_tools_v1 = true;
    let Some(command::Kind::GoNativeStart(native)) = &mut value.command.as_mut().unwrap().kind
    else {
        unreachable!()
    };
    let start = native.start.as_mut().unwrap();
    start.capabilities.push("session_tools_v1".into());
    start.worktree = Some(WorktreeSpec {
        source_workdir: "/srv/source".into(),
        branch: "demo-topic".into(),
        base: "main".into(),
    });
    assert!(!valid_command(value.command.as_ref().unwrap()));
    assert!(!valid_ipc_start(&value));
    let wrapped = ipc::ControlToSupervisor {
        msg: Some(control_to_supervisor::Msg::GoNativeStart(value)),
    };
    assert!(wrapped.msg.is_some());
}
