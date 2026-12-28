use canterlot_proto::limits::{
    MAX_GO_EPOCH_MS, MAX_GO_EPOCH_SECONDS, MAX_GO_POLL_RETRY_AFTER_SECONDS,
    valid_go_legacy_suppression, valid_go_usage_poll, valid_go_usage_poll_result,
};
use canterlot_proto::worker::v1::{
    ControlDown, ControlUp, GoLegacyAccount, GoLegacySuppression, GoUsagePoll, GoUsagePollResult,
    LimitDataConfidence, LimitObservation, LimitWindow, LimitsReport, PollLimits, control_down,
    control_up,
};
use prost::Message;

const ACCOUNT: &str = "go-primary";
const PROFILE_ID: &str = "00000000-0000-4a00-8000-000000000005";
const BINDING_REVISION: &str = "00000000-0000-4000-8000-000000000006";
const RESTORE_GENERATION: &str = "00000000-0000-4000-8000-000000000007";
const CONNECTION_ID: &str = "00000000-0000-4000-8000-000000000008";
const NIL_UUID: &str = "00000000-0000-0000-0000-000000000000";
const ATTEMPT: u64 = 7;
const FETCHED_AT_MS: u64 = 1_797_442_805_000;
const RESET_SECONDS: u64 = 1_797_450_000;
const RESET_NANOS: u32 = 123_456_789;
const WINDOW_STATUS_OK: i32 = 1;
const WINDOW_STATUS_RATE_LIMITED: i32 = 2;
const FAILURE_CODE_BUSY: i32 = 2;
const FAILURE_CODE_UNAUTHORIZED: i32 = 13;
const FAILURE_CODE_RATE_LIMITED: i32 = 15;
const FAILURE_CODE_SERVER_ERROR: i32 = 17;
const FAILURE_CODE_TIMEOUT: i32 = 19;

