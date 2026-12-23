//! Именованный опрос лимитов OpenCode Go по запросу хаба.
//!
//! Хаб единственный планировщик: компонент не заводит таймеров, повторов и
//! CodexBar. Запрос привязывает пару, профиль, ревизию и попытку, а ключ
//! читается только из проверенной версии локального реестра под разделяемой
//! арендой. Ответ несёт ту же корреляцию и цельную тройку окон с временем
//! получения на воркере; типизированный отказ не означает исчерпание квоты.

use std::{
    collections::HashSet,
    fmt,
    sync::{Arc, Mutex},
};

use canterlot_proto::limits::valid_account;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::go_usage::{GoUsage, GoUsageClient, UsageError, VerifiedKey};
use crate::go_profiles::{GoProfileError, GoProfiles, VerifiedGoProfile};

/// Предел одновременно идущих опросов разных пар; лишний запрос получает отказ
/// сразу, без очереди.
pub const MAX_IN_FLIGHT_POLLS: usize = 4;

type PollClock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Приватный шов обмена ключом с транспортом. В выпуске его единственная
/// реализация — фиксированный клиент [`GoUsageClient`]; подмена существует
/// только в тестах этого модуля.
#[async_trait::async_trait]
trait UsageExchange: Send + Sync {
    async fn exchange(&self, key: &str) -> Result<GoUsage, UsageError>;
}

struct PinnedUsageExchange {
    client: GoUsageClient,
}

#[async_trait::async_trait]
impl UsageExchange for PinnedUsageExchange {
    async fn exchange(&self, key: &str) -> Result<GoUsage, UsageError> {
        self.client.fetch(VerifiedKey::new(key)).await
    }
}

/// Запрос хаба на один именованный опрос. Личность машины и владельца сюда не
/// входит: её даёт прошедший проверку контекст соединения. Пустая учётная запись
/// не означает владельца.
#[derive(Clone, PartialEq, Eq)]
pub struct GoPollRequest {
    pub account: String,
    pub profile_id: String,
    pub binding_revision: String,
    pub attempt: u64,
    pub restore_generation: Uuid,
    pub connection_id: Uuid,
}

impl fmt::Debug for GoPollRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoPollRequest")
            .field("attempt", &self.attempt)
            .field("restore_generation", &self.restore_generation)
            .field("connection_id", &self.connection_id)
            .finish_non_exhaustive()
    }
}

/// Ответ с точной корреляцией исходного запроса.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoPollReply {
    pub correlation: GoPollRequest,
    pub outcome: GoPollOutcome,
}

/// Цельный исход одной попытки. Успех несёт все три окна и время получения на
/// воркере одной величиной, без отдельной выдуманной метки провайдера.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GoPollOutcome {
    Success {
        fetched_at: DateTime<Utc>,
        usage: GoUsage,
    },
    Failure(PollFailure),
}

/// Безопасные типизированные отказы попытки. Ни один вариант не означает
/// исчерпание лимита подписки.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollFailure {
    Unavailable,
    Busy,
    Duplicate,
    Profile(GoProfileError),
    Usage(UsageError),
}

