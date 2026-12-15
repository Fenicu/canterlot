//! `canterlot update` на машине воркера.
//!
//! Снаружи утилита только ставит себя целевой версии и запускает её же в отдельном
//! временном юните (`systemd-run --user`): перезапуск `canterlot-worker` не должен убить
//! код, который за ним следит. Внутри юнита — переключение `current`, перезапуск и проверка:
//! новая сборка подключилась к хабу и подхватила каждое исполнение, жившее до перезапуска.
//! Иначе ссылка возвращается назад.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use crate::{
    cli::{UpdateArgs, Version},
    error::CtlError,
    fsx,
    layout::Layout,
    ops::{self, OpKind, OpRecord, OpResult},
    release::{self, ReleaseSource, Staged},
    runner::Runner,
    stack::{cmd, run_ok},
    worker::{self, IN_UNIT_ENV, WorkerHost, WorkerStatus, version_key},
};

/// Имя каталога релиза, на который указывает ссылка (любое: старые выкладки называли по sha).
fn link_name(link: &Path) -> Option<String> {
    std::fs::read_link(link)
        .ok()?
        .file_name()?
        .to_str()
        .map(str::to_owned)
}

/// Версия с `--from-dir` — из имени архива воркера, если `--version` не задан.
fn version_in_dir(dir: &Path) -> Result<Version, CtlError> {
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if let Some(rest) = name.strip_prefix("canterlot-worker-")
            && let Some(version) = rest.strip_suffix("-x86_64-linux-gnu.tar.gz")
        {
            return Version::parse(version);
        }
    }
    Err(CtlError::AssetMissing("canterlot-worker archive".into()))
}

async fn target_version(args: &UpdateArgs, src: &ReleaseSource) -> Result<Version, CtlError> {
    match (&args.version, &args.from_dir) {
        (Some(v), _) => Ok(v.clone()),
        (None, Some(dir)) => version_in_dir(dir),
        (None, None) => release::resolve(src, None).await,
    }
}

/// Архив и `SHA256SUMS`: из `--from-dir` или скачанные; второй флаг — удалить ли каталог.
async fn fetch_assets(
    args: &UpdateArgs,
    layout: &Layout,
    src: &ReleaseSource,
    v: &Version,
    asset: &str,
) -> Result<(Staged, bool), CtlError> {
    let names = [asset, "SHA256SUMS"];
    if let Some(dir) = &args.from_dir {
        // Версию каталога `from_dir` читает из имени архива воркера: он есть в любом выпуске.
        let worker = release::asset_names(v).worker;
        let mut wanted = vec![asset, "SHA256SUMS"];
        if asset != worker {
            wanted.push(&worker);
        }
        let staged = release::from_dir(dir, &wanted)?;
        if staged.version != *v {
            return Err(CtlError::BadVersion(format!(
                "{} holds {}, not {v}",
                dir.display(),
                staged.version
            )));
        }
        return Ok((staged, false));
    }
    let home = worker::home_of(layout)?;
    let staging = layout.worker_staging();
    fsx::ensure_dir(home, &staging, 0o700)?;
    Ok((release::fetch(src, v, &names, &staging).await?, true))
}

/// Первый выпуск, читающий версионированный барьер чтения в `hub.toml`.
const READER_FLOOR_MIN_VERSION: (u64, u64, u64) = (1, 76, 0);
const READER_FLOOR_VERSION: i64 = 2;
const FLOOR_WITNESS_FILE: &str = ".bound-reader-floor.toml";
const FLOOR_ROLLBACK_FILE: &str = ".bound-reader-rollback.toml";
const FLOOR_ROLLBACK_BYTES: &[u8] = b"version = 1\n";

enum ReaderFloorState {
    Absent,
    Present,
    Ambiguous(String),
}

struct DataDirLock {
    _file: fs::File,
}

