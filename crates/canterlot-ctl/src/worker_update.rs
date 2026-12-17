//! `canterlot update` на машине воркера.
//!
//! Снаружи утилита только ставит себя целевой версии и запускает её же в отдельном
//! временном юните (`systemd-run --user`): перезапуск `canterlot-worker` не должен убить
//! код, который за ним следит. Внутри юнита — переключение `current`, перезапуск и проверка:
//! новая сборка подключилась к хабу и подхватила каждое исполнение, жившее до перезапуска.
//! Иначе ссылка возвращается назад.

#[cfg(debug_assertions)]
use std::cell::RefCell;

use std::{
    collections::BTreeSet,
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
    worker_floor::{self, PreFloorSwitch, ReaderFloorState, RollbackIntent},
};

#[cfg(debug_assertions)]
type SwitchHook = Box<dyn Fn()>;
#[cfg(debug_assertions)]
type SwitchHookSlot = RefCell<Option<SwitchHook>>;

#[cfg(debug_assertions)]
thread_local! {
    static BEFORE_FORWARD_SWITCH: SwitchHookSlot = const { RefCell::new(None) };
    static BEFORE_ROLLBACK_SWITCH: SwitchHookSlot = const { RefCell::new(None) };
}

/// Тестовый шов непосредственно перед разрушительной сменой ссылки вперёд.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn set_before_forward_switch_hook(hook: impl Fn() + 'static) {
    BEFORE_FORWARD_SWITCH.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

/// Тестовый шов непосредственно перед разрушительной сменой ссылки назад.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn set_before_rollback_switch_hook(hook: impl Fn() + 'static) {
    BEFORE_ROLLBACK_SWITCH.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(debug_assertions)]
