use sqlx::PgPool;
use tokio::{sync::mpsc, sync::watch, task::JoinHandle};
use uuid::Uuid;

use crate::{config::HubTimers, dispatcher, machine_info, outbox, session::Registry};

pub struct BackgroundDeps {
    pub pool: PgPool,
    pub registry: Registry,
    pub timers: HubTimers,
    pub dispatch_rx: mpsc::Receiver<Uuid>,
    pub scheduler: crate::scheduler::Scheduler,
    pub activity: crate::config::ActivityConfig,
    pub hibernate: crate::hibernate::HibernateConfig,
    pub presence: crate::presence::Presence,
    pub machines: crate::config::MachinesConfig,
    pub session_tools: crate::config::SessionToolsConfig,
    /// `[jobs]`: запас перед потерей задачи на месте.
    pub jobs: crate::config::JobsConfig,
    /// Выключатель `[orchestrator.nudge]`: шлюз автопинка в проекторе цели.
    pub nudge_enabled: bool,
    /// Порог `[orchestrator].lease_warn_hold_minutes`.
    pub lease_warn_hold: std::time::Duration,
    /// Сборщик вложений; `None` у служебных стендов без хранилища.
    pub attachments: Option<(
        std::sync::Arc<dyn crate::attachments::BlobStore>,
        crate::config::AttachmentsConfig,
    )>,
    /// Отправитель пушей владельцу; `None`, когда `[notify.gotify]` не задан.
    pub owner_push: Option<crate::notify::Sender>,
    /// Опрос страниц статуса провайдеров; `None` — выключен (и у тестовых стендов).
    pub provider_status: Option<crate::config::ProviderStatusConfig>,
    /// `[model_benchmarks]` вместе с прочитанным ключом и каналом ручных обновлений;
    /// без ключа ничего не делает.
    pub model_benchmarks: Option<(
        crate::config::ModelBenchmarksConfig,
        tokio::sync::mpsc::Receiver<crate::model_benchmarks::RefreshRequest>,
    )>,
    /// Проверка новых выпусков; `None` — выключена или установка не compose.
    pub release_check: Option<std::sync::Arc<crate::updates::Checker>>,
    /// Служба облачных окон; `None` без `[runners.cloud]` (и у тестовых стендов).
    pub cloud: Option<std::sync::Arc<crate::cloud::service::CloudService>>,
    /// Готовность службы секретов: `true` после стартового восстановления и
    /// сверки. В бою `None`; тестовый стенд ждёт сигнал, чтобы не гоняться
    /// со стартовой работой за одни и те же строки.
    pub secrets_ready: Option<watch::Sender<bool>>,
    /// Фоновый прямой опрос Go; `None` в производстве до совместной приёмки.
    pub go_usage_poll: Option<crate::go_usage::GoUsageBackground>,
}

