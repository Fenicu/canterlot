//! `canterlot updater serve`: самопроверка, сокет для хаба, проверки и передача
//! пересоздания стека отдельному helper-контейнеру. От хаба приходят только версии.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use chrono::Utc;
use rustix::fs::{FlockOperation, flock};
use serde::Serialize;
use tokio::sync::Mutex;
use url::Url;
use uuid::Uuid;

use crate::{
    cli::Version,
    error::CtlError,
    release::{self, ReleaseSource},
    tls,
    updater::{
        HELPER_STATE, RELEASE_FILES,
        docker::{Docker, Invocation},
        preflight::{self, ComposeConfig, Refusal, SelfCheck, codes},
        record::{self, RunRecord, State},
    },
};

pub const MAX_SUMS_BYTES: usize = 1024 * 1024;
pub const MAX_COMPOSE_BYTES: usize = 1024 * 1024;
/// Предел текста helper-контейнера: он живёт до следующего прогона.
pub const HELPER_START_TIMEOUT: Duration = Duration::from_secs(2 * 60);
pub const IMAGE_PULL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Предел синхронной подготовки до ответа: хаб ждёт `/apply` 120 с, после чего
/// закрывает соединение и отменяет обработчик. Ответить своим кодом нужно раньше.
pub const PREPARE_TIMEOUT: Duration = Duration::from_secs(100);
/// Новый код записи: образ helper не скачался уже после ответа хабу.
pub const PULL_FAILED: &str = "pull_failed";
/// Как часто сверять жив ли helper незавершённого прогона.
pub const RECONCILE_EVERY: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize)]
pub struct StatusView {
    pub available: bool,
    pub reason: Option<String>,
    pub installed_version: String,
    pub run: Option<RunRecord>,
    /// Ревизия последней сохранённой записи прогона для отсева устаревших адресных чтений.
    pub revision: u64,
    /// Активная операция, пока прогон применяется.
    pub current: Option<RunRecord>,
    /// Прежняя завершённая операция, сохранённая при замене текущим прогоном.
    pub last: Option<RunRecord>,
    /// Серверное время снимка, RFC 3339 с миллисекундами.
    pub observed_at: String,
    /// Обновлялка принимает выделенный хабом `run_id` в `/apply`.
    pub run_reservation: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApplyAccepted {
    pub run_id: String,
}

/// Настройки процесса: пути в контейнере и источник выпусков. Всё, кроме версий,
/// приходит из окружения compose или из проверенных файлов, не от хаба.
#[derive(Debug, Clone)]
pub struct Config {
    pub state: PathBuf,
    pub install: PathBuf,
    pub run_dir: PathBuf,
    pub release: ReleaseSource,
    pub docker: Docker,
    pub host_home: Option<PathBuf>,
    pub hostname: Option<String>,
    /// Предел синхронной подготовки до ответа хабу; хаб ждёт 120 с.
    pub prepare_timeout: Duration,
}

impl Config {
    pub fn from_env() -> Result<Self, CtlError> {
        let release = match std::env::var("CANTERLOT_RELEASE_BASE") {
            Ok(base) if !base.trim().is_empty() => {
                let base = format!("{}/", base.trim().trim_end_matches('/'));
                let url = Url::parse(&base)?;
                ReleaseSource {
                    api_base: url.clone(),
                    download_base: url,
                    repo: "Fenicu/canterlot".into(),
                }
            }
            _ => ReleaseSource::default(),
        };
        Ok(Self {
            state: PathBuf::from("/state"),
            install: PathBuf::from("/install"),
            run_dir: PathBuf::from("/run/updater"),
            release,
            docker: Docker::from_path(),
            host_home: std::env::var_os("CANTERLOT_HOST_HOME").map(PathBuf::from),
            hostname: std::env::var("HOSTNAME").ok(),
            prepare_timeout: PREPARE_TIMEOUT,
        })
    }

    pub fn socket_path(&self) -> PathBuf {
        self.run_dir.join("updater.sock")
    }
}

pub struct Serve {
    config: Config,
    /// Самопроверка повторяется, пока недоступна: сбой демона при старте не должен
    /// навсегда выключить кнопку и сверку до перезапуска контейнера.
    check: std::sync::RwLock<SelfCheck>,
    apply_lock: Mutex<()>,
    prepared: tokio::sync::watch::Sender<Option<String>>,
}

/// Итог синхронных проверок: всё скачано и проверено, осталось взять образ и helper.
struct Prepared {
    updater_image: String,
    images: Vec<String>,
}

enum LockedReplay {
    Accepted(String),
    Resume { run_id: String },
    New,
}

impl Prepared {
    /// Репозитории установки для безопасной чистки старых образов helper-ом.
    fn repositories(&self) -> Vec<String> {
        let mut repos: Vec<String> = self
            .images
            .iter()
            .map(|image| {
                let repository = image.split('@').next().unwrap_or(image);
                match repository.rsplit_once(':') {
                    Some((repo, tag)) if !tag.contains('/') => repo.to_owned(),
                    _ => repository.to_owned(),
                }
            })
            .collect();
        repos.sort();
        repos.dedup();
        repos
    }
}

impl Serve {
    pub async fn open(config: Config) -> Result<Self, CtlError> {
        fs::create_dir_all(&config.state)?;
        let check = preflight::self_check_with(
            &config.docker,
            &config.install,
            config.hostname.as_deref(),
            config.host_home.as_deref(),
        )
        .await;
        if check.available {
            recover(&config, &check).await?;
        }
        let (prepared, _) = tokio::sync::watch::channel(None);
        let serve = Self {
            config,
            check: std::sync::RwLock::new(check),
            apply_lock: Mutex::new(()),
            prepared,
        };
        serve.print_last();
        Ok(serve)
    }