fn run_before_forward_switch_hook() {
    BEFORE_FORWARD_SWITCH.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

#[cfg(debug_assertions)]
fn run_before_rollback_switch_hook() {
    BEFORE_ROLLBACK_SWITCH.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

#[cfg(not(debug_assertions))]
fn run_before_forward_switch_hook() {}

#[cfg(not(debug_assertions))]
fn run_before_rollback_switch_hook() {}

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

async fn launch_in_unit(
    args: &UpdateArgs,
    layout: &Layout,
    runner: &dyn Runner,
    src: &ReleaseSource,
    host: &WorkerHost,
    target: &Version,
) -> Result<OpResult, CtlError> {
    let own = Version::parse(env!("CARGO_PKG_VERSION"))?;
    let target_pre_v3 = !worker_floor::v3_capable(target.as_str());
    let ctl = if *target == own {
        match &host.self_exe {
            Some(exe) => worker::install_ctl(layout, exe, target)?,
            None => layout.worker_ctl(target),
        }
    } else if target_pre_v3 {
        // Целевой ctl до 1.78 не знает о третьем барьере и не может сериализовать
        // смену ссылки с одновременным переходом хранилища; решение остаётся у этой утилиты.
        match &host.self_exe {
            Some(exe) => worker::install_ctl(layout, exe, &own)?,
            None => {
                let installed = layout.worker_ctl(&own);
                if installed.is_file() {
                    worker::install_ctl(layout, &installed, &own)?;
                    installed
                } else {
                    return Err(CtlError::Other(format!(
                        "aware_controller_unavailable: an aware controller ({own}) is required to switch to pre-v3 target {target}"
                    )));
                }
            }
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
    let _guard = ops::lock_operation(&ops_dir)?;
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
#[derive(Clone, Copy)]
enum ExpectedReader<'a> {
    Exact(&'a str),
    OtherThan(&'a str),
}

fn reader_matches(status: &WorkerStatus, expected: ExpectedReader<'_>) -> Result<(), String> {
    if !status.connected {
        return Err(format!("worker {} is not connected", status.version));
    }
    match expected {
        ExpectedReader::Exact(want) if status.version == want => Ok(()),
        ExpectedReader::Exact(want) => Err(format!(
            "worker reports version {} (expected {want})",
            status.version
        )),
        ExpectedReader::OtherThan(target)
            if !status.version.is_empty() && status.version != target =>
        {
            Ok(())
        }
        ExpectedReader::OtherThan(target) => Err(format!(
            "worker reports version {} (expected a previous release other than {target})",
            status.version
        )),
    }
}

async fn wait_reader_identity(
    runner: &dyn Runner,
    layout: &Layout,
    host: &WorkerHost,
    expected: ExpectedReader<'_>,
) -> Result<(), String> {
    worker::poll(host, || async {
        let status = worker::worker_status(runner, layout)
            .await
            .map_err(|err| err.to_string())?;
        reader_matches(&status, expected)
    })
    .await
}

async fn wait_executions_attached(
    runner: &dyn Runner,
    layout: &Layout,
    host: &WorkerHost,
    expected: ExpectedReader<'_>,
    alive: &[String],
) -> Result<(), String> {
    worker::poll(host, || async {
        let status = worker::worker_status(runner, layout)
            .await
            .map_err(|err| err.to_string())?;
        reader_matches(&status, expected)?;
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

async fn verify_target_worker(
    runner: &dyn Runner,
    layout: &Layout,
    host: &WorkerHost,
    target: &Version,
    alive: &[String],
) -> Result<(), String> {
    let expected = ExpectedReader::Exact(target.as_str());
    wait_reader_identity(runner, layout, host, expected).await?;
    wait_executions_attached(runner, layout, host, expected, alive).await
}

async fn wait_same_version_healthy(
    runner: &dyn Runner,
    layout: &Layout,
    host: &WorkerHost,
    target: &Version,
) -> Result<(), String> {
    let expected = ExpectedReader::Exact(target.as_str());
    worker::poll(host, || async {
        let status = worker::worker_status(runner, layout)
            .await
            .map_err(|err| err.to_string())?;
        reader_matches(&status, expected)?;
        let unattached: Vec<&str> = status
            .executions
            .iter()
            .filter(|exec| !exec.attached)
            .map(|exec| exec.id.as_str())
            .collect();
        if unattached.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "executions not attached: {}",
                unattached.join(", ")
            ))
        }
    })
    .await
}

fn link_observation(layout: &Layout) -> String {
    match std::fs::read_link(layout.worker_current()) {
        Ok(target) => format!("current points to {}", target.display()),
        Err(error) => format!("current link is unreadable ({})", error.kind()),
    }
}

fn configured_data_dir_gate(layout: &Layout) -> Result<PathBuf, CtlError> {
    worker_floor::configured_data_dir(layout)
        .map_err(|detail| CtlError::Other(format!("worker_reader_floor_data_dir: {detail}")))
}

fn check_forward_floor_under_lock(data_dir: &Path, target: &Version) -> Result<(), String> {
    let _lock = worker_floor::lock_data_dir(data_dir)
        .map_err(|detail| format!("worker_reader_floor_data_dir: {detail}"))?;
    match worker_floor::inspect_reader_floor(data_dir) {
        ReaderFloorState::Absent => Ok(()),
        ReaderFloorState::Present(floor)
            if worker_floor::satisfies_floor(target.as_str(), floor) =>
        {
            Ok(())
        }
        ReaderFloorState::Present(floor) => Err(worker_floor::required_floor_error(floor)),
        ReaderFloorState::Ambiguous(detail) => {
            Err(format!("worker_reader_floor_ambiguous: {detail}"))
        }
    }
}

fn prepare_pre_floor_switch(layout: &Layout, operation: &str) -> Result<PreFloorSwitch, CtlError> {
    let data_dir = configured_data_dir_gate(layout)?;
    worker_floor::open_pre_floor_switch(&data_dir, operation).map_err(CtlError::Other)
}

fn rollback_refused(
    layout: &Layout,
    target: &Version,
    previous: &Path,
    reason: &str,
    detail: String,
) -> OpResult {
    OpResult::NeedsOwner {
        steps: vec![
            format!("update to {target} failed: {reason}"),
            format!(
                "automatic rollback to {} was refused: {detail}",
                previous.display()
            ),
            format!(
                "{}; no previous release was started and the new worker was left in place",
                link_observation(layout)
            ),
            format!(
                "recover forward: fix the new worker and install a compatible floor-aware release (1.78.0 or newer for reader floor version 3; 1.76.0 or newer for version 2) instead of starting {}; do not delete or rewrite the worker data marker or witness and do not restore an older database or data directory",
                previous.display()
            ),
        ],
    }
}

fn cleanup_prechange_intent(
    guard: Option<&PreFloorSwitch>,
    operation: &str,
    layout: &Layout,
    target: &Version,
    error: CtlError,
) -> Result<OpResult, CtlError> {
    if let Some(guard) = guard
        && let Err(detail) = worker_floor::remove_owned_intent(&guard.data_dir, operation)
    {
        return Ok(OpResult::NeedsOwner {
            steps: vec![
                format!("update to {target} failed before switching current: {error}"),
                format!("the owned rollback marker could not be removed: {detail}"),
                format!(
                    "{}; the marker remains in the worker data directory and blocks floor-aware first-use operations until resolved; do not start a pre-floor release manually",
                    link_observation(layout)
                ),
            ],
        });
    }
    Err(error)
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
    operation: &str,
    pre_floor_intent: Option<&PreFloorSwitch>,
) -> OpResult {
    let data_dir = match worker_floor::configured_data_dir(layout) {
        Ok(path) => path,
        Err(detail) => {
            return rollback_refused(
                layout,
                target,
                previous,
                reason,
                format!("worker data_dir is unavailable: {detail}"),
            );
        }
    };
    if let Some(guard) = pre_floor_intent
        && guard.data_dir != data_dir
    {
        return rollback_refused(
            layout,
            target,
            previous,
            reason,
            "worker data_dir changed during the update; the rollback marker location is ambiguous"
                .into(),
        );
    }
    let lock = match worker_floor::lock_data_dir(&data_dir) {
        Ok(lock) => lock,
        Err(detail) => return rollback_refused(layout, target, previous, reason, detail),
    };
    let floor = worker_floor::inspect_reader_floor(&data_dir);
    let previous_floor_aware = worker_floor::floor_aware_path(previous);
    let existing_intent = worker_floor::inspect_rollback_intent(&data_dir);
    match &floor {
        ReaderFloorState::Ambiguous(detail) => {
            return rollback_refused(
                layout,
                target,
                previous,
                reason,
                format!("worker reader floor metadata is ambiguous: {detail}"),
            );
        }
        ReaderFloorState::Present(floor)
            if !worker_floor::path_satisfies_floor(previous, *floor) =>
        {
            return rollback_refused(
                layout,
                target,
                previous,
                reason,
                format!(
                    "the worker data store has reader floor version {} that the previous release cannot read; version {} or newer is required",
                    floor.generation_version(),
                    floor.min_version_text()
                ),
            );
        }
        ReaderFloorState::Present(_) | ReaderFloorState::Absent => {}
    }
    let needs_v3_guard =
        !worker_floor::path_v3_capable(previous) && worker_floor::v3_capable(target.as_str());
    let needs_intent = pre_floor_intent.is_some() || !previous_floor_aware || needs_v3_guard;
    let mut owned_marker = false;
    if pre_floor_intent.is_some() {
        match existing_intent {
            RollbackIntent::Known {
                operation: Some(existing),
            } if existing.as_str() == operation => owned_marker = true,
            RollbackIntent::Absent => {
                if let Err(detail) = worker_floor::write_rollback_intent(&data_dir, operation) {
                    return rollback_refused(layout, target, previous, reason, detail);
                }
                owned_marker = true;
            }
            RollbackIntent::Known { .. } => {
                return rollback_refused(
                    layout,
                    target,
                    previous,
                    reason,
                    "a rollback marker for another operation already exists and was not overwritten".into(),
                );
            }
            RollbackIntent::Foreign(detail) => {
                return rollback_refused(layout, target, previous, reason, detail);
            }
        }
    } else if needs_intent {
        match existing_intent {
            RollbackIntent::Absent => {
                if let Err(detail) = worker_floor::write_rollback_intent(&data_dir, operation) {
                    return rollback_refused(layout, target, previous, reason, detail);
                }
                owned_marker = true;
            }
            RollbackIntent::Known { .. } => {
                return rollback_refused(
                    layout,
                    target,
                    previous,
                    reason,
                    "a rollback marker from another operation already exists; it was not overwritten".into(),
                );
            }
            RollbackIntent::Foreign(detail) => {
                return rollback_refused(layout, target, previous, reason, detail);
            }
        }
    } else {
        match existing_intent {
            RollbackIntent::Absent => {}
            RollbackIntent::Known { .. } => {
                return rollback_refused(
                    layout,
                    target,
                    previous,
                    reason,
                    "a rollback marker from another operation already exists; resolve it before rolling back".into(),
                );
            }
            RollbackIntent::Foreign(detail) => {
                return rollback_refused(layout, target, previous, reason, detail);
            }
        }
    }
    // Намерение уже сохранено на диске; блокировку отпускаем до переключения и
    // перезапуска, чтобы шумный воркер не ждал её дольше короткой проверки.
    drop(lock);
    run_before_rollback_switch_hook();

    match fsx::replace_symlink_synced(previous, &layout.worker_current()) {
        Ok(()) => {}
        Err(fsx::LinkSwitchError::BeforeRename(error)) => {
            let mut detail = format!("could not point current to {}: {error}", previous.display());
            if owned_marker
                && let Err(cleanup) = worker_floor::remove_owned_intent(&data_dir, operation)
            {
                detail.push_str(&format!("; the rollback marker remains: {cleanup}"));
            }
            return rollback_refused(layout, target, previous, reason, detail);
        }
        Err(fsx::LinkSwitchError::AfterRenameSync(error)) => {
            let mut steps = vec![
                format!("update to {target} failed: {reason}"),
                format!(
                    "the current link was renamed back to {}, but the parent directory sync failed: {error}",
                    previous.display()
                ),
                format!(
                    "{}; the previous worker was NOT started, and the running worker process is uncertain (it may still be the target process until the service is inspected)",
                    link_observation(layout)
                ),
            ];
            if owned_marker {
                steps.push(
                    "the rollback marker remains in the worker data directory; do not delete it or start an older release manually"
                        .into(),
                );
            }
            steps.push(
                "fix filesystem durability, then recover forward by installing a compatible floor-aware release (1.78.0 or newer for reader floor version 3; 1.76.0 or newer for version 2); reboot may revert current to the target release, so do not rely on the link until it is durably confirmed"
                    .into(),
            );
            steps.push(
                "inspect `systemctl --user status canterlot-worker` and `journalctl --user -u canterlot-worker` before any further switch"
                    .into(),
            );
            return OpResult::NeedsOwner { steps };
        }
    }

    if let Err(error) = restart(runner).await {
        let mut steps = vec![
            format!("update to {target} failed: {reason}"),
            format!(
                "the current link now points to {}, but the restart command failed: {error}",
                previous.display()
            ),
            format!(
                "{}; the previous worker process is uncertain (it may or may not be running), so rollback is NOT confirmed",
                link_observation(layout)
            ),
        ];
        if owned_marker {
            steps.push(
                "the rollback marker remains in the worker data directory until the previous worker is safely verified; keep it and recover forward if unsure"
                    .into(),
            );
        }
        steps.push(
            "inspect `systemctl --user status canterlot-worker`, `journalctl --user -u canterlot-worker`, and `canterlot-worker status --json --config ~/.config/canterlot/worker.toml`"
                .into(),
        );
        steps.push(
            "if the previous worker cannot be safely verified, recover forward by installing a compatible floor-aware release (1.78.0 or newer for reader floor version 3; 1.76.0 or newer for version 2); do not manually start an older release or delete the marker blindly"
                .into(),
        );
        return OpResult::NeedsOwner { steps };
    }

    let previous_name = previous
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let expected = if Version::parse(previous_name).is_ok() {
        ExpectedReader::Exact(previous_name)
    } else {
        ExpectedReader::OtherThan(target.as_str())
    };
    if let Err(reader_error) = wait_reader_identity(runner, layout, host, expected).await {
        let mut steps = vec![
            format!("update to {target} failed: {reason}"),
            format!(
                "the current link points to {}, but the expected previous worker is not proven running: {reader_error}",
                previous.display()
            ),
            format!(
                "{}; the worker process is uncertain — do not claim rollback or start another incompatible release",
                link_observation(layout)
            ),
        ];
        if owned_marker {
            steps.push(
                "the rollback marker remains in the worker data directory because the safe reader was not verified; keep it and recover forward"
                    .into(),
            );
        }
        steps.push(
            "check `canterlot-worker status --json --config ~/.config/canterlot/worker.toml` and journalctl; recover forward with a compatible floor-aware release (1.78.0 or newer for reader floor version 3; 1.76.0 or newer for version 2)"
                .into(),
        );
        return OpResult::NeedsOwner { steps };
    }
    if owned_marker && let Err(detail) = worker_floor::remove_owned_intent(&data_dir, operation) {
        return OpResult::NeedsOwner {
            steps: vec![
                format!("update to {target} failed: {reason}"),
                format!(
                    "the previous worker on {} is connected with the expected version, but the owned rollback marker could not be removed: {detail}",
                    previous.display()
                ),
                "the worker's first-use API stays blocked while that marker remains; inspect the marker and recover forward only after confirming it belongs to this update"
                    .into(),
            ],
        };
    }
    match wait_executions_attached(runner, layout, host, expected, alive).await {
        Ok(()) => OpResult::RolledBack {
            reason: reason.to_owned(),
        },
        Err(exec_error) => OpResult::NeedsOwner {
            steps: vec![
                format!("update to {target} failed: {reason}"),
                format!(
                    "the previous worker on {} is running with the expected version, but the preserved execution set was NOT verified: {exec_error}",
                    previous.display()
                ),
                format!("{}; rollback is not considered complete", link_observation(layout)),
                "inspect supervisors and worker status; do not report success until the preserved executions are verified, and recover forward with a compatible floor-aware release if needed"
                    .into(),
            ],
        },
    }
}

fn finish_success_marker(
    layout: &Layout,
    target: &Version,
    operation: &str,
    pre_floor_intent: Option<&PreFloorSwitch>,
) -> Option<OpResult> {
    if let Some(guard) = pre_floor_intent {
        let lock = match worker_floor::lock_data_dir(&guard.data_dir) {
            Ok(lock) => lock,
            Err(detail) => {
                return Some(OpResult::NeedsOwner {
                    steps: vec![
                        format!(
                            "updated to {target} and verified the worker, but the worker data directory cannot be locked for marker verification: {detail}"
                        ),
                        format!(
                            "{}; the owned rollback marker was preserved; do not report success while it remains",
                            link_observation(layout)
                        ),
                        "inspect the marker and recover forward with a compatible release after locking the worker data directory".into(),
                    ],
                });
            }
        };
        match worker_floor::inspect_reader_floor(&guard.data_dir) {
            ReaderFloorState::Ambiguous(detail) => {
                return Some(OpResult::NeedsOwner {
                    steps: vec![
                        format!(
                            "updated to {target} and verified the worker, but the worker reader floor metadata is ambiguous: {detail}"
                        ),
                        format!(
                            "{}; the owned rollback marker was preserved; inspect the metadata and recover forward without rewriting it",
                            link_observation(layout)
                        ),
                    ],
                });
            }
            ReaderFloorState::Present(floor)
                if !worker_floor::satisfies_floor(target.as_str(), floor) =>
            {
                return Some(OpResult::NeedsOwner {
                    steps: vec![
                        format!(
                            "updated to {target} and verified the worker, but the worker data store has reader floor version {}; install version {} or newer forward instead of using this release",
                            floor.generation_version(),
                            floor.min_version_text()
                        ),
                        format!(
                            "{}; the owned rollback marker was preserved; do not delete or rewrite the reader floor metadata",
                            link_observation(layout)
                        ),
                    ],
                });
            }
            ReaderFloorState::Present(_) | ReaderFloorState::Absent => {}
        }
        if let Err(detail) = worker_floor::remove_owned_intent(&guard.data_dir, operation) {
            return Some(OpResult::NeedsOwner {
                steps: vec![
                    format!(
                        "updated to {target} and verified the worker, but the owned rollback marker could not be removed: {detail}"
                    ),
                    format!(
                        "{}; do not report success while the first-use API may be blocked",
                        link_observation(layout)
                    ),
                    "inspect the marker and remove only the marker owned by this operation, or recover forward with a compatible floor-aware release (1.78.0 or newer for reader floor version 3; 1.76.0 or newer for version 2)"
                        .into(),
                ],
            });
        }
        drop(lock);
        return None;
    }
    let data_dir = match configured_data_dir_gate(layout) {
        Ok(path) => path,
        Err(error) => {
            return Some(OpResult::NeedsOwner {
                steps: vec![
                    format!(
                        "updated to {target} and verified the worker, but the worker data_dir cannot be checked: {error}"
                    ),
                    format!(
                        "{}; check for a leftover rollback marker before relying on new first-use operations",
                        link_observation(layout)
                    ),
                ],
            });
        }
    };
    let lock = match worker_floor::lock_data_dir(&data_dir) {
        Ok(lock) => lock,
        Err(detail) => {
            return Some(OpResult::NeedsOwner {
                steps: vec![
                    format!(
                        "updated to {target} and verified the worker, but the worker data directory cannot be locked for marker verification: {detail}"
                    ),
                    format!(
                        "{}; check for a leftover rollback marker before relying on new first-use operations",
                        link_observation(layout)
                    ),
                ],
            });
        }
    };
    match worker_floor::inspect_reader_floor(&data_dir) {
        ReaderFloorState::Ambiguous(detail) => {
            return Some(OpResult::NeedsOwner {
                steps: vec![
                    format!(
                        "updated to {target} and verified the worker, but the worker reader floor metadata is ambiguous: {detail}"
                    ),
                    format!(
                        "{}; do not report success; inspect the metadata and recover forward with a compatible release (1.78.0 or newer for reader floor version 3; 1.76.0 or newer for version 2) without rewriting it",
                        link_observation(layout)
                    ),
                ],
            });
        }
        ReaderFloorState::Present(floor)
            if !worker_floor::satisfies_floor(target.as_str(), floor) =>
        {
            return Some(OpResult::NeedsOwner {
                steps: vec![
                    format!(
                        "updated to {target} and verified the worker, but the worker data store has reader floor version {}; install version {} or newer forward instead of using this release",
                        floor.generation_version(),
                        floor.min_version_text()
                    ),
                    format!(
                        "{}; do not report success and do not delete or rewrite the reader floor metadata",
                        link_observation(layout)
                    ),
                ],
            });
        }
        ReaderFloorState::Present(_) | ReaderFloorState::Absent => {}
    }
    if let Err(detail) =
        worker_floor::settle_marker_under_lock(&data_dir, &layout.worker_ops_dir(), None)
    {
        return Some(OpResult::NeedsOwner {
            steps: vec![
                format!(
                    "updated to {target} and verified the worker, but an unresolved or unrecognized rollback marker remains: {detail}"
                ),
                format!(
                    "{}; do not report success while the first-use API may be blocked",
                    link_observation(layout)
                ),
                "inspect the marker and the operation record; clear only a marker whose operation is proven settled, or recover forward with a compatible floor-aware release"
                    .into(),
            ],
        });
    }
    drop(lock);
    None
}

async fn recover_same_version(
    layout: &Layout,
    runner: &dyn Runner,
    host: &WorkerHost,
    target: &Version,
) -> Result<OpResult, CtlError> {
    let data_dir = match configured_data_dir_gate(layout) {
        Ok(path) => path,
        Err(error) => {
            return Ok(OpResult::NeedsOwner {
                steps: vec![
                    format!("current already points to {target}, but the worker data_dir cannot be checked: {error}"),
                    format!("{}; link equality alone is not recovery", link_observation(layout)),
                    "check the worker process and data directory, then recover forward with a verified compatible release".into(),
                ],
            });
        }
    };
    let lock = match worker_floor::lock_data_dir(&data_dir) {
        Ok(lock) => lock,
        Err(detail) => {
            return Ok(OpResult::NeedsOwner {
                steps: vec![
                    format!(
                        "current already points to {target}, but the worker data directory cannot be locked: {detail}"
                    ),
                    format!(
                        "{}; link equality alone is not recovery",
                        link_observation(layout)
                    ),
                ],
            });
        }
    };
    let floor = worker_floor::inspect_reader_floor(&data_dir);
    match &floor {
        ReaderFloorState::Ambiguous(detail) => {
            return Ok(OpResult::NeedsOwner {
                steps: vec![
                    format!(
                        "current already points to {target}, but the worker data store reader floor metadata is ambiguous: {detail}"
                    ),
                    format!(
                        "{}; do not treat link equality as recovery",
                        link_observation(layout)
                    ),
                ],
            });
        }
        ReaderFloorState::Present(floor)
            if !worker_floor::satisfies_floor(target.as_str(), *floor) =>
        {
            return Ok(OpResult::NeedsOwner {
                steps: vec![
                    format!(
                        "current already points to {target}, but the worker data store has reader floor version {}; this release cannot read it",
                        floor.generation_version()
                    ),
                    format!(
                        "install a compatible release ({} or newer) forward instead of starting {target}",
                        floor.min_version_text()
                    ),
                    format!(
                        "{}; do not treat link equality as recovery",
                        link_observation(layout)
                    ),
                ],
            });
        }
        ReaderFloorState::Present(_) | ReaderFloorState::Absent => {}
    }
    let intent = worker_floor::inspect_rollback_intent(&data_dir);
    match &intent {
        RollbackIntent::Foreign(detail) => {
            return Ok(OpResult::NeedsOwner {
                steps: vec![
                    format!("current already points to {target}, but an unrecognized rollback marker remains: {detail}"),
                    "inspect the marker; it was not cleared blindly and new first-use operations may stay blocked".into(),
                ],
            });
        }
        RollbackIntent::Known { operation: None } => {
            return Ok(OpResult::NeedsOwner {
                steps: vec![
                    format!(
                        "current already points to {target}, but an ownerless rollback marker remains"
                    ),
                    "inspect the marker; it was not cleared without settled operation evidence"
                        .into(),
                ],
            });
        }
        RollbackIntent::Absent | RollbackIntent::Known { .. } => {}
    }
    drop(lock);
    if let Err(reason) = wait_same_version_healthy(runner, layout, host, target).await {
        return Ok(OpResult::NeedsOwner {
            steps: vec![
                format!("current already points to {target}, but the running worker is not verified: {reason}"),
                format!("{}; link equality alone is not recovery", link_observation(layout)),
                "check `canterlot-worker status --json --config ~/.config/canterlot/worker.toml` and journalctl, then recover forward with a verified compatible release".into(),
            ],
        });
    }
    if let Err(error) = fsx::sync_link_parent(&layout.worker_current()) {
        return Ok(OpResult::NeedsOwner {
            steps: vec![
                format!("the worker on {target} is verified, but the durability of the current link could not be confirmed: {error}"),
                format!("{}; any rollback marker was preserved", link_observation(layout)),
                "fix filesystem durability, then retry the same compatible version or recover forward; do not clear the marker after an unconfirmed link sync".into(),
            ],
        });
    }
    let lock = match worker_floor::lock_data_dir(&data_dir) {
        Ok(lock) => lock,
        Err(detail) => {
            return Ok(OpResult::NeedsOwner {
                steps: vec![
                    format!("the worker on {target} is verified, but the marker cannot be rechecked under the data directory lock: {detail}"),
                    "any rollback marker was preserved; recover forward after locking the worker data directory".into(),
                ],
            });
        }
    };
    if let Err(detail) =
        worker_floor::settle_marker_under_lock(&data_dir, &layout.worker_ops_dir(), Some(&intent))
    {
        return Ok(OpResult::NeedsOwner {
            steps: vec![
                format!("the worker on {target} is verified, but the rollback marker state changed or is unproven: {detail}"),
                format!("{}; the marker was preserved", link_observation(layout)),
                "inspect the marker and the matching operation record; recover forward and do not delete an unrelated or in-flight marker".into(),
            ],
        });
    }
    drop(lock);
    Ok(OpResult::Done)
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
                ops::advance(ops_dir, rec, "recover")?;
                return recover_same_version(layout, runner, host, target).await;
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
    let pre_floor_target = !worker_floor::floor_aware(target.as_str());
    let data_dir = configured_data_dir_gate(layout)?;
    if pre_floor_target {
        worker_floor::check_absent_under_lock(&data_dir).map_err(CtlError::Other)?;
    } else {
        check_forward_floor_under_lock(&data_dir, target).map_err(CtlError::Other)?;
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
    let data_dir = configured_data_dir_gate(layout)?;
    let running_provably_pre_v3 =
        before.connected && worker_floor::provably_pre_v3(&before.version);
    let link_provably_pre_v3 = previous_name
        .as_deref()
        .is_some_and(worker_floor::provably_pre_v3);
    let previous_may_promote_v3 = !(running_provably_pre_v3 && link_provably_pre_v3);
    let mut pre_floor_intent = None;
    if pre_floor_target {
        pre_floor_intent = Some(prepare_pre_floor_switch(layout, &rec.id.0)?);
    } else if !worker_floor::v3_capable(target.as_str()) {
        if previous_may_promote_v3 {
            let gate = worker_floor::open_pre_v3_switch(&data_dir, &rec.id.0, target.as_str())
                .map_err(CtlError::Other)?;
            if gate.owned {
                pre_floor_intent = Some(gate);
            }
        } else {
            check_forward_floor_under_lock(&data_dir, target).map_err(CtlError::Other)?;
        }
    } else {
        check_forward_floor_under_lock(&data_dir, target).map_err(CtlError::Other)?;
    }
    run_before_forward_switch_hook();
    if let Err(error) = ops::advance(ops_dir, rec, "switch") {
        return cleanup_prechange_intent(
            pre_floor_intent.as_ref(),
            &rec.id.0,
            layout,
            target,
            error,
        );
    }
    if let Some(prev) = &previous_rel
        && let Err(error) = fsx::replace_symlink(prev, &layout.worker_previous())
    {
        return cleanup_prechange_intent(
            pre_floor_intent.as_ref(),
            &rec.id.0,
            layout,
            target,
            error,
        );
    }
    match fsx::replace_symlink_synced(&Path::new("releases").join(target.as_str()), &current_link) {
        Ok(()) => {}
        Err(fsx::LinkSwitchError::BeforeRename(error)) => {
            return cleanup_prechange_intent(
                pre_floor_intent.as_ref(),
                &rec.id.0,
                layout,
                target,
                error,
            );
        }
        Err(fsx::LinkSwitchError::AfterRenameSync(error)) => {
            let mut steps = vec![
                format!("update to {target} failed before restarting the new worker: {error}"),
                format!(
                    "{}; the current-link parent directory was not synced, so after a crash or reboot it may point back to the previous release",
                    link_observation(layout)
                ),
                "the worker was NOT restarted; the running process is uncertain and may still be the previous release until inspected"
                    .into(),
            ];
            if pre_floor_intent.is_some() {
                steps.push(
                    "the rollback marker remains in the worker data directory; do not start an older release or delete it manually"
                        .into(),
                );
            }
            steps.push(
                "fix filesystem durability and recover forward by installing a compatible floor-aware release (1.78.0 or newer for reader floor version 3; 1.76.0 or newer for version 2); do not rely on link equality or start a worker on an unconfirmed link"
                    .into(),
            );
            return Ok(OpResult::NeedsOwner { steps });
        }
    }

    if let Err(error) = restart(runner).await {
        let mut steps = vec![
            format!("update to {target} switched current, but restart failed: {error}"),
            format!(
                "{}; the current link is not proof that the new worker process started",
                link_observation(layout)
            ),
        ];
        if pre_floor_intent.is_some() {
            steps.push(
                "the rollback marker remains in the worker data directory and blocks a floor-aware worker from writing until the switch is resolved"
                    .into(),
            );
        }
        steps.push(
            "inspect `systemctl --user status canterlot-worker` and journalctl; recover forward with a compatible floor-aware release instead of starting an incompatible release"
                .into(),
        );
        return Ok(OpResult::NeedsOwner { steps });
    }

    if let Err(error) = ops::advance(ops_dir, rec, "verify") {
        return Ok(OpResult::NeedsOwner {
            steps: vec![
                format!(
                    "update to {target} switched current and restarted, but the operation record could not be advanced: {error}"
                ),
                format!(
                    "{}; the worker process is uncertain, recover forward and check the worker before relying on it",
                    link_observation(layout)
                ),
            ],
        });
    }
    let failure = verify_target_worker(runner, layout, host, target, &alive)
        .await
        .err();
    let Some(reason) = failure else {
        if let Some(result) =
            finish_success_marker(layout, target, &rec.id.0, pre_floor_intent.as_ref())
        {
            return Ok(result);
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
                    "{}; the worker process is uncertain, recover forward instead of starting an incompatible previous release",
                    link_observation(layout)
                ),
            ],
        });
    }
    let Some(prev) = previous_rel else {
        if let Some(guard) = pre_floor_intent.as_ref()
            && let Err(detail) = worker_floor::remove_owned_intent(&guard.data_dir, &rec.id.0)
        {
            return Ok(OpResult::NeedsOwner {
                steps: vec![
                    format!(
                        "the new worker did not come up ({reason}) and there is no previous release to return to"
                    ),
                    format!(
                        "the owned rollback marker could not be removed: {detail}; {}",
                        link_observation(layout)
                    ),
                ],
            });
        }
        return Ok(OpResult::NeedsOwner {
            steps: vec![
                format!(
                    "the new worker did not come up ({reason}) and there is no previous release to return to"
                ),
                format!("{}; no worker was restarted", link_observation(layout)),
                "recover forward with a compatible floor-aware release after inspecting the worker"
                    .into(),
            ],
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
        &rec.id.0,
        pre_floor_intent.as_ref(),
    )
    .await)
}
