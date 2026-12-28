use canterlot_proto::worker::v1::{
    LimitAbsence, LimitObservation, ProviderCredential, ProviderCredits, ProviderPlan,
};
use std::{
    collections::HashMap,
    fmt,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;

use super::codexbar::CodexBarLimitsSource;
use crate::adapter::claude_code::catalog::plan_probe;
use crate::adapter::codex::{
    limits::{
        credits_from_read_response, observations_from_read_response, plan_from_read_response,
    },
    probe,
};
use crate::adapter::pi::{self, PiProbeError, usage::UsageWindow};
use crate::config::{CodexConfig, PiConfig};

const FIRST_TICK_MAX_DELAY: Duration = Duration::from_secs(60);
const CODEX_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// Не запускать второй probe, если он уже был в этом же опросе (окна через запасной источник).
const SAME_POLL_GAP: Duration = Duration::from_secs(1);

pub type HubLimitsAge = Arc<dyn Fn(&str) -> Option<Instant> + Send + Sync>;

/// Результат опроса: показания окон и окна, которых у провайдера нет.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LimitsFetch {
    pub observations: Vec<LimitObservation>,
    pub absent: Vec<LimitAbsence>,
    /// Конец входа провайдера, если источник его знает: у Claude его приносят сессии, не опрос.
    pub credentials: Vec<ProviderCredential>,
    /// Сбросы лимитов провайдера: их знает опрос Codex, сессии о них не сообщают.
    pub provider_credits: Vec<ProviderCredits>,
    /// Названия тарифов подписок, если источник их назвал.
    pub plans: Vec<ProviderPlan>,
}

const PLAN_MAX_CHARS: usize = 48;

/// Название тарифа, годное для отчёта. Значение с чем-то сверх букв, цифр, пробела и `+.-_()`
/// отбрасывается целиком, а не чистится: так в отчёт не попадёт почта или посторонний текст.
pub(crate) fn plan_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    let allowed = |c: char| c.is_alphabetic() || c.is_ascii_digit() || " +.-_()".contains(c);
    (!name.is_empty() && name.chars().count() <= PLAN_MAX_CHARS && name.chars().all(allowed))
        .then(|| name.to_owned())
}

/// Строка отчёта о тарифе; `name` уже прошло [`plan_name`].
pub(crate) fn provider_plan(provider: &str, name: String, observed_ms: u64) -> ProviderPlan {
    ProviderPlan {
        provider: provider.to_owned(),
        // Учётную запись ставит `stamp_report`, как и показаниям.
        account: String::new(),
        plan: name,
        observed_machine_ms: observed_ms,
    }
}

/// Проставляет каждому показанию, отчёту об отсутствии окна и названию тарифа учётную запись
/// харнесса провайдера из `worker.toml`. Хаб при приёме её не угадывает.
pub fn stamp_report(
    config: &crate::config::WorkerConfig,
    observations: &mut [LimitObservation],
    absent: &mut [LimitAbsence],
    plans: &mut [ProviderPlan],
) {
    for observation in observations {
        observation.account = config.account_for_provider(&observation.provider).into();
    }
    for absence in absent {
        absence.account = config.account_for_provider(&absence.provider).into();
    }
    for plan in plans {
        plan.account = config.account_for_provider(&plan.provider).into();
    }
}

#[async_trait::async_trait]
pub trait LimitsSource: Send + Sync {
    /// Запрос хаба (`PollLimits`, проверка пробуждения «кранча»).
    async fn poll(&self, provider: &str) -> Vec<LimitObservation>;
    /// Тик опроса без живых сессий; источник со своим интервалом простоя переопределяет его.
    async fn poll_idle(&self, provider: &str) -> Vec<LimitObservation> {
        self.poll(provider).await
    }
    /// Опрос вместе с отсутствующими окнами; источники без такой возможности отдают только показания.
    async fn poll_report(&self, provider: &str, idle: bool) -> LimitsFetch {
        LimitsFetch {
            observations: if idle {
                self.poll_idle(provider).await
            } else {
                self.poll(provider).await
            },
            absent: Vec::new(),
            credentials: Vec::new(),
            provider_credits: Vec::new(),
            plans: Vec::new(),
        }
    }
    /// Просьба владельца обновить сейчас (`PollLimits.owner_refresh`).
    async fn poll_refresh(&self, provider: &str) -> LimitsFetch {
        self.poll_report(provider, false).await
    }
    /// Через сколько источник сам ждёт повторного опроса после сбоя; `None` — обычный интервал.
    fn retry_in(&self, _provider: &str) -> Option<Duration> {
        None
    }
}
pub struct NoLimitsSource;
#[async_trait::async_trait]
impl LimitsSource for NoLimitsSource {
    async fn poll(&self, _provider: &str) -> Vec<LimitObservation> {
        Vec::new()
    }
}

