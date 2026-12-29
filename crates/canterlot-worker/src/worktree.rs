//! Изолированные рабочие копии git для делегированных сессий: подготовка перед запуском CLI и
//! уборка после приёма результата. Исходное дерево не меняется, в `.git` добавляются только
//! метаданные копии и одна ветка, наружу ничего не отправляется.

use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Component, Path, PathBuf},
    process::{Output, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use canterlot_proto::worker::v1::{RemoveWorktree, WorktreeSpec};
use tokio::{process::Command, time::timeout};

/// Обход, сравнение и удаление частичной копии, откат подготовки и fsync
/// выполняются на одном потоке пула. Слот уже занят в менеджере. При остановке
/// не бросаем блокирующую задачу: дожидаемся текущего системного вызова и
/// отменяем будущую операцию git вместе с её группой процессов.
pub(crate) async fn run<T: Send + 'static>(
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    operation: impl Future<Output = T> + Send + 'static,
) -> Option<T> {
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        runtime.block_on(async move {
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => None,
                result = operation => Some(result),
            }
        })
    })
    .await
    .ok()
    .flatten()
}

/// Общий срок одной операции: медленная распаковка не должна держать запуск бесконечно.
pub const DEADLINE: Duration = Duration::from_secs(120);
const ROLLBACK_DEADLINE: Duration = Duration::from_secs(30);
const BRANCH_PREFIX: &str = "canterlot/";

/// Итог уборки: `outcome` бывает `removed`, `dirty` или `failed`, `detail` короткий код без путей.
#[derive(Debug, PartialEq, Eq)]
pub struct Removed {
    pub outcome: &'static str,
    pub detail: &'static str,
    pub branch_kept: bool,
}

impl Removed {
    pub fn failed(detail: &'static str) -> Removed {
        Removed {
            outcome: "failed",
            detail,
            branch_kept: false,
        }
    }
}

/// Прямой потомок корня рабочих копий: без `..`, ссылок и вложенности. Каталога может ещё не быть.
pub fn resolve_target(root: &Path, path: &Path) -> Option<PathBuf> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, Component::RootDir | Component::Normal(_)))
    {
        return None;
    }
    let root = fs::canonicalize(root).ok()?;
    let name = path.file_name()?;
    if fs::canonicalize(path.parent()?).ok()? != root {
        return None;
    }
    let target = root.join(name);
    match fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_symlink() => None,
        _ => Some(target),
    }
}

async fn git(dir: &Path, args: &[&OsStr]) -> Option<Output> {
    git_with(dir, &[], args).await
}

/// `overrides` идут перед командой как `-c`; дочерние git получают их через окружение.
async fn git_with(dir: &Path, overrides: &[OsString], args: &[&OsStr]) -> Option<Output> {
    git_command(dir, overrides, args)
        .stderr(Stdio::piped())
        .output()
        .await
        .ok()
}

/// Сколько байт конца stderr git попадает в журнал.
const STDERR_TAIL_BYTES: usize = 2048;