impl Drop for DataDirLock {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self._file, rustix::fs::FlockOperation::Unlock);
    }
}

fn floor_aware(version: &str) -> bool {
    version_key(version).is_some_and(|key| key >= READER_FLOOR_MIN_VERSION)
}

fn floor_aware_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(floor_aware)
}

/// Фактический `data_dir` берём только из `worker.toml`; токен и остальные поля
/// не читаем, а содержимое конфигурации не попадает в ошибки.
fn configured_data_dir(layout: &Layout) -> Result<PathBuf, String> {
    let path = layout.worker_config_dir().join("worker.toml");
    let bytes = fsx::read_regular_bounded(&path, 256 * 1024).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            "worker configuration is missing".to_owned()
        } else {
            "worker configuration cannot be read safely".to_owned()
        }
    })?;
    let text =
        String::from_utf8(bytes).map_err(|_| "worker configuration is not UTF-8".to_owned())?;
    let table: toml::Table =
        toml::from_str(&text).map_err(|_| "worker configuration cannot be parsed".to_owned())?;
    let raw = table
        .get("data_dir")
        .and_then(toml::Value::as_str)
        .ok_or_else(|| "worker configuration has no data_dir".to_owned())?;
    let data_dir = PathBuf::from(raw);
    if !data_dir.is_absolute() {
        return Err("worker data_dir is not absolute".to_owned());
    }
    Ok(data_dir)
}

fn lock_data_dir(data_dir: &Path) -> Result<Option<DataDirLock>, String> {
    match fs::metadata(data_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("worker data directory cannot be inspected".to_owned()),
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err("worker data directory is not a directory".to_owned()),
    }
    let file = fs::File::open(data_dir)
        .map_err(|_| "worker data directory cannot be opened for locking".to_owned())?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)
        .map_err(|_| "worker data directory lock failed".to_owned())?;
    Ok(Some(DataDirLock { _file: file }))
}

fn read_floor_metadata(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fsx::read_regular_bounded(path, 64 * 1024) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("worker metadata cannot be read safely".to_owned()),
    }
}

fn parse_floor_hub(bytes: &[u8]) -> Result<bool, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "hub metadata is not UTF-8".to_owned())?;
    let table: toml::Table =
        toml::from_str(text).map_err(|_| "hub metadata is invalid".to_owned())?;
    match table.get("restore_generation") {
        None => Ok(false),
        Some(toml::Value::String(generation)) => {
            generation
                .parse::<uuid::Uuid>()
                .map_err(|_| "plain restore generation is invalid".to_owned())?;
            Ok(false)
        }
        Some(toml::Value::Table(generation)) => {
            if generation.len() != 2 {
                return Err("versioned restore generation has unexpected fields".to_owned());
            }
            let version = generation
                .get("version")
                .and_then(toml::Value::as_integer)
                .ok_or_else(|| "versioned restore generation has no version".to_owned())?;
            if version != READER_FLOOR_VERSION {
                return Err(format!("unsupported restore generation version {version}"));
            }
            let uuid = generation
                .get("uuid")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| "versioned restore generation has no uuid".to_owned())?;
            uuid.parse::<uuid::Uuid>()
                .map_err(|_| "versioned restore generation UUID is invalid".to_owned())?;
            Ok(true)
        }
        Some(_) => Err("restore generation has an unsupported type".to_owned()),
    }
}

fn parse_floor_witness(bytes: &[u8]) -> Result<(), String> {
    let text =
        std::str::from_utf8(bytes).map_err(|_| "reader floor witness is not UTF-8".to_owned())?;
    let table: toml::Table =
        toml::from_str(text).map_err(|_| "reader floor witness is invalid".to_owned())?;
    if table.len() != 1
        || table.get("version").and_then(toml::Value::as_integer) != Some(READER_FLOOR_VERSION)
    {
        return Err("reader floor witness is invalid".to_owned());
    }
    Ok(())
}

