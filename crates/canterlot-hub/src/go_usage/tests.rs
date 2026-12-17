use super::*;
use canterlot_proto::limits::valid_go_usage_poll_result;
use canterlot_proto::worker::v1::{
    GoUsagePollFailure, GoUsagePollFailureCode, GoUsagePollSuccess, GoUsagePollWindow,
    GoUsageWindowStatus,
};
use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use crate::quota_identity::QuotaPair;

const ACCOUNT_A: &str = "account-a";
const ACCOUNT_B: &str = "account-b";

fn base() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-17T12:00:00Z")
        .expect("fixed UTC start")
        .with_timezone(&Utc)
}

fn at(seconds: i64) -> DateTime<Utc> {
    base() + Duration::seconds(seconds)
}

fn at_nanos(seconds: i64, nanos: u32) -> DateTime<Utc> {
    DateTime::from_timestamp(base().timestamp() + seconds, nanos).expect("fixed UTC timestamp")
}

fn owner() -> Uuid {
    Uuid::from_u128(0x4440_0000_0000_7000_8000_0000_0000_0001)
}

fn machine_a() -> Uuid {
    Uuid::from_u128(0x4440_0000_0000_7000_8000_0000_0000_0010)
}

fn machine_b() -> Uuid {
    Uuid::from_u128(0x4440_0000_0000_7000_8000_0000_0000_0011)
}

fn connection_a() -> Uuid {
    Uuid::from_u128(0x4440_0000_0000_7000_8000_0000_0000_0012)
}

fn connection_b() -> Uuid {
    Uuid::from_u128(0x4440_0000_0000_7000_8000_0000_0000_0013)
}

fn profile() -> Uuid {
    Uuid::from_u128(0x4440_0000_0000_7000_8000_0000_0000_0014)
}

fn revision() -> Uuid {
    Uuid::from_u128(0x4440_0000_0000_7000_8000_0000_0000_0015)
}

fn restore_generation() -> Uuid {
    Uuid::from_u128(0x4440_0000_0000_7000_8000_0000_0000_0016)
}

fn other_uuid() -> Uuid {
    Uuid::from_u128(0x4440_0000_0000_7000_8000_0000_0000_0099)
}

fn pair(account: &str) -> QuotaPair {
    QuotaPair::new("opencode", account).expect("synthetic OpenCode subscription pair")
}

fn pin(account: &str) -> PinnedPollRequest {
    PinnedPollRequest {
        account: account.to_owned(),
        profile_id: profile(),
        binding_revision: revision(),
        attempt: 7,
        restore_generation: restore_generation(),
        connection_id: connection_a(),
    }
}

fn attempt(request: PinnedPollRequest) -> OutstandingAttempt {
    OutstandingAttempt {
        request,
        hub_started_at: at(0),
        reply_deadline: at(20),
        completion_boundary: 41,
    }
}

fn context_on(account: &str, machine: Uuid, connection_id: Uuid) -> TrustedPollContext {
    let mut request = pin(account);
    request.connection_id = connection_id;
    TrustedPollContext {
        source: TrustedSource {
            owner_id: owner(),
            pair: pair(account),
            machine_id: machine,
            profile_id: request.profile_id,
            binding_revision: request.binding_revision,
        },
        connection: AuthenticatedConnection {
            machine_id: machine,
            connection_id,
        },
        restore_generation: request.restore_generation,
        latest_attempt: request.attempt,
        outstanding: Some(attempt(request)),
        hub_received_at: at(5),
    }
}

fn context(account: &str) -> TrustedPollContext {
    context_on(account, machine_a(), connection_a())
}

fn current_pin(ctx: &TrustedPollContext) -> PinnedPollRequest {
    ctx.outstanding
        .as_ref()
        .expect("outstanding attempt")
        .request
        .clone()
}

fn wire_window(
    status: GoUsageWindowStatus,
    percent: Option<u32>,
    reset: DateTime<Utc>,
) -> GoUsagePollWindow {
    GoUsagePollWindow {
        status: status as i32,
        percent,
        resets_at_seconds: u64::try_from(reset.timestamp())
            .expect("synthetic reset must be a positive epoch second"),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    }
}