/// Конец stderr одной строкой: причина отказа у git стоит последней.
fn stderr_tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr).replace(char::is_control, " ");
    let text = text.trim_end();
    let mut start = text.len().saturating_sub(STDERR_TAIL_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

/// Отказ шага уборки: хаб получает только короткий код, причина остаётся в журнале воркера.
/// Аргументы и окружение команды не пишутся.
fn log_git_failure(step: &'static str, output: Option<&Output>) {
    match output {
        Some(output) => tracing::warn!(
            kind = "worktree_git_failed",
            step,
            status = %output.status,
            stderr = %stderr_tail(&output.stderr),
            "a git step of the worktree removal failed"
        ),
        None => tracing::warn!(
            kind = "worktree_git_failed",
            step,
            "git of the worktree removal could not be run"
        ),
    }
}

/// Шаг уборки, от которого ждут успеха; отказ записывается в журнал.
async fn removal_step(
    step: &'static str,
    dir: &Path,
    overrides: &[OsString],
    args: &[&OsStr],
) -> Option<Output> {
    let output = git_with(dir, overrides, args).await;
    if output
        .as_ref()
        .is_some_and(|output| output.status.success())
    {
        return output;
    }
    log_git_failure(step, output.as_ref());
    None
}

fn git_command(dir: &Path, overrides: &[OsString], args: &[&OsStr]) -> Command {
    let mut command = Command::new("git");
    command
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(overrides)
        .arg("--no-optional-locks")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_NAMESPACE")
        .env_remove("GIT_PREFIX")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

/// Запускает команду лидером своей группы процессов и ждёт её. Если ожидание брошено (вышел
/// срок), убита будет вся группа: `git worktree add` распаковывает файлы дочерним
/// `git reset --hard`, и `kill_on_drop` оставил бы его писать в каталог, пока откат его удаляет.
async fn run_group(mut command: Command) -> Option<std::process::ExitStatus> {
    let mut child = command.process_group(0).spawn().ok()?;
    let mut group = GroupKill(child.id());
    let status = child.wait().await.ok();
    group.0 = None;
    status
}

/// Пока лидер не дождан, его PID и номер группы не переиспользуются: сигнал уходит только своим.
struct GroupKill(Option<u32>);

impl Drop for GroupKill {
    fn drop(&mut self) {
        let leader = self
            .0
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(rustix::process::Pid::from_raw);
        if let Some(leader) = leader {
            let _ = rustix::process::kill_process_group(leader, rustix::process::Signal::KILL);
        }
    }
}

macro_rules! args {
    ($($arg:expr),* $(,)?) => { &[$(AsRef::<OsStr>::as_ref(&$arg)),*] };
}

async fn git_ok(dir: &Path, args: &[&OsStr]) -> bool {
    git(dir, args)
        .await
        .is_some_and(|output| output.status.success())
}

async fn git_text(dir: &Path, args: &[&OsStr]) -> Option<String> {
    let output = git(dir, args)
        .await
        .filter(|output| output.status.success())?;
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Пустые команды для всех фильтров из конфигурации, которую видит `dir` (система, владелец,
/// репозиторий, копия): `git status` и `git worktree remove` в копии делегата не запускают
/// `filter.<имя>.clean`, `smudge` и `process` с правами воркера. Чтение конфига ничего не
/// запускает. Имя, которое нельзя передать через `-c`, даёт `None`: удаление откажет.
async fn filter_overrides(dir: &Path) -> Option<Vec<OsString>> {
    let output = git(dir, args!["config", "--null", "--get-regexp", r"^filter\."]).await;
    // Код 1: ни одного фильтра.
    let output = match output {
        Some(output) if output.status.code() == Some(0) => output,
        Some(output) if output.status.code() == Some(1) && output.stdout.is_empty() => {
            return Some(Vec::new());
        }
        output => {
            log_git_failure("filter_config", output.as_ref());
            return None;
        }
    };
    let mut names = std::collections::BTreeSet::new();
    for entry in output.stdout.split(|byte| *byte == 0) {
        let Some(key) = entry.split(|byte| *byte == b'\n').next() else {
            continue;
        };
        if key.is_empty() {
            continue;
        }
        let key = std::str::from_utf8(key).ok()?;
        let name = key.strip_prefix("filter.")?.rsplit_once('.')?.0;
        if name.is_empty() || name.contains('=') {
            tracing::warn!(
                kind = "worktree_filter_unsupported",
                "a git filter name cannot be overridden, the copy is not removed"
            );
            return None;
        }
        names.insert(name.to_owned());
    }
    let mut overrides = Vec::new();
    for name in names {
        for setting in ["clean=", "smudge=", "process=", "required=false"] {
            overrides.push(OsString::from("-c"));
            overrides.push(format!("filter.{name}.{setting}").into());
        }
    }
    Some(overrides)
}

/// Общий каталог git рабочего дерева; `None`, если каталог не рабочее дерево git.
async fn common_dir(dir: &Path) -> Option<PathBuf> {
    let text = git_text(
        dir,
        args![
            "rev-parse",
            "--is-inside-work-tree",
            "--path-format=absolute",
            "--git-common-dir"
        ],
    )
    .await?;
    let mut lines = text.lines();
    if lines.next()? != "true" {
        return None;
    }
    fs::canonicalize(lines.next()?).ok()
}

async fn toplevel(dir: &Path) -> Option<PathBuf> {
    fs::canonicalize(git_text(dir, args!["rev-parse", "--show-toplevel"]).await?).ok()
}

/// Каталог — рабочая копия того же репозитория, и сам является её корнем.
async fn is_worktree_of(dir: &Path, common: &Path) -> bool {
    common_dir(dir).await.as_deref() == Some(common)
        && toplevel(dir).await.as_deref() == fs::canonicalize(dir).ok().as_deref()
}

async fn valid_branch(branch: &str) -> bool {
    branch.starts_with(BRANCH_PREFIX)
        && git_ok(
            Path::new("/"),
            args!["check-ref-format", "--branch", branch],
        )
        .await
}

async fn branch_exists(source: &Path, branch: &str) -> bool {
    let name = format!("refs/heads/{branch}");
    git_ok(source, args!["show-ref", "--verify", "--quiet", name]).await
}

/// Запись операции подготовки в её каталоге: ветка и коммит, от которого `add` её создаёт.
const STAGING_RECORD: &str = "operation";

/// Каталог подготовки копии `target`: распаковка идёт в `<каталог>/<имя копии>`, поэтому
/// метаданные git получают то же имя, что и опубликованная копия. Каталог принадлежит только
/// операции подготовки: до успешного `add` копия на месте `target` не появляется.
fn staging_dir(target: &Path) -> Option<PathBuf> {
    let name = target.file_name()?.to_str()?;
    Some(target.parent()?.join(format!(".canterlot-prepare-{name}")))
}

/// Готовит копию `target`; повтор над готовой копией того же репозитория ничего не меняет.
/// Копия распаковывается в каталоге подготовки и переносится на место после успешного
/// `git worktree add`. Поэтому восстановление убирает только недоделанную копию из каталога
/// подготовки и только ветку, которую создала сама операция; опубликованную копию и чужие
/// ветки оно не трогает.
pub async fn prepare(
    target: &Path,
    source: &Path,
    spec: &WorktreeSpec,
) -> Result<(), &'static str> {
    let created = AtomicBool::new(false);
    let result = timeout(DEADLINE, prepare_inner(target, source, spec, &created)).await;
    match result {
        Ok(Ok(())) => Ok(()),
        failure => {
            if created.load(Ordering::Relaxed) {
                let _ = timeout(ROLLBACK_DEADLINE, recover_staging(target, source)).await;
            }
            match failure {
                Ok(Err(reason)) => Err(reason),
                _ => Err("worktree_failed"),
            }
        }
    }
}

async fn prepare_inner(
    target: &Path,
    source: &Path,
    spec: &WorktreeSpec,
    created: &AtomicBool,
) -> Result<(), &'static str> {
    let common = common_dir(source).await.ok_or("worktree_not_git")?;
    let staging = staging_dir(target).ok_or("worktree_failed")?;
    if fs::symlink_metadata(&staging).is_ok() {
        // Прошлая подготовка не дошла до конца (перезагрузка, убитый git).
        tracing::warn!(
            kind = "worktree_add_interrupted",
            "unfinished worktree preparation is rolled back"
        );
        recover_staging(target, source).await?;
    }
    if fs::symlink_metadata(target).is_ok() {
        if !is_worktree_of(target, &common).await {
            return Err("worktree_failed");
        }
        if add_interrupted(target).await {
            // Опубликованную копию готовил успешный `add`, и этот замок не его: копию запер
            // владелец или оборвался `add` прежней версии прямо на месте. Есть ли в ней
            // правки, неизвестно, поэтому копия и ветка остаются.
            tracing::warn!(
                kind = "worktree_origin_unknown",
                "worktree locked as initializing is kept"
            );
            return Err("worktree_failed");
        }
        return Ok(());
    }
    if !valid_branch(&spec.branch).await {
        return Err("worktree_failed");
    }
    let base = if spec.base.is_empty() {
        "HEAD"
    } else {
        &spec.base
    };
    let revision = format!("{base}^{{commit}}");
    let commit = if base.starts_with('-') {
        None
    } else {
        git_text(
            source,
            args![
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                revision
            ],
        )
        .await
    }
    .filter(|commit| !commit.is_empty())
    .ok_or("worktree_base_unknown")?;
    if branch_exists(source, &spec.branch).await {
        return Err("worktree_failed");
    }
    // Запись операции устойчива до `add`: после сбоя по ней видно, что ветку создала она.
    let staged =
        begin_staging(&staging, target, &spec.branch, &commit).map_err(|_| "worktree_failed")?;
    created.store(true, Ordering::Relaxed);
    let mut add = git_command(
        source,
        &[],
        args![
            "worktree",
            "add",
            "--quiet",
            "-b",
            spec.branch,
            "--",
            staged,
            commit
        ],
    );
    add.stdout(Stdio::null());
    if !run_group(add).await.is_some_and(|status| status.success()) {
        return Err("worktree_failed");
    }
    publish(&staged, target).map_err(|_| "worktree_failed")?;
    let _ = git_ok(source, args!["worktree", "repair", "--", target]).await;
    if !is_worktree_of(target, &common).await {
        return Err("worktree_failed");
    }
    finish_staging(&staging).map_err(|_| "worktree_failed")
}

fn begin_staging(
    staging: &Path,
    target: &Path,
    branch: &str,
    commit: &str,
) -> std::io::Result<PathBuf> {
    use std::io::Write;
    fs::create_dir(staging)?;
    let mut record = fs::File::create_new(staging.join(STAGING_RECORD))?;
    record.write_all(format!("{branch}\n{commit}\n").as_bytes())?;
    record.sync_all()?;
    fs::File::open(staging)?.sync_all()?;
    sync_parent(staging)?;
    Ok(staging.join(target.file_name().unwrap_or_default()))
}

/// Перенос без замены: появившийся тем временем каталог `target` не затирается.
fn publish(staged: &Path, target: &Path) -> std::io::Result<()> {
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        staged,
        rustix::fs::CWD,
        target,
        rustix::fs::RenameFlags::NOREPLACE,
    )?;
    sync_parent(target)
}

fn finish_staging(staging: &Path) -> std::io::Result<()> {
    match fs::remove_file(staging.join(STAGING_RECORD)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    fs::remove_dir(staging)?;
    sync_parent(staging)
}

fn sync_parent(path: &Path) -> std::io::Result<()> {
    fs::File::open(path.parent().unwrap_or(Path::new("/")))?.sync_all()
}

/// Откат прерванной подготовки. Недоделанная копия в каталоге подготовки наша: на место её
/// ещё не переносили, работать в ней никто не мог. Ветка удаляется, только если запись
/// операции её называет (до `add` её не было) и она всё ещё указывает на исходный коммит без
/// чужой рабочей копии. Без записи или при расхождении ветка остаётся, и повторный запуск
/// откажет на занятой ветке.
async fn recover_staging(target: &Path, source: &Path) -> Result<(), &'static str> {
    let staging = staging_dir(target).ok_or("worktree_failed")?;
    let staged = staging.join(target.file_name().ok_or("worktree_failed")?);
    let record = fs::read_to_string(staging.join(STAGING_RECORD)).ok();
    let operation = record.as_deref().and_then(|text| {
        let mut lines = text.lines();
        let branch = lines.next()?;
        let commit = lines.next()?;
        Some((branch.to_owned(), commit.to_owned()))
    });
    let staged_present = fs::symlink_metadata(&staged).is_ok();
    if staged_present && operation.is_none() {
        // Запись пишется до `add`: копия без неё не от этой операции.
        tracing::warn!(
            kind = "worktree_origin_unknown",
            "preparation directory without its record is kept"
        );
        return Err("worktree_failed");
    }
    if staged_present
        && !git_ok(
            source,
            args!["worktree", "remove", "--force", "--force", "--", staged],
        )
        .await
    {
        let _ = fs::remove_dir_all(&staged);
    }
    if fs::symlink_metadata(&staged).is_ok() {
        return Err("worktree_failed");
    }
    forget_missing(source, &staged).await;
    if fs::symlink_metadata(target).is_ok() {
        // Сбой между переносом и уборкой: копия уже на месте, её ветку не трогаем.
        let _ = git_ok(source, args!["worktree", "repair", "--", target]).await;
    } else if let Some((branch, commit)) = &operation {
        delete_created_branch(source, branch, commit).await;
    }
    finish_staging(&staging).map_err(|_| "worktree_failed")
}

async fn delete_created_branch(source: &Path, branch: &str, commit: &str) {
    if !valid_branch(branch).await || !branch_exists(source, branch).await {
        return;
    }
    let name = format!("refs/heads/{branch}");
    let checked_out = git_text(source, args!["worktree", "list", "--porcelain"])
        .await
        .is_none_or(|list| {
            list.lines()
                .any(|line| line.strip_prefix("branch ") == Some(name.as_str()))
        });
    if checked_out {
        return;
    }
    // Удаление со сверкой значения: ветку, сдвинутую после `add`, git не тронет.
    let _ = git_ok(source, args!["update-ref", "-d", name, commit]).await;
}

/// `git worktree add` держит в метаданных копии замок `initializing` и снимает его последним
/// шагом. Замок владельца (`git worktree lock`) может нести ту же причину, поэтому сам по себе
/// замок не доказывает, что копия недоделана.
async fn add_interrupted(target: &Path) -> bool {
    let Some(git_dir) = git_text(
        target,
        args!["rev-parse", "--path-format=absolute", "--git-dir"],
    )
    .await
    else {
        return false;
    };
    fs::read_to_string(Path::new(&git_dir).join("locked"))
        .is_ok_and(|reason| reason.trim() == "initializing")
}

/// Метаданные пропавшей копии убирает только её собственная запись: `prune` чистил бы
/// и чужие записи репозитория, например рабочие копии владельца с удалёнными каталогами.
/// Запертую запись `prune` не тронул бы вовсе, поэтому здесь двойной `--force`.
async fn forget_missing(source: &Path, target: &Path) {
    let _ = git_ok(
        source,
        args!["worktree", "remove", "--force", "--force", "--", target],
    )
    .await;
}

/// Убирает копию, а ветку только если в ней нет коммитов, которых нет больше нигде.
pub async fn remove(root: &Path, source: &Path, request: &RemoveWorktree) -> Removed {
    match timeout(DEADLINE, remove_inner(root, source, request)).await {
        Ok(done) => done,
        Err(_) => Removed::failed("timeout"),
    }
}

/// Каталог или его предок содержит `.git`: у пропавшей копии могли остаться метаданные и
/// ветка. В не-git источнике git не нужен вовсе.
fn inside_git_worktree(dir: &Path) -> bool {
    dir.ancestors()
        .any(|ancestor| fs::symlink_metadata(ancestor.join(".git")).is_ok())
}

async fn remove_inner(root: &Path, source: &Path, request: &RemoveWorktree) -> Removed {
    let Some(target) = resolve_target(root, Path::new(&request.path)) else {
        return Removed::failed("path_outside_root");
    };
    if staging_dir(&target).is_some_and(|staging| fs::symlink_metadata(staging).is_ok()) {
        // Подготовка этой копии оборвалась: её каталог и ветку убирает тот же откат.
        let _ = recover_staging(&target, source).await;
    }
    let present = fs::symlink_metadata(&target).is_ok();
    // Копии нет, а исходный каталог не git: убирать нечего и git звать не за чем.
    if !present && !inside_git_worktree(source) {
        return Removed {
            outcome: "removed",
            detail: "",
            branch_kept: false,
        };
    }
    if !valid_branch(&request.branch).await {
        return Removed::failed("branch_not_allowed");
    }
    let Some(common) = common_dir(source).await else {
        // Копии нет: даже если `.git` нашёлся выше, убирать всё равно нечего.
        return if present {
            // `common_dir` молчит о причине: повтор той же командой ради журнала.
            let _ = removal_step(
                "source_check",
                source,
                &[],
                args!["rev-parse", "--is-inside-work-tree"],
            )
            .await;
            Removed::failed("source_not_git")
        } else {
            Removed {
                outcome: "removed",
                detail: "",
                branch_kept: false,
            }
        };
    };
    if !present {
        forget_missing(source, &target).await;
    } else if !is_worktree_of(&target, &common).await {
        if remove_dead_stub(&target, &common) {
            tracing::warn!(
                kind = "worktree_dead_stub",
                "leftover of an unfinished removal is removed"
            );
        } else {
            if let Err(reason) =
                remove_partial_copy(&target, source, &common, &request.branch).await
            {
                tracing::warn!(
                    kind = "worktree_leftover_kept",
                    reason,
                    "the directory is not a worktree and is not provably its leftover"
                );
                return Removed::failed("not_a_worktree");
            }
            tracing::warn!(
                kind = "worktree_partial_copy",
                "a partly removed copy with only committed content is removed"
            );
        }
        forget_missing(source, &target).await;
    } else {
        let Some(overrides) = filter_overrides(&target).await else {
            return Removed::failed("git_failed");
        };
        if !request.force {
            match holds_unsaved_work(&target, &overrides).await {
                None => return Removed::failed("git_failed"),
                Some(true) => {
                    return Removed {
                        outcome: "dirty",
                        detail: "dirty",
                        branch_kept: false,
                    };
                }
                Some(false) => {}
            }
        }
        let mut remove_args = vec![OsStr::new("worktree"), OsStr::new("remove")];
        if request.force {
            remove_args.push(OsStr::new("--force"));
        }
        remove_args.extend([OsStr::new("--"), target.as_os_str()]);
        let removed = removal_step("worktree_remove", source, &overrides, &remove_args)
            .await
            .is_some();
        if !removed {
            // Метаданные копии git убирает, даже когда сам каталог удалить не вышло.
            if !clear_leftover(&target, &common) {
                return Removed::failed("git_failed");
            }
            tracing::warn!(
                kind = "worktree_remove_leftover",
                "git failed after removing the copy, its leftover is removed"
            );
        }
    }
    Removed {
        outcome: "removed",
        detail: "",
        branch_kept: settle_branch(source, &request.branch).await,
    }
}

/// Мёртвая заглушка: в каталоге один обычный файл `.git`, и он называет запись прямо в
/// `<common>/worktrees`, которой нет. Такой каталог остаётся от удаления, оборванного после
/// записи git; ни правок, ни HEAD в нём уже нет.
fn is_dead_stub(target: &Path, common: &Path) -> bool {
    let real_dir = fs::symlink_metadata(target).is_ok_and(|meta| meta.is_dir());
    if !real_dir {
        return false;
    }
    let Ok(entries) = fs::read_dir(target) else {
        return false;
    };
    let mut names = entries.map(|entry| entry.map(|entry| entry.file_name()));
    if !matches!((names.next(), names.next()), (Some(Ok(name)), None) if name == ".git") {
        return false;
    }
    is_dead_pointer(&target.join(".git"), common)
}

/// Файл `.git`, называющий запись прямо в `<common>/worktrees`, которой нет.
fn is_dead_pointer(pointer: &Path, common: &Path) -> bool {
    // Размер проверяется до чтения: файл мог оставить кто угодно.
    if !fs::symlink_metadata(pointer).is_ok_and(|meta| meta.is_file() && meta.len() <= 8192) {
        return false;
    }
    let Ok(content) = fs::read(pointer) else {
        return false;
    };
    let Some(path) = content.strip_prefix(b"gitdir: ") else {
        return false;
    };
    let path = path.strip_suffix(b"\n").unwrap_or(path);
    if path.contains(&b'\n') {
        return false;
    }
    let admin = Path::new(OsStr::from_bytes(path));
    let plain = admin.is_absolute()
        && admin
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)));
    // Самого `worktrees` может не быть: git убирает его вместе с последней записью.
    let ours = admin.file_name().is_some()
        && admin.parent().is_some_and(|worktrees| {
            worktrees.file_name() == Some(OsStr::new("worktrees"))
                && worktrees
                    .parent()
                    .and_then(|dir| fs::canonicalize(dir).ok())
                    .as_deref()
                    == Some(common)
        });
    // Только «не найдено»: при любой другой ошибке запись может существовать.
    plain
        && ours
        && fs::symlink_metadata(admin)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// Убирает заглушку без рекурсии: появившийся тем временем файл остановит `rmdir`.