impl fmt::Display for PollFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("go poll unavailable"),
            Self::Busy => f.write_str("go poll busy"),
            Self::Duplicate => f.write_str("go poll duplicate"),
            Self::Profile(error) => write!(f, "go poll profile {}", error.code()),
            Self::Usage(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for PollFailure {}

type PairKey = String;

#[derive(Default)]
struct PollSlots {
    active_pairs: HashSet<PairKey>,
}

struct PollSlot {
    slots: Arc<Mutex<PollSlots>>,
    pair: Option<PairKey>,
}

impl PollSlot {
    fn acquire(slots: &Arc<Mutex<PollSlots>>, pair: PairKey) -> Result<Self, PollFailure> {
        let mut active = slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if active.active_pairs.contains(&pair) {
            return Err(PollFailure::Duplicate);
        }
        if active.active_pairs.len() >= MAX_IN_FLIGHT_POLLS {
            return Err(PollFailure::Busy);
        }
        active.active_pairs.insert(pair.clone());
        Ok(Self {
            slots: Arc::clone(slots),
            pair: Some(pair),
        })
    }
}

impl Drop for PollSlot {
    fn drop(&mut self) {
        if let Some(pair) = self.pair.take() {
            let mut active = self
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            active.active_pairs.remove(&pair);
        }
    }
}

fn canonical_pinned_uuid(value: &str) -> bool {
    value.len() == 36
        && Uuid::parse_str(value)
            .is_ok_and(|uuid| !uuid.is_nil() && uuid.hyphenated().to_string() == value)
}

fn validate_request(request: &GoPollRequest) -> Result<(), PollFailure> {
    if !valid_account(request.account.as_str()) {
        return Err(PollFailure::Profile(GoProfileError::AccountInvalid));
    }
    if !canonical_pinned_uuid(request.profile_id.as_str())
        || !canonical_pinned_uuid(request.binding_revision.as_str())
        || request.attempt == 0
        || request.restore_generation.is_nil()
        || request.connection_id.is_nil()
    {
        return Err(PollFailure::Profile(GoProfileError::StateInvalid));
    }
    Ok(())
}

/// Явная занятость неблокирующего замка реестра или профиля приходит как
/// `RotationBusy` только из опросного чтения; остальные ошибки остаются типизированными.
fn profile_poll_failure(error: GoProfileError) -> PollFailure {
    match error {
        GoProfileError::RotationBusy => PollFailure::Busy,
        error => PollFailure::Profile(error),
    }
}

fn acquire_pinned_key(
    profiles: &GoProfiles,
    account: &str,
    profile_id: &str,
    binding_revision: &str,
) -> Result<(VerifiedGoProfile, Vec<u8>), GoProfileError> {
    let profile = profiles.acquire_pinned_nonblocking(account, profile_id, binding_revision)?;
    let key = profile.read_key_bounded_nonblocking()?;
    Ok((profile, key))
}

fn failure_reply(request: GoPollRequest, failure: PollFailure) -> GoPollReply {
    GoPollReply {
        correlation: request,
        outcome: GoPollOutcome::Failure(failure),
    }
}

/// Компонент опроса одной машины. Аренда версии профиля живёт в будущем
/// конкретного вызова и освобождается при его завершении или отмене.
pub struct GoUsagePoller {
    profiles: GoProfiles,
    exchange: Arc<dyn UsageExchange>,
    clock: PollClock,
    slots: Arc<Mutex<PollSlots>>,
}

impl GoUsagePoller {
    pub fn new(profiles: GoProfiles) -> Result<Self, UsageError> {
        let client = GoUsageClient::new()?;
        Ok(Self {
            profiles,
            exchange: Arc::new(PinnedUsageExchange { client }),
            clock: Arc::new(Utc::now),
            slots: Arc::new(Mutex::new(PollSlots::default())),
        })
    }

    /// Один запрос хаба без собственного планировщика и повторов.
    pub async fn poll(&self, request: GoPollRequest) -> GoPollReply {
        if let Err(failure) = validate_request(&request) {
            return failure_reply(request, failure);
        }
        let pair = request.account.clone();
        let slot = match PollSlot::acquire(&self.slots, pair) {
            Ok(slot) => slot,
            Err(failure) => return failure_reply(request, failure),
        };
        let profiles = self.profiles.clone();
        let account = request.account.clone();
        let profile_id = request.profile_id.clone();
        let revision = request.binding_revision.clone();
        let acquired = tokio::task::spawn_blocking(move || {
            let result = acquire_pinned_key(&profiles, &account, &profile_id, &revision);
            (slot, result)
        })
        .await;
        let (slot, acquired) = match acquired {
            Ok(parts) => parts,
            Err(_) => return failure_reply(request, PollFailure::Unavailable),
        };
        let (profile, key_bytes) = match acquired {
            Ok(parts) => parts,
            Err(error) => return failure_reply(request, profile_poll_failure(error)),
        };
        let key = match std::str::from_utf8(&key_bytes) {
            Ok(key) => key,
            Err(_) => {
                return failure_reply(request, PollFailure::Profile(GoProfileError::KeyInvalid));
            }
        };
        let fetched = self.exchange.exchange(key).await;
        let received_at = fetched.as_ref().ok().map(|_| (self.clock)());
        let revalidation = tokio::task::spawn_blocking(move || {
            let checked = profile.read_key_bounded_nonblocking();
            (slot, checked)
        })
        .await;
        let (slot, checked) = match revalidation {
            Ok(parts) => parts,
            Err(_) => return failure_reply(request, PollFailure::Unavailable),
        };
        match checked {
            Ok(checked_key) => {
                if checked_key.as_slice() != key_bytes.as_slice() {
                    return failure_reply(
                        request,
                        PollFailure::Profile(GoProfileError::SourceChanged),
                    );
                }
            }
            Err(error) => return failure_reply(request, profile_poll_failure(error)),
        }
        let outcome = match fetched {
            Ok(usage) => {
                let Some(fetched_at) = received_at else {
                    return failure_reply(request, PollFailure::Unavailable);
                };
                GoPollOutcome::Success { fetched_at, usage }
            }
            Err(error) => GoPollOutcome::Failure(PollFailure::Usage(error)),
        };
        drop(slot);
        GoPollReply {
            correlation: request,
            outcome,
        }
    }
}

#[cfg(test)]
impl GoUsagePoller {
    fn with_test_exchange(
        profiles: GoProfiles,
        exchange: Arc<dyn UsageExchange>,
        clock: PollClock,
    ) -> Self {
        Self {
            profiles,
            exchange,
            clock,
            slots: Arc::new(Mutex::new(PollSlots::default())),
        }
    }
}

#[cfg(test)]
mod tests {
    mod local_execution_controls;
    use super::*;
    use crate::go_profiles::{GoProfileError, GoProfiles, PublicProfile};
    use crate::machine::go_usage::{GoUsage, UsageError, WindowStatus, WindowUsage};
    use chrono::{DateTime, Utc};
    use std::{
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tempfile::TempDir;
    use tokio::{
        sync::{mpsc, oneshot},
        task::JoinHandle,
    };
    use uuid::Uuid;

    const SHARED_A: &str = "account-a";
    const PI_ONLY_B: &str = "account-b";
    const KEY_A: &str = "SYNTHETIC-KEY-A-420";
    const KEY_B: &str = "SYNTHETIC-KEY-B-420";
    const KEY_A_ROTATED: &str = "SYNTHETIC-KEY-A-ROTATED-420";
    const KEY_B_ROTATED: &str = "SYNTHETIC-KEY-B-ROTATED-420";
    const KEY_A_CHANGED: &str = "SYNTHETIC-KEY-A-CHANGED-420";

    fn utc(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("fixed UTC timestamp")
            .with_timezone(&Utc)
    }

    fn clock_reading(state: Arc<Mutex<DateTime<Utc>>>) -> PollClock {
        Arc::new(move || *state.lock().expect("test clock lock"))
    }

    fn frozen_clock() -> PollClock {
        clock_reading(Arc::new(Mutex::new(utc("2026-12-17T12:00:00Z"))))
    }

    fn set_private_dir(path: &Path) {
        let mut permissions = std::fs::metadata(path)
            .expect("synthetic directory metadata")
            .permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(path, permissions).expect("set synthetic directory private mode");
    }

    fn registry() -> (TempDir, PathBuf, GoProfiles) {
        let parent = tempfile::tempdir().expect("synthetic registry parent tempdir");
        set_private_dir(parent.path());
        let store = parent.path().join("store");
        std::fs::create_dir(&store).expect("create synthetic store directory");
        set_private_dir(&store);
        let profiles = GoProfiles::new(store.clone());
        (parent, store, profiles)
    }

    fn create_profile(
        profiles: &GoProfiles,
        account: &str,
        harnesses: &[&str],
        key: &[u8],
    ) -> PublicProfile {
        let harnesses: Vec<String> = harnesses.iter().map(|name| (*name).to_owned()).collect();
        profiles
            .create(account, &harnesses, true, true, key)
            .expect("create synthetic profile")
    }

    fn correlation_uuid(high: u64, low: u64) -> Uuid {
        Uuid::from_u128((u128::from(high) << 64) | u128::from(low))
    }

    fn poll_request(
        profile: &PublicProfile,
        attempt: u64,
        restore_generation: Uuid,
        connection_id: Uuid,
    ) -> GoPollRequest {
        GoPollRequest {
            account: profile.account.clone(),
            profile_id: profile.profile_id.clone(),
            binding_revision: profile.binding_revision.clone(),
            attempt,
            restore_generation,
            connection_id,
        }
    }

    fn fixed_usage() -> GoUsage {
        GoUsage {
            rolling: WindowUsage {
                status: WindowStatus::RateLimited,
                percent: 99,
                resets_at: utc("2026-12-17T17:00:00Z"),
            },
            weekly: WindowUsage {
                status: WindowStatus::Ok,
                percent: 30,
                resets_at: utc("2026-12-21T00:00:00Z"),
            },
            monthly: WindowUsage {
                status: WindowStatus::Ok,
                percent: 100,
                resets_at: utc("2027-01-01T00:00:00Z"),
            },
        }
    }

    fn frozen_poller(profiles: GoProfiles, exchange: Arc<dyn UsageExchange>) -> GoUsagePoller {
        GoUsagePoller::with_test_exchange(profiles, exchange, frozen_clock())
    }

    type Respond = Box<dyn Fn(&str) -> Result<GoUsage, UsageError> + Send + Sync>;

    struct RecordingExchange {
        calls: Arc<Mutex<Vec<String>>>,
        respond: Respond,
    }

    #[async_trait::async_trait]
    impl UsageExchange for RecordingExchange {
        async fn exchange(&self, key: &str) -> Result<GoUsage, UsageError> {
            self.calls
                .lock()
                .expect("test calls lock")
                .push(key.to_owned());
            (self.respond)(key)
        }
    }

    fn recording_exchange<F>(respond: F) -> (Arc<dyn UsageExchange>, Arc<Mutex<Vec<String>>>)
    where
        F: Fn(&str) -> Result<GoUsage, UsageError> + Send + Sync + 'static,
    {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let exchange: Arc<dyn UsageExchange> = Arc::new(RecordingExchange {
            calls: Arc::clone(&calls),
            respond: Box::new(respond),
        });
        (exchange, calls)
    }

    struct ExchangeCall {
        key: String,
        reply: oneshot::Sender<Result<GoUsage, UsageError>>,
    }

    struct BlockingExchange {
        calls: mpsc::UnboundedSender<ExchangeCall>,
    }

    #[async_trait::async_trait]
    impl UsageExchange for BlockingExchange {
        async fn exchange(&self, key: &str) -> Result<GoUsage, UsageError> {
            let (reply, result) = oneshot::channel();
            if self
                .calls
                .send(ExchangeCall {
                    key: key.to_owned(),
                    reply,
                })
                .is_err()
            {
                return Err(UsageError::Unavailable);
            }
            result.await.unwrap_or(Err(UsageError::Unavailable))
        }
    }

    fn blocking_exchange() -> (
        Arc<dyn UsageExchange>,
        mpsc::UnboundedReceiver<ExchangeCall>,
    ) {
        let (calls, receiver) = mpsc::unbounded_channel();
        (Arc::new(BlockingExchange { calls }), receiver)
    }

    fn spawn_poll(poller: &Arc<GoUsagePoller>, request: GoPollRequest) -> JoinHandle<GoPollReply> {
        let poller = Arc::clone(poller);
        tokio::spawn(async move { poller.poll(request).await })
    }

    async fn wait_call(
        calls: &mut mpsc::UnboundedReceiver<ExchangeCall>,
        task: &mut JoinHandle<GoPollReply>,
    ) -> ExchangeCall {
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::select! {
                call = calls.recv() => call.expect("exchange channel closed"),
                joined = &mut *task => {
                    let reason = match joined {
                        Ok(_) => "returned a reply",
                        Err(_) => "join error",
                    };
                    panic!("poll finished before reaching transport: {reason}");
                }
            }
        })
        .await
        .expect("poll did not reach transport")
    }

    async fn await_reply(task: JoinHandle<GoPollReply>) -> GoPollReply {
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("poll did not finish")
            .expect("poll task")
    }

    fn lock_exclusive(path: &Path) -> std::fs::File {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .expect("open synthetic lock file");
        rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)
            .expect("lock synthetic lock file exclusively");
        file
    }

    fn registry_lock_path(store: &Path) -> PathBuf {
        store.join("go-profiles").join("registry.lock")
    }

    fn profile_lock_path(store: &Path, profile: &PublicProfile) -> PathBuf {
        store
            .join("go-profiles")
            .join("profiles")
            .join(&profile.profile_id)
            .join("lock")
    }

    async fn prompt_reply_under_lock(
        lock: std::fs::File,
        task: &mut JoinHandle<GoPollReply>,
    ) -> Option<GoPollReply> {
        match tokio::time::timeout(Duration::from_secs(2), &mut *task).await {
            Ok(joined) => {
                drop(lock);
                joined.ok()
            }
            Err(_) => {
                drop(lock);
                let _ = tokio::time::timeout(Duration::from_secs(5), &mut *task).await;
                None
            }
        }
    }

    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("test log lock")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Capture;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn verified_pinned_registry_read_returns_known_synthetic_key() {
        let (_parent, _store, profiles) = registry();
        let profile = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let acquired = profiles
            .acquire_pinned(
                &profile.account,
                &profile.profile_id,
                &profile.binding_revision,
            )
            .expect("pinned registry read must acquire known synthetic profile");
        assert!(
            acquired.account() == profile.account.as_str()
                && acquired.profile_id() == profile.profile_id.as_str()
                && acquired.binding_revision() == profile.binding_revision.as_str(),
            "pinned registry read must keep the known profile identity"
        );
        let bytes = acquired
            .read_key_bounded()
            .expect("pinned registry read must return known synthetic key");
        assert!(
            bytes.as_slice() == KEY_A.as_bytes(),
            "pinned registry read must return the known synthetic key bytes"
        );
        drop(acquired);
        let stale = profiles.acquire_pinned(
            &profile.account,
            &profile.profile_id,
            "synthetic-stale-revision",
        );
        assert!(
            matches!(stale, Err(GoProfileError::RevisionStale)),
            "pinned registry read must reject a stale binding revision"
        );
    }

    #[tokio::test]
    async fn success_reports_exact_correlation_triple_and_worker_fetched_at() {
        let (_parent, _store, profiles) = registry();
        let profile = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let start = utc("2026-12-17T12:00:00Z");
        let received = utc("2026-12-17T12:00:05Z");
        let clock_state = Arc::new(Mutex::new(start));
        let clock_for_exchange = Arc::clone(&clock_state);
        let usage = fixed_usage();
        let expected_usage = usage.clone();
        let (exchange, calls) = recording_exchange(move |key| {
            assert!(
                key == KEY_A,
                "exchange must receive the pinned synthetic key A"
            );
            *clock_for_exchange.lock().expect("test clock lock") = received;
            Ok(usage.clone())
        });
        let poller = GoUsagePoller::with_test_exchange(
            profiles,
            exchange,
            clock_reading(Arc::clone(&clock_state)),
        );
        let request = poll_request(
            &profile,
            41,
            correlation_uuid(0x4201, 1),
            correlation_uuid(0x5201, 1),
        );
        let reply = poller.poll(request.clone()).await;
        assert!(
            reply.correlation == request,
            "reply correlation must match the request"
        );
        assert_eq!(
            reply.outcome,
            GoPollOutcome::Success {
                fetched_at: received,
                usage: expected_usage,
            }
        );
        let keys = calls.lock().expect("test calls lock").clone();
        assert!(
            keys.len() == 1 && keys[0].as_str() == KEY_A,
            "exchange must receive the pinned synthetic key A once"
        );
    }

    #[tokio::test]
    async fn overlapping_shared_and_pi_only_polls_use_their_pinned_keys() {
        let (_parent, _store, profiles) = registry();
        let shared = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let pi_only = create_profile(&profiles, PI_ONLY_B, &["pi"], KEY_B.as_bytes());
        let (exchange, mut calls) = blocking_exchange();
        let poller = Arc::new(frozen_poller(profiles, exchange));
        let request_a = poll_request(
            &shared,
            3,
            correlation_uuid(0x4202, 1),
            correlation_uuid(0x5202, 1),
        );
        let request_b = poll_request(
            &pi_only,
            4,
            correlation_uuid(0x4203, 1),
            correlation_uuid(0x5203, 1),
        );
        let mut task_a = spawn_poll(&poller, request_a.clone());
        let mut task_b = spawn_poll(&poller, request_b.clone());

        let call_one = wait_call(&mut calls, &mut task_a).await;
        let call_two = wait_call(&mut calls, &mut task_b).await;
        let keys = [call_one.key.clone(), call_two.key.clone()];
        assert!(
            keys.iter().filter(|key| key.as_str() == KEY_A).count() == 1
                && keys.iter().filter(|key| key.as_str() == KEY_B).count() == 1,
            "overlapping polls must use pinned keys A and B"
        );

        call_one
            .reply
            .send(Ok(fixed_usage()))
            .expect("reply first call");
        call_two
            .reply
            .send(Ok(fixed_usage()))
            .expect("reply second call");
        let reply_a = await_reply(task_a).await;
        let reply_b = await_reply(task_b).await;
        assert!(
            reply_a.correlation == request_a,
            "reply correlation must match request A"
        );
        assert!(
            reply_b.correlation == request_b,
            "reply correlation must match request B"
        );
        assert!(matches!(reply_a.outcome, GoPollOutcome::Success { .. }));
        assert!(matches!(reply_b.outcome, GoPollOutcome::Success { .. }));
    }

    #[tokio::test]
    async fn stable_failures_keep_typed_states_including_401_403_429() {
        let (_parent, _store, profiles) = registry();
        let profile = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let cases = [
            UsageError::Unauthorized,
            UsageError::AccessNotConfirmed,
            UsageError::RateLimited { retry_after: None },
            UsageError::Timeout,
        ];
        for (index, error) in cases.into_iter().enumerate() {
            let (exchange, calls) = recording_exchange(move |_| Err(error));
            let poller = frozen_poller(profiles.clone(), exchange);
            let request = poll_request(
                &profile,
                20 + index as u64,
                correlation_uuid(0x4300 + index as u64, 1),
                correlation_uuid(0x5300 + index as u64, 1),
            );
            let reply = poller.poll(request.clone()).await;
            assert!(
                reply.correlation == request,
                "reply correlation must match the request"
            );
            assert_eq!(
                reply.outcome,
                GoPollOutcome::Failure(PollFailure::Usage(error))
            );
            let keys = calls.lock().expect("test calls lock").clone();
            assert!(
                keys.len() == 1 && keys[0].as_str() == KEY_A,
                "failure must use the pinned synthetic key A once"
            );
        }
    }

    #[tokio::test]
    async fn stale_version_after_rotation_is_rejected_before_network() {
        let (_parent, _store, profiles) = registry();
        let old = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let rotated = match profiles.rotate(
            SHARED_A,
            &old.binding_revision,
            true,
            true,
            true,
            KEY_A_ROTATED.as_bytes(),
        ) {
            Ok(profile) => profile,
            Err(error) => panic!("rotate synthetic profile: {error:?}"),
        };
        assert!(
            rotated.binding_revision != old.binding_revision,
            "rotation must change the binding revision"
        );
        let (exchange, calls) = recording_exchange(|_| Ok(fixed_usage()));
        let poller = frozen_poller(profiles, exchange);
        let request = poll_request(
            &old,
            7,
            correlation_uuid(0x4207, 1),
            correlation_uuid(0x5207, 1),
        );
        let reply = poller.poll(request.clone()).await;
        assert!(
            reply.correlation == request,
            "reply correlation must match the request"
        );
        assert_eq!(
            reply.outcome,
            GoPollOutcome::Failure(PollFailure::Profile(GoProfileError::RevisionStale))
        );
        assert!(calls.lock().expect("test calls lock").is_empty());
    }

    #[tokio::test]
    async fn empty_account_never_falls_back_to_owner() {
        let (_parent, _store, profiles) = registry();
        let profile = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let (exchange, calls) = recording_exchange(|_| Ok(fixed_usage()));
        let poller = frozen_poller(profiles, exchange);
        let mut request = poll_request(
            &profile,
            5,
            correlation_uuid(0x4205, 1),
            correlation_uuid(0x5205, 1),
        );
        request.account.clear();
        let reply = poller.poll(request.clone()).await;
        assert!(
            reply.correlation == request,
            "reply correlation must match the request"
        );
        assert_eq!(
            reply.outcome,
            GoPollOutcome::Failure(PollFailure::Profile(GoProfileError::AccountInvalid))
        );
        assert!(calls.lock().expect("test calls lock").is_empty());
    }

    #[tokio::test]
    async fn missing_source_is_rejected_before_network() {
        let (_parent, _store, profiles) = registry();
        let profile = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let key_path = {
            let acquired = profiles
                .acquire(SHARED_A)
                .expect("acquire synthetic profile");
            acquired.key_file().to_path_buf()
        };
        std::fs::remove_file(&key_path).expect("remove synthetic key file");
        let (exchange, calls) = recording_exchange(|_| Ok(fixed_usage()));
        let poller = frozen_poller(profiles, exchange);
        let request = poll_request(
            &profile,
            6,
            correlation_uuid(0x4206, 1),
            correlation_uuid(0x5206, 1),
        );
        let reply = poller.poll(request.clone()).await;
        assert!(
            reply.correlation == request,
            "reply correlation must match the request"
        );
        assert_eq!(
            reply.outcome,
            GoPollOutcome::Failure(PollFailure::Profile(GoProfileError::SourceMissing))
        );
        assert!(calls.lock().expect("test calls lock").is_empty());
    }

    #[tokio::test]
    async fn in_flight_poll_blocks_rotation_but_not_unrelated_registry_operations() {
        let (_parent, _store, profiles) = registry();
        let shared = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let pi_only = create_profile(&profiles, PI_ONLY_B, &["pi"], KEY_B.as_bytes());
        let (exchange, mut calls) = blocking_exchange();
        let poller = Arc::new(frozen_poller(profiles.clone(), exchange));
        let request = poll_request(
            &shared,
            8,
            correlation_uuid(0x4208, 1),
            correlation_uuid(0x5208, 1),
        );
        let mut task = spawn_poll(&poller, request.clone());
        let call = wait_call(&mut calls, &mut task).await;
        assert!(
            call.key.as_str() == KEY_A,
            "exchange must receive the pinned synthetic key A"
        );

        match profiles.rotate(
            SHARED_A,
            &shared.binding_revision,
            true,
            true,
            true,
            KEY_A_ROTATED.as_bytes(),
        ) {
            Err(GoProfileError::RotationBusy) => {}
            Err(error) => panic!("in-flight rotation must be busy, got {error:?}"),
            Ok(_) => panic!("in-flight rotation must be refused"),
        }
        let status = profiles.status().expect("status during in-flight poll");
        assert_eq!(status.profiles.len(), 2);
        match profiles.rotate(
            PI_ONLY_B,
            &pi_only.binding_revision,
            true,
            true,
            true,
            KEY_B_ROTATED.as_bytes(),
        ) {
            Ok(_) => {}
            Err(error) => panic!("unrelated rotation must proceed: {error:?}"),
        }

        call.reply
            .send(Ok(fixed_usage()))
            .expect("release active poll");
        let reply = await_reply(task).await;
        assert!(
            reply.correlation == request,
            "reply correlation must match the request"
        );
        assert!(matches!(reply.outcome, GoPollOutcome::Success { .. }));
    }

    #[tokio::test]
    async fn source_changed_midflight_is_not_reported_as_success() {
        let (_parent, _store, profiles) = registry();
        let profile = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let key_path = {
            let acquired = profiles
                .acquire(SHARED_A)
                .expect("acquire synthetic profile");
            acquired.key_file().to_path_buf()
        };
        let (exchange, mut calls) = blocking_exchange();
        let poller = Arc::new(frozen_poller(profiles, exchange));
        let request = poll_request(
            &profile,
            9,
            correlation_uuid(0x4209, 1),
            correlation_uuid(0x5209, 1),
        );
        let mut task = spawn_poll(&poller, request.clone());
        let call = wait_call(&mut calls, &mut task).await;
        assert!(
            call.key.as_str() == KEY_A,
            "exchange must receive the pinned synthetic key A"
        );

        let mut permissions = std::fs::metadata(&key_path)
            .expect("synthetic key metadata")
            .permissions();
        permissions.set_mode(0o600);
        std::fs::set_permissions(&key_path, permissions).expect("make synthetic key writable");
        std::fs::write(&key_path, KEY_A_CHANGED.as_bytes()).expect("change synthetic key");
        call.reply
            .send(Ok(fixed_usage()))
            .expect("release changed poll");
        let reply = await_reply(task).await;
        assert!(
            reply.correlation == request,
            "reply correlation must match the request"
        );
        assert_eq!(
            reply.outcome,
            GoPollOutcome::Failure(PollFailure::Profile(GoProfileError::SourceChanged))
        );
    }

    #[tokio::test]
    async fn cancelled_poll_releases_lease_for_rotation_and_new_poll() {
        let (_parent, _store, profiles) = registry();
        let profile = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let (exchange, mut calls) = blocking_exchange();
        let poller = Arc::new(frozen_poller(profiles.clone(), exchange));
        let request = poll_request(
            &profile,
            10,
            correlation_uuid(0x420a, 1),
            correlation_uuid(0x520a, 1),
        );
        let mut task = spawn_poll(&poller, request);
        let call = wait_call(&mut calls, &mut task).await;
        assert!(
            call.key.as_str() == KEY_A,
            "exchange must receive the pinned synthetic key A"
        );

        task.abort();
        let cancelled = tokio::time::timeout(Duration::from_secs(5), &mut task)
            .await
            .expect("cancelled poll must finish");
        let error = match cancelled {
            Err(error) => error,
            Ok(_) => panic!("aborted poll must not return a reply"),
        };
        assert!(error.is_cancelled());
        drop(call);

        let rotated = match profiles.rotate(
            SHARED_A,
            &profile.binding_revision,
            true,
            true,
            true,
            KEY_A_ROTATED.as_bytes(),
        ) {
            Ok(profile) => profile,
            Err(error) => panic!("rotation after cancelled poll failed: {error:?}"),
        };
        let request = poll_request(
            &rotated,
            11,
            correlation_uuid(0x420b, 1),
            correlation_uuid(0x520b, 1),
        );
        let mut task = spawn_poll(&poller, request.clone());
        let call = wait_call(&mut calls, &mut task).await;
        assert!(
            call.key.as_str() == KEY_A_ROTATED,
            "exchange must receive the rotated pinned synthetic key A"
        );
        call.reply
            .send(Ok(fixed_usage()))
            .expect("release new poll");
        let reply = await_reply(task).await;
        assert!(
            reply.correlation == request,
            "reply correlation must match the request"
        );
        assert!(matches!(reply.outcome, GoPollOutcome::Success { .. }));
    }

    #[tokio::test]
    async fn duplicate_request_is_refused_without_replacing_active_poll() {
        let (_parent, _store, profiles) = registry();
        let profile = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let (exchange, mut calls) = blocking_exchange();
        let poller = Arc::new(frozen_poller(profiles, exchange));
        let request = poll_request(
            &profile,
            12,
            correlation_uuid(0x420c, 1),
            correlation_uuid(0x520c, 1),
        );
        let mut task = spawn_poll(&poller, request.clone());
        let active = wait_call(&mut calls, &mut task).await;
        assert!(
            active.key.as_str() == KEY_A,
            "exchange must receive the pinned synthetic key A"
        );

        let duplicate_request = poll_request(
            &profile,
            13,
            correlation_uuid(0x420d, 1),
            correlation_uuid(0x520d, 1),
        );
        let duplicate = tokio::time::timeout(
            Duration::from_secs(2),
            poller.poll(duplicate_request.clone()),
        )
        .await
        .expect("duplicate poll must not block");
        assert!(
            duplicate.correlation == duplicate_request,
            "duplicate reply correlation must match the duplicate request"
        );
        assert_eq!(
            duplicate.outcome,
            GoPollOutcome::Failure(PollFailure::Duplicate)
        );
        assert!(
            calls.try_recv().is_err(),
            "duplicate must not reach transport"
        );
        active
            .reply
            .send(Ok(fixed_usage()))
            .expect("release active poll");
        let reply = await_reply(task).await;
        assert!(
            reply.correlation == request,
            "reply correlation must match the active request"
        );
        assert!(matches!(reply.outcome, GoPollOutcome::Success { .. }));
    }

    #[tokio::test]
    async fn over_capacity_pairs_are_refused_without_hurting_in_flight_polls() {
        let (_parent, _store, profiles) = registry();
        let mut requests = Vec::new();
        for index in 0..=MAX_IN_FLIGHT_POLLS {
            let account = format!("cap-pair-{index}");
            let key = format!("SYNTHETIC-CAP-KEY-{index}-420");
            let profile = create_profile(&profiles, &account, &["pi"], key.as_bytes());
            requests.push(poll_request(
                &profile,
                index as u64 + 1,
                correlation_uuid(0x4400 + index as u64, 1),
                correlation_uuid(0x5400 + index as u64, 1),
            ));
        }
        let (exchange, mut calls) = blocking_exchange();
        let poller = Arc::new(frozen_poller(profiles, exchange));
        let active_requests = requests[..MAX_IN_FLIGHT_POLLS].to_vec();
        let extra_request = requests[MAX_IN_FLIGHT_POLLS].clone();
        let mut tasks: Vec<JoinHandle<GoPollReply>> = active_requests
            .iter()
            .cloned()
            .map(|request| spawn_poll(&poller, request))
            .collect();
        let mut active_calls = Vec::new();
        for task in &mut tasks {
            active_calls.push(wait_call(&mut calls, task).await);
        }

        let extra =
            tokio::time::timeout(Duration::from_secs(2), poller.poll(extra_request.clone()))
                .await
                .expect("over-capacity poll must not block");
        assert!(
            extra.correlation == extra_request,
            "busy reply correlation must match the refused request"
        );
        assert_eq!(extra.outcome, GoPollOutcome::Failure(PollFailure::Busy));
        assert!(
            calls.try_recv().is_err(),
            "refused pair must not reach transport"
        );
        for call in active_calls {
            call.reply
                .send(Ok(fixed_usage()))
                .expect("release active poll");
        }
        for (task, request) in tasks.into_iter().zip(active_requests) {
            let reply = await_reply(task).await;
            assert!(
                reply.correlation == request,
                "active reply correlation must match its request"
            );
            assert!(matches!(reply.outcome, GoPollOutcome::Success { .. }));
        }
    }

    #[tokio::test]
    async fn malformed_or_mismatched_pins_fail_closed_before_transport() {
        let (_parent, _store, profiles) = registry();
        let profile = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let (exchange, calls) = recording_exchange(|_| Ok(fixed_usage()));
        let poller = frozen_poller(profiles, exchange);
        let base = poll_request(
            &profile,
            40,
            correlation_uuid(0x4215, 1),
            correlation_uuid(0x5215, 1),
        );
        let marker = "UNBOUNDED-PIN-MARKER-420";

        let mut invalid_profile = base.clone();
        invalid_profile.profile_id = "not-a-uuid".to_owned();
        let mut nil_profile = base.clone();
        nil_profile.profile_id = Uuid::nil().to_string();
        let mut invalid_revision = base.clone();
        invalid_revision.binding_revision = "not-a-uuid".to_owned();
        let mut nil_revision = base.clone();
        nil_revision.binding_revision = Uuid::nil().to_string();
        let mut zero_attempt = base.clone();
        zero_attempt.attempt = 0;
        let mut nil_restore = base.clone();
        nil_restore.restore_generation = Uuid::nil();
        let mut nil_connection = base.clone();
        nil_connection.connection_id = Uuid::nil();
        let mut oversized_profile = base.clone();
        oversized_profile.profile_id = marker.repeat(64);
        for request in [
            invalid_profile,
            nil_profile,
            invalid_revision,
            nil_revision,
            zero_attempt,
            nil_restore,
            nil_connection,
            oversized_profile,
        ] {
            let reply = poller.poll(request.clone()).await;
            assert!(
                reply.correlation == request,
                "malformed pin rejection must keep the request correlation"
            );
            assert_eq!(
                reply.outcome,
                GoPollOutcome::Failure(PollFailure::Profile(GoProfileError::StateInvalid))
            );
            let rendered = format!("{reply:?}");
            assert!(
                !rendered.contains(marker),
                "malformed pin debug output must not echo request strings"
            );
        }

        let mut invalid_account = base.clone();
        invalid_account.account = "UPPER".to_owned();
        let reply = poller.poll(invalid_account.clone()).await;
        assert!(
            reply.correlation == invalid_account,
            "invalid account rejection must keep the request correlation"
        );
        assert_eq!(
            reply.outcome,
            GoPollOutcome::Failure(PollFailure::Profile(GoProfileError::AccountInvalid))
        );

        let mut mismatched_profile = base;
        mismatched_profile.profile_id = correlation_uuid(0x9999, 1).to_string();
        let reply = poller.poll(mismatched_profile.clone()).await;
        assert!(
            reply.correlation == mismatched_profile,
            "mismatched pin rejection must keep the request correlation"
        );
        assert_eq!(
            reply.outcome,
            GoPollOutcome::Failure(PollFailure::Profile(GoProfileError::RevisionStale))
        );
        assert!(
            calls.lock().expect("test calls lock").is_empty(),
            "malformed or mismatched pins must not reach transport"
        );
    }

    #[tokio::test]
    async fn altered_source_on_401_and_403_is_not_reported_as_usage_failure() {
        let cases = [UsageError::Unauthorized, UsageError::AccessNotConfirmed];
        for (index, error) in cases.into_iter().enumerate() {
            let (_parent, _store, profiles) = registry();
            let profile =
                create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
            let key_path = {
                let acquired = profiles
                    .acquire(SHARED_A)
                    .expect("acquire synthetic profile");
                acquired.key_file().to_path_buf()
            };
            let (exchange, mut calls) = blocking_exchange();
            let poller = Arc::new(frozen_poller(profiles, exchange));
            let request = poll_request(
                &profile,
                50 + index as u64,
                correlation_uuid(0x4216 + index as u64, 1),
                correlation_uuid(0x5216 + index as u64, 1),
            );
            let mut task = spawn_poll(&poller, request.clone());
            let call = wait_call(&mut calls, &mut task).await;
            assert!(
                call.key.as_str() == KEY_A,
                "exchange must receive the pinned synthetic key A"
            );

            let mut permissions = std::fs::metadata(&key_path)
                .expect("synthetic key metadata")
                .permissions();
            permissions.set_mode(0o600);
            std::fs::set_permissions(&key_path, permissions).expect("make synthetic key writable");
            std::fs::write(&key_path, KEY_A_CHANGED.as_bytes()).expect("change synthetic key");
            call.reply.send(Err(error)).expect("release rejected poll");
            let reply = await_reply(task).await;
            assert!(
                reply.correlation == request,
                "altered source failure correlation must match the request"
            );
            assert_eq!(
                reply.outcome,
                GoPollOutcome::Failure(PollFailure::Profile(GoProfileError::SourceChanged))
            );
        }
    }

    #[tokio::test]
    async fn typed_failure_releases_pair_for_retry() {
        let (_parent, _store, profiles) = registry();
        let profile = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let poll_count = Arc::new(Mutex::new(0usize));
        let count_for_exchange = Arc::clone(&poll_count);
        let (exchange, calls) = recording_exchange(move |_| {
            let mut count = count_for_exchange.lock().expect("test count lock");
            *count += 1;
            if *count == 1 {
                Err(UsageError::Unauthorized)
            } else {
                Ok(fixed_usage())
            }
        });
        let poller = frozen_poller(profiles, exchange);
        let first = poll_request(
            &profile,
            30,
            correlation_uuid(0x4211, 1),
            correlation_uuid(0x5211, 1),
        );
        let first_reply = poller.poll(first.clone()).await;
        assert!(
            first_reply.correlation == first,
            "first failure correlation must match the request"
        );
        assert_eq!(
            first_reply.outcome,
            GoPollOutcome::Failure(PollFailure::Usage(UsageError::Unauthorized))
        );
        let second = poll_request(
            &profile,
            31,
            correlation_uuid(0x4212, 1),
            correlation_uuid(0x5212, 1),
        );
        let second_reply = poller.poll(second.clone()).await;
        assert!(
            second_reply.correlation == second,
            "retry correlation must match the request"
        );
        assert!(
            matches!(second_reply.outcome, GoPollOutcome::Success { .. }),
            "retry after typed failure must succeed"
        );
        let keys = calls.lock().expect("test calls lock").clone();
        assert!(
            keys.len() == 2 && keys.iter().all(|key| key.as_str() == KEY_A),
            "retry must reuse the pinned synthetic key A"
        );
    }

    #[tokio::test]
    async fn same_account_different_pins_is_duplicate_under_full_capacity() {
        let (_parent, _store, profiles) = registry();
        let mut profile_list = Vec::new();
        for index in 0..MAX_IN_FLIGHT_POLLS {
            let account = format!("slot-pair-{index}");
            let key = format!("SYNTHETIC-SLOT-KEY-{index}-420");
            profile_list.push(create_profile(&profiles, &account, &["pi"], key.as_bytes()));
        }
        let requests: Vec<GoPollRequest> = profile_list
            .iter()
            .enumerate()
            .map(|(index, profile)| {
                poll_request(
                    profile,
                    70 + index as u64,
                    correlation_uuid(0x4240 + index as u64, 1),
                    correlation_uuid(0x5240 + index as u64, 1),
                )
            })
            .collect();
        let (exchange, mut calls) = blocking_exchange();
        let poller = Arc::new(frozen_poller(profiles, exchange));
        let mut tasks: Vec<JoinHandle<GoPollReply>> = requests
            .iter()
            .cloned()
            .map(|request| spawn_poll(&poller, request))
            .collect();
        let mut active_calls = Vec::new();
        for task in &mut tasks {
            active_calls.push(wait_call(&mut calls, task).await);
        }
        let first_profile = &profile_list[0];
        let duplicate_request = GoPollRequest {
            account: first_profile.account.clone(),
            profile_id: correlation_uuid(0x9998, 1).to_string(),
            binding_revision: correlation_uuid(0x9999, 1).to_string(),
            attempt: 99,
            restore_generation: correlation_uuid(0x4299, 1),
            connection_id: correlation_uuid(0x5299, 1),
        };
        let duplicate_reply = tokio::time::timeout(
            Duration::from_secs(2),
            poller.poll(duplicate_request.clone()),
        )
        .await
        .expect("duplicate under pressure must not block");

        for call in active_calls {
            assert!(
                call.reply.send(Ok(fixed_usage())).is_ok(),
                "release active poll"
            );
        }
        for (task, request) in tasks.into_iter().zip(requests.iter().cloned()) {
            let reply = await_reply(task).await;
            assert!(
                reply.correlation == request,
                "active reply correlation must match its request"
            );
            assert!(
                matches!(reply.outcome, GoPollOutcome::Success { .. }),
                "active poll must succeed unchanged"
            );
        }
        assert!(
            duplicate_reply.correlation == duplicate_request,
            "duplicate reply correlation must match the request"
        );
        assert!(
            matches!(
                duplicate_reply.outcome,
                GoPollOutcome::Failure(PollFailure::Duplicate)
            ),
            "same account with different pins must be Duplicate under pressure"
        );

        let mismatched_reply = tokio::time::timeout(
            Duration::from_secs(2),
            poller.poll(duplicate_request.clone()),
        )
        .await
        .expect("mismatched pin outside contention must not block");
        assert!(
            mismatched_reply.correlation == duplicate_request,
            "mismatched pin reply correlation must match the request"
        );
        assert!(
            matches!(
                mismatched_reply.outcome,
                GoPollOutcome::Failure(PollFailure::Profile(GoProfileError::RevisionStale))
            ),
            "mismatched pins outside contention must be rejected as stale"
        );
        assert!(
            calls.try_recv().is_err(),
            "mismatched pins must not reach transport"
        );
    }

    #[tokio::test]
    async fn registry_lock_held_during_acquisition_fails_fast_busy() {
        let (_parent, store, profiles) = registry();
        let profile = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let (exchange, calls) = recording_exchange(|_| Ok(fixed_usage()));
        let poller = Arc::new(frozen_poller(profiles, exchange));
        let request = poll_request(
            &profile,
            71,
            correlation_uuid(0x4250, 1),
            correlation_uuid(0x5250, 1),
        );
        let lock = lock_exclusive(&registry_lock_path(&store));
        let mut task = spawn_poll(&poller, request.clone());
        let reply = prompt_reply_under_lock(lock, &mut task).await;
        let Some(reply) = reply else {
            panic!("held registry lock must return Busy promptly");
        };
        assert!(
            reply.correlation == request,
            "busy reply correlation must match the request"
        );
        assert!(
            matches!(reply.outcome, GoPollOutcome::Failure(PollFailure::Busy)),
            "held registry lock must return Busy"
        );
        assert!(
            calls.lock().expect("test calls lock").is_empty(),
            "busy poll must not reach transport"
        );
        let retry_request = poll_request(
            &profile,
            72,
            correlation_uuid(0x4251, 1),
            correlation_uuid(0x5251, 1),
        );
        let retry_reply =
            tokio::time::timeout(Duration::from_secs(5), poller.poll(retry_request.clone()))
                .await
                .expect("retry after contention must finish");
        assert!(
            retry_reply.correlation == retry_request,
            "retry correlation must match the request"
        );
        assert!(
            matches!(retry_reply.outcome, GoPollOutcome::Success { .. }),
            "retry after contention must succeed"
        );
        let keys = calls.lock().expect("test calls lock").clone();
        assert!(
            keys.len() == 1 && keys[0].as_str() == KEY_A,
            "retry must use the pinned synthetic key A once"
        );
    }

    #[tokio::test]
    async fn profile_lock_held_during_acquisition_fails_fast_busy() {
        let (_parent, store, profiles) = registry();
        let profile = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let (exchange, calls) = recording_exchange(|_| Ok(fixed_usage()));
        let poller = Arc::new(frozen_poller(profiles, exchange));
        let request = poll_request(
            &profile,
            73,
            correlation_uuid(0x4252, 1),
            correlation_uuid(0x5252, 1),
        );
        let lock = lock_exclusive(&profile_lock_path(&store, &profile));
        let mut task = spawn_poll(&poller, request.clone());
        let reply = prompt_reply_under_lock(lock, &mut task).await;
        let Some(reply) = reply else {
            panic!("held profile lock must return Busy promptly");
        };
        assert!(
            reply.correlation == request,
            "busy reply correlation must match the request"
        );
        assert!(
            matches!(reply.outcome, GoPollOutcome::Failure(PollFailure::Busy)),
            "held profile lock must return Busy"
        );
        assert!(
            calls.lock().expect("test calls lock").is_empty(),
            "busy poll must not reach transport"
        );
        let retry_request = poll_request(
            &profile,
            74,
            correlation_uuid(0x4253, 1),
            correlation_uuid(0x5253, 1),
        );
        let retry_reply =
            tokio::time::timeout(Duration::from_secs(5), poller.poll(retry_request.clone()))
                .await
                .expect("retry after contention must finish");
        assert!(
            retry_reply.correlation == retry_request,
            "retry correlation must match the request"
        );
        assert!(
            matches!(retry_reply.outcome, GoPollOutcome::Success { .. }),
            "retry after contention must succeed"
        );
        let keys = calls.lock().expect("test calls lock").clone();
        assert!(
            keys.len() == 1 && keys[0].as_str() == KEY_A,
            "retry must use the pinned synthetic key A once"
        );
    }

    async fn registry_lock_during_revalidation_returns_busy(released: Result<GoUsage, UsageError>) {
        let (_parent, store, profiles) = registry();
        let profile = create_profile(&profiles, SHARED_A, &["opencode", "pi"], KEY_A.as_bytes());
        let (exchange, mut calls) = blocking_exchange();
        let poller = Arc::new(frozen_poller(profiles, exchange));
        let request = poll_request(
            &profile,
            80,
            correlation_uuid(0x4260, 1),
            correlation_uuid(0x5260, 1),
        );
        let mut task = spawn_poll(&poller, request.clone());
        let call = wait_call(&mut calls, &mut task).await;
        assert!(
            call.key.as_str() == KEY_A,
            "exchange must receive the pinned synthetic key A"
        );
        let lock = lock_exclusive(&registry_lock_path(&store));
        assert!(
            call.reply.send(released).is_ok(),
            "release poll into revalidation"
        );
        let reply = prompt_reply_under_lock(lock, &mut task).await;
        let Some(reply) = reply else {
            panic!("held registry lock during revalidation must return Busy promptly");
        };
        assert!(
            reply.correlation == request,
            "busy revalidation reply correlation must match the request"
        );
        assert!(
            matches!(reply.outcome, GoPollOutcome::Failure(PollFailure::Busy)),
            "held registry lock during revalidation must return Busy"
        );
        assert!(
            calls.try_recv().is_err(),
            "busy revalidation must not reach transport again"
        );

        let retry_request = poll_request(
            &profile,
            81,
            correlation_uuid(0x4261, 1),
            correlation_uuid(0x5261, 1),
        );
        let mut retry_task = spawn_poll(&poller, retry_request.clone());
        let retry_call = wait_call(&mut calls, &mut retry_task).await;
        assert!(
            retry_call.key.as_str() == KEY_A,
            "retry exchange must receive the pinned synthetic key A"
        );
        assert!(
            retry_call.reply.send(Ok(fixed_usage())).is_ok(),
            "release retry poll"
        );
        let retry_reply = await_reply(retry_task).await;
        assert!(
            retry_reply.correlation == retry_request,
            "retry correlation must match the request"
        );
        assert!(
            matches!(retry_reply.outcome, GoPollOutcome::Success { .. }),
            "retry after revalidation contention must succeed"
        );
    }

    #[tokio::test]
    async fn registry_lock_held_during_revalidation_after_success_is_busy() {
        registry_lock_during_revalidation_returns_busy(Ok(fixed_usage())).await;
    }

    #[tokio::test]
    async fn registry_lock_held_during_revalidation_after_401_is_busy() {
        registry_lock_during_revalidation_returns_busy(Err(UsageError::Unauthorized)).await;
    }

    #[tokio::test]
    async fn failures_do_not_leak_secret_paths_or_diagnostics() {
        let (_parent, store, profiles) = registry();
        let key_marker = "SYNTHETIC-KEY-LEAK-420";
        let profile = create_profile(
            &profiles,
            SHARED_A,
            &["opencode", "pi"],
            key_marker.as_bytes(),
        );
        let (exchange, calls) = recording_exchange(|_| {
            Err(UsageError::ServerError {
                status: 500,
                retry_after: None,
            })
        });
        let poller = frozen_poller(profiles, exchange);
        let request = poll_request(
            &profile,
            14,
            correlation_uuid(0x420e, 1),
            correlation_uuid(0x520e, 1),
        );
        let output = Capture(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_target(false)
            .with_writer(output.clone())
            .finish();
        let reply = {
            let _guard = tracing::subscriber::set_default(subscriber);
            poller.poll(request.clone()).await
        };
        assert!(
            reply.correlation == request,
            "reply correlation must match the request"
        );
        assert_eq!(
            reply.outcome,
            GoPollOutcome::Failure(PollFailure::Usage(UsageError::ServerError {
                status: 500,
                retry_after: None,
            }))
        );
        let failure = match &reply.outcome {
            GoPollOutcome::Failure(failure) => failure,
            GoPollOutcome::Success { .. } => panic!("failure expected"),
        };
        let rendered = format!("{reply:?} {failure} {failure:?}");
        let log = String::from_utf8_lossy(&output.0.lock().expect("test log lock")).into_owned();
        let path_marker = store.to_string_lossy().into_owned();
        for marker in [key_marker, path_marker.as_str()] {
            assert!(
                !rendered.contains(marker),
                "rendered output leaked synthetic marker"
            );
            assert!(
                !log.contains(marker),
                "captured log leaked synthetic marker"
            );
        }
        let keys = calls.lock().expect("test calls lock").clone();
        assert!(
            keys.len() == 1 && keys[0].as_str() == key_marker,
            "failure must use the known synthetic key once"
        );
    }
}