fn ok_window(percent: u32, reset: DateTime<Utc>) -> GoUsagePollWindow {
    wire_window(GoUsageWindowStatus::Ok, Some(percent), reset)
}

fn rate_limited_window(percent: u32, reset: DateTime<Utc>) -> GoUsagePollWindow {
    wire_window(GoUsageWindowStatus::RateLimited, Some(percent), reset)
}

fn default_windows(
    fetched_at: DateTime<Utc>,
) -> (GoUsagePollWindow, GoUsagePollWindow, GoUsagePollWindow) {
    (
        ok_window(12, fetched_at + Duration::hours(4)),
        ok_window(34, fetched_at + Duration::days(6)),
        ok_window(56, fetched_at + Duration::days(30)),
    )
}

fn success_payload(
    fetched_at: DateTime<Utc>,
    rolling: GoUsagePollWindow,
    weekly: GoUsagePollWindow,
    monthly: GoUsagePollWindow,
) -> GoUsagePollSuccess {
    GoUsagePollSuccess {
        fetched_at_ms: u64::try_from(fetched_at.timestamp_millis())
            .expect("synthetic fetched_at must be a positive epoch millisecond"),
        rolling: Some(rolling),
        weekly: Some(weekly),
        monthly: Some(monthly),
    }
}

fn result_with(
    pin: &PinnedPollRequest,
    success: Option<GoUsagePollSuccess>,
    failure: Option<GoUsagePollFailure>,
) -> GoUsagePollResult {
    GoUsagePollResult {
        account: pin.account.clone(),
        profile_id: pin.profile_id.to_string(),
        binding_revision: pin.binding_revision.to_string(),
        attempt: pin.attempt,
        restore_generation: pin.restore_generation.to_string(),
        connection_id: pin.connection_id.to_string(),
        success,
        failure,
    }
}

fn success_reply_with(
    pin: &PinnedPollRequest,
    fetched_at: DateTime<Utc>,
    rolling: GoUsagePollWindow,
    weekly: GoUsagePollWindow,
    monthly: GoUsagePollWindow,
) -> GoUsagePollResult {
    result_with(
        pin,
        Some(success_payload(fetched_at, rolling, weekly, monthly)),
        None,
    )
}

fn success_reply_from(pin: &PinnedPollRequest, fetched_at: DateTime<Utc>) -> GoUsagePollResult {
    let (rolling, weekly, monthly) = default_windows(fetched_at);
    success_reply_with(pin, fetched_at, rolling, weekly, monthly)
}

fn success_reply(pin: &PinnedPollRequest) -> GoUsagePollResult {
    success_reply_from(pin, at(2))
}

fn failure_reply(
    pin: &PinnedPollRequest,
    code: GoUsagePollFailureCode,
    retry_after_seconds: Option<u32>,
) -> GoUsagePollResult {
    result_with(
        pin,
        None,
        Some(GoUsagePollFailure {
            code: code as i32,
            retry_after_seconds,
        }),
    )
}

fn horizon(fetched_at: DateTime<Utc>, window_seconds: i64) -> DateTime<Utc> {
    fetched_at + Duration::seconds(window_seconds + GO_POLL_CLOCK_SKEW_SECS)
}

fn expect_published(outcome: Admission) -> Box<PublishedSnapshot> {
    match outcome {
        Admission::Published(snapshot) => snapshot,
        other => panic!("expected published snapshot, got {other:?}"),
    }
}

fn expect_ignored(outcome: Admission) -> IgnoreReason {
    match outcome {
        Admission::Ignored(reason) => reason,
        other => panic!("expected ignored reply, got {other:?}"),
    }
}

fn expect_failed(outcome: Admission) -> FailedPoll {
    match outcome {
        Admission::Failed(failed) => failed,
        other => panic!("expected failed poll, got {other:?}"),
    }
}

fn assert_ignored(ctx: &TrustedPollContext, reply: &GoUsagePollResult, reason: IgnoreReason) {
    assert_eq!(expect_ignored(admit_reply(ctx, reply)), reason);
}

fn assert_failed(ctx: &TrustedPollContext, reply: &GoUsagePollResult, failure: PollFailure) {
    let failed = expect_failed(admit_reply(ctx, reply));
    assert_eq!(failed.attempt, current_pin(ctx).attempt);
    assert_eq!(failed.failure, failure);
}

