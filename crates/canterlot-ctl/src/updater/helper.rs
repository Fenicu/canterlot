//! `canterlot updater helper`: отдельный контейнер, который переживает `up -d`.
//! Он держит блокировку состояния, меняет файлы, поднимает стек и решает по матрице
//! исходов, откатывать ли файлы. Все входы — запись прогона и проверенные файлы.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read as _, Write as _},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use chrono::Utc;
use rustix::fs::{FlockOperation, OFlags, flock};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    cli::Version,
    error::CtlError,
    updater::{
        RELEASE_FILES,
        docker::{CommandOutput, Compose, Container, Docker, parse_compose_ps},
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
    /// Предел `docker compose pull`; задаётся и тестами.
    pub pull_timeout: Duration,
}

struct Replace {
    install: PathBuf,
    name: String,
    bytes: Vec<u8>,
    /// Хэш новых байтов: перед откатом проверяем, что установка всё ещё наша.
    new_hash: String,
    prev: PathBuf,
    /// Хэш резервной копии: подменённую или недописанную не восстанавливаем.
    prev_hash: Option<String>,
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
    // Helper запускается только на подготовленную запись: опоздавший (запись уже
    // failed, идёт другой прогон или другой helper) не должен менять файлы.
    if run.state != State::Applying || run.phase.as_deref() != Some("prepared") {
        return Err(CtlError::Other(format!(
            "run_not_prepared: state {}, phase {}",
            run.state.as_str(),
            run.phase.as_deref().unwrap_or("-")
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

    set_phase(&config, &mut run, "backup")?;
    step(&config, &mut run, "backing up the installed release files")?;
    if backup_once(&mut replaced, &from).is_err() {
        return finish(
            &config,
            run,
            State::Failed,
            "failed",
            Some("backup_failed"),
            false,
        );
    }
    rotate(&config.config_files, &from);

    // Сначала прочная отметка: если helper умрёт посреди замены, следующий preflight
    // будет знать, что файлы уже трогались, и не станет сверять их с контейнерами.
    run.files_replaced = true;
    set_phase(&config, &mut run, "replacing")?;
    step(
        &config,
        &mut run,
        "replacing files with the verified release",
    )?;
    if replace_all(&replaced).is_err() {
        if !run.sticky_no_restore {
            let _ = restore_files(&replaced);
        }
        return finish(
            &config,
            run,
            State::Failed,
            "failed",
            Some("replace_failed"),
            false,
        );
    }

    set_phase(&config, &mut run, "pulling")?;
    step(&config, &mut run, "pulling images")?;
    let pulled = compose
        .run(&config.docker, &["pull"], Some(config.pull_timeout))
        .await;
    let pull_failed = match &pulled {
        Ok(output) => !output.succeeded(),
        Err(CtlError::CommandTimeout { .. }) => true,
        Err(_) => true,
    };
    if pull_failed {
        // На липком повторе файлы уже новые: откат вернул бы старый выпуск к, возможно,
        // уже мигрированной базе. Возвращаем только то, что было в начале этой попытки.
        if run.sticky_no_restore {
            return finish(
                &config,
                run,
                State::Failed,
                "failed",
                Some("pull_failed"),
                true,
            );
        }
        if restore_files(&replaced).is_err() {
            return finish(
                &config,
                run,
                State::Failed,
                "failed",
                Some("restore_conflict"),
                false,
            );
        }
        return finish(
            &config,
            run,
            State::Restored,
            "restored",
            Some("pull_failed"),
            false,
        );
    }

    // Сначала новый init снимет дамп и мигрирует базу, и старый хаб не должен писать в неё
    // под ним. Остановка до `up -d`, но после pull: стек стоит только на время установки.
    // Остановленное без файлов — половина работы, поэтому отказ возвращает файлы и
    // поднимает старый выпуск тем же путём, что и прочие отказы до миграций.
    set_phase(&config, &mut run, "stopping")?;
    step(&config, &mut run, "stopping the running stack")?;
    // Свой предел вместо `up_timeout`: `stop` ждёт `stop_grace_period` воркера (60 с), а не
    // медленный старт нового хаба.
    let stopped = compose
        .run(&config.docker, &["stop", "hub", "worker"], None)
        .await;
    if !matches!(&stopped, Ok(output) if output.succeeded()) {
        // На липком повторе файлы уже новые: назад нельзя, но и новый init над живым хабом
        // тоже. Владелец увидит отказ и разберётся.
        if run.sticky_no_restore {
            return finish(
                &config,
                run,
                State::Failed,
                "failed",
                Some("stop_failed"),
                true,
            );
        }
        return restore(
            &config,
            &compose,
            &replaced,
            run,
            Some("stop_failed"),
            &target,
        )
        .await;
    }

    set_phase(&config, &mut run, "starting")?;
    run.state = State::WaitingInit;
    step(&config, &mut run, "starting the stack")?;
    let watch = UpWatch {
        before: current_init(&config, &compose).await.ok().flatten(),
        started: Utc::now(),
    };
    let up = compose
        .run(&config.docker, &["up", "-d"], Some(config.up_timeout))
        .await;
    match up {
        Err(CtlError::CommandTimeout { .. }) => {
            finish(&config, run, State::Failed, "failed", Some("timeout"), true)
        }
        Err(_) => finish(
            &config,
            run,
            State::Failed,
            "failed",
            Some("docker_error"),
            true,
        ),
        Ok(output) => decide(&config, &compose, &replaced, run, &target, &output, &watch).await,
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
            new_hash: sha256(&bytes),
            bytes,
            prev: PathBuf::new(),
            prev_hash: None,
        });
    }
    if files.is_empty() {
        return Ok(None);
    }
    Ok(Some(files))
}

fn replace_all(files: &[Replace]) -> io::Result<()> {
    for file in files {
        replace_file(file)?;
    }
    Ok(())
}

/// Копия установленного файла в `<файл>.<OLD>.prev` один раз: существующую не
/// перезаписывает. Копия пишется во временный файл, синхронизируется и публикуется
/// `link` без замены, поэтому оборванная копия не выглядит готовой.
fn backup_once(files: &mut [Replace], from: &Version) -> io::Result<()> {
    for file in files {
        let prev = file
            .install
            .with_file_name(format!("{}.{}.prev", file.name, from));
        if fs::symlink_metadata(&prev).is_err() {
            let (bytes, meta) = read_regular(&file.install)?;
            let mode = meta.mode() & 0o7777;
            let parent = file.install.parent().unwrap_or_else(|| Path::new("."));
            let tmp = parent.join(format!(".{}.prev.{}.tmp", file.name, Uuid::now_v7()));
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
            let published = match fs::hard_link(&tmp, &prev) {
                Ok(()) => Ok(()),
                // Копию успел создать другой процесс: используем её.
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                Err(err) => Err(err),
            };
            let _ = fs::remove_file(&tmp);
            published?;
            fs::File::open(parent)?.sync_all()?;
        }
        let (prev_bytes, _) = read_regular(&prev)?;
        // Копия обязана быть тем выпуском, с которого начинаем: файл `<имя>.prev` с
        // чужим заголовком вернул бы при откате несовместимый набор.
        if header_version(&String::from_utf8_lossy(&prev_bytes)).as_ref() != Some(from) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "backup_version_mismatch",
            ));
        }
        file.prev_hash = Some(sha256(&prev_bytes));
        file.prev = prev;
    }
    Ok(())
}