#[cfg(feature = "synthetic-adapter")]
pub struct FileLimitsSource {
    data_dir: std::path::PathBuf,
}
#[cfg(feature = "synthetic-adapter")]
impl FileLimitsSource {
    pub fn new(data_dir: std::path::PathBuf) -> Self {
        Self { data_dir }
    }
}
#[cfg(feature = "synthetic-adapter")]
#[async_trait::async_trait]
impl LimitsSource for FileLimitsSource {
    async fn poll(&self, provider: &str) -> Vec<LimitObservation> {
        use canterlot_proto::worker::v1::LimitWindow;
        if !matches!(provider, "claude" | "codex" | "opencode") {
            return Vec::new();
        }
        let path = self
            .data_dir
            .join("synthetic-limits")
            .join(format!("{provider}.json"));
        let Ok(file) = tokio::fs::File::open(path).await else {
            return Vec::new();
        };
        let mut bytes = Vec::new();
        use tokio::io::AsyncReadExt;
        if file.take(65537).read_to_end(&mut bytes).await.is_err() || bytes.len() > 65536 {
            return Vec::new();
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return Vec::new();
        };
        let at = super::now_ms();
        [
            ("five_hour", LimitWindow::FiveHour),
            ("weekly", LimitWindow::Weekly),
            ("monthly", LimitWindow::Monthly),
            ("weekly_fable", LimitWindow::WeeklyFable),
        ]
        .into_iter()
        .filter_map(|(key, window)| {
            let row = value.get(key)?;
            let used = row["used_permille"].as_u64().filter(|v| *v <= 1000)?;
            Some(LimitObservation {
                provider: provider.into(),
                window: window as i32,
                used_permille: used as u32,
                resets_at_ms: row["resets_at_ms"].as_u64().unwrap_or(0),
                observed_machine_ms: at,
                ..Default::default()
            })
        })
        .collect()
    }
}

/// Время последнего показания лимитов, пришедшего от живого исполнения, по провайдеру.
/// Воркер отмечает его, пересылая записи `LimitObserved` из SJ.
#[derive(Clone, Default)]
pub struct LiveLimits {
    seen: Arc<Mutex<HashMap<String, Instant>>>,
    kimi_turns: Arc<tokio::sync::Notify>,
}

impl LiveLimits {
    /// Конец хода Pi на модели подписки Kimi просит свежий опрос: своих показаний
    /// такой ход не приносит. Несколько концов до опроса сливаются в один.
    pub fn note_run_finished(&self, finished: &canterlot_proto::worker::v1::RunFinished) {
        if finished
            .usage
            .iter()
            .any(|usage| usage.model.starts_with(KIMI_MODEL_PREFIX))
        {
            self.kimi_turns.notify_one();
        }
    }

    pub async fn kimi_turn_ended(&self) {
        self.kimi_turns.notified().await;
    }

    pub fn note(&self, provider: &str, at: Instant) {
        let mut seen = self.seen.lock().expect("live limits lock");
        let last = seen.entry(provider.to_owned()).or_insert(at);
        *last = (*last).max(at);
    }

    /// Возраст берётся из машинного времени записи: повторная пересылка старых записей
    /// не делает показание свежим.
    pub fn note_observation(&self, observation: &LimitObservation) {
        let age = super::now_ms().saturating_sub(observation.observed_machine_ms);
        if observation.observed_machine_ms > 0
            && let Some(at) = Instant::now().checked_sub(Duration::from_millis(age))
        {
            self.note(&observation.provider, at);
        }
    }

    pub fn last(&self, provider: &str) -> Option<Instant> {
        self.seen
            .lock()
            .expect("live limits lock")
            .get(provider)
            .copied()
    }
}

/// Ворота старого опроса OpenCode Go по авторитетному статусу хаба для этой
/// локальной учётной записи. Живут одно управляющее соединение: без
/// согласованной возможности они открыты, с ней до первого валидного статуса и
/// после некорректного статуса закрывают `opencode`, а подтверждённое именованное
/// состояние уже не открывается повтором старого статуса в том же соединении.
pub struct LegacyOpencodeGate {
    state: Mutex<LegacyOpencodeGateState>,
}

#[derive(Default)]
enum LegacyOpencodeGateState {
    #[default]
    Disabled,
    /// Нет валидного статуса или последний статус некорректен: fail closed.
    Blocked,
    /// Хаб авторитетно подтвердил, что локальная запись не именованная.
    Allowed,
    /// Хаб подтвердил именованную пару: переход односторонний до переподключения.
    Suppressed,
}

impl LegacyOpencodeGate {
    /// Локальный запрет переживает замену хаба и откат протокола.
    pub(crate) fn retired() -> Self {
        Self {
            state: Mutex::new(LegacyOpencodeGateState::Suppressed),
        }
    }

    /// Возможность не согласована: обычный локальный путь не меняется.
    pub fn disabled() -> Self {
        Self {
            state: Mutex::new(LegacyOpencodeGateState::Disabled),
        }
    }

    /// Возможность согласована, но валидный статус ещё не пришёл: старый
    /// `opencodego` закрыт до ответа хаба.
    pub fn awaiting_status() -> Self {
        Self {
            state: Mutex::new(LegacyOpencodeGateState::Blocked),
        }
    }

