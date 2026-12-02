use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::adapter::cli_version::{Triple, VersionError};
use crate::adapter::pi::version;
use crate::config::PiConfig;
use crate::machine::cli_versions::InstallMethod;

const PACKAGE: &str = "@earendil-works/pi-coding-agent";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PiInstall {
    pub package_dir: PathBuf,
    pub node: PathBuf,
    pub version: Triple,
    pub version_label: String,
    pub method: InstallMethod,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PiInstallError {
    NotFound(String),
    BadPackage(String),
    NodeMissing(String),
    BelowMinimum(String),
}

impl fmt::Display for PiInstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(path) => write!(f, "pi executable not found: {path}"),
            Self::BadPackage(reason) => write!(f, "pi package is unusable: {reason}"),
            Self::NodeMissing(reason) => write!(f, "node for pi not found: {reason}"),
            Self::BelowMinimum(version) => write!(
                f,
                "pi {version} is below the minimum {}.{}.{}",
                version::MIN_SUPPORTED_VERSION.0,
                version::MIN_SUPPORTED_VERSION.1,
                version::MIN_SUPPORTED_VERSION.2
            ),
        }
    }
}

pub fn resolve(
    cfg: &PiConfig,
    home: &Path,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<PiInstall, PiInstallError> {
    let executable = find_executable(&cfg.executable, env)
        .ok_or_else(|| PiInstallError::NotFound(cfg.executable.display().to_string()))?;
    let real = fs::canonicalize(&executable).unwrap_or(executable);
    let (package_dir, method) = match &cfg.package_dir {
        Some(dir) => (dir.clone(), install_method(&real)),
        None => discover_package(&real)?,
    };
    let version_text = read_package_version(&package_dir)?;
    let (version, version_label) =
        version::parse_package_version(&version_text).map_err(|error| match error {
            VersionError::BelowMinimum(label) => PiInstallError::BelowMinimum(label),
            other => PiInstallError::BadPackage(format!(
                "{} has an unusable version {version_text:?}: {other:?}",
                package_dir.display()
            )),
        })?;
    let node = resolve_node(cfg, home, env)?;
    Ok(PiInstall {
        package_dir,
        node,
        version,
        version_label,
        method,
    })
}

pub fn owner_agent_dir(
    cfg: &PiConfig,
    home: &Path,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> PathBuf {
    if let Some(dir) = &cfg.agent_dir {
        return dir.clone();
    }
    if let Some(dir) = env("PI_CODING_AGENT_DIR").filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir);
    }
    home.join(".pi/agent")
}

fn find_executable(executable: &Path, env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if executable.is_absolute() || executable.components().count() > 1 {
        return executable.is_file().then(|| executable.to_path_buf());
    }
    let path = env("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(executable))
        .find(|candidate| candidate.is_file())
}

fn discover_package(real: &Path) -> Result<(PathBuf, InstallMethod), PiInstallError> {
    if let Some(agent) = managed_agent_root(real) {
        let current = agent.join("install/current-version");
        let text = fs::read_to_string(&current).map_err(|error| {
            PiInstallError::BadPackage(format!("cannot read {}: {error}", current.display()))
        })?;
        let version = text.trim();
        if !valid_version_dir(version) {
            return Err(PiInstallError::BadPackage(format!(
                "invalid managed version in {}",
                current.display()
            )));
        }
        let package = agent
            .join("install/releases")
            .join(version)
            .join("node_modules")
            .join(PACKAGE);
        if !package.is_dir() {
            return Err(PiInstallError::BadPackage(format!(
                "managed release is missing: {}",
                package.display()
            )));
        }
        return Ok((package, InstallMethod::Native));
    }
    if let Some(found) = package_from_node_modules(real) {
        return Ok(found);
    }
    if real.ends_with("dist/bundle/cli.js") {
        let package = real
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .ok_or_else(|| bad_package(real))?;
        return Ok((package.to_path_buf(), install_method(real)));
    }
    Err(bad_package(real))
}

// Управляемая установка кладёт загрузчик в `<agent>/bin/pi`, а выпуски — рядом.
fn managed_agent_root(real: &Path) -> Option<PathBuf> {
    let bin = real.parent()?;
    if bin.file_name()? != "bin" {
        return None;
    }
    let agent = bin.parent()?;
    agent
        .join("install/current-version")
        .is_file()
        .then(|| agent.to_path_buf())
}

fn package_from_node_modules(real: &Path) -> Option<(PathBuf, InstallMethod)> {
    let components: Vec<Component<'_>> = real.components().collect();
    let index = components
        .iter()
        .position(|part| part.as_os_str() == "node_modules")?;
    let first = components.get(index + 1)?;
    let end = if first.as_os_str().to_string_lossy().starts_with('@') {
        components.get(index + 2)?;
        index + 3
    } else {
        index + 2
    };
    let mut package = PathBuf::new();
    for component in components.iter().take(end) {
        package.push(component.as_os_str());
    }
    package
        .is_dir()
        .then_some((package, InstallMethod::NpmGlobal))
}

fn install_method(real: &Path) -> InstallMethod {
    if real
        .components()
        .any(|part| part.as_os_str() == "node_modules")
    {
        InstallMethod::NpmGlobal
    } else {
        InstallMethod::Native
    }
}

fn read_package_version(dir: &Path) -> Result<String, PiInstallError> {
    let path = dir.join("package.json");
    let bytes = fs::read(&path).map_err(|error| {
        PiInstallError::BadPackage(format!("cannot read {}: {error}", path.display()))
    })?;
    let package: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        PiInstallError::BadPackage(format!("cannot parse {}: {error}", path.display()))
    })?;
    package
        .get("version")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| PiInstallError::BadPackage(format!("{} has no version", path.display())))
}

