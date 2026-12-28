use super::database::{self, Access};
use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

use crate::adapter::cli_version::{
    CliVersion, DEFAULT_PROBE_DEADLINE, Triple, VersionError, VersionPolicy, cached_check,
};
use crate::adapter::codex::process::GroupKill;
use crate::adapter::{reaped, spawn_with_retry_io};

const OUTPUT_CAP: u64 = 64 * 1024;

// Ветка 1.x другая программа с другим протоколом, поддержки нет.
pub const MIN_SUPPORTED_VERSION: Triple = (2, 1, 4);
pub const VERIFIED_VERSIONS: &[Triple] = &[
    (2, 1, 4),
    (2, 2, 5),
    (2, 2, 6),
    (2, 4, 1),
    (2, 4, 6),
    (2, 6, 0),
    (2, 6, 1),
    (2, 6, 3),
    (2, 6, 7),
];

const POLICY: VersionPolicy = VersionPolicy {
    prefix: "opencode v",
    minimum: MIN_SUPPORTED_VERSION,
    verified: VERIFIED_VERSIONS,
};

pub fn parse_version(output: &str) -> Result<Triple, VersionError> {
    POLICY.parse(output)
}

/// Политика слоя конфигурации по версии CLI: одна точка решения для запусков,
/// перезапусков, проб каталога, команд и входа.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerPolicy {
    /// До 2.4.1: слой `plugins` и новые ключи не добавляются.
    Pre241,
    /// 2.4.1–2.5.x: выключаются только побочные плагины `fork-notice` и `goal`.
    SideEffects,
    /// С 2.6.0: дополнительно выключается встроенный cross-session и сохраняется глубина 1.
    CrossSession,
}

impl LayerPolicy {
    pub fn for_version(version: &CliVersion) -> Self {
        Self::for_label(version.label())
    }

    pub fn for_label(label: &str) -> Self {
        match parse_version(label) {
            Ok(number) if number >= (2, 6, 0) => Self::CrossSession,
            Ok(number) if number >= (2, 4, 1) => Self::SideEffects,
            _ => Self::Pre241,
        }
    }

    pub fn suppresses_side_effect_plugins(self) -> bool {
        matches!(self, Self::SideEffects | Self::CrossSession)
    }

    pub fn suppresses_cross_session(self) -> bool {
        matches!(self, Self::CrossSession)
    }

    pub fn lazy_models(self) -> bool {
        self.suppresses_side_effect_plugins()
    }
}

pub async fn check(
    executable: &Path,
    env: &[(OsString, OsString)],
) -> Result<CliVersion, VersionError> {
    check_with_deadline(executable, env, DEFAULT_PROBE_DEADLINE).await
}

/// Проба старта: кэш по бинарнику и повтор только по таймауту.
pub async fn check_with_deadline(
    executable: &Path,
    env: &[(OsString, OsString)],
    first: Duration,
) -> Result<CliVersion, VersionError> {
    check_with_cache(executable, env, first, None).await
}

/// То же с общим на процессы файлом кэша.
pub async fn check_with_cache(
    executable: &Path,
    env: &[(OsString, OsString)],
    first: Duration,
    cache: Option<&Path>,
) -> Result<CliVersion, VersionError> {
    check_as(executable, env, first, cache, Some(Access::Ordinary)).await
}

pub(super) async fn check_as(
    executable: &Path,
    env: &[(OsString, OsString)],
    first: Duration,
    cache: Option<&Path>,
    access: Option<Access>,
) -> Result<CliVersion, VersionError> {
    cached_check(executable, first, cache, &POLICY, |limit| {
        probe(executable, env, limit, access)
    })
    .await
}

/// `opencode --version` даже без запроса заводит каталоги XDG и журнал, поэтому
/// окружение то же, что у сервера: данные владельца проверка не трогает.
pub async fn check_within(
    executable: &Path,
    env: &[(OsString, OsString)],
    limit: Duration,
) -> Result<CliVersion, VersionError> {
    probe(executable, env, limit, Some(Access::Ordinary)).await
}