    /// Применить авторитетный ответ. Некорректный или чужой ответ закрывает
    /// `opencode` до следующего валидного; подтверждённое подавление не
    /// открывается запоздалым статусом до переподключения.
    pub fn apply_status(&self, valid: bool, suppressed: bool) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(
            *state,
            LegacyOpencodeGateState::Disabled | LegacyOpencodeGateState::Suppressed
        ) {
            return;
        }
        *state = if !valid {
            LegacyOpencodeGateState::Blocked
        } else if suppressed {
            LegacyOpencodeGateState::Suppressed
        } else {
            LegacyOpencodeGateState::Allowed
        };
    }

    /// Можно ли начинать старый опрос этого провайдера на соединении.
    pub fn allows_legacy(&self, provider: &str) -> bool {
        if provider != "opencode" {
            return true;
        }
        matches!(
            *self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            LegacyOpencodeGateState::Disabled | LegacyOpencodeGateState::Allowed
        )
    }
}

/// Общий тикер опроса лимитов без живых сессий: каждый провайдер со своим интервалом,
/// первый тик не позже чем через минуту после регистрации: при перезапусках чаще
/// интервала иначе не дошло бы до первого опроса. Решение, опрашивать ли на самом деле,
/// остаётся за источником провайдера.
#[derive(Debug, Default)]
pub struct IdleTicker {
    entries: Vec<(String, Duration, Instant)>,
}

impl IdleTicker {
    pub fn register(&mut self, provider: &str, interval: Duration) {
        self.entries.push((
            provider.to_owned(),
            interval,
            Instant::now() + interval.min(FIRST_TICK_MAX_DELAY),
        ));
    }

    /// Ждёт ближайшего срока и возвращает провайдеров, чей срок наступил; без записей не завершается.
    pub async fn tick(&mut self) -> Vec<String> {
        let Some(due) = self.entries.iter().map(|(_, _, due)| *due).min() else {
            return std::future::pending().await;
        };
        tokio::time::sleep_until(due).await;
        let now = Instant::now();
        self.entries
            .iter_mut()
            .filter(|(_, _, due)| *due <= now)
            .map(|(provider, interval, due)| {
                *due = now + *interval;
                provider.clone()
            })
            .collect()
    }

    /// Назначить провайдеру более ранний срок: повтор после временного сбоя. Позже не сдвигает.
    pub fn reschedule(&mut self, provider: &str, after: Duration) {
        let due = Instant::now() + after;
        if let Some((_, _, slot)) = self
            .entries
            .iter_mut()
            .find(|(name, _, _)| name == provider)
        {
            *slot = (*slot).min(due);
        }
    }
}

const HUB_POLL_DEBOUNCE: Duration = Duration::from_secs(60);

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

#[derive(Default)]
struct PollState {
    last_request: Option<Instant>,
    backoff_until: Option<Instant>,
    rate_limited: u32,
    last_credits_fetch: Option<Instant>,
}

pub(crate) fn rfc3339_ms(text: &str) -> Option<u64> {
    use toml::value::{Datetime, Offset};
    let datetime: Datetime = text.parse().ok()?;
    let date = datetime.date?;
    let time = datetime.time?;
    let offset_minutes = match datetime.offset? {
        Offset::Z => 0,
        Offset::Custom { minutes } => i64::from(minutes),
    };
    let (year, month, day) = (
        i64::from(date.year),
        i64::from(date.month),
        i64::from(date.day),
    );
    // Дни от 1970-01-01 по пролептическому григорианскому календарю (Howard Hinnant).
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let seconds = days * 86_400
        + i64::from(time.hour) * 3600
        + i64::from(time.minute) * 60
        + i64::from(time.second.unwrap_or(0))
        - offset_minutes * 60;
    let millis = seconds
        .checked_mul(1000)?
        .checked_add(i64::from(time.nanosecond.unwrap_or(0) / 1_000_000))?;
    u64::try_from(millis).ok()
}

/// Опрос лимитов Codex без живой сессии: короткий `account/rateLimits/read` через probe.
pub struct CodexRateLimitsSource {
    executable: PathBuf,
    interval: Duration,
    live: LiveLimits,
    hub_age: HubLimitsAge,
    clock: Clock,
    state: Mutex<PollState>,
}

impl fmt::Debug for CodexRateLimitsSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexRateLimitsSource")
            .field("interval", &self.interval)
            .finish_non_exhaustive()
    }
}

impl CodexRateLimitsSource {
    pub fn new(config: &CodexConfig, live: LiveLimits, hub_age: HubLimitsAge) -> Self {
        Self {
            executable: config.executable.clone(),
            interval: config.rate_limits_poll_interval(),
            live,
            hub_age,
            clock: Arc::new(Instant::now),
            state: Mutex::default(),
        }
    }

    pub fn with_executable(mut self, executable: PathBuf) -> Self {
        self.executable = executable;
        self
    }