fn sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Чтение без перехода по символической ссылке: подложенный `.prev` не должен
/// увести helper к чужому файлу. Читается только обычный файл.
fn read_regular(path: &Path) -> io::Result<(Vec<u8>, fs::Metadata)> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok((bytes, meta))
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
    let (_, meta) = read_regular(&file.install)?;
    write_preserving(&file.install, &file.bytes, &meta)
}

fn write_preserving(path: &Path, bytes: &[u8], meta: &fs::Metadata) -> io::Result<()> {
    let mode = meta.mode() & 0o7777;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let tmp = parent.join(format!(".{name}.{}.tmp", Uuid::now_v7()));
    let mut handle = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)?;
    handle.write_all(bytes)?;
    handle.sync_all()?;
    drop(handle);
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    std::os::unix::fs::chown(&tmp, Some(meta.uid()), Some(meta.gid()))?;
    fs::rename(&tmp, path)?;
    fs::File::open(parent)?.sync_all()
}

/// Возвращает файлы только если установка всё ещё содержит записанные нами байты,
/// а резервная копия совпадает с хэшем, снятым при бэкапе. Иначе — не трогаем.
fn restore_files(files: &[Replace]) -> io::Result<()> {
    for file in files {
        let (current, _) = read_regular(&file.install)?;
        if sha256(&current) != file.new_hash {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "restore_conflict",
            ));
        }
        let (bytes, meta) = read_regular(&file.prev)?;
        if file.prev_hash.as_deref() != Some(sha256(&bytes).as_str()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "backup_changed",
            ));
        }
        write_preserving(&file.install, &bytes, &meta)?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InitOutcome {
    /// init этого запуска не создавался или не начинал работу.
    NotStarted,
    /// init этого запуска завершился с кодом.
    Exit(i64),
    /// Состояние прочитать не удалось: откат запрещён, пока не известно, были ли миграции.
    Unknown,
}

