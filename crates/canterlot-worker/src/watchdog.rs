//! Watchdog пользовательской службы systemd и уведомление о готовности.
//!
//! `WATCHDOG=1` шлёт только главный цикл воркера, а не отдельный таймер:
//! если цикл завис, пинги прекращаются и systemd перезапускает службу.
//! Там же, на поворотах цикла, меряется задержка: она пишется в журнал заранее,
//! вместе с памятью cgroup юнита, чтобы перегрузку было видно до перезапуска.
//! Без `NOTIFY_SOCKET` (тесты, ручной запуск) пинги — no-op, а задержки видны.

use std::{
    env,
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Поворот главного цикла дольше этого — задержка, о которой стоит сказать заранее:
/// до срабатывания сторожа остаётся ещё несколько таких поворотов.
pub const LOOP_LAG_WARN: Duration = Duration::from_secs(10);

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

/// Задержка между поворотами главного цикла: сторож шлёт `WATCHDOG=1` только из него,
/// поэтому «цикл не поворачивался» и «пинга не было» — одно и то же событие. Журнал
/// задержек даёт картину до того, как сторож перезапустит службу по-настоящему зависший
/// цикл; сам пинг на отдельный поток не переезжает.
pub struct LoopLag {
    warn_after: Duration,
    last: Option<Instant>,
    in_episode: bool,
    last_lag: Duration,
    max_lag: Duration,
    /// Каталог своей cgroup для памяти в предупреждении; `None` — cgroup v1 или нет пути.
    memory_dir: Option<PathBuf>,
}

impl LoopLag {
    pub fn new(warn_after: Duration) -> Self {
        Self {
            warn_after,
            last: None,
            in_episode: false,
            last_lag: Duration::ZERO,
            max_lag: Duration::ZERO,
            memory_dir: None,
        }
    }

    /// Память какой cgroup показывать рядом с задержкой. Каталог снимается один раз при
    /// старте: это cgroup юнита, в которой живут и воркер, и агентские деревья.
    pub fn with_memory_dir(mut self, directory: Option<PathBuf>) -> Self {
        self.memory_dir = directory;
        self
    }

    /// Новый отсчёт (после `READY=1`): длинный старт до первого поворота не эпизод.
    pub fn reset(&mut self) {
        self.last = None;
        self.in_episode = false;
    }

    /// Отметка поворота с часами снаружи: тесты подают неподвижные `Instant`.
    pub fn beat_at(&mut self, now: Instant) -> Option<LagEvent> {
        let previous = self.last.replace(now)?;
        let lag = now.saturating_duration_since(previous);
        self.last_lag = lag;
        self.max_lag = self.max_lag.max(lag);
        if lag >= self.warn_after {
            // Один эпизод — одна строка: длинная серия медленных поворотов не топит журнал.
            if self.in_episode {
                return None;
            }
            self.in_episode = true;
            return Some(LagEvent::Warned {
                lag,
                max: self.max_lag,
            });
        }
        if self.in_episode {
            self.in_episode = false;
            return Some(LagEvent::Recovered {
                lag,
                max: self.max_lag,
            });
        }
        None
    }

    pub fn beat(&mut self) {
        let Some(event) = self.beat_at(Instant::now()) else {
            return;
        };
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
                lag_ms = millis(lag),
                max_lag_ms = millis(max),
                memory_current_bytes = memory.current_bytes,
                memory_peak_bytes = memory.peak_bytes.unwrap_or(0),
                memory_swap_peak_bytes = memory.swap_peak_bytes.unwrap_or(0),
                "main loop turn took too long"
            ),
            None => tracing::warn!(
                kind = kind,
                lag_ms = millis(lag),
                max_lag_ms = millis(max),
                "main loop turn took too long"
            ),
        }
    }

    pub fn last_lag(&self) -> Duration {
        self.last_lag
    }

    pub fn max_lag(&self) -> Duration {
        self.max_lag
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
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
            });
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

    /// Готовность: после неё systemd ждёт первый пинг не дольше `WatchdogSec`.
    pub fn ready(&mut self) {
        self.notify("READY=1");
        self.last_ping = None;
        self.lag.reset();
    }

    /// Пинг из главного цикла; чаще четверти `WATCHDOG_USEC` не отправляется.
    /// Отметка поворота ставится всегда, даже без `NOTIFY_SOCKET`: задержки видны и при
    /// ручном запуске, и в тестах.
    pub fn ping(&mut self) {
        self.lag.beat();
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
        let mut lag = LoopLag::new(Duration::from_secs(10));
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
        let mut lag = LoopLag::new(Duration::from_secs(10));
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
        let mut lag = LoopLag::new(Duration::from_secs(10));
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
        let mut lag = LoopLag::new(Duration::from_secs(10));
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
}
