//! `canterlot updater helper`: отдельный контейнер, который переживает `up -d`.
//! Он держит блокировку состояния, меняет файлы, поднимает стек и решает по матрице
//! исходов, откатывать ли файлы. Все входы — запись прогона и проверенные файлы.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write as _},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use chrono::Utc;
use rustix::fs::{FlockOperation, flock};
use uuid::Uuid;

use crate::{
    cli::Version,
    error::CtlError,
    updater::{
        RELEASE_FILES,
        docker::{CommandOutput, Compose, Docker, parse_compose_ps},
        preflight::header_version,
        record::{self, RunRecord, State},
    },
};

pub const PULL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub const HEALTH_POLL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct HelperConfig {
    pub run: String,
    pub state: PathBuf,
    pub project: String,
    pub workdir: PathBuf,
    pub config_files: Vec<PathBuf>,
    pub env_file: Option<PathBuf>,
    pub docker: Docker,
    pub home: Option<PathBuf>,
    /// Предел `up -d`: по нему helper отличает зависание от медленного старта.
    pub up_timeout: Duration,
    /// Сколько ждать здоровый хаб после `up -d`.
    pub health_timeout: Duration,
}

struct Replace {
    install: PathBuf,
    name: String,
    bytes: Vec<u8>,
    prev: PathBuf,
}

pub async fn run(config: HelperConfig) -> Result<RunRecord, CtlError> {
    let _lock = lock_blocking(&config.state)?;
    let mut run =
        record::load(&config.state)?.ok_or_else(|| CtlError::Other("run_record_missing".into()))?;
    if run.id != config.run {
        return Err(CtlError::Other(format!(
            "run_record_mismatch: expected {}, found {}",
            config.run, run.id
        )));
    }
    let target = Version::parse(&run.target)?;
    let from = Version::parse(&run.from)?;
    // serve мог умереть между `docker run` и записью id: свой контейнер helper знает
    // из HOSTNAME, и тогда запись не выглядит осиротевшей для следующего `serve`.
    if run.helper.is_none() {
        run.helper = std::env::var("HOSTNAME")
            .ok()
            .filter(|hostname| !hostname.is_empty());
    }
    run.state = State::Applying;
    step(&config, &mut run, "helper started")?;

    let Some(mut replaced) = prepare_files(&config, &target)? else {
        return finish(
            &config,
            run,
            State::Failed,
            "failed",
            Some("file_missing"),
            false,
        );
    };
    let compose = Compose {
        project: config.project.clone(),
        workdir: config.workdir.clone(),
        files: config.config_files.clone(),
        env_file: config.env_file.clone(),
        home: config.home.clone(),
    };

    step(&config, &mut run, "backing up the installed release files")?;
    backup_once(&mut replaced, &from)?;
    rotate(&config.config_files, &from);
    step(
        &config,
        &mut run,
        "replacing files with the verified release",
    )?;
    for file in &replaced {
        replace_file(file)?;
    }

    step(&config, &mut run, "pulling images")?;
    match compose
        .run(&config.docker, &["pull"], Some(PULL_TIMEOUT))
        .await
    {
        Ok(output) if output.succeeded() => {}
        Ok(_) => {
            restore_files(&replaced)?;
            return finish(
                &config,
                run,
                State::Restored,
                "restored",
                Some("pull_failed"),
                false,
            );
        }
        Err(err) => return Err(err),
    }

    step(&config, &mut run, "starting the stack")?;
    run.state = State::WaitingInit;
    record::save(&config.state, &run)?;
    let up = compose
        .run(&config.docker, &["up", "-d"], Some(config.up_timeout))
        .await;
    match up {
        Err(CtlError::CommandTimeout { .. }) => {
            finish(&config, run, State::Failed, "failed", Some("timeout"), true)
        }
        Err(err) => Err(err),
        Ok(output) => decide(&config, &compose, &replaced, run, &target, &output).await,
    }
}

fn prepare_files(
    config: &HelperConfig,
    target: &Version,
) -> Result<Option<Vec<Replace>>, CtlError> {
    let release_dir = config.state.join(format!("release-{}", target));
    let mut files = Vec::new();
    for install in &config.config_files {
        let Some(name) = install.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !RELEASE_FILES.contains(&name) {
            continue;
        }
        // serve отказал бы кодом file_dropped; здесь пропуск оставил бы смесь версий.
        let new = release_dir.join(name);
        if !new.is_file() {
            return Ok(None);
        }
        let bytes = fs::read(&new)?;
        let text = String::from_utf8(bytes.clone()).unwrap_or_default();
        if header_version(&text).as_ref() != Some(target) {
            return Ok(None);
        }
        files.push(Replace {
            install: install.clone(),
            name: name.to_owned(),
            bytes,
            prev: PathBuf::new(),
        });
    }
    if files.is_empty() {
        return Ok(None);
    }
    Ok(Some(files))
}