/// Снимок вокруг `up -d`: какой init был до запуска и когда начали.
struct UpWatch {
    before: Option<Container>,
    started: chrono::DateTime<Utc>,
}

async fn decide(
    config: &HelperConfig,
    compose: &Compose,
    replaced: &[Replace],
    run: RunRecord,
    target: &Version,
    up: &CommandOutput,
    watch: &UpWatch,
) -> Result<RunRecord, CtlError> {
    let (init, init_id) = match current_init(config, compose).await {
        Err(_) => (InitOutcome::Unknown, None),
        Ok(None) => (InitOutcome::NotStarted, None),
        Ok(Some(container)) => (
            classify_init(&container, watch.before.as_ref(), watch.started),
            Some(container.id.clone()),
        ),
    };
    let sticky = run.sticky_no_restore;

    match (up.succeeded(), init) {
        (true, InitOutcome::NotStarted) => finish(
            config,
            run,
            State::Failed,
            "failed",
            Some("service_failed"),
            true,
        ),
        (true, InitOutcome::Unknown) => finish(
            config,
            run,
            State::Failed,
            "failed",
            Some("init_unknown"),
            true,
        ),
        (true, InitOutcome::Exit(0)) => {
            if wait_hub_healthy(config, compose).await {
                after_settled(config, &run, target).await;
                finish(config, run, State::Done, "done", None, false)
            } else {
                finish(
                    config,
                    run,
                    State::Failed,
                    "failed",
                    Some("hub_unhealthy"),
                    true,
                )
            }
        }
        (true, InitOutcome::Exit(3)) if !sticky => {
            let code = init_log_code(config, init_id.as_deref()).await;
            restore(
                config,
                compose,
                replaced,
                run,
                Some(code.as_deref().unwrap_or("init_exit_3")),
                target,
            )
            .await
        }
        (true, InitOutcome::Exit(_)) => finish(
            config,
            run,
            State::Failed,
            "failed",
            Some("init_failed"),
            true,
        ),
        (false, InitOutcome::NotStarted) if !sticky => {
            restore(
                config,
                compose,
                replaced,
                run,
                Some("init_not_started"),
                target,
            )
            .await
        }
        (false, InitOutcome::Exit(3)) if !sticky => {
            let code = init_log_code(config, init_id.as_deref()).await;
            restore(
                config,
                compose,
                replaced,
                run,
                Some(code.as_deref().unwrap_or("init_exit_3")),
                target,
            )
            .await
        }
        (false, InitOutcome::Unknown) => finish(
            config,
            run,
            State::Failed,
            "failed",
            Some("init_unknown"),
            true,
        ),
        (false, InitOutcome::Exit(_)) => finish(
            config,
            run,
            State::Failed,
            "failed",
            Some("init_failed"),
            true,
        ),
        // `up -d` упал раньше, чем создал init, и цель липкая: отката не будет, а
        // `init_exit_3` здесь был бы выдуманным кодом выхода никогда не запускавшегося init.
        (false, InitOutcome::NotStarted) => finish(
            config,
            run,
            State::Failed,
            "failed",
            Some("init_failed"),
            true,
        ),
    }
}

