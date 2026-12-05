//! Проба песочницы Codex: работает ли на этой машине режим «только чтение».
//!
//! В контейнере bubblewrap обычно не может создать пространства имён, и сессия `read_only`
//! без изоляции бесполезна: падает на первой же команде. Проба идёт тем же входом, что и сам
//! Codex (`codex sandbox`, с его выбором системного или своего `bwrap`), тем же uid, и
//! проверяет две вещи: файл читается, а запись отказывается именно запретом. Любой другой
//! неудачный исход записи (сигнал, ошибка ввода-вывода, кончившееся место) изоляцию не
//! доказывает.
//!
//! `CODEX_HOME` у пробы свой и пустой: настройки, вход и профили разрешений владельца не должны
//! менять ответ о возможностях машины.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use super::process::GroupKill;
use crate::adapter::{InstructionMode, reaped, spawn_with_retry_io};

/// Каталог пробы внутри каталога данных воркера: временные каталоги системы не годятся,
/// там Codex отказывается заводить свои помощники.
pub const SCRATCH_DIR: &str = "sandbox-probe";

/// Срок на всю пробу: зависшая песочница значит «недоступна», а не зависший каталог.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const OUTPUT_CAP: u64 = 64 * 1024;

/// CLI не запускается или не знает подкоманды `sandbox`.
pub const ENTRY_MISSING: &str = "sandbox_entry_missing";
/// bubblewrap не может создать пространства имён или смонтировать файловые системы.
pub const NAMESPACE_DENIED: &str = "bwrap_namespace_denied";
/// Команда в песочнице не прочитала файл или не запустилась по другой причине.
pub const READ_FAILED: &str = "sandbox_read_failed";
/// Запись в режиме «только чтение» прошла.
pub const WRITE_NOT_DENIED: &str = "sandbox_write_not_denied";
/// Проба не уложилась в срок.
pub const TIMED_OUT: &str = "sandbox_probe_timeout";
/// Воркер не смог провести пробу: не подготовил её каталог или не понял исход записи.
pub const PROBE_FAILED: &str = "sandbox_probe_failed";

/// Так bubblewrap называет запреты контейнера или ядра (проба №447 и исходники bwrap).
const NAMESPACE_MARKERS: [&str; 5] = [
    "No permissions to create a new namespace",
    "Creating new namespace failed",
    "Failed to make / slave",
    "Can't mount proc",
    "setting up uid map",
];

/// Проба не получила ответа о машине (срок или собственный сбой): такой исход повторяют.
pub fn is_transient(reason: &str) -> bool {
    reason == TIMED_OUT || reason == PROBE_FAILED
}

/// Так оболочка называет запрет записи: `EROFS` у bubblewrap, `EACCES` у Landlock,
/// `EPERM` у seccomp. Оболочка идёт с `LC_ALL=C`.
const DENIAL_MARKERS: [&str; 3] = [
    "Read-only file system",
    "Permission denied",
    "Operation not permitted",
];

/// Пустая строка — песочница работает, иначе один из кодов выше.
/// `scratch` — каталог, в котором проба заводит и убирает свой временный каталог.
pub async fn probe(executable: &Path, scratch: &Path, limit: Duration) -> &'static str {
    let Ok(dirs) = Dirs::create(scratch) else {
        return PROBE_FAILED;
    };
    match timeout(limit, check(executable, &dirs)).await {
        Ok(Ok(())) => "",
        Ok(Err(reason)) => reason,
        Err(_) => TIMED_OUT,
    }
}

/// Временный каталог пробы: убирается вместе со значением, и по сроку тоже.
struct Dirs {
    root: PathBuf,
    home: PathBuf,
    work: PathBuf,
}

