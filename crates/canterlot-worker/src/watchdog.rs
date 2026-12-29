//! Watchdog пользовательской службы systemd и уведомление о готовности.
//!
//! `WATCHDOG=1` шлёт только главный цикл воркера, а не отдельный таймер:
//! если цикл завис, пинги прекращаются и systemd перезапускает службу.
//! Там же, на поворотах цикла, меряется задержка: она пишется в журнал заранее,
//! вместе с памятью cgroup юнита, чтобы перегрузку было видно до перезапуска.
//! Зависание, после которого цикл так и не повернулся, ловит отдельный поток ОС:
//! он только читает время последнего поворота и никогда не пингует.
//! Без `NOTIFY_SOCKET` (тесты, ручной запуск) пинги — no-op, а задержки видны.

use std::{
    env,
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Поворот главного цикла дольше этого — задержка, о которой стоит сказать заранее:
/// до срабатывания сторожа остаётся ещё несколько таких поворотов.
pub const LOOP_LAG_WARN: Duration = Duration::from_secs(10);
/// Как часто отдельный поток смотрит на время последнего поворота.
pub const LOOP_LAG_OBSERVER_INTERVAL: Duration = Duration::from_secs(2);
/// Запас после ожидаемого пробуждения намеренной паузы. Планировщик под нагрузкой может
/// разбудить поток позже, и это ещё не зависание; дальше сон уже не объясняет тишину.
pub const DELIBERATE_WAIT_MARGIN: Duration = Duration::from_secs(5);

pub struct SystemdWatchdog {
    socket: Option<UnixDatagram>,
    target: Option<PathBuf>,
    /// Четверть `WATCHDOG_USEC`: запас перекрывает самые длинные ожидания
    /// главного цикла, пока пинг всё ещё заметно чаще `WatchdogSec`.
    ping_interval: Option<Duration>,
    last_ping: Option<Instant>,
    lag: LoopLag,
}

/// Что случилось с задержкой на этом повороте. Отдельно от журнала, чтобы проверять
/// прибор по неподвижным часам, без подписчика на `tracing`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LagEvent {
    /// Начался эпизод: поворот занял больше порога.
    Warned { lag: Duration, max: Duration },
    /// Очередной поворот уложился в порог, эпизод закончился.
    Recovered { lag: Duration, max: Duration },
}

#[derive(Debug)]
struct LagState {
    /// Только метка места в коде. Содержимое кадра и пути сюда не попадают.
    phase: &'static str,
    /// Время последнего поворота; `None` до `READY=1` и после него.
    last_beat: Option<Instant>,
    /// Главный цикл ушёл в намеренное ожидание (пауза переподключения, ожидание диска,
    /// попытка соединения): его длительность — не задержка цикла. Наблюдатель молчит,
    /// пока не истёк ожидаемый срок пробуждения с запасом.
    wait: Option<Wait>,
    in_episode: bool,
    last_lag: Duration,
    max_lag: Duration,
}

/// Намеренное ожидание: когда цикл должен был проснуться.
#[derive(Clone, Copy, Debug)]
struct Wait {
    expected: Instant,
}

/// Задержка между поворотами главного цикла: сторож шлёт `WATCHDOG=1` только из него,
/// поэтому «цикл не поворачивался» и «пинга не было» — одно и то же событие. Журнал
/// задержек даёт картину до того, как сторож перезапустит по-настоящему зависший
/// цикл; сам пинг на отдельный поток не переезжает.
#[derive(Clone)]
pub struct LoopLag {
    warn_after: Duration,
    /// Общее с наблюдателем: он читает время последнего поворота, пока цикл стоит.
    state: Arc<Mutex<LagState>>,
    /// Каталог своей cgroup для памяти в предупреждении; `None` — cgroup v1 или нет пути.
    memory_dir: Option<PathBuf>,
}

impl LoopLag {
    pub fn new(warn_after: Duration) -> Self {
        Self {
            warn_after,
            state: Arc::new(Mutex::new(LagState {
                phase: "startup",
                last_beat: None,
                wait: None,
                in_episode: false,
                last_lag: Duration::ZERO,
                max_lag: Duration::ZERO,
            })),
            memory_dir: None,
        }
    }