// Независимая минимальная запись предлагаемого провода: теги повторяют
// контракт и не зависят от сгенерированных типов при кодировании фикстур.
#[derive(Clone, PartialEq, prost::Message)]
struct WireGoUsagePoll {
    #[prost(string, tag = "1")]
    account: String,
    #[prost(string, tag = "2")]
    profile_id: String,
    #[prost(string, tag = "3")]
    binding_revision: String,
    #[prost(uint64, tag = "4")]
    attempt: u64,
    #[prost(string, tag = "5")]
    restore_generation: String,
    #[prost(string, tag = "6")]
    connection_id: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireGoUsagePollResult {
    #[prost(string, tag = "1")]
    account: String,
    #[prost(string, tag = "2")]
    profile_id: String,
    #[prost(string, tag = "3")]
    binding_revision: String,
    #[prost(uint64, tag = "4")]
    attempt: u64,
    #[prost(string, tag = "5")]
    restore_generation: String,
    #[prost(string, tag = "6")]
    connection_id: String,
    #[prost(message, optional, tag = "7")]
    success: Option<WireGoUsagePollSuccess>,
    #[prost(message, optional, tag = "8")]
    failure: Option<WireGoUsagePollFailure>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireGoUsagePollSuccess {
    #[prost(uint64, tag = "1")]
    fetched_at_ms: u64,
    #[prost(message, optional, tag = "2")]
    rolling: Option<WireGoUsagePollWindow>,
    #[prost(message, optional, tag = "3")]
    weekly: Option<WireGoUsagePollWindow>,
    #[prost(message, optional, tag = "4")]
    monthly: Option<WireGoUsagePollWindow>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireGoUsagePollWindow {
    #[prost(int32, tag = "1")]
    status: i32,
    #[prost(uint32, optional, tag = "2")]
    percent: Option<u32>,
    #[prost(uint64, tag = "3")]
    resets_at_seconds: u64,
    #[prost(uint32, tag = "4")]
    resets_at_nanos: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireGoUsagePollFailure {
    #[prost(int32, tag = "1")]
    code: i32,
    #[prost(uint32, optional, tag = "2")]
    retry_after_seconds: Option<u32>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireControlDown {
    #[prost(message, optional, tag = "28")]
    named_poll: Option<WireGoUsagePoll>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireControlUp {
    #[prost(message, optional, tag = "29")]
    named_result: Option<WireGoUsagePollResult>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireLegacyControlDown {
    #[prost(message, optional, tag = "5")]
    poll_limits: Option<PollLimits>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireLegacyControlUp {
    #[prost(message, optional, tag = "7")]
    limits_report: Option<LimitsReport>,
}

fn request_wire() -> WireGoUsagePoll {
    WireGoUsagePoll {
        account: ACCOUNT.into(),
        profile_id: PROFILE_ID.into(),
        binding_revision: BINDING_REVISION.into(),
        attempt: ATTEMPT,
        restore_generation: RESTORE_GENERATION.into(),
        connection_id: CONNECTION_ID.into(),
    }
}

fn window(status: i32, percent: Option<u32>, seconds: u64, nanos: u32) -> WireGoUsagePollWindow {
    WireGoUsagePollWindow {
        status,
        percent,
        resets_at_seconds: seconds,
        resets_at_nanos: nanos,
    }
}

fn success_wire(
    rolling: Option<WireGoUsagePollWindow>,
    weekly: Option<WireGoUsagePollWindow>,
    monthly: Option<WireGoUsagePollWindow>,
) -> WireGoUsagePollSuccess {
    WireGoUsagePollSuccess {
        fetched_at_ms: FETCHED_AT_MS,
        rolling,
        weekly,
        monthly,
    }
}

fn zero_success() -> WireGoUsagePollSuccess {
    success_wire(
        Some(window(
            WINDOW_STATUS_OK,
            Some(0),
            RESET_SECONDS,
            RESET_NANOS,
        )),
        Some(window(WINDOW_STATUS_OK, Some(0), RESET_SECONDS + 86_400, 0)),
        Some(window(
            WINDOW_STATUS_OK,
            Some(0),
            RESET_SECONDS + 2_592_000,
            0,
        )),
    )
}

fn rate_limited_99_success() -> WireGoUsagePollSuccess {
    success_wire(
        Some(window(
            WINDOW_STATUS_RATE_LIMITED,
            Some(99),
            RESET_SECONDS,
            RESET_NANOS,
        )),
        Some(window(
            WINDOW_STATUS_OK,
            Some(30),
            RESET_SECONDS + 86_400,
            0,
        )),
        Some(window(
            WINDOW_STATUS_OK,
            Some(100),
            RESET_SECONDS + 2_592_000,
            0,
        )),
    )
}

fn ok_100_success() -> WireGoUsagePollSuccess {
    success_wire(
        Some(window(
            WINDOW_STATUS_OK,
            Some(100),
            RESET_SECONDS,
            RESET_NANOS,
        )),
        Some(window(
            WINDOW_STATUS_OK,
            Some(100),
            RESET_SECONDS + 86_400,
            0,
        )),
        Some(window(
            WINDOW_STATUS_OK,
            Some(100),
            RESET_SECONDS + 2_592_000,
            0,
        )),
    )
}

fn result_wire(
    success: Option<WireGoUsagePollSuccess>,
    failure: Option<WireGoUsagePollFailure>,
) -> WireGoUsagePollResult {
    WireGoUsagePollResult {
        account: ACCOUNT.into(),
        profile_id: PROFILE_ID.into(),
        binding_revision: BINDING_REVISION.into(),
        attempt: ATTEMPT,
        restore_generation: RESTORE_GENERATION.into(),
        connection_id: CONNECTION_ID.into(),
        success,
        failure,
    }
}

fn encode_request(request: &WireGoUsagePoll) -> Vec<u8> {
    WireControlDown {
        named_poll: Some(request.clone()),
    }
    .encode_to_vec()
}

fn encode_result(result: &WireGoUsagePollResult) -> Vec<u8> {
    WireControlUp {
        named_result: Some(result.clone()),
    }
    .encode_to_vec()
}

fn assert_named_invisible_to_legacy(bytes: &[u8]) {
    let legacy_down = WireLegacyControlDown::decode(bytes).expect("named bytes must decode");
    assert!(
        legacy_down.poll_limits.is_none(),
        "named data must not decode as legacy PollLimits"
    );
    let legacy_up = WireLegacyControlUp::decode(bytes).expect("named bytes must decode");
    assert!(
        legacy_up.limits_report.is_none(),
        "named data must not decode as legacy LimitsReport"
    );
}

fn decode_request_fixture(bytes: &[u8]) -> GoUsagePoll {
    assert_named_invisible_to_legacy(bytes);
    let decoded = ControlDown::decode(bytes).expect("named poll must decode as ControlDown");
    assert!(
        decoded.encode_to_vec() == bytes,
        "named poll fields must roundtrip through generated ControlDown"
    );
    match decoded.msg {
        Some(control_down::Msg::GoUsagePoll(request)) => request,
        _ => panic!("named poll must decode to the dedicated GoUsagePoll arm"),
    }
}

fn decode_result_fixture(bytes: &[u8]) -> GoUsagePollResult {
    assert_named_invisible_to_legacy(bytes);
    let decoded = ControlUp::decode(bytes).expect("named result must decode as ControlUp");
    assert!(
        decoded.encode_to_vec() == bytes,
        "named result fields must roundtrip through generated ControlUp"
    );
    match decoded.msg {
        Some(control_up::Msg::GoUsagePollResult(result)) => result,
        _ => panic!("named result must decode to the dedicated GoUsagePollResult arm"),
    }
}

fn poll_limits_payload() -> PollLimits {
    PollLimits {
        provider: "opencode".into(),
        owner_refresh: true,
        account: ACCOUNT.into(),
    }
}

fn limits_report_payload() -> LimitsReport {
    LimitsReport {
        observations: vec![LimitObservation {
            provider: "opencode".into(),
            window: LimitWindow::FiveHour as i32,
            used_permille: 420,
            resets_at_ms: 1_797_450_000_000,
            observed_machine_ms: 1_797_442_805_000,
            data_confidence: LimitDataConfidence::Exact as i32,
            account: ACCOUNT.into(),
        }],
        absent: Vec::new(),
        credentials: Vec::new(),
        provider_credits: Vec::new(),
        plans: Vec::new(),
    }
}

fn legacy_poll_limits() -> ControlDown {
    ControlDown {
        msg: Some(control_down::Msg::PollLimits(poll_limits_payload())),
    }
}

fn legacy_limits_report() -> ControlUp {
    ControlUp {
        msg: Some(control_up::Msg::LimitsReport(limits_report_payload())),
    }
}

#[test]
fn legacy_poll_limits_control_down_roundtrips_positive() {
    let legacy = legacy_poll_limits();
    let bytes = legacy.encode_to_vec();
    let decoded = ControlDown::decode(bytes.as_slice()).expect("legacy ControlDown must decode");
    let Some(control_down::Msg::PollLimits(request)) = decoded.msg.as_ref() else {
        panic!("legacy PollLimits must stay on PollLimits");
    };
    assert!(
        request.provider == "opencode" && request.owner_refresh && request.account == ACCOUNT,
        "legacy PollLimits fields must roundtrip"
    );
    assert!(
        decoded.encode_to_vec() == bytes,
        "legacy PollLimits bytes must roundtrip"
    );
    let legacy_view = WireLegacyControlDown::decode(bytes.as_slice())
        .expect("legacy bytes must decode in independent fixture");
    assert!(
        legacy_view.poll_limits.as_ref() == Some(&poll_limits_payload()),
        "independent legacy fixture must decode generated PollLimits payload"
    );
}

#[test]
fn legacy_limits_report_control_up_roundtrips_positive() {
    let legacy = legacy_limits_report();
    let bytes = legacy.encode_to_vec();
    let decoded = ControlUp::decode(bytes.as_slice()).expect("legacy ControlUp must decode");
    let Some(control_up::Msg::LimitsReport(report)) = decoded.msg.as_ref() else {
        panic!("legacy LimitsReport must stay on LimitsReport");
    };
    assert!(
        report.observations.len() == 1
            && report.observations[0].account == ACCOUNT
            && report.observations[0].used_permille == 420,
        "legacy LimitsReport fields must roundtrip"
    );
    assert!(
        decoded.encode_to_vec() == bytes,
        "legacy LimitsReport bytes must roundtrip"
    );
    let legacy_view = WireLegacyControlUp::decode(bytes.as_slice())
        .expect("legacy bytes must decode in independent fixture");
    assert!(
        legacy_view.limits_report.as_ref() == Some(&limits_report_payload()),
        "independent legacy fixture must decode generated LimitsReport payload"
    );
}

#[test]
fn legacy_control_fixture_bytes_do_not_decode_as_named_arms() {
    let legacy_down = legacy_poll_limits().encode_to_vec();
    let independent_down =
        WireControlDown::decode(legacy_down.as_slice()).expect("legacy bytes must decode");
    assert!(
        independent_down.named_poll.is_none(),
        "legacy PollLimits fixture must carry no named poll field 28"
    );
    let legacy_up = legacy_limits_report().encode_to_vec();
    let independent_up =
        WireControlUp::decode(legacy_up.as_slice()).expect("legacy bytes must decode");
    assert!(
        independent_up.named_result.is_none(),
        "legacy LimitsReport fixture must carry no named result field 29"
    );
}

#[test]
fn named_poll_request_decodes_to_dedicated_control_down_arm() {
    let bytes = encode_request(&request_wire());
    let decoded = decode_request_fixture(&bytes);
    assert!(
        valid_go_usage_poll(&decoded),
        "valid named request fixture must pass production validation"
    );
}

#[test]
fn named_poll_success_zero_roundtrips_through_generated_control_up() {
    let bytes = encode_result(&result_wire(Some(zero_success()), None));
    let decoded = decode_result_fixture(&bytes);
    assert!(
        valid_go_usage_poll_result(&decoded),
        "zero usage fixture must pass production validation"
    );
}

#[test]
fn named_poll_success_99_rate_limited_roundtrips_through_generated_control_up() {
    let bytes = encode_result(&result_wire(Some(rate_limited_99_success()), None));
    let decoded = decode_result_fixture(&bytes);
    assert!(
        valid_go_usage_poll_result(&decoded),
        "99 percent rate-limited fixture must pass production validation"
    );
}

#[test]
fn named_poll_success_100_ok_roundtrips_through_generated_control_up() {
    let bytes = encode_result(&result_wire(Some(ok_100_success()), None));
    let decoded = decode_result_fixture(&bytes);
    assert!(
        valid_go_usage_poll_result(&decoded),
        "100 percent ok fixture must pass production validation"
    );
}

#[test]
fn named_poll_typed_failure_with_retry_roundtrips_through_generated_control_up() {
    let with_retry = result_wire(
        None,
        Some(WireGoUsagePollFailure {
            code: FAILURE_CODE_RATE_LIMITED,
            retry_after_seconds: Some(120),
        }),
    );
    let without_retry = result_wire(
        None,
        Some(WireGoUsagePollFailure {
            code: FAILURE_CODE_RATE_LIMITED,
            retry_after_seconds: None,
        }),
    );
    for result in [with_retry, without_retry] {
        let bytes = encode_result(&result);
        let decoded = decode_result_fixture(&bytes);
        assert!(
            valid_go_usage_poll_result(&decoded),
            "typed failure fixture must pass production validation"
        );
    }
}

#[test]
fn fractional_reset_precision_and_percent_presence_survive_wire_roundtrip() {
    let present = result_wire(Some(zero_success()), None);
    let present_bytes = encode_result(&present);
    let decoded_wire =
        WireControlUp::decode(present_bytes.as_slice()).expect("wire fixture must decode");
    assert!(
        decoded_wire.named_result.as_ref() == Some(&present),
        "fractional reset nanos and percent presence must survive roundtrip"
    );
    let decoded = decode_result_fixture(&present_bytes);
    assert!(
        valid_go_usage_poll_result(&decoded),
        "present zero percent fixture must pass production validation"
    );

    let mut missing_success = zero_success();
    if let Some(rolling) = missing_success.rolling.as_mut() {
        rolling.percent = None;
    }
    let missing = result_wire(Some(missing_success), None);
    let missing_bytes = encode_result(&missing);
    assert!(
        present_bytes != missing_bytes,
        "present zero percent must differ on the wire from missing percent"
    );
    let decoded_missing = decode_result_fixture(&missing_bytes);
    assert!(
        !valid_go_usage_poll_result(&decoded_missing),
        "missing percent must fail closed even when encoded value would be zero"
    );
}

#[test]
fn missing_named_poll_fields_fail_closed() {
    let mut missing_rolling = zero_success();
    missing_rolling.rolling = None;
    let mut missing_weekly = zero_success();
    missing_weekly.weekly = None;
    let mut missing_monthly = zero_success();
    missing_monthly.monthly = None;
    let results = [
        result_wire(None, None),
        result_wire(Some(missing_rolling), None),
        result_wire(Some(missing_weekly), None),
        result_wire(Some(missing_monthly), None),
    ];
    for result in &results {
        let bytes = encode_result(result);
        let decoded = decode_result_fixture(&bytes);
        assert!(
            !valid_go_usage_poll_result(&decoded),
            "missing named result fields must fail closed"
        );
    }
    let requests = [
        WireGoUsagePoll {
            account: String::new(),
            ..request_wire()
        },
        WireGoUsagePoll {
            profile_id: String::new(),
            ..request_wire()
        },
        WireGoUsagePoll {
            binding_revision: String::new(),
            ..request_wire()
        },
        WireGoUsagePoll {
            restore_generation: String::new(),
            ..request_wire()
        },
        WireGoUsagePoll {
            connection_id: String::new(),
            ..request_wire()
        },
    ];
    for request in &requests {
        let bytes = encode_request(request);
        let decoded = decode_request_fixture(&bytes);
        assert!(
            !valid_go_usage_poll(&decoded),
            "missing named request correlation must fail closed"
        );
    }
}

#[test]
fn invalid_named_poll_request_correlation_fails_closed() {
    let uppercase_profile = PROFILE_ID.to_ascii_uppercase();
    assert!(
        uppercase_profile.as_str() != PROFILE_ID,
        "synthetic profile fixture must contain hex letters for uppercase control"
    );
    let invalid = [
        WireGoUsagePoll {
            account: "Go-Primary".into(),
            ..request_wire()
        },
        WireGoUsagePoll {
            attempt: 0,
            ..request_wire()
        },
        WireGoUsagePoll {
            profile_id: "not-a-uuid".into(),
            ..request_wire()
        },
        WireGoUsagePoll {
            profile_id: uppercase_profile,
            ..request_wire()
        },
        WireGoUsagePoll {
            binding_revision: NIL_UUID.into(),
            ..request_wire()
        },
        WireGoUsagePoll {
            restore_generation: NIL_UUID.into(),
            ..request_wire()
        },
        WireGoUsagePoll {
            connection_id: "connection".into(),
            ..request_wire()
        },
    ];
    for request in &invalid {
        let bytes = encode_request(request);
        let decoded = decode_request_fixture(&bytes);
        assert!(
            !valid_go_usage_poll(&decoded),
            "invalid named request correlation must fail closed"
        );
    }
}

#[test]
fn invalid_named_poll_result_fields_fail_closed() {
    let mut unspecified_status = zero_success();
    if let Some(rolling) = unspecified_status.rolling.as_mut() {
        rolling.status = 0;
    }
    let mut unknown_status = zero_success();
    if let Some(rolling) = unknown_status.rolling.as_mut() {
        rolling.status = 3;
    }
    let mut missing_percent = zero_success();
    if let Some(rolling) = missing_percent.rolling.as_mut() {
        rolling.percent = None;
    }
    let mut over_100 = zero_success();
    if let Some(rolling) = over_100.rolling.as_mut() {
        rolling.percent = Some(101);
    }
    let mut zero_fetched_at = zero_success();
    zero_fetched_at.fetched_at_ms = 0;
    let mut zero_reset_seconds = zero_success();
    if let Some(rolling) = zero_reset_seconds.rolling.as_mut() {
        rolling.resets_at_seconds = 0;
    }
    let mut invalid_nanos = zero_success();
    if let Some(rolling) = invalid_nanos.rolling.as_mut() {
        rolling.resets_at_nanos = 1_000_000_000;
    }
    let invalid = [
        result_wire(Some(unspecified_status), None),
        result_wire(Some(unknown_status), None),
        result_wire(Some(missing_percent), None),
        result_wire(Some(over_100), None),
        result_wire(Some(zero_fetched_at), None),
        result_wire(Some(zero_reset_seconds), None),
        result_wire(Some(invalid_nanos), None),
        result_wire(
            None,
            Some(WireGoUsagePollFailure {
                code: 0,
                retry_after_seconds: Some(120),
            }),
        ),
        result_wire(
            None,
            Some(WireGoUsagePollFailure {
                code: 23,
                retry_after_seconds: Some(120),
            }),
        ),
        result_wire(
            None,
            Some(WireGoUsagePollFailure {
                code: FAILURE_CODE_RATE_LIMITED,
                retry_after_seconds: Some(MAX_GO_POLL_RETRY_AFTER_SECONDS + 1),
            }),
        ),
        result_wire(
            Some(zero_success()),
            Some(WireGoUsagePollFailure {
                code: FAILURE_CODE_RATE_LIMITED,
                retry_after_seconds: Some(120),
            }),
        ),
    ];
    for result in &invalid {
        let bytes = encode_result(result);
        let decoded = decode_result_fixture(&bytes);
        assert!(
            !valid_go_usage_poll_result(&decoded),
            "invalid named result fields must fail closed"
        );
    }
}

#[test]
fn named_poll_success_rejects_overflowing_or_unsafe_timestamps() {
    let mut max_fetched = zero_success();
    max_fetched.fetched_at_ms = u64::MAX;
    let mut over_fetched = zero_success();
    over_fetched.fetched_at_ms = MAX_GO_EPOCH_MS + 1;
    let mut max_seconds = zero_success();
    if let Some(rolling) = max_seconds.rolling.as_mut() {
        rolling.resets_at_seconds = u64::MAX;
    }
    let mut over_seconds = zero_success();
    if let Some(rolling) = over_seconds.rolling.as_mut() {
        rolling.resets_at_seconds = MAX_GO_EPOCH_SECONDS + 1;
    }
    let mut max_nanos = zero_success();
    if let Some(rolling) = max_nanos.rolling.as_mut() {
        rolling.resets_at_nanos = u32::MAX;
    }
    for success in [
        max_fetched,
        over_fetched,
        max_seconds,
        over_seconds,
        max_nanos,
    ] {
        let bytes = encode_result(&result_wire(Some(success), None));
        let decoded = decode_result_fixture(&bytes);
        assert!(
            !valid_go_usage_poll_result(&decoded),
            "unsafe or overflowing timestamp must fail closed"
        );
    }

    let mut boundary = zero_success();
    boundary.fetched_at_ms = MAX_GO_EPOCH_MS;
    if let Some(rolling) = boundary.rolling.as_mut() {
        rolling.resets_at_seconds = MAX_GO_EPOCH_SECONDS;
        rolling.resets_at_nanos = 999_999_999;
    }
    let bytes = encode_result(&result_wire(Some(boundary), None));
    let decoded = decode_result_fixture(&bytes);
    assert!(
        valid_go_usage_poll_result(&decoded),
        "highest safe timestamp boundary must be accepted"
    );
}

#[test]
fn named_poll_failure_accepts_only_bounded_retry_for_retryable_codes() {
    let valid = [
        (FAILURE_CODE_RATE_LIMITED, Some(0)),
        (
            FAILURE_CODE_RATE_LIMITED,
            Some(MAX_GO_POLL_RETRY_AFTER_SECONDS),
        ),
        (FAILURE_CODE_RATE_LIMITED, None),
        (FAILURE_CODE_SERVER_ERROR, Some(0)),
        (
            FAILURE_CODE_SERVER_ERROR,
            Some(MAX_GO_POLL_RETRY_AFTER_SECONDS),
        ),
        (FAILURE_CODE_SERVER_ERROR, None),
    ];
    for (code, retry_after_seconds) in valid {
        let bytes = encode_result(&result_wire(
            None,
            Some(WireGoUsagePollFailure {
                code,
                retry_after_seconds,
            }),
        ));
        let decoded = decode_result_fixture(&bytes);
        assert!(
            valid_go_usage_poll_result(&decoded),
            "retryable typed failure must accept bounded retry"
        );
    }
    let invalid = [
        (FAILURE_CODE_TIMEOUT, Some(0)),
        (FAILURE_CODE_BUSY, Some(120)),
        (FAILURE_CODE_UNAUTHORIZED, Some(120)),
        (
            FAILURE_CODE_RATE_LIMITED,
            Some(MAX_GO_POLL_RETRY_AFTER_SECONDS + 1),
        ),
        (
            FAILURE_CODE_SERVER_ERROR,
            Some(MAX_GO_POLL_RETRY_AFTER_SECONDS + 1),
        ),
        (0, None),
        (23, None),
    ];
    for (code, retry_after_seconds) in invalid {
        let bytes = encode_result(&result_wire(
            None,
            Some(WireGoUsagePollFailure {
                code,
                retry_after_seconds,
            }),
        ));
        let decoded = decode_result_fixture(&bytes);
        assert!(
            !valid_go_usage_poll_result(&decoded),
            "unknown code or wrong-kind/unbounded retry must fail closed"
        );
    }
}

#[test]
fn malformed_result_pins_fail_closed() {
    let uppercase_profile = PROFILE_ID.to_ascii_uppercase();
    let mut invalid = Vec::new();
    let mut case = result_wire(Some(zero_success()), None);
    case.account = "Go-Primary".into();
    invalid.push(case);
    let mut case = result_wire(Some(zero_success()), None);
    case.attempt = 0;
    invalid.push(case);
    let mut case = result_wire(Some(zero_success()), None);
    case.profile_id = "not-a-uuid".into();
    invalid.push(case);
    let mut case = result_wire(Some(zero_success()), None);
    case.profile_id = uppercase_profile;
    invalid.push(case);
    let mut case = result_wire(Some(zero_success()), None);
    case.binding_revision = NIL_UUID.into();
    invalid.push(case);
    let mut case = result_wire(Some(zero_success()), None);
    case.restore_generation = NIL_UUID.into();
    invalid.push(case);
    let mut case = result_wire(Some(zero_success()), None);
    case.connection_id = "connection".into();
    invalid.push(case);
    let mut case = result_wire(
        None,
        Some(WireGoUsagePollFailure {
            code: FAILURE_CODE_RATE_LIMITED,
            retry_after_seconds: Some(120),
        }),
    );
    case.binding_revision = "not-a-uuid".into();
    invalid.push(case);
    for result in &invalid {
        let bytes = encode_result(result);
        let decoded = decode_result_fixture(&bytes);
        assert!(
            !valid_go_usage_poll_result(&decoded),
            "malformed result pin must fail closed"
        );
    }
}

#[test]
fn named_poll_debug_redacts_correlation_strings_even_nested() {
    let request_bytes = encode_request(&request_wire());
    let request = decode_request_fixture(&request_bytes);
    let down = ControlDown::decode(request_bytes.as_slice()).expect("request envelope");
    let success_bytes = encode_result(&result_wire(Some(zero_success()), None));
    let success = decode_result_fixture(&success_bytes);
    let up_success = ControlUp::decode(success_bytes.as_slice()).expect("success envelope");
    let failure_bytes = encode_result(&result_wire(
        None,
        Some(WireGoUsagePollFailure {
            code: FAILURE_CODE_RATE_LIMITED,
            retry_after_seconds: Some(120),
        }),
    ));
    let failure = decode_result_fixture(&failure_bytes);
    let up_failure = ControlUp::decode(failure_bytes.as_slice()).expect("failure envelope");
    let rendered = [
        format!("{request:?}"),
        format!("{down:?}"),
        format!("{success:?}"),
        format!("{up_success:?}"),
        format!("{failure:?}"),
        format!("{up_failure:?}"),
    ];
    for text in rendered {
        for marker in [
            ACCOUNT,
            PROFILE_ID,
            BINDING_REVISION,
            RESTORE_GENERATION,
            CONNECTION_ID,
        ] {
            assert!(
                !text.contains(marker),
                "Debug output must redact named poll correlation strings"
            );
        }
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireGoLegacySuppression {
    #[prost(string, tag = "1")]
    account: String,
    #[prost(bool, tag = "2")]
    suppressed: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireControlDownLegacySync {
    #[prost(message, optional, tag = "29")]
    suppression: Option<WireGoLegacySuppression>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireGoLegacyAccount {
    #[prost(string, tag = "1")]
    account: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireControlUpLegacyAccount {
    #[prost(message, optional, tag = "31")]
    go_legacy_account: Option<WireGoLegacyAccount>,
}

#[test]
fn legacy_suppression_status_roundtrips_without_becoming_legacy_limits() {
    let status = GoLegacySuppression {
        account: "account-a".into(),
        suppressed: true,
    };
    let wire = WireGoLegacySuppression {
        account: status.account.clone(),
        suppressed: status.suppressed,
    };
    let bytes = WireControlDownLegacySync {
        suppression: Some(wire),
    }
    .encode_to_vec();
    assert_named_invisible_to_legacy(&bytes);
    let decoded = ControlDown::decode(bytes.as_slice()).expect("suppression status envelope");
    assert!(decoded.encode_to_vec() == bytes);
    match decoded.msg {
        Some(control_down::Msg::GoLegacySuppression(status)) => {
            assert_eq!(status.account, "account-a");
            assert!(status.suppressed);
            assert!(valid_go_legacy_suppression(&status));
        }
        _ => panic!("suppression status must decode to its dedicated arm"),
    }
    // Старый читатель, знающий только теги 5 и 28, не принимает новый
    // статус за обычный PollLimits или именованный опрос.
    let old = WireControlDown::decode(bytes.as_slice()).expect("old reader must tolerate field 29");
    assert!(old.named_poll.is_none());
    let old_legacy = WireLegacyControlDown::decode(bytes.as_slice())
        .expect("old legacy reader must tolerate field 29");
    assert!(old_legacy.poll_limits.is_none());
}

#[test]
fn legacy_account_announcement_roundtrips_and_is_ignored_by_old_up_reader() {
    let announcement = GoLegacyAccount {
        account: "account-a".into(),
        ..Default::default()
    };
    let bytes = WireControlUpLegacyAccount {
        go_legacy_account: Some(WireGoLegacyAccount {
            account: announcement.account.clone(),
        }),
    }
    .encode_to_vec();
    let decoded = ControlUp::decode(bytes.as_slice()).expect("legacy account announcement");
    assert!(decoded.encode_to_vec() == bytes);
    match decoded.msg {
        Some(control_up::Msg::GoLegacyAccount(announcement)) => {
            assert_eq!(announcement.account, "account-a");
        }
        _ => panic!("legacy account announcement must decode to its dedicated arm"),
    }
    let old = WireControlUp::decode(bytes.as_slice()).expect("old reader must tolerate field 31");
    assert!(old.named_result.is_none());
    let old_legacy = WireLegacyControlUp::decode(bytes.as_slice())
        .expect("old legacy reader must tolerate field 31");
    assert!(old_legacy.limits_report.is_none());
}

#[test]
fn legacy_suppression_status_validates_exact_single_account() {
    assert!(valid_go_legacy_suppression(&GoLegacySuppression {
        account: "a".into(),
        suppressed: false,
    }));
    assert!(valid_go_legacy_suppression(&GoLegacySuppression {
        account: "account-b-2".into(),
        suppressed: true,
    }));
    for account in [String::new(), "Owner".into(), "a".repeat(41), "a b".into()] {
        assert!(
            !valid_go_legacy_suppression(&GoLegacySuppression {
                account,
                suppressed: true,
            }),
            "invalid targeted suppression status must fail closed"
        );
    }
}

#[test]
fn an_inspection_only_applies_to_machine_shutdown() {
    use canterlot_proto::{limits::valid_go_legacy_drain, worker::v1::GoLegacyDrain};
    let mut request = GoLegacyDrain {
        account: ACCOUNT.into(),
        connection_id: CONNECTION_ID.into(),
        request_id: PROFILE_ID.into(),
        machine_shutdown: false,
        inspected_fence: BINDING_REVISION.into(),
    };
    assert!(!valid_go_legacy_drain(&request));
    request.machine_shutdown = true;
    assert!(valid_go_legacy_drain(&request));
    assert_eq!(
        GoLegacyDrain::decode(request.encode_to_vec().as_slice()).unwrap(),
        request
    );
    for invalid in [NIL_UUID, "other"] {
        request.inspected_fence = invalid.into();
        assert!(!valid_go_legacy_drain(&request));
    }
}