fn inspect_reader_floor(data_dir: &Path) -> ReaderFloorState {
    let hub = match read_floor_metadata(&data_dir.join("hub.toml")) {
        Ok(Some(bytes)) => match parse_floor_hub(&bytes) {
            Ok(floor) => Some(floor),
            Err(detail) => return ReaderFloorState::Ambiguous(detail),
        },
        Ok(None) => None,
        Err(detail) => return ReaderFloorState::Ambiguous(detail),
    };
    let witness = match read_floor_metadata(&data_dir.join(FLOOR_WITNESS_FILE)) {
        Ok(Some(bytes)) => match parse_floor_witness(&bytes) {
            Ok(()) => Some(()),
            Err(detail) => return ReaderFloorState::Ambiguous(detail),
        },
        Ok(None) => None,
        Err(detail) => return ReaderFloorState::Ambiguous(detail),
    };
    match (hub, witness) {
        (Some(true), _) => ReaderFloorState::Present,
        (Some(false), None) | (None, None) => ReaderFloorState::Absent,
        (Some(false), Some(())) => ReaderFloorState::Ambiguous(
            "reader floor witness contradicts plain generation".to_owned(),
        ),
        (None, Some(())) => ReaderFloorState::Ambiguous(
            "reader floor witness exists without hub metadata".to_owned(),
        ),
    }
}

fn intent_exists(data_dir: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(data_dir.join(FLOOR_ROLLBACK_FILE)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err("rollback marker cannot be inspected".to_owned()),
    }
}

fn write_rollback_intent(data_dir: &Path) -> Result<(), String> {
    if intent_exists(data_dir)? {
        return Err("a previous rollback marker already exists".to_owned());
    }
    fsx::write_atomic_mode(
        &data_dir.join(FLOOR_ROLLBACK_FILE),
        FLOOR_ROLLBACK_BYTES,
        0o600,
    )
    .map_err(|_| "rollback marker cannot be written".to_owned())
}

fn remove_rollback_intent(data_dir: &Path) -> Result<(), String> {
    match fs::remove_file(data_dir.join(FLOOR_ROLLBACK_FILE)) {
        Ok(()) => fs::File::open(data_dir)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| "rollback marker directory cannot be synced".to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("rollback marker cannot be removed".to_owned()),
    }
}

fn check_pre_floor_target(layout: &Layout) -> Result<(), CtlError> {
    let data_dir = configured_data_dir(layout).map_err(|detail| {
        CtlError::Other(format!(
            "worker_reader_floor_data_dir: {detail}; a pre-floor target (before 1.76.0) cannot be switched safely"
        ))
    })?;
    let _lock = lock_data_dir(&data_dir)
        .map_err(|detail| CtlError::Other(format!("worker_reader_floor_lock: {detail}")))?;
    match inspect_reader_floor(&data_dir) {
        ReaderFloorState::Absent => Ok(()),
        ReaderFloorState::Present => Err(CtlError::Other(
            "worker_reader_floor_requires_floor_aware_target: the worker data store already has a reader floor; install version 1.76.0 or newer".into(),
        )),
        ReaderFloorState::Ambiguous(detail) => Err(CtlError::Other(format!(
            "worker_reader_floor_ambiguous: {detail}; refusing a pre-floor target"
        ))),
    }
}