/// Копия установленного файла в `<файл>.<OLD>.prev` один раз: существующую не перезаписывает.
fn backup_once(files: &mut [Replace], from: &Version) -> io::Result<()> {
    for file in files {
        let prev = file
            .install
            .with_file_name(format!("{}.{}.prev", file.name, from));
        if !prev.exists() {
            let meta = fs::metadata(&file.install)?;
            fs::copy(&file.install, &prev)?;
            let mode = meta.mode() & 0o7777;
            fs::set_permissions(&prev, fs::Permissions::from_mode(mode))?;
            std::os::unix::fs::chown(&prev, Some(meta.uid()), Some(meta.gid()))?;
        }
        file.prev = prev;
    }
    Ok(())
}

/// Оставляет только две последние генерации `.prev` четырёх файлов выпуска.
/// Набор текущего прогона (`from`) не удаляется никогда.
fn rotate(files: &[PathBuf], from: &Version) {
    let mut parents: BTreeSet<PathBuf> = BTreeSet::new();
    for file in files {
        if let Some(parent) = file.parent() {
            parents.insert(parent.to_path_buf());
        }
    }
    let mut generations: BTreeMap<(u64, u64, u64), Vec<PathBuf>> = BTreeMap::new();
    for parent in parents {
        let Ok(entries) = fs::read_dir(&parent) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(stem) = name.strip_suffix(".prev") else {
                continue;
            };
            for release in RELEASE_FILES {
                let Some(version) = stem.strip_prefix(&format!("{release}.")) else {
                    continue;
                };
                if let Ok(version) = Version::parse(version) {
                    generations
                        .entry(version.key())
                        .or_default()
                        .push(entry.path());
                }
            }
        }
    }
    let mut keys: Vec<(u64, u64, u64)> = generations.keys().copied().collect();
    keys.sort_unstable();
    let keep: BTreeSet<(u64, u64, u64)> = keys.iter().rev().take(2).copied().collect();
    for (key, paths) in generations {
        if keep.contains(&key) || key == from.key() {
            continue;
        }
        for path in paths {
            let _ = fs::remove_file(path);
        }
    }
}

/// Атомарная замена с сохранением владельца и прав установленного файла.
fn replace_file(file: &Replace) -> io::Result<()> {
    let meta = fs::metadata(&file.install)?;
    let mode = meta.mode() & 0o7777;
    let parent = file.install.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".{}.{}.tmp", file.name, Uuid::now_v7()));
    let mut handle = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)?;
    handle.write_all(&file.bytes)?;
    handle.sync_all()?;
    drop(handle);
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    std::os::unix::fs::chown(&tmp, Some(meta.uid()), Some(meta.gid()))?;
    fs::rename(&tmp, &file.install)?;
    fs::File::open(parent)?.sync_all()
}

fn restore_files(files: &[Replace]) -> io::Result<()> {
    for file in files {
        let meta = fs::metadata(&file.prev)?;
        let bytes = fs::read(&file.prev)?;
        let mode = meta.mode() & 0o7777;
        let parent = file.install.parent().unwrap_or_else(|| Path::new("."));
        let tmp = parent.join(format!(".{}.{}.tmp", file.name, Uuid::now_v7()));
        let mut handle = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        handle.write_all(&bytes)?;
        handle.sync_all()?;
        drop(handle);
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        std::os::unix::fs::chown(&tmp, Some(meta.uid()), Some(meta.gid()))?;
        fs::rename(&tmp, &file.install)?;
    }
    Ok(())
}

async fn decide(
    config: &HelperConfig,
    compose: &Compose,
    replaced: &[Replace],
    run: RunRecord,
    target: &Version,
    up: &CommandOutput,
) -> Result<RunRecord, CtlError> {
    let services = compose_ps(config, compose).await;
    let init = services.iter().find(|service| service.service == "init");
    let init_started = init.is_some_and(|service| service.state != "created");
    let init_exit = init.map(|service| service.exit_code);
    let sticky = run.sticky_no_restore;

    if up.succeeded() && init_exit == Some(0) {
        if wait_hub_healthy(config, compose).await {
            after_settled(config, &run, target).await;
            return finish(config, run, State::Done, "done", None, false);
        }
        return finish(
            config,
            run,
            State::Failed,
            "failed",
            Some("hub_unhealthy"),
            true,
        );
    }
    if !up.succeeded() && init_exit == Some(0) {
        return finish(
            config,
            run,
            State::Failed,
            "failed",
            Some("service_failed"),
            true,
        );
    }
    if init_exit == Some(3) && !sticky {
        let code = init_log_code(config, init.map(|service| service.id.as_str())).await;
        return restore(
            config,
            compose,
            replaced,
            run,
            Some(code.as_deref().unwrap_or("init_exit_3")),
            target,
        )
        .await;
    }
    // «init не создан/не стартовал» — это сбой `up -d`, а не удачный запуск без записи в ps.
    if !init_started && !sticky && !up.succeeded() {
        return restore(
            config,
            compose,
            replaced,
            run,
            Some("init_not_started"),
            target,
        )
        .await;
    }
    let code = if init_exit == Some(3) {
        "init_exit_3"
    } else {
        "init_failed"
    };
    finish(config, run, State::Failed, "failed", Some(code), true)
}

