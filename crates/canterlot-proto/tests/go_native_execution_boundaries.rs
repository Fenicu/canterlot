use canterlot_proto::{
    go_native_execution::{valid_command, valid_ipc_deliver, valid_ipc_start},
    limits::{IPC_MAX_MESSAGE_BYTES, MAX_ATTACHMENT_NAME_BYTES, check_ipc_message},
    worker::{
        ipc::{self, control_to_supervisor},
        v1::{
            AttachmentRef, Command, ContentBlock, DeliverInput, GoNativeExecutionBinding,
            GoNativeInput, GoNativeStart, GoPricing, StartExecution, WorktreeSpec, command,
            content_block,
        },
    },
};
use prost::Message;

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

fn execution(value: &mut ipc::GoNativeStart) -> &mut StartExecution {
    let Some(command::Kind::GoNativeStart(native)) = &mut value.command.as_mut().unwrap().kind
    else {
        unreachable!();
    };
    native.start.as_mut().unwrap()
}

fn accepted(value: &ipc::GoNativeStart) -> (bool, bool) {
    (
        valid_command(value.command.as_ref().unwrap()),
        valid_ipc_start(value),
    )
}

const OPEN_SESSION: &str = "ses_demo";
const PI_SESSION: &str = "/srv/sessions/t_demo.jsonl";

#[test]
fn fresh_launch_requires_internal_uuid_and_an_exact_cli_projection() {
    for harness in ["opencode", "pi"] {
        let fresh = launch(harness, "");
        assert_eq!(accepted(&fresh), (true, true), "{harness}: fresh");

        let mut bad = fresh.clone();
        execution(&mut bad).conversation_id = OPEN_SESSION.into();
        assert_eq!(accepted(&bad), (false, false), "{harness}: internal ID");

        let mut bad = fresh;
        bad.start.as_mut().unwrap().native_conversation_id = PI_SESSION.into();
        assert_eq!(accepted(&bad), (true, false), "{harness}: IPC ID mismatch");
    }
}

#[test]
fn real_resume_ids_fit_only_their_harness_and_exact_cli_projection() {
    let mut actual = Vec::new();
    for (harness, native, other, different) in [
        ("opencode", OPEN_SESSION, PI_SESSION, "ses_other"),
        (
            "pi",
            PI_SESSION,
            OPEN_SESSION,
            "/srv/sessions/t_other.jsonl",
        ),
    ] {
        let mut resume = launch(harness, native);
        actual.push((harness, "matching", accepted(&resume)));
        resume.start.as_mut().unwrap().native_conversation_id = different.into();
        actual.push((harness, "different CLI ID", accepted(&resume)));
        resume.start.as_mut().unwrap().native_conversation_id = native.into();
        resume.start.as_mut().unwrap().profile =
            if harness == "pi" { "opencode" } else { "pi" }.into();
        actual.push((harness, "different CLI profile", accepted(&resume)));
        actual.push((harness, "cross shape", accepted(&launch(harness, other))));
    }
    assert_eq!(
        actual,
        [
            ("opencode", "matching", (true, true)),
            ("opencode", "different CLI ID", (true, false)),
            ("opencode", "different CLI profile", (true, false)),
            ("opencode", "cross shape", (false, false)),
            ("pi", "matching", (true, true)),
            ("pi", "different CLI ID", (true, false)),
            ("pi", "different CLI profile", (true, false)),
            ("pi", "cross shape", (false, false)),
        ]
    );
}

#[test]
fn malformed_resume_ids_are_rejected_even_with_matching_cli_fields() {
    let uuid = id(11);
    for (harness, invalid) in [
        ("opencode", "ses_bad/path"),
        ("opencode", "ses_"),
        ("pi", "/srv/sessions/t_demo.txt"),
        ("pi", "/srv/sessions/t_.jsonl"),
    ] {
        assert_eq!(
            accepted(&launch(harness, invalid)),
            (false, false),
            "{harness}"
        );
    }
    assert_eq!(
        ["opencode", "pi"].map(|harness| accepted(&launch(harness, &uuid))),
        [(false, false); 2],
        "internal UUID used as native resume ID"
    );
}