/// Перед переключением на до-барьерный релиз оставляет намерение, не дающее
/// работающему новому воркеру записать первый долговечный переход в гонке.
fn prepare_pre_floor_switch(layout: &Layout) -> Result<Option<PathBuf>, CtlError> {
    let data_dir = configured_data_dir(layout).map_err(|detail| {
        CtlError::Other(format!(
            "worker_reader_floor_data_dir: {detail}; a pre-floor target (before 1.76.0) cannot be switched safely"
        ))
    })?;
    let lock = lock_data_dir(&data_dir)
        .map_err(|detail| CtlError::Other(format!("worker_reader_floor_lock: {detail}")))?;
    match inspect_reader_floor(&data_dir) {
        ReaderFloorState::Absent => {}
        ReaderFloorState::Present => {
            return Err(CtlError::Other(
                "worker_reader_floor_requires_floor_aware_target: the worker data store already has a reader floor; install version 1.76.0 or newer".into(),
            ));
        }
        ReaderFloorState::Ambiguous(detail) => {
            return Err(CtlError::Other(format!(
                "worker_reader_floor_ambiguous: {detail}; refusing a pre-floor target"
            )));
        }
    }
    if lock.is_none() {
        return Ok(None);
    }
    write_rollback_intent(&data_dir)
        .map_err(|detail| CtlError::Other(format!("worker_reader_floor_marker: {detail}")))?;
    Ok(Some(data_dir))
}

fn rollback_refusal(target: &Version, previous: &Path, reason: &str, detail: String) -> OpResult {
    OpResult::NeedsOwner {
        steps: vec![
            format!("update to {target} failed: {reason}"),
            format!(
                "automatic rollback to {} was refused: {detail}",
                previous.display()
            ),
            format!(
                "{target} remains current; recover forward: fix the new worker and install a compatible floor-aware release (1.76.0 or newer) instead of starting {}",
                previous.display()
            ),
            "do not remove the worker data marker or its witness and do not restore an older database or data directory".into(),
        ],
    }
}

