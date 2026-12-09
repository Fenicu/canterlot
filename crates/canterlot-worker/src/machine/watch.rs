//! Сторож машины: фоновый поток с наименьшим приоритетом меряет кэши сборки,
//! отчёт `MachineWatch` собирается из готового кэша и одного прохода по `/proc`.

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use canterlot_proto::worker::v1::{DiskHotspot, MachineWatch};

use super::{hotspots::HotspotCache, leaks};

/// Срок поиска кэшей за проход и срок замеров размеров.
const DISCOVER_BUDGET: Duration = Duration::from_secs(20);
const MEASURE_BUDGET: Duration = Duration::from_secs(300);
/// Короткий проход раз в 5 минут, полный перемер раз в час.
pub const SHORT_PASS: Duration = Duration::from_secs(300);
const FULL_PASS: Duration = Duration::from_secs(3600);
/// Короткоживущий воркер (тесты, перезапуск) диск не обходит.
const FIRST_PASS_DELAY: Duration = Duration::from_secs(60);
/// Столько сборки вне очереди должны прожить, чтобы о них стоило предупредить.
pub const UNLEASED_WARN_AFTER: Duration = Duration::from_secs(120);

/// Что нужно от хранилища исполнений для правила утечки.
#[derive(Clone, Debug, Default)]
pub struct WatchRecords {
    /// Отпущенные записи принадлежности этого воркера.
    pub released: HashSet<String>,
    /// Живые участники исполнений: `(pid, start_ticks)`.
    pub live: HashSet<(u32, u64)>,
}

pub struct Watchdog {
    hotspots: Arc<Mutex<Vec<DiskHotspot>>>,
    worktree_root: PathBuf,
    roots: Vec<PathBuf>,
    started: Mutex<Option<mpsc::Sender<()>>>,
    proc_root: PathBuf,
    /// Ёмкость очереди сборок: больше этого числа сборок вне очереди — перебор.
    lease_slots: u32,
    /// Эпизод перебора уже назван в журнале: одна строка на эпизод.
    unleased_warned: Mutex<bool>,
}

impl Watchdog {
    pub fn new(worktree_root: PathBuf, hotspot_roots: Vec<PathBuf>, lease_slots: u32) -> Self {
        Self {
            hotspots: Arc::default(),
            worktree_root,
            roots: hotspot_roots,
            started: Mutex::new(None),
            proc_root: PathBuf::from("/proc"),
            lease_slots: lease_slots.max(1),
            unleased_warned: Mutex::new(false),
        }
    }

    /// Поток замеров запускается при первом согласовании `watchdog_v1` и живёт, пока
    /// жив сторож: отправитель в нём, поток кончается, когда канал закрыт.
    pub fn ensure_started(&self) {
        let mut started = self.started.lock().expect("watch start lock");
        if started.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel::<()>();
        let hotspots = self.hotspots.clone();
        let mut cache = HotspotCache::new(self.worktree_root.clone(), self.roots.clone());
        let spawned = std::thread::Builder::new()
            .name("canterlot-watch".into())
            .spawn(move || {
                lower_priority();
                if matches!(
                    rx.recv_timeout(FIRST_PASS_DELAY),
                    Err(mpsc::RecvTimeoutError::Disconnected)
                ) {
                    return;
                }
                let mut full_at: Option<Instant> = None;
                loop {
                    let full = full_at.is_none_or(|at| at.elapsed() >= FULL_PASS);
                    if full {
                        full_at = Some(Instant::now());
                    }
                    cache.refresh(full, DISCOVER_BUDGET, MEASURE_BUDGET);
                    *hotspots.lock().expect("hotspots lock") = cache.hotspots();
                    if matches!(
                        rx.recv_timeout(SHORT_PASS),
                        Err(mpsc::RecvTimeoutError::Disconnected)
                    ) {
                        return;
                    }
                }
            });
        match spawned {
            Ok(_) => *started = Some(tx),
            Err(error) => tracing::warn!(reason = %error, "watchdog thread failed to start"),
        }
    }

    pub fn hotspots(&self) -> Vec<DiskHotspot> {
        self.hotspots.lock().expect("hotspots lock").clone()
    }

