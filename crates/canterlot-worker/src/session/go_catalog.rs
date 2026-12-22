//! Фоновое обновление объявлений именованных профилей Go на воркере.
//!
//! Реестр читается без ожидания замка, пробы CLI ограничены по времени и
//! числу, а синхронный построитель объявлений получает только кэш точных
//! закреплений. Новый снимок публикуется после каждого доказанного ответа;
//! смена ревизии сразу убирает старые доказательства.

use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::{
    sync::{Notify, watch},
    task::{AbortHandle, JoinSet},
};

use canterlot_proto::worker::v1::GoLaunchModel;

use crate::{
    adapter::{
        opencode::go_catalog as opencode_catalog,
        pi::{go_catalog as pi_catalog, go_profile as pi_go_profile},
    },
    config::WorkerConfig,
    go_profiles::{GoProfiles, PublicStatus},
    machine::{
        go_catalog::{
            GoCatalogPipeline, GoCatalogProbeRequest, GoCatalogProber, GoCatalogSchedule,
        },
        go_discovery::{
            CatalogEvidence, GoCatalogDiscovery, GoDiscoveryError,
            declarations_from_status_excluding,
        },
    },
    session::catalog::Catalogs,
};

const STATUS_WAIT: Duration = Duration::from_secs(2);

/// Штатный исполнитель проб: настоящие Pi и OpenCode в изолированных
/// каталогах профиля. Наружу возвращает только типизированное доказательство.
pub(super) struct RealGoCatalogProber {
    config: WorkerConfig,
}

impl RealGoCatalogProber {
    pub(super) fn new(config: WorkerConfig) -> Self {
        Self { config }
    }
}

fn pi_evidence(result: Result<Vec<GoLaunchModel>, pi_catalog::PiCatalogError>) -> CatalogEvidence {
    match result {
        Ok(models) => CatalogEvidence::Ready(models),
        Err(error) => {
            tracing::debug!(
                kind = error.code(),
                harness = "pi",
                "named Go catalog probe did not prove a catalog"
            );
            match error {
                pi_catalog::PiCatalogError::Missing => CatalogEvidence::Missing,
                pi_catalog::PiCatalogError::Stale => CatalogEvidence::Stale,
                pi_catalog::PiCatalogError::Uncertain
                | pi_catalog::PiCatalogError::PrivateTmpfsRequired => CatalogEvidence::Uncertain,
            }
        }
    }
}

fn opencode_evidence(
    result: Result<Vec<GoLaunchModel>, opencode_catalog::OpenCodeCatalogError>,
) -> CatalogEvidence {
    match result {
        Ok(models) => CatalogEvidence::Ready(models),
        Err(error) => {
            tracing::debug!(
                kind = error.code(),
                harness = "opencode",
                "named Go catalog probe did not prove a catalog"
            );
            match error {
                opencode_catalog::OpenCodeCatalogError::Missing => CatalogEvidence::Missing,
                opencode_catalog::OpenCodeCatalogError::Stale => CatalogEvidence::Stale,
                opencode_catalog::OpenCodeCatalogError::Uncertain => CatalogEvidence::Uncertain,
            }
        }
    }
}

