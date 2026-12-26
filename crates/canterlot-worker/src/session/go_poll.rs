//! Ограниченный одноразовый канал ответов именованного опроса Go на соединении.
//!
//! Компонент держит аренду ответа до отправки, не смешивая её с заменяемым
//! слотом `LimitsReport`, и отдаёт готовые результаты только через ограниченный
//! набор слотов.

use std::{
    collections::{BTreeMap, VecDeque},
    future::{Future, poll_fn},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use canterlot_proto::limits::{valid_go_usage_poll, valid_go_usage_poll_result};
use canterlot_proto::worker::v1::{
    ControlUp, GoUsagePoll, GoUsagePollFailure, GoUsagePollFailureCode, GoUsagePollResult,
    GoUsagePollSuccess, GoUsagePollWindow, GoUsageWindowStatus, control_up,
};
use uuid::Uuid;

use crate::{
    go_profiles::GoProfileError,
    machine::{
        go_poll::{GoPollOutcome, GoPollReply, GoPollRequest, GoUsagePoller, PollFailure},
        go_usage::{RetryAfter, UsageError, WindowStatus, WindowUsage},
    },
};

/// Предел одновременно занятых слотов: работающие опросы, готовые ответы и
/// ответы, ожидающие разрешения отправки.
pub(super) const MAX_NAMED_GO_POLL_RESERVATIONS: usize = 4;
/// Предел числа аккаунтов, для которых соединение помнит последнюю завершённую
/// попытку. Номер попытки в паре монотонен, поэтому достаточно одного порога.
const MAX_SETTLED_GO_POLL_ACCOUNTS: usize = 64;

pub(super) type NamedGoPollFuture = Pin<Box<dyn Future<Output = GoPollReply> + Send>>;
pub(super) type NamedGoPollStart = Arc<dyn Fn(GoPollRequest) -> NamedGoPollFuture + Send + Sync>;
pub(super) type NamedGoPollPollerFactory =
    Arc<dyn Fn() -> Result<Arc<GoUsagePoller>, UsageError> + Send + Sync>;

pub(super) trait NamedGoPollStarter: Send + Sync {
    fn start(self: Arc<Self>, request: GoPollRequest) -> NamedGoPollFuture;
}

impl NamedGoPollStarter for GoUsagePoller {
    fn start(self: Arc<Self>, request: GoPollRequest) -> NamedGoPollFuture {
        Box::pin(async move { self.poll(request).await })
    }
}

/// Общий для переподключений владелец опросчика: создаёт его лениво при первом
/// согласованном запросе и не запоминает неудачную попытку создания.
pub(super) struct SharedNamedGoPollStarter {
    factory: NamedGoPollPollerFactory,
    poller: std::sync::Mutex<Option<Arc<GoUsagePoller>>>,
}

impl SharedNamedGoPollStarter {
    pub(super) fn new(factory: NamedGoPollPollerFactory) -> Self {
        Self {
            factory,
            poller: std::sync::Mutex::new(None),
        }
    }

    fn poller(&self) -> Result<Arc<GoUsagePoller>, PollFailure> {
        let mut cached = self
            .poller
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(poller) = cached.as_ref() {
            return Ok(Arc::clone(poller));
        }
        let created = (self.factory)().map_err(|_| PollFailure::Unavailable)?;
        *cached = Some(Arc::clone(&created));
        Ok(created)
    }
}

impl NamedGoPollStarter for SharedNamedGoPollStarter {
    fn start(self: Arc<Self>, request: GoPollRequest) -> NamedGoPollFuture {
        Box::pin(async move {
            match self.poller() {
                Ok(poller) => poller.poll(request).await,
                Err(failure) => GoPollReply {
                    correlation: request,
                    outcome: GoPollOutcome::Failure(failure),
                },
            }
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SubmitOutcome {
    Started,
    DuplicateDropped,
    BusyDropped,
    Ignored,
}

#[derive(Clone, PartialEq, Eq)]
struct AttemptKey {
    account: String,
    attempt: u64,
}

struct ActivePoll {
    key: AttemptKey,
    future: NamedGoPollFuture,
}

struct ReadyReply {
    key: AttemptKey,
    reply: ControlUp,
}

pub(super) struct NamedGoPollLane {
    connection_id: Uuid,
    restore_generation: Uuid,
    enabled: bool,
    starter: NamedGoPollStart,
    active: Vec<ActivePoll>,
    ready: VecDeque<ReadyReply>,
    /// Наибольшая завершённая попытка каждого аккаунта на этом соединении.
    /// Хаб нумерует попытки пары строго по возрастанию и не повторяет номера,
    /// поэтому завершённый номер не должен снова запускать разрешение профиля.
    settled: BTreeMap<String, u64>,
}

impl NamedGoPollLane {
    pub(super) fn new<P: NamedGoPollStarter + 'static>(
        connection_id: Uuid,
        restore_generation: Uuid,
        enabled: bool,
        starter: Arc<P>,
    ) -> Self {
        let start: NamedGoPollStart = Arc::new(move |request| Arc::clone(&starter).start(request));
        Self::from_start(connection_id, restore_generation, enabled, start)
    }

    pub(super) fn from_start(
        connection_id: Uuid,
        restore_generation: Uuid,
        enabled: bool,
        starter: NamedGoPollStart,
    ) -> Self {
        Self {
            connection_id,
            restore_generation,
            enabled,
            starter,
            active: Vec::new(),
            ready: VecDeque::new(),
            settled: BTreeMap::new(),
        }
    }

    pub(super) fn has_ready(&self) -> bool {
        !self.ready.is_empty()
    }

    pub(super) fn has_active(&self) -> bool {
        !self.active.is_empty()
    }

    pub(super) fn has_active_account(&self, account: &str) -> bool {
        self.active.iter().any(|poll| poll.key.account == account)
    }

    pub(super) fn needs_poll(&self) -> bool {
        self.has_active()
    }

    pub(super) fn submit(&mut self, request: GoUsagePoll) -> SubmitOutcome {
        self.submit_with_conflict(request, false)
    }

    pub(super) fn reject_legacy_conflict(&mut self, request: GoUsagePoll) -> SubmitOutcome {
        self.submit_with_conflict(request, true)
    }

    fn submit_with_conflict(&mut self, request: GoUsagePoll, legacy_active: bool) -> SubmitOutcome {
        if !self.enabled || !valid_go_usage_poll(&request) {
            return SubmitOutcome::Ignored;
        }
        let connection = self.connection_id.hyphenated().to_string();
        let restore = self.restore_generation.hyphenated().to_string();
        if request.connection_id != connection || request.restore_generation != restore {
            return SubmitOutcome::Ignored;
        }
        let key = AttemptKey {
            account: request.account.clone(),
            attempt: request.attempt,
        };
        if self.active.iter().any(|poll| poll.key == key)
            || self.ready.iter().any(|ready| ready.key == key)
        {
            return SubmitOutcome::DuplicateDropped;
        }
        if self
            .settled
            .get(&key.account)
            .is_some_and(|&latest| key.attempt <= latest)
        {
            return SubmitOutcome::DuplicateDropped;
        }
        if self.active.len() + self.ready.len() >= MAX_NAMED_GO_POLL_RESERVATIONS {
            return SubmitOutcome::BusyDropped;
        }
        let worker_request = GoPollRequest {
            account: request.account,
            profile_id: request.profile_id,
            binding_revision: request.binding_revision,
            attempt: request.attempt,
            restore_generation: self.restore_generation,
            connection_id: self.connection_id,
        };
        if legacy_active {
            let reply = GoPollReply {
                correlation: worker_request,
                outcome: GoPollOutcome::Failure(PollFailure::Busy),
            };
            self.record_settled(&key);
            if let Some(result) = reply_to_result(reply) {
                self.ready.push_back(ReadyReply {
                    key,
                    reply: ControlUp {
                        msg: Some(control_up::Msg::GoUsagePollResult(result)),
                    },
                });
            }
            return SubmitOutcome::BusyDropped;
        }
        let future = (self.starter)(worker_request);
        self.active.push(ActivePoll { key, future });
        SubmitOutcome::Started
    }

    #[cfg(test)]
    pub(super) async fn wait_ready(&mut self) -> bool {
        poll_fn(|cx| self.poll_ready(cx)).await
    }

    pub(super) async fn wait_progress(&mut self) -> bool {
        poll_fn(|cx| self.poll_progress(cx)).await
    }

    fn poll_progress(&mut self, cx: &mut Context<'_>) -> Poll<bool> {
        let completed = self.poll_active(cx);
        if completed {
            Poll::Ready(true)
        } else if self.has_active() {
            Poll::Pending
        } else {
            Poll::Ready(false)
        }
    }

    #[cfg(test)]
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<bool> {
        self.poll_active(cx);
        if self.has_ready() {
            Poll::Ready(true)
        } else if self.has_active() {
            Poll::Pending
        } else {
            Poll::Ready(false)
        }
    }

    fn poll_active(&mut self, cx: &mut Context<'_>) -> bool {
        let mut completed = false;
        let mut index = 0;
        while index < self.active.len() {
            match self.active[index].future.as_mut().poll(cx) {
                Poll::Ready(reply) => {
                    completed = true;
                    let active = self.active.remove(index);
                    self.record_settled(&active.key);
                    if let Some(result) = reply_to_result(reply) {
                        self.ready.push_back(ReadyReply {
                            key: active.key,
                            reply: ControlUp {
                                msg: Some(control_up::Msg::GoUsagePollResult(result)),
                            },
                        });
                    }
                }
                Poll::Pending => index += 1,
            }
        }
        completed
    }

    pub(super) fn take_reply(&mut self) -> Option<ControlUp> {
        self.ready.pop_front().map(|ready| ready.reply)
    }

    fn record_settled(&mut self, key: &AttemptKey) {
        if let Some(latest) = self.settled.get_mut(&key.account) {
            *latest = (*latest).max(key.attempt);
            return;
        }
        if self.settled.len() >= MAX_SETTLED_GO_POLL_ACCOUNTS
            && let Some(oldest) = self.settled.keys().next().cloned()
        {
            self.settled.remove(&oldest);
        }
        self.settled.insert(key.account.clone(), key.attempt);
    }
}

/// Отдать готовый ответ именованного опроса или обычный `LimitsReport`, чередуя
/// их при одновременной готовности и не заменяя один слот другим.
pub(super) fn take_named_or_legacy(
    lane: &mut NamedGoPollLane,
    legacy_limits: &mut Option<ControlUp>,
    prefer_legacy: &mut bool,
) -> Option<ControlUp> {
    match (legacy_limits.is_some(), lane.has_ready()) {
        (true, true) => {
            if *prefer_legacy {
                *prefer_legacy = false;
                legacy_limits.take()
            } else {
                *prefer_legacy = true;
                lane.take_reply()
            }
        }
        (true, false) => legacy_limits.take(),
        (false, true) => lane.take_reply(),
        (false, false) => None,
    }
}

fn reply_to_result(reply: GoPollReply) -> Option<GoUsagePollResult> {
    let GoPollRequest {
        account,
        profile_id,
        binding_revision,
        attempt,
        restore_generation,
        connection_id,
    } = reply.correlation;
    let mut result = GoUsagePollResult {
        account,
        profile_id,
        binding_revision,
        attempt,
        restore_generation: restore_generation.hyphenated().to_string(),
        connection_id: connection_id.hyphenated().to_string(),
        success: None,
        failure: None,
    };
    match reply.outcome {
        GoPollOutcome::Success { fetched_at, usage } => {
            result.success = Some(GoUsagePollSuccess {
                fetched_at_ms: u64::try_from(fetched_at.timestamp_millis()).ok()?,
                rolling: Some(window_to_proto(&usage.rolling)?),
                weekly: Some(window_to_proto(&usage.weekly)?),
                monthly: Some(window_to_proto(&usage.monthly)?),
            });
        }
        GoPollOutcome::Failure(failure) => {
            let (code, retry_after_seconds) = failure_to_proto(failure);
            result.failure = Some(GoUsagePollFailure {
                code: code as i32,
                retry_after_seconds,
            });
        }
    }
    valid_go_usage_poll_result(&result).then_some(result)
}

fn window_to_proto(window: &WindowUsage) -> Option<GoUsagePollWindow> {
    let status = match window.status {
        WindowStatus::Ok => GoUsageWindowStatus::Ok,
        WindowStatus::RateLimited => GoUsageWindowStatus::RateLimited,
    };
    Some(GoUsagePollWindow {
        status: status as i32,
        percent: Some(u32::from(window.percent)),
        resets_at_seconds: u64::try_from(window.resets_at.timestamp()).ok()?,
        resets_at_nanos: window.resets_at.timestamp_subsec_nanos(),
    })
}

fn failure_to_proto(failure: PollFailure) -> (GoUsagePollFailureCode, Option<u32>) {
    match failure {
        PollFailure::Unavailable => (GoUsagePollFailureCode::Unavailable, None),
        PollFailure::Busy => (GoUsagePollFailureCode::Busy, None),
        PollFailure::Duplicate => (GoUsagePollFailureCode::Duplicate, None),
        PollFailure::Profile(error) => {
            let code = match error {
                GoProfileError::AccountInvalid => GoUsagePollFailureCode::AccountInvalid,
                GoProfileError::NotFound => GoUsagePollFailureCode::ProfileNotFound,
                GoProfileError::RevisionStale => GoUsagePollFailureCode::RevisionStale,
                GoProfileError::SourceMissing => GoUsagePollFailureCode::SourceMissing,
                GoProfileError::SourceChanged => GoUsagePollFailureCode::SourceChanged,
                GoProfileError::SourceLinked => GoUsagePollFailureCode::SourceLinked,
                GoProfileError::SourceOverpermissive => {
                    GoUsagePollFailureCode::SourceOverpermissive
                }
                GoProfileError::KeyMissing
                | GoProfileError::KeyTooLarge
                | GoProfileError::KeyInvalid
                | GoProfileError::KeyInteractive => GoUsagePollFailureCode::InvalidKey,
                GoProfileError::RotationBusy => GoUsagePollFailureCode::Busy,
                GoProfileError::HarnessInvalid
                | GoProfileError::ConfirmationRequired
                | GoProfileError::AlreadyExists
                | GoProfileError::SourceDuplicate
                | GoProfileError::CommitUncertain
                | GoProfileError::StateInvalid
                | GoProfileError::ConfigInvalid => GoUsagePollFailureCode::StateInvalid,
            };
            (code, None)
        }
        PollFailure::Usage(error) => match error {
            UsageError::Unavailable => (GoUsagePollFailureCode::Unavailable, None),
            UsageError::InvalidKey => (GoUsagePollFailureCode::InvalidKey, None),
            UsageError::Unauthorized => (GoUsagePollFailureCode::Unauthorized, None),
            UsageError::AccessNotConfirmed => (GoUsagePollFailureCode::AccessNotConfirmed, None),
            UsageError::RateLimited { retry_after } => (
                GoUsagePollFailureCode::RateLimited,
                retry_after.map(RetryAfter::seconds),
            ),
            UsageError::Redirect => (GoUsagePollFailureCode::Redirect, None),
            UsageError::ServerError { retry_after, .. } => (
                GoUsagePollFailureCode::ServerError,
                retry_after.map(RetryAfter::seconds),
            ),
            UsageError::Network => (GoUsagePollFailureCode::Network, None),
            UsageError::Timeout => (GoUsagePollFailureCode::Timeout, None),
            UsageError::ResponseTooLarge => (GoUsagePollFailureCode::ResponseTooLarge, None),
            UsageError::InvalidResponse(_) => (GoUsagePollFailureCode::InvalidResponse, None),
            UsageError::UnexpectedStatus(_) => (GoUsagePollFailureCode::UnexpectedStatus, None),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use canterlot_proto::limits::{valid_go_usage_poll, valid_go_usage_poll_result};
    use canterlot_proto::worker::v1::{
        GoUsagePollFailureCode, GoUsagePollResult, GoUsageWindowStatus, LimitsReport, control_up,
    };
    use chrono::{DateTime, Utc};
    use std::{
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    use tokio::sync::{mpsc, oneshot};

    use crate::go_profiles::{GoProfileError, GoProfiles};
    use crate::machine::go_poll::{GoPollOutcome, GoUsagePoller, PollFailure};
    use crate::machine::go_usage::{GoUsage, ResponseError, UsageError, WindowStatus, WindowUsage};

    const ACCOUNT: &str = "go-primary";
    const PROFILE_ID: &str = "00000000-0000-4a00-8000-000000000005";
    const BINDING_REVISION: &str = "00000000-0000-4000-8000-000000000006";
    const RESTORE_GENERATION: &str = "00000000-0000-4000-8000-000000000007";
    const CONNECTION_ID: &str = "00000000-0000-4000-8000-000000000008";
    const FRESH_CONNECTION_ID: &str = "00000000-0000-4000-8000-000000000009";
    const ATTEMPT: u64 = 7;

    fn utc(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("fixed UTC timestamp")
            .with_timezone(&Utc)
    }

    fn connection_id() -> Uuid {
        Uuid::parse_str(CONNECTION_ID).expect("synthetic connection UUID")
    }

    fn restore_generation() -> Uuid {
        Uuid::parse_str(RESTORE_GENERATION).expect("synthetic restore UUID")
    }

    fn request_for(account: &str, attempt: u64) -> GoUsagePoll {
        GoUsagePoll {
            account: account.into(),
            profile_id: PROFILE_ID.into(),
            binding_revision: BINDING_REVISION.into(),
            attempt,
            restore_generation: RESTORE_GENERATION.into(),
            connection_id: CONNECTION_ID.into(),
        }
    }

    fn worker_request_for(request: &GoUsagePoll) -> GoPollRequest {
        GoPollRequest {
            account: request.account.clone(),
            profile_id: request.profile_id.clone(),
            binding_revision: request.binding_revision.clone(),
            attempt: request.attempt,
            restore_generation: Uuid::parse_str(&request.restore_generation)
                .expect("canonical restore UUID"),
            connection_id: Uuid::parse_str(&request.connection_id)
                .expect("canonical connection UUID"),
        }
    }

    fn assert_correlation(result: &GoUsagePollResult, request: &GoUsagePoll) {
        assert!(
            result.account == request.account
                && result.profile_id == request.profile_id
                && result.binding_revision == request.binding_revision
                && result.attempt == request.attempt
                && result.restore_generation == request.restore_generation
                && result.connection_id == request.connection_id,
            "lane result must echo the exact request correlation"
        );
    }

    fn window(status: WindowStatus, percent: u8, resets_at: &str) -> WindowUsage {
        WindowUsage {
            status,
            percent,
            resets_at: utc(resets_at),
        }
    }

    fn simple_usage() -> GoUsage {
        GoUsage {
            rolling: window(WindowStatus::Ok, 0, "2026-12-17T17:00:00Z"),
            weekly: window(WindowStatus::Ok, 30, "2026-12-21T00:00:00Z"),
            monthly: window(WindowStatus::Ok, 50, "2027-01-01T00:00:00Z"),
        }
    }

    struct TestCall {
        request: GoPollRequest,
        release: oneshot::Sender<GoPollReply>,
    }

    struct ArmedDrop {
        counter: Arc<AtomicUsize>,
        armed: bool,
    }

    impl Drop for ArmedDrop {
        fn drop(&mut self) {
            if self.armed {
                self.counter.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    struct TestStarter {
        calls: mpsc::UnboundedSender<TestCall>,
        started: Arc<AtomicUsize>,
        cancelled: Arc<AtomicUsize>,
        finished: Arc<AtomicUsize>,
    }

    impl NamedGoPollStarter for TestStarter {
        fn start(self: Arc<Self>, request: GoPollRequest) -> NamedGoPollFuture {
            self.started.fetch_add(1, Ordering::SeqCst);
            let fallback = request.clone();
            let calls = self.calls.clone();
            let cancelled = Arc::clone(&self.cancelled);
            let finished = Arc::clone(&self.finished);
            Box::pin(async move {
                let mut guard = ArmedDrop {
                    counter: cancelled,
                    armed: true,
                };
                let (release, wait) = oneshot::channel();
                if calls.send(TestCall { request, release }).is_err() {
                    guard.armed = false;
                    return GoPollReply {
                        correlation: fallback.clone(),
                        outcome: GoPollOutcome::Failure(PollFailure::Unavailable),
                    };
                }
                let reply = wait.await.unwrap_or(GoPollReply {
                    correlation: fallback,
                    outcome: GoPollOutcome::Failure(PollFailure::Unavailable),
                });
                finished.fetch_add(1, Ordering::SeqCst);
                guard.armed = false;
                reply
            })
        }
    }

    fn test_starter() -> (Arc<TestStarter>, mpsc::UnboundedReceiver<TestCall>) {
        let (calls, receiver) = mpsc::unbounded_channel();
        (
            Arc::new(TestStarter {
                calls,
                started: Arc::new(AtomicUsize::new(0)),
                cancelled: Arc::new(AtomicUsize::new(0)),
                finished: Arc::new(AtomicUsize::new(0)),
            }),
            receiver,
        )
    }

    fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
        let mut context = Context::from_waker(std::task::Waker::noop());
        future.poll(&mut context)
    }

    async fn drive_until_call(
        lane: &mut NamedGoPollLane,
        calls: &mut mpsc::UnboundedReceiver<TestCall>,
    ) -> TestCall {
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::select! {
                call = calls.recv() => call.expect("synthetic exchange channel closed"),
                ready = lane.wait_ready() => {
                    panic!("lane became ready ({ready}) before exchange call");
                }
            }
        })
        .await
        .expect("poll must reach synthetic exchange")
    }

    async fn wait_ready(lane: &mut NamedGoPollLane) {
        let ready = tokio::time::timeout(Duration::from_secs(5), lane.wait_ready())
            .await
            .expect("lane must become ready");
        assert!(ready, "lane must report a ready reply");
    }

    fn take_result(lane: &mut NamedGoPollLane) -> GoUsagePollResult {
        let Some(reply) = lane.take_reply() else {
            panic!("lane must produce a reply");
        };
        match reply.msg {
            Some(control_up::Msg::GoUsagePollResult(result)) => result,
            _ => panic!("lane reply must be the dedicated GoUsagePollResult arm"),
        }
    }

    fn send_success(call: TestCall, fetched_at: DateTime<Utc>, usage: GoUsage) {
        let reply = GoPollReply {
            correlation: call.request,
            outcome: GoPollOutcome::Success { fetched_at, usage },
        };
        assert!(call.release.send(reply).is_ok(), "release successful poll");
    }

    fn send_failure(call: TestCall, failure: PollFailure) {
        let reply = GoPollReply {
            correlation: call.request,
            outcome: GoPollOutcome::Failure(failure),
        };
        assert!(call.release.send(reply).is_ok(), "release failed poll");
    }

    fn set_private_dir(path: &Path) {
        let mut permissions = std::fs::metadata(path)
            .expect("synthetic directory metadata")
            .permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(path, permissions).expect("set synthetic directory private mode");
    }

    fn private_store() -> (tempfile::TempDir, PathBuf) {
        let parent = tempfile::tempdir().expect("synthetic parent tempdir");
        set_private_dir(parent.path());
        let store = parent.path().join("store");
        std::fs::create_dir(&store).expect("create synthetic store directory");
        set_private_dir(&store);
        (parent, store)
    }

    #[tokio::test]
    async fn disabled_or_mismatched_authenticated_session_context_never_starts_poll() {
        let request = request_for(ACCOUNT, ATTEMPT);
        let (starter, mut calls) = test_starter();
        let mut disabled = NamedGoPollLane::new(
            connection_id(),
            restore_generation(),
            false,
            Arc::clone(&starter),
        );
        assert!(
            disabled.submit(request.clone()) == SubmitOutcome::Ignored,
            "disabled capability must ignore named poll"
        );
        assert!(
            starter.started.load(Ordering::SeqCst) == 0,
            "disabled lane must not start poller work"
        );
        assert!(
            calls.try_recv().is_err(),
            "disabled lane must not reach exchange"
        );
        assert!(
            disabled.take_reply().is_none(),
            "disabled lane must not queue replies"
        );

        let mut wrong_connection = NamedGoPollLane::new(
            Uuid::from_u128(0x9999),
            restore_generation(),
            true,
            Arc::clone(&starter),
        );
        assert!(
            wrong_connection.submit(request.clone()) == SubmitOutcome::Ignored,
            "foreign connection poll must be ignored"
        );
        let mut wrong_restore = NamedGoPollLane::new(
            connection_id(),
            Uuid::from_u128(0x9998),
            true,
            Arc::clone(&starter),
        );
        assert!(
            wrong_restore.submit(request.clone()) == SubmitOutcome::Ignored,
            "foreign restore generation poll must be ignored"
        );
        assert!(
            starter.started.load(Ordering::SeqCst) == 0,
            "mismatched session context must not start poller work"
        );
        assert!(
            calls.try_recv().is_err(),
            "mismatched session context must not reach exchange"
        );

        let mut lane = NamedGoPollLane::new(
            connection_id(),
            restore_generation(),
            true,
            Arc::clone(&starter),
        );
        assert!(
            valid_go_usage_poll(&request),
            "synthetic valid request must pass production validation"
        );
        assert!(
            lane.submit(request.clone()) == SubmitOutcome::Started,
            "matching authenticated session must start poll"
        );
        let call = drive_until_call(&mut lane, &mut calls).await;
        assert!(
            call.request == worker_request_for(&request),
            "lane must pass the exact pinned request to the shared poller"
        );
        send_success(call, utc("2026-12-17T12:00:00Z"), simple_usage());
        wait_ready(&mut lane).await;
        let result = take_result(&mut lane);
        assert!(
            valid_go_usage_poll_result(&result),
            "lane result must pass production validation"
        );
        assert_correlation(&result, &request);
    }

    #[tokio::test]
    async fn invalid_structural_pins_are_ignored_before_any_poll_work() {
        let (starter, mut calls) = test_starter();
        let mut lane = NamedGoPollLane::new(
            connection_id(),
            restore_generation(),
            true,
            Arc::clone(&starter),
        );
        let valid = request_for(ACCOUNT, ATTEMPT);
        let uppercase_profile = PROFILE_ID.to_ascii_uppercase();
        assert!(
            uppercase_profile.as_str() != PROFILE_ID,
            "synthetic profile fixture must contain hex letters"
        );
        let mut invalid = Vec::new();
        let mut case = valid.clone();
        case.account = "Go-Primary".into();
        invalid.push(case);
        let mut case = valid.clone();
        case.attempt = 0;
        invalid.push(case);
        let mut case = valid.clone();
        case.profile_id = "not-a-uuid".into();
        invalid.push(case);
        let mut case = valid.clone();
        case.profile_id = uppercase_profile;
        invalid.push(case);
        let mut case = valid.clone();
        case.binding_revision = "00000000-0000-0000-0000-000000000000".into();
        invalid.push(case);
        let mut case = valid.clone();
        case.restore_generation = "not-a-uuid".into();
        invalid.push(case);
        let mut case = valid.clone();
        case.connection_id = "connection".into();
        invalid.push(case);
        let mut case = valid.clone();
        case.connection_id = "00000000-0000-0000-0000-000000000000".into();
        invalid.push(case);
        for case in &invalid {
            assert!(
                lane.submit(case.clone()) == SubmitOutcome::Ignored,
                "invalid structural pin must be ignored"
            );
        }
        assert!(
            starter.started.load(Ordering::SeqCst) == 0,
            "invalid pins must not start poller work"
        );
        assert!(
            calls.try_recv().is_err(),
            "invalid pins must not reach exchange"
        );
        assert!(valid_go_usage_poll(&valid), "fixture must be valid");

        assert!(
            lane.submit(valid.clone()) == SubmitOutcome::Started,
            "valid pinned request must start poll"
        );
        let call = drive_until_call(&mut lane, &mut calls).await;
        assert!(
            call.request == worker_request_for(&valid),
            "lane must pass the exact pinned request to the shared poller"
        );
        send_success(call, utc("2026-12-17T12:00:00Z"), simple_usage());
        wait_ready(&mut lane).await;
        let result = take_result(&mut lane);
        assert!(
            valid_go_usage_poll_result(&result),
            "valid fixture must produce valid result"
        );
        assert_correlation(&result, &valid);
    }

    #[tokio::test]
    async fn dropped_lane_cancels_owned_work_and_shared_poller_serves_reconnect() {
        let (starter, mut calls) = test_starter();
        let first_request = request_for(ACCOUNT, 10);
        {
            let mut lane_a = NamedGoPollLane::new(
                connection_id(),
                restore_generation(),
                true,
                Arc::clone(&starter),
            );
            assert!(
                lane_a.submit(first_request.clone()) == SubmitOutcome::Started,
                "first connection request must start"
            );
            let call_a = drive_until_call(&mut lane_a, &mut calls).await;
            assert!(
                call_a.request == worker_request_for(&first_request),
                "first request must reach synthetic exchange"
            );
            drop(lane_a);
            assert!(
                starter.cancelled.load(Ordering::SeqCst) == 1,
                "dropping lane must cancel its owned exchange future"
            );
            assert!(
                call_a
                    .release
                    .send(GoPollReply {
                        correlation: call_a.request,
                        outcome: GoPollOutcome::Success {
                            fetched_at: utc("2026-12-17T12:00:00Z"),
                            usage: simple_usage(),
                        },
                    })
                    .is_err(),
                "cancelled lane must not accept stale result"
            );
        }

        let mut second_request = request_for(ACCOUNT, 11);
        second_request.connection_id = FRESH_CONNECTION_ID.into();
        let mut lane_b = NamedGoPollLane::new(
            Uuid::parse_str(FRESH_CONNECTION_ID).expect("fresh connection UUID"),
            restore_generation(),
            true,
            Arc::clone(&starter),
        );
        assert!(
            lane_b.submit(first_request.clone()) == SubmitOutcome::Ignored,
            "old connection request must be ignored after reconnect"
        );
        assert!(
            lane_b.submit(second_request.clone()) == SubmitOutcome::Started,
            "reconnected lane with fresh connection UUID must start"
        );
        assert!(
            starter.started.load(Ordering::SeqCst) == 2,
            "reconnected lane must reuse shared worker poller"
        );
        let call_b = drive_until_call(&mut lane_b, &mut calls).await;
        assert!(
            call_b.request == worker_request_for(&second_request),
            "second request must reach synthetic exchange"
        );
        send_success(call_b, utc("2026-12-17T12:00:00Z"), simple_usage());
        wait_ready(&mut lane_b).await;
        let result = take_result(&mut lane_b);
        assert!(
            valid_go_usage_poll_result(&result),
            "reconnect result must be valid"
        );
        assert_correlation(&result, &second_request);
        assert!(
            lane_b.take_reply().is_none(),
            "stale result from disconnected lane must never be forwarded"
        );
    }

    #[tokio::test]
    async fn same_attempt_duplicate_never_precedes_or_displaces_answer() {
        let (starter, mut calls) = test_starter();
        let mut lane = NamedGoPollLane::new(
            connection_id(),
            restore_generation(),
            true,
            Arc::clone(&starter),
        );
        let request = request_for(ACCOUNT, ATTEMPT);
        assert!(
            lane.submit(request.clone()) == SubmitOutcome::Started,
            "first attempt must start"
        );
        let call = drive_until_call(&mut lane, &mut calls).await;
        assert!(
            call.request == worker_request_for(&request),
            "first attempt must reach exchange"
        );
        assert!(
            lane.submit(request.clone()) == SubmitOutcome::DuplicateDropped,
            "same-attempt duplicate while active must be dropped"
        );
        assert!(
            starter.started.load(Ordering::SeqCst) == 1,
            "duplicate must not start second poller future"
        );
        assert!(
            calls.try_recv().is_err(),
            "duplicate must not reach exchange"
        );
        send_success(call, utc("2026-12-17T12:00:00Z"), simple_usage());
        wait_ready(&mut lane).await;
        assert!(
            lane.submit(request.clone()) == SubmitOutcome::DuplicateDropped,
            "same-attempt duplicate after completion before send must be dropped"
        );
        assert!(
            starter.started.load(Ordering::SeqCst) == 1,
            "duplicate after completion must not start second poller future"
        );
        let result = take_result(&mut lane);
        assert!(
            valid_go_usage_poll_result(&result),
            "actual answer must be valid"
        );
        assert_correlation(&result, &request);
        assert!(
            lane.take_reply().is_none(),
            "duplicate must not enqueue a negative reply before or after the answer"
        );
    }

    #[tokio::test]
    async fn capacity_counts_active_and_reserved_replies_and_later_attempts_cannot_steal() {
        let (starter, mut calls) = test_starter();
        let mut lane = NamedGoPollLane::new(
            connection_id(),
            restore_generation(),
            true,
            Arc::clone(&starter),
        );
        let requests: Vec<_> = (0..MAX_NAMED_GO_POLL_RESERVATIONS)
            .map(|index| request_for(&format!("slot-{index}"), index as u64 + 1))
            .collect();
        for request in &requests {
            assert!(
                lane.submit(request.clone()) == SubmitOutcome::Started,
                "active slot must start"
            );
        }
        let mut active_calls = Vec::new();
        for _ in 0..MAX_NAMED_GO_POLL_RESERVATIONS {
            active_calls.push(drive_until_call(&mut lane, &mut calls).await);
        }
        // Передаём все вызовы в будущее: слот остаётся занят до готовности и отправки ответа.
        for call in active_calls {
            send_success(call, utc("2026-12-17T12:00:00Z"), simple_usage());
        }
        wait_ready(&mut lane).await;
        let later_request = request_for("slot-late", 99);
        assert!(
            lane.submit(later_request.clone()) == SubmitOutcome::BusyDropped,
            "capacity full of reserved replies must reject later attempt without stealing"
        );
        assert!(
            starter.started.load(Ordering::SeqCst) == MAX_NAMED_GO_POLL_RESERVATIONS,
            "rejected later attempt must not start poller work"
        );
        let mut attempts = Vec::new();
        for _ in 0..MAX_NAMED_GO_POLL_RESERVATIONS {
            let result = take_result(&mut lane);
            assert!(
                valid_go_usage_poll_result(&result),
                "reserved reply must be valid"
            );
            attempts.push(result.attempt);
        }
        attempts.sort_unstable();
        let expected_attempts: Vec<u64> = (1..=MAX_NAMED_GO_POLL_RESERVATIONS as u64).collect();
        assert!(
            attempts == expected_attempts,
            "later attempt must not steal or displace reserved replies"
        );
        assert!(lane.take_reply().is_none(), "no extra reply may exist");
        assert!(
            lane.submit(later_request.clone()) == SubmitOutcome::Started,
            "capacity released after taking replies must accept later attempt"
        );
        let call = drive_until_call(&mut lane, &mut calls).await;
        assert!(
            call.request == worker_request_for(&later_request),
            "later attempt must reach exchange after capacity frees"
        );
        send_success(call, utc("2026-12-17T12:00:00Z"), simple_usage());
        wait_ready(&mut lane).await;
        let result = take_result(&mut lane);
        assert!(
            valid_go_usage_poll_result(&result),
            "later result must be valid"
        );
        assert_correlation(&result, &later_request);
    }

    #[tokio::test]
    async fn success_preserves_three_windows_fractional_resets_zero_and_status() {
        let (starter, mut calls) = test_starter();
        let mut lane = NamedGoPollLane::new(
            connection_id(),
            restore_generation(),
            true,
            Arc::clone(&starter),
        );
        let request = request_for(ACCOUNT, ATTEMPT);
        assert!(
            lane.submit(request.clone()) == SubmitOutcome::Started,
            "poll must start"
        );
        let fetched_at = utc("2026-12-17T12:00:05.678Z");
        let rolling_reset = utc("2026-12-17T17:00:00.123456789Z");
        let weekly_reset = utc("2026-12-21T00:00:00.987654321Z");
        let monthly_reset = utc("2027-01-01T00:00:00.000000001Z");
        let usage = GoUsage {
            rolling: WindowUsage {
                status: WindowStatus::Ok,
                percent: 0,
                resets_at: rolling_reset,
            },
            weekly: WindowUsage {
                status: WindowStatus::RateLimited,
                percent: 99,
                resets_at: weekly_reset,
            },
            monthly: WindowUsage {
                status: WindowStatus::Ok,
                percent: 100,
                resets_at: monthly_reset,
            },
        };
        let call = drive_until_call(&mut lane, &mut calls).await;
        send_success(call, fetched_at, usage);
        wait_ready(&mut lane).await;
        let result = take_result(&mut lane);
        assert!(
            valid_go_usage_poll_result(&result),
            "rich success must validate"
        );
        assert_correlation(&result, &request);
        let Some(success) = result.success.as_ref() else {
            panic!("success outcome required");
        };
        assert!(result.failure.is_none(), "success must not carry failure");
        assert!(
            success.fetched_at_ms == fetched_at.timestamp_millis() as u64,
            "worker fetched_at must convert to epoch milliseconds"
        );
        let Some(rolling) = success.rolling.as_ref() else {
            panic!("rolling window required");
        };
        let Some(weekly) = success.weekly.as_ref() else {
            panic!("weekly window required");
        };
        let Some(monthly) = success.monthly.as_ref() else {
            panic!("monthly window required");
        };
        assert!(
            rolling.status == GoUsageWindowStatus::Ok as i32
                && rolling.percent == Some(0)
                && rolling.resets_at_seconds == rolling_reset.timestamp() as u64
                && rolling.resets_at_nanos == rolling_reset.timestamp_subsec_nanos(),
            "rolling window must preserve zero percent, status and fractional reset"
        );
        assert!(
            weekly.status == GoUsageWindowStatus::RateLimited as i32
                && weekly.percent == Some(99)
                && weekly.resets_at_seconds == weekly_reset.timestamp() as u64
                && weekly.resets_at_nanos == weekly_reset.timestamp_subsec_nanos(),
            "weekly window must preserve rate-limited status and fractional reset"
        );
        assert!(
            monthly.status == GoUsageWindowStatus::Ok as i32
                && monthly.percent == Some(100)
                && monthly.resets_at_seconds == monthly_reset.timestamp() as u64
                && monthly.resets_at_nanos == monthly_reset.timestamp_subsec_nanos(),
            "monthly window must preserve 100 percent and fractional reset"
        );
    }

    #[tokio::test]
    async fn typed_failures_convert_to_stable_generated_codes() {
        let cases = [
            (
                PollFailure::Unavailable,
                GoUsagePollFailureCode::Unavailable,
            ),
            (PollFailure::Busy, GoUsagePollFailureCode::Busy),
            (PollFailure::Duplicate, GoUsagePollFailureCode::Duplicate),
            (
                PollFailure::Profile(GoProfileError::AccountInvalid),
                GoUsagePollFailureCode::AccountInvalid,
            ),
            (
                PollFailure::Profile(GoProfileError::NotFound),
                GoUsagePollFailureCode::ProfileNotFound,
            ),
            (
                PollFailure::Profile(GoProfileError::RevisionStale),
                GoUsagePollFailureCode::RevisionStale,
            ),
            (
                PollFailure::Profile(GoProfileError::SourceMissing),
                GoUsagePollFailureCode::SourceMissing,
            ),
            (
                PollFailure::Profile(GoProfileError::SourceChanged),
                GoUsagePollFailureCode::SourceChanged,
            ),
            (
                PollFailure::Profile(GoProfileError::SourceLinked),
                GoUsagePollFailureCode::SourceLinked,
            ),
            (
                PollFailure::Profile(GoProfileError::SourceOverpermissive),
                GoUsagePollFailureCode::SourceOverpermissive,
            ),
            (
                PollFailure::Profile(GoProfileError::StateInvalid),
                GoUsagePollFailureCode::StateInvalid,
            ),
            (
                PollFailure::Profile(GoProfileError::KeyInvalid),
                GoUsagePollFailureCode::InvalidKey,
            ),
            (
                PollFailure::Profile(GoProfileError::RotationBusy),
                GoUsagePollFailureCode::Busy,
            ),
            (
                PollFailure::Usage(UsageError::InvalidKey),
                GoUsagePollFailureCode::InvalidKey,
            ),
            (
                PollFailure::Usage(UsageError::Unauthorized),
                GoUsagePollFailureCode::Unauthorized,
            ),
            (
                PollFailure::Usage(UsageError::AccessNotConfirmed),
                GoUsagePollFailureCode::AccessNotConfirmed,
            ),
            (
                PollFailure::Usage(UsageError::RateLimited { retry_after: None }),
                GoUsagePollFailureCode::RateLimited,
            ),
            (
                PollFailure::Usage(UsageError::Redirect),
                GoUsagePollFailureCode::Redirect,
            ),
            (
                PollFailure::Usage(UsageError::ServerError {
                    status: 503,
                    retry_after: None,
                }),
                GoUsagePollFailureCode::ServerError,
            ),
            (
                PollFailure::Usage(UsageError::Network),
                GoUsagePollFailureCode::Network,
            ),
            (
                PollFailure::Usage(UsageError::Timeout),
                GoUsagePollFailureCode::Timeout,
            ),
            (
                PollFailure::Usage(UsageError::ResponseTooLarge),
                GoUsagePollFailureCode::ResponseTooLarge,
            ),
            (
                PollFailure::Usage(UsageError::InvalidResponse(ResponseError::MalformedJson)),
                GoUsagePollFailureCode::InvalidResponse,
            ),
            (
                PollFailure::Usage(UsageError::UnexpectedStatus(204)),
                GoUsagePollFailureCode::UnexpectedStatus,
            ),
        ];
        let (starter, mut calls) = test_starter();
        let mut lane = NamedGoPollLane::new(
            connection_id(),
            restore_generation(),
            true,
            Arc::clone(&starter),
        );
        for (index, (failure, expected_code)) in cases.into_iter().enumerate() {
            let request = request_for(&format!("fail-{index}"), index as u64 + 1);
            assert!(
                lane.submit(request.clone()) == SubmitOutcome::Started,
                "failure poll must start"
            );
            let call = drive_until_call(&mut lane, &mut calls).await;
            assert!(
                call.request == worker_request_for(&request),
                "failure request must reach exchange"
            );
            send_failure(call, failure);
            wait_ready(&mut lane).await;
            let result = take_result(&mut lane);
            assert!(
                valid_go_usage_poll_result(&result),
                "typed failure must validate"
            );
            assert_correlation(&result, &request);
            let Some(failure) = result.failure.as_ref() else {
                panic!("failure outcome required");
            };
            assert!(result.success.is_none(), "failure must not carry success");
            assert!(
                failure.code == expected_code as i32,
                "failure code must map to stable generated enum"
            );
            assert!(
                failure.retry_after_seconds.is_none(),
                "failure without retry must not invent retry information"
            );
        }
    }

    #[tokio::test]
    async fn parallel_pairs_never_replace_legacy_limits_report_or_each_other() {
        let (starter, mut calls) = test_starter();
        let mut lane = NamedGoPollLane::new(
            connection_id(),
            restore_generation(),
            true,
            Arc::clone(&starter),
        );
        let first = request_for("pair-a", 20);
        let second = request_for("pair-b", 21);
        let legacy_limits = Some(ControlUp {
            msg: Some(control_up::Msg::LimitsReport(LimitsReport::default())),
        });
        assert!(
            lane.submit(first.clone()) == SubmitOutcome::Started,
            "first pair must start"
        );
        let call_first = drive_until_call(&mut lane, &mut calls).await;
        assert!(
            call_first.request == worker_request_for(&first),
            "first pair must reach exchange"
        );
        assert!(
            lane.submit(second.clone()) == SubmitOutcome::Started,
            "second pair must start"
        );
        let call_second = drive_until_call(&mut lane, &mut calls).await;
        assert!(
            call_second.request == worker_request_for(&second),
            "second pair must reach exchange"
        );
        send_failure(call_second, PollFailure::Usage(UsageError::Unauthorized));
        wait_ready(&mut lane).await;
        let second_result = take_result(&mut lane);
        assert!(
            valid_go_usage_poll_result(&second_result),
            "second pair failure must validate"
        );
        assert_correlation(&second_result, &second);
        assert!(
            lane.take_reply().is_none(),
            "first pair must not produce reply before completion"
        );
        assert!(
            matches!(
                legacy_limits
                    .as_ref()
                    .and_then(|message| message.msg.as_ref()),
                Some(control_up::Msg::LimitsReport(_))
            ),
            "named result lane must not replace legacy LimitsReport slot"
        );
        send_success(call_first, utc("2026-12-17T12:00:00Z"), simple_usage());
        wait_ready(&mut lane).await;
        let first_result = take_result(&mut lane);
        assert!(
            valid_go_usage_poll_result(&first_result),
            "first pair success must validate"
        );
        assert_correlation(&first_result, &first);
    }

    #[tokio::test]
    async fn actual_worker_poller_failure_reaches_generated_result_without_network() {
        let (_parent, store) = private_store();
        let poller = GoUsagePoller::new(GoProfiles::new(store)).expect("worker poller");
        let mut lane = NamedGoPollLane::new(
            connection_id(),
            restore_generation(),
            true,
            Arc::new(poller),
        );
        let request = request_for(ACCOUNT, ATTEMPT);
        assert!(
            valid_go_usage_poll(&request),
            "actual poller control request must be structurally valid"
        );
        assert!(
            lane.submit(request.clone()) == SubmitOutcome::Started,
            "actual poller lane must start the request"
        );
        wait_ready(&mut lane).await;
        let result = take_result(&mut lane);
        assert!(
            valid_go_usage_poll_result(&result),
            "actual poller failure must convert to valid generated result"
        );
        assert_correlation(&result, &request);
        let Some(failure) = result.failure.as_ref() else {
            panic!("missing registry must produce typed failure");
        };
        assert!(
            result.success.is_none(),
            "missing registry must not fabricate success"
        );
        assert!(
            failure.code == GoUsagePollFailureCode::ProfileNotFound as i32,
            "missing registry must map to ProfileNotFound"
        );
        assert!(
            failure.retry_after_seconds.is_none(),
            "missing registry must not invent retry information"
        );
    }

    #[tokio::test]
    async fn named_and_legacy_limits_alternate_without_replacement() {
        let (starter, mut calls) = test_starter();
        let mut lane = NamedGoPollLane::new(
            connection_id(),
            restore_generation(),
            true,
            Arc::clone(&starter),
        );
        let first = request_for("fair-a", 1);
        let second = request_for("fair-b", 2);
        assert!(
            lane.submit(first.clone()) == SubmitOutcome::Started,
            "first starts"
        );
        let call_first = drive_until_call(&mut lane, &mut calls).await;
        assert!(
            lane.submit(second.clone()) == SubmitOutcome::Started,
            "second starts"
        );
        let call_second = drive_until_call(&mut lane, &mut calls).await;
        send_success(call_first, utc("2026-12-17T12:00:00Z"), simple_usage());
        send_success(call_second, utc("2026-12-17T12:00:00Z"), simple_usage());
        wait_ready(&mut lane).await;
        let mut legacy_limits = Some(ControlUp {
            msg: Some(control_up::Msg::LimitsReport(LimitsReport::default())),
        });
        let mut prefer_legacy = false;
        let first = take_named_or_legacy(&mut lane, &mut legacy_limits, &mut prefer_legacy)
            .expect("first ready message");
        assert!(
            matches!(first.msg, Some(control_up::Msg::GoUsagePollResult(_))),
            "named reply goes first when alternating"
        );
        assert!(
            legacy_limits.is_some(),
            "named send must not replace legacy LimitsReport slot"
        );
        let second = take_named_or_legacy(&mut lane, &mut legacy_limits, &mut prefer_legacy)
            .expect("legacy ready next");
        assert!(
            matches!(second.msg, Some(control_up::Msg::LimitsReport(_))),
            "legacy LimitsReport gets its turn next"
        );
        assert!(legacy_limits.is_none(), "legacy limits consumed");
        let third = take_named_or_legacy(&mut lane, &mut legacy_limits, &mut prefer_legacy)
            .expect("remaining named reply");
        assert!(
            matches!(third.msg, Some(control_up::Msg::GoUsagePollResult(_))),
            "remaining named reply preserved"
        );
        assert!(
            take_named_or_legacy(&mut lane, &mut legacy_limits, &mut prefer_legacy).is_none(),
            "no extra reply"
        );
        let mut only_legacy = Some(ControlUp {
            msg: Some(control_up::Msg::LimitsReport(LimitsReport::default())),
        });
        let legacy = take_named_or_legacy(&mut lane, &mut only_legacy, &mut prefer_legacy)
            .expect("legacy alone must be sent");
        assert!(matches!(legacy.msg, Some(control_up::Msg::LimitsReport(_))));
    }

    #[tokio::test]
    async fn ready_reply_keeps_polling_active_futures_without_busy_loop_or_reordering() {
        let (starter, mut calls) = test_starter();
        let mut lane = NamedGoPollLane::new(
            connection_id(),
            restore_generation(),
            true,
            Arc::clone(&starter),
        );
        let first = request_for("active-a", 31);
        let second = request_for("active-b", 32);
        assert!(
            lane.submit(first.clone()) == SubmitOutcome::Started,
            "first active poll must start"
        );
        let call_first = drive_until_call(&mut lane, &mut calls).await;
        assert!(
            lane.submit(second.clone()) == SubmitOutcome::Started,
            "second active poll must start"
        );
        let call_second = drive_until_call(&mut lane, &mut calls).await;
        send_success(call_first, utc("2026-12-17T12:00:00Z"), simple_usage());
        wait_ready(&mut lane).await;
        assert_eq!(
            starter.finished.load(Ordering::SeqCst),
            1,
            "first future must finish while its reply waits to be sent"
        );
        assert!(
            lane.needs_poll(),
            "lane must keep polling active futures while a reply waits"
        );
        let mut pending_progress = Box::pin(lane.wait_progress());
        assert!(
            matches!(poll_once(pending_progress.as_mut()), Poll::Pending),
            "ready queue alone must not turn wait_progress into an immediate busy loop"
        );
        drop(pending_progress);

        send_failure(call_second, PollFailure::Usage(UsageError::Unauthorized));
        let mut second_progress = Box::pin(lane.wait_progress());
        assert!(
            matches!(poll_once(second_progress.as_mut()), Poll::Ready(true)),
            "second active future completion must be reported as new progress"
        );
        drop(second_progress);
        assert_eq!(
            starter.finished.load(Ordering::SeqCst),
            2,
            "second future must finish while the first reply still waits"
        );
        let mut idle_progress = Box::pin(lane.wait_progress());
        assert!(
            matches!(poll_once(idle_progress.as_mut()), Poll::Ready(false)),
            "wait_progress must return false when no active futures remain"
        );
        drop(idle_progress);
        assert!(
            !lane.has_active(),
            "second future must not remain active after completion"
        );

        let first_result = take_result(&mut lane);
        assert_correlation(&first_result, &first);
        let second_result = take_result(&mut lane);
        assert_correlation(&second_result, &second);
        let Some(failure) = second_result.failure.as_ref() else {
            panic!("second answer must carry typed failure");
        };
        assert!(
            failure.code == GoUsagePollFailureCode::Unauthorized as i32,
            "second answer must preserve its typed failure"
        );
        assert!(
            lane.take_reply().is_none(),
            "only the two correlated answers may be queued"
        );
        assert!(
            !lane.needs_poll(),
            "no active futures remain after both replies"
        );
    }

    #[tokio::test]
    async fn settled_attempt_replay_is_dropped_and_does_not_steal_next_attempt() {
        let (starter, mut calls) = test_starter();
        let mut lane = NamedGoPollLane::new(
            connection_id(),
            restore_generation(),
            true,
            Arc::clone(&starter),
        );
        let original = request_for(ACCOUNT, ATTEMPT);
        assert!(
            lane.submit(original.clone()) == SubmitOutcome::Started,
            "first attempt must start"
        );
        let call = drive_until_call(&mut lane, &mut calls).await;
        send_failure(
            call,
            PollFailure::Profile(GoProfileError::SourceOverpermissive),
        );
        wait_ready(&mut lane).await;
        let result = take_result(&mut lane);
        assert_correlation(&result, &original);
        assert_eq!(
            result.failure.as_ref().map(|failure| failure.code()),
            Some(GoUsagePollFailureCode::SourceOverpermissive)
        );

        assert!(
            lane.submit(original.clone()) == SubmitOutcome::DuplicateDropped,
            "settled attempt replay must be dropped instead of entering resolution again"
        );
        assert_eq!(
            starter.started.load(Ordering::SeqCst),
            1,
            "settled replay must not start poller work"
        );
        assert!(
            calls.try_recv().is_err(),
            "settled replay must not reach the exchange"
        );
        assert!(
            lane.take_reply().is_none(),
            "settled replay must not enqueue another answer"
        );

        let next = request_for(ACCOUNT, ATTEMPT + 1);
        assert!(
            lane.submit(next.clone()) == SubmitOutcome::Started,
            "fresh attempt must not be displaced by the settled replay"
        );
        let call = drive_until_call(&mut lane, &mut calls).await;
        assert_eq!(
            call.request,
            worker_request_for(&next),
            "fresh attempt must reach the exchange under its own pins"
        );
        send_failure(call, PollFailure::Profile(GoProfileError::RevisionStale));
        wait_ready(&mut lane).await;
        let result = take_result(&mut lane);
        assert_correlation(&result, &next);
        assert_eq!(
            result.failure.as_ref().map(|failure| failure.code()),
            Some(GoUsagePollFailureCode::RevisionStale)
        );
    }

    #[tokio::test]
    async fn busy_dropped_attempt_is_not_settled_and_new_connection_starts_same_attempt() {
        let (starter, mut calls) = test_starter();
        let mut lane = NamedGoPollLane::new(
            connection_id(),
            restore_generation(),
            true,
            Arc::clone(&starter),
        );
        let mut active_calls = Vec::new();
        for index in 0..MAX_NAMED_GO_POLL_RESERVATIONS {
            let request = request_for(&format!("busy-{index}"), index as u64 + 1);
            assert!(lane.submit(request) == SubmitOutcome::Started);
            active_calls.push(drive_until_call(&mut lane, &mut calls).await);
        }
        let late = request_for("busy-late", 9);
        assert!(
            lane.submit(late.clone()) == SubmitOutcome::BusyDropped,
            "capacity must reject the later attempt"
        );
        for call in active_calls {
            send_success(call, utc("2026-12-17T12:00:00Z"), simple_usage());
        }
        wait_ready(&mut lane).await;
        for _ in 0..MAX_NAMED_GO_POLL_RESERVATIONS {
            let _ = take_result(&mut lane);
        }
        assert!(
            lane.submit(late.clone()) == SubmitOutcome::Started,
            "busy-dropped attempt must not be recorded as settled"
        );
        let call = drive_until_call(&mut lane, &mut calls).await;
        assert_eq!(call.request, worker_request_for(&late));
        send_success(call, utc("2026-12-17T12:00:00Z"), simple_usage());
        wait_ready(&mut lane).await;
        let result = take_result(&mut lane);
        assert_correlation(&result, &late);

        let mut fresh = NamedGoPollLane::new(
            Uuid::parse_str(FRESH_CONNECTION_ID).expect("fresh connection UUID"),
            restore_generation(),
            true,
            Arc::clone(&starter),
        );
        let mut replayed = late.clone();
        replayed.connection_id = FRESH_CONNECTION_ID.into();
        assert!(
            fresh.submit(replayed.clone()) == SubmitOutcome::Started,
            "settled state must stay scoped to the connection"
        );
        let call = drive_until_call(&mut fresh, &mut calls).await;
        assert_eq!(call.request, worker_request_for(&replayed));
    }

    #[tokio::test]
    async fn same_account_different_attempt_preserves_ready_order_and_drops_duplicate() {
        let (starter, mut calls) = test_starter();
        let mut lane = NamedGoPollLane::new(
            connection_id(),
            restore_generation(),
            true,
            Arc::clone(&starter),
        );
        let first = request_for("same-account", 40);
        let second = request_for("same-account", 41);
        assert!(
            lane.submit(first.clone()) == SubmitOutcome::Started,
            "first attempt must start"
        );
        let call_first = drive_until_call(&mut lane, &mut calls).await;
        assert!(
            lane.submit(first.clone()) == SubmitOutcome::DuplicateDropped,
            "same-account same-attempt duplicate must be dropped"
        );
        assert!(
            lane.submit(second.clone()) == SubmitOutcome::Started,
            "next attempt of the same account must start in another slot"
        );
        let call_second = drive_until_call(&mut lane, &mut calls).await;
        send_success(call_first, utc("2026-12-17T12:00:00Z"), simple_usage());
        wait_ready(&mut lane).await;
        send_failure(call_second, PollFailure::Duplicate);
        let mut progress = Box::pin(lane.wait_progress());
        assert!(
            matches!(poll_once(progress.as_mut()), Poll::Ready(true)),
            "second same-account attempt completion must be driven while first waits"
        );
        drop(progress);
        let first_result = take_result(&mut lane);
        assert_correlation(&first_result, &first);
        assert!(first_result.success.is_some(), "first answer stays intact");
        let second_result = take_result(&mut lane);
        assert_correlation(&second_result, &second);
        let Some(failure) = second_result.failure.as_ref() else {
            panic!("duplicate same-account attempt must carry typed failure");
        };
        assert!(
            failure.code == GoUsagePollFailureCode::Duplicate as i32,
            "same-account duplicate outcome must stay typed"
        );
        assert!(
            lane.take_reply().is_none(),
            "dropped duplicate must not queue another answer"
        );
    }
}