/// Аварийно остановился сам надзор за службой. Сбои отдельных попыток он обрабатывает внутри.
#[derive(Debug, PartialEq, Eq)]
pub struct ServiceFailed(pub &'static str);

pub struct Background {
    signal: watch::Sender<bool>,
    tasks: Vec<(&'static str, JoinHandle<()>)>,
    bus: crate::bus::EventBus,
}

impl Background {
    pub fn start(deps: BackgroundDeps) -> Self {
        let (signal, stopped) = watch::channel(false);
        let BackgroundDeps {
            pool,
            registry,
            timers,
            dispatch_rx,
            scheduler,
            activity,
            hibernate,
            presence,
            machines,
            session_tools,
            jobs,
            nudge_enabled,
            lease_warn_hold,
            attachments,
            owner_push,
            provider_status,
            model_benchmarks,
            release_check,
            cloud,
            secrets_ready,
            go_usage_poll,
        } = deps;
        let limits = scheduler.limits_config().clone();
        let named_authority = scheduler.named_authority();
        let bus = crate::bus::EventBus::spawn(pool.clone(), stopped.clone());
        let mut tasks = vec![
            (
                "activity_task_error",
                tokio::spawn(crate::activity::run(
                    pool.clone(),
                    bus.clone(),
                    activity,
                    machines.clone(),
                    nudge_enabled,
                    stopped.clone(),
                )),
            ),
            (
                "hibernate_task_error",
                tokio::spawn(crate::hibernate::run(
                    pool.clone(),
                    presence,
                    hibernate.sweep,
                    hibernate.startup_grace,
                    stopped.clone(),
                )),
            ),
            (
                "maintenance_task_error",
                tokio::spawn(scheduler.clone().run_maintenance(stopped.clone())),
            ),
            (
                "scheduler_task_error",
                tokio::spawn(scheduler.run(stopped.clone())),
            ),
            (
                "outbox_task_error",
                tokio::spawn(outbox::run_with_limits_and_authority(
                    pool.clone(),
                    registry.clone(),
                    timers.clone(),
                    limits.clone(),
                    named_authority.clone(),
                    stopped.clone(),
                )),
            ),
            (
                "machine_status_task_error",
                tokio::spawn(machine_info::run_status_projection(
                    pool.clone(),
                    registry.clone(),
                    stopped.clone(),
                )),
            ),
            (
                "opencode_login_task_error",
                tokio::spawn(crate::opencode_login::run(
                    pool.clone(),
                    registry.clone(),
                    stopped.clone(),
                )),
            ),
            (
                "machine_outage_task_error",
                tokio::spawn(crate::session_tools::outage::run(
                    pool.clone(),
                    session_tools.clone(),
                    stopped.clone(),
                )),
            ),
            (
                "machine_disk_task_error",
                tokio::spawn(crate::session_tools::disk::run(
                    pool.clone(),
                    machines,
                    stopped.clone(),
                )),
            ),
            (
                "lease_long_hold_task_error",
                tokio::spawn(crate::leases::run_long_hold(
                    pool.clone(),
                    lease_warn_hold,
                    stopped.clone(),
                )),
            ),
            (
                "dispatcher_task_error",
                tokio::spawn(dispatcher::run_with_limits_and_authority(
                    pool.clone(),
                    registry.clone(),
                    dispatch_rx,
                    timers,
                    limits,
                    named_authority.clone(),
                    stopped.clone(),
                )),
            ),
            (
                "inplace_jobs_task_error",
                tokio::spawn(crate::inplace_jobs::sweep::run(
                    pool.clone(),
                    registry.clone(),
                    jobs,
                    stopped.clone(),
                )),
            ),
            (
                "secret_requests_task_error",
                tokio::spawn(crate::secrets::run(
                    pool.clone(),
                    registry.clone(),
                    stopped.clone(),
                    secrets_ready,
                )),
            ),
        ];
        if let Some(sender) = owner_push {
            tasks.push((
                "owner_push_task_error",
                tokio::spawn(crate::notify::run(pool.clone(), sender, stopped.clone())),
            ));
        }
        if let Some(service) = cloud {
            tasks.push((
                "cloud_windows_task_error",
                tokio::spawn(service.run(stopped.clone())),
            ));
        }
        if let Some(config) = provider_status.filter(|config| config.enabled) {
            tasks.push((
                "provider_status_task_error",
                tokio::spawn(crate::provider_status::run(
                    pool.clone(),
                    config,
                    stopped.clone(),
                )),
            ));
        }
        if let Some((config, refresh)) = model_benchmarks.filter(|(config, _)| config.enabled()) {
            tasks.push((
                "model_benchmarks_task_error",
                tokio::spawn(crate::model_benchmarks::run(
                    pool.clone(),
                    config,
                    refresh,
                    stopped.clone(),
                )),
            ));
        }
        if let Some(checker) = release_check.filter(|checker| checker.enabled()) {
            tasks.push((
                "release_check_task_error",
                tokio::spawn(checker.run(stopped.clone())),
            ));
        }
        if let Some(go_usage) = go_usage_poll {
            let scheduler = crate::go_usage::GoUsageScheduler::new(
                pool.clone(),
                registry.clone(),
                go_usage.limits,
                go_usage.restore_generation,
                go_usage.config,
            );
            tasks.push((
                "go_usage_poll_task_error",
                tokio::spawn(scheduler.run(stopped.clone())),
            ));
        }
        if let Some((store, config)) = attachments {
            tasks.push((
                "attachment_gc_task_error",
                tokio::spawn(crate::attachments::gc::run(pool, store, config, stopped)),
            ));
        }
        Self { signal, tasks, bus }
    }

    /// Останавливает все службы и дожидается каждой; ошибка называет первую упавшую.
    pub async fn stop(self) -> Result<(), ServiceFailed> {
        let _ = self.signal.send(true);
        let mut failed = None;
        for (name, task) in self.tasks {
            if task.await.is_err() && failed.is_none() {
                failed = Some(ServiceFailed(name));
            }
        }
        if self.bus.join_listener().await.is_err() && failed.is_none() {
            failed = Some(ServiceFailed("event_bus_task_error"));
        }
        failed.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
pub(crate) mod tests;