/// init этого запуска ищем по id, а не только по имени сервиса: в ps мог остаться
/// контейнер прошлой попытки, и его код выхода ничего не говорит о новой.
async fn current_init(
    config: &HelperConfig,
    compose: &Compose,
) -> Result<Option<Container>, CtlError> {
    let services = compose_ps(config, compose).await?;
    let Some(init) = services.iter().find(|service| service.service == "init") else {
        return Ok(None);
    };
    config.docker.inspect_state(&init.id).await
}

fn classify_init(
    container: &Container,
    before: Option<&Container>,
    up_started: chrono::DateTime<Utc>,
) -> InitOutcome {
    if container.state.status == "created" {
        return InitOutcome::NotStarted;
    }
    if container.state.running
        || matches!(
            container.state.status.as_str(),
            "running" | "restarting" | "paused" | "removing" | "dead"
        )
    {
        return InitOutcome::Unknown;
    }
    if container.state.started_at.is_empty() || container.state.started_at.starts_with("0001-01-01")
    {
        return InitOutcome::NotStarted;
    }
    if let Some(before) = before
        && before.id == container.id
        && before.state.started_at == container.state.started_at
    {
        // Тот же запуск, что был до `up -d`: эта попытка init не перезапускала.
        return InitOutcome::NotStarted;
    }
    let Ok(started) = chrono::DateTime::parse_from_rfc3339(&container.state.started_at) else {
        return InitOutcome::Unknown;
    };
    let started = started.with_timezone(&Utc);
    if started + chrono::Duration::seconds(2) < up_started {
        return InitOutcome::NotStarted;
    }
    if container.state.status == "exited" {
        InitOutcome::Exit(container.state.exit_code)
    } else {
        InitOutcome::Unknown
    }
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
    set_phase(config, &mut run, "restoring")?;
    step(config, &mut run, "restoring the previous release files")?;
    if restore_files(replaced).is_err() {
        return finish(
            config,
            run,
            State::Failed,
            "failed",
            Some("restore_conflict"),
            false,
        );
    }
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
            true,
        );
    }
    after_settled(config, &run, target).await;
    finish(config, run, State::Restored, "restored", code, false)
}

async fn compose_ps(
    config: &HelperConfig,
    compose: &Compose,
) -> Result<Vec<crate::updater::docker::ComposeService>, CtlError> {
    let output = compose
        .run(&config.docker, &["ps", "-a", "--format", "json"], None)
        .await?;
    if !output.succeeded() {
        return Err(CtlError::Other("compose_ps_failed".into()));
    }
    parse_compose_ps(&output.stdout)
}