fn delivery(name: &str) -> ipc::GoNativeDeliver {
    let binding = binding("opencode");
    let reference = AttachmentRef {
        attachment_id: id(12),
        name: name.into(),
        mime: "text/plain".into(),
        sha256: "a".repeat(64),
        size: 12,
        image: false,
    };
    let file = ipc::LocalFile {
        path: "/srv/cache/demo.txt".into(),
        name: reference.name.clone(),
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

fn accepted_delivery(name: &str) -> (bool, bool) {
    let value = delivery(name);
    let command = value.deliver.as_ref().unwrap().command.as_ref().unwrap();
    (valid_command(command), valid_ipc_deliver(&value))
}

#[test]
fn attachment_names_must_already_be_basenames_in_refs_and_local_files() {
    assert_eq!(accepted_delivery("demo.txt"), (true, true));
    assert_eq!(
        accepted_delivery(&"a".repeat(MAX_ATTACHMENT_NAME_BYTES)),
        (true, true)
    );
    let overlong = format!("{}/a", "x".repeat(MAX_ATTACHMENT_NAME_BYTES + 1));
    let actual = ["../a", r"dir\a", overlong.as_str()].map(accepted_delivery);
    assert_eq!(
        actual,
        [(false, false); 3],
        "slash, backslash, overlong prefix"
    );
}

#[test]
fn ordinary_launch_rejects_an_ipc_source_and_worktree_cannot_omit_it() {
    let mut value = launch("opencode", "");
    assert_eq!(accepted(&value), (true, true));
    value.start.as_mut().unwrap().source_workdir = "/srv/source".into();
    assert_eq!(
        accepted(&value),
        (true, false),
        "ordinary launch with source"
    );
    value.start.as_mut().unwrap().source_workdir.clear();
    value.start.as_mut().unwrap().session_tools_v1 = true;
    let start = execution(&mut value);
    start.capabilities.push("session_tools_v1".into());
    start.worktree = Some(WorktreeSpec {
        source_workdir: "/srv/source-alias".into(),
        branch: "demo-topic".into(),
        base: "main".into(),
    });
    // Рабочие копии можно целиком исключить из этого протокола.
    assert!(!valid_ipc_start(&value), "worktree launch without source");
}

fn outer(value: ipc::GoNativeStart) -> ipc::ControlToSupervisor {
    ipc::ControlToSupervisor {
        msg: Some(control_to_supervisor::Msg::GoNativeStart(value)),
    }
}

fn sized_launch(target: usize) -> ipc::GoNativeStart {
    fn padded(fork_bytes: usize, capability_bytes: usize) -> ipc::GoNativeStart {
        let mut value = launch("opencode", "");
        let start = execution(&mut value);
        start.fork_from_native = "s".repeat(fork_bytes);
        start.capabilities.push("x".repeat(capability_bytes));
        value.start.as_mut().unwrap().fork_from_native = "s".repeat(fork_bytes);
        value
    }

    // Длина общего поля меняет размер на два байта. Поле только для команды
    // позволяет выставить нечётную длину при неизменной ширине varint.
    let initial_fork = target / 2 - 1024;
    let missing = target - outer(padded(initial_fork, 12)).encoded_len();
    padded(initial_fork + missing / 2, 12 + missing % 2)
}

#[test]
fn ipc_start_limit_counts_the_outer_message_without_the_transport_prefix() {
    let mut accepted_lengths = Vec::new();
    for size in IPC_MAX_MESSAGE_BYTES - 1..=IPC_MAX_MESSAGE_BYTES + 1 {
        let value = sized_launch(size);
        let wire = outer(value.clone());
        assert_eq!(wire.encoded_len(), size);
        assert!(value.encoded_len() < IPC_MAX_MESSAGE_BYTES);
        assert!(valid_command(value.command.as_ref().unwrap()));
        assert_eq!(
            check_ipc_message(&wire).is_ok(),
            size <= IPC_MAX_MESSAGE_BYTES
        );
        accepted_lengths.push(valid_ipc_start(&value));
    }
    assert_eq!(
        accepted_lengths,
        [true, true, false],
        "below, at, above IPC limit"
    );
}