    /// Отчёт: кэш размеров плюс проход по процессам. Блокирующий: вызывать из
    /// `spawn_blocking`.
    pub fn observe(&self, records: &WatchRecords) -> MachineWatch {
        let (leaked, unleased_count, sustained) = match leaks::process_table(&self.proc_root) {
            Ok(all) => {
                let uptime = leaks::uptime_ticks(&self.proc_root).unwrap_or(0);
                let ticks = rustix::param::clock_ticks_per_second();
                (
                    leaks::leaked(&all, &records.released, &records.live, uptime, ticks),
                    leaks::unleased_count(&all),
                    leaks::unleased_roots_older_than(&all, uptime, ticks, UNLEASED_WARN_AFTER),
                )
            }
            Err(error) => {
                tracing::warn!(reason = %error, "process scan failed");
                (Vec::new(), 0, 0)
            }
        };
        self.report_unleased(sustained);
        MachineWatch {
            hotspots: self.hotspots(),
            leaked,
            unleased_count,
            observed_at_ms: super::now_ms(),
        }
    }

    /// Одна строка на эпизод перебора и одна на возврат: длинная серия медленных
    /// проходов журнал не топит. Проверка идёт с проходом сторожа (раз в 5 минут).
    fn report_unleased(&self, sustained: u32) {
        let mut warned = self.unleased_warned.lock().expect("unleased lock");
        match unleased_alert(&mut warned, sustained, self.lease_slots) {
            Some(true) => tracing::warn!(
                kind = "unleased_builds",
                count = sustained,
                lease_slots = self.lease_slots,
                min_age_s = UNLEASED_WARN_AFTER.as_secs(),
                "builds run outside the lease queue"
            ),
            Some(false) => tracing::warn!(
                kind = "unleased_builds_recovered",
                lease_slots = self.lease_slots,
                "builds outside the lease queue are gone"
            ),
            None => {}
        }
    }
}

/// Пора сказать о переборе или о его конце. `true` — начался эпизод, `false` — кончился.
fn unleased_alert(warned: &mut bool, sustained: u32, lease_slots: u32) -> Option<bool> {
    if sustained > lease_slots.max(1) {
        if *warned {
            return None;
        }
        *warned = true;
        return Some(true);
    }
    std::mem::take(warned).then_some(false)
}

/// Наименьший приоритет процессора у этого потока. Ввод-вывод без своего класса
/// планировщик выводит из приоритета процессора (best-effort 7), отдельный
/// `ioprio_set` без небезопасного кода недоступен.
fn lower_priority() {
    let tid = rustix::thread::gettid();
    if let Err(error) = rustix::process::setpriority_process(Some(tid), 19) {
        tracing::debug!(reason = %error, "watchdog thread keeps its priority");
    }
}

/// Пересёк ли минимум свободного места порог вниз. Первый замер ниже порога тоже
/// пересечение: хаб мог открыть эпизод без отчёта.
pub fn crossed_below(previous_above: Option<bool>, free: u64, warn: u64) -> (bool, bool) {
    let above = free > warn;
    (!above && previous_above != Some(false), above)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crossing_fires_once_per_descent() {
        let warn = 30;
        let (fire, above) = crossed_below(None, 40, warn);
        assert!(!fire);
        let (fire, above) = crossed_below(Some(above), 20, warn);
        assert!(fire);
        let (fire, above) = crossed_below(Some(above), 10, warn);
        assert!(!fire, "still below");
        let (fire, above) = crossed_below(Some(above), 35, warn);
        assert!(!fire);
        let (fire, _) = crossed_below(Some(above), 25, warn);
        assert!(fire, "second descent");
        assert!(crossed_below(None, 5, warn).0, "first sample below");
    }

    #[test]
    fn unleased_alert_fires_once_per_episode_and_once_on_recovery() {
        let mut warned = false;
        assert_eq!(
            unleased_alert(&mut warned, 2, 2),
            None,
            "not more than the slots"
        );
        assert_eq!(unleased_alert(&mut warned, 3, 2), Some(true));
        assert_eq!(
            unleased_alert(&mut warned, 4, 2),
            None,
            "one line per episode"
        );
        assert_eq!(unleased_alert(&mut warned, 2, 2), Some(false));
        assert_eq!(
            unleased_alert(&mut warned, 2, 2),
            None,
            "no second recovery line"
        );
        assert_eq!(
            unleased_alert(&mut warned, 3, 2),
            Some(true),
            "a new episode fires again"
        );
    }
}