fn resolve_node(
    cfg: &PiConfig,
    home: &Path,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<PathBuf, PiInstallError> {
    if let Some(node) = &cfg.node {
        if node.is_file() {
            return Ok(node.clone());
        }
        return Err(PiInstallError::NodeMissing(node.display().to_string()));
    }
    let data = env("XDG_DATA_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    let pi_node = data.join("pi-node/current/bin/node");
    if pi_node.is_file() {
        return Ok(pi_node);
    }
    if let Some(path) = env("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("node");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(PiInstallError::NodeMissing("node".into()))
}

fn valid_version_dir(version: &str) -> bool {
    !version.is_empty()
        && version != "."
        && version != ".."
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-'))
}

fn bad_package(real: &Path) -> PiInstallError {
    PiInstallError::BadPackage(format!(
        "cannot locate the pi package for {}",
        real.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    fn write_package(dir: &Path, version: Option<&str>) {
        fs::create_dir_all(dir).unwrap();
        let package = match version {
            Some(version) => json!({
                "name": "@earendil-works/pi-coding-agent",
                "version": version,
            }),
            None => json!({"name": "@earendil-works/pi-coding-agent"}),
        };
        fs::write(dir.join("package.json"), package.to_string()).unwrap();
    }

    fn fake_node(root: &Path) -> PathBuf {
        let node = root.join("node");
        fs::write(&node, b"#!/bin/sh\n").unwrap();
        node
    }

    fn env_of(pairs: Vec<(&'static str, OsString)>) -> impl Fn(&str) -> Option<OsString> {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.clone())
        }
    }

    fn symlink_at(target: &Path, link: &Path) {
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(target, link).unwrap();
    }

    #[test]
    fn managed_install_resolves_current_release() {
        let root = TempDir::new().unwrap();
        let agent = root.path().join("agent");
        let package =
            agent.join("install/releases/1.7.0/node_modules/@earendil-works/pi-coding-agent");
        write_package(&package, Some("1.7.0"));
        fs::create_dir_all(agent.join("install")).unwrap();
        fs::write(agent.join("install/current-version"), "1.7.0\n").unwrap();
        let launcher = agent.join("bin/pi");
        fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        fs::write(&launcher, b"#!/bin/sh\n").unwrap();
        let executable = root.path().join("local/bin/pi");
        symlink_at(&launcher, &executable);

        let cfg = PiConfig {
            executable,
            node: Some(fake_node(root.path())),
            ..PiConfig::default()
        };
        let install = resolve(&cfg, root.path(), &env_of(vec![])).unwrap();

        assert_eq!(install.package_dir, package);
        assert_eq!(install.version, (1, 7, 0));
        assert_eq!(install.version_label, "1.7.0");
        assert_eq!(install.method, InstallMethod::Native);
    }

    #[test]
    fn npm_install_resolves_package_from_bin_realpath() {
        let root = TempDir::new().unwrap();
        let prefix = root.path().join("prefix");
        let package = prefix.join("lib/node_modules/@earendil-works/pi-coding-agent");
        write_package(&package, Some("1.7.0"));
        let cli = package.join("dist/bundle/cli.js");
        fs::create_dir_all(cli.parent().unwrap()).unwrap();
        fs::write(&cli, b"#!/usr/bin/env node\n").unwrap();
        let executable = root.path().join("bin/pi");
        symlink_at(&cli, &executable);

        let cfg = PiConfig {
            executable,
            node: Some(fake_node(root.path())),
            ..PiConfig::default()
        };
        let install = resolve(&cfg, root.path(), &env_of(vec![])).unwrap();

        assert_eq!(install.package_dir, package);
        assert_eq!(install.method, InstallMethod::NpmGlobal);
    }

    #[test]
    fn node_prefers_pi_node_then_path() {
        let root = TempDir::new().unwrap();
        let package = root.path().join("pkg");
        write_package(&package, Some("1.7.0"));
        let executable = root.path().join("pi");
        fs::write(&executable, b"#!/bin/sh\n").unwrap();

        let data = root.path().join("data");
        let xdg_node = data.join("pi-node/current/bin/node");
        fs::create_dir_all(xdg_node.parent().unwrap()).unwrap();
        fs::write(&xdg_node, b"#!/bin/sh\n").unwrap();
        let path_dir = root.path().join("path");
        let path_node = path_dir.join("node");
        fs::create_dir_all(&path_dir).unwrap();
        fs::write(&path_node, b"#!/bin/sh\n").unwrap();
        let env = env_of(vec![
            ("XDG_DATA_HOME", data.clone().into_os_string()),
            (
                "PATH",
                std::env::join_paths([&path_dir]).unwrap().to_os_string(),
            ),
        ]);
        let cfg = PiConfig {
            executable: executable.clone(),
            package_dir: Some(package.clone()),
            ..PiConfig::default()
        };

        assert_eq!(resolve(&cfg, root.path(), &env).unwrap().node, xdg_node);

        fs::remove_file(&xdg_node).unwrap();
        assert_eq!(resolve(&cfg, root.path(), &env).unwrap().node, path_node);

        let custom = root.path().join("custom-node");
        fs::write(&custom, b"#!/bin/sh\n").unwrap();
        let cfg = PiConfig {
            node: Some(custom.clone()),
            ..cfg
        };
        assert_eq!(resolve(&cfg, root.path(), &env).unwrap().node, custom);
    }

    #[test]
    fn package_dir_override_wins() {
        let root = TempDir::new().unwrap();
        let discovered = root
            .path()
            .join("prefix/lib/node_modules/@earendil-works/pi-coding-agent");
        write_package(&discovered, Some("1.7.0"));
        let cli = discovered.join("dist/bundle/cli.js");
        fs::create_dir_all(cli.parent().unwrap()).unwrap();
        fs::write(&cli, b"#!/usr/bin/env node\n").unwrap();
        let executable = root.path().join("bin/pi");
        symlink_at(&cli, &executable);
        let overridden = root.path().join("override");
        write_package(&overridden, Some("1.7.0"));

        let cfg = PiConfig {
            executable,
            package_dir: Some(overridden.clone()),
            node: Some(fake_node(root.path())),
            ..PiConfig::default()
        };
        let install = resolve(&cfg, root.path(), &env_of(vec![])).unwrap();

        assert_eq!(install.package_dir, overridden);
    }

    #[test]
    fn resolve_reports_missing_package_without_panicking() {
        let root = TempDir::new().unwrap();
        let missing = PiConfig {
            executable: root.path().join("missing/pi"),
            ..PiConfig::default()
        };
        assert!(matches!(
            resolve(&missing, root.path(), &env_of(vec![])),
            Err(PiInstallError::NotFound(_))
        ));

        let package = root.path().join("pkg");
        write_package(&package, None);
        let executable = root.path().join("pi");
        fs::write(&executable, b"#!/bin/sh\n").unwrap();
        let bad = PiConfig {
            executable,
            package_dir: Some(package),
            node: Some(fake_node(root.path())),
            ..PiConfig::default()
        };
        assert!(matches!(
            resolve(&bad, root.path(), &env_of(vec![])),
            Err(PiInstallError::BadPackage(_))
        ));
    }

    #[test]
    fn version_below_minimum_is_refused() {
        let root = TempDir::new().unwrap();
        let package = root.path().join("pkg");
        write_package(&package, Some("1.6.9"));
        let executable = root.path().join("pi");
        fs::write(&executable, b"#!/bin/sh\n").unwrap();
        let cfg = PiConfig {
            executable,
            package_dir: Some(package),
            node: Some(fake_node(root.path())),
            ..PiConfig::default()
        };
        match resolve(&cfg, root.path(), &env_of(vec![])) {
            Err(PiInstallError::BelowMinimum(version)) => assert_eq!(version, "1.6.9"),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn owner_agent_dir_order() {
        let home = Path::new("/srv/home");
        let configured = PiConfig {
            agent_dir: Some(PathBuf::from("/opt/agent")),
            ..PiConfig::default()
        };
        let env = env_of(vec![(
            "PI_CODING_AGENT_DIR",
            OsString::from("/srv/env-agent"),
        )]);
        assert_eq!(
            owner_agent_dir(&configured, home, &env),
            PathBuf::from("/opt/agent")
        );

        let default = PiConfig::default();
        assert_eq!(
            owner_agent_dir(&default, home, &env),
            PathBuf::from("/srv/env-agent")
        );
        assert_eq!(
            owner_agent_dir(&default, home, &env_of(vec![])),
            home.join(".pi/agent")
        );
    }
}
