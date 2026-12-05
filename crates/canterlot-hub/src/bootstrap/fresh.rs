//! Первая установка: пометка, строка установки и владелец одной транзакцией, манифест
//! после commit, пометка снимается последней.

use std::{fs, io};

use sqlx::PgPool;

use super::{AioPaths, BootstrapError, Step, StepHooks, fsx};
use crate::installation::{self, Installation, InstallationError};

pub fn mark(paths: &AioPaths) -> io::Result<()> {
    fsx::write_if_changed(
        &paths.pending_marker(),
        b"first install in progress\n",
        0o644,
    )
}

/// Продолжается с любого места: строки может ещё не быть, манифест может ждать
/// переименования.
pub async fn install(
    pool: &PgPool,
    paths: &AioPaths,
    hooks: &dyn StepHooks,
) -> Result<(), BootstrapError> {
    let failed = |error: InstallationError| match error {
        InstallationError::Db(error) => BootstrapError::db("install", &error),
        InstallationError::Io(error) => BootstrapError::io("install", &error),
        other => BootstrapError::failed("install", other.to_string()),
    };
    let io = |error: io::Error| BootstrapError::io("install", &error);
    let existing: bool = sqlx::query_scalar("select exists(select 1 from installation)")
        .fetch_one(pool)
        .await
        .map_err(|error| BootstrapError::db("install", &error))?;
    if !existing {
        installation::init_pending(pool, &paths.pending_manifest())
            .await
            .map_err(failed)?;
        hooks.after(Step::InstallCommitted);
    }
    if !fsx::exists(&paths.manifest()).map_err(io)? {
        installation::publish_manifest(&paths.pending_manifest(), &paths.manifest())
            .map_err(failed)?;
    }
    let installation: Installation = installation::check(pool, &paths.manifest())
        .await
        .map_err(failed)?;
    fsx::write_if_changed(
        &paths.data_identity(),
        format!("{}\n", installation.installation_id).as_bytes(),
        0o644,
    )
    .map_err(io)?;
    fs::remove_file(paths.pending_marker()).map_err(io)
}
