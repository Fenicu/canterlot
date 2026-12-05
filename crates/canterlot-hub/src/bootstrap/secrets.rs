//! `bootstrap secrets`: пароль PostgreSQL и секрет прокси, до старта базы.

use std::{fs, io, path::Path};

use super::{AioPaths, BootstrapError, BrokenReason, HUB_GID, HUB_UID, fsx};

pub fn create_secrets(paths: &AioPaths) -> Result<(), BootstrapError> {
    let io = |error: io::Error| BootstrapError::io("secrets", &error);
    fsx::ensure_dir(&paths.pg_secret, 0o755).map_err(io)?;
    fsx::ensure_dir(&paths.proxy_secret, 0o755).map_err(io)?;

    let password = paths.pg_password_file();
    if !filled(&password).map_err(io)? {
        // Новый пароль к существующему кластеру не подошёл бы, а старый уже не узнать.
        if holds_cluster(&paths.pg_data, 3).map_err(io)? {
            return Err(BootstrapError::Broken {
                step: "secrets",
                reason: BrokenReason::SecretMissing("pg"),
            });
        }
        write_secret(&password, 24).map_err(io)?;
    }
    let proxy = paths.proxy_secret_file();
    if !filled(&proxy).map_err(io)? {
        write_secret(&proxy, 32).map_err(io)?;
    }
    fsx::ensure_mode(&password, 0o400).map_err(io)?;
    fsx::ensure_mode(&proxy, 0o400).map_err(io)?;
    // Пароль читает entrypoint PostgreSQL от root, секрет прокси — Caddy от root и хаб.
    fsx::own(&password, 0, 0).map_err(io)?;
    fsx::own(&proxy, HUB_UID, HUB_GID).map_err(io)
}

fn filled(path: &Path) -> io::Result<bool> {
    match fs::metadata(path) {
        Ok(meta) => Ok(meta.len() > 0),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// `PG_VERSION` в томе или ниже: образ PostgreSQL 18 кладёт кластер в `18/docker`.
fn holds_cluster(dir: &Path, depth: u8) -> io::Result<bool> {
    if fsx::exists(&dir.join("PG_VERSION"))? {
        return Ok(true);
    }
    if depth == 0 {
        return Ok(false);
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() && holds_cluster(&entry.path(), depth - 1)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn write_secret(path: &Path, bytes: usize) -> io::Result<()> {
    let mut random = vec![0; bytes];
    getrandom::fill(&mut random).map_err(|_| io::Error::other("random source failed"))?;
    let hex: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    fsx::write_atomic(path, hex.as_bytes(), 0o400)
}
