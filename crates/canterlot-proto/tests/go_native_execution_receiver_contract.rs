use canterlot_proto::{
    go_native_execution::{
        MAX_NATIVE_GO_COMMAND_OUTCOME_BYTES, NATIVE_GO_REJECTION_REASON_CODES,
        normalize_native_rejection_reason, same_native_execution_identity,
        valid_native_fixed_operation, valid_native_go_command_outcome, valid_native_input_switch,
        valid_native_rejection_reason, valid_ownership_bindings,
    },
    limits::{NAMED_GO_REJECTION_REASON_CODES, valid_named_go_command_outcome},
    worker::{
        ipc::{Ownership, OwnershipPhase},
        v1::{
            ControlUp, GoExecutionBinding, GoNativeExecutionBinding, GoPricing,
            NamedGoCommandOutcome, NamedGoCommandOutcomeKind, NativeGoCommandOutcome,
            NativeGoCommandOutcomeKind, control_up,
        },
    },
};
use prost::Message;

const COMMAND: &str = "00000000-0000-0000-0000-00000000000a";
const EXECUTION: &str = "00000000-0000-0000-0000-000000000002";
const CONVERSATION: &str = "00000000-0000-0000-0000-000000000003";

// Независимые записи нового провода: поля повторяют контракт и не зависят
// от сгенерированных типов при кодировании фикстур.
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
struct WireManagedBinding {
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
struct WireOwnership {
    #[prost(string, tag = "1")]
    execution_id: String,
    #[prost(uint64, tag = "2")]
    generation: u64,
    #[prost(string, tag = "3")]
    conversation_id: String,
    #[prost(string, tag = "4")]
    boot_id: String,
    #[prost(string, tag = "5")]
    exec_dir: String,
    #[prost(uint32, tag = "6")]
    supervisor_pid: u32,
    #[prost(uint64, tag = "7")]
    supervisor_start_ticks: u64,
    #[prost(uint32, tag = "8")]
    cli_pid: u32,
    #[prost(uint64, tag = "9")]
    cli_start_ticks: u64,
    #[prost(string, tag = "10")]
    ipc_socket: String,
    #[prost(bytes = "vec", tag = "11")]
    secret_sha256: Vec<u8>,
    #[prost(string, tag = "12")]
    sj_journal_id: String,
    #[prost(uint32, tag = "13")]
    ipc_protocol_version: u32,
    #[prost(int32, tag = "14")]
    phase: i32,
    #[prost(string, tag = "15")]
    released_reason: String,
    #[prost(uint64, tag = "16")]
    reclaimed_cj_seq: u64,
    #[prost(string, tag = "17")]
    native_conversation_id: String,
    #[prost(message, optional, tag = "20")]
    go_binding: Option<WireManagedBinding>,
    #[prost(message, optional, tag = "21")]
    go_native_binding: Option<WireBinding>,
}

// Прежний читатель владения: все поля до 20 и ни одного поля 21.
#[derive(Clone, PartialEq, prost::Message)]
struct PriorOwnership {
    #[prost(string, tag = "1")]
    execution_id: String,
    #[prost(uint64, tag = "2")]
    generation: u64,
    #[prost(string, tag = "3")]
    conversation_id: String,
    #[prost(string, tag = "4")]
    boot_id: String,
    #[prost(string, tag = "5")]
    exec_dir: String,
    #[prost(uint32, tag = "6")]
    supervisor_pid: u32,
    #[prost(uint64, tag = "7")]
    supervisor_start_ticks: u64,
    #[prost(uint32, tag = "8")]
    cli_pid: u32,
    #[prost(uint64, tag = "9")]
    cli_start_ticks: u64,
    #[prost(string, tag = "10")]
    ipc_socket: String,
    #[prost(bytes = "vec", tag = "11")]
    secret_sha256: Vec<u8>,
    #[prost(string, tag = "12")]
    sj_journal_id: String,
    #[prost(uint32, tag = "13")]
    ipc_protocol_version: u32,
    #[prost(int32, tag = "14")]
    phase: i32,
    #[prost(string, tag = "15")]
    released_reason: String,
    #[prost(uint64, tag = "16")]
    reclaimed_cj_seq: u64,
    #[prost(string, tag = "17")]
    native_conversation_id: String,
    #[prost(message, optional, tag = "20")]
    go_binding: Option<WireManagedBinding>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireNamedOutcome {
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
struct WireNativeOutcome {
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
    named_go_command_outcome: Option<WireNamedOutcome>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireControlUp32 {
    #[prost(message, optional, tag = "32")]
    native_go_command_outcome: Option<WireNativeOutcome>,
}

macro_rules! prior_control_up {
    ($name:ident, $($field:ident = $tag:literal),+ $(,)?) => {
        #[derive(Clone, PartialEq, prost::Message)]
        struct $name {
            $(
                #[prost(bytes = "vec", optional, tag = $tag)]
                $field: Option<Vec<u8>>,
            )+
        }
    };
}

prior_control_up!(
    PriorControlUp,
    f1 = "1",
    f2 = "2",
    f3 = "3",
    f4 = "4",
    f5 = "5",
    f6 = "6",
    f7 = "7",
    f8 = "8",
    f9 = "9",
    f10 = "10",
    f11 = "11",
    f12 = "12",
    f13 = "13",
    f14 = "14",
    f15 = "15",
    f16 = "16",
    f17 = "17",
    f18 = "18",
    f19 = "19",
    f20 = "20",
    f21 = "21",
    f22 = "22",
    f23 = "23",
    f24 = "24",
    f25 = "25",
    f26 = "26",
    f27 = "27",
    f29 = "29",
    f30 = "30",
    f31 = "31",
);

fn id(slot: u8) -> String {
    format!("00000000-0000-0000-0000-{slot:012x}")
}

fn wire_binding(harness: &str, model: &str, pricing: i32) -> WireBinding {
    let n = if harness == "opencode" { 0x20 } else { 0x40 };
    WireBinding {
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
        model: model.into(),
        pricing,
    }
}

fn binding(harness: &str) -> GoNativeExecutionBinding {
    generated_binding(&wire_binding(
        harness,
        "opencode-go/mock-paid",
        GoPricing::Paid as i32,
    ))
}

fn generated_binding(binding: &WireBinding) -> GoNativeExecutionBinding {
    GoNativeExecutionBinding {
        profile_name: binding.profile_name.clone(),
        harness: binding.harness.clone(),
        native_profile_id: binding.native_profile_id.clone(),
        native_revision: binding.native_revision.clone(),
        usage_source: binding.usage_source.clone(),
        source_profile_id: binding.source_profile_id.clone(),
        source_binding_revision: binding.source_binding_revision.clone(),
        account_revision: binding.account_revision,
        pair_generation: binding.pair_generation,
        approval_request_id: binding.approval_request_id.clone(),
        restore_generation: binding.restore_generation.clone(),
        target_machine_id: binding.target_machine_id.clone(),
        model: binding.model.clone(),
        pricing: binding.pricing,
    }
}

fn managed_wire() -> (WireManagedBinding, GoExecutionBinding) {
    let wire = WireManagedBinding {
        account: "go-primary".into(),
        profile_id: id(0x30),
        binding_revision: id(0x31),
        harness: "opencode".into(),
        model: "opencode-go/mock-paid".into(),
        pricing: GoPricing::Paid as i32,
    };
    let generated = GoExecutionBinding {
        account: wire.account.clone(),
        profile_id: wire.profile_id.clone(),
        binding_revision: wire.binding_revision.clone(),
        harness: wire.harness.clone(),
        model: wire.model.clone(),
        pricing: wire.pricing,
    };
    (wire, generated)
}

fn wire_ownership(
    go_binding: Option<WireManagedBinding>,
    go_native_binding: Option<WireBinding>,
) -> WireOwnership {
    WireOwnership {
        execution_id: EXECUTION.into(),
        generation: 7,
        conversation_id: CONVERSATION.into(),
        boot_id: "boot-a".into(),
        exec_dir: "/srv/execution".into(),
        supervisor_pid: 123,
        supervisor_start_ticks: 456,
        cli_pid: 124,
        cli_start_ticks: 457,
        ipc_socket: "/srv/execution/ipc.sock".into(),
        secret_sha256: vec![7; 32],
        sj_journal_id: "sj-a".into(),
        ipc_protocol_version: 1,
        phase: OwnershipPhase::Attached as i32,
        released_reason: "normal_exit".into(),
        reclaimed_cj_seq: 9,
        native_conversation_id: "native-a".into(),
        go_binding,
        go_native_binding,
    }
}

fn prior_ownership(go_binding: Option<WireManagedBinding>) -> PriorOwnership {
    PriorOwnership {
        execution_id: EXECUTION.into(),
        generation: 7,
        conversation_id: CONVERSATION.into(),
        boot_id: "boot-a".into(),
        exec_dir: "/srv/execution".into(),
        supervisor_pid: 123,
        supervisor_start_ticks: 456,
        cli_pid: 124,
        cli_start_ticks: 457,
        ipc_socket: "/srv/execution/ipc.sock".into(),
        secret_sha256: vec![7; 32],
        sj_journal_id: "sj-a".into(),
        ipc_protocol_version: 1,
        phase: OwnershipPhase::Attached as i32,
        released_reason: "normal_exit".into(),
        reclaimed_cj_seq: 9,
        native_conversation_id: "native-a".into(),
        go_binding,
    }
}

fn native_outcome(kind: NativeGoCommandOutcomeKind, reason: &str) -> NativeGoCommandOutcome {
    NativeGoCommandOutcome {
        command_id: COMMAND.into(),
        dispatch_attempt: 3,
        restore_generation: id(0x10),
        connection_id: id(0x41),
        kind: kind as i32,
        reason: reason.into(),
    }
}

#[test]
fn generated_native_binding_matches_wire_mirror_shape() {
    let wire = wire_binding("opencode", "opencode-go/mock-paid", GoPricing::Paid as i32);
    let generated = generated_binding(&wire);
    assert_eq!(
        GoNativeExecutionBinding::decode(wire.encode_to_vec().as_slice()).unwrap(),
        generated
    );
    assert_eq!(generated.encode_to_vec(), wire.encode_to_vec());
    let pi = wire_binding("pi", "opencode-go/mock-free", GoPricing::Free as i32);
    assert_eq!(
        GoNativeExecutionBinding::decode(pi.encode_to_vec().as_slice()).unwrap(),
        generated_binding(&pi)
    );
}

#[test]
fn ownership_native_binding_roundtrips_on_field_21() {
    for wire in [
        wire_binding("opencode", "opencode-go/mock-paid", GoPricing::Paid as i32),
        wire_binding("pi", "opencode-go/mock-free", GoPricing::Free as i32),
    ] {
        let bytes = wire_ownership(None, Some(wire.clone())).encode_to_vec();
        let decoded = Ownership::decode(bytes.as_slice()).unwrap();
        assert_eq!(decoded.execution_id, EXECUTION);
        assert_eq!(decoded.generation, 7);
        assert_eq!(decoded.conversation_id, CONVERSATION);
        assert_eq!(decoded.phase, OwnershipPhase::Attached as i32);
        assert_eq!(decoded.go_binding, None);
        assert_eq!(decoded.go_native_binding, Some(generated_binding(&wire)));
        assert_eq!(decoded.encode_to_vec(), bytes);
        assert!(valid_ownership_bindings(&decoded));
    }
    let only = Ownership {
        go_native_binding: Some(binding("opencode")),
        ..Default::default()
    }
    .encode_to_vec();
    assert!(only.starts_with(&[0xaa, 0x01]), "field 21 key: {only:?}");
}

#[test]
fn prior_ownership_reader_ignores_field_21_and_preserves_legacy_fields() {
    let (managed_wire, managed) = managed_wire();
    let native_wire = wire_binding("opencode", "opencode-go/mock-paid", GoPricing::Paid as i32);
    let bytes =
        wire_ownership(Some(managed_wire.clone()), Some(native_wire.clone())).encode_to_vec();
    let old = PriorOwnership::decode(bytes.as_slice()).unwrap();
    assert_eq!(old, prior_ownership(Some(managed_wire.clone())));
    assert_eq!(old.go_binding.as_ref(), Some(&managed_wire));
    let old_bytes = old.encode_to_vec();
    assert!(!old_bytes.is_empty());
    assert_eq!(
        old_bytes,
        prior_ownership(Some(managed_wire)).encode_to_vec()
    );
    let back = Ownership::decode(old_bytes.as_slice()).unwrap();
    assert_eq!(back.go_binding, Some(managed));
    assert_eq!(back.go_native_binding, None);

    let legacy_bytes = prior_ownership(None).encode_to_vec();
    let legacy = Ownership::decode(legacy_bytes.as_slice()).unwrap();
    assert_eq!(legacy.encode_to_vec(), legacy_bytes);
    assert_eq!(legacy.go_binding, None);
    assert_eq!(legacy.go_native_binding, None);
    assert!(valid_ownership_bindings(&legacy));
}

#[test]
fn ownership_bindings_reject_only_the_dual_shape() {
    let (managed_wire, managed) = managed_wire();
    let native = binding("opencode");

    let neither = Ownership::default();
    assert!(valid_ownership_bindings(&neither));
    let managed_only = Ownership {
        go_binding: Some(managed.clone()),
        ..Default::default()
    };
    assert!(valid_ownership_bindings(&managed_only));
    let native_only = Ownership {
        go_native_binding: Some(native.clone()),
        ..Default::default()
    };
    assert!(valid_ownership_bindings(&native_only));

    let dual = wire_ownership(
        Some(managed_wire),
        Some(wire_binding(
            "opencode",
            "opencode-go/mock-paid",
            GoPricing::Paid as i32,
        )),
    );
    let decoded = Ownership::decode(dual.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded.go_binding.as_ref(), Some(&managed));
    assert_eq!(decoded.go_native_binding, Some(native));
    assert!(!valid_ownership_bindings(&decoded));
}

#[test]
fn native_go_command_outcome_roundtrips_on_control_up_field_32() {
    let outcome = native_outcome(NativeGoCommandOutcomeKind::Rejected, "capability_missing");
    let bytes = WireControlUp32 {
        native_go_command_outcome: Some(WireNativeOutcome {
            command_id: outcome.command_id.clone(),
            dispatch_attempt: outcome.dispatch_attempt,
            restore_generation: outcome.restore_generation.clone(),
            connection_id: outcome.connection_id.clone(),
            kind: outcome.kind,
            reason: outcome.reason.clone(),
        }),
    }
    .encode_to_vec();
    assert_eq!(&bytes[..2], &[0x82, 0x02], "field 32 key");
    let decoded = ControlUp::decode(bytes.as_slice()).unwrap();
    assert_eq!(
        decoded.msg,
        Some(control_up::Msg::NativeGoCommandOutcome(outcome))
    );
    assert_eq!(decoded.encode_to_vec(), bytes);
}

#[test]
fn prior_control_up_reader_ignores_field_32_and_keeps_named_outcomes() {
    let native = native_outcome(NativeGoCommandOutcomeKind::Rejected, "capability_missing");
    let bytes = WireControlUp32 {
        native_go_command_outcome: Some(WireNativeOutcome {
            command_id: native.command_id.clone(),
            dispatch_attempt: native.dispatch_attempt,
            restore_generation: native.restore_generation.clone(),
            connection_id: native.connection_id.clone(),
            kind: native.kind,
            reason: native.reason.clone(),
        }),
    }
    .encode_to_vec();
    let old = PriorControlUp::decode(bytes.as_slice()).unwrap();
    assert_eq!(old, PriorControlUp::default());
    assert_eq!(old.encode_to_vec(), Vec::<u8>::new());
    assert!(
        matches!(
            ControlUp::decode(bytes.as_slice()).unwrap().msg,
            Some(control_up::Msg::NativeGoCommandOutcome(_))
        ),
        "native tag must not decode as a named outcome"
    );

    let named = NamedGoCommandOutcome {
        command_id: COMMAND.into(),
        dispatch_attempt: 3,
        restore_generation: id(0x10),
        connection_id: id(0x41),
        kind: NamedGoCommandOutcomeKind::Collision as i32,
        reason: String::new(),
    };
    let named_bytes = WireControlUp30 {
        named_go_command_outcome: Some(WireNamedOutcome {
            command_id: named.command_id.clone(),
            dispatch_attempt: named.dispatch_attempt,
            restore_generation: named.restore_generation.clone(),
            connection_id: named.connection_id.clone(),
            kind: named.kind,
            reason: named.reason.clone(),
        }),
    }
    .encode_to_vec();
    let decoded = ControlUp::decode(named_bytes.as_slice()).unwrap();
    assert_eq!(
        decoded.msg,
        Some(control_up::Msg::NamedGoCommandOutcome(named.clone()))
    );
    assert_eq!(decoded.encode_to_vec(), named_bytes);
    assert!(valid_named_go_command_outcome(&named));
    let old = PriorControlUp::decode(named_bytes.as_slice()).unwrap();
    assert_eq!(old.f30, Some(named.encode_to_vec()));
    assert!(old.f1.is_none());

    let mut unknown = Vec::new();
    // 28 << 3 | 2 = 226 -> varint e2 01, длина 2, пустое поле 1 внутри.
    unknown.extend_from_slice(&[0xe2, 0x01, 0x02, 0x08, 0x00]);
    assert!(ControlUp::decode(unknown.as_slice()).unwrap().msg.is_none());
}

#[test]
fn native_rejection_reason_codes_are_closed_and_normalized() {
    let mut sorted = NATIVE_GO_REJECTION_REASON_CODES.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(
        sorted.len(),
        NATIVE_GO_REJECTION_REASON_CODES.len(),
        "reason codes must be unique"
    );
    for code in NATIVE_GO_REJECTION_REASON_CODES {
        assert!(valid_native_rejection_reason(code), "{code}");
        assert_eq!(normalize_native_rejection_reason(code), *code);
    }
    for code in NAMED_GO_REJECTION_REASON_CODES {
        assert!(
            valid_native_rejection_reason(code),
            "shared reason missing: {code}"
        );
    }
    for required in [
        "already_transmitted",
        "already_terminal",
        "capability_missing",
        "unsupported_command",
        "generation_mismatch",
        "workdir_not_allowed",
        "attachment_unavailable",
        "local_native_binding_invalid",
        "local_native_machine_mismatch",
        "local_native_restore_mismatch",
        "local_native_config_mismatch",
        "local_native_identity_unavailable",
        "local_native_identity_mismatch",
        "local_native_root_invalid",
        "local_native_source_unavailable",
        "local_native_source_changed",
        "local_native_source_rejected",
        "local_native_busy",
        "local_native_lock_unavailable",
        "go_native_pi_login_changed",
        "go_native_pi_catalog_busy",
        "native_go_unavailable",
    ] {
        assert!(valid_native_rejection_reason(required), "{required}");
    }
    let canary = "RAW_REASON_CANARY\n/path";
    for bad in [
        "",
        canary,
        "UPPER",
        " capability_missing",
        "capability_missing ",
    ] {
        assert!(!valid_native_rejection_reason(bad), "{bad:?}");
        let normalized = normalize_native_rejection_reason(bad);
        assert_eq!(normalized, "unsupported_command");
        assert!(!normalized.contains(canary));
        assert!(!normalized.contains("RAW_REASON_CANARY"));
    }
}

#[test]
fn native_outcome_validation_is_bounded_closed_and_typed() {
    for (number, name) in [
        (0, "NATIVE_GO_COMMAND_OUTCOME_KIND_UNSPECIFIED"),
        (1, "NATIVE_GO_COMMAND_OUTCOME_KIND_ADMITTED"),
        (2, "NATIVE_GO_COMMAND_OUTCOME_KIND_DUPLICATE"),
        (3, "NATIVE_GO_COMMAND_OUTCOME_KIND_STALE"),
        (4, "NATIVE_GO_COMMAND_OUTCOME_KIND_REJECTED"),
        (5, "NATIVE_GO_COMMAND_OUTCOME_KIND_COLLISION"),
        (6, "NATIVE_GO_COMMAND_OUTCOME_KIND_DROPPED_INVALID_ID"),
    ] {
        let kind = NativeGoCommandOutcomeKind::try_from(number).unwrap();
        assert_eq!(kind.as_str_name(), name);
        assert_eq!(kind as i32, number);
    }
    assert!(NativeGoCommandOutcomeKind::try_from(7).is_err());
    assert!(NativeGoCommandOutcomeKind::try_from(-1).is_err());

    for kind in [
        NativeGoCommandOutcomeKind::Admitted,
        NativeGoCommandOutcomeKind::Duplicate,
        NativeGoCommandOutcomeKind::Stale,
        NativeGoCommandOutcomeKind::Collision,
        NativeGoCommandOutcomeKind::DroppedInvalidId,
    ] {
        let valid = native_outcome(kind, "");
        assert!(valid_native_go_command_outcome(&valid), "{kind:?}");
        assert!(valid.encoded_len() <= MAX_NATIVE_GO_COMMAND_OUTCOME_BYTES);
        assert!(!valid_native_go_command_outcome(&native_outcome(
            kind, "extra"
        )));
        assert!(!valid_native_go_command_outcome(&native_outcome(
            kind,
            "capability_missing"
        )));
    }
    for reason in NATIVE_GO_REJECTION_REASON_CODES {
        let valid = native_outcome(NativeGoCommandOutcomeKind::Rejected, reason);
        assert!(valid_native_go_command_outcome(&valid), "{reason}");
    }
    for bad in [
        "",
        "unknown_custom_reason",
        "RAW_OUTCOME_CANARY\n/path",
        "CAPABILITY_MISSING",
    ] {
        assert!(
            !valid_native_go_command_outcome(&native_outcome(
                NativeGoCommandOutcomeKind::Rejected,
                bad
            )),
            "{bad:?}"
        );
    }

    let mut bad = native_outcome(NativeGoCommandOutcomeKind::Collision, "");
    bad.kind = NativeGoCommandOutcomeKind::Unspecified as i32;
    assert!(!valid_native_go_command_outcome(&bad));
    bad.kind = 99;
    assert!(!valid_native_go_command_outcome(&bad));
    bad.kind = -1;
    assert!(!valid_native_go_command_outcome(&bad));
    for attempt in [0, u32::MAX, i32::MAX as u32 + 1] {
        let mut bad = native_outcome(NativeGoCommandOutcomeKind::Collision, "");
        bad.dispatch_attempt = attempt;
        assert!(!valid_native_go_command_outcome(&bad), "{attempt}");
    }
    for mutate in [
        (|value: &mut NativeGoCommandOutcome| value.command_id.clear())
            as fn(&mut NativeGoCommandOutcome),
        |value| value.command_id = format!("{{{COMMAND}}}"),
        |value| value.command_id = COMMAND.to_uppercase(),
        |value| value.command_id = "00000000-0000-0000-0000-000000000000".into(),
        |value| value.restore_generation = "not-a-uuid".into(),
        |value| value.restore_generation.clear(),
        |value| value.connection_id.clear(),
        |value| value.connection_id = COMMAND.to_uppercase(),
    ] {
        let mut bad = native_outcome(NativeGoCommandOutcomeKind::Collision, "");
        mutate(&mut bad);
        assert!(!valid_native_go_command_outcome(&bad));
    }
    let mut big = native_outcome(NativeGoCommandOutcomeKind::Collision, "");
    big.reason = "x".repeat(MAX_NATIVE_GO_COMMAND_OUTCOME_BYTES);
    assert!(!valid_native_go_command_outcome(&big));
    let mut huge = native_outcome(NativeGoCommandOutcomeKind::Rejected, "capability_missing");
    huge.reason
        .push_str(&"x".repeat(MAX_NATIVE_GO_COMMAND_OUTCOME_BYTES));
    assert!(!valid_native_go_command_outcome(&huge));
}

#[test]
fn same_native_identity_compares_all_twelve_fields_not_labels_or_model() {
    let base = binding("opencode");
    assert!(same_native_execution_identity(&base, &base));

    let mut model_changed = base.clone();
    model_changed.model = "opencode-go/mock-free".into();
    model_changed.pricing = GoPricing::Free as i32;
    assert!(same_native_execution_identity(&base, &model_changed));
    assert!(!valid_native_fixed_operation(&base, &model_changed));

    let mut pricing_changed = base.clone();
    pricing_changed.pricing = GoPricing::Free as i32;
    assert!(same_native_execution_identity(&base, &pricing_changed));
    assert!(!valid_native_fixed_operation(&base, &pricing_changed));

    macro_rules! reject_identity_change {
        ($field:ident, $value:expr) => {{
            let mut changed = base.clone();
            changed.$field = $value;
            assert!(
                !same_native_execution_identity(&base, &changed),
                "identity must compare {}",
                stringify!($field)
            );
            assert!(
                !valid_native_fixed_operation(&base, &changed),
                "fixed operation must reject {}",
                stringify!($field)
            );
        }};
    }
    reject_identity_change!(profile_name, "open-launch-other".into());
    reject_identity_change!(harness, "pi".into());
    reject_identity_change!(native_profile_id, id(0x71));
    reject_identity_change!(native_revision, id(0x72));
    reject_identity_change!(usage_source, "reader-other".into());
    reject_identity_change!(source_profile_id, id(0x73));
    reject_identity_change!(source_binding_revision, id(0x74));
    reject_identity_change!(account_revision, base.account_revision + 1);
    reject_identity_change!(pair_generation, base.pair_generation + 1);
    reject_identity_change!(approval_request_id, id(0x75));
    reject_identity_change!(restore_generation, id(0x76));
    reject_identity_change!(target_machine_id, id(0x77));

    // Одинаковые подписи не делают две разные личности одной.
    let mut same_labels = base.clone();
    same_labels.native_profile_id = id(0x78);
    same_labels.source_profile_id = base.source_profile_id.clone();
    assert!(!same_native_execution_identity(&base, &same_labels));

    let mut invalid = base.clone();
    invalid.profile_name.clear();
    assert!(!same_native_execution_identity(&invalid, &invalid));
    assert!(!same_native_execution_identity(&base, &invalid));
    assert!(!same_native_execution_identity(&invalid, &base));
    assert!(!valid_native_fixed_operation(&invalid, &invalid));
    assert!(!valid_native_fixed_operation(&base, &invalid));

    let pi = binding("pi");
    assert!(same_native_execution_identity(&pi, &pi));
    assert!(valid_native_fixed_operation(&base, &base));
    assert!(valid_native_fixed_operation(&pi, &pi));
}

#[test]
fn native_input_switch_is_explicit_consistent_and_pricing_validated() {
    let base = binding("opencode");
    assert!(valid_native_input_switch(&base, &base, None));
    assert!(valid_native_input_switch(&base, &base, Some("")));
    assert!(valid_native_input_switch(&base, &base, Some(&base.model)));
    assert!(!valid_native_input_switch(
        &base,
        &base,
        Some("opencode-go/other")
    ));

    let mut switched = base.clone();
    switched.model = "opencode-go/mock-free".into();
    switched.pricing = GoPricing::Free as i32;
    assert!(valid_native_input_switch(
        &base,
        &switched,
        Some(&switched.model)
    ));
    assert!(!valid_native_input_switch(&base, &switched, None));
    assert!(!valid_native_input_switch(
        &base,
        &switched,
        Some(&base.model)
    ));
    assert!(!valid_native_input_switch(&base, &switched, Some("")));
    assert!(!valid_native_input_switch(
        &base,
        &switched,
        Some("opencode-go/other")
    ));
    assert!(valid_native_input_switch(
        &switched,
        &base,
        Some(&base.model)
    ));
    assert!(!valid_native_input_switch(
        &switched,
        &base,
        Some(&switched.model)
    ));

    let mut pricing_only = base.clone();
    pricing_only.pricing = GoPricing::Free as i32;
    assert!(valid_native_input_switch(&base, &pricing_only, None));
    assert!(valid_native_input_switch(
        &base,
        &pricing_only,
        Some(&base.model)
    ));
    assert!(!valid_native_input_switch(
        &base,
        &pricing_only,
        Some(&switched.model)
    ));
    assert!(!valid_native_fixed_operation(&base, &pricing_only));

    for pricing in [GoPricing::Unspecified as i32, 99, -1] {
        let mut invalid_pricing = switched.clone();
        invalid_pricing.pricing = pricing;
        assert!(!valid_native_input_switch(
            &base,
            &invalid_pricing,
            Some(&invalid_pricing.model)
        ));
        assert!(!valid_native_input_switch(
            &invalid_pricing,
            &invalid_pricing,
            Some(&invalid_pricing.model)
        ));
    }

    let mut approval_changed = switched.clone();
    approval_changed.approval_request_id = id(0x79);
    assert!(!valid_native_input_switch(
        &base,
        &approval_changed,
        Some(&approval_changed.model)
    ));
    let mut invalid_incoming = base.clone();
    invalid_incoming.harness.clear();
    assert!(!valid_native_input_switch(
        &base,
        &invalid_incoming,
        Some(&base.model)
    ));
    let mut invalid_effective = base.clone();
    invalid_effective.harness.clear();
    assert!(!valid_native_input_switch(
        &invalid_effective,
        &invalid_effective,
        Some(&base.model)
    ));
}

#[test]
fn native_outcome_debug_redacts_identifiers_and_reason() {
    let canary = "NATIVE_OUTCOME_DEBUG_CANARY";
    let outcome = NativeGoCommandOutcome {
        command_id: format!("{canary}-command"),
        dispatch_attempt: 4,
        restore_generation: format!("{canary}-restore"),
        connection_id: format!("{canary}-connection"),
        kind: NativeGoCommandOutcomeKind::Rejected as i32,
        reason: format!("{canary}-reason"),
    };
    let control = ControlUp {
        msg: Some(control_up::Msg::NativeGoCommandOutcome(outcome.clone())),
    };
    for debug in [format!("{outcome:?}"), format!("{control:?}")] {
        assert!(!debug.contains(canary), "{debug}");
        assert!(debug.contains("_bytes"), "{debug}");
    }

    let mut native = binding("opencode");
    native.profile_name = format!("{canary}-profile");
    native.approval_request_id = format!("{canary}-approval");
    native.model = format!("{canary}-model");
    let ownership = Ownership {
        secret_sha256: vec![1; 32],
        go_native_binding: Some(native),
        ..Default::default()
    };
    let debug = format!("{ownership:?}");
    assert!(!debug.contains(canary), "{debug}");
    assert!(debug.contains("secret_sha256_bytes"), "{debug}");
}
