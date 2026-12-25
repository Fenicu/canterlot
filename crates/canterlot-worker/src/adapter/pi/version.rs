//! Политика версий Pi: минимум и проверенные выпуски.

use crate::adapter::cli_version::{Triple, VersionError, VersionPolicy};

pub const MIN_SUPPORTED_VERSION: Triple = (1, 7, 0);
pub const VERIFIED_VERSIONS: &[Triple] = &[(1, 7, 0), (1, 8, 0), (1, 9, 1), (1, 10, 0), (1, 11, 0)];

// Версия берётся из `package.json`, а не из вывода `--version`.
const POLICY: VersionPolicy = VersionPolicy {
    prefix: "",
    minimum: MIN_SUPPORTED_VERSION,
    verified: VERIFIED_VERSIONS,
};

pub(super) fn supports_catalog(label: &str) -> bool {
    matches!(label, "1.10.0" | "1.11.0")
}

pub(super) fn verified_label(label: &str) -> bool {
    matches!(
        POLICY.classify(label),
        Ok(crate::adapter::cli_version::CliVersion::Verified(_))
    )
}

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
    use crate::adapter::cli_version::CliVersion;

    #[test]
    fn catalog_requires_an_exact_release_label() {
        for label in ["1.10.0", "1.11.0"] {
            assert!(supports_catalog(label));
        }
        assert!(!supports_catalog("1.11.0-rc.1"));
        assert!(!verified_label("1.11.0-rc.1"));
        assert!(!supports_catalog("1.11.1"));
    }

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
            parse_package_version("1.10.0"),
            Ok(((1, 10, 0), "1.10.0".into()))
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

    #[test]
    fn verified_release_compares_as_numbers() {
        // 1.10.0 новее 1.9.1, хотя строка короче по первому разряду.
        assert!(POLICY.parse("1.10.0").unwrap() > POLICY.parse("1.9.1").unwrap());
        assert_eq!(
            POLICY.classify("1.10.0"),
            Ok(CliVersion::Verified("1.10.0".into()))
        );
        assert_eq!(
            POLICY.classify("1.11.0"),
            Ok(CliVersion::Verified("1.11.0".into()))
        );
        assert_eq!(
            POLICY.classify("1.11.0-rc.1"),
            Ok(CliVersion::UntestedNewer("1.11.0-rc.1".into()))
        );
    }
}