impl GoCatalogProber for RealGoCatalogProber {
    fn probe<'a>(
        &'a self,
        request: GoCatalogProbeRequest,
    ) -> Pin<Box<dyn Future<Output = CatalogEvidence> + Send + 'a>> {
        Box::pin(async move {
            if self.config.is_usage_only_source(&request.account) {
                return CatalogEvidence::Unsupported;
            }
            let profiles = GoProfiles::new(self.config.data_dir.clone());
            match request.harness.as_str() {
                "pi" => {
                    let Some(cfg) = &self.config.pi else {
                        return CatalogEvidence::Missing;
                    };
                    let runtime_root = match pi_go_profile::runtime_root_from_env(&|name| {
                        std::env::var_os(name)
                    }) {
                        Ok(root) => root,
                        Err(_) => {
                            tracing::debug!(
                                kind = pi_catalog::PiCatalogError::PrivateTmpfsRequired.code(),
                                harness = "pi",
                                "named Pi catalog probe requires a private tmpfs runtime directory"
                            );
                            return CatalogEvidence::Uncertain;
                        }
                    };
                    let result = pi_catalog::probe_named_models(
                        cfg,
                        &profiles,
                        &request.account,
                        &request.profile_id,
                        &request.binding_revision,
                        &runtime_root,
                        &self.config.data_dir,
                    )
                    .await;
                    pi_evidence(result)
                }
                "opencode" => {
                    let Some(cfg) = &self.config.opencode else {
                        return CatalogEvidence::Missing;
                    };
                    let result = opencode_catalog::probe_named_models(
                        cfg,
                        &profiles,
                        &request.account,
                        &request.profile_id,
                        &request.binding_revision,
                        &self.config.data_dir,
                    )
                    .await;
                    opencode_evidence(result)
                }
                _ => CatalogEvidence::Unsupported,
            }
        })
    }
}

async fn load_status_nonblocking(
    profiles: GoProfiles,
    usage_only: BTreeSet<String>,
) -> Result<PublicStatus, ()> {
    let task = tokio::task::spawn_blocking(move || profiles.status_nonblocking(&usage_only));
    match tokio::time::timeout(STATUS_WAIT, task).await {
        Ok(Ok(Ok(status))) => Ok(status),
        _ => Err(()),
    }
}

fn publish_snapshot(
    config: &WorkerConfig,
    catalogs: &Catalogs,
    status: Option<&PublicStatus>,
    discovery: &Arc<dyn GoCatalogDiscovery>,
) {
    let usage_only = config.usage_only_sources();
    let declarations = match status {
        Some(status) => {
            match declarations_from_status_excluding(status, discovery.as_ref(), &usage_only) {
                Ok(declarations) => Some(declarations),
                Err(GoDiscoveryError::OverCapacity) => {
                    tracing::warn!(
                        kind = "go_declarations_over_capacity",
                        "Go profile declarations exceed hub bounds; withholding snapshot"
                    );
                    None
                }
            }
        }
        None => None,
    };
    catalogs.set_go_declarations(config, declarations);
}

/// Начальная публикация до первого подключения: реестр читается без
/// ожидания замка, поэтому пульт и отчёт не зависают на медленном CLI.
pub(super) async fn initial_publish(
    profiles: &GoProfiles,
    config: &WorkerConfig,
    catalogs: &Catalogs,
    pipeline: &Arc<GoCatalogPipeline>,
) {
    let discovery = pipeline.discovery();
    let usage_only = config.usage_only_sources();
    match load_status_nonblocking(profiles.clone(), usage_only).await {
        Ok(status) => {
            let _ = pipeline.reconcile(&status);
            publish_snapshot(config, catalogs, Some(&status), &discovery);
        }
        Err(()) => {
            pipeline.clear();
            tracing::warn!(
                kind = "go_declarations_discovery_failed",
                "Go profile registry unavailable; withholding snapshot"
            );
            publish_snapshot(config, catalogs, None, &discovery);
        }
    }
}

struct RunningProbe {
    instance: u64,
    task_id: tokio::task::Id,
    abort: AbortHandle,
}

struct ProbeTasks {
    set: JoinSet<(GoCatalogProbeRequest, u64, CatalogEvidence)>,
    running: HashMap<GoCatalogProbeRequest, RunningProbe>,
    next_instance: u64,
}

struct JoinedProbe {
    request: GoCatalogProbeRequest,
    evidence: CatalogEvidence,
}

impl ProbeTasks {
    fn new() -> Self {
        Self {
            set: JoinSet::new(),
            running: HashMap::new(),
            next_instance: 1,
        }
    }

    fn len(&self) -> usize {
        self.set.len()
    }

    fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    fn keys(&self) -> BTreeSet<GoCatalogProbeRequest> {
        self.running.keys().cloned().collect()
    }