    pub fn with_clock(mut self, clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    pub async fn fetch(&self) -> Result<LimitsFetch, probe::ProbeError> {
        let response = probe::probe(
            &self.executable,
            "account/rateLimits/read",
            serde_json::json!({}),
            CODEX_PROBE_TIMEOUT,
        )
        .await?;
        let at = super::now_ms();
        Ok(LimitsFetch {
            observations: observations_from_read_response(&response, at),
            absent: Vec::new(),
            credentials: Vec::new(),
            // Сбросы видит только ответ чтения: уведомление их не несёт.
            provider_credits: credits_from_read_response(&response, at)
                .into_iter()
                .collect(),
            plans: plan_from_read_response(&response)
                .map(|name| provider_plan("codex", name, at))
                .into_iter()
                .collect(),
        })
    }

    /// Сбросы берём коротким probe не чаще раза за интервал опроса лимитов. Свой счётчик
    /// независим от подавления окон по возрасту снимка и живым сессиям: когда codexbar
    /// исправен, он не вызывает запасной источник, и сбросы иначе никогда не дошли бы.
    pub async fn credits_if_due(&self, interval: Duration) -> Vec<ProviderCredits> {
        let now = (self.clock)();
        {
            let mut state = self.state.lock().expect("codex poll state");
            let since = |at: Option<Instant>, gap: Duration| {
                at.is_some_and(|at| now.saturating_duration_since(at) < gap)
            };
            if state.backoff_until.is_some_and(|until| now < until)
                || since(state.last_request, SAME_POLL_GAP)
                || since(state.last_credits_fetch, interval)
            {
                return Vec::new();
            }
            state.last_credits_fetch = Some(now);
        }
        match self.fetch().await {
            Ok(fetched) => {
                let mut state = self.state.lock().expect("codex poll state");
                state.rate_limited = 0;
                state.backoff_until = None;
                fetched.provider_credits
            }
            // При сбое молчим: окна от codexbar не трогаем, неизвестные сбросы не отправляем.
            Err(_) => Vec::new(),
        }
    }
}

#[async_trait::async_trait]
impl LimitsSource for CodexRateLimitsSource {
    async fn poll(&self, provider: &str) -> Vec<LimitObservation> {
        self.report_with(provider, false).await.observations
    }

    async fn poll_idle(&self, provider: &str) -> Vec<LimitObservation> {
        self.report_with(provider, true).await.observations
    }

    async fn poll_report(&self, provider: &str, idle: bool) -> LimitsFetch {
        self.report_with(provider, idle).await
    }
}

impl CodexRateLimitsSource {
    async fn report_with(&self, provider: &str, idle: bool) -> LimitsFetch {
        if provider != "codex" {
            return LimitsFetch::default();
        }
        let now = (self.clock)();
        {
            let mut state = self.state.lock().expect("codex poll state");
            let since = |at: Option<Instant>, gap: Duration| {
                at.is_some_and(|at| now.saturating_duration_since(at) < gap)
            };
            if state.backoff_until.is_some_and(|until| now < until)
                || since(state.last_request, HUB_POLL_DEBOUNCE)
                || (idle
                    && (since(state.last_request, self.interval)
                        || since(self.live.last(provider), self.interval)
                        || since((self.hub_age)(provider), self.interval)))
            {
                return LimitsFetch::default();
            }
            state.last_request = Some(now);
        }
        match self.fetch().await {
            Ok(fetched) => {
                let mut state = self.state.lock().expect("codex poll state");
                state.rate_limited = 0;
                state.backoff_until = None;
                fetched
            }
            Err(error) => {
                if error == probe::ProbeError::Timeout {
                    tracing::debug!(
                        kind = "codex_limits_probe_timeout",
                        "codex limits probe timed out"
                    );
                } else {
                    tracing::warn!(kind = "codex_limits_probe_failed", reason = ?error, "codex limits probe failed");
                }
                LimitsFetch::default()
            }
        }
    }
}

/// Маршрут Codex: окна остаются за CodexBar, сбросы приносит отдельный probe с паузой.
pub struct CodexLimitsSource {
    codexbar: CodexBarLimitsSource,
    probe: Arc<CodexRateLimitsSource>,
    credits_interval: Duration,
}

impl CodexLimitsSource {
    async fn complete(&self, provider: &str, mut fetched: LimitsFetch) -> LimitsFetch {
        if provider == "codex" && fetched.provider_credits.is_empty() {
            fetched.provider_credits = self.probe.credits_if_due(self.credits_interval).await;
        }
        fetched
    }
}

#[async_trait::async_trait]
impl LimitsSource for CodexLimitsSource {
    async fn poll(&self, provider: &str) -> Vec<LimitObservation> {
        let observations = self.codexbar.poll(provider).await;
        self.complete(
            provider,
            LimitsFetch {
                observations,
                ..Default::default()
            },
        )
        .await
        .observations
    }

    async fn poll_idle(&self, provider: &str) -> Vec<LimitObservation> {
        let observations = self.codexbar.poll_idle(provider).await;
        self.complete(
            provider,
            LimitsFetch {
                observations,
                ..Default::default()
            },
        )
        .await
        .observations
    }

    async fn poll_report(&self, provider: &str, idle: bool) -> LimitsFetch {
        self.complete(provider, self.codexbar.poll_report(provider, idle).await)
            .await
    }

    async fn poll_refresh(&self, provider: &str) -> LimitsFetch {
        self.complete(provider, self.codexbar.poll_refresh(provider).await)
            .await
    }