    fn check(&self) -> SelfCheck {
        self.check
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Повторяет самопроверку, только пока она недоступна. Удачная остаётся на месте:
    /// поиск и проверка своего контейнера стоят вызовов Docker.
    async fn refresh_check(&self) {
        if self.check().available {
            return;
        }
        let check = preflight::self_check_with(
            &self.config.docker,
            &self.config.install,
            self.config.hostname.as_deref(),
            self.config.host_home.as_deref(),
        )
        .await;
        let available = check.available;
        *self
            .check
            .write()
            .unwrap_or_else(|error| error.into_inner()) = check.clone();
        if available && let Err(err) = recover(&self.config, &check).await {
            eprintln!("updater: recovery after the self-check failed: {err}");
        }
    }

    fn print_last(&self) {
        match record::load(&self.config.state) {
            Ok(Some(record)) => println!(
                "updater: last run {} {} -> {}: {}{}",
                record.id,
                record.from,
                record.target,
                record.state.as_str(),
                record
                    .outcome
                    .as_deref()
                    .map(|outcome| format!(" ({outcome})"))
                    .unwrap_or_default()
            ),
            Ok(None) => println!("updater: no update run yet"),
            Err(err) => eprintln!("updater: run record is unreadable: {err}"),
        }
    }

    pub fn status(&self) -> StatusView {
        let check = self.check();
        let installed = preflight::compose_header_version(self.config.install.join("compose.yaml"))
            .or_else(|| check.installed.clone());
        let run = record::load(&self.config.state).ok().flatten();
        let revision = run.as_ref().map_or(0, |record| record.revision);
        let current = run
            .as_ref()
            .filter(|record| record.state.is_active())
            .cloned();
        let last = match run.as_ref() {
            Some(record) if record.state.is_active() => record.previous.as_deref().cloned(),
            Some(record) => {
                let mut settled = record.clone();
                settled.previous = None;
                Some(settled)
            }
            None => None,
        };
        StatusView {
            available: check.available,
            reason: check.reason.clone(),
            installed_version: installed
                .map(|version| version.as_str().to_owned())
                .unwrap_or_default(),
            run,
            revision,
            current,
            last,
            observed_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            run_reservation: true,
        }
    }

    /// Ждёт, пока фоновая подготовка прогона закончится (успех или отказ).
    pub async fn wait_prepared(&self, run_id: &str) {
        let mut receiver = self.prepared.subscribe();
        loop {
            if receiver.borrow().as_deref() == Some(run_id) {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }

    fn mark_prepared(&self, run_id: &str) {
        self.prepared.send_replace(Some(run_id.to_owned()));
    }

    /// `POST /apply`: от хаба приходят только версии и идентификатор запроса.
    /// Синхронно проверяем всё, записываем принятый прогон и отвечаем; образ и helper
    /// готовятся уже после ответа, независимо от соединения.
    pub async fn apply(
        self: &Arc<Self>,
        version: &str,
        hub_version: &str,
        request_id: &str,
    ) -> Result<ApplyAccepted, Refusal> {
        self.apply_reserved(version, hub_version, request_id, None)
            .await
    }

    /// То же самое с необязательным `run_id`, выделенным хабом до возможного эффекта.
    pub async fn apply_reserved(
        self: &Arc<Self>,
        version: &str,
        hub_version: &str,
        request_id: &str,
        requested_run_id: Option<&str>,
    ) -> Result<ApplyAccepted, Refusal> {
        if !valid_request_id(request_id) {
            return Err(Refusal::with_detail(
                codes::UNKNOWN_RELEASE,
                "bad request_id",
            ));
        }
        if let Some(run_id) = requested_run_id
            && !valid_request_id(run_id)
        {
            return Err(Refusal::with_detail(codes::UNKNOWN_RELEASE, "bad run_id"));
        }
        // Быстрый путь только для подтверждённой устойчивой связи; резервация или
        // запись без прогона сюда не попадают и проверяются под сериализацией.
        if let Some(run_id) = self.fast_confirmed(request_id, version, requested_run_id)? {
            return Ok(ApplyAccepted { run_id });
        }
        let _apply = self
            .apply_lock
            .try_lock()
            .map_err(|_| Refusal::new(codes::RUNNING))?;
        let Some(lock) = lock_state(&self.config.state) else {
            return Err(Refusal::new(codes::RUNNING));
        };
        let replay = self
            .locked_replay(request_id, version, hub_version, requested_run_id)
            .await?;
        if let LockedReplay::Accepted(run_id) = replay {
            return Ok(ApplyAccepted { run_id });
        }
        let resume_run_id = match replay {
            LockedReplay::Resume { run_id } => Some(run_id),
            LockedReplay::New => None,
            LockedReplay::Accepted(_) => unreachable!(),
        };
        let previous = record::load(&self.config.state)
            .map_err(|_| Refusal::with_detail(codes::UNAVAILABLE, "record_unreadable"))?;
        let resuming_existing = resume_run_id
            .as_deref()
            .and_then(|run_id| {
                previous.as_ref().filter(|record| {
                    record.id == run_id && record.request_id.as_deref() == Some(request_id)
                })
            })
            .cloned();
        if resuming_existing.is_none()
            && previous
                .as_ref()
                .is_some_and(|record| record.state.is_active())
        {
            return Err(Refusal::new(codes::RUNNING));
        }
        let check = self.check();
        if !check.available {
            return Err(check.refusal());
        }
        let target = Version::parse(version)
            .map_err(|_| Refusal::with_detail(codes::UNKNOWN_RELEASE, "not a canonical version"))?;
        let hub = Version::parse(hub_version).map_err(|_| {
            Refusal::with_detail(codes::HALF_UPDATED, "hub version is not canonical")
        })?;
        let installed = preflight::compose_header_version(self.config.install.join("compose.yaml"))
            .or_else(|| check.installed.clone())
            .ok_or_else(|| {
                Refusal::with_detail(codes::HALF_UPDATED, "installed version unknown")
            })?;
        if resuming_existing.is_none() {
            preflight::check_versions(&installed, &hub, &target, previous.as_ref())?;
        }
        // Повтор той же цели продолжает прежний прогон: исходная версия и запрет
        // автоматического отката берутся из него, а не из уже заменённых файлов.
        let retry = if resuming_existing.is_some() {
            None
        } else {
            previous
                .as_ref()
                .filter(|_| preflight::is_retry(previous.as_ref(), &target))
        };
        let from = resuming_existing
            .as_ref()
            .and_then(|record| Version::parse(&record.from).ok())
            .or_else(|| retry.and_then(|record| Version::parse(&record.from).ok()))
            .unwrap_or_else(|| installed.clone());

        let run_id = if let Some(resume_run_id) = resume_run_id {
            if let Some(requested) = requested_run_id
                && requested != resume_run_id
            {
                return Err(Refusal::with_detail(
                    codes::UNKNOWN_RELEASE,
                    "run_id_conflict",
                ));
            }
            resume_run_id
        } else {
            let run_id = match requested_run_id {
                Some(run_id) => {
                    let owner =
                        record::request_for_run(&self.config.state, run_id).map_err(|_| {
                            Refusal::with_detail(codes::UNAVAILABLE, "request_binding_unreadable")
                        })?;
                    if owner.as_ref().is_some_and(|entry| entry.id != request_id)
                        || previous.as_ref().is_some_and(|record| {
                            record.id == run_id && record.request_id.as_deref() != Some(request_id)
                        })
                    {
                        return Err(Refusal::with_detail(
                            codes::UNKNOWN_RELEASE,
                            "run_id_conflict",
                        ));
                    }
                    run_id.to_owned()
                }
                None => Uuid::now_v7().to_string(),
            };
            if let Some(owner) =
                record::request_for_run(&self.config.state, &run_id).map_err(|_| {
                    Refusal::with_detail(codes::UNAVAILABLE, "request_binding_unreadable")
                })?
                && owner.id != request_id
            {
                return Err(Refusal::with_detail(
                    codes::UNKNOWN_RELEASE,
                    "run_id_conflict",
                ));
            }
            run_id
        };

        // Устойчивая резервация сохраняется до подготовки и возможного эффекта.
        // Уже записанную в журнал резервацию не перезаписываем без нужды.
        if resuming_existing.is_none() {
            let ledger = record::ledger_binding(&self.config.state, request_id).map_err(|_| {
                Refusal::with_detail(codes::UNAVAILABLE, "request_binding_unreadable")
            })?;
            let already = ledger.as_ref().is_some_and(|entry| {
                entry.run == run_id && entry.target.as_deref() == Some(version)
            });
            if !already {
                record::remember_request_with_intent(
                    &self.config.state,
                    request_id,
                    &run_id,
                    target.as_str(),
                    hub_version,
                )
                .map_err(|_| Refusal::with_detail(codes::UNAVAILABLE, "request_binding_write"))?;
            }
        }

        let prepared = match tokio::time::timeout(
            self.config.prepare_timeout,
            self.prepare_release(&target, retry.is_some(), &check),
        )
        .await
        {
            Ok(result) => result?,
            // Хаб уже закрыл бы соединение: отвечаем своим кодом, пока он ещё слушает.
            Err(_) => {
                return Err(Refusal::with_detail(
                    codes::PREPARE_TIMEOUT,
                    "release preparation did not finish in time",
                ));
            }
        };

        if let Some(existing) = resuming_existing {
            // Прогон уже сохранён, но подтверждение связи/запуск могли прерваться.
            let committed = record::ledger_binding(&self.config.state, request_id)
                .map_err(|_| {
                    Refusal::with_detail(codes::UNAVAILABLE, "request_binding_unreadable")
                })?
                .is_some_and(|entry| entry.committed);
            if !committed {
                record::remember_request_with_intent(
                    &self.config.state,
                    request_id,
                    &existing.id,
                    target.as_str(),
                    hub_version,
                )
                .map_err(|_| Refusal::with_detail(codes::UNAVAILABLE, "request_binding_write"))?;
            }
            let this = self.clone();
            let target = target.clone();
            let accepted = existing.id.clone();
            tokio::spawn(async move {
                this.finish_prepare(existing.id, target, prepared, lock, check)
                    .await;
            });
            return Ok(ApplyAccepted { run_id: accepted });
        }

        let mut run = RunRecord::new(run_id.clone(), from.as_str(), target.as_str());
        run.request_id = Some(request_id.to_owned());
        run.state = State::Applying;
        run.phase = Some("prepared".into());
        run.repositories = prepared.repositories();
        if retry.is_some_and(|record| record.sticky_no_restore) {
            run.sticky_no_restore = true;
        }
        if let Some(previous) = &previous {
            let mut last = previous.clone();
            last.previous = None;
            run.previous = Some(Box::new(last));
        }
        run.step(format!("request accepted: target {target}"));
        if record::save(&self.config.state, &run).is_err() {
            return Err(Refusal::with_detail(codes::UNAVAILABLE, "record_write"));
        }
        // Подтверждение связи после устойчивой записи прогона; отказ не запускает helper.
        record::remember_request_with_intent(
            &self.config.state,
            request_id,
            &run_id,
            target.as_str(),
            hub_version,
        )
        .map_err(|_| Refusal::with_detail(codes::UNAVAILABLE, "request_binding_write"))?;
        let this = self.clone();
        let target = target.clone();
        let accepted = run_id.clone();
        tokio::spawn(async move {
            this.finish_prepare(run_id, target, prepared, lock, check)
                .await;
        });
        Ok(ApplyAccepted { run_id: accepted })
    }

    /// Неблокирующая проверка подтверждённой связи: только чтение атомарных файлов,
    /// без ремонта. Активный прогон без helper при свободном замке требует продолжения.
    fn fast_confirmed(
        &self,
        request_id: &str,
        version: &str,
        requested_run_id: Option<&str>,
    ) -> Result<Option<String>, Refusal> {
        let binding = record::request_binding(&self.config.state, request_id)
            .map_err(|_| Refusal::with_detail(codes::UNAVAILABLE, "request_binding_unreadable"))?;
        let Some(binding) = binding.filter(|entry| entry.committed) else {
            return Ok(None);
        };
        let Some(target) = binding.target.as_deref() else {
            return Ok(None);
        };
        if target != version {
            return Err(Refusal::with_detail(
                codes::UNKNOWN_RELEASE,
                "request_intent_conflict",
            ));
        }
        if let Some(requested) = requested_run_id
            && requested != binding.run
        {
            return Err(Refusal::with_detail(
                codes::UNKNOWN_RELEASE,
                "run_id_conflict",
            ));
        }
        let current = record::load(&self.config.state)
            .map_err(|_| Refusal::with_detail(codes::UNAVAILABLE, "record_unreadable"))?;
        let needs_resume = current.as_ref().is_some_and(|record| {
            record.id == binding.run
                && record.request_id.as_deref() == Some(request_id)
                && record.state.is_active()
                && record.helper.is_none()
        });
        if needs_resume && let Some(guard) = lock_state(&self.config.state) {
            drop(guard);
            return Ok(None);
        }
        // Если замок занят, его держит идущая подготовка/запуск этого прогона.
        Ok(Some(binding.run))
    }

    /// Повторяет проверки под сериализацией и чинит только доказанные связи.
    async fn locked_replay(
        &self,
        request_id: &str,
        version: &str,
        hub_version: &str,
        requested_run_id: Option<&str>,
    ) -> Result<LockedReplay, Refusal> {
        let current = record::load(&self.config.state)
            .map_err(|_| Refusal::with_detail(codes::UNAVAILABLE, "record_unreadable"))?;
        if let Some(mut binding) = record::request_binding(&self.config.state, request_id)
            .map_err(|_| Refusal::with_detail(codes::UNAVAILABLE, "request_binding_unreadable"))?
        {
            let target = binding.target.clone().or_else(|| {
                current
                    .as_ref()
                    .filter(|record| {
                        record.id == binding.run && record.request_id.as_deref() == Some(request_id)
                    })
                    .map(|record| record.target.clone())
            });
            match target.as_deref() {
                Some(target) if target == version => {
                    if let Some(requested) = requested_run_id
                        && requested != binding.run
                    {
                        return Err(Refusal::with_detail(
                            codes::UNKNOWN_RELEASE,
                            "run_id_conflict",
                        ));
                    }
                    if binding.target.is_none() {
                        record::remember_request_with_intent(
                            &self.config.state,
                            request_id,
                            &binding.run,
                            version,
                            hub_version,
                        )
                        .map_err(|_| {
                            Refusal::with_detail(codes::UNAVAILABLE, "request_binding_write")
                        })?;
                        binding.target = Some(version.to_owned());
                    }
                }
                Some(_) => {
                    return Err(Refusal::with_detail(
                        codes::UNKNOWN_RELEASE,
                        "request_intent_conflict",
                    ));
                }
                None => {
                    return Err(Refusal::with_detail(
                        codes::UNAVAILABLE,
                        "request_link_requires_reconciliation",
                    ));
                }
            }
            if let Some(owner) =
                record::request_for_run(&self.config.state, &binding.run).map_err(|_| {
                    Refusal::with_detail(codes::UNAVAILABLE, "request_binding_unreadable")
                })?
                && owner.id != request_id
            {
                return Err(Refusal::with_detail(
                    codes::UNKNOWN_RELEASE,
                    "run_id_conflict",
                ));
            }
            let current_matches = current
                .as_ref()
                .filter(|record| {
                    record.id == binding.run
                        && record.request_id.as_deref() == Some(request_id)
                        && record.target == version
                })
                .cloned();
            if binding.committed {
                if let Some(record) = current_matches
                    && record.state.is_active()
                    && record.helper.is_none()
                {
                    if record.handoff_started {
                        self.reconcile_handoff(&record).await;
                    } else {
                        return Ok(LockedReplay::Resume {
                            run_id: binding.run,
                        });
                    }
                }
                return Ok(LockedReplay::Accepted(binding.run));
            }
            if let Some(record) = current_matches {
                let active_without_helper = record.state.is_active() && record.helper.is_none();
                if active_without_helper && !record.handoff_started {
                    return Ok(LockedReplay::Resume { run_id: record.id });
                }
                record::remember_request_with_intent(
                    &self.config.state,
                    request_id,
                    &record.id,
                    version,
                    hub_version,
                )
                .map_err(|_| Refusal::with_detail(codes::UNAVAILABLE, "request_binding_write"))?;
                if active_without_helper {
                    self.reconcile_handoff(&record).await;
                }
                return Ok(LockedReplay::Accepted(record.id));
            }
            return Ok(LockedReplay::Resume {
                run_id: binding.run,
            });
        }
        if let Some(record) =
            current.filter(|record| record.request_id.as_deref() == Some(request_id))
        {
            if record.target != version {
                return Err(Refusal::with_detail(
                    codes::UNKNOWN_RELEASE,
                    "request_intent_conflict",
                ));
            }
            if let Some(requested) = requested_run_id
                && requested != record.id
            {
                return Err(Refusal::with_detail(
                    codes::UNKNOWN_RELEASE,
                    "run_id_conflict",
                ));
            }
            record::remember_request_with_intent(
                &self.config.state,
                request_id,
                &record.id,
                version,
                hub_version,
            )
            .map_err(|_| Refusal::with_detail(codes::UNAVAILABLE, "request_binding_write"))?;
            return Ok(LockedReplay::Accepted(record.id));
        }
        Ok(LockedReplay::New)
    }

    /// Сверяет возможный запуск helper после потери записи результата: находит
    /// живой контейнер по метке прогона либо помечает прогон потерянным, но не запускает второй.
    async fn reconcile_handoff(&self, record: &RunRecord) {
        let check = self.check();
        match locate_run_helper(&self.config, &check, record).await {
            HelperEvidence::Live(helper) => {
                let mut repaired = record.clone();
                repaired.helper = Some(helper);
                let _ = record::save(&self.config.state, &repaired);
            }
            HelperEvidence::Missing => {
                let mut lost = record.clone();
                let _ = mark_helper_lost(&self.config, &mut lost);
            }
            HelperEvidence::Unavailable => {}
        }
    }

    /// Синхронная часть: скачивание, проверка, окружение, место, compose config.
    async fn prepare_release(
        &self,
        target: &Version,
        retry: bool,
        check: &SelfCheck,
    ) -> Result<Prepared, Refusal> {
        let release_dir = self.config.state.join(format!("release-{}", target));
        if release_dir.exists() {
            fs::remove_dir_all(&release_dir)
                .map_err(|_| Refusal::with_detail(codes::VERIFY_FAILED, "release_dir"))?;
        }
        fs::create_dir_all(&release_dir)
            .map_err(|_| Refusal::with_detail(codes::VERIFY_FAILED, "release_dir"))?;
        let client = tls::client();
        let sums_url = asset_url(&self.config.release, target, "SHA256SUMS")?;
        let sums = match release::download(&client, sums_url, MAX_SUMS_BYTES).await {
            Ok(bytes) => String::from_utf8(bytes)
                .map_err(|_| Refusal::with_detail(codes::VERIFY_FAILED, "sums_not_utf8"))?,
            Err(CtlError::Http(err)) if err.status() == Some(reqwest::StatusCode::NOT_FOUND) => {
                return Err(Refusal::with_detail(
                    codes::UNKNOWN_RELEASE,
                    target.as_str(),
                ));
            }
            Err(_) => return Err(Refusal::with_detail(codes::VERIFY_FAILED, "sums_download")),
        };

        let listed = self.listed_release_files(check);
        if listed.is_empty() {
            return Err(Refusal::with_detail(
                codes::FILE_DROPPED,
                "no release files listed",
            ));
        }
        for (name, _install_path) in &listed {
            let url = asset_url(&self.config.release, target, name)?;
            let bytes = match release::download(&client, url, MAX_COMPOSE_BYTES).await {
                Ok(bytes) => bytes,
                Err(CtlError::Http(err))
                    if err.status() == Some(reqwest::StatusCode::NOT_FOUND) =>
                {
                    return Err(Refusal::with_detail(codes::FILE_DROPPED, name.clone()));
                }
                Err(_) => {
                    return Err(Refusal::with_detail(codes::VERIFY_FAILED, name.clone()));
                }
            };
            match release::verify(&sums, name, &bytes) {
                Ok(()) => {}
                Err(CtlError::ChecksumMissing(_)) | Err(CtlError::AssetMissing(_)) => {
                    return Err(Refusal::with_detail(codes::FILE_DROPPED, name.clone()));
                }
                Err(_) => return Err(Refusal::with_detail(codes::VERIFY_FAILED, name.clone())),
            }
            let text = String::from_utf8(bytes.clone())
                .map_err(|_| Refusal::with_detail(codes::VERIFY_FAILED, name.clone()))?;
            if preflight::header_version(&text).as_ref() != Some(target) {
                return Err(Refusal::with_detail(codes::VERIFY_FAILED, name.clone()));
            }
            fs::write(release_dir.join(name), &bytes)
                .map_err(|_| Refusal::with_detail(codes::VERIFY_FAILED, name.clone()))?;
        }

        // При повторе файлы установки могли уже стать новыми: сверять их с работающими
        // контейнерами нечего, но каталог и версии берутся из меток того же запуска.
        let environment =
            preflight::reproduce(&self.config.docker, check, &self.config.state, !retry).await?;
        let (images, updater_image) = self.new_stack(&release_dir, target, check).await?;
        preflight::check_disk(&self.config.docker, check, &environment, &images).await?;
        Ok(Prepared {
            updater_image,
            images,
        })
    }

    /// После ответа: взять образ нового updater и запустить helper. Сбой пишется
    /// в запись прогона, а не остаётся молчаливым выходом процесса.
    async fn finish_prepare(
        self: Arc<Self>,
        run_id: String,
        target: Version,
        prepared: Prepared,
        _lock: StateLock,
        check: SelfCheck,
    ) {
        let Ok(Some(mut run)) = record::load(&self.config.state) else {
            self.mark_prepared(&run_id);
            return;
        };
        if run.id != run_id {
            self.mark_prepared(&run_id);
            return;
        }
        run.step("pulling the new updater image");
        let _ = record::save(&self.config.state, &run);
        let pulled = self
            .config
            .docker
            .run(Invocation::args(&["pull", &prepared.updater_image]).timeout(IMAGE_PULL_TIMEOUT))
            .await;
        if !matches!(&pulled, Ok(output) if output.succeeded()) {
            self.finish_failed(&mut run, PULL_FAILED);
            self.mark_prepared(&run_id);
            return;
        }
        let name = self.helper_name(&target, &check).await;
        let args = helper_argv(&check, &name, &run.id, &prepared.updater_image);
        // Намерение передать запуск фиксируется до возможного эффекта: если запись
        // результата потом потеряется, повтор не запустит второй helper.
        run.handoff_started = true;
        run.step(format!("starting helper {name}"));
        if record::save(&self.config.state, &run).is_err() {
            eprintln!("updater: cannot persist helper handoff intent for run {run_id}");
            self.mark_prepared(&run_id);
            return;
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = self
            .config
            .docker
            .run(Invocation::args(&refs).timeout(HELPER_START_TIMEOUT))
            .await;
        let helper = match output {
            Ok(output) if output.succeeded() => output.stdout_text().to_owned(),
            _ => String::new(),
        };
        if helper.is_empty() {
            self.finish_failed(&mut run, "helper_start_failed");
        } else {
            run.helper = Some(helper);
            run.state = State::Applying;
            run.step(format!("helper {name} started"));
            if let Err(error) = record::save(&self.config.state, &run) {
                eprintln!("updater: helper {name} started but its record was not saved: {error}");
            }
        }
        self.mark_prepared(&run_id);
    }

    fn finish_failed(&self, run: &mut RunRecord, code: &str) {
        run.state = State::Failed;
        run.outcome = Some("failed".into());
        run.error_code = Some(code.into());
        run.finished_at = Some(Utc::now());
        run.step(format!("failed ({code})"));
        let _ = record::save(&self.config.state, run);
    }

    /// Файлы выпуска, которые установка перечисляет в `COMPOSE_FILE`.
    fn listed_release_files(&self, check: &SelfCheck) -> Vec<(String, PathBuf)> {
        let mut listed: Vec<(String, PathBuf)> = Vec::new();
        for path in &check.config_files {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !RELEASE_FILES.contains(&name) {
                continue;
            }
            if !listed.iter().any(|(seen, _)| seen == name) {
                listed.push((name.to_owned(), path.clone()));
            }
        }
        listed
    }

    /// Проверяет проверенные файлы выпуска вместе с остальными файлами установки:
    /// база и оверлеи Compose имеют смысл только вместе, а `~` и относительные пути
    /// раскрываются от каталога проекта владельца.
    async fn new_stack(
        &self,
        release_dir: &Path,
        target: &Version,
        check: &SelfCheck,
    ) -> Result<(Vec<String>, String), Refusal> {
        let mut files = Vec::new();
        for path in &check.config_files {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                return Err(Refusal::with_detail(
                    codes::ENVIRONMENT_MISMATCH,
                    "config_path",
                ));
            };
            if RELEASE_FILES.contains(&name) {
                if !release_dir.join(name).is_file() {
                    return Err(Refusal::with_detail(codes::FILE_DROPPED, name));
                }
                files.push(
                    Path::new(crate::updater::HELPER_STATE)
                        .join(format!("release-{}", target))
                        .join(name),
                );
            } else {
                files.push(path.clone());
            }
        }
        let mut args: Vec<String> = [
            "run",
            "--rm",
            "--network",
            "none",
            "--read-only",
            "--tmpfs",
            "/tmp",
            "--security-opt",
            "no-new-privileges",
            "--cap-drop",
            "ALL",
            "--entrypoint",
            "docker",
        ]
        .iter()
        .map(|arg| (*arg).to_owned())
        .collect();
        if let Some(home) = &check.home {
            args.push("-e".into());
            args.push(format!("HOME={}", home.display()));
        }
        let install = check.install_host.display();
        args.push("-v".into());
        args.push(format!("{install}:{install}:ro"));
        args.push("-v".into());
        args.push(format!("{}:/state:ro", check.state_volume));
        if let Some(env_file) = &check.env_file
            && !env_file.starts_with(&check.install_host)
        {
            args.push("-v".into());
            args.push(format!("{}:{}:ro", env_file.display(), env_file.display()));
        }
        args.push("-w".into());
        args.push(check.workdir.display().to_string());
        args.push(check.self_image.clone());
        args.extend(["compose", "-p", &check.project].map(str::to_owned));
        args.push("--project-directory".into());
        args.push(check.workdir.display().to_string());
        for file in &files {
            args.push("-f".into());
            args.push(file.display().to_string());
        }
        if let Some(env_file) = &check.env_file {
            args.push("--env-file".into());
            args.push(env_file.display().to_string());
        }
        args.extend(["config", "--format", "json"].map(str::to_owned));
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = self
            .config
            .docker
            .run(Invocation::args(&refs))
            .await
            .map_err(|_| {
                Refusal::with_detail(codes::ENVIRONMENT_MISMATCH, "compose_config_failed")
            })?;
        if !output.succeeded() {
            return Err(Refusal::with_detail(
                codes::ENVIRONMENT_MISMATCH,
                "compose_config_failed",
            ));
        }
        let config: ComposeConfig = serde_json::from_str(&output.stdout).map_err(|_| {
            Refusal::with_detail(codes::ENVIRONMENT_MISMATCH, "compose_config_unreadable")
        })?;
        let updater = config
            .services
            .get("updater")
            .map(|service| service.image.clone())
            .filter(|image| !image.is_empty())
            .ok_or_else(|| Refusal::with_detail(codes::VERIFY_FAILED, "updater_image"))?;
        validate_updater_image(&updater)?;
        let mut images: Vec<String> = config
            .services
            .values()
            .map(|service| service.image.clone())
            .filter(|image| !image.is_empty())
            .collect();
        // Общий образ считаем один раз: иначе место на диске требует его же несколько раз.
        images.sort();
        images.dedup();
        Ok((images, updater))
    }

    async fn helper_name(&self, target: &Version, check: &SelfCheck) -> String {
        let prefix = format!("{}-update-{}-", check.project, target);
        let used: Vec<u32> = self
            .config
            .docker
            .container_names(&format!("{}-update-", check.project))
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|name| name.strip_prefix(&prefix).and_then(|n| n.parse().ok()))
            .collect();
        let mut n = 1;
        while used.contains(&n) {
            n += 1;
        }
        format!("{prefix}{n}")
    }
}

/// Helper получает сокет Docker, поэтому образ должен быть нашим и неизменяемым:
/// имя `canterlot-updater` и полный `@sha256:` digest, никаких тегов.
fn validate_updater_image(image: &str) -> Result<(), Refusal> {
    let Some((repository, digest)) = image.split_once('@') else {
        return Err(Refusal::with_detail(
            codes::VERIFY_FAILED,
            "updater_image_not_digest",
        ));
    };
    let name = repository.rsplit('/').next().unwrap_or("");
    if name != "canterlot-updater" {
        return Err(Refusal::with_detail(
            codes::VERIFY_FAILED,
            "updater_image_repository",
        ));
    }
    let valid = digest.len() == 71
        && digest.starts_with("sha256:")
        && digest[7..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !valid {
        return Err(Refusal::with_detail(
            codes::VERIFY_FAILED,
            "updater_image_digest",
        ));
    }
    Ok(())
}

/// Идентификатор запроса: 1–128 символов `[A-Za-z0-9_-]`, чтобы его можно было
/// безопасно писать в запись и сравнивать при повторной доставке.
pub fn valid_request_id(request_id: &str) -> bool {
    (1..=128).contains(&request_id.len())
        && request_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn asset_url(source: &ReleaseSource, target: &Version, name: &str) -> Result<Url, Refusal> {
    source
        .download_base
        .join(&format!(
            "{}/releases/download/v{}/{}",
            source.repo,
            target.as_str(),
            name
        ))
        .map_err(|_| Refusal::with_detail(codes::UNKNOWN_RELEASE, name))
}

/// `flock` на `/state/.lock`: одновременно идёт только один прогон, в том числе
/// после перезапуска `serve` или между старым и новым процессом.
pub struct StateLock {
    _file: fs::File,
}

impl Drop for StateLock {
    fn drop(&mut self) {
        let _ = flock(&self._file, FlockOperation::Unlock);
    }
}

pub fn lock_state(state: &Path) -> Option<StateLock> {
    let file = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join(".lock"))
        .ok()?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Some(StateLock { _file: file }),
        Err(err) => {
            let err: io::Error = err.into();
            if err.kind() == io::ErrorKind::WouldBlock {
                None
            } else {
                eprintln!("updater: state lock failed: {err}");
                None
            }
        }
    }
}

/// Прогон мог дойти до миграций: после потери helper откат уже не автоматический.
fn may_have_migrated(record: &RunRecord) -> bool {
    matches!(record.phase.as_deref(), Some("starting" | "restoring"))
}

enum HelperEvidence {
    Live(String),
    Missing,
    Unavailable,
}

/// Сверяет живой helper по известному id или по меткам проекта и прогона. Ошибка
/// демона — не доказательство отсутствия: неоднозначность не даёт объявлять прогон failed.
async fn locate_run_helper(
    config: &Config,
    check: &SelfCheck,
    record: &RunRecord,
) -> HelperEvidence {
    if let Some(helper) = record.helper.as_deref() {
        return match config.docker.inspect_state(helper).await {
            Ok(Some(container)) if container.state.running => {
                HelperEvidence::Live(helper.to_owned())
            }
            Ok(_) => HelperEvidence::Missing,
            Err(_) => HelperEvidence::Unavailable,
        };
    }
    if check.project.is_empty() {
        return HelperEvidence::Unavailable;
    }
    let label = format!("{}={}", crate::updater::HELPER_PROJECT_LABEL, check.project);
    let ids = match config.docker.containers_by_label(&label).await {
        Ok(ids) => ids,
        Err(_) => return HelperEvidence::Unavailable,
    };
    let mut unavailable = false;
    for id in ids {
        match config.docker.inspect_state(&id).await {
            Ok(Some(container)) => {
                let ours_project = container
                    .config
                    .labels
                    .get(crate::updater::HELPER_PROJECT_LABEL)
                    .map(String::as_str)
                    == Some(check.project.as_str());
                let ours_run = container
                    .config
                    .labels
                    .get(crate::updater::HELPER_RUN_LABEL)
                    .map(String::as_str)
                    == Some(record.id.as_str());
                if ours_project && ours_run && container.state.running {
                    return HelperEvidence::Live(container.id);
                }
            }
            Ok(None) => {}
            Err(_) => unavailable = true,
        }
    }
    if unavailable {
        HelperEvidence::Unavailable
    } else {
        HelperEvidence::Missing
    }
}

/// Восстановление после перезапуска: незавершённый прогон без живого helper
/// помечается `helper_lost`, завершённый helper убирается. Ошибка `inspect` —
/// это не пропажа helper: демон мог быть недоступен, запись не трогаем.
async fn recover(config: &Config, check: &SelfCheck) -> Result<(), CtlError> {
    // Запись меняет только владелец блокировки: идущий helper или другой serve.
    let Some(_lock) = lock_state(&config.state) else {
        return Ok(());
    };
    let Some(mut record) = record::load(&config.state)? else {
        cleanup_helpers(config, check).await;
        return Ok(());
    };
    if matches!(record.state, State::Other(_)) {
        // Запись новее этого бинаря: не трогаем ни её, ни helper, только показываем.
        return Ok(());
    }
    if record.state.is_active() {
        match locate_run_helper(config, check, &record).await {
            HelperEvidence::Live(helper) => {
                if record.helper.as_deref() != Some(helper.as_str()) {
                    record.helper = Some(helper);
                    record::save(&config.state, &record)?;
                }
            }
            HelperEvidence::Missing => mark_helper_lost(config, &mut record)?,
            HelperEvidence::Unavailable => {}
        }
        return Ok(());
    }
    cleanup_helpers(config, check).await;
    Ok(())
}

fn mark_helper_lost(config: &Config, record: &mut RunRecord) -> Result<(), CtlError> {
    record.state = State::Failed;
    record.outcome = Some("failed".into());
    record.error_code = Some("helper_lost".into());
    if may_have_migrated(record) {
        record.sticky_no_restore = true;
    }
    record.finished_at = Some(Utc::now());
    record.step("helper container is gone; the stack may need manual attention");
    record::save(&config.state, record)
}

/// Периодическая сверка, пока serve работает: helper мог умереть, а запись осталась
/// активной. Ошибку `inspect` не считаем пропажей; блокировку берём, чтобы не мешать helper.
impl Serve {
    pub async fn reconcile(&self) {
        // Стартовая самопроверка могла застать демон в сбое: повторяем её, пока недоступна,
        // иначе ни кнопка, ни сверка не включатся без перезапуска контейнера.
        self.refresh_check().await;
        let check = self.check();
        if !check.available {
            return;
        }
        let Some(_lock) = lock_state(&self.config.state) else {
            return;
        };
        let Ok(record) = record::load(&self.config.state) else {
            return;
        };
        let Some(mut record) = record else {
            // Записи нет: установка свободна, можно убрать завершённые helper-ы прошлых прогонов.
            cleanup_helpers(&self.config, &check).await;
            return;
        };
        if matches!(record.state, State::Other(_)) {
            return;
        }
        if !record.state.is_active() {
            // Прогон закончен, а helper мог остаться: без уборки они копятся до перезапуска.
            cleanup_helpers(&self.config, &check).await;
            return;
        }
        match locate_run_helper(&self.config, &check, &record).await {
            HelperEvidence::Live(helper) => {
                if record.helper.as_deref() != Some(helper.as_str()) {
                    record.helper = Some(helper);
                    let _ = record::save(&self.config.state, &record);
                }
            }
            HelperEvidence::Missing => {
                let _ = mark_helper_lost(&self.config, &mut record);
            }
            HelperEvidence::Unavailable => {}
        }
    }
}

/// Убирает только свои завершённые helper-контейнеры: метка проекта совпадает,
/// контейнер не запущен. Фильтр по имени/substring мог бы удалить чужой контейнер.
async fn cleanup_helpers(config: &Config, check: &SelfCheck) {
    let label = format!("{}={}", crate::updater::HELPER_PROJECT_LABEL, check.project);
    let Ok(ids) = config.docker.containers_by_label(&label).await else {
        return;
    };
    for id in ids {
        let Ok(Some(container)) = config.docker.inspect_state(&id).await else {
            continue;
        };
        if container.state.running {
            continue;
        }
        let ours = container
            .config
            .labels
            .get(crate::updater::HELPER_PROJECT_LABEL)
            .is_some_and(|project| project == &check.project)
            && container
                .config
                .labels
                .contains_key(crate::updater::HELPER_RUN_LABEL);
        if ours {
            let _ = config
                .docker
                .run(Invocation::args(&["rm", "-f", &id]))
                .await;
        }
    }
}

/// argv helper-контейнера. Контракт заморожен: старый `serve` запускает новый helper.
pub fn helper_argv(check: &SelfCheck, name: &str, run: &str, updater_image: &str) -> Vec<String> {
    let install = check.install_host.display().to_string();
    let workdir = check.workdir.display().to_string();
    let config_files: Vec<String> = check
        .config_files
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    let mut args: Vec<String> = [
        "run",
        "-d",
        "--pull",
        "never",
        "--name",
        name,
        "--network",
        "none",
        "--read-only",
        "--security-opt",
        "no-new-privileges",
        "--cap-drop",
        "ALL",
        "--cap-add",
        "DAC_OVERRIDE",
        "--cap-add",
        "CHOWN",
        "--cap-add",
        "FOWNER",
        // compose и Docker CLI пишут временные файлы; корень образа только для чтения.
        "--tmpfs",
        "/tmp",
    ]
    .iter()
    .map(|arg| (*arg).to_owned())
    .collect();
    args.extend(
        [
            "--label",
            &format!("{}={}", crate::updater::HELPER_PROJECT_LABEL, check.project),
            "--label",
            &format!("{}={run}", crate::updater::HELPER_RUN_LABEL),
        ]
        .iter()
        .map(|arg| (*arg).to_owned()),
    );
    args.push("-v".into());
    args.push("/var/run/docker.sock:/var/run/docker.sock".into());
    args.push("-v".into());
    args.push(format!("{install}:{install}"));
    args.push("-v".into());
    args.push(format!("{}:{HELPER_STATE}", check.state_volume));
    if let Some(home) = &check.home {
        args.push("-e".into());
        args.push(format!("HOME={}", home.display()));
    }
    if let Some(env_file) = &check.env_file
        && !env_file.starts_with(&check.install_host)
    {
        args.push("-v".into());
        args.push(format!("{}:{}:ro", env_file.display(), env_file.display()));
    }
    args.push("-w".into());
    args.push(workdir.clone());
    args.push("--entrypoint".into());
    args.push("canterlot".into());
    args.push(updater_image.to_owned());
    args.extend(
        [
            "updater",
            "helper",
            "--schema",
            "1",
            "--run",
            run,
            "--state",
            HELPER_STATE,
            "--project",
            &check.project,
            "--workdir",
            &workdir,
            "--config-files",
            &config_files.join(":"),
        ]
        .iter()
        .map(|arg| (*arg).to_owned()),
    );
    if let Some(env_file) = &check.env_file {
        args.push("--env-file".into());
        args.push(env_file.display().to_string());
    }
    args
}

/// Запуск `updater serve` из CLI: каталог сокета, самопроверка, восстановление, сокет.
pub async fn run(config: Config) -> Result<(), CtlError> {
    let serve = std::sync::Arc::new(Serve::open(config.clone()).await?);
    fs::create_dir_all(&config.run_dir)?;
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&config.run_dir, fs::Permissions::from_mode(0o750));
        let _ = std::os::unix::fs::chown(&config.run_dir, None, Some(crate::updater::HUB_GID));
    }
    let listener = crate::updater::serve::api::bind_socket(&config.socket_path())?;
    crate::updater::serve::api::verify_socket(&config.socket_path(), crate::updater::HUB_GID)?;
    let reconciler = serve.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(RECONCILE_EVERY).await;
            reconciler.reconcile().await;
        }
    });
    crate::updater::serve::api::serve(listener, serve).await
}

pub use crate::updater::api;