async fn probe(
    executable: &Path,
    env: &[(OsString, OsString)],
    limit: Duration,
    access: Option<Access>,
) -> Result<CliVersion, VersionError> {
    let mut child = match spawn_with_retry_io(|| {
        let mut cmd = Command::new(executable);
        cmd.env_clear()
            .envs(env.iter().map(|(key, value)| (key, value)))
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        async move { database::spawn(env, access, || cmd.spawn(), tokio::process::Child::id) }
    })
    .await
    {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(VersionError::NotFound);
        }
        Err(_) => return Err(VersionError::Failed),
    };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_policy_follows_version_boundaries_for_verified_and_untested() {
        for (version, policy) in [
            (CliVersion::Verified("2.1.4".into()), LayerPolicy::Pre241),
            (CliVersion::Verified("2.2.6".into()), LayerPolicy::Pre241),
            (
                CliVersion::Verified("2.4.1".into()),
                LayerPolicy::SideEffects,
            ),
            (
                CliVersion::Verified("2.4.6".into()),
                LayerPolicy::SideEffects,
            ),
            (
                CliVersion::UntestedNewer("2.5.0".into()),
                LayerPolicy::SideEffects,
            ),
            (
                CliVersion::Verified("2.6.0".into()),
                LayerPolicy::CrossSession,
            ),
            (
                CliVersion::Verified("2.6.1".into()),
                LayerPolicy::CrossSession,
            ),
            (
                CliVersion::Verified("2.6.3".into()),
                LayerPolicy::CrossSession,
            ),
            (
                CliVersion::Verified("2.6.7".into()),
                LayerPolicy::CrossSession,
            ),
            (
                CliVersion::UntestedNewer("2.7.0".into()),
                LayerPolicy::CrossSession,
            ),
        ] {
            assert_eq!(LayerPolicy::for_version(&version), policy, "{version:?}");
            assert_eq!(
                LayerPolicy::for_label(version.label()),
                policy,
                "{version:?}"
            );
        }
        assert_eq!(
            LayerPolicy::for_label("opencode v2.6.0"),
            LayerPolicy::CrossSession
        );
        assert_eq!(
            LayerPolicy::for_label("opencode v2.6.1"),
            LayerPolicy::CrossSession
        );
        assert_eq!(
            LayerPolicy::for_label("opencode v2.6.3"),
            LayerPolicy::CrossSession
        );
        assert_eq!(LayerPolicy::for_label("bad"), LayerPolicy::Pre241);
    }

    #[test]
    fn opencode_2_6_is_a_verified_release() {
        assert_eq!(
            POLICY.classify("opencode v2.6.0"),
            Ok(CliVersion::Verified("2.6.0".into()))
        );
        assert_eq!(
            POLICY.classify("opencode v2.7.0"),
            Ok(CliVersion::UntestedNewer("2.7.0".into()))
        );
        for label in ["2.4.1", "2.4.6"] {
            assert_eq!(
                POLICY.classify(&format!("opencode v{label}")),
                Ok(CliVersion::Verified(label.into())),
                "{label}"
            );
        }
    }

    #[test]
    fn opencode_2_6_1_is_a_verified_release() {
        assert_eq!(
            POLICY.classify("opencode v2.6.1"),
            Ok(CliVersion::Verified("2.6.1".into()))
        );
    }

    #[test]
    fn opencode_2_6_3_is_a_verified_release() {
        assert_eq!(
            POLICY.classify("opencode v2.6.3"),
            Ok(CliVersion::Verified("2.6.3".into()))
        );
    }

    #[test]
    fn opencode_2_6_7_is_verified_only_for_the_release() {
        assert_eq!(
            POLICY.classify("opencode v2.6.7"),
            Ok(CliVersion::Verified("2.6.7".into()))
        );
        assert!(matches!(
            POLICY.classify("opencode v2.6.7-rc.1"),
            Ok(CliVersion::UntestedNewer(_))
        ));
    }

    #[test]
    fn layer_policy_capabilities_match_their_versions() {
        assert!(!LayerPolicy::Pre241.suppresses_side_effect_plugins());
        assert!(!LayerPolicy::Pre241.suppresses_cross_session());
        assert!(!LayerPolicy::Pre241.lazy_models());
        assert!(LayerPolicy::SideEffects.suppresses_side_effect_plugins());
        assert!(!LayerPolicy::SideEffects.suppresses_cross_session());
        assert!(LayerPolicy::SideEffects.lazy_models());
        assert!(LayerPolicy::CrossSession.suppresses_side_effect_plugins());
        assert!(LayerPolicy::CrossSession.suppresses_cross_session());
        assert!(LayerPolicy::CrossSession.lazy_models());
    }
}