    fn retry_in(&self, provider: &str) -> Option<Duration> {
        self.codexbar.retry_in(provider)
    }
}

/// Сборка маршрута Codex, общая для воркера и тестов.
pub fn codex_limits_route(
    codex: &CodexConfig,
    codexbar_path: Option<PathBuf>,
    limits_interval: Duration,
    live: LiveLimits,
    hub_age: HubLimitsAge,
) -> Arc<dyn LimitsSource> {
    codex_limits_route_with_clock(
        codex,
        codexbar_path,
        limits_interval,
        live,
        hub_age,
        Instant::now,
    )
}

/// Тот же маршрут с подставными часами: тест двигает время, не останавливая Tokio.
pub fn codex_limits_route_with_clock(
    codex: &CodexConfig,
    codexbar_path: Option<PathBuf>,
    limits_interval: Duration,
    live: LiveLimits,
    hub_age: HubLimitsAge,
    clock: impl Fn() -> Instant + Send + Sync + 'static,
) -> Arc<dyn LimitsSource> {
    let clock: Arc<dyn Fn() -> Instant + Send + Sync + 'static> = Arc::new(clock);
    let probe = Arc::new(
        CodexRateLimitsSource::new(codex, live, hub_age).with_clock({
            let clock = clock.clone();
            move || clock()
        }),
    );
    Arc::new(CodexLimitsSource {
        codexbar: CodexBarLimitsSource::new(codexbar_path, limits_interval, Some(probe.clone()))
            .with_shared_clock(clock),
        probe,
        credits_interval: limits_interval,
    })
}

/// Тариф из CLI перечитывается редко: подписку меняют нечасто, а каждое чтение запускает `claude`.
const CLAUDE_PLAN_TTL: Duration = Duration::from_secs(6 * 3600);
/// Повтор, пока CLI тариф не назвал.
const CLAUDE_PLAN_RETRY: Duration = Duration::from_secs(3600);

#[derive(Default)]
struct ClaudePlanState {
    codexbar_named: bool,
    read_at: Option<Instant>,
    plan: Option<ProviderPlan>,
}

/// Маршрут Claude: окна и тариф даёт CodexBar. Пока он тариф не назвал, его называет
/// `initialize` самого CLI (`subscriptionType`, без хода модели).
struct ClaudeLimitsSource {
    codexbar: CodexBarLimitsSource,
    executable: PathBuf,
    clock: Clock,
    state: Mutex<ClaudePlanState>,
}

impl ClaudeLimitsSource {
    async fn complete(&self, provider: &str, mut fetched: LimitsFetch) -> LimitsFetch {
        if provider != "claude" {
            return fetched;
        }
        let now = (self.clock)();
        {
            let mut state = self.state.lock().expect("claude plan state");
            state.codexbar_named |= !fetched.plans.is_empty();
            // Название CodexBar подробнее («Claude Max 20x» против «Claude Max»): после него
            // запас молчит, чтобы сбой или пауза CodexBar не подменяли тариф.
            if state.codexbar_named {
                return fetched;
            }
            let keep = if state.plan.is_some() {
                CLAUDE_PLAN_TTL
            } else {
                CLAUDE_PLAN_RETRY
            };
            if state
                .read_at
                .is_some_and(|at| now.saturating_duration_since(at) < keep)
            {
                fetched.plans.extend(state.plan.clone());
                return fetched;
            }
        }
        let read = plan_probe(&self.executable).await;
        let mut state = self.state.lock().expect("claude plan state");
        state.read_at = Some(now);
        match read {
            Ok(name) => {
                state.plan = name.map(|name| provider_plan(provider, name, super::now_ms()));
            }
            // Прежнее название остаётся: сбой запуска не значит, что подписка кончилась.
            Err(reason) => {
                tracing::debug!(kind = "claude_plan_probe_failed", reason = %reason, "claude plan probe failed");
            }
        }
        fetched.plans.extend(state.plan.clone());
        fetched
    }
}

#[async_trait::async_trait]
impl LimitsSource for ClaudeLimitsSource {
    async fn poll(&self, provider: &str) -> Vec<LimitObservation> {
        self.codexbar.poll(provider).await
    }

    async fn poll_idle(&self, provider: &str) -> Vec<LimitObservation> {
        self.codexbar.poll_idle(provider).await
    }

    async fn poll_report(&self, provider: &str, idle: bool) -> LimitsFetch {
        self.complete(provider, self.codexbar.poll_report(provider, idle).await)
            .await
    }

    async fn poll_refresh(&self, provider: &str) -> LimitsFetch {
        self.complete(provider, self.codexbar.poll_refresh(provider).await)
            .await
    }