impl Dirs {
    fn create(scratch: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(scratch)?;
        // Канонический путь: внутрь песочницы уходит ровно тот, что есть на диске.
        let scratch = std::fs::canonicalize(scratch)?;
        // `/dev` в песочнице свой, вместе с `/dev/shm`: файл оттуда читался бы как
        // «чтение не прошло», хотя песочница исправна.
        if scratch.starts_with("/dev") {
            tracing::warn!(
                kind = "codex_sandbox_scratch_masked",
                "the sandbox probe directory is under /dev, which the sandbox replaces"
            );
            return Err(std::io::ErrorKind::Unsupported.into());
        }
        let root = scratch.join(format!("probe-{}", uuid::Uuid::now_v7().simple()));
        let dirs = Self {
            home: root.join("home"),
            work: root.join("work"),
            root,
        };
        std::fs::create_dir_all(&dirs.home)?;
        std::fs::create_dir_all(&dirs.work)?;
        Ok(dirs)
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn check(executable: &Path, dirs: &Dirs) -> Result<(), &'static str> {
    let marker = dirs.work.join("marker");
    let canary = uuid::Uuid::now_v7().to_string();
    std::fs::write(&marker, &canary).map_err(|_| PROBE_FAILED)?;
    let read = run(executable, dirs, &["/bin/cat".as_ref(), marker.as_os_str()]).await?;
    if read.stdout.trim() != canary {
        return Err(read.failure());
    }
    // `ran` отличает отказ в записи от песочницы, которая на этот раз не запустилась.
    let target = dirs.work.join("written");
    let write = run(
        executable,
        dirs,
        &[
            "/bin/sh".as_ref(),
            "-c".as_ref(),
            r#"echo ran; echo x > "$1""#.as_ref(),
            "sh".as_ref(),
            target.as_os_str(),
        ],
    )
    .await?;
    if target.exists() || write.success == Some(true) {
        return Err(WRITE_NOT_DENIED);
    }
    if write.stdout.trim() != "ran" {
        return Err(write.failure());
    }
    if !write.denied(&target) {
        return Err(PROBE_FAILED);
    }
    Ok(())
}

struct Output {
    /// `None` — обход сдерживания забрал зомби раньше: исход неизвестен.
    success: Option<bool>,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Output {
    /// Строка самой оболочки о цели записи с запретом. Запрет без цели может быть чужим.
    fn denied(&self, target: &Path) -> bool {
        let target = target.to_string_lossy();
        self.stderr.lines().any(|line| {
            line.contains(&*target)
                && DENIAL_MARKERS
                    .iter()
                    .any(|marker| line.trim_end().ends_with(marker))
        })
    }

    /// Почему команда в песочнице не дала ожидаемого.
    fn failure(&self) -> &'static str {
        if NAMESPACE_MARKERS
            .iter()
            .any(|marker| self.stderr.contains(marker))
        {
            NAMESPACE_DENIED
        } else if self.code == Some(2) && self.stderr.contains("unrecognized subcommand") {
            ENTRY_MISSING
        } else {
            READ_FAILED
        }
    }
}

async fn run(
    executable: &Path,
    dirs: &Dirs,
    command: &[&std::ffi::OsStr],
) -> Result<Output, &'static str> {
    // Повтор при ETXTBSY: проба запускает свежезаписанного двойника тестов.
    let mut child = spawn_with_retry_io(|| {
        let mut cmd = Command::new(executable);
        // Как у основного процесса: отфильтрованное окружение без ключей биллинга.
        cmd.env_clear()
            .envs(super::process::build_env(
                std::env::vars_os(),
                InstructionMode::Owner,
                None,
            ))
            .env("LC_ALL", "C")
            .env("CODEX_HOME", &dirs.home)
            .env_remove("CODEX_SQLITE_HOME")
            .args(["sandbox", "-c", r#"sandbox_mode="read-only""#, "--"])
            .args(command)
            .current_dir(&dirs.work)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0);
        async move { cmd.spawn() }
    })
    .await
    .map_err(|_| ENTRY_MISSING)?;
    // Срок и отмена убивают всю группу, а не только обёртку npm.
    let mut group = GroupKill::of(&child);
    let stdout = child.stdout.take().ok_or(PROBE_FAILED)?;
    let stderr = child.stderr.take().ok_or(PROBE_FAILED)?;
    let read = |mut pipe: Box<dyn tokio::io::AsyncRead + Send + Unpin>| async move {
        let mut bytes = Vec::new();
        (&mut pipe).take(OUTPUT_CAP).read_to_end(&mut bytes).await?;
        // Остаток сверх предела сливаем: иначе команда встанет на полной трубе.
        tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
        Ok::<_, std::io::Error>(String::from_utf8_lossy(&bytes).into_owned())
    };
    let (stdout, stderr) = tokio::try_join!(read(Box::new(stdout)), read(Box::new(stderr)))
        .map_err(|_| READ_FAILED)?;
    let status = match child.wait().await {
        Ok(status) => Some(status),
        Err(error) if reaped(&error) => None,
        Err(_) => return Err(READ_FAILED),
    };
    group.disarm();
    Ok(Output {
        success: status.map(|status| status.success()),
        code: status.and_then(|status| status.code()),
        stdout,
        stderr,
    })
}
