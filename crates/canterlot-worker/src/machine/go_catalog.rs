//! Асинхронный сбор доказательств каталога для именованных профилей Go.
//!
//! Синхронный построитель объявлений читает только кэш точных привязок; запуск
//! CLI идёт в отдельном ограниченном конвейере и не задерживает пульт и отчёт.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::{
    config::WorkerConfig,
    go_profiles::PublicStatus,
    machine::go_discovery::{
        CatalogEvidence, GoCatalogDiscovery, GoProfileDescriptor, HarnessCatalogEvidence,
        allowed_harnesses, valid_profile_shape,
    },
};

/// Запрос пробы одного харнесса одного точного закрепления профиля.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GoCatalogProbeRequest {
    pub account: String,
    pub profile_id: String,
    pub binding_revision: String,
    pub harness: String,
}

/// Доверенный исполнитель пробы; возвращает только типизированное доказательство.
pub trait GoCatalogProber: Send + Sync {
    fn probe<'a>(
        &'a self,
        request: GoCatalogProbeRequest,
    ) -> Pin<Box<dyn Future<Output = CatalogEvidence> + Send + 'a>>;
}

/// Расписание фонового обновления каталогов именованных профилей.
#[derive(Clone, Debug)]
pub struct GoCatalogSchedule {
    pub watch_interval: Duration,
    pub refresh_interval: Duration,
    pub retry_delays: Vec<Duration>,
    pub probe_timeout: Duration,
    pub max_concurrency: usize,
}

impl GoCatalogSchedule {
    pub fn for_config(config: &WorkerConfig) -> Self {
        Self {
            watch_interval: Duration::from_secs(5),
            refresh_interval: config.machine.catalog_refresh_interval(),
            retry_delays: vec![
                Duration::from_secs(15),
                Duration::from_secs(30),
                Duration::from_secs(60),
                Duration::from_secs(300),
                Duration::from_secs(300),
            ],
            probe_timeout: Duration::from_secs(120),
            max_concurrency: 2,
        }
    }
}

#[derive(Clone)]
struct CacheEntry {
    evidence: CatalogEvidence,
    attempts: u32,
    next_at: Instant,
    valid_until: Instant,
}

/// Желаемые ключи проб для текущего снимка реестра: только исправные
/// источники и разрешённые харнессы без синтеза лишних запусков.
pub fn desired_requests(status: &PublicStatus) -> BTreeSet<GoCatalogProbeRequest> {
    desired_requests_excluding(status, &BTreeSet::new())
}

fn desired_requests_excluding(
    status: &PublicStatus,
    usage_only: &BTreeSet<String>,
) -> BTreeSet<GoCatalogProbeRequest> {
    let mut desired = BTreeSet::new();
    for profile in &status.profiles {
        if profile.source_state != "ok"
            || !valid_profile_shape(profile)
            || usage_only.contains(&profile.account)
        {
            continue;
        }
        for harness in allowed_harnesses(profile) {
            desired.insert(GoCatalogProbeRequest {
                account: profile.account.clone(),
                profile_id: profile.profile_id.clone(),
                binding_revision: profile.binding_revision.clone(),
                harness,
            });
        }
    }
    desired
}

#[derive(Default)]
struct CacheState {
    desired: BTreeSet<GoCatalogProbeRequest>,
    entries: BTreeMap<GoCatalogProbeRequest, CacheEntry>,
}

/// Общий конвейер проб и кэш доказательств.
pub struct GoCatalogPipeline {
    state: Arc<Mutex<CacheState>>,
    prober: Arc<dyn GoCatalogProber>,
    schedule: GoCatalogSchedule,
    usage_only: BTreeSet<String>,
}

impl GoCatalogPipeline {
    pub fn new(prober: Arc<dyn GoCatalogProber>) -> Self {
        Self {
            state: Arc::new(Mutex::new(CacheState::default())),
            prober,
            schedule: GoCatalogSchedule {
                watch_interval: Duration::from_secs(5),
                refresh_interval: Duration::from_secs(600),
                retry_delays: vec![Duration::from_secs(15)],
                probe_timeout: Duration::from_secs(120),
                max_concurrency: 2,
            },
            usage_only: BTreeSet::new(),
        }
    }

    pub fn with_usage_only_sources(mut self, usage_only: BTreeSet<String>) -> Self {
        self.usage_only = usage_only;
        self
    }

    pub fn with_schedule(mut self, schedule: GoCatalogSchedule) -> Self {
        self.schedule = schedule;
        self
    }

    pub fn schedule(&self) -> &GoCatalogSchedule {
        &self.schedule
    }

    pub fn discovery(&self) -> Arc<dyn GoCatalogDiscovery> {
        Arc::new(CachedGoCatalogDiscovery {
            state: Arc::clone(&self.state),
            usage_only: self.usage_only.clone(),
        })
    }

    /// Сверить желаемый набор с текущим снимком реестра: устаревшие ревизии
    /// и удалённые профили теряют доказательства немедленно.
    pub fn reconcile(&self, status: &PublicStatus) -> bool {
        let desired = desired_requests_excluding(status, &self.usage_only);
        let mut state = self.state.lock().expect("go catalog cache lock");
        let desired_changed = state.desired != desired;
        let before_entries = state.entries.len();
        state.entries.retain(|request, _| desired.contains(request));
        let removed = before_entries != state.entries.len();
        state.desired = desired;
        desired_changed || removed
    }

    pub fn clear(&self) {
        let mut state = self.state.lock().expect("go catalog cache lock");
        state.desired.clear();
        state.entries.clear();
    }