    fn retry_in(&self, provider: &str) -> Option<Duration> {
        self.codexbar.retry_in(provider)
    }
}

/// Сборка маршрута Claude, общая для воркера и тестов.
pub fn claude_limits_route(
    executable: PathBuf,
    codexbar_path: Option<PathBuf>,
    limits_interval: Duration,
) -> Arc<dyn LimitsSource> {
    claude_limits_route_with_clock(executable, codexbar_path, limits_interval, Instant::now)
}

/// Тот же маршрут с подставными часами.
pub fn claude_limits_route_with_clock(
    executable: PathBuf,
    codexbar_path: Option<PathBuf>,
    limits_interval: Duration,
    clock: impl Fn() -> Instant + Send + Sync + 'static,
) -> Arc<dyn LimitsSource> {
    let clock: Clock = Arc::new(clock);
    Arc::new(ClaudeLimitsSource {
        codexbar: CodexBarLimitsSource::new(codexbar_path, limits_interval, None)
            .with_shared_clock(clock.clone()),
        executable,
        clock,
        state: Mutex::default(),
    })
}

/// Провайдер лимитов подписки Kimi; модели Pi этой подписки — `kimi-coding/*`.
pub const KIMI_PROVIDER: &str = "kimi";
pub const KIMI_PI_PROVIDER: &str = "kimi-coding";
const KIMI_MODEL_PREFIX: &str = "kimi-coding/";
/// Обычный интервал опроса без поводов.
pub const KIMI_POLL_INTERVAL: Duration = Duration::from_secs(300);
/// Проба запускает процесс Pi: не чаще раза в минуту на всю машину.
const KIMI_MIN_GAP: Duration = Duration::from_secs(60);
const KIMI_WARN_EVERY: Duration = Duration::from_secs(30 * 60);

type KimiFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<UsageWindow>, String>> + Send>>;
/// Один опрос: окна или короткий код отказа без чужих текстов.
type KimiProbe = Arc<dyn Fn() -> KimiFuture + Send + Sync>;
type KimiAvailable = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Default)]
struct KimiState {
    last_probe: Option<Instant>,
    /// Просьба пришла раньше минуты и ждёт повтора.
    pending: bool,
    warned_at: Option<Instant>,
}

/// Временный каталог пробы; убирается и тогда, когда опрос брошен посередине.
struct ProbeDir(PathBuf);

impl Drop for ProbeDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn probe_kimi(cfg: PiConfig, data_dir: PathBuf) -> Result<Vec<UsageWindow>, String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let env = |name: &str| std::env::var_os(name);
    let install = pi::resolve(&cfg, &home, &env).map_err(|_| "pi_not_found".to_owned())?;
    let work = ProbeDir(data_dir.join(format!("pi-probe-{}", uuid::Uuid::now_v7().simple())));
    let reply = pi::usage::probe(&cfg, &install, &work.0)
        .await
        .map_err(|error| {
            match error {
                PiProbeError::Spawn(_) => "pi_spawn_failed",
                PiProbeError::Timeout => "pi_timeout",
                PiProbeError::Closed => "pi_closed",
                PiProbeError::Refused(_) => "pi_refused",
                PiProbeError::Io(_) => "pi_io",
            }
            .to_owned()
        })?;
    if reply.status == "ok" {
        Ok(reply.windows)
    } else {
        Err(reply.status)
    }
}

/// Окна подписки Kimi из отдельной пробы Pi. Работает, пока в каталоге Pi есть модели
/// `kimi-coding/*`; после сбоя молчит, и прежнее показание стареет как обычно.
pub struct KimiUsageSource {
    available: KimiAvailable,
    probe: KimiProbe,
    state: Mutex<KimiState>,
}

impl KimiUsageSource {
    pub fn new(cfg: PiConfig, data_dir: PathBuf, available: KimiAvailable) -> Self {
        Self::with_probe(
            available,
            Arc::new(move || Box::pin(probe_kimi(cfg.clone(), data_dir.clone()))),
        )
    }

    fn with_probe(available: KimiAvailable, probe: KimiProbe) -> Self {
        Self {
            available,
            probe,
            state: Mutex::default(),
        }
    }

    async fn fetch(&self, provider: &str) -> Vec<LimitObservation> {
        if provider != KIMI_PROVIDER {
            return Vec::new();
        }
        let available = (self.available)();
        {
            let mut state = self.state.lock().expect("kimi poll state");
            let now = Instant::now();
            if !available {
                state.pending = false;
                return Vec::new();
            }
            if state
                .last_probe
                .is_some_and(|at| now.duration_since(at) < KIMI_MIN_GAP)
            {
                state.pending = true;
                return Vec::new();
            }
            state.last_probe = Some(now);
            state.pending = false;
        }
        match (self.probe)().await {
            Ok(windows) => {
                let at = super::now_ms();
                windows
                    .into_iter()
                    .map(|window| LimitObservation {
                        provider: KIMI_PROVIDER.into(),
                        window: window.window as i32,
                        used_permille: window.used_permille,
                        resets_at_ms: window.resets_at_ms,
                        observed_machine_ms: at,
                        ..Default::default()
                    })
                    .collect()
            }
            Err(status) => {
                let mut state = self.state.lock().expect("kimi poll state");
                if state
                    .warned_at
                    .is_none_or(|at| at.elapsed() >= KIMI_WARN_EVERY)
                {
                    state.warned_at = Some(Instant::now());
                    tracing::warn!(
                        kind = "kimi_usage_probe_failed",
                        status = %status,
                        "kimi usage probe failed"
                    );
                }
                Vec::new()
            }
        }
    }
}