fn reply_with_reset(
    pin: &PinnedPollRequest,
    fetched_at: DateTime<Utc>,
    window: usize,
    reset: DateTime<Utc>,
) -> GoUsagePollResult {
    let (rolling, weekly, monthly) = default_windows(fetched_at);
    let (rolling, weekly, monthly) = match window {
        0 => (ok_window(1, reset), weekly, monthly),
        1 => (rolling, ok_window(2, reset), monthly),
        _ => (rolling, weekly, ok_window(3, reset)),
    };
    success_reply_with(pin, fetched_at, rolling, weekly, monthly)
}

#[test]
fn generated_wire_validators_accept_control_fixtures() {
    let pin = pin(ACCOUNT_A);
    let success = success_reply(&pin);
    assert!(valid_go_usage_poll_result(&success));
    let failure = failure_reply(&pin, GoUsagePollFailureCode::RateLimited, Some(120));
    assert!(valid_go_usage_poll_result(&failure));
    let timeout = failure_reply(&pin, GoUsagePollFailureCode::Timeout, None);
    assert!(valid_go_usage_poll_result(&timeout));
}

#[test]
fn correlated_success_publishes_exact_snapshot_with_separate_times() {
    let ctx = context(ACCOUNT_A);
    let pin = current_pin(&ctx);
    let fetched = at(2);
    let rolling_reset = at_nanos(2 + 4 * 3600, 123_456_789);
    let weekly_reset = at_nanos(2 + 6 * 24 * 3600, 7);
    let monthly_reset = at_nanos(2 + 30 * 24 * 3600, 900_000_000);
    let reply = success_reply_with(
        &pin,
        fetched,
        ok_window(0, rolling_reset),
        ok_window(37, weekly_reset),
        ok_window(100, monthly_reset),
    );

    let snapshot = expect_published(admit_reply(&ctx, &reply));
    assert_eq!(snapshot.owner_id, ctx.source.owner_id);
    assert_eq!(snapshot.pair, ctx.source.pair);
    assert_eq!(snapshot.machine_id, ctx.source.machine_id);
    assert_eq!(snapshot.connection_id, pin.connection_id);
    assert_eq!(snapshot.restore_generation, pin.restore_generation);
    assert_eq!(snapshot.profile_id, pin.profile_id);
    assert_eq!(snapshot.binding_revision, pin.binding_revision);
    assert_eq!(snapshot.attempt, pin.attempt);
    assert_eq!(snapshot.hub_started_at, at(0));
    assert_eq!(snapshot.worker_fetched_at, fetched);
    assert_eq!(snapshot.hub_received_at, at(5));
    assert_eq!(snapshot.completion_boundary, 41);
    assert_eq!(snapshot.provider_as_of, None);
    assert_eq!(
        snapshot.rolling,
        WindowSnapshot {
            status: WindowStatus::Ok,
            percent: 0,
            resets_at: rolling_reset,
        }
    );
    assert_eq!(
        snapshot.weekly,
        WindowSnapshot {
            status: WindowStatus::Ok,
            percent: 37,
            resets_at: weekly_reset,
        }
    );
    assert_eq!(
        snapshot.monthly,
        WindowSnapshot {
            status: WindowStatus::Ok,
            percent: 100,
            resets_at: monthly_reset,
        }
    );
    assert_eq!(
        snapshot.rolling.resets_at.timestamp_subsec_nanos(),
        123_456_789
    );
}