#[allow(clippy::too_many_arguments)]
async fn rollback_failed_update(
    layout: &Layout,
    runner: &dyn Runner,
    host: &WorkerHost,
    target: &Version,
    previous: &Path,
    reason: &str,
    alive: &[String],
    intent_owned: bool,
) -> OpResult {
    let data_dir = match configured_data_dir(layout) {
        Ok(path) => path,
        Err(detail) => {
            return rollback_refusal(
                target,
                previous,
                reason,
                format!("worker data_dir is unavailable: {detail}"),
            );
        }
    };
    let lock = match lock_data_dir(&data_dir) {
        Ok(lock) => lock,
        Err(detail) => return rollback_refusal(target, previous, reason, detail),
    };
    match inspect_reader_floor(&data_dir) {
        ReaderFloorState::Ambiguous(detail) => {
            return rollback_refusal(target, previous, reason, detail);
        }
        ReaderFloorState::Present if !floor_aware_path(previous) => {
            return rollback_refusal(
                target,
                previous,
                reason,
                "the worker data store has a reader floor that the previous release cannot read"
                    .into(),
            );
        }
        ReaderFloorState::Present | ReaderFloorState::Absent => {}
    }
    let marker_present = lock.is_some();
    if marker_present {
        if intent_owned {
            match intent_exists(&data_dir) {
                Ok(true) => {}
                Ok(false) => {
                    if let Err(detail) = write_rollback_intent(&data_dir) {
                        return rollback_refusal(target, previous, reason, detail);
                    }
                }
                Err(detail) => {
                    return rollback_refusal(target, previous, reason, detail);
                }
            }
        } else if let Err(detail) = write_rollback_intent(&data_dir) {
            return rollback_refusal(target, previous, reason, detail);
        }
    }
    // Намерение уже сохранено на диске; блокировку отпускаем до переключения и
    // перезапуска, чтобы шумный воркер не ждал её дольше короткой проверки.
    drop(lock);
    if let Err(error) = fsx::replace_symlink(previous, &layout.worker_current()) {
        return rollback_refusal(
            target,
            previous,
            reason,
            format!(
                "could not point current back to {}: {error}",
                previous.display()
            ),
        );
    }
    if let Err(error) = restart(runner).await {
        return rollback_refusal(
            target,
            previous,
            reason,
            format!("could not restart onto {}: {error}", previous.display()),
        );
    }
    match wait_reattached(runner, layout, host, None, alive).await {
        Ok(()) => {
            if marker_present && let Err(detail) = remove_rollback_intent(&data_dir) {
                return OpResult::NeedsOwner {
                    steps: vec![
                        format!("update to {target} failed: {reason}"),
                        format!(
                            "returned to {} and it reattached, but the rollback marker could not be removed: {detail}",
                            previous.display()
                        ),
                        "confirm the old worker is healthy, then remove the rollback marker in the worker data directory; new floor-aware operations stay blocked while it exists".into(),
                    ],
                };
            }
            OpResult::RolledBack {
                reason: reason.to_owned(),
            }
        }
        Err(again) => {
            let mut steps = vec![
                format!("update to {target} failed: {reason}"),
                format!(
                    "after returning to {}: {again}",
                    PathBuf::from(previous).display()
                ),
                "check `journalctl --user -u canterlot-worker` and `canterlot-worker status --json --config ~/.config/canterlot/worker.toml`".into(),
            ];
            if marker_present {
                steps.push(
                    "the rollback marker remains in the worker data directory until the previous worker is observed healthy; do not delete it or start a floor-aware worker while the old release is unverified"
                        .into(),
                );
            }
            OpResult::NeedsOwner { steps }
        }
    }
}
async fn launch_in_unit(
    args: &UpdateArgs,
    layout: &Layout,
    runner: &dyn Runner,
    src: &ReleaseSource,
    host: &WorkerHost,
    target: &Version,
) -> Result<OpResult, CtlError> {
    let own = Version::parse(env!("CARGO_PKG_VERSION"))?;
    let ctl = if *target == own {
        match &host.self_exe {
            Some(exe) => worker::install_ctl(layout, exe, target)?,
            None => layout.worker_ctl(target),
        }
    } else {
        let assets = release::asset_names(target);
        let (staged, fetched) = fetch_assets(args, layout, src, target, &assets.ctl).await?;
        let unpacked = layout
            .worker_staging()
            .join(format!(".ctl-{}", uuid::Uuid::now_v7()));
        let result = release::extract_tar_gz(&staged.files[&assets.ctl], &unpacked)
            .and_then(|()| worker::install_ctl(layout, &unpacked.join("canterlot"), target));
        let _ = std::fs::remove_dir_all(&unpacked);
        if fetched {
            let _ = std::fs::remove_dir_all(&staged.dir);
        }
        result?
    };
    let unit = format!("canterlot-update-{}", uuid::Uuid::now_v7());
    let mut args_out = vec![
        "--user".to_owned(),
        "--unit".into(),
        unit,
        "--wait".into(),
        "--collect".into(),
        "--quiet".into(),
        "--pipe".into(),
        format!("--setenv={IN_UNIT_ENV}=1"),
        "--".into(),
        ctl.display().to_string(),
        "update".into(),
        "--version".into(),
        target.to_string(),
    ];
    if let Some(dir) = &args.from_dir {
        args_out.push("--from-dir".into());
        args_out.push(dir.display().to_string());
    }
    if args.force {
        args_out.push("--force".into());
    }
    if args.hub_chain {
        args_out.push("--hub-chain".into());
    }
    let mut run = cmd("systemd-run", &[]);
    run.args = args_out;
    let out = runner.run(run).await?;
    print!("{}", String::from_utf8_lossy(&out.stdout));
    eprint!("{}", String::from_utf8_lossy(&out.stderr));
    // Итог пишет запись операции внутри юнита; код выхода — лишь подтверждение.
    let latest = ops::latest(&layout.worker_ops_dir())?;
    match latest.and_then(|rec| rec.result) {
        Some(result) if out.status == 0 || !matches!(result, OpResult::Done) => Ok(result),
        _ => Err(CtlError::CommandFailed {
            program: "systemd-run canterlot update".into(),
            status: out.status,
        }),
    }
}