#[async_trait::async_trait]
impl LimitsSource for KimiUsageSource {
    async fn poll(&self, provider: &str) -> Vec<LimitObservation> {
        self.fetch(provider).await
    }

    fn retry_in(&self, provider: &str) -> Option<Duration> {
        let state = self.state.lock().expect("kimi poll state");
        if provider != KIMI_PROVIDER || !state.pending {
            return None;
        }
        state
            .last_probe
            .map(|at| (at + KIMI_MIN_GAP).saturating_duration_since(Instant::now()))
    }
}

pub struct RoutedLimitsSource {
    routes: HashMap<String, Arc<dyn LimitsSource>>,
    default: Arc<dyn LimitsSource>,
}

impl RoutedLimitsSource {
    pub fn new(
        routes: HashMap<String, Arc<dyn LimitsSource>>,
        default: Arc<dyn LimitsSource>,
    ) -> Self {
        Self { routes, default }
    }
}

#[async_trait::async_trait]
impl LimitsSource for RoutedLimitsSource {
    async fn poll(&self, provider: &str) -> Vec<LimitObservation> {
        let source = self.routes.get(provider).unwrap_or(&self.default).clone();
        source.poll(provider).await
    }

    async fn poll_idle(&self, provider: &str) -> Vec<LimitObservation> {
        let source = self.routes.get(provider).unwrap_or(&self.default).clone();
        source.poll_idle(provider).await
    }

    async fn poll_report(&self, provider: &str, idle: bool) -> LimitsFetch {
        let source = self.routes.get(provider).unwrap_or(&self.default).clone();
        source.poll_report(provider, idle).await
    }

    async fn poll_refresh(&self, provider: &str) -> LimitsFetch {
        let source = self.routes.get(provider).unwrap_or(&self.default).clone();
        source.poll_refresh(provider).await
    }

    fn retry_in(&self, provider: &str) -> Option<Duration> {
        self.routes
            .get(provider)
            .unwrap_or(&self.default)
            .retry_in(provider)
    }
}

#[cfg(test)]
mod idle_ticker_tests {
    use super::IdleTicker;
    use std::time::Duration;

    impl IdleTicker {
        fn due_in(&self, provider: &str) -> Option<Duration> {
            let now = tokio::time::Instant::now();
            self.entries
                .iter()
                .find(|(name, _, _)| name == provider)
                .map(|(_, _, due)| due.saturating_duration_since(now))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_moves_the_provider_tick_earlier_but_never_later() {
        let mut ticker = IdleTicker::default();
        ticker.register("claude", Duration::from_secs(900));
        assert_eq!(ticker.due_in("claude"), Some(Duration::from_secs(60)));

        tokio::time::advance(Duration::from_secs(50)).await;
        ticker.reschedule("claude", Duration::from_secs(5));
        assert_eq!(ticker.due_in("claude"), Some(Duration::from_secs(5)));

        ticker.reschedule("claude", Duration::from_secs(30));
        assert_eq!(
            ticker.due_in("claude"),
            Some(Duration::from_secs(5)),
            "a later retry does not postpone the tick"
        );

        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(ticker.tick().await, vec!["claude".to_owned()]);
    }
}

#[cfg(test)]
mod legacy_opencode_gate_tests {
    use super::LegacyOpencodeGate;

    #[test]
    fn disabled_gate_leaves_normal_local_legacy_path_unchanged() {
        let gate = LegacyOpencodeGate::disabled();
        assert!(gate.allows_legacy("opencode"));
        assert!(gate.allows_legacy("claude"));
    }

    #[test]
    fn awaiting_gate_blocks_only_legacy_opencode_until_valid_status_arrives() {
        let gate = LegacyOpencodeGate::awaiting_status();
        assert!(!gate.allows_legacy("opencode"));
        assert!(gate.allows_legacy("claude"));
        gate.apply_status(true, false);
        assert!(gate.allows_legacy("opencode"));
    }

    #[test]
    fn invalid_status_after_allowing_fails_closed_until_valid_sync() {
        let gate = LegacyOpencodeGate::awaiting_status();
        gate.apply_status(true, false);
        assert!(gate.allows_legacy("opencode"));
        gate.apply_status(false, false);
        assert!(
            !gate.allows_legacy("opencode"),
            "malformed status closes opencode"
        );
        assert!(gate.allows_legacy("claude"));
        gate.apply_status(true, false);
        assert!(gate.allows_legacy("opencode"), "valid sync recovers");
    }

    #[test]
    fn suppressed_pair_cannot_reopen_on_stale_or_invalid_status_in_same_connection() {
        let gate = LegacyOpencodeGate::awaiting_status();
        gate.apply_status(true, false);
        gate.apply_status(true, true);
        assert!(!gate.allows_legacy("opencode"));
        gate.apply_status(true, false);
        assert!(!gate.allows_legacy("opencode"));
        gate.apply_status(false, false);
        assert!(!gate.allows_legacy("opencode"));
        assert!(gate.allows_legacy("claude"));
    }
}

#[cfg(test)]
mod kimi_tests {
    use super::*;
    use canterlot_proto::worker::v1::{LimitWindow, ModelUsage, RunFinished};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct Rig {
        source: KimiUsageSource,
        probes: Arc<AtomicUsize>,
        models: Arc<AtomicBool>,
        fail: Arc<AtomicBool>,
    }