#[test]
fn rate_limited_99_and_ok_100_are_published_as_explicit_status_facts() {
    let ctx = context(ACCOUNT_A);
    let pin = current_pin(&ctx);
    let fetched = at(2);
    let rolling_reset = fetched + Duration::hours(4);
    let weekly_reset = fetched + Duration::days(6);
    let monthly_reset = fetched + Duration::days(30);

    let rate_limited = success_reply_with(
        &pin,
        fetched,
        rate_limited_window(99, rolling_reset),
        ok_window(30, weekly_reset),
        ok_window(100, monthly_reset),
    );
    let snapshot = expect_published(admit_reply(&ctx, &rate_limited));
    assert_eq!(snapshot.rolling.status, WindowStatus::RateLimited);
    assert_eq!(snapshot.rolling.percent, 99);
    assert_eq!(
        snapshot.monthly,
        WindowSnapshot {
            status: WindowStatus::Ok,
            percent: 100,
            resets_at: monthly_reset,
        }
    );

    let ok_100 = success_reply_with(
        &pin,
        fetched,
        ok_window(100, rolling_reset),
        ok_window(100, weekly_reset),
        ok_window(100, monthly_reset),
    );
    let snapshot = expect_published(admit_reply(&ctx, &ok_100));
    assert_eq!(snapshot.rolling.status, WindowStatus::Ok);
    assert_eq!(snapshot.rolling.percent, 100);
    assert_eq!(snapshot.weekly.percent, 100);
    assert_eq!(snapshot.monthly.percent, 100);
}

#[test]
fn zero_usage_stays_factual_without_inventing_reset_or_provider_time() {
    let ctx = context(ACCOUNT_A);
    let pin = current_pin(&ctx);
    let fetched = at(2);
    let rolling_reset = fetched + Duration::hours(3);
    let weekly_reset = fetched + Duration::days(5);
    let monthly_reset = fetched + Duration::days(29);
    let reply = success_reply_with(
        &pin,
        fetched,
        ok_window(0, rolling_reset),
        ok_window(0, weekly_reset),
        ok_window(0, monthly_reset),
    );

    let snapshot = expect_published(admit_reply(&ctx, &reply));
    assert_eq!(
        snapshot.rolling,
        WindowSnapshot {
            status: WindowStatus::Ok,
            percent: 0,
            resets_at: rolling_reset,
        }
    );
    assert_eq!(
        snapshot.weekly,
        WindowSnapshot {
            status: WindowStatus::Ok,
            percent: 0,
            resets_at: weekly_reset,
        }
    );
    assert_eq!(
        snapshot.monthly,
        WindowSnapshot {
            status: WindowStatus::Ok,
            percent: 0,
            resets_at: monthly_reset,
        }
    );
    assert_ne!(snapshot.rolling.resets_at, fetched + Duration::hours(5));
    assert_eq!(snapshot.provider_as_of, None);
    assert_eq!(snapshot.worker_fetched_at, fetched);
    assert_eq!(snapshot.hub_received_at, at(5));
}