    fn spawn_due(&mut self, pipeline: &Arc<GoCatalogPipeline>, max_concurrency: usize) {
        if self.set.len() >= max_concurrency {
            return;
        }
        let due = pipeline.due_keys();
        for request in due {
            if self.set.len() >= max_concurrency {
                break;
            }
            if self.running.contains_key(&request) {
                continue;
            }
            let instance = self.next_instance;
            self.next_instance = self.next_instance.wrapping_add(1);
            let pipeline_task = Arc::clone(pipeline);
            let key = request.clone();
            let abort = self.set.spawn(async move {
                let evidence = pipeline_task.probe_once(&key).await;
                (key, instance, evidence)
            });
            let task_id = abort.id();
            self.running.insert(
                request,
                RunningProbe {
                    instance,
                    task_id,
                    abort,
                },
            );
        }
    }

    fn abort_stale(&mut self, desired: &BTreeSet<GoCatalogProbeRequest>) {
        let stale: Vec<GoCatalogProbeRequest> = self
            .running
            .keys()
            .filter(|request| !desired.contains(*request))
            .cloned()
            .collect();
        for request in stale {
            if let Some(run) = self.running.remove(&request) {
                run.abort.abort();
            }
        }
    }

    fn abort_all(&mut self) {
        self.running.clear();
        self.set.abort_all();
    }

    /// Дождаться валидного завершения; отменённые и устаревшие результаты
    /// отбрасываются по идентификатору задачи и экземпляру ключа.
    async fn next(&mut self) -> Option<JoinedProbe> {
        loop {
            let joined = self.set.join_next_with_id().await?;
            match joined {
                Ok((id, (request, instance, evidence))) => {
                    let matches = self
                        .running
                        .get(&request)
                        .is_some_and(|run| run.instance == instance && run.task_id == id);
                    if !matches {
                        continue;
                    }
                    self.running.remove(&request);
                    return Some(JoinedProbe { request, evidence });
                }
                Err(error) => {
                    let id = error.id();
                    let found = self
                        .running
                        .iter()
                        .find_map(|(request, run)| (run.task_id == id).then(|| request.clone()));
                    let Some(request) = found else {
                        continue;
                    };
                    self.running.remove(&request);
                    if error.is_cancelled() {
                        continue;
                    }
                    // Неожиданная паника задачи не должна оставлять ключ занятым.
                    return Some(JoinedProbe {
                        request,
                        evidence: CatalogEvidence::Uncertain,
                    });
                }
            }
        }
    }
}