    /// Принудительно перепроверить все желаемые ключи вне очереди повтора.
    pub fn force_refresh(&self) {
        let now = Instant::now();
        let mut state = self.state.lock().expect("go catalog cache lock");
        for entry in state.entries.values_mut() {
            entry.next_at = now;
        }
    }

    pub fn desired(&self) -> BTreeSet<GoCatalogProbeRequest> {
        self.state
            .lock()
            .expect("go catalog cache lock")
            .desired
            .clone()
    }

    pub fn due_keys(&self) -> Vec<GoCatalogProbeRequest> {
        let now = Instant::now();
        let state = self.state.lock().expect("go catalog cache lock");
        state
            .desired
            .iter()
            .filter(|request| {
                state
                    .entries
                    .get(*request)
                    .is_none_or(|entry| now >= entry.next_at)
            })
            .cloned()
            .collect()
    }

    /// Ближайший срок обновления среди желаемых ключей вне текущих проб.
    pub fn next_due_at_excluding(
        &self,
        in_flight: &BTreeSet<GoCatalogProbeRequest>,
    ) -> Option<Instant> {
        let now = Instant::now();
        let state = self.state.lock().expect("go catalog cache lock");
        state
            .desired
            .iter()
            .filter(|request| !in_flight.contains(*request))
            .map(|request| {
                state
                    .entries
                    .get(request)
                    .map_or(now, |entry| entry.next_at)
            })
            .min()
    }

    pub fn finish(&self, request: GoCatalogProbeRequest, evidence: CatalogEvidence) -> bool {
        let mut state = self.state.lock().expect("go catalog cache lock");
        if !state.desired.contains(&request) {
            return false;
        }
        let now = Instant::now();
        let previous = state
            .entries
            .get(&request)
            .map(|entry| entry.evidence.clone());
        let attempts = state
            .entries
            .get(&request)
            .map_or(0, |entry| entry.attempts);
        let (attempts, next_at, valid_until) = if matches!(evidence, CatalogEvidence::Ready(_)) {
            let next_at = now + self.schedule.refresh_interval;
            (0, next_at, next_at + self.schedule.probe_timeout)
        } else {
            let attempts = attempts.saturating_add(1);
            let delay = self
                .schedule
                .retry_delays
                .get((attempts as usize).saturating_sub(1))
                .or_else(|| self.schedule.retry_delays.last())
                .copied()
                .unwrap_or_else(|| Duration::from_secs(60));
            (attempts, now + delay, now)
        };
        let changed = previous.as_ref() != Some(&evidence);
        state.entries.insert(
            request,
            CacheEntry {
                evidence,
                attempts,
                next_at,
                valid_until,
            },
        );
        changed
    }

    pub async fn probe_once(&self, request: &GoCatalogProbeRequest) -> CatalogEvidence {
        match tokio::time::timeout(
            self.schedule.probe_timeout,
            self.prober.probe(request.clone()),
        )
        .await
        {
            Ok(evidence) => evidence,
            Err(_) => CatalogEvidence::Uncertain,
        }
    }

    /// Выполнить все назревшие пробы с ограничением одновременности. Каждый
    /// новый результат публикуется сразу, не дожидаясь медленных соседей.
    pub async fn run_due(self: &Arc<Self>, on_update: impl Fn()) -> usize {
        let keys = self.due_keys();
        if keys.is_empty() {
            return 0;
        }
        let limit = self.schedule.max_concurrency.max(1);
        let mut keys = keys.into_iter();
        let mut set = tokio::task::JoinSet::new();
        let mut changed = 0usize;
        loop {
            while set.len() < limit {
                let Some(request) = keys.next() else {
                    break;
                };
                let pipeline = Arc::clone(self);
                set.spawn(async move {
                    let evidence = pipeline.probe_once(&request).await;
                    (request, evidence)
                });
            }
            let Some(joined) = set.join_next().await else {
                break;
            };
            if let Ok((request, evidence)) = joined
                && self.finish(request, evidence)
            {
                changed += 1;
                on_update();
            }
        }
        changed
    }
}

struct CachedGoCatalogDiscovery {
    state: Arc<Mutex<CacheState>>,
    usage_only: BTreeSet<String>,
}

impl GoCatalogDiscovery for CachedGoCatalogDiscovery {
    fn evidence(&self, profile: &GoProfileDescriptor) -> Vec<HarnessCatalogEvidence> {
        profile
            .harnesses
            .iter()
            .map(|harness| {
                let evidence =
                    if profile.source_state != "ok" || self.usage_only.contains(&profile.account) {
                        CatalogEvidence::Stale
                    } else {
                        let request = GoCatalogProbeRequest {
                            account: profile.account.clone(),
                            profile_id: profile.profile_id.clone(),
                            binding_revision: profile.binding_revision.clone(),
                            harness: harness.clone(),
                        };
                        let state = self.state.lock().expect("go catalog cache lock");
                        if state.desired.contains(&request) {
                            state
                                .entries
                                .get(&request)
                                .map_or(CatalogEvidence::Stale, |entry| {
                                    if matches!(entry.evidence, CatalogEvidence::Ready(_))
                                        && Instant::now() >= entry.valid_until
                                    {
                                        CatalogEvidence::Stale
                                    } else {
                                        entry.evidence.clone()
                                    }
                                })
                        } else {
                            CatalogEvidence::Stale
                        }
                    };
                HarnessCatalogEvidence {
                    harness: harness.clone(),
                    evidence,
                }
            })
            .collect()
    }
}