fn remove_dead_stub(target: &Path, common: &Path) -> bool {
    is_dead_stub(target, common)
        && fs::remove_file(target.join(".git")).is_ok()
        && fs::remove_dir(target).is_ok()
}

/// Остаток отказавшего `git worktree remove`, который можно добрать сразу: пустой каталог
/// (не прошёл последний `rmdir`) или мёртвая заглушка.
fn clear_leftover(target: &Path, common: &Path) -> bool {
    remove_dead_stub(target, common) || fs::remove_dir(target).is_ok()
}

/// Копия, удалённая не до конца: `git worktree remove` бросает обход каталога на первом отказе
/// (например, нет права записи), а запись копии всё равно стирает; убитый посреди обхода git
/// оставляет запись, но уже без файла `.git`. Убирается только каталог, в котором нет ничего,
/// чего не было бы в вершине ветки копии: каждый файл и ссылка совпадают с ней по пути, режиму
/// и содержимому. Изменённое, неотслеживаемое и игнорируемое оставляет каталог на месте, и
/// `force` этого не меняет. Ошибка — короткая причина отказа для журнала.
async fn remove_partial_copy(
    target: &Path,
    source: &Path,
    common: &Path,
    branch: &str,
) -> Result<(), &'static str> {
    if !fs::symlink_metadata(target).is_ok_and(|meta| meta.is_dir()) {
        return Err("not a directory");
    }
    let pointer = target.join(".git");
    let has_pointer = match fs::symlink_metadata(&pointer) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        _ if is_dead_pointer(&pointer, common) => true,
        _ => return Err("unexpected .git"),
    };
    for entry in entries_of(target, common).ok_or("worktree entries are unreadable")? {
        if !holds_nothing_of_its_own(&entry, common, branch).await {
            return Err("its worktree entry holds state of its own");
        }
    }
    let tree = branch_tree(source, branch)
        .await
        .ok_or("the branch tree is unreadable")?;
    let leftover = scan_leftover(target, &tree)?;
    if leftover.files.is_empty() && leftover.links.is_empty() {
        return Err("no file ties the directory to the branch");
    }
    // Порциями: список всех файлов репозитория не поместился бы в одну командную строку.
    for chunk in leftover.files.chunks(200) {
        let mut args = vec![
            OsStr::new("hash-object"),
            OsStr::new("--no-filters"),
            OsStr::new("--"),
        ];
        args.extend(chunk.iter().map(|(path, _)| path.as_os_str()));
        let output = removal_step("leftover_hash", source, &[], &args)
            .await
            .ok_or("files cannot be hashed")?;
        let hashes = String::from_utf8_lossy(&output.stdout);
        if !hashes.lines().eq(chunk.iter().map(|(_, id)| id.as_str())) {
            return Err("a file differs from the branch");
        }
    }
    for (path, id) in &leftover.links {
        let output = removal_step("leftover_link", source, &[], args!["cat-file", "blob", id])
            .await
            .ok_or("a link cannot be compared")?;
        if !fs::read_link(path).is_ok_and(|to| to.as_os_str().as_bytes() == output.stdout) {
            return Err("a link differs from the branch");
        }
    }
    // Без рекурсии: появившееся после проверки остановит `rmdir`. Указатель уходит последним.
    let removed = leftover
        .files
        .iter()
        .chain(&leftover.links)
        .try_for_each(|(path, _)| fs::remove_file(path))
        .and_then(|()| leftover.dirs.iter().rev().try_for_each(fs::remove_dir))
        .and_then(|()| {
            if has_pointer {
                fs::remove_file(&pointer)
            } else {
                Ok(())
            }
        })
        .and_then(|()| fs::remove_dir(target));
    removed.map_err(|_| "the leftover cannot be deleted")
}

