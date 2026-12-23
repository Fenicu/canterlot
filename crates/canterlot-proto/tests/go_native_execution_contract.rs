use canterlot_proto::worker::{
    ipc::{self, CompactRequest, ControlToSupervisor, Deliver, StartCli, control_to_supervisor},
    v1::{
        Command, CompactSession, ContentBlock, ControlDown, DeliverInput, GoExecutionBinding,
        GoInput, GoPricing, GoStart, GoSteer, SettingsOverride, StartExecution, SteerInput,
        TextBlock, command, content_block, control_down,
    },
};
use prost::Message;

const COMMAND: &str = "00000000-0000-0000-0000-000000000001";
const EXECUTION: &str = "00000000-0000-0000-0000-000000000002";
const CONVERSATION: &str = "00000000-0000-0000-0000-000000000003";
const INPUT: &str = "00000000-0000-0000-0000-000000000004";
const RUNNING_COMMAND: &str = "00000000-0000-0000-0000-000000000005";
const ATTEMPT: u32 = 3;
const GENERATION: u64 = 4;

// Новые конверты описаны независимо. Сгенерированные типы используются
// только для существующих вложенных операций и для чтения готового кадра.
#[derive(Clone, PartialEq, prost::Message)]
struct WireBinding {
    #[prost(string, tag = "1")]
    profile_name: String,
    #[prost(string, tag = "2")]
    harness: String,
    #[prost(string, tag = "3")]
    native_profile_id: String,
    #[prost(string, tag = "4")]
    native_revision: String,
    #[prost(string, tag = "5")]
    usage_source: String,
    #[prost(string, tag = "6")]
    source_profile_id: String,
    #[prost(string, tag = "7")]
    source_binding_revision: String,
    #[prost(int64, tag = "8")]
    account_revision: i64,
    #[prost(int64, tag = "9")]
    pair_generation: i64,
    #[prost(string, tag = "10")]
    approval_request_id: String,
    #[prost(string, tag = "11")]
    restore_generation: String,
    #[prost(string, tag = "12")]
    target_machine_id: String,
    #[prost(string, tag = "13")]
    model: String,
    #[prost(int32, tag = "14")]
    pricing: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireOperation {
    #[prost(message, optional, tag = "1")]
    binding: Option<WireBinding>,
    // Поле сообщения на проводе. Some(vec![]) сохраняет присутствие CompactSession.
    #[prost(bytes = "vec", optional, tag = "2")]
    operation: Option<Vec<u8>>,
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
    #[prost(oneof = "WireKind", tags = "39, 40, 41, 42")]
    kind: Option<WireKind>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum WireKind {
    #[prost(message, tag = "39")]
    Start(WireOperation),
    #[prost(message, tag = "40")]
    Input(WireOperation),
    #[prost(message, tag = "41")]
    Steer(WireOperation),
    #[prost(message, tag = "42")]
    Compact(WireOperation),
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireDown {
    #[prost(message, optional, tag = "2")]
    command: Option<WireCommand>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireIpcStart {
    #[prost(message, optional, tag = "1")]
    binding: Option<WireBinding>,
    #[prost(message, optional, tag = "2")]
    start: Option<StartCli>,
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
struct WireIpcDeliver {
    #[prost(message, optional, tag = "1")]
    binding: Option<WireBinding>,
    #[prost(message, optional, tag = "2")]
    deliver: Option<WireDeliver>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireIpcCompact {
    #[prost(message, optional, tag = "1")]
    binding: Option<WireBinding>,
    #[prost(message, optional, tag = "2")]
    compact: Option<CompactRequest>,
    #[prost(message, optional, tag = "3")]
    command: Option<WireCommand>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireIpc {
    #[prost(oneof = "WireIpcKind", tags = "24, 25, 26")]
    msg: Option<WireIpcKind>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum WireIpcKind {
    #[prost(message, tag = "24")]
    Start(Box<WireIpcStart>),
    #[prost(message, tag = "25")]
    Deliver(Box<WireIpcDeliver>),
    #[prost(message, tag = "26")]
    Compact(Box<WireIpcCompact>),
}

// Проекции всех прежних ветвей oneof. Тело поля не нужно читать, чтобы
// обнаружить совпадение номера с любой из старых ветвей.
macro_rules! prior_arms {
    ($name:ident { $($field:ident = $tag:literal),+ $(,)? }) => {
        #[derive(Clone, PartialEq, prost::Message)]
        struct $name {
            $(#[prost(bytes = "vec", optional, tag = $tag)]
            $field: Option<Vec<u8>>,)+
        }
    };
}

prior_arms!(PriorCommand {
    input = "10", cancel = "11", withdraw = "12", interrupt = "13",
    start = "14", stop = "15", decision = "16", compact = "17",
    remove = "18", resolve = "19", steer = "20", revoke = "21", goal = "22",
    start_job = "23", cancel_job = "24", stage = "25", collect = "26", cleanup = "27",
    finish_job = "28", attach_runner = "29", forget = "30", guarded_start = "31",
    guarded_input = "32", go_start = "36", go_input = "37", go_steer = "38",
});

prior_arms!(PriorIpc {
    attach = "1", start = "2", deliver = "3", cancel = "4", withdraw = "5",
    interrupt = "6", stop = "7", ship = "8", ack = "9", media = "10",
    decision = "11", agent_call = "12", compact = "13", share = "14", goal = "15",
    guarded_start = "16", guarded_input = "17", catalog = "18", go_start = "22",
    go_deliver = "23",
});

fn synthetic_id(slot: u8) -> String {
    format!("00000000-0000-0000-0000-{slot:012x}")
}

fn bindings() -> [WireBinding; 2] {
    [
        (
            "open-launch",
            "opencode",
            "reader-open",
            "opencode-go/mock-paid",
            2,
        ),
        ("pi-launch", "pi", "reader-pi", "opencode-go/mock-free", 1),
    ]
    .map(|(profile_name, harness, usage_source, model, pricing)| {
        let n = if harness == "opencode" { 32 } else { 64 };
        WireBinding {
            profile_name: profile_name.into(),
            harness: harness.into(),
            native_profile_id: synthetic_id(n),
            native_revision: synthetic_id(n + 1),
            usage_source: usage_source.into(),
            source_profile_id: synthetic_id(n + 2),
            source_binding_revision: synthetic_id(n + 3),
            account_revision: i64::from(n) + 4,
            pair_generation: i64::from(n) + 5,
            approval_request_id: synthetic_id(n + 6),
            restore_generation: synthetic_id(16),
            target_machine_id: synthetic_id(17),
            model: model.into(),
            pricing,
        }
    })
}

fn start(binding: &WireBinding) -> StartExecution {
    StartExecution {
        conversation_id: CONVERSATION.into(),
        harness: binding.harness.clone(),
        native_conversation_id: synthetic_id(18),
        model: binding.model.clone(),
        effort: "high".into(),
        ..Default::default()
    }
}

fn input(binding: &WireBinding) -> DeliverInput {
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

fn steer(binding: &WireBinding) -> SteerInput {
    let input = input(binding);
    SteerInput {
        input_id: input.input_id,
        conversation_id: input.conversation_id,
        content: input.content,
        settings: input.settings,
        expected_running_command_id: RUNNING_COMMAND.into(),
    }
}

fn start_cli(start: StartExecution) -> StartCli {
    StartCli {
        profile: start.harness,
        native_conversation_id: start.native_conversation_id,
        model: start.model,
        effort: start.effort,
        ..Default::default()
    }
}

fn compact_request() -> CompactRequest {
    CompactRequest {
        command_id: COMMAND.into(),
        dispatch_attempt: ATTEMPT,
    }
}

fn wire_operation(binding: &WireBinding, operation: impl Message) -> WireOperation {
    WireOperation {
        binding: Some(binding.clone()),
        operation: Some(operation.encode_to_vec()),
    }
}

fn fixtures(binding: &WireBinding) -> [(&'static str, WireCommand, WireIpc); 4] {
    [
        (
            "start",
            WireKind::Start(wire_operation(binding, start(binding))),
        ),
        (
            "input",
            WireKind::Input(wire_operation(binding, input(binding))),
        ),
        (
            "steer",
            WireKind::Steer(wire_operation(binding, steer(binding))),
        ),
        (
            "compact",
            WireKind::Compact(wire_operation(binding, CompactSession {})),
        ),
    ]
    .map(|(name, kind)| {
        let command = WireCommand {
            command_id: COMMAND.into(),
            dispatch_attempt: ATTEMPT,
            execution_id: EXECUTION.into(),
            execution_generation: GENERATION,
            kind: Some(kind.clone()),
        };
        let ipc = match kind {
            WireKind::Start(_) => WireIpcKind::Start(Box::new(WireIpcStart {
                binding: Some(binding.clone()),
                start: Some(start_cli(start(binding))),
                command: Some(command.clone()),
            })),
            WireKind::Input(_) | WireKind::Steer(_) => {
                WireIpcKind::Deliver(Box::new(WireIpcDeliver {
                    binding: Some(binding.clone()),
                    deliver: Some(WireDeliver {
                        command: Some(command.clone()),
                        files: Vec::new(),
                    }),
                }))
            }
            WireKind::Compact(_) => WireIpcKind::Compact(Box::new(WireIpcCompact {
                binding: Some(binding.clone()),
                compact: Some(compact_request()),
                command: Some(command.clone()),
            })),
        };
        (name, command, WireIpc { msg: Some(ipc) })
    })
}

fn assert_worker_roundtrip(operation: &str) {
    for binding in bindings() {
        let (_, command, _) = fixtures(&binding)
            .into_iter()
            .find(|(name, _, _)| *name == operation)
            .unwrap();
        let wire = WireDown {
            command: Some(command),
        };
        let decoded = ControlDown::decode(wire.encode_to_vec().as_slice()).unwrap();
        let Some(control_down::Msg::Command(command)) = &decoded.msg else {
            panic!("missing worker command for {}/{operation}", binding.harness);
        };
        assert!(
            command.kind.is_some(),
            "worker decoder did not recognize native {}/{operation}",
            binding.harness
        );
        let actual = WireDown::decode(decoded.encode_to_vec().as_slice()).unwrap();
        assert_eq!(actual, wire, "worker {}/{operation}", binding.harness);
    }
}

fn assert_ipc_roundtrip(operation: &str) {
    for binding in bindings() {
        let (_, _, wire) = fixtures(&binding)
            .into_iter()
            .find(|(name, _, _)| *name == operation)
            .unwrap();
        let decoded = ControlToSupervisor::decode(wire.encode_to_vec().as_slice()).unwrap();
        assert!(
            decoded.msg.is_some(),
            "supervisor decoder did not recognize native {}/{operation}",
            binding.harness
        );
        let actual = WireIpc::decode(decoded.encode_to_vec().as_slice()).unwrap();
        assert_eq!(actual, wire, "supervisor {}/{operation}", binding.harness);
    }
}

macro_rules! roundtrip_cases {
    ($check:ident, $($test:ident = $op:literal),+ $(,)?) => {
        $(
            #[test]
            fn $test() {
                $check($op);
            }
        )+
    };
}

roundtrip_cases!(
    assert_worker_roundtrip,
    worker_native_start = "start",
    worker_native_input = "input",
    worker_native_steer = "steer",
    worker_native_compact = "compact",
);

roundtrip_cases!(
    assert_ipc_roundtrip,
    supervisor_native_start = "start",
    supervisor_native_input = "input",
    supervisor_native_steer = "steer",
    supervisor_native_compact = "compact",
);

#[test]
fn prior_worker_has_no_native_operation() {
    for binding in bindings() {
        for (operation, command, _) in fixtures(&binding) {
            let prior = PriorCommand::decode(command.encode_to_vec().as_slice()).unwrap();
            assert_eq!(
                prior,
                PriorCommand::default(),
                "{}/{operation}",
                binding.harness
            );
        }
    }
}

#[test]
fn prior_supervisor_has_no_native_operation() {
    for binding in bindings() {
        for (operation, _, ipc) in fixtures(&binding) {
            let prior = PriorIpc::decode(ipc.encode_to_vec().as_slice()).unwrap();
            assert_eq!(
                prior,
                PriorIpc::default(),
                "{}/{operation}",
                binding.harness
            );
        }
    }
}

fn legacy() -> (WireBinding, GoExecutionBinding) {
    let [wire, _] = bindings();
    let managed = GoExecutionBinding {
        account: wire.usage_source.clone(),
        profile_id: wire.source_profile_id.clone(),
        binding_revision: wire.source_binding_revision.clone(),
        harness: wire.harness.clone(),
        model: wire.model.clone(),
        pricing: GoPricing::Paid as i32,
    };
    (wire, managed)
}

fn legacy_command(kind: command::Kind) -> Command {
    Command {
        command_id: COMMAND.into(),
        dispatch_attempt: ATTEMPT,
        execution_id: EXECUTION.into(),
        execution_generation: GENERATION,
        kind: Some(kind),
    }
}

#[test]
fn prior_worker_ordinary_and_managed_operations_roundtrip() {
    let (wire, managed) = legacy();
    let start = start(&wire);
    let input = input(&wire);
    let steer = steer(&wire);
    macro_rules! check {
        ($arm:ident, $variant:ident, $body:expr) => {{
            let body = $body;
            let prior = PriorCommand {
                $arm: Some(body.encode_to_vec()),
                ..Default::default()
            };
            let decoded = Command::decode(prior.encode_to_vec().as_slice()).unwrap();
            let command = legacy_command(command::Kind::$variant(body));
            assert_eq!(decoded.kind, command.kind);
            let bytes = command.encode_to_vec();
            assert_eq!(PriorCommand::decode(bytes.as_slice()).unwrap(), prior);
            assert_eq!(Command::decode(bytes.as_slice()).unwrap(), command);
        }};
    }
    check!(start, StartExecution, start.clone());
    check!(input, DeliverInput, input.clone());
    check!(steer, SteerInput, steer.clone());
    check!(compact, CompactSession, CompactSession {});
    check!(
        go_start,
        GoStart,
        GoStart {
            binding: Some(managed.clone()),
            start: Some(start)
        }
    );
    check!(
        go_input,
        GoInput,
        GoInput {
            binding: Some(managed.clone()),
            input: Some(input)
        }
    );
    check!(
        go_steer,
        GoSteer,
        GoSteer {
            binding: Some(managed),
            steer: Some(steer)
        }
    );
}

#[test]
fn prior_supervisor_ordinary_and_managed_operations_roundtrip() {
    let (wire, managed) = legacy();
    let start = start(&wire);
    let cli = start_cli(start.clone());
    let go_cli = cli.clone();
    let input = input(&wire);
    let steer = steer(&wire);
    macro_rules! check {
        ($arm:ident, $variant:ident, $body:expr) => {{
            let body = $body;
            let prior = PriorIpc {
                $arm: Some(body.encode_to_vec()),
                ..Default::default()
            };
            let expected = ControlToSupervisor {
                msg: Some(control_to_supervisor::Msg::$variant(body)),
            };
            let decoded = ControlToSupervisor::decode(prior.encode_to_vec().as_slice()).unwrap();
            assert_eq!(decoded, expected);
            assert_eq!(
                PriorIpc::decode(decoded.encode_to_vec().as_slice()).unwrap(),
                prior
            );
        }};
    }
    check!(start, StartCli, cli);
    check!(
        deliver,
        Deliver,
        Deliver {
            command: Some(legacy_command(command::Kind::DeliverInput(input.clone()))),
            files: Vec::new(),
        }
    );
    check!(
        deliver,
        Deliver,
        Deliver {
            command: Some(legacy_command(command::Kind::SteerInput(steer.clone()))),
            files: Vec::new(),
        }
    );
    check!(compact, Compact, compact_request());
    check!(
        go_start,
        GoStart,
        ipc::GoStart {
            binding: Some(managed.clone()),
            start: Some(go_cli),
            command: Some(legacy_command(command::Kind::GoStart(GoStart {
                binding: Some(managed.clone()),
                start: Some(start),
            }))),
        }
    );
    check!(
        go_deliver,
        GoDeliver,
        ipc::GoDeliver {
            binding: Some(managed.clone()),
            deliver: Some(Deliver {
                command: Some(legacy_command(command::Kind::GoInput(GoInput {
                    binding: Some(managed.clone()),
                    input: Some(input),
                }))),
                files: Vec::new(),
            }),
        }
    );
    check!(
        go_deliver,
        GoDeliver,
        ipc::GoDeliver {
            binding: Some(managed.clone()),
            deliver: Some(Deliver {
                command: Some(legacy_command(command::Kind::GoSteer(GoSteer {
                    binding: Some(managed),
                    steer: Some(steer),
                }))),
                files: Vec::new(),
            }),
        }
    );
}