#[test]
fn mismatched_old_absent_settled_and_wrong_context_replies_are_ignored() {
    let ctx = context(ACCOUNT_A);
    let pin = current_pin(&ctx);
    let base_reply = success_reply(&pin);

    let mut reply = base_reply.clone();
    reply.account = ACCOUNT_B.to_owned();
    assert_ignored(&ctx, &reply, IgnoreReason::Mismatched);
    let mut reply = base_reply.clone();
    reply.profile_id = other_uuid().to_string();
    assert_ignored(&ctx, &reply, IgnoreReason::Mismatched);
    let mut reply = base_reply.clone();
    reply.binding_revision = other_uuid().to_string();
    assert_ignored(&ctx, &reply, IgnoreReason::Mismatched);
    let mut reply = base_reply.clone();
    reply.restore_generation = other_uuid().to_string();
    assert_ignored(&ctx, &reply, IgnoreReason::Mismatched);
    let mut reply = base_reply.clone();
    reply.connection_id = other_uuid().to_string();
    assert_ignored(&ctx, &reply, IgnoreReason::Mismatched);
    let mut reply = base_reply.clone();
    reply.attempt = pin.attempt + 1;
    assert_ignored(&ctx, &reply, IgnoreReason::Mismatched);

    let mut old_reply = base_reply.clone();
    old_reply.attempt = pin.attempt - 1;
    assert_ignored(&ctx, &old_reply, IgnoreReason::OldAttempt);
    let mut old_without_outstanding = ctx.clone();
    old_without_outstanding.outstanding = None;
    old_without_outstanding.latest_attempt = pin.attempt + 1;
    assert_ignored(
        &old_without_outstanding,
        &base_reply,
        IgnoreReason::OldAttempt,
    );

    let mut absent = ctx.clone();
    absent.outstanding = None;
    absent.latest_attempt = 0;
    assert_ignored(&absent, &base_reply, IgnoreReason::Absent);

    let mut settled = ctx.clone();
    settled.outstanding = None;
    settled.latest_attempt = pin.attempt;
    assert_ignored(&settled, &base_reply, IgnoreReason::AlreadySettled);

    let mut replaced_pair = ctx.clone();
    replaced_pair.source.pair = pair(ACCOUNT_B);
    assert_ignored(&replaced_pair, &base_reply, IgnoreReason::WrongContext);

    let mut replaced_profile = ctx.clone();
    replaced_profile.source.profile_id = other_uuid();
    assert_ignored(&replaced_profile, &base_reply, IgnoreReason::WrongContext);

    let mut replaced_revision = ctx.clone();
    replaced_revision.source.binding_revision = other_uuid();
    assert_ignored(&replaced_revision, &base_reply, IgnoreReason::WrongContext);

    let mut replaced_connection = ctx.clone();
    replaced_connection.connection.connection_id = connection_b();
    assert_ignored(
        &replaced_connection,
        &base_reply,
        IgnoreReason::WrongContext,
    );

    let mut wrong_machine = ctx.clone();
    wrong_machine.connection.machine_id = machine_b();
    wrong_machine.connection.connection_id = connection_b();
    assert_ignored(&wrong_machine, &base_reply, IgnoreReason::WrongContext);

    let mut replaced_machine = ctx.clone();
    replaced_machine.source.machine_id = machine_b();
    replaced_machine.connection = AuthenticatedConnection {
        machine_id: machine_b(),
        connection_id: connection_b(),
    };
    assert_ignored(&replaced_machine, &base_reply, IgnoreReason::WrongContext);

    let mut changed_restore = ctx.clone();
    changed_restore.restore_generation = other_uuid();
    assert_ignored(&changed_restore, &base_reply, IgnoreReason::WrongContext);

    let mut changed_latest = ctx.clone();
    changed_latest.latest_attempt = pin.attempt + 1;
    assert_ignored(&changed_latest, &base_reply, IgnoreReason::WrongContext);
}

#[test]
fn correlated_wire_failures_are_typed_and_never_quota_or_publication() {
    let ctx = context(ACCOUNT_A);
    let pin = current_pin(&ctx);
    let cases = [
        (GoUsagePollFailureCode::Unauthorized, None),
        (GoUsagePollFailureCode::RateLimited, Some(120)),
        (GoUsagePollFailureCode::Timeout, None),
    ];
    for (code, retry_after_seconds) in cases {
        let reply = failure_reply(&pin, code, retry_after_seconds);
        let failed = expect_failed(admit_reply(&ctx, &reply));
        assert_eq!(failed.attempt, pin.attempt);
        assert_eq!(
            failed.failure,
            PollFailure::Wire {
                code,
                retry_after_seconds,
            }
        );
        assert!(!failed.failure.to_string().to_lowercase().contains("quota"));
    }
}

