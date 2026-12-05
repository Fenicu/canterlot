//! Установка закреплённых CLI в постоянный том контейнера. Рабочая версия
//! переключается только после успешной установки и проверки `--version`.

use std::{
    fs, io,
    path::{Component, Path, PathBuf},
    process::Command,
};

use serde::Deserialize;

#[derive(Debug, thiserror::Error)]
pub enum CliInstallError {
    #[error("cannot read CLI manifest {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("invalid CLI manifest {path}: {source}")]
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("invalid CLI manifest: {0}")]
    Invalid(String),
    #[error("cannot create CLI prefix {path}: {source}")]
    Prefix { path: PathBuf, source: io::Error },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CliManifest {
    pub clis: Vec<CliEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CliEntry {
    pub name: String,
    pub package: String,
    pub version: String,
    pub bin: String,
    pub lock: PathBuf,
}

#[derive(Default, Debug)]
pub struct EnsureReport {
    pub installed: Vec<String>,
    pub failed: Vec<String>,
}

pub fn ensure(manifest: &Path, prefix: &Path) -> Result<EnsureReport, CliInstallError> {
    let bytes = fs::read(manifest).map_err(|source| CliInstallError::Read {
        path: manifest.to_owned(),
        source,
    })?;
    let parsed: CliManifest =
        serde_json::from_slice(&bytes).map_err(|source| CliInstallError::Json {
            path: manifest.to_owned(),
            source,
        })?;
    fs::create_dir_all(prefix).map_err(|source| CliInstallError::Prefix {
        path: prefix.to_owned(),
        source,
    })?;
    let lock_root = manifest.parent().unwrap_or_else(|| Path::new("/"));
    let mut report = EnsureReport::default();
    for cli in &parsed.clis {
        validate(cli)?;
        let had_installed = installed_version(prefix, &cli.name).is_some();
        match ensure_one(cli, prefix, lock_root) {
            Ok(version) => {
                eprintln!("{} {version} is ready", cli.name);
                report.installed.push(cli.name.clone());
            }
            Err(error) => {
                eprintln!("{} install failed: {error}", cli.name);
                if !had_installed {
                    eprintln!("{} is not installed; restart the worker to retry", cli.name);
                } else {
                    eprintln!(
                        "{} keeps the previous version; restart the worker to retry",
                        cli.name
                    );
                }
                report.failed.push(cli.name.clone());
            }
        }
    }
    Ok(report)
}

fn validate(cli: &CliEntry) -> Result<(), CliInstallError> {
    let valid_name = !cli.name.is_empty()
        && cli.name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        });
    if !valid_name {
        return Err(CliInstallError::Invalid(format!(
            "invalid CLI name {:?}",
            cli.name
        )));
    }
    if cli.package.is_empty()
        || cli.bin.is_empty()
        || Path::new(&cli.bin)
            .file_name()
            .is_none_or(|name| name != cli.bin.as_str())
    {
        return Err(CliInstallError::Invalid(format!(
            "invalid package or bin for {}",
            cli.name
        )));
    }
    if cli.lock.is_absolute()
        || cli
            .lock
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err(CliInstallError::Invalid(format!(
            "invalid lock path for {}",
            cli.name
        )));
    }
    validate_version(&cli.version)?;
    Ok(())
}

fn validate_version(version: &str) -> Result<(), CliInstallError> {
    if version.is_empty()
        || !version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+' | b'_'))
    {
        return Err(CliInstallError::Invalid(format!(
            "invalid CLI version {version:?}"
        )));
    }
    Ok(())
}

fn override_version(name: &str) -> Result<Option<String>, CliInstallError> {
    let variable = format!("CANTERLOT_CLI_{}", name.to_ascii_uppercase());
    let Some(value) = std::env::var_os(&variable) else {
        return Ok(None);
    };
    let value = value
        .into_string()
        .map_err(|_| CliInstallError::Invalid(format!("{variable} is not UTF-8")))?;
    validate_version(&value)?;
    Ok(Some(value))
}

fn installed_version(prefix: &Path, name: &str) -> Option<String> {
    let target = fs::read_link(prefix.join(name).join("current")).ok()?;
    target
        .file_name()?
        .to_str()?
        .strip_prefix(&format!("{name}-"))
        .map(str::to_owned)
}

fn ensure_one(cli: &CliEntry, prefix: &Path, lock_root: &Path) -> Result<String, String> {
    let requested_override = override_version(&cli.name).map_err(|error| error.to_string())?;
    let version = requested_override
        .clone()
        .unwrap_or_else(|| cli.version.clone());
    if installed_version(prefix, &cli.name).as_deref() == Some(&version) {
        return Ok(version);
    }

    let parent = prefix.join(&cli.name);
    let staging = prefix.join(format!("{}.staging", cli.name));
    let release = parent.join(format!("{}-{version}", cli.name));
    remove(&staging).map_err(|error| format!("clear staging: {error}"))?;
    fs::create_dir_all(&parent).map_err(|error| format!("create CLI directory: {error}"))?;
    fs::create_dir(&staging).map_err(|error| format!("create staging: {error}"))?;

    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".to_owned())?;
    let cache = home.join(".npm");
    let mut npm = Command::new("npm");
    if requested_override.is_some() {
        eprintln!(
            "{} uses an override; integrity pinning is off for this CLI",
            cli.name
        );
        npm.args(["install", "--prefix"])
            .arg(&staging)
            .arg("--cache")
            .arg(&cache)
            .args(["--no-package-lock", "--no-audit", "--no-fund"])
            .arg(format!("{}@{version}", cli.package));
    } else {
        let lock = lock_root.join(&cli.lock);
        fs::copy(&lock, staging.join("package-lock.json"))
            .map_err(|error| format!("copy {}: {error}", lock.display()))?;
        let package = serde_json::json!({
            "private": true,
            "dependencies": { &cli.package: &cli.version }
        });
        fs::write(
            staging.join("package.json"),
            serde_json::to_vec_pretty(&package).map_err(|error| error.to_string())?,
        )
        .map_err(|error| format!("write package.json: {error}"))?;
        npm.args(["ci", "--prefix"])
            .arg(&staging)
            .arg("--cache")
            .arg(&cache)
            .args(["--no-audit", "--no-fund"]);
    }
    run(npm, "npm install")?;

    let executable = staging.join("node_modules/.bin").join(&cli.bin);
    let mut validation = Command::new(&executable);
    validation.arg("--version");
    run(validation, "validation failed")?;

    remove(&release).map_err(|error| format!("replace release: {error}"))?;
    fs::rename(&staging, &release).map_err(|error| format!("publish release: {error}"))?;
    let current = parent.join("current");
    let temporary = parent.join(".current.tmp");
    remove(&temporary).map_err(|error| format!("clear current temporary: {error}"))?;
    std::os::unix::fs::symlink(format!("{}-{version}", cli.name), &temporary)
        .map_err(|error| format!("create current symlink: {error}"))?;
    fs::rename(&temporary, &current).map_err(|error| format!("switch current: {error}"))?;
    Ok(version)
}

fn remove(path: &Path) -> io::Result<()> {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn run(mut command: Command, context: &str) -> Result<(), String> {
    let description = format!("{command:?}");
    let output = command
        .output()
        .map_err(|error| format!("{context}: cannot run {description}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = format!("{stdout}{stderr}");
    Err(format!(
        "{context}: {description} exited with {}{}{}",
        output.status,
        if detail.trim().is_empty() { "" } else { ": " },
        detail.trim()
    ))
}