pub async fn update_worker(
    args: &UpdateArgs,
    layout: &Layout,
    runner: &dyn Runner,
    src: &ReleaseSource,
    host: &WorkerHost,
) -> Result<OpResult, CtlError> {
    let target = target_version(args, src).await?;
    if !host.in_unit {
        return launch_in_unit(args, layout, runner, src, host, &target).await;
    }
    let ops_dir = layout.worker_ops_dir();
    let _lock = ops::lock(&ops_dir)?;
    let mut rec = ops::begin(
        &ops_dir,
        OpRecord::new(OpKind::Update, Some(target.clone())),
    )?;
    let result = transaction(args, layout, runner, src, host, &target, &ops_dir, &mut rec).await;
    match result {
        Ok(result) => {
            ops::finish(&ops_dir, &mut rec, result.clone())?;
            Ok(result)
        }
        Err(err) => {
            let _ = ops::finish(
                &ops_dir,
                &mut rec,
                OpResult::FailedBeforeChange {
                    reason: err.to_string(),
                },
            );
            Err(err)
        }
    }
}

/// Хаб первым: воркер не обгоняет версию хаба без `--force`.
/// На хосте хаба подсказка называет команду с sudo: хаб обновляет только root.
fn check_hub_first(
    status: &WorkerStatus,
    target: &Version,
    force: bool,
    on_hub_host: bool,
) -> Result<(), CtlError> {
    if force {
        return Ok(());
    }
    let hub = status
        .hub_version
        .as_deref()
        .filter(|_| status.connected)
        .ok_or(CtlError::HubVersionUnknown)?;
    let hub_key = version_key(hub).ok_or(CtlError::HubVersionUnknown)?;
    if version_key(target.as_str()) > Some(hub_key) {
        return Err(if on_hub_host {
            CtlError::HubOlderThanTargetOnHubHost {
                hub: hub.to_owned(),
                target: target.to_string(),
            }
        } else {
            CtlError::HubOlderThanTarget {
                hub: hub.to_owned(),
                target: target.to_string(),
            }
        });
    }
    Ok(())
}

/// В цепочке на хосте хаба воркер обновляется сразу после перезапуска хаба и может ещё
/// не видеть его новую версию (переподключение идёт с задержкой). Ждём ограниченное
/// время и возвращаем последнюю причину; отдельный вызов обновления падает сразу.
async fn wait_for_hub(
    runner: &dyn Runner,
    layout: &Layout,
    host: &WorkerHost,
    target: &Version,
    force: bool,
    on_hub_host: bool,
) -> Result<WorkerStatus, CtlError> {
    let mut last = CtlError::HubVersionUnknown;
    for n in 0..host.hub_wait_polls.max(1) {
        if n > 0 {
            tokio::time::sleep(host.hub_wait_delay).await;
        }
        match worker::worker_status(runner, layout).await {
            Ok(status) => match check_hub_first(&status, target, force, on_hub_host) {
                Ok(()) => return Ok(status),
                Err(err) => last = err,
            },
            Err(err) => last = err,
        }
    }
    Err(last)
}

/// Каталоги релизов, из которых запущены живые сопровождения. Бинарь, которого уже нет
/// на диске, — отказ: такое сопровождение нечем перезапустить и нечего сохранять.
fn releases_in_use(layout: &Layout, status: &WorkerStatus) -> Result<BTreeSet<String>, CtlError> {
    let releases = layout.worker_releases();
    let canonical = std::fs::canonicalize(&releases).unwrap_or(releases.clone());
    let mut used = BTreeSet::new();
    for exec in &status.executions {
        let Some(exe) = &exec.supervisor_exe else {
            continue;
        };
        if !exe.is_file() {
            return Err(CtlError::SupervisorBinaryMissing(format!(
                "execution {}: {}",
                exec.id,
                exe.display()
            )));
        }
        for base in [&canonical, &releases] {
            if let Ok(rest) = exe.strip_prefix(base)
                && let Some(first) = rest.components().next()
            {
                used.insert(first.as_os_str().to_string_lossy().into_owned());
            }
        }
    }
    Ok(used)
}