/// Записи `<common>/worktrees`, указывающие на `target`; `None`, если их не прочитать.
fn entries_of(target: &Path, common: &Path) -> Option<Vec<PathBuf>> {
    let missing = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
    let listing = match fs::read_dir(common.join("worktrees")) {
        Ok(listing) => listing,
        Err(error) => return missing(&error).then(Vec::new),
    };
    let mut found = Vec::new();
    for entry in listing {
        let admin = entry.ok()?.path();
        let content = match fs::read(admin.join("gitdir")) {
            Ok(content) => content,
            // Без `gitdir` запись ни на что не указывает.
            Err(error) if missing(&error) => continue,
            Err(_) => return None,
        };
        // Путь бывает относительным от самой записи.
        let pointer = admin.join(OsStr::from_bytes(content.trim_ascii_end()));
        let points_here = pointer
            .parent()
            .and_then(|dir| fs::canonicalize(dir).ok())
            .is_some_and(|dir| dir == target);
        if points_here {
            found.push(admin);
        }
    }
    Some(found)
}

/// Запись копии можно стереть без потерь: она не заперта, HEAD стоит на её ветке (не на
/// отсоединённых коммитах), а в индексе нет подготовленного сверх этой ветки.
async fn holds_nothing_of_its_own(entry: &Path, common: &Path, branch: &str) -> bool {
    let unlocked = fs::symlink_metadata(entry.join("locked"))
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
    let on_branch = fs::read_to_string(entry.join("HEAD"))
        .is_ok_and(|head| head.trim_end() == format!("ref: refs/heads/{branch}"));
    if !unlocked || !on_branch {
        return false;
    }
    let mut git_dir = OsString::from("--git-dir=");
    git_dir.push(entry);
    git_ok(
        common,
        args![git_dir, "diff-index", "--cached", "--quiet", "HEAD", "--"],
    )
    .await
}