async fn restore(
    config: &HelperConfig,
    compose: &Compose,
    replaced: &[Replace],
    mut run: RunRecord,
    code: Option<&str>,
    target: &Version,
) -> Result<RunRecord, CtlError> {
    run.state = State::Restoring;
    step(config, &mut run, "restoring the previous release files")?;
    restore_files(replaced)?;
    step(config, &mut run, "starting the previous stack")?;
    let up = compose
        .run(&config.docker, &["up", "-d"], Some(config.up_timeout))
        .await;
    let ok = matches!(&up, Ok(output) if output.succeeded());
    if !ok || !wait_hub_healthy(config, compose).await {
        return finish(
            config,
            run,
            State::Failed,
            "failed",
            Some("restore_failed"),
            false,
        );
    }
    after_settled(config, &run, target).await;
    finish(config, run, State::Restored, "restored", code, false)
}

async fn compose_ps(
    config: &HelperConfig,
    compose: &Compose,
) -> Vec<crate::updater::docker::ComposeService> {
    match compose
        .run(&config.docker, &["ps", "-a", "--format", "json"], None)
        .await
    {
        Ok(output) if output.succeeded() => parse_compose_ps(&output.stdout).unwrap_or_default(),
        _ => Vec::new(),
    }
}

async fn wait_hub_healthy(config: &HelperConfig, compose: &Compose) -> bool {
    let deadline = tokio::time::Instant::now() + config.health_timeout;
    loop {
        let services = compose_ps(config, compose).await;
        if services
            .iter()
            .any(|service| service.service == "hub" && service.health == "healthy")
        {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let pause = HEALTH_POLL.min(deadline - now);
        tokio::time::sleep(pause).await;
    }
}

/// Машинный код из последней строки журнала init: `db_unreachable: …`.
async fn init_log_code(config: &HelperConfig, init: Option<&str>) -> Option<String> {
    let init = init?;
    let log = config.docker.logs_tail(init, 1).await.ok()?;
    let line = log.lines().rev().find(|line| !line.trim().is_empty())?;
    let token = line.split(':').next()?.trim();
    (token.len() > 2
        && token
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'))
    .then(|| token.to_owned())
}

/// После успеха или отката: каталог выпуска и образы старше предыдущей версии не нужны.
async fn after_settled(config: &HelperConfig, run: &RunRecord, target: &Version) {
    let _ = fs::remove_dir_all(config.state.join(format!("release-{}", target)));
    let Ok(previous) = Version::parse(&run.from) else {
        return;
    };
    let Ok(images) = config.docker.images().await else {
        return;
    };
    for image in images {
        if !image.repository.contains("canterlot-") {
            continue;
        }
        let Ok(version) = Version::parse(&image.tag) else {
            continue;
        };
        if version.key() < previous.key() {
            let _ = config
                .docker
                .run(crate::updater::docker::Invocation::args(&[
                    "image", "rm", &image.id,
                ]))
                .await;
        }
    }
}

fn step(config: &HelperConfig, run: &mut RunRecord, text: &str) -> Result<(), CtlError> {
    run.step(text);
    let _ = record::append_log(&config.state, &run.id, text);
    record::save(&config.state, run)
}

fn finish(
    config: &HelperConfig,
    mut run: RunRecord,
    state: State,
    outcome: &str,
    code: Option<&str>,
    sticky: bool,
) -> Result<RunRecord, CtlError> {
    run.state = state;
    run.outcome = Some(outcome.into());
    run.error_code = code.map(str::to_owned);
    run.sticky_no_restore = run.sticky_no_restore || sticky;
    run.finished_at = Some(Utc::now());
    let text = match code {
        Some(code) => format!("{outcome} ({code})"),
        None => outcome.to_owned(),
    };
    step(config, &mut run, &text)?;
    Ok(run)
}

fn lock_blocking(state: &Path) -> Result<fs::File, CtlError> {
    fs::create_dir_all(state)?;
    let file = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join(".lock"))?;
    flock(&file, FlockOperation::LockExclusive).map_err(io::Error::from)?;
    Ok(file)
}