pub(super) async fn run_refresh_loop(
    pipeline: Arc<GoCatalogPipeline>,
    profiles: GoProfiles,
    config: WorkerConfig,
    catalogs: Arc<Catalogs>,
    schedule: GoCatalogSchedule,
    mut shutdown: watch::Receiver<bool>,
    refresh: Arc<Notify>,
) {
    let watch_interval = schedule.watch_interval.max(Duration::from_millis(10));
    let max_concurrency = schedule.max_concurrency.max(1);
    let usage_only = config.usage_only_sources();
    let mut tasks = ProbeTasks::new();
    let mut had_status = false;
    let mut force = false;
    let mut next_watch = Instant::now();
    loop {
        if *shutdown.borrow() {
            return;
        }
        if Instant::now() >= next_watch {
            let loaded = tokio::select! {
                _ = super::stopped(&mut shutdown) => return,
                result = load_status_nonblocking(profiles.clone(), usage_only.clone()) => result,
            };
            match loaded {
                Ok(status) => {
                    had_status = true;
                    let _ = pipeline.reconcile(&status);
                    let desired = pipeline.desired();
                    tasks.abort_stale(&desired);
                    if force {
                        pipeline.force_refresh();
                        force = false;
                    }
                    let discovery = pipeline.discovery();
                    publish_snapshot(&config, &catalogs, Some(&status), &discovery);
                }
                Err(()) => {
                    pipeline.clear();
                    tasks.abort_all();
                    if had_status {
                        tracing::warn!(
                            kind = "go_declarations_discovery_failed",
                            "Go profile registry unavailable; withholding snapshot"
                        );
                    }
                    had_status = false;
                    let discovery = pipeline.discovery();
                    publish_snapshot(&config, &catalogs, None, &discovery);
                }
            }
            tasks.spawn_due(&pipeline, max_concurrency);
            next_watch = Instant::now() + watch_interval;
        } else {
            tasks.spawn_due(&pipeline, max_concurrency);
        }
        let now = Instant::now();
        let watch_wait = next_watch.saturating_duration_since(now);
        let in_flight_keys = tasks.keys();
        let due_wait = if tasks.len() < max_concurrency {
            pipeline
                .next_due_at_excluding(&in_flight_keys)
                .map(|due| due.saturating_duration_since(now))
        } else {
            None
        };
        let wait = match due_wait {
            Some(due) if due < watch_wait => due,
            _ => watch_wait,
        };
        let mut completed = None;
        let has_tasks = !tasks.is_empty();
        tokio::select! {
            _ = super::stopped(&mut shutdown) => return,
            _ = tokio::time::sleep(wait) => {}
            _ = refresh.notified() => {
                force = true;
                next_watch = Instant::now();
            }
            joined = tasks.next(), if has_tasks => {
                completed = Some(joined);
            }
        }
        let Some(joined) = completed.and_then(|value| value) else {
            continue;
        };
        // Перед публикацией результата сверяем текущие закрепления:
        // устаревшая или удалённая ревизия не должна попасть в снимок.
        let loaded = tokio::select! {
            _ = super::stopped(&mut shutdown) => return,
            result = load_status_nonblocking(profiles.clone(), usage_only.clone()) => result,
        };
        match loaded {
            Ok(status) => {
                had_status = true;
                let changed = pipeline.reconcile(&status);
                let desired = pipeline.desired();
                tasks.abort_stale(&desired);
                if changed {
                    let discovery = pipeline.discovery();
                    publish_snapshot(&config, &catalogs, Some(&status), &discovery);
                }
                if pipeline.finish(joined.request, joined.evidence) {
                    let discovery = pipeline.discovery();
                    publish_snapshot(&config, &catalogs, Some(&status), &discovery);
                }
                next_watch = Instant::now() + watch_interval;
                tasks.spawn_due(&pipeline, max_concurrency);
            }
            Err(()) => {
                pipeline.clear();
                tasks.abort_all();
                if had_status {
                    tracing::warn!(
                        kind = "go_declarations_discovery_failed",
                        "Go profile registry unavailable; withholding snapshot"
                    );
                }
                had_status = false;
                let discovery = pipeline.discovery();
                publish_snapshot(&config, &catalogs, None, &discovery);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready(models: Vec<String>) -> CatalogEvidence {
        CatalogEvidence::Ready(
            models
                .into_iter()
                .map(|model| GoLaunchModel {
                    model,
                    efforts: vec!["medium".into(), "high".into()],
                    default_effort: "medium".into(),
                })
                .collect(),
        )
    }
    use crate::{
        go_profiles::{PublicProfile, PublicStatus},
        machine::go_catalog::{
            GoCatalogPipeline, GoCatalogProbeRequest, GoCatalogProber, GoCatalogSchedule,
        },
    };
    use std::{
        future::Future,
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };
    use tokio::sync::mpsc;
    use uuid::Uuid;

    fn status() -> PublicStatus {
        PublicStatus {
            profiles: vec![PublicProfile {
                account: "same".into(),
                profile_id: Uuid::now_v7().to_string(),
                binding_revision: Uuid::now_v7().to_string(),
                harnesses: vec!["pi".into()],
                extra_usage_off_confirmed: true,
                distinct_quota_confirmed: true,
                source_state: "ok".into(),
                provider_access: "unverified".into(),
                activation: "disabled".into(),
            }],
        }
    }

    fn schedule() -> GoCatalogSchedule {
        GoCatalogSchedule {
            watch_interval: Duration::from_millis(20),
            refresh_interval: Duration::from_secs(60),
            retry_delays: vec![Duration::from_millis(20)],
            probe_timeout: Duration::from_secs(1),
            max_concurrency: 2,
        }
    }

    struct SequenceProber {
        calls: AtomicUsize,
        completed: mpsc::UnboundedSender<usize>,
    }

    impl GoCatalogProber for SequenceProber {
        fn probe<'a>(
            &'a self,
            _request: GoCatalogProbeRequest,
        ) -> Pin<Box<dyn Future<Output = CatalogEvidence> + Send + 'a>> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let completed = self.completed.clone();
            Box::pin(async move {
                let _ = completed.send(call);
                ready(vec![format!("opencode-go/m{call}")])
            })
        }
    }

    #[tokio::test]
    async fn same_key_readd_ignores_buffered_old_completion_and_keeps_new_handle() {
        let (completed_tx, mut completed_rx) = mpsc::unbounded_channel();
        let pipeline = Arc::new(
            GoCatalogPipeline::new(Arc::new(SequenceProber {
                calls: AtomicUsize::new(0),
                completed: completed_tx,
            }))
            .with_schedule(schedule()),
        );
        let status = status();
        assert!(pipeline.reconcile(&status));
        let mut tasks = ProbeTasks::new();
        tasks.spawn_due(&pipeline, 2);
        assert_eq!(completed_rx.recv().await, Some(1));
        // Старый результат уже готов и лежит в JoinSet, но ещё не обработан.
        tasks.abort_all();
        tasks.spawn_due(&pipeline, 2);
        assert_eq!(completed_rx.recv().await, Some(2));
        let joined = tokio::time::timeout(Duration::from_secs(1), tasks.next())
            .await
            .expect("next bounded")
            .expect("new completion arrives");
        assert_eq!(joined.evidence, ready(vec!["opencode-go/m2".into()]));
        assert!(tasks.running.is_empty());
        let drained = tokio::time::timeout(Duration::from_secs(1), tasks.next())
            .await
            .expect("drain bounded");
        assert!(drained.is_none());
    }

    struct SignalDrop(Option<mpsc::UnboundedSender<()>>);

    impl Drop for SignalDrop {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    struct PendingDropProber {
        started: mpsc::UnboundedSender<()>,
        cancelled: mpsc::UnboundedSender<()>,
    }

    impl GoCatalogProber for PendingDropProber {
        fn probe<'a>(
            &'a self,
            _request: GoCatalogProbeRequest,
        ) -> Pin<Box<dyn Future<Output = CatalogEvidence> + Send + 'a>> {
            let started = self.started.clone();
            let cancelled = self.cancelled.clone();
            Box::pin(async move {
                let _signal = SignalDrop(Some(cancelled));
                let _ = started.send(());
                std::future::pending::<CatalogEvidence>().await
            })
        }
    }

    #[tokio::test]
    async fn dropping_coordinator_aborts_child_and_runs_probe_drop() {
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let (cancelled_tx, mut cancelled_rx) = mpsc::unbounded_channel();
        let pipeline = Arc::new(
            GoCatalogPipeline::new(Arc::new(PendingDropProber {
                started: started_tx,
                cancelled: cancelled_tx,
            }))
            .with_schedule(schedule()),
        );
        assert!(pipeline.reconcile(&status()));
        let mut tasks = ProbeTasks::new();
        tasks.spawn_due(&pipeline, 1);
        tokio::time::timeout(Duration::from_secs(1), started_rx.recv())
            .await
            .expect("child starts")
            .expect("started signal");
        drop(tasks);
        tokio::time::timeout(Duration::from_secs(1), cancelled_rx.recv())
            .await
            .expect("child future dropped on coordinator drop")
            .expect("cancel signal");
    }
}