/// Файлы вершины ветки: путь → режим и объект.
async fn branch_tree(source: &Path, branch: &str) -> Option<HashMap<Vec<u8>, (String, String)>> {
    let name = format!("refs/heads/{branch}");
    let output = removal_step(
        "leftover_tree",
        source,
        &[],
        args!["ls-tree", "-r", "-z", "--full-tree", name],
    )
    .await?;
    let mut tree = HashMap::new();
    for record in output.stdout.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        let tab = record.iter().position(|byte| *byte == b'\t')?;
        let mut fields = std::str::from_utf8(&record[..tab]).ok()?.split(' ');
        let mode = fields.next()?.to_owned();
        let id = fields.nth(1)?.to_owned();
        tree.insert(record[tab + 1..].to_vec(), (mode, id));
    }
    Some(tree)
}

/// Содержимое остатка: пути с объектами ветки и каталоги, внешние раньше вложенных.
#[derive(Default)]
struct Leftover {
    files: Vec<(PathBuf, String)>,
    links: Vec<(PathBuf, String)>,
    dirs: Vec<PathBuf>,
}

/// Обход без перехода по ссылкам; первое, чего нет в ветке, прекращает его. Корневой `.git`
/// проверен отдельно.
fn scan_leftover(
    target: &Path,
    tree: &HashMap<Vec<u8>, (String, String)>,
) -> Result<Leftover, &'static str> {
    const UNREADABLE: &str = "the directory is unreadable";
    let mut leftover = Leftover::default();
    let mut pending = vec![target.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).map_err(|_| UNREADABLE)? {
            let path = entry.map_err(|_| UNREADABLE)?.path();
            if path == target.join(".git") {
                continue;
            }
            let meta = fs::symlink_metadata(&path).map_err(|_| UNREADABLE)?;
            if meta.is_dir() {
                leftover.dirs.push(path.clone());
                pending.push(path);
                continue;
            }
            let mode = if meta.is_symlink() {
                "120000"
            } else if !meta.is_file() {
                return Err("a special file");
            } else if meta.permissions().mode() & 0o100 != 0 {
                "100755"
            } else {
                "100644"
            };
            let relative = path.strip_prefix(target).map_err(|_| UNREADABLE)?;
            let Some((_, id)) = tree
                .get(relative.as_os_str().as_bytes())
                .filter(|(expected, _)| expected == mode)
            else {
                return Err("a path or mode is not in the branch");
            };
            if meta.is_symlink() {
                leftover.links.push((path, id.clone()));
            } else {
                leftover.files.push((path, id.clone()));
            }
        }
    }
    Ok(leftover)
}