#[test]
fn late_malformed_and_invalid_snapshots_fail_without_publishing() {
    let ctx = context(ACCOUNT_A);
    let pin = current_pin(&ctx);
    let fetched = at(2);
    let (rolling, weekly, monthly) = default_windows(fetched);

    let mut late_ctx = ctx.clone();
    late_ctx.hub_received_at = at(21);
    assert_failed(&late_ctx, &success_reply(&pin), PollFailure::ReplyTimeout);
    assert_failed(
        &late_ctx,
        &failure_reply(&pin, GoUsagePollFailureCode::Timeout, None),
        PollFailure::ReplyTimeout,
    );

    let conflict = result_with(
        &pin,
        Some(success_payload(fetched, rolling, weekly, monthly)),
        Some(GoUsagePollFailure {
            code: GoUsagePollFailureCode::RateLimited as i32,
            retry_after_seconds: Some(30),
        }),
    );
    assert_failed(&ctx, &conflict, PollFailure::InvalidResult);
    let neither = result_with(&pin, None, None);
    assert_failed(&ctx, &neither, PollFailure::InvalidResult);
    let missing_percent = result_with(
        &pin,
        Some(success_payload(
            fetched,
            wire_window(GoUsageWindowStatus::Ok, None, fetched + Duration::hours(4)),
            weekly,
            monthly,
        )),
        None,
    );
    assert_failed(&ctx, &missing_percent, PollFailure::InvalidResult);

    let expired = success_reply_with(
        &pin,
        fetched,
        ok_window(1, at(5)),
        ok_window(2, fetched + Duration::days(6)),
        ok_window(3, fetched + Duration::days(30)),
    );
    assert_failed(&ctx, &expired, PollFailure::ResetExpiredAtReceipt);

    let mut before_receipt_ctx = ctx.clone();
    before_receipt_ctx.hub_received_at = at(1);
    let fetched_later = at(2);
    let nonfuture = success_reply_with(
        &pin,
        fetched_later,
        ok_window(1, fetched_later),
        ok_window(2, fetched_later + Duration::days(6)),
        ok_window(3, fetched_later + Duration::days(30)),
    );
    assert_failed(&before_receipt_ctx, &nonfuture, PollFailure::ResetNotFuture);

    let horizon_cases = [
        (
            0,
            horizon(fetched, GO_ROLLING_WINDOW_SECS) + Duration::seconds(1),
        ),
        (
            1,
            horizon(fetched, GO_WEEKLY_WINDOW_SECS) + Duration::seconds(1),
        ),
        (
            2,
            horizon(fetched, GO_MONTHLY_WINDOW_SECS) + Duration::seconds(1),
        ),
    ];
    for (window, reset) in horizon_cases {
        let reply = reply_with_reset(&pin, fetched, window, reset);
        assert_failed(&ctx, &reply, PollFailure::ResetHorizonTooFar);
    }

    let too_early = at(-GO_POLL_CLOCK_SKEW_SECS - 1);
    let early_reply = success_reply_from(&pin, too_early);
    assert_failed(&ctx, &early_reply, PollFailure::FetchedBeforePollStart);
    let too_late = at(5) + Duration::seconds(GO_POLL_CLOCK_SKEW_SECS + 1);
    let late_reply = success_reply_from(&pin, too_late);
    assert_failed(&ctx, &late_reply, PollFailure::FetchedAfterHubReceipt);

    let mut broken_receipt = ctx.clone();
    broken_receipt.hub_received_at = at(-1);
    assert_failed(
        &broken_receipt,
        &success_reply(&pin),
        PollFailure::InvalidTiming,
    );
    let mut broken_deadline = ctx.clone();
    broken_deadline
        .outstanding
        .as_mut()
        .expect("outstanding attempt")
        .reply_deadline = at(-1);
    assert_failed(
        &broken_deadline,
        &success_reply(&pin),
        PollFailure::InvalidTiming,
    );
}

#[test]
fn admission_boundaries_compare_to_poll_start_and_keep_exact_limits() {
    let mut slow_ctx = context(ACCOUNT_A);
    slow_ctx.hub_received_at = at(360);
    slow_ctx
        .outstanding
        .as_mut()
        .expect("outstanding attempt")
        .reply_deadline = at(600);
    let pin = current_pin(&slow_ctx);
    let fetched = at(10);
    let snapshot = expect_published(admit_reply(&slow_ctx, &success_reply_from(&pin, fetched)));
    assert_eq!(snapshot.hub_started_at, at(0));
    assert_eq!(snapshot.worker_fetched_at, fetched);
    assert_eq!(snapshot.hub_received_at, at(360));
    assert_eq!(snapshot.completion_boundary, 41);

    let ctx = context(ACCOUNT_A);
    let pin = current_pin(&ctx);
    let early_fetch = at(-GO_POLL_CLOCK_SKEW_SECS);
    let early_reply = success_reply_from(&pin, early_fetch);
    let snapshot = expect_published(admit_reply(&ctx, &early_reply));
    assert_eq!(snapshot.worker_fetched_at, early_fetch);

    let late_fetch = at(5) + Duration::seconds(GO_POLL_CLOCK_SKEW_SECS);
    let late_reply = success_reply_from(&pin, late_fetch);
    let snapshot = expect_published(admit_reply(&ctx, &late_reply));
    assert_eq!(snapshot.worker_fetched_at, late_fetch);

    let mut deadline_ctx = context(ACCOUNT_A);
    deadline_ctx.hub_received_at = at(20);
    let deadline_reply = success_reply_from(&pin, at(2));
    let snapshot = expect_published(admit_reply(&deadline_ctx, &deadline_reply));
    assert_eq!(snapshot.hub_received_at, at(20));

    let fetched = at(2);
    let exact_resets = success_reply_with(
        &pin,
        fetched,
        ok_window(1, horizon(fetched, GO_ROLLING_WINDOW_SECS)),
        ok_window(2, horizon(fetched, GO_WEEKLY_WINDOW_SECS)),
        ok_window(3, horizon(fetched, GO_MONTHLY_WINDOW_SECS)),
    );
    let snapshot = expect_published(admit_reply(&ctx, &exact_resets));
    assert_eq!(
        snapshot.rolling.resets_at,
        horizon(fetched, GO_ROLLING_WINDOW_SECS)
    );
    assert_eq!(
        snapshot.weekly.resets_at,
        horizon(fetched, GO_WEEKLY_WINDOW_SECS)
    );
    assert_eq!(
        snapshot.monthly.resets_at,
        horizon(fetched, GO_MONTHLY_WINDOW_SECS)
    );
}

