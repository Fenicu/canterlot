//! Установка закреплённых CLI в постоянный том контейнера. Рабочая версия
//! переключается только после успешной установки и проверки `--version`.

use std::{
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    process::Command,
};

use serde::Deserialize;

/// Имя CLI в манифесте, его харнесс в отчёте машины и название для владельца.
const HARNESS_OF: &[(&str, &str, &str)] = &[
    ("claude", "claude_code", "Claude Code"),
    ("codex", "codex", "Codex"),
    ("opencode", "opencode", "OpenCode"),
    ("pi", "pi", "Pi"),
];
/// Причина последней неудачной установки в каталоге CLI; удачная установка её убирает.
const ERROR_FILE: &str = "install-error";
/// Причину читают с телефона, а подробности npm остаются в журнале контейнера.
const ERROR_MAX_CHARS: usize = 600;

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

/// CLI, обещанный манифестом, рабочей версии которого в томе нет.
pub struct MissingCli {
    pub harness: &'static str,
    pub title: &'static str,
    /// Причина последней неудачной установки; пусто, если она не записана.
    pub error: String,
}

/// Манифест, который не читается, ничего не обещает: о нём уже сказал `cli ensure`.
pub fn missing(manifest: &Path, prefix: &Path) -> Vec<MissingCli> {
    let Ok(parsed) = read_manifest(manifest) else {
        return Vec::new();
    };
    parsed
        .clis
        .iter()
        .filter(|cli| validate(cli).is_ok())
        .filter_map(|cli| {
            let &(_, harness, title) = HARNESS_OF.iter().find(|(name, _, _)| *name == cli.name)?;
            let current = prefix.join(&cli.name).join("current");
            (!binary(&current, &cli.bin).is_file()).then(|| MissingCli {
                harness,
                title,
                error: read_error(prefix, &cli.name),
            })
        })
        .collect()
}

fn binary(release: &Path, bin: &str) -> PathBuf {
    release.join("node_modules/.bin").join(bin)
}

fn read_manifest(manifest: &Path) -> Result<CliManifest, CliInstallError> {
    let bytes = fs::read(manifest).map_err(|source| CliInstallError::Read {
        path: manifest.to_owned(),
        source,
    })?;
    serde_json::from_slice(&bytes).map_err(|source| CliInstallError::Json {
        path: manifest.to_owned(),
        source,
    })
}

pub fn ensure(manifest: &Path, prefix: &Path) -> Result<EnsureReport, CliInstallError> {
    let parsed = read_manifest(manifest)?;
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
                forget_error(prefix, &cli.name);
                eprintln!("{} {version} is ready", cli.name);
                report.installed.push(cli.name.clone());
            }
            Err(failure) => {
                eprintln!("{} install failed: {}", cli.name, failure.log);
                record_error(prefix, &cli.name, &failure.brief);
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

/// Неудача установки: полный текст в журнал и краткий, без командной строки, на карточку машины.
struct Failure {
    log: String,
    brief: String,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            log: message.clone(),
            brief: message,
        }
    }
}

fn record_error(prefix: &Path, name: &str, error: &str) {
    // Адрес реестра может нести пароль; обрезка после замены, чтобы он не остался куском.
    let text: String = without_userinfo(error)
        .chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .take(ERROR_MAX_CHARS)
        .collect();
    let directory = prefix.join(name);
    if let Err(error) =
        fs::create_dir_all(&directory).and_then(|()| fs::write(directory.join(ERROR_FILE), text))
    {
        eprintln!("{name}: cannot record the install error: {error}");
    }
}

fn forget_error(prefix: &Path, name: &str) {
    if let Err(error) = remove(&prefix.join(name).join(ERROR_FILE)) {
        eprintln!("{name}: cannot remove the recorded install error: {error}");
    }
}

fn read_error(prefix: &Path, name: &str) -> String {
    let path = prefix.join(name).join(ERROR_FILE);
    // Только обычный файл: чтение подложенного канала остановило бы отчёт машины.
    if !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
        return String::new();
    }
    let Ok(file) = fs::File::open(path) else {
        return String::new();
    };
    let mut bytes = Vec::new();
    if file
        .take(ERROR_MAX_CHARS as u64 * 4)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return String::new();
    }
    String::from_utf8_lossy(&bytes)
        .chars()
        .take(ERROR_MAX_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// `scheme://user:password@host` → `scheme://***@host`.
fn without_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme) = rest.find("://") {
        let (head, tail) = rest.split_at(scheme + 3);
        out.push_str(head);
        let authority = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\''))
            .unwrap_or(tail.len());
        rest = match tail[..authority].rfind('@') {
            Some(at) => {
                out.push_str("***");
                &tail[at..]
            }
            None => tail,
        };
    }
    out.push_str(rest);
    out
}

fn ensure_one(cli: &CliEntry, prefix: &Path, lock_root: &Path) -> Result<String, Failure> {
    let requested_override = override_version(&cli.name).map_err(|error| error.to_string())?;
    let version = requested_override
        .clone()
        .unwrap_or_else(|| cli.version.clone());
    let parent = prefix.join(&cli.name);
    // Ссылка без бинарника не считается установкой: иначе повтор такой том не лечит.
    if installed_version(prefix, &cli.name).as_deref() == Some(&version)
        && binary(&parent.join("current"), &cli.bin).is_file()
    {
        return Ok(version);
    }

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

    let executable = binary(&staging, &cli.bin);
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

fn run(mut command: Command, context: &str) -> Result<(), Failure> {
    let description = format!("{command:?}");
    let output = command.output().map_err(|error| Failure {
        log: format!("{context}: cannot run {description}: {error}"),
        brief: format!("{context}: {error}"),
    })?;
    if output.status.success() {
        return Ok(());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = format!("{stdout}{stderr}");
    let detail = detail.trim();
    let separator = if detail.is_empty() { "" } else { ": " };
    Err(Failure {
        log: format!(
            "{context}: {description} exited with {}{separator}{detail}",
            output.status
        ),
        brief: format!("{context}: {}{separator}{detail}", output.status),
    })
}