/// Удаляет старые релизы с именем-версией, кроме `current`, `previous` и занятых живыми
/// сопровождениями. Чужие имена (sha прежних выкладок) и ссылки не трогаются.
fn retain(layout: &Layout, keep: &BTreeSet<String>) -> Result<(), CtlError> {
    let entries = match std::fs::read_dir(layout.worker_releases()) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if keep.contains(&name) || Version::parse(&name).is_err() {
            continue;
        }
        let meta = std::fs::symlink_metadata(entry.path())?;
        if meta.is_dir() {
            // remove_dir_all не идёт по ссылкам внутри каталога.
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

async fn restart(runner: &dyn Runner) -> Result<(), CtlError> {
    run_ok(
        runner,
        "systemctl --user restart",
        worker::systemctl_user(&["restart", "canterlot-worker"]),
    )
    .await
    .map(|_| ())
}

/// Ждёт сборку `version` на связи с хабом, и чтобы каждое из `alive` снова было подхвачено.
async fn wait_reattached(
    runner: &dyn Runner,
    layout: &Layout,
    host: &WorkerHost,
    version: Option<&str>,
    alive: &[String],
) -> Result<(), String> {
    worker::poll(host, || async {
        let status = worker::worker_status(runner, layout)
            .await
            .map_err(|err| err.to_string())?;
        if let Some(version) = version
            && status.version != version
        {
            return Err(format!("worker runs {} (want {version})", status.version));
        }
        if !status.connected {
            return Err(format!("worker {} is not connected", status.version));
        }
        let missing: Vec<&str> = alive
            .iter()
            .filter(|id| {
                !status
                    .executions
                    .iter()
                    .any(|exec| exec.id == **id && exec.attached)
            })
            .map(String::as_str)
            .collect();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(format!("executions not reattached: {}", missing.join(", ")))
        }
    })
    .await
}

#[allow(clippy::too_many_arguments)]
async fn transaction(
    args: &UpdateArgs,
    layout: &Layout,
    runner: &dyn Runner,
    src: &ReleaseSource,
    host: &WorkerHost,
    target: &Version,
    ops_dir: &Path,
    rec: &mut OpRecord,
) -> Result<OpResult, CtlError> {
    let current_link = layout.worker_current();
    let previous_name = link_name(&current_link);
    if let Some(prev) = previous_name.as_deref() {
        rec.previous = Version::parse(prev).ok();
        if let (Some(have), Some(want)) = (version_key(prev), version_key(target.as_str())) {
            if want < have {
                return Err(CtlError::DowngradeRefused {
                    current: prev.to_owned(),
                    target: target.to_string(),
                });
            }
            if want == have {
                return Ok(OpResult::Done);
            }
        }
    }

    ops::advance(ops_dir, rec, "preflight")?;
    let on_hub_host = layout.install_toml().is_file();
    let before = if args.hub_chain {
        wait_for_hub(runner, layout, host, target, args.force, on_hub_host).await?
    } else {
        let before = match worker::worker_status(runner, layout).await {
            Ok(status) => status,
            Err(_) if args.force => WorkerStatus::default(),
            Err(_) => return Err(CtlError::HubVersionUnknown),
        };
        check_hub_first(&before, target, args.force, on_hub_host)?;
        before
    };
    let in_use = releases_in_use(layout, &before)?;
    let alive: Vec<String> = before.executions.iter().map(|e| e.id.clone()).collect();
    let pre_floor_target = !floor_aware(target.as_str());
    if pre_floor_target {
        check_pre_floor_target(layout)?;
    }

    ops::advance(ops_dir, rec, "stage")?;
    let assets = release::asset_names(target);
    let (staged, fetched) = fetch_assets(args, layout, src, target, &assets.worker).await?;
    let installed = worker::install_release(layout, &staged.files[&assets.worker], target);
    if fetched {
        let _ = std::fs::remove_dir_all(&staged.dir);
    }
    installed?;

    let previous_rel = std::fs::read_link(&current_link).ok();
    let pre_floor_intent = if pre_floor_target {
        prepare_pre_floor_switch(layout)?
    } else {
        None
    };
    let switched = (|| -> Result<(), CtlError> {
        ops::advance(ops_dir, rec, "switch")?;
        if let Some(prev) = &previous_rel {
            fsx::replace_symlink(prev, &layout.worker_previous())?;
        }
        fsx::replace_symlink(&Path::new("releases").join(target.as_str()), &current_link)?;
        Ok(())
    })();
    if let Err(error) = switched {
        if let Some(data_dir) = pre_floor_intent.as_deref() {
            let _ = remove_rollback_intent(data_dir);
        }
        return Err(error);
    }
    if let Err(error) = restart(runner).await {
        let mut steps = vec![
            format!("update to {target} switched current, but restart failed: {error}"),
            format!(
                "current points to {target}; check the worker and recover forward instead of starting an incompatible release"
            ),
        ];
        if pre_floor_intent.is_some() {
            steps.push(
                "the rollback marker remains in the worker data directory and blocks a floor-aware worker from writing until the switch is resolved"
                    .into(),
            );
        }
        return Ok(OpResult::NeedsOwner { steps });
    }

    if let Err(error) = ops::advance(ops_dir, rec, "verify") {
        return Ok(OpResult::NeedsOwner {
            steps: vec![
                format!(
                    "update to {target} switched current and restarted, but the operation record could not be advanced: {error}"
                ),
                format!("current points to {target}; check the worker and recover forward"),
            ],
        });
    }
    let failure = wait_reattached(runner, layout, host, Some(target.as_str()), &alive)
        .await
        .err();
    let Some(reason) = failure else {
        if let Some(data_dir) = pre_floor_intent.as_deref()
            && let Err(detail) = remove_rollback_intent(data_dir)
        {
            return Ok(OpResult::NeedsOwner {
                steps: vec![
                    format!(
                        "updated to {target} and verified the worker, but the rollback marker could not be removed: {detail}"
                    ),
                    format!(
                        "current points to {target}; confirm the worker is healthy, then remove the rollback marker in the worker data directory so future floor-aware operations can proceed"
                    ),
                ],
            });
        }
        let mut keep = in_use;
        keep.insert(target.to_string());
        keep.extend(previous_name);
        if let Err(error) = retain(layout, &keep) {
            return Ok(OpResult::NeedsOwner {
                steps: vec![
                    format!(
                        "updated to {target} and verified the worker, but release cleanup failed: {error}"
                    ),
                    format!(
                        "current points to {target}; check the worker and clean old releases separately"
                    ),
                ],
            });
        }
        return Ok(OpResult::Done);
    };

    if let Err(error) = ops::advance(ops_dir, rec, "rollback") {
        return Ok(OpResult::NeedsOwner {
            steps: vec![
                format!("update to {target} failed: {reason}"),
                format!("could not record the rollback phase: {error}"),
                format!(
                    "{target} remains current; recover forward instead of starting an incompatible previous release"
                ),
            ],
        });
    }
    let Some(prev) = previous_rel else {
        if let Some(data_dir) = pre_floor_intent.as_deref() {
            let _ = remove_rollback_intent(data_dir);
        }
        return Ok(OpResult::NeedsOwner {
            steps: vec![format!(
                "the new worker did not come up ({reason}) and there is no previous release to return to"
            )],
        });
    };
    Ok(rollback_failed_update(
        layout,
        runner,
        host,
        target,
        &prev,
        &reason,
        &alive,
        pre_floor_intent.is_some(),
    )
    .await)
}