#[test]
fn independent_accounts_and_pi_only_source_work_without_opencode_harness() {
    let ctx_a = context(ACCOUNT_A);
    let ctx_b = context_on(ACCOUNT_B, machine_b(), connection_b());
    let pin_a = current_pin(&ctx_a);
    let pin_b = current_pin(&ctx_b);
    let reply_a = success_reply(&pin_a);
    let reply_b = success_reply(&pin_b);

    assert_ignored(&ctx_b, &reply_a, IgnoreReason::Mismatched);
    assert_ignored(&ctx_a, &reply_b, IgnoreReason::Mismatched);

    let snapshot_a = expect_published(admit_reply(&ctx_a, &reply_a));
    let snapshot_b = expect_published(admit_reply(&ctx_b, &reply_b));
    assert_eq!(snapshot_a.pair, pair(ACCOUNT_A));
    assert_eq!(snapshot_a.machine_id, machine_a());
    assert_eq!(snapshot_b.pair, pair(ACCOUNT_B));
    assert_eq!(snapshot_b.machine_id, machine_b());
    assert_eq!(snapshot_b.profile_id, pin_b.profile_id);
    assert_eq!(snapshot_b.connection_id, connection_b());

    let mut wrong_machine = ctx_a.clone();
    wrong_machine.connection.machine_id = machine_b();
    wrong_machine.connection.connection_id = connection_b();
    assert_ignored(&wrong_machine, &reply_a, IgnoreReason::WrongContext);
}

#[test]
fn matching_attempt_keeps_original_completion_boundary() {
    let ctx = context(ACCOUNT_A);
    let pin = current_pin(&ctx);
    let reply = success_reply(&pin);
    let snapshot = expect_published(admit_reply(&ctx, &reply));
    assert_eq!(snapshot.attempt, pin.attempt);
    assert_eq!(snapshot.completion_boundary, 41);
}

#[test]
fn diagnostics_are_fixed_and_redact_correlation_payload() {
    let ctx = context(ACCOUNT_A);
    let pin = current_pin(&ctx);
    let rendered = format!("{ctx:?}");
    let markers = [
        ACCOUNT_A.to_owned(),
        pin.profile_id.to_string(),
        pin.binding_revision.to_string(),
        pin.restore_generation.to_string(),
        pin.connection_id.to_string(),
    ];
    for marker in &markers {
        assert!(!rendered.contains(marker.as_str()));
    }
    for reason in [
        IgnoreReason::Absent,
        IgnoreReason::AlreadySettled,
        IgnoreReason::OldAttempt,
        IgnoreReason::Mismatched,
        IgnoreReason::WrongContext,
    ] {
        let text = reason.to_string();
        assert!(!text.is_empty());
        assert!(!text.contains(ACCOUNT_A));
    }
    let failed = Admission::Failed(FailedPoll {
        attempt: 7,
        failure: PollFailure::Wire {
            code: GoUsagePollFailureCode::RateLimited,
            retry_after_seconds: Some(120),
        },
    });
    let rendered = format!("{failed:?}");
    assert!(!rendered.contains(ACCOUNT_A));
    assert!(!rendered.to_lowercase().contains("quota"));
}