async fn wait_hub_healthy(config: &HelperConfig, compose: &Compose) -> bool {
    let deadline = tokio::time::Instant::now() + config.health_timeout;
    loop {
        let services = compose_ps(config, compose).await.unwrap_or_default();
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

/// После успеха или отката: каталог выпуска и образы, которых нет ни в новых файлах,
/// ни в резервных копиях рядом, не нужны. Версия по тегу не годится: настоящие образы
/// закреплены по digest, и их тег `<none>`.
async fn after_settled(config: &HelperConfig, run: &RunRecord, target: &Version) {
    let _ = fs::remove_dir_all(config.state.join(format!("release-{}", target)));
    let referenced = referenced_images(config, &run.repositories);
    let Ok(images) = config.docker.images().await else {
        return;
    };
    let mut remove = BTreeSet::new();
    for image in images {
        // Только репозитории, записанные для этой установки: чужой образ с похожим
        // именем не наш.
        if !run
            .repositories
            .iter()
            .any(|repo| repo == &image.repository)
        {
            continue;
        }
        let tagged = format!("{}:{}", image.repository, image.tag);
        if referenced.contains(&tagged) {
            continue;
        }
        if !image.digest.is_empty()
            && referenced.contains(&format!("{}@{}", image.repository, image.digest))
        {
            continue;
        }
        remove.insert(image.id);
    }
    for id in remove {
        let _ = config
            .docker
            .run(crate::updater::docker::Invocation::args(&[
                "image", "rm", &id,
            ]))
            .await;
    }
}

/// Ссылки на образы в файлах установки и в `<файл>.<версия>.prev` рядом с ними.
/// Читаются только четыре файла выпуска и их резервные копии.
fn referenced_images(config: &HelperConfig, repositories: &[String]) -> BTreeSet<String> {
    let mut references = BTreeSet::new();
    let mut directories = BTreeSet::new();
    for file in &config.config_files {
        let Some(name) = file.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !RELEASE_FILES.contains(&name) {
            continue;
        }
        if let Some(parent) = file.parent() {
            directories.insert(parent.to_path_buf());
        }
    }
    for directory in directories {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            if !is_release_or_prev(&entry.file_name().to_string_lossy()) {
                continue;
            }
            let Ok(text) = fs::read_to_string(entry.path()) else {
                continue;
            };
            for token in text.split_whitespace() {
                if let Some(reference) = image_reference(token, repositories) {
                    references.insert(reference);
                }
            }
        }
    }
    references
}

fn is_release_or_prev(name: &str) -> bool {
    RELEASE_FILES.contains(&name)
        || RELEASE_FILES.iter().any(|release| {
            name.strip_prefix(&format!("{release}."))
                .and_then(|rest| rest.strip_suffix(".prev"))
                .is_some_and(|version| Version::parse(version).is_ok())
        })
}

/// Токен файла, который называет образ одного из репозиториев установки: `repo:тег`
/// или `repo@sha256:…`. Кавычки и запятая по краям отбрасываются.
fn image_reference(token: &str, repositories: &[String]) -> Option<String> {
    let token = token.trim_matches(|ch: char| ch == '"' || ch == '\'' || ch == ',');
    repositories.iter().find_map(|repository| {
        let rest = token.strip_prefix(repository.as_str())?;
        if rest.starts_with(':') || rest.starts_with('@') {
            Some(token.to_owned())
        } else {
            None
        }
    })
}

fn step(config: &HelperConfig, run: &mut RunRecord, text: &str) -> Result<(), CtlError> {
    run.step(text);
    let _ = record::append_log(&config.state, &run.id, text);
    record::save(&config.state, run)
}

/// Фаза пишется до необратимого шага: её прочитает следующий процесс после сбоя.
fn set_phase(config: &HelperConfig, run: &mut RunRecord, phase: &str) -> Result<(), CtlError> {
    run.phase = Some(phase.into());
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
    // Успех цели снимает запрет отката: следующий выпуск не должен упираться в старую ошибку.
    let clears_block = matches!(state, State::Done | State::Restored);
    run.state = state;
    run.outcome = Some(outcome.into());
    run.error_code = code.map(str::to_owned);
    run.sticky_no_restore = if clears_block {
        false
    } else {
        run.sticky_no_restore || sticky
    };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_all_stops_at_the_first_unreadable_destination() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("compose.yaml");
        std::fs::write(&first, b"old").unwrap();
        let second = dir.path().join("missing/compose.updater.yaml");
        let bytes = b"new";
        let files = vec![
            Replace {
                install: first.clone(),
                name: "compose.yaml".into(),
                new_hash: sha256(bytes),
                bytes: bytes.to_vec(),
                prev: PathBuf::new(),
                prev_hash: None,
            },
            Replace {
                install: second,
                name: "compose.updater.yaml".into(),
                new_hash: sha256(bytes),
                bytes: bytes.to_vec(),
                prev: PathBuf::new(),
                prev_hash: None,
            },
        ];
        assert!(replace_all(&files).is_err());
        // Первый файл уже заменён: helper обязан записать отказ, а не выйти молча.
        assert_eq!(std::fs::read(&first).unwrap(), b"new");
    }
}
