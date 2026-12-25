use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

use super::process::GroupKill;
pub use crate::adapter::cli_version::{CliVersion, VersionError};
use crate::adapter::{
    cli_version::{DEFAULT_PROBE_DEADLINE, VersionPolicy, cached_check},
    reaped, spawn_with_retry_io,
};

const OUTPUT_CAP: u64 = 64 * 1024;

// Минимальная проверенная версия CLI.
pub const MIN_SUPPORTED_VERSION: (u32, u32, u32) = (0, 164, 0);
pub const VERIFIED_VERSIONS: &[(u32, u32, u32)] = &[
    (0, 164, 0),
    (0, 167, 0),
    (0, 169, 0),
    (0, 172, 0),
    (0, 174, 0),
    (0, 177, 1),
    (0, 177, 3),
    (0, 177, 4),
    (0, 180, 0),
];

const POLICY: VersionPolicy = VersionPolicy {
    prefix: "codex-cli",
    minimum: MIN_SUPPORTED_VERSION,
    verified: VERIFIED_VERSIONS,
};

pub(super) fn supports_session_features(label: &str) -> bool {
    matches!(label, "0.177.4" | "0.180.0")
}

// Разбирает и `codex-cli 0.164.0`, и голое `0.164.0`, и `0.165.0-alpha.2`.
pub fn parse_version(output: &str) -> Result<(u32, u32, u32), VersionError> {
    POLICY.parse(output)
}

/// Первая версия, на которой проверены `thread/fork` с `beforeTurnId` и
/// `excludeTurns`: проба #437 шла на 0.172.
pub const FORK_MIN_VERSION: (u32, u32, u32) = (0, 172, 0);

pub fn supports_fork(version: &CliVersion) -> bool {
    parse_version(version.label()).is_ok_and(|v| v >= FORK_MIN_VERSION)
}

pub async fn check(executable: &Path) -> Result<CliVersion, VersionError> {
    check_with_deadline(executable, DEFAULT_PROBE_DEADLINE).await
}

/// Проба старта: кэш по бинарнику и повтор только по таймауту.
pub async fn check_with_deadline(
    executable: &Path,
    first: Duration,
) -> Result<CliVersion, VersionError> {
    check_with_cache(executable, first, None).await
}

/// То же с общим на процессы файлом кэша.
pub async fn check_with_cache(
    executable: &Path,
    first: Duration,
    cache: Option<&Path>,
) -> Result<CliVersion, VersionError> {
    cached_check(executable, first, cache, &POLICY, |limit| {
        check_within(executable, limit)
    })
    .await
}

pub async fn check_within(executable: &Path, limit: Duration) -> Result<CliVersion, VersionError> {
    let mut child = match spawn_with_retry_io(|| {
        let mut cmd = Command::new(executable);
        cmd.env_clear()
            .envs(super::process::build_env(
                std::env::vars_os(),
                crate::adapter::InstructionMode::Owner,
                None,
            ))
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        async move { cmd.spawn() }
    })
    .await
    {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(VersionError::NotFound);
        }
        Err(_) => return Err(VersionError::Failed),
    };
    // Тайм-аут и ошибка чтения убивают всю группу, а не только обёртку.
    let mut group = GroupKill::of(&child);
    let mut stdout = child.stdout.take().ok_or(VersionError::Failed)?;
    let work = async {
        let mut text = Vec::new();
        (&mut stdout)
            .take(OUTPUT_CAP)
            .read_to_end(&mut text)
            .await?;
        // Обход сдерживания мог забрать зомби: вывод уже прочитан, судит он.
        let status = match child.wait().await {
            Ok(status) => Some(status),
            Err(error) if reaped(&error) => None,
            Err(error) => return Err(error),
        };
        Ok::<_, std::io::Error>((status, text))
    };
    let (status, output) = match timeout(limit, work).await {
        Ok(Ok(out)) => out,
        Ok(Err(_)) => return Err(VersionError::Failed),
        Err(_) => return Err(VersionError::Timeout),
    };
    group.disarm();
    if status.is_some_and(|status| !status.success()) {
        return Err(VersionError::Failed);
    }
    POLICY.classify(&String::from_utf8_lossy(&output))
}
