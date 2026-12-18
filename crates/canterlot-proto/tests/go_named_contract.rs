use canterlot_proto::limits::{
    LimitError, MAX_INPUT_META_BYTES, MAX_INPUT_TEXT_BYTES, MAX_MESSAGE_BYTES,
    MAX_NAMED_GO_COMMAND_OUTCOME_BYTES, MAX_PRESET_TEXT_BYTES, check_deliver_input,
    valid_go_binding, valid_go_input, valid_go_start, valid_go_steer,
    valid_named_go_command_outcome,
};
use canterlot_proto::worker::{
    ipc,
    ipc::{Ownership, OwnershipPhase},
    v1::{
        Command, ContentBlock, ControlUp, DeliverInput, GoExecutionBinding, GoInput, GoPricing,
        GoStart, GoSteer, GuardedInput, GuardedStart, Instructions, NamedGoCommandOutcome,
        NamedGoCommandOutcomeKind, NativeChildBinding, SettingsOverride, StartExecution,
        SteerInput, TextBlock, command, content_block, control_up,
    },
};
use prost::Message;

const COMMAND_ID: &str = "00000000-0000-0000-0000-00000000000a";
const EXECUTION_ID: &str = "00000000-0000-0000-0000-000000000002";
const CONVERSATION_ID: &str = "00000000-0000-0000-0000-000000000003";
const INPUT_ID: &str = "00000000-0000-0000-0000-000000000004";
const PROFILE_ID: &str = "00000000-0000-0000-0000-000000000005";
const BINDING_REVISION: &str = "00000000-0000-0000-0000-000000000006";
const RUNNING_COMMAND_ID: &str = "00000000-0000-0000-0000-000000000007";

const MODEL_PAID: &str = "opencode-go/deepseek-v4.1-flash";
const MODEL_FREE: &str = "opencode-go/subq-savant-1.4-free";
const GO_PRICING_FREE: i32 = 1;
const GO_PRICING_PAID: i32 = 2;

