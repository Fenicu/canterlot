//! Политика версий Pi: минимум и проверенные выпуски.

use crate::adapter::cli_version::{Triple, VersionError, VersionPolicy};

pub const MIN_SUPPORTED_VERSION: Triple = (1, 7, 0);
pub const VERIFIED_VERSIONS: &[Triple] = &[(1, 7, 0), (1, 8, 0), (1, 9, 1)];

// Версия берётся из `package.json`, а не из вывода `--version`.
const POLICY: VersionPolicy = VersionPolicy {
    prefix: "",
    minimum: MIN_SUPPORTED_VERSION,
    verified: VERIFIED_VERSIONS,
};

/// Версия пакета и метка для журнала; ниже минимума — отказ.
pub fn parse_package_version(text: &str) -> Result<(Triple, String), VersionError> {
    let classified = POLICY.classify(text)?;
    let label = classified.label().to_owned();
    let version = POLICY.parse(text)?;
    Ok((version, label))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_versions_follow_the_minimum_policy() {
        assert_eq!(
            parse_package_version("1.7.0"),
            Ok(((1, 7, 0), "1.7.0".into()))
        );
        assert_eq!(
            parse_package_version("1.8.0"),
            Ok(((1, 8, 0), "1.8.0".into()))
        );
        assert_eq!(
            parse_package_version("1.9.1"),
            Ok(((1, 9, 1), "1.9.1".into()))
        );
        assert_eq!(
            parse_package_version("1.6.9"),
            Err(VersionError::BelowMinimum("1.6.9".into()))
        );
        assert_eq!(
            parse_package_version("1.7.0-rc.1"),
            Err(VersionError::BelowMinimum("1.7.0-rc.1".into()))
        );
    }
}