    /// Память какой cgroup показывать рядом с задержкой. Каталог снимается один раз при
    /// старте: это cgroup юнита, в которой живут и воркер, и агентские деревья.
    pub fn with_memory_dir(mut self, directory: Option<PathBuf>) -> Self {
        self.memory_dir = directory;
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LagState> {
        // Панику в другом потоке не превращаем в панику здесь: прибор только читает.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Новый отсчёт (после `READY=1`): длинный старт до первого поворота не эпизод.
    pub fn reset(&self) {
        let mut state = self.lock();
        state.last_beat = None;
        state.wait = None;
        state.in_episode = false;
    }

    /// Отметка поворота с часами снаружи: тесты подают неподвижные `Instant`.
    pub fn beat_at(&self, now: Instant) -> Option<LagEvent> {
        let mut state = self.lock();
        let previous = state.last_beat.replace(now)?;
        if let Some(wait) = state.wait.take() {
            // Поворот закончил намеренную паузу. Ожидаемая длительность — не задержка,
            // а вот возврат заметно позже срока означает, что цикл замер во сне.
            let overrun = now.saturating_duration_since(wait.expected);
            if overrun < DELIBERATE_WAIT_MARGIN {
                return None;
            }
            state.last_lag = overrun;
            state.max_lag = state.max_lag.max(overrun);
            if state.in_episode {
                return None;
            }
            state.in_episode = true;
            return Some(LagEvent::Warned {
                lag: overrun,
                max: state.max_lag,
            });
        }
        let lag = now.saturating_duration_since(previous);
        state.last_lag = lag;
        state.max_lag = state.max_lag.max(lag);
        if lag >= self.warn_after {
            // Один эпизод — одна строка: длинная серия медленных поворотов не топит журнал.
            if state.in_episode {
                return None;
            }
            state.in_episode = true;
            return Some(LagEvent::Warned {
                lag,
                max: state.max_lag,
            });
        }
        if state.in_episode {
            state.in_episode = false;
            return Some(LagEvent::Recovered {
                lag,
                max: state.max_lag,
            });
        }
        None
    }

    /// Началась намеренная пауза: наблюдатель молчит, пока не пройдёт `expected_after`,
    /// а затем запас `DELIBERATE_WAIT_MARGIN`. Сон, который не кончился к этому сроку,
    /// считается зависанием: превышение срока видно и из наблюдателя, и из поворота.
    pub fn wait_at(&self, now: Instant, expected_after: Duration) {
        self.lock().wait = Some(Wait {
            expected: now + expected_after,
        });
    }

    /// Пауза кончилась: отсчёт начинается заново, эпизод не закрывается сам.
    pub fn resume_at(&self, now: Instant) {
        let mut state = self.lock();
        state.wait = None;
        state.last_beat = Some(now);
    }

    /// Взгляд наблюдателя: цикл не поворачивался дольше порога, но ещё не вернулся.
    /// Закрыть эпизод наблюдатель не может: сразу после медленного поворота последняя
    /// отметка молода, и это не признак восстановления. Восстановление — только
    /// закончившийся быстрый поворот.
    pub fn poll_at(&self, now: Instant) -> Option<LagEvent> {
        let mut state = self.lock();
        let lag = match state.wait {
            Some(wait) => {
                let overrun = now.saturating_duration_since(wait.expected);
                if overrun < DELIBERATE_WAIT_MARGIN {
                    return None;
                }
                overrun
            }
            None => {
                let age = now.saturating_duration_since(state.last_beat?);
                if age < self.warn_after {
                    return None;
                }
                age
            }
        };
        if state.in_episode {
            return None;
        }
        state.in_episode = true;
        state.last_lag = lag;
        state.max_lag = state.max_lag.max(lag);
        Some(LagEvent::Warned {
            lag,
            max: state.max_lag,
        })
    }

    /// Отметка поворота на настоящих часах.
    pub fn beat(&self) {
        if let Some(event) = self.beat_at(Instant::now()) {
            self.log(event);
        }
    }

    /// Намеренная пауза началась; пинг не нужен, предыдущий только что был.
    pub fn wait_start(&self, expected_after: Duration) {
        self.wait_at(Instant::now(), expected_after);
    }

    /// Пауза кончилась: новый отсчёт и `WATCHDOG=1`, если его пора слать.
    pub fn resume(&self) {
        self.resume_at(Instant::now());
    }

    fn log(&self, event: LagEvent) {
        let phase = self.lock().phase;
        let (kind, lag, max) = match event {
            LagEvent::Warned { lag, max } => ("worker_loop_lag", lag, max),
            LagEvent::Recovered { lag, max } => ("worker_loop_lag_recovered", lag, max),
        };
        // Память cgroup юнита показывает, была ли задержка следствием перегрузки: вместе
        // с воркером в ней живут агентские деревья и сборки.
        match self
            .memory_dir
            .as_deref()
            .and_then(crate::machine::cgroup::own_memory)
        {
            Some(memory) => tracing::warn!(
                kind = kind,
                phase,
                lag_ms = millis(lag),
                max_lag_ms = millis(max),
                memory_current_bytes = memory.current_bytes,
                memory_peak_bytes = memory.peak_bytes.unwrap_or(0),
                memory_swap_peak_bytes = memory.swap_peak_bytes.unwrap_or(0),
                "main loop turn took too long"
            ),
            None => tracing::warn!(
                kind = kind,
                phase,
                lag_ms = millis(lag),
                max_lag_ms = millis(max),
                "main loop turn took too long"
            ),
        }
    }

    pub fn last_lag(&self) -> Duration {
        self.lock().last_lag
    }

    pub fn max_lag(&self) -> Duration {
        self.lock().max_lag
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Память для строки задержки: cgroup юнита, а не её `control`-лист. С `DelegateSubgroup`
/// воркер живёт в `control`, где его собственные страницы малы; о перегрузке говорит
/// память родителя, в которой лежат и `control`, и агентские деревья из `agents`.
fn memory_scope(own: PathBuf) -> PathBuf {
    if own.file_name()
        == Some(std::ffi::OsStr::new(
            crate::machine::cgroup_isolation::CONTROL_SUBGROUP,
        ))
    {
        return own.parent().map_or(own.clone(), Path::to_path_buf);
    }
    own
}

/// Наблюдатель за задержкой. Поток ОС, а не задача tokio: под перегрузкой памяти
/// голодает сам runtime, и задача могла бы не проснуться именно тогда, когда о зависании
/// нужно сказать. Поток ничего не пингует и не держит цикл: он только спит и читает
/// время последнего поворота.
pub struct LagObserver {
    stop: Arc<AtomicBool>,
}

impl Drop for LagObserver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl SystemdWatchdog {
    pub fn from_env() -> Self {
        let target = env::var_os("NOTIFY_SOCKET")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let period = env::var("WATCHDOG_USEC")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|micros| *micros >= 4)
            .map(Duration::from_micros);
        let memory_dir = std::fs::read_to_string("/proc/self/cgroup")
            .ok()
            .and_then(|text| {
                crate::machine::cgroup::own_cgroup_path(&text, Path::new("/sys/fs/cgroup"))
            })
            .map(memory_scope);
        let mut watchdog = Self::new(target, period);
        watchdog.lag = watchdog.lag.with_memory_dir(memory_dir);
        watchdog
    }

    fn new(target: Option<PathBuf>, watchdog_period: Option<Duration>) -> Self {
        let socket = target.as_ref().and_then(|_| UnixDatagram::unbound().ok());
        Self {
            socket,
            target,
            ping_interval: watchdog_period.map(|period| period / 4),
            last_ping: None,
            lag: LoopLag::new(LOOP_LAG_WARN),
        }
    }

    pub(crate) fn phase(&self, phase: &'static str) {
        self.lag.lock().phase = phase;
    }

    /// Готовность: после неё systemd ждёт первый пинг не дольше `WatchdogSec`.
    pub fn ready(&mut self) {
        self.notify("READY=1");
        self.last_ping = None;
        self.lag.reset();
    }

    /// Завести наблюдателя за задержкой. Живёт, пока живёт возвращённый сторож.
    pub fn start_lag_observer(&self) -> LagObserver {
        let lag = self.lag.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let spawned = std::thread::Builder::new()
            .name("loop-lag".into())
            .spawn(move || {
                while !flag.load(Ordering::Relaxed) {
                    std::thread::sleep(LOOP_LAG_OBSERVER_INTERVAL);
                    if let Some(event) = lag.poll_at(Instant::now()) {
                        lag.log(event);
                    }
                }
            });
        if let Err(error) = spawned {
            tracing::debug!(reason = %error, "loop lag observer is not running");
        }
        LagObserver { stop }
    }

    /// Пинг из главного цикла; чаще четверти `WATCHDOG_USEC` не отправляется.
    /// Отметка поворота ставится всегда, даже без `NOTIFY_SOCKET`: задержки видны и при
    /// ручном запуске, и в тестах.
    pub fn ping(&mut self) {
        self.lag.beat();
        self.send_ping();
    }

    /// Намеренная пауза главного цикла: её время не считается задержкой, пока не истёк
    /// ожидаемый срок с запасом.
    pub fn wait_start(&mut self, expected_after: Duration) {
        self.lag.wait_start(expected_after);
    }

    /// Пинг после намеренной паузы: отсчёт задержки начинается с этого места.
    pub fn ping_after_wait(&mut self) {
        self.lag.resume();
        self.send_ping();
    }

    fn send_ping(&mut self) {
        let Some(interval) = self.ping_interval else {
            return;
        };
        if self.last_ping.is_some_and(|last| last.elapsed() < interval) {
            return;
        }
        if self.notify("WATCHDOG=1") {
            self.last_ping = Some(Instant::now());
        }
    }

    fn notify(&self, message: &str) -> bool {
        let (Some(socket), Some(target)) = (&self.socket, &self.target) else {
            return false;
        };
        match socket.send_to(message.as_bytes(), target) {
            Ok(_) => true,
            Err(error) => {
                tracing::debug!(reason = %error, "systemd notify failed");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixDatagram, thread::sleep};

    fn receive(socket: &UnixDatagram, timeout: Duration) -> Option<String> {
        socket
            .set_read_timeout(Some(timeout))
            .expect("read timeout");
        let mut bytes = [0u8; 128];
        let read = socket.recv(&mut bytes).ok()?;
        Some(String::from_utf8_lossy(&bytes[..read]).into_owned())
    }

    fn socket(directory: &tempfile::TempDir) -> (PathBuf, UnixDatagram) {
        let path = directory.path().join("notify");
        let socket = UnixDatagram::bind(&path).expect("bind notify socket");
        (path, socket)
    }

    fn short_directory() -> tempfile::TempDir {
        // Длина пути сокета укладывается в SUN_LEN даже в глубоком рабочем каталоге.
        tempfile::Builder::new()
            .prefix("wd")
            .tempdir_in("/tmp")
            .unwrap()
    }

    #[test]
    fn fake_notify_socket_receives_ready_and_periodic_watchdog_pings() {
        let directory = short_directory();
        let (path, socket) = socket(&directory);
        let mut watchdog = SystemdWatchdog::new(Some(path), Some(Duration::from_millis(80)));

        watchdog.ready();
        assert_eq!(
            receive(&socket, Duration::from_secs(1)).as_deref(),
            Some("READY=1")
        );

        watchdog.ping();
        assert_eq!(
            receive(&socket, Duration::from_secs(1)).as_deref(),
            Some("WATCHDOG=1")
        );

        for _ in 0..2 {
            sleep(Duration::from_millis(30));
            watchdog.ping();
            assert_eq!(
                receive(&socket, Duration::from_secs(1)).as_deref(),
                Some("WATCHDOG=1"),
                "the loop keeps sending watchdog pings"
            );
        }
    }

    #[test]
    fn throttle_is_a_quarter_of_the_watchdog_period() {
        let watchdog = SystemdWatchdog::new(None, Some(Duration::from_secs(60)));
        assert_eq!(watchdog.ping_interval, Some(Duration::from_secs(15)));
    }

    #[test]
    fn short_intervals_ping_after_the_quarter_period_not_the_half() {
        let directory = short_directory();
        let (path, socket) = socket(&directory);
        let mut watchdog = SystemdWatchdog::new(Some(path), Some(Duration::from_millis(800)));
        assert_eq!(watchdog.ping_interval, Some(Duration::from_millis(200)));

        watchdog.ready();
        assert_eq!(
            receive(&socket, Duration::from_secs(1)).as_deref(),
            Some("READY=1")
        );

        watchdog.ping();
        assert_eq!(
            receive(&socket, Duration::from_secs(1)).as_deref(),
            Some("WATCHDOG=1")
        );
        sleep(Duration::from_millis(100));
        watchdog.ping();
        assert_eq!(receive(&socket, Duration::from_millis(50)), None);

        sleep(Duration::from_millis(100));
        watchdog.ping();
        assert_eq!(
            receive(&socket, Duration::from_secs(1)).as_deref(),
            Some("WATCHDOG=1")
        );
    }

    #[test]
    fn blocked_loop_stops_watchdog_pings() {
        let directory = short_directory();
        let (path, socket) = socket(&directory);
        let mut watchdog = SystemdWatchdog::new(Some(path), Some(Duration::from_millis(20)));

        watchdog.ready();
        assert_eq!(
            receive(&socket, Duration::from_secs(1)).as_deref(),
            Some("READY=1")
        );
        watchdog.ping();
        assert_eq!(
            receive(&socket, Duration::from_secs(1)).as_deref(),
            Some("WATCHDOG=1")
        );

        // Цикл «завис»: его больше никто не вызывает.
        sleep(Duration::from_millis(100));
        assert_eq!(receive(&socket, Duration::from_millis(50)), None);
    }

    #[test]
    fn without_notify_socket_everything_is_a_noop() {
        let mut watchdog = SystemdWatchdog::new(None, Some(Duration::from_millis(20)));
        watchdog.ready();
        watchdog.ping();
    }

    /// Часы неподвижны: Instant::now() — только точка отсчёта, ожиданий нет.
    fn base() -> Instant {
        Instant::now()
    }

    #[test]
    fn loop_lag_warns_once_per_episode_and_reports_recovery() {
        let start = base();
        let lag = LoopLag::new(Duration::from_secs(10));
        assert_eq!(
            lag.beat_at(start),
            None,
            "the first beat has no previous turn"
        );
        assert_eq!(lag.beat_at(start + Duration::from_secs(3)), None);

        let event = lag
            .beat_at(start + Duration::from_secs(25))
            .expect("slow turn");
        assert_eq!(
            event,
            LagEvent::Warned {
                lag: Duration::from_secs(22),
                max: Duration::from_secs(22),
            }
        );
        assert_eq!(
            lag.beat_at(start + Duration::from_secs(26)),
            Some(LagEvent::Recovered {
                lag: Duration::from_secs(1),
                max: Duration::from_secs(22),
            }),
            "the first fast turn closes the episode"
        );
        assert_eq!(
            lag.beat_at(start + Duration::from_secs(27)),
            None,
            "a closed episode is not reported again"
        );
    }

    #[test]
    fn loop_lag_reports_one_line_for_a_run_of_slow_turns() {
        let start = base();
        let lag = LoopLag::new(Duration::from_secs(10));
        lag.beat_at(start);
        let mut warned = 0;
        let mut now = start;
        for _ in 0..5 {
            now += Duration::from_secs(12);
            if matches!(lag.beat_at(now), Some(LagEvent::Warned { .. })) {
                warned += 1;
            }
        }
        assert_eq!(warned, 1, "one episode, one warning");
        assert_eq!(lag.max_lag(), Duration::from_secs(12));
        assert_eq!(lag.last_lag(), Duration::from_secs(12));
    }

    #[test]
    fn loop_lag_threshold_is_inclusive_and_the_maximum_keeps_the_worst_turn() {
        let start = base();
        let lag = LoopLag::new(Duration::from_secs(10));
        lag.beat_at(start);
        assert_eq!(
            lag.beat_at(start + Duration::from_secs(10)),
            Some(LagEvent::Warned {
                lag: Duration::from_secs(10),
                max: Duration::from_secs(10),
            }),
            "a turn of exactly the threshold is a lag"
        );
        lag.beat_at(start + Duration::from_secs(11));
        lag.beat_at(start + Duration::from_secs(40));
        assert_eq!(lag.max_lag(), Duration::from_secs(29));
    }

    #[test]
    fn loop_lag_reset_drops_the_baseline_but_keeps_the_worst_turn() {
        let start = base();
        let lag = LoopLag::new(Duration::from_secs(10));
        lag.beat_at(start);
        lag.beat_at(start + Duration::from_secs(30));
        lag.reset();
        assert_eq!(
            lag.beat_at(start + Duration::from_secs(300)),
            None,
            "the gap before the new baseline is not an episode"
        );
        assert_eq!(lag.max_lag(), Duration::from_secs(30));
    }

    #[test]
    fn observer_reports_a_stall_that_the_next_turn_never_reaches() {
        let start = base();
        let lag = LoopLag::new(Duration::from_secs(10));
        lag.beat_at(start);
        lag.beat_at(start + Duration::from_secs(1));
        assert_eq!(
            lag.poll_at(start + Duration::from_secs(9)),
            None,
            "under the threshold the observer is quiet"
        );
        assert_eq!(
            lag.poll_at(start + Duration::from_secs(11)),
            Some(LagEvent::Warned {
                lag: Duration::from_secs(10),
                max: Duration::from_secs(10),
            }),
            "the loop has not turned for the threshold: the observer says so first"
        );
        assert_eq!(
            lag.poll_at(start + Duration::from_secs(30)),
            None,
            "a continuing stall is one episode, one line"
        );
        // Цикл наконец вернулся гораздо позже порога: второй строки про начало нет.
        assert_eq!(lag.beat_at(start + Duration::from_secs(45)), None);
        assert_eq!(
            lag.max_lag(),
            Duration::from_secs(44),
            "the worst turn stays in the maximum"
        );
        assert_eq!(
            lag.poll_at(start + Duration::from_secs(46)),
            None,
            "the observer never closes an episode: a young timestamp right after a slow turn is not recovery"
        );
        assert_eq!(
            lag.beat_at(start + Duration::from_secs(46)),
            Some(LagEvent::Recovered {
                lag: Duration::from_secs(1),
                max: Duration::from_secs(44),
            }),
            "a completed fast turn closes the episode"
        );
    }

    #[test]
    fn alternating_slow_turns_do_not_flip_between_warning_and_recovery() {
        let start = base();
        let lag = LoopLag::new(Duration::from_secs(10));
        lag.beat_at(start);
        let mut now = start;
        let mut warned = 0;
        let mut recovered = 0;
        for _ in 0..4 {
            now += Duration::from_secs(12);
            warned += u32::from(matches!(lag.beat_at(now), Some(LagEvent::Warned { .. })));
            // Наблюдатель просыпается через две секунды после медленного поворота.
            now += Duration::from_secs(2);
            recovered += u32::from(matches!(lag.poll_at(now), Some(LagEvent::Recovered { .. })));
            now -= Duration::from_secs(2);
        }
        assert_eq!(
            (warned, recovered),
            (1, 0),
            "a slow turn is one open episode, not a warning and recovery per pair"
        );
        assert_eq!(
            lag.beat_at(now + Duration::from_secs(1)),
            Some(LagEvent::Recovered {
                lag: Duration::from_secs(1),
                max: Duration::from_secs(12),
            }),
            "only a completed fast turn closes the episode"
        );
    }

    #[test]
    fn memory_scope_names_the_unit_cgroup_behind_the_control_leaf() {
        assert_eq!(
            memory_scope(PathBuf::from(
                "/sys/fs/cgroup/x/canterlot-worker.service/control"
            )),
            PathBuf::from("/sys/fs/cgroup/x/canterlot-worker.service")
        );
        assert_eq!(
            memory_scope(PathBuf::from("/sys/fs/cgroup/x/canterlot-worker.service")),
            PathBuf::from("/sys/fs/cgroup/x/canterlot-worker.service"),
            "without the control leaf the own cgroup is the unit cgroup"
        );
        assert_eq!(
            memory_scope(PathBuf::from("/sys/fs/cgroup")),
            PathBuf::from("/sys/fs/cgroup")
        );
    }

    #[test]
    fn a_deliberate_wait_is_not_a_loop_lag() {
        let start = base();
        let lag = LoopLag::new(Duration::from_secs(10));
        lag.beat_at(start);
        lag.wait_at(start + Duration::from_secs(1), Duration::from_secs(24));
        assert_eq!(
            lag.poll_at(start + Duration::from_secs(25)),
            None,
            "the observer ignores a backoff or a storage wait"
        );
        assert_eq!(
            lag.beat_at(start + Duration::from_secs(25)),
            None,
            "the in-loop gauge ignores the same wait"
        );
        lag.resume_at(start + Duration::from_secs(26));
        assert_eq!(
            lag.max_lag(),
            Duration::ZERO,
            "the deliberate wait never entered the maximum"
        );
        assert_eq!(
            lag.poll_at(start + Duration::from_secs(27)),
            None,
            "the baseline starts again after the wait"
        );
        assert_eq!(
            lag.beat_at(start + Duration::from_secs(28)),
            None,
            "the turn after the wait is fast"
        );
        assert_eq!(lag.max_lag(), Duration::from_secs(2));
    }

    #[test]
    fn a_deliberate_sleep_that_overruns_its_deadline_reports_lag() {
        let start = base();
        let lag = LoopLag::new(Duration::from_secs(10));
        lag.beat_at(start);
        // Пауза переподключения на 20 с: цикл должен проснуться на двадцатой секунде.
        lag.wait_at(start, Duration::from_secs(20));
        assert_eq!(
            lag.poll_at(start + Duration::from_secs(24)),
            None,
            "within the margin the observer is quiet"
        );
        assert_eq!(
            lag.poll_at(start + Duration::from_secs(26)),
            Some(LagEvent::Warned {
                lag: Duration::from_secs(6),
                max: Duration::from_secs(6),
            }),
            "a sleep that outlives its deadline and the margin is a stall"
        );
        assert_eq!(
            lag.beat_at(start + Duration::from_secs(30)),
            None,
            "the episode is already open"
        );
        assert_eq!(
            lag.beat_at(start + Duration::from_secs(31)),
            Some(LagEvent::Recovered {
                lag: Duration::from_secs(1),
                max: Duration::from_secs(10),
            }),
            "the next completed fast turn closes the episode"
        );
    }

    #[test]
    fn a_ten_second_connection_attempt_is_not_a_loop_lag() {
        let start = base();
        let lag = LoopLag::new(Duration::from_secs(10));
        lag.beat_at(start);
        // Неудачная попытка к недоступному хабу занимает весь срок рукопожатия.
        lag.wait_at(start, Duration::from_secs(10));
        assert_eq!(
            lag.poll_at(start + Duration::from_secs(10)),
            None,
            "a responsive worker waiting on an unreachable hub is not lagging"
        );
        assert_eq!(
            lag.beat_at(start + Duration::from_secs(10)),
            None,
            "the attempt returned on time"
        );
        // Зависание всё равно видно: после срока и запаса наблюдатель говорит.
        lag.wait_at(start + Duration::from_secs(10), Duration::from_secs(10));
        assert_eq!(lag.poll_at(start + Duration::from_secs(24)), None);
        assert!(
            matches!(
                lag.poll_at(start + Duration::from_secs(26)),
                Some(LagEvent::Warned { .. })
            ),
            "a frozen connection attempt is reported"
        );
    }
}