// Независимая запись предлагаемого провода: поля повторяют контракт и не
// зависят от сгенерированных типов при кодировании фикстур.
#[derive(Clone, PartialEq, prost::Message)]
struct WireGoBinding {
    #[prost(string, tag = "1")]
    account: String,
    #[prost(string, tag = "2")]
    profile_id: String,
    #[prost(string, tag = "3")]
    binding_revision: String,
    #[prost(string, tag = "4")]
    harness: String,
    #[prost(string, tag = "5")]
    model: String,
    #[prost(int32, tag = "6")]
    pricing: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireGoStart {
    #[prost(message, optional, tag = "1")]
    binding: Option<WireGoBinding>,
    #[prost(message, optional, tag = "2")]
    start: Option<StartExecution>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireGoInput {
    #[prost(message, optional, tag = "1")]
    binding: Option<WireGoBinding>,
    #[prost(message, optional, tag = "2")]
    input: Option<DeliverInput>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireGoSteer {
    #[prost(message, optional, tag = "1")]
    binding: Option<WireGoBinding>,
    #[prost(message, optional, tag = "2")]
    steer: Option<SteerInput>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireCommand {
    #[prost(string, tag = "1")]
    command_id: String,
    #[prost(uint32, tag = "2")]
    dispatch_attempt: u32,
    #[prost(string, tag = "3")]
    execution_id: String,
    #[prost(uint64, tag = "4")]
    execution_generation: u64,
    #[prost(message, optional, tag = "36")]
    go_start: Option<WireGoStart>,
    #[prost(message, optional, tag = "37")]
    go_input: Option<WireGoInput>,
    #[prost(message, optional, tag = "38")]
    go_steer: Option<WireGoSteer>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireIpcGoStart {
    #[prost(message, optional, tag = "1")]
    binding: Option<WireGoBinding>,
    #[prost(message, optional, tag = "2")]
    start: Option<ipc::StartCli>,
    #[prost(message, optional, tag = "3")]
    command: Option<WireCommand>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireDeliver {
    #[prost(message, optional, tag = "1")]
    command: Option<WireCommand>,
    #[prost(message, repeated, tag = "2")]
    files: Vec<ipc::LocalFile>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireIpcGoDeliver {
    #[prost(message, optional, tag = "1")]
    binding: Option<WireGoBinding>,
    #[prost(message, optional, tag = "2")]
    deliver: Option<WireDeliver>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireControlToSupervisor {
    #[prost(message, optional, tag = "22")]
    go_start: Option<WireIpcGoStart>,
    #[prost(message, optional, tag = "23")]
    go_deliver: Option<WireIpcGoDeliver>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireOwnership {
    #[prost(string, tag = "1")]
    execution_id: String,
    #[prost(uint64, tag = "2")]
    generation: u64,
    #[prost(string, tag = "3")]
    conversation_id: String,
    #[prost(string, tag = "4")]
    boot_id: String,
    #[prost(string, tag = "12")]
    sj_journal_id: String,
    #[prost(uint32, tag = "13")]
    ipc_protocol_version: u32,
    #[prost(int32, tag = "14")]
    phase: i32,
    #[prost(string, tag = "17")]
    native_conversation_id: String,
    #[prost(message, optional, tag = "20")]
    go_binding: Option<WireGoBinding>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireNamedGoOutcome {
    #[prost(string, tag = "1")]
    command_id: String,
    #[prost(uint32, tag = "2")]
    dispatch_attempt: u32,
    #[prost(string, tag = "3")]
    restore_generation: String,
    #[prost(string, tag = "4")]
    connection_id: String,
    #[prost(int32, tag = "5")]
    kind: i32,
    #[prost(string, tag = "6")]
    reason: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireControlUp30 {
    #[prost(message, optional, tag = "30")]
    named_go_command_outcome: Option<WireNamedGoOutcome>,
}

fn binding(account: &str, harness: &str, model: &str, pricing: i32) -> WireGoBinding {
    WireGoBinding {
        account: account.into(),
        profile_id: PROFILE_ID.into(),
        binding_revision: BINDING_REVISION.into(),
        harness: harness.into(),
        model: model.into(),
        pricing,
    }
}

fn opencode_paid_binding() -> WireGoBinding {
    binding("go-primary", "opencode", MODEL_PAID, GO_PRICING_PAID)
}

fn pi_free_binding() -> WireGoBinding {
    binding("go-pi", "pi", MODEL_FREE, GO_PRICING_FREE)
}

fn start(binding: &WireGoBinding) -> StartExecution {
    StartExecution {
        conversation_id: CONVERSATION_ID.into(),
        harness: binding.harness.clone(),
        workdir: "/srv/work".into(),
        model: binding.model.clone(),
        effort: "high".into(),
        permission_mode: "bypass".into(),
        ..Default::default()
    }
}

fn input(settings_model: Option<&str>) -> DeliverInput {
    DeliverInput {
        input_id: INPUT_ID.into(),
        conversation_id: CONVERSATION_ID.into(),
        settings: settings_model.map(|model| SettingsOverride {
            model: model.into(),
            effort: "high".into(),
            permission_mode: "bypass".into(),
            instructions: None,
        }),
        ..Default::default()
    }
}

fn steer(settings_model: Option<&str>) -> SteerInput {
    SteerInput {
        input_id: INPUT_ID.into(),
        conversation_id: CONVERSATION_ID.into(),
        settings: settings_model.map(|model| SettingsOverride {
            model: model.into(),
            effort: "high".into(),
            permission_mode: "bypass".into(),
            instructions: None,
        }),
        expected_running_command_id: RUNNING_COMMAND_ID.into(),
        ..Default::default()
    }
}

fn wire_command(command: WireCommand) -> WireCommand {
    WireCommand {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 3,
        execution_id: EXECUTION_ID.into(),
        execution_generation: 7,
        ..command
    }
}

fn go_start_wire(binding: &WireGoBinding) -> WireCommand {
    wire_command(WireCommand {
        go_start: Some(WireGoStart {
            binding: Some(binding.clone()),
            start: Some(start(binding)),
        }),
        ..WireCommand::default()
    })
}

fn go_input_wire(binding: &WireGoBinding, settings_model: Option<&str>) -> WireCommand {
    wire_command(WireCommand {
        go_input: Some(WireGoInput {
            binding: Some(binding.clone()),
            input: Some(input(settings_model)),
        }),
        ..WireCommand::default()
    })
}

fn go_steer_wire(binding: &WireGoBinding, settings_model: Option<&str>) -> WireCommand {
    wire_command(WireCommand {
        go_steer: Some(WireGoSteer {
            binding: Some(binding.clone()),
            steer: Some(steer(settings_model)),
        }),
        ..WireCommand::default()
    })
}

fn named_go_command_bytes() -> [Vec<u8>; 7] {
    let opencode = opencode_paid_binding();
    let pi = pi_free_binding();
    [
        go_start_wire(&opencode).encode_to_vec(),
        go_start_wire(&pi).encode_to_vec(),
        go_input_wire(&opencode, None).encode_to_vec(),
        go_input_wire(&opencode, Some(MODEL_PAID)).encode_to_vec(),
        go_input_wire(&pi, Some(MODEL_FREE)).encode_to_vec(),
        go_steer_wire(&opencode, None).encode_to_vec(),
        go_steer_wire(&pi, Some(MODEL_FREE)).encode_to_vec(),
    ]
}

fn generated_binding(binding: &WireGoBinding) -> GoExecutionBinding {
    GoExecutionBinding {
        account: binding.account.clone(),
        profile_id: binding.profile_id.clone(),
        binding_revision: binding.binding_revision.clone(),
        harness: binding.harness.clone(),
        model: binding.model.clone(),
        pricing: binding.pricing,
    }
}

fn generated_go_start_command(binding: &WireGoBinding) -> Command {
    Command {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 3,
        execution_id: EXECUTION_ID.into(),
        execution_generation: 7,
        kind: Some(command::Kind::GoStart(GoStart {
            binding: Some(generated_binding(binding)),
            start: Some(start(binding)),
        })),
    }
}

fn generated_go_input_command(binding: &WireGoBinding, settings_model: Option<&str>) -> Command {
    Command {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 3,
        execution_id: EXECUTION_ID.into(),
        execution_generation: 7,
        kind: Some(command::Kind::GoInput(GoInput {
            binding: Some(generated_binding(binding)),
            input: Some(input(settings_model)),
        })),
    }
}

fn generated_go_steer_command(binding: &WireGoBinding, settings_model: Option<&str>) -> Command {
    Command {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 3,
        execution_id: EXECUTION_ID.into(),
        execution_generation: 7,
        kind: Some(command::Kind::GoSteer(GoSteer {
            binding: Some(generated_binding(binding)),
            steer: Some(steer(settings_model)),
        })),
    }
}

fn ipc_go_start_bytes(binding: &WireGoBinding) -> Vec<u8> {
    let command = go_start_wire(binding);
    WireControlToSupervisor {
        go_start: Some(WireIpcGoStart {
            binding: Some(binding.clone()),
            start: Some(ipc::StartCli {
                profile: binding.harness.clone(),
                workdir: "/srv/work".into(),
                model: binding.model.clone(),
                ..Default::default()
            }),
            command: Some(command),
        }),
        ..WireControlToSupervisor::default()
    }
    .encode_to_vec()
}

fn ipc_go_deliver_bytes(binding: &WireGoBinding, command: WireCommand) -> Vec<u8> {
    WireControlToSupervisor {
        go_deliver: Some(WireIpcGoDeliver {
            binding: Some(binding.clone()),
            deliver: Some(WireDeliver {
                command: Some(command),
                files: Vec::new(),
            }),
        }),
        ..WireControlToSupervisor::default()
    }
    .encode_to_vec()
}

fn decode_named_command(bytes: &[u8]) -> Command {
    let decoded = Command::decode(bytes).unwrap();
    assert_eq!(decoded.command_id, COMMAND_ID);
    assert_eq!(decoded.dispatch_attempt, 3);
    assert_eq!(decoded.execution_id, EXECUTION_ID);
    assert_eq!(decoded.execution_generation, 7);
    decoded
}

fn assert_go_start_wire(bytes: Vec<u8>, binding: &WireGoBinding) {
    let decoded = decode_named_command(&bytes);
    let Some(command::Kind::GoStart(go)) = decoded.kind.as_ref() else {
        panic!("named go start must decode to GoStart");
    };
    assert_eq!(go.binding.as_ref(), Some(&generated_binding(binding)));
    assert_eq!(go.start.as_ref(), Some(&start(binding)));
    assert_eq!(decoded.encode_to_vec(), bytes);
}

fn assert_go_input_wire(bytes: Vec<u8>, binding: &WireGoBinding, settings_model: Option<&str>) {
    let decoded = decode_named_command(&bytes);
    let Some(command::Kind::GoInput(go)) = decoded.kind.as_ref() else {
        panic!("named go input must decode to GoInput");
    };
    assert_eq!(go.binding.as_ref(), Some(&generated_binding(binding)));
    assert_eq!(go.input.as_ref(), Some(&input(settings_model)));
    assert_eq!(decoded.encode_to_vec(), bytes);
}

fn assert_go_steer_wire(bytes: Vec<u8>, binding: &WireGoBinding, settings_model: Option<&str>) {
    let decoded = decode_named_command(&bytes);
    let Some(command::Kind::GoSteer(go)) = decoded.kind.as_ref() else {
        panic!("named go steer must decode to GoSteer");
    };
    assert_eq!(go.binding.as_ref(), Some(&generated_binding(binding)));
    assert_eq!(go.steer.as_ref(), Some(&steer(settings_model)));
    assert_eq!(decoded.encode_to_vec(), bytes);
}

#[test]
fn named_go_start_opencode_paid_decodes_to_dedicated_kind() {
    let binding = opencode_paid_binding();
    assert_go_start_wire(go_start_wire(&binding).encode_to_vec(), &binding);
}

#[test]
fn named_go_start_pi_free_decodes_to_dedicated_kind() {
    let binding = pi_free_binding();
    assert_go_start_wire(go_start_wire(&binding).encode_to_vec(), &binding);
}

#[test]
fn named_go_input_opencode_paid_exact_target_decodes_to_dedicated_kind() {
    let binding = opencode_paid_binding();
    assert_go_input_wire(
        go_input_wire(&binding, None).encode_to_vec(),
        &binding,
        None,
    );
}

#[test]
fn named_go_input_opencode_paid_combined_model_change_decodes_to_dedicated_kind() {
    let binding = opencode_paid_binding();
    assert_go_input_wire(
        go_input_wire(&binding, Some(MODEL_PAID)).encode_to_vec(),
        &binding,
        Some(MODEL_PAID),
    );
}

#[test]
fn named_go_input_pi_free_combined_model_change_decodes_to_dedicated_kind() {
    let binding = pi_free_binding();
    assert_go_input_wire(
        go_input_wire(&binding, Some(MODEL_FREE)).encode_to_vec(),
        &binding,
        Some(MODEL_FREE),
    );
}

#[test]
fn named_go_steer_opencode_paid_exact_target_decodes_to_dedicated_kind() {
    let binding = opencode_paid_binding();
    assert_go_steer_wire(
        go_steer_wire(&binding, None).encode_to_vec(),
        &binding,
        None,
    );
}

#[test]
fn named_go_steer_pi_free_with_settings_decodes_to_dedicated_kind() {
    let binding = pi_free_binding();
    assert_go_steer_wire(
        go_steer_wire(&binding, Some(MODEL_FREE)).encode_to_vec(),
        &binding,
        Some(MODEL_FREE),
    );
}

#[test]
fn named_go_command_bytes_never_decode_as_existing_command_kinds() {
    for bytes in named_go_command_bytes() {
        let decoded = Command::decode(bytes.as_slice()).unwrap();
        assert_eq!(decoded.command_id, COMMAND_ID);
        assert!(matches!(
            decoded.kind.as_ref(),
            Some(command::Kind::GoStart(_) | command::Kind::GoInput(_) | command::Kind::GoSteer(_))
        ));
    }
}

#[test]
fn named_go_ipc_start_decodes_to_new_arm() {
    let bytes = ipc_go_start_bytes(&opencode_paid_binding());
    let decoded = ipc::ControlToSupervisor::decode(bytes.as_slice()).unwrap();
    let Some(ipc::control_to_supervisor::Msg::GoStart(go)) = decoded.msg.as_ref() else {
        panic!("named go IPC start must decode to GoStart");
    };
    assert_eq!(
        go.binding.as_ref(),
        Some(&generated_binding(&opencode_paid_binding()))
    );
    assert!(go.start.is_some());
    let command = go.command.as_ref().expect("original bound command");
    assert_eq!(command.command_id, COMMAND_ID);
    assert!(matches!(
        command.kind.as_ref(),
        Some(command::Kind::GoStart(_))
    ));
    assert_eq!(decoded.encode_to_vec(), bytes);
}

#[test]
fn named_go_ipc_deliver_input_decodes_to_new_arm() {
    let binding = opencode_paid_binding();
    let bytes = ipc_go_deliver_bytes(&binding, go_input_wire(&binding, Some(MODEL_PAID)));
    let decoded = ipc::ControlToSupervisor::decode(bytes.as_slice()).unwrap();
    let Some(ipc::control_to_supervisor::Msg::GoDeliver(go)) = decoded.msg.as_ref() else {
        panic!("named go IPC input must decode to GoDeliver");
    };
    assert_eq!(go.binding.as_ref(), Some(&generated_binding(&binding)));
    let command = go
        .deliver
        .as_ref()
        .and_then(|deliver| deliver.command.as_ref())
        .expect("bound input command");
    assert_eq!(command.command_id, COMMAND_ID);
    assert!(matches!(
        command.kind.as_ref(),
        Some(command::Kind::GoInput(_))
    ));
    assert_eq!(decoded.encode_to_vec(), bytes);
}

#[test]
fn named_go_ipc_deliver_steer_decodes_to_new_arm() {
    let binding = pi_free_binding();
    let bytes = ipc_go_deliver_bytes(&binding, go_steer_wire(&binding, Some(MODEL_FREE)));
    let decoded = ipc::ControlToSupervisor::decode(bytes.as_slice()).unwrap();
    let Some(ipc::control_to_supervisor::Msg::GoDeliver(go)) = decoded.msg.as_ref() else {
        panic!("named go IPC steer must decode to GoDeliver");
    };
    assert_eq!(go.binding.as_ref(), Some(&generated_binding(&binding)));
    let command = go
        .deliver
        .as_ref()
        .and_then(|deliver| deliver.command.as_ref())
        .expect("bound steer command");
    assert_eq!(command.command_id, COMMAND_ID);
    assert!(matches!(
        command.kind.as_ref(),
        Some(command::Kind::GoSteer(_))
    ));
    assert_eq!(decoded.encode_to_vec(), bytes);
}

#[test]
fn named_go_ipc_start_bytes_never_decode_as_existing_supervisor_messages() {
    let bytes = ipc_go_start_bytes(&opencode_paid_binding());
    let decoded = ipc::ControlToSupervisor::decode(bytes.as_slice()).unwrap();
    assert!(matches!(
        decoded.msg.as_ref(),
        Some(ipc::control_to_supervisor::Msg::GoStart(_))
    ));
}

#[test]
fn named_go_ipc_deliver_input_bytes_never_decode_as_existing_supervisor_messages() {
    let binding = opencode_paid_binding();
    let bytes = ipc_go_deliver_bytes(&binding, go_input_wire(&binding, None));
    let decoded = ipc::ControlToSupervisor::decode(bytes.as_slice()).unwrap();
    assert!(matches!(
        decoded.msg.as_ref(),
        Some(ipc::control_to_supervisor::Msg::GoDeliver(_))
    ));
}

#[test]
fn named_go_ipc_deliver_steer_bytes_never_decode_as_existing_supervisor_messages() {
    let binding = pi_free_binding();
    let bytes = ipc_go_deliver_bytes(&binding, go_steer_wire(&binding, None));
    let decoded = ipc::ControlToSupervisor::decode(bytes.as_slice()).unwrap();
    assert!(matches!(
        decoded.msg.as_ref(),
        Some(ipc::control_to_supervisor::Msg::GoDeliver(_))
    ));
}

#[test]
fn named_go_ownership_binding_is_preserved_on_the_wire() {
    let bytes = WireOwnership {
        execution_id: EXECUTION_ID.into(),
        generation: 7,
        conversation_id: CONVERSATION_ID.into(),
        boot_id: "boot-a".into(),
        sj_journal_id: "sj-a".into(),
        ipc_protocol_version: 1,
        phase: OwnershipPhase::Attached as i32,
        native_conversation_id: "native-a".into(),
        go_binding: Some(opencode_paid_binding()),
    }
    .encode_to_vec();
    let decoded = Ownership::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded.execution_id, EXECUTION_ID);
    assert_eq!(decoded.generation, 7);
    assert_eq!(decoded.conversation_id, CONVERSATION_ID);
    assert_eq!(
        decoded.go_binding.as_ref(),
        Some(&generated_binding(&opencode_paid_binding()))
    );
    assert_eq!(
        decoded.encode_to_vec(),
        bytes,
        "named go ownership must keep its dedicated binding field, not drop it as unknown"
    );
}

#[test]
fn legacy_start_and_input_with_model_change_roundtrip_unchanged() {
    let start = Command {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 2,
        execution_id: EXECUTION_ID.into(),
        execution_generation: 7,
        kind: Some(command::Kind::StartExecution(StartExecution {
            conversation_id: CONVERSATION_ID.into(),
            harness: "opencode".into(),
            workdir: "/srv/work".into(),
            model: MODEL_PAID.into(),
            effort: "high".into(),
            permission_mode: "bypass".into(),
            ..Default::default()
        })),
    };
    let bytes = start.encode_to_vec();
    let decoded = Command::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded, start);
    assert!(matches!(
        decoded.kind.as_ref(),
        Some(command::Kind::StartExecution(_))
    ));

    let input = Command {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 3,
        execution_id: EXECUTION_ID.into(),
        execution_generation: 7,
        kind: Some(command::Kind::DeliverInput(input(Some(MODEL_PAID)))),
    };
    let bytes = input.encode_to_vec();
    let decoded = Command::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded, input);
    assert!(matches!(
        decoded.kind.as_ref(),
        Some(command::Kind::DeliverInput(_))
    ));
}

#[test]
fn legacy_steer_input_with_model_change_roundtrips_unchanged() {
    let steer = Command {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 3,
        execution_id: EXECUTION_ID.into(),
        execution_generation: 7,
        kind: Some(command::Kind::SteerInput(steer(Some(MODEL_PAID)))),
    };
    let bytes = steer.encode_to_vec();
    let decoded = Command::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded, steer);
    assert!(matches!(
        decoded.kind.as_ref(),
        Some(command::Kind::SteerInput(_))
    ));
}

#[test]
fn legacy_guarded_commands_remain_native_child_only() {
    let child = NativeChildBinding {
        child_conversation_id: CONVERSATION_ID.into(),
        recipe_sha256: vec![1; 32],
        payload_sha256: vec![2; 32],
    };
    let start = Command {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 1,
        execution_id: EXECUTION_ID.into(),
        execution_generation: 1,
        kind: Some(command::Kind::GuardedStart(GuardedStart {
            binding: Some(child.clone()),
            start: Some(start(&opencode_paid_binding())),
        })),
    };
    let bytes = start.encode_to_vec();
    assert_eq!(
        Command::decode(bytes.as_slice()).unwrap(),
        start,
        "GuardedStart stays the NativeChildBinding arm"
    );
    let input = Command {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 1,
        execution_id: EXECUTION_ID.into(),
        execution_generation: 1,
        kind: Some(command::Kind::GuardedInput(GuardedInput {
            binding: Some(child),
            input: Some(input(Some(MODEL_PAID))),
        })),
    };
    let bytes = input.encode_to_vec();
    assert_eq!(
        Command::decode(bytes.as_slice()).unwrap(),
        input,
        "GuardedInput stays the NativeChildBinding arm"
    );
}

#[test]
fn legacy_ipc_deliver_start_and_steer_roundtrip_unchanged() {
    let start_cli = ipc::ControlToSupervisor {
        msg: Some(ipc::control_to_supervisor::Msg::StartCli(ipc::StartCli {
            profile: "opencode".into(),
            workdir: "/srv/work".into(),
            model: MODEL_PAID.into(),
            ..Default::default()
        })),
    };
    let bytes = start_cli.encode_to_vec();
    let decoded = ipc::ControlToSupervisor::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded, start_cli);
    assert!(matches!(
        decoded.msg.as_ref(),
        Some(ipc::control_to_supervisor::Msg::StartCli(_))
    ));

    let steer = Command {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 3,
        execution_id: EXECUTION_ID.into(),
        execution_generation: 7,
        kind: Some(command::Kind::SteerInput(steer(Some(MODEL_PAID)))),
    };
    let deliver = ipc::ControlToSupervisor {
        msg: Some(ipc::control_to_supervisor::Msg::Deliver(ipc::Deliver {
            command: Some(steer),
            files: Vec::new(),
        })),
    };
    let bytes = deliver.encode_to_vec();
    let decoded = ipc::ControlToSupervisor::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded, deliver);
    assert!(matches!(
        decoded.msg.as_ref(),
        Some(ipc::control_to_supervisor::Msg::Deliver(_))
    ));
}

#[test]
fn legacy_ownership_without_go_binding_roundtrips_unchanged() {
    let ownership = Ownership {
        execution_id: EXECUTION_ID.into(),
        generation: 7,
        conversation_id: CONVERSATION_ID.into(),
        boot_id: "boot-a".into(),
        exec_dir: "/tmp/execution".into(),
        ipc_socket: "/tmp/execution/ipc.sock".into(),
        secret_sha256: vec![7; 32],
        sj_journal_id: "sj-a".into(),
        ipc_protocol_version: 1,
        phase: OwnershipPhase::Attached as i32,
        native_conversation_id: "native-a".into(),
        ..Default::default()
    };
    let bytes = ownership.encode_to_vec();
    let decoded = Ownership::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded, ownership);
    assert_eq!(decoded.encode_to_vec(), bytes);
}

#[test]
fn existing_command_and_ipc_wire_field_numbers_stay_unchanged() {
    // Положительный контроль: старые байты StartExecution (поле 14) и StartCli
    // (поле 2) остаются прежними, пока именованные варианты занимают 36–38 и 22–23.
    let start = Command {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 1,
        execution_id: EXECUTION_ID.into(),
        execution_generation: 1,
        kind: Some(command::Kind::StartExecution(StartExecution::default())),
    };
    let encoded = start.encode_to_vec();
    assert_eq!(&encoded[encoded.len() - 2..], &[0x72, 0x00]);
    assert_eq!(Command::decode(encoded.as_slice()).unwrap(), start);

    let ipc_start = ipc::ControlToSupervisor {
        msg: Some(ipc::control_to_supervisor::Msg::StartCli(
            ipc::StartCli::default(),
        )),
    };
    assert_eq!(ipc_start.encode_to_vec(), vec![0x12, 0x00]);
    assert_eq!(
        ipc::ControlToSupervisor::decode([0x12, 0x00].as_slice()).unwrap(),
        ipc_start
    );
}

#[derive(Clone, PartialEq, prost::Message)]
struct OldEmpty {}

#[derive(Clone, PartialEq, prost::Message)]
struct OldExecutableCommand {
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
    #[prost(message, optional, tag = "31")]
    f31: Option<OldEmpty>,
    #[prost(message, optional, tag = "32")]
    f32: Option<OldEmpty>,
}

impl OldExecutableCommand {
    fn any_executable_arm(&self) -> bool {
        [
            self.f10.is_some(),
            self.f11.is_some(),
            self.f12.is_some(),
            self.f13.is_some(),
            self.f14.is_some(),
            self.f15.is_some(),
            self.f16.is_some(),
            self.f17.is_some(),
            self.f18.is_some(),
            self.f19.is_some(),
            self.f20.is_some(),
            self.f21.is_some(),
            self.f22.is_some(),
            self.f23.is_some(),
            self.f24.is_some(),
            self.f25.is_some(),
            self.f26.is_some(),
            self.f27.is_some(),
            self.f28.is_some(),
            self.f29.is_some(),
            self.f30.is_some(),
            self.f31.is_some(),
            self.f32.is_some(),
        ]
        .into_iter()
        .any(|present| present)
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct OldIpcControl {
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
    #[prost(message, optional, tag = "16")]
    f16: Option<OldEmpty>,
    #[prost(message, optional, tag = "17")]
    f17: Option<OldEmpty>,
    #[prost(message, optional, tag = "18")]
    f18: Option<OldEmpty>,
}

impl OldIpcControl {
    fn any_legacy_arm(&self) -> bool {
        [
            self.f1.is_some(),
            self.f2.is_some(),
            self.f3.is_some(),
            self.f4.is_some(),
            self.f5.is_some(),
            self.f6.is_some(),
            self.f7.is_some(),
            self.f8.is_some(),
            self.f9.is_some(),
            self.f10.is_some(),
            self.f11.is_some(),
            self.f12.is_some(),
            self.f13.is_some(),
            self.f14.is_some(),
            self.f15.is_some(),
            self.f16.is_some(),
            self.f17.is_some(),
            self.f18.is_some(),
        ]
        .into_iter()
        .any(|present| present)
    }
}

#[test]
fn frozen_old_executable_reader_drops_named_go_arms_without_decoding_as_existing() {
    let opencode = opencode_paid_binding();
    let pi = pi_free_binding();
    let commands = [
        generated_go_start_command(&opencode),
        generated_go_input_command(&pi, Some(MODEL_FREE)),
        generated_go_steer_command(&opencode, None),
    ];
    for command in commands {
        let old = OldExecutableCommand::decode(command.encode_to_vec().as_slice()).unwrap();
        assert_eq!(old.command_id, command.command_id);
        assert_eq!(old.dispatch_attempt, command.dispatch_attempt);
        assert_eq!(old.execution_id, command.execution_id);
        assert_eq!(old.execution_generation, command.execution_generation);
        assert!(!old.any_executable_arm());
    }
    let legacy = Command {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 1,
        execution_id: EXECUTION_ID.into(),
        execution_generation: 1,
        kind: Some(command::Kind::StartExecution(StartExecution::default())),
    };
    let old = OldExecutableCommand::decode(legacy.encode_to_vec().as_slice()).unwrap();
    assert!(old.f14.is_some());

    let binding = generated_binding(&opencode_paid_binding());
    let messages = [
        ipc::control_to_supervisor::Msg::GoStart(ipc::GoStart {
            binding: Some(binding.clone()),
            start: Some(ipc::StartCli::default()),
            command: Some(generated_go_start_command(&opencode)),
        }),
        ipc::control_to_supervisor::Msg::GoDeliver(ipc::GoDeliver {
            binding: Some(binding),
            deliver: Some(ipc::Deliver {
                command: Some(generated_go_input_command(&opencode, None)),
                files: Vec::new(),
            }),
        }),
    ];
    for msg in messages {
        let message = ipc::ControlToSupervisor { msg: Some(msg) };
        let old = OldIpcControl::decode(message.encode_to_vec().as_slice()).unwrap();
        assert!(!old.any_legacy_arm());
    }
    let legacy = ipc::ControlToSupervisor {
        msg: Some(ipc::control_to_supervisor::Msg::StartCli(
            ipc::StartCli::default(),
        )),
    };
    let old = OldIpcControl::decode(legacy.encode_to_vec().as_slice()).unwrap();
    assert!(old.f2.is_some());
}

#[test]
fn go_pricing_values_are_stable_and_structural_validation_rejects_malformed() {
    for (number, name) in [
        (0, "GO_PRICING_UNSPECIFIED"),
        (1, "GO_PRICING_FREE"),
        (2, "GO_PRICING_PAID"),
    ] {
        assert_eq!(GoPricing::try_from(number).unwrap().as_str_name(), name);
    }
    assert!(GoPricing::try_from(3).is_err());
    assert_eq!(GoPricing::Free as i32, GO_PRICING_FREE);
    assert_eq!(GoPricing::Paid as i32, GO_PRICING_PAID);

    let binding = generated_binding(&opencode_paid_binding());
    assert!(valid_go_binding(&binding));
    assert!(valid_go_start(&GoStart {
        binding: Some(binding.clone()),
        start: Some(start(&opencode_paid_binding())),
    }));
    assert!(valid_go_input(&GoInput {
        binding: Some(binding.clone()),
        input: Some(input(None)),
    }));
    assert!(valid_go_input(&GoInput {
        binding: Some(binding.clone()),
        input: Some(input(Some(MODEL_PAID))),
    }));
    assert!(valid_go_steer(&GoSteer {
        binding: Some(binding.clone()),
        steer: Some(steer(Some(MODEL_PAID))),
    }));

    let mut bad = binding.clone();
    bad.pricing = GoPricing::Unspecified as i32;
    assert!(!valid_go_binding(&bad));
    bad.pricing = 99;
    assert!(!valid_go_binding(&bad));
    bad.pricing = -1;
    assert!(!valid_go_binding(&bad));
    let mut bad = binding.clone();
    bad.account.clear();
    assert!(!valid_go_binding(&bad));
    let mut bad = binding.clone();
    bad.account = "UPPER".into();
    assert!(!valid_go_binding(&bad));
    let mut bad = binding.clone();
    bad.profile_id.clear();
    assert!(!valid_go_binding(&bad));
    let mut bad = binding.clone();
    bad.profile_id = "x".repeat(129);
    assert!(!valid_go_binding(&bad));
    let mut bad = binding.clone();
    bad.profile_id = "has space".into();
    assert!(!valid_go_binding(&bad));
    let mut bad = binding.clone();
    bad.binding_revision = "bad\nvalue".into();
    assert!(!valid_go_binding(&bad));
    let mut bad = binding.clone();
    bad.harness = "codex".into();
    assert!(!valid_go_binding(&bad));
    let mut bad = binding.clone();
    bad.model.clear();
    assert!(!valid_go_binding(&bad));
    let mut bad = binding.clone();
    bad.model = "has space".into();
    assert!(!valid_go_binding(&bad));
    let mut bad = binding.clone();
    bad.model = "m".repeat(257);
    assert!(!valid_go_binding(&bad));

    assert!(!valid_go_start(&GoStart {
        binding: None,
        start: Some(start(&opencode_paid_binding())),
    }));
    assert!(!valid_go_start(&GoStart {
        binding: Some(binding.clone()),
        start: None,
    }));
    let mut mismatched = start(&opencode_paid_binding());
    mismatched.model = MODEL_FREE.into();
    assert!(!valid_go_start(&GoStart {
        binding: Some(binding.clone()),
        start: Some(mismatched),
    }));
    assert!(!valid_go_input(&GoInput {
        binding: Some(binding.clone()),
        input: None,
    }));
    assert!(!valid_go_input(&GoInput {
        binding: Some(binding.clone()),
        input: Some(input(Some(MODEL_FREE))),
    }));
    assert!(!valid_go_steer(&GoSteer {
        binding: Some(binding.clone()),
        steer: None,
    }));
    assert!(!valid_go_steer(&GoSteer {
        binding: Some(binding),
        steer: Some(steer(Some(MODEL_FREE))),
    }));
}

#[test]
fn go_named_limits_cover_nested_content_presets_meta_and_message() {
    let opencode = opencode_paid_binding();

    let mut command = generated_go_input_command(&opencode, None);
    let Some(command::Kind::GoInput(GoInput { input, .. })) = &mut command.kind else {
        unreachable!()
    };
    input.as_mut().unwrap().content = vec![ContentBlock {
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

    let mut command = generated_go_input_command(&opencode, None);
    let Some(command::Kind::GoInput(GoInput { input, .. })) = &mut command.kind else {
        unreachable!()
    };
    input.as_mut().unwrap().settings = Some(SettingsOverride {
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

    let mut command = generated_go_input_command(&opencode, None);
    let Some(command::Kind::GoInput(GoInput { binding, input })) = &mut command.kind else {
        unreachable!()
    };
    input.as_mut().unwrap().content = vec![ContentBlock {
        block: Some(content_block::Block::Text(TextBlock { text: "abc".into() })),
    }];
    binding.as_mut().unwrap().profile_id = "p".repeat(MAX_INPUT_META_BYTES);
    let actual = command.encoded_len() - 3;
    assert!(actual > MAX_INPUT_META_BYTES);
    assert_eq!(
        check_deliver_input(&command),
        Err(LimitError::InputMeta { actual })
    );

    let mut command = generated_go_steer_command(&opencode, None);
    let Some(command::Kind::GoSteer(GoSteer { steer, .. })) = &mut command.kind else {
        unreachable!()
    };
    steer.as_mut().unwrap().content = vec![ContentBlock {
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

    let mut command = generated_go_steer_command(&opencode, None);
    let Some(command::Kind::GoSteer(GoSteer { steer, .. })) = &mut command.kind else {
        unreachable!()
    };
    steer.as_mut().unwrap().settings = Some(SettingsOverride {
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

    let mut command = generated_go_steer_command(&opencode, None);
    let Some(command::Kind::GoSteer(GoSteer { binding, steer })) = &mut command.kind else {
        unreachable!()
    };
    steer.as_mut().unwrap().content = vec![ContentBlock {
        block: Some(content_block::Block::Text(TextBlock { text: "abc".into() })),
    }];
    binding.as_mut().unwrap().profile_id = "p".repeat(MAX_INPUT_META_BYTES);
    let actual = command.encoded_len() - 3;
    assert!(actual > MAX_INPUT_META_BYTES);
    assert_eq!(
        check_deliver_input(&command),
        Err(LimitError::InputMeta { actual })
    );

    let mut command = generated_go_start_command(&opencode);
    let Some(command::Kind::GoStart(GoStart { start, .. })) = &mut command.kind else {
        unreachable!()
    };
    start.as_mut().unwrap().instructions = Some(Instructions {
        text: "z".repeat(MAX_PRESET_TEXT_BYTES + 1),
        ..Default::default()
    });
    assert_eq!(
        check_deliver_input(&command),
        Err(LimitError::InstructionsText {
            actual: MAX_PRESET_TEXT_BYTES + 1
        })
    );

    let mut command = generated_go_start_command(&opencode);
    let Some(command::Kind::GoStart(GoStart { start, .. })) = &mut command.kind else {
        unreachable!()
    };
    start.as_mut().unwrap().workdir = "w".repeat(MAX_MESSAGE_BYTES);
    let actual = command.encoded_len();
    assert!(actual > MAX_MESSAGE_BYTES);
    assert_eq!(
        check_deliver_input(&command),
        Err(LimitError::Message { actual })
    );

    assert_eq!(
        check_deliver_input(&generated_go_start_command(&opencode)),
        Ok(())
    );
    assert_eq!(
        check_deliver_input(&generated_go_input_command(&opencode, None)),
        Ok(())
    );
    assert_eq!(
        check_deliver_input(&generated_go_steer_command(&opencode, None)),
        Ok(())
    );
}

#[test]
fn go_named_debug_redacts_binding_paths_content_and_settings() {
    let canary = "GO_NAMED_DEBUG_CANARY";
    let binding = GoExecutionBinding {
        account: format!("{canary}-account"),
        profile_id: format!("{canary}-profile"),
        binding_revision: format!("{canary}-revision"),
        harness: format!("{canary}-harness"),
        model: format!("{canary}-model"),
        pricing: GoPricing::Paid as i32,
    };
    let start_command = Command {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 1,
        execution_id: EXECUTION_ID.into(),
        execution_generation: 1,
        kind: Some(command::Kind::GoStart(GoStart {
            binding: Some(binding.clone()),
            start: Some(StartExecution {
                workdir: format!("/private/{canary}/work"),
                instructions: Some(Instructions {
                    text: format!("{canary}-instructions"),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        })),
    };
    let input_command = Command {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 1,
        execution_id: EXECUTION_ID.into(),
        execution_generation: 1,
        kind: Some(command::Kind::GoInput(GoInput {
            binding: Some(binding.clone()),
            input: Some(DeliverInput {
                input_id: format!("{canary}-input-id"),
                conversation_id: format!("{canary}-conversation-id"),
                content: vec![ContentBlock {
                    block: Some(content_block::Block::Text(TextBlock {
                        text: format!("{canary}-text"),
                    })),
                }],
                settings: Some(SettingsOverride {
                    model: format!("{canary}-settings-model"),
                    effort: canary.into(),
                    permission_mode: canary.into(),
                    instructions: Some(Instructions {
                        text: format!("{canary}-input-instructions"),
                        ..Default::default()
                    }),
                }),
                ..Default::default()
            }),
        })),
    };
    let steer_command = Command {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 1,
        execution_id: EXECUTION_ID.into(),
        execution_generation: 1,
        kind: Some(command::Kind::GoSteer(GoSteer {
            binding: Some(binding.clone()),
            steer: Some(SteerInput {
                input_id: format!("{canary}-steer-input"),
                conversation_id: format!("{canary}-steer-conversation"),
                content: vec![ContentBlock {
                    block: Some(content_block::Block::Text(TextBlock {
                        text: format!("{canary}-steer-text"),
                    })),
                }],
                settings: Some(SettingsOverride {
                    model: format!("{canary}-steer-model"),
                    ..Default::default()
                }),
                expected_running_command_id: format!("{canary}-running-id"),
            }),
        })),
    };
    let ipc_start = ipc::GoStart {
        binding: Some(binding.clone()),
        start: Some(ipc::StartCli {
            profile: format!("{canary}-profile"),
            workdir: format!("/private/{canary}/start-cli"),
            model: format!("{canary}-start-model"),
            ..Default::default()
        }),
        command: Some(start_command.clone()),
    };
    let ipc_deliver = ipc::GoDeliver {
        binding: Some(binding.clone()),
        deliver: Some(ipc::Deliver {
            command: Some(input_command.clone()),
            files: vec![ipc::LocalFile {
                path: format!("/private/{canary}/file"),
                name: format!("{canary}-file"),
                mime: canary.into(),
                size: 123,
                image: false,
            }],
        }),
    };
    let ownership = Ownership {
        execution_id: EXECUTION_ID.into(),
        conversation_id: CONVERSATION_ID.into(),
        generation: 1,
        go_binding: Some(binding.clone()),
        ..Default::default()
    };
    let control_start = ipc::ControlToSupervisor {
        msg: Some(ipc::control_to_supervisor::Msg::GoStart(ipc_start.clone())),
    };
    let control_deliver = ipc::ControlToSupervisor {
        msg: Some(ipc::control_to_supervisor::Msg::GoDeliver(
            ipc_deliver.clone(),
        )),
    };
    for debug in [
        format!("{binding:?}"),
        format!("{start_command:?}"),
        format!("{input_command:?}"),
        format!("{steer_command:?}"),
        format!("{ipc_start:?}"),
        format!("{ipc_deliver:?}"),
        format!("{ownership:?}"),
        format!("{control_start:?}"),
        format!("{control_deliver:?}"),
    ] {
        assert!(!debug.contains(canary), "canary leaked into {debug}");
        assert!(!debug.contains("/private/"), "path leaked into {debug}");
        assert!(
            debug.contains("_bytes") || debug.contains("bytes"),
            "{debug}"
        );
    }
}

#[test]
fn named_go_command_outcome_uses_control_up_field_thirty_and_roundtrips() {
    let outcome = NamedGoCommandOutcome {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 3,
        restore_generation: PROFILE_ID.into(),
        connection_id: BINDING_REVISION.into(),
        kind: NamedGoCommandOutcomeKind::Collision as i32,
        reason: String::new(),
    };
    let bytes = WireControlUp30 {
        named_go_command_outcome: Some(WireNamedGoOutcome {
            command_id: COMMAND_ID.into(),
            dispatch_attempt: 3,
            restore_generation: PROFILE_ID.into(),
            connection_id: BINDING_REVISION.into(),
            kind: NamedGoCommandOutcomeKind::Collision as i32,
            reason: String::new(),
        }),
    }
    .encode_to_vec();
    let decoded = ControlUp::decode(bytes.as_slice()).unwrap();
    assert_eq!(
        decoded.msg,
        Some(control_up::Msg::NamedGoCommandOutcome(outcome))
    );
    assert_eq!(decoded.encode_to_vec(), bytes);
    // Поле 28 не занято: неизвестный тег не становится известным сообщением.
    let mut unknown = Vec::new();
    // 28 << 3 | 2 = 226 -> varint e2 01, длина 2, пустое поле 1 внутри.
    unknown.extend_from_slice(&[0xe2, 0x01, 0x02, 0x08, 0x00]);
    let decoded = ControlUp::decode(unknown.as_slice()).unwrap();
    assert!(decoded.msg.is_none(), "field 28 stays unused");
}

#[test]
fn named_go_command_outcome_validation_is_bounded_and_closed() {
    let valid = |kind: NamedGoCommandOutcomeKind, reason: &str| NamedGoCommandOutcome {
        command_id: COMMAND_ID.into(),
        dispatch_attempt: 2,
        restore_generation: PROFILE_ID.into(),
        connection_id: BINDING_REVISION.into(),
        kind: kind as i32,
        reason: reason.into(),
    };
    for kind in [
        NamedGoCommandOutcomeKind::Admitted,
        NamedGoCommandOutcomeKind::Duplicate,
        NamedGoCommandOutcomeKind::Stale,
        NamedGoCommandOutcomeKind::Collision,
        NamedGoCommandOutcomeKind::DroppedInvalidId,
    ] {
        assert!(valid_named_go_command_outcome(&valid(kind, "")));
        assert!(!valid_named_go_command_outcome(&valid(kind, "extra")));
    }
    assert_eq!(
        COMMAND_ID.to_uppercase(),
        "00000000-0000-0000-0000-00000000000A"
    );
    assert!(valid_named_go_command_outcome(&valid(
        NamedGoCommandOutcomeKind::Collision,
        ""
    )));
    assert!(valid_named_go_command_outcome(&valid(
        NamedGoCommandOutcomeKind::Rejected,
        "capability_missing"
    )));
    assert!(!valid_named_go_command_outcome(&valid(
        NamedGoCommandOutcomeKind::Rejected,
        ""
    )));
    assert!(!valid_named_go_command_outcome(&valid(
        NamedGoCommandOutcomeKind::Rejected,
        "unknown_custom_reason"
    )));
    let mut bad = valid(NamedGoCommandOutcomeKind::Collision, "");
    bad.kind = NamedGoCommandOutcomeKind::Unspecified as i32;
    assert!(!valid_named_go_command_outcome(&bad));
    bad.kind = 99;
    assert!(!valid_named_go_command_outcome(&bad));
    let mut bad = valid(NamedGoCommandOutcomeKind::Collision, "");
    bad.dispatch_attempt = 0;
    assert!(!valid_named_go_command_outcome(&bad));
    bad.dispatch_attempt = u32::MAX;
    assert!(!valid_named_go_command_outcome(&bad));
    bad.dispatch_attempt = i32::MAX as u32 + 1;
    assert!(!valid_named_go_command_outcome(&bad));
    for mutate in [
        (|value: &mut NamedGoCommandOutcome| value.command_id.clear())
            as fn(&mut NamedGoCommandOutcome),
        |value| value.command_id = format!("{{{COMMAND_ID}}}"),
        |value| value.command_id = COMMAND_ID.to_uppercase(),
        |value| value.command_id = "00000000-0000-0000-0000-000000000000".into(),
        |value| value.restore_generation = "not-a-uuid".into(),
        |value| value.connection_id.clear(),
    ] {
        let mut bad = valid(NamedGoCommandOutcomeKind::Collision, "");
        mutate(&mut bad);
        assert!(!valid_named_go_command_outcome(&bad));
    }
    let mut big = valid(NamedGoCommandOutcomeKind::Collision, "");
    big.reason = "x".repeat(MAX_NAMED_GO_COMMAND_OUTCOME_BYTES);
    assert!(!valid_named_go_command_outcome(&big));
}

#[test]
fn named_go_command_outcome_debug_is_redacted() {
    let canary = "GO_OUTCOME_DEBUG_CANARY";
    let outcome = NamedGoCommandOutcome {
        command_id: format!("{canary}-command"),
        dispatch_attempt: 4,
        restore_generation: format!("{canary}-restore"),
        connection_id: format!("{canary}-connection"),
        kind: NamedGoCommandOutcomeKind::Rejected as i32,
        reason: format!("{canary}-reason"),
    };
    let debug = format!("{outcome:?}");
    assert!(!debug.contains(canary), "{debug}");
    assert!(debug.contains("_bytes"), "{debug}");
}