    fn rig() -> Rig {
        let probes = Arc::new(AtomicUsize::new(0));
        let models = Arc::new(AtomicBool::new(true));
        let fail = Arc::new(AtomicBool::new(false));
        let available = {
            let models = models.clone();
            Arc::new(move || models.load(Ordering::SeqCst))
        };
        let probe: KimiProbe = {
            let (probes, fail) = (probes.clone(), fail.clone());
            Arc::new(move || {
                probes.fetch_add(1, Ordering::SeqCst);
                let failed = fail.load(Ordering::SeqCst);
                Box::pin(async move {
                    if failed {
                        return Err("http_500".to_owned());
                    }
                    Ok([(LimitWindow::FiveHour, 277), (LimitWindow::Monthly, 34)]
                        .into_iter()
                        .map(
                            |(window, used_permille)| crate::adapter::pi::usage::UsageWindow {
                                window,
                                used_permille,
                                resets_at_ms: 1,
                            },
                        )
                        .collect())
                })
            })
        };
        Rig {
            source: KimiUsageSource::with_probe(available, probe),
            probes,
            models,
            fail,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn silent_without_kimi_models_and_for_other_providers() {
        let rig = rig();
        assert!(rig.source.poll("codex").await.is_empty());
        rig.models.store(false, Ordering::SeqCst);
        assert!(rig.source.poll("kimi").await.is_empty());
        assert!(rig.source.poll_idle("kimi").await.is_empty());
        assert_eq!(rig.source.retry_in("kimi"), None);
        assert_eq!(rig.probes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn triggers_within_a_minute_give_one_probe_and_one_follow_up() {
        let rig = rig();
        assert_eq!(rig.source.poll("kimi").await.len(), 2);
        assert_eq!(rig.source.retry_in("kimi"), None);
        tokio::time::advance(Duration::from_secs(20)).await;
        for _ in 0..5 {
            assert!(rig.source.poll("kimi").await.is_empty());
            assert!(
                rig.source
                    .poll_refresh("kimi")
                    .await
                    .observations
                    .is_empty()
            );
        }
        assert_eq!(rig.probes.load(Ordering::SeqCst), 1);
        // Конец хода не теряется: источник просит повтор, когда минута пройдёт.
        assert_eq!(rig.source.retry_in("kimi"), Some(Duration::from_secs(40)));
        tokio::time::advance(Duration::from_secs(40)).await;
        assert_eq!(rig.source.poll_idle("kimi").await.len(), 2);
        assert_eq!(rig.probes.load(Ordering::SeqCst), 2);
        assert_eq!(rig.source.retry_in("kimi"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_probe_reports_nothing() {
        let rig = rig();
        rig.fail.store(true, Ordering::SeqCst);
        let fetched = rig.source.poll_report("kimi", true).await;
        assert_eq!(fetched, LimitsFetch::default());
        assert_eq!(rig.probes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_report_is_kimi_stamped_with_the_pi_account() {
        let config: crate::config::WorkerConfig = toml::from_str(
            r#"
hub_url = "https://localhost:1"
ca_cert = "/tmp/ca.pem"
token_file = "/tmp/token"
machine_id = "00000000-0000-0000-0000-000000000001"
installation_id = "00000000-0000-0000-0000-000000000002"
restore_generation = "00000000-0000-0000-0000-000000000003"
data_dir = "/tmp/data"
[pi]
account = "second"
"#,
        )
        .unwrap();
        let mut fetched = rig().source.poll_report("kimi", false).await;
        stamp_report(
            &config,
            &mut fetched.observations,
            &mut fetched.absent,
            &mut fetched.plans,
        );
        let rows: Vec<_> = fetched
            .observations
            .iter()
            .map(|o| {
                (
                    o.provider.as_str(),
                    o.window,
                    o.used_permille,
                    o.account.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("kimi", LimitWindow::FiveHour as i32, 277, "second"),
                ("kimi", LimitWindow::Monthly as i32, 34, "second"),
            ]
        );
        assert!(fetched.observations[0].observed_machine_ms > 0);
    }

    fn finished(model: &str) -> RunFinished {
        RunFinished {
            usage: vec![ModelUsage {
                model: model.into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_end_of_a_kimi_turn_asks_for_a_poll() {
        let live = LiveLimits::default();
        live.note_run_finished(&finished("openai/gpt"));
        let wait = Duration::from_secs(1);
        assert!(
            tokio::time::timeout(wait, live.kimi_turn_ended())
                .await
                .is_err()
        );
        live.note_run_finished(&finished("kimi-coding/k2"));
        live.note_run_finished(&finished("kimi-coding/k2"));
        tokio::time::timeout(wait, live.kimi_turn_ended())
            .await
            .expect("a kimi turn ended");
        assert!(
            tokio::time::timeout(wait, live.kimi_turn_ended())
                .await
                .is_err(),
            "ends before the poll coalesce"
        );
    }
}