/// С каталогом копии пропало бы то, что есть только в нём: незакоммиченные правки и коммиты, до
/// которых не дойти ни от одной ссылки, например на отсоединённом HEAD. `--all` здесь не годится:
/// он включает HEAD самой копии и потому всегда даёт ноль.
/// Изменения внутри подмодулей не смотрятся: их `git status` читал бы конфиг подмодуля
/// с фильтрами, которых `overrides` не знает. Сдвиг коммита подмодуля виден по-прежнему.
async fn holds_unsaved_work(target: &Path, overrides: &[OsString]) -> Option<bool> {
    let status = removal_step(
        "status",
        target,
        overrides,
        args![
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignore-submodules=dirty"
        ],
    )
    .await?;
    let status = String::from_utf8_lossy(&status.stdout).trim().to_owned();
    if !status.is_empty() {
        return Some(true);
    }
    let unreachable = removal_step(
        "unreachable_commits",
        target,
        &[],
        args!["rev-list", "--count", "HEAD", "--not", "--glob=*"],
    )
    .await?;
    Some(unreachable.stdout.trim_ascii() != b"0")
}

/// `true`, если ветка осталась: в ней есть коммиты без другой ссылки, либо удалить не вышло.
async fn settle_branch(source: &Path, branch: &str) -> bool {
    if !branch_exists(source, branch).await {
        return false;
    }
    let name = format!("refs/heads/{branch}");
    let exclude = format!("--exclude={name}");
    let unique = removal_step(
        "branch_commits",
        source,
        &[],
        args!["rev-list", "--count", name, "--not", exclude, "--all"],
    )
    .await;
    if unique.is_none_or(|output| output.stdout.trim_ascii() != b"0") {
        return true;
    }
    removal_step(
        "branch_delete",
        source,
        &[],
        args!["branch", "-D", "--", branch],
    )
    .await
    .is_none()
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read};

    use super::*;

    fn sh_git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    struct Repo {
        _dir: tempfile::TempDir,
        source: PathBuf,
        target: PathBuf,
        commit: String,
        spec: WorktreeSpec,
    }

    fn repo() -> Repo {
        let dir = tempfile::TempDir::new().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let source = base.join("source");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::create_dir_all(base.join("worktrees")).unwrap();
        sh_git(&source, &["init", "-q", "-b", "main"]);
        fs::write(source.join("src/a.txt"), "alpha\n").unwrap();
        fs::write(source.join("b.txt"), "beta\n").unwrap();
        sh_git(&source, &["add", "-A"]);
        sh_git(&source, &["commit", "-q", "-m", "first"]);
        let commit = sh_git(&source, &["rev-parse", "HEAD"]);
        let spec = WorktreeSpec {
            source_workdir: source.to_string_lossy().into_owned(),
            branch: "canterlot/0190abc9".into(),
            base: "HEAD".into(),
        };
        Repo {
            _dir: dir,
            target: base.join("worktrees/c1"),
            source,
            commit,
            spec,
        }
    }

    /// Состояние, которое оставляет подготовка, оборванная посреди `git worktree add`:
    /// запись операции, замок `initializing`, часть файлов и брошенный `index.lock`.
    fn interrupt_a_staged_add(repo: &Repo) -> PathBuf {
        let staging = staging_dir(&repo.target).unwrap();
        let staged =
            begin_staging(&staging, &repo.target, &repo.spec.branch, &repo.commit).unwrap();
        sh_git(
            &repo.source,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &repo.spec.branch,
                staged.to_str().unwrap(),
                &repo.commit,
            ],
        );
        let meta = repo.source.join(".git/worktrees/c1");
        fs::write(meta.join("locked"), "initializing\n").unwrap();
        fs::write(meta.join("index.lock"), "").unwrap();
        fs::remove_file(staged.join("b.txt")).unwrap();
        staging
    }

    #[tokio::test]
    async fn an_add_interrupted_in_its_staging_directory_is_rebuilt() {
        let repo = repo();
        let staging = interrupt_a_staged_add(&repo);
        prepare(&repo.target, &repo.source, &repo.spec)
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(repo.target.join("b.txt")).unwrap(),
            "beta\n"
        );
        assert!(!staging.exists());
        let list = sh_git(&repo.source, &["worktree", "list", "--porcelain"]);
        assert_eq!(list.matches("worktree ").count(), 2, "{list}");
        assert!(!list.contains("locked"), "{list}");
        assert!(!list.contains(".canterlot-prepare"), "{list}");
        assert_eq!(sh_git(&repo.target, &["status", "--porcelain"]), "");
        assert_eq!(
            sh_git(&repo.target, &["rev-parse", "--abbrev-ref", "HEAD"]),
            repo.spec.branch
        );
    }

    /// Ветка, сдвинутая после оборванного `add`, уже не только наша: она остаётся,
    /// а запуск отказывает на занятой ветке.
    #[tokio::test]
    async fn a_branch_moved_after_an_interrupted_add_is_kept() {
        let repo = repo();
        interrupt_a_staged_add(&repo);
        fs::write(repo.source.join("b.txt"), "second\n").unwrap();
        sh_git(&repo.source, &["commit", "-q", "-am", "second"]);
        let moved = sh_git(&repo.source, &["rev-parse", "HEAD"]);
        sh_git(
            &repo.source,
            &[
                "update-ref",
                &format!("refs/heads/{}", repo.spec.branch),
                &moved,
            ],
        );
        assert_eq!(
            prepare(&repo.target, &repo.source, &repo.spec)
                .await
                .unwrap_err(),
            "worktree_failed"
        );
        assert_eq!(
            sh_git(&repo.source, &["rev-parse", &repo.spec.branch]),
            moved
        );
        assert!(!repo.target.exists());
    }

    /// Каталог подготовки без записи операции не её: копия в нём остаётся.
    #[tokio::test]
    async fn a_staged_copy_without_the_operation_record_is_kept() {
        let repo = repo();
        let staging = interrupt_a_staged_add(&repo);
        fs::remove_file(staging.join(STAGING_RECORD)).unwrap();
        assert_eq!(
            prepare(&repo.target, &repo.source, &repo.spec)
                .await
                .unwrap_err(),
            "worktree_failed"
        );
        assert!(staging.join("c1/src/a.txt").exists());
        assert!(branch_exists(&repo.source, &repo.spec.branch).await);
    }

    #[test]
    fn the_stderr_tail_is_one_line_of_bounded_length_ending_with_the_reason() {
        assert_eq!(stderr_tail(b"error: a\r\nfatal: b\n"), "error: a  fatal: b");
        let long = format!("{}\nfatal: last", "\u{44f}".repeat(4000));
        let tail = stderr_tail(long.as_bytes());
        assert!(tail.len() <= STDERR_TAIL_BYTES, "{}", tail.len());
        assert!(tail.len() > STDERR_TAIL_BYTES - 4, "{}", tail.len());
        assert!(tail.ends_with(" fatal: last"));
        assert!(!tail.contains('\n'));
        assert_eq!(stderr_tail(b""), "");
    }

    /// После отказа `git worktree remove` в том же вызове добираются только пустой каталог
    /// и мёртвая заглушка; копия, в которой что-то осталось, не трогается.
    #[test]
    fn only_an_empty_directory_or_a_dead_stub_is_cleared_after_a_failed_removal() {
        let repo = repo();
        let common = repo.source.join(".git");
        let pointer = format!("gitdir: {}\n", common.join("worktrees/c1").display());

        fs::create_dir(&repo.target).unwrap();
        assert!(clear_leftover(&repo.target, &common));
        assert!(!repo.target.exists());

        fs::create_dir(&repo.target).unwrap();
        fs::write(repo.target.join(".git"), &pointer).unwrap();
        assert!(clear_leftover(&repo.target, &common));
        assert!(!repo.target.exists());

        fs::create_dir(&repo.target).unwrap();
        fs::write(repo.target.join(".git"), &pointer).unwrap();
        fs::write(repo.target.join("work.txt"), "work\n").unwrap();
        assert!(!clear_leftover(&repo.target, &common));
        assert!(repo.target.join(".git").exists());
        assert!(repo.target.join("work.txt").exists());
    }

    /// Срок вышел посреди `git worktree add`: вместе с верхним процессом уходит и его
    /// потомок, который распаковывает файлы. Канал закрывается, только когда мертвы оба.
    #[tokio::test]
    async fn a_dropped_run_kills_the_whole_process_group() {
        let (reader, writer) = std::io::pipe().unwrap();
        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 60 & echo ready; wait"])
            .stdin(Stdio::null())
            .stdout(writer)
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut run = Box::pin(run_group(command));
        let mut ready = tokio::task::spawn_blocking(move || {
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            (reader, line)
        });
        let (mut reader, line) = tokio::select! {
            status = &mut run => panic!("the command ended by itself: {status:?}"),
            ready = &mut ready => ready.unwrap(),
        };
        assert_eq!(line, "ready\n");
        drop(run);
        let rest = tokio::task::spawn_blocking(move || {
            let mut rest = Vec::new();
            reader.read_to_end(&mut rest).map(|_| rest)
        });
        let rest = timeout(Duration::from_secs(30), rest)
            .await
            .expect("a descendant outlived the dropped run and still holds the pipe")
            .unwrap()
            .unwrap();
        assert!(rest.is_empty());
    }
}
