use std::{
    fs::{self, File},
    io::{self, Write},
    path::Path,
};

use serde::Deserialize;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct Installation {
    pub installation_id: Uuid,
    pub restore_generation: Uuid,
    pub owner_id: Uuid,
}

#[derive(Debug, thiserror::Error)]
pub enum InstallationError {
    #[error("already_initialized")]
    AlreadyInitialized,
    #[error("manifest_missing")]
    ManifestMissing,
    #[error("manifest_mismatch")]
    ManifestMismatch,
    #[error("restore_in_progress")]
    RestoreInProgress,
    #[error("not_initialized")]
    NotInitialized,
    #[error("io_error")]
    Io(#[from] io::Error),
    #[error("db_error")]
    Db(#[from] sqlx::Error),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    pub(crate) installation_id: Uuid,
    pub(crate) restore_generation: Uuid,
    restore_in_progress: bool,
}

pub async fn init(pool: &PgPool, manifest: &Path) -> Result<Installation, InstallationError> {
    refuse_existing_manifest(manifest)?;
    let manifest = manifest.to_owned();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            sqlx::query("lock table installation in exclusive mode")
                .execute(&mut *conn)
                .await?;
            let initialized: bool = sqlx::query_scalar("select exists(select 1 from installation)")
                .fetch_one(&mut *conn)
                .await?;
            if initialized {
                return Err(InstallationError::AlreadyInitialized);
            }
            refuse_existing_manifest(&manifest)?;
            let installation = insert(conn).await?;
            write_manifest(&manifest, &installation)?;
            // При сбое commit манифест сохраняется: повторный init требует административной сверки.
            Ok(installation)
        })
    })
    .await
}

/// Установка и владелец в уже открытой транзакции с заблокированной таблицей.
async fn insert(conn: &mut PgConnection) -> Result<Installation, InstallationError> {
    let installation = Installation {
        installation_id: Uuid::now_v7(),
        restore_generation: Uuid::now_v7(),
        owner_id: Uuid::now_v7(),
    };
    sqlx::query("insert into owners (id) values ($1)")
        .bind(installation.owner_id)
        .execute(&mut *conn)
        .await?;
    crate::presets::seed_in_tx(&mut *conn, installation.owner_id)
        .await
        .map_err(|error| match error {
            crate::presets::PresetError::Db(error) => InstallationError::Db(error),
            _ => InstallationError::Db(sqlx::Error::Protocol("preset seed failed".into())),
        })?;
    sqlx::query(
        "insert into installation (installation_id, restore_generation, owner_id) values ($1, $2, $3)",
    )
    .bind(installation.installation_id)
    .bind(installation.restore_generation)
    .bind(installation.owner_id)
    .execute(&mut *conn)
    .await?;
    Ok(installation)
}

/// Установка для `bootstrap`: до commit манифест лежит под временным именем `pending`.
/// На место его ставит [`publish_manifest`] после commit, поэтому сбой commit не оставляет
/// манифест без строки в базе, а обрыв после commit восстанавливается переименованием.
pub(crate) async fn init_pending(
    pool: &PgPool,
    pending: &Path,
) -> Result<Installation, InstallationError> {
    let pending = pending.to_owned();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            sqlx::query("lock table installation in exclusive mode")
                .execute(&mut *conn)
                .await?;
            let initialized: bool = sqlx::query_scalar("select exists(select 1 from installation)")
                .fetch_one(&mut *conn)
                .await?;
            if initialized {
                return Err(InstallationError::AlreadyInitialized);
            }
            // Остаток незафиксированной попытки убирается только под блокировкой и при
            // пустой таблице: иначе это может быть единственный манифест.
            match fs::remove_file(&pending) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
                _ => {}
            }
            let installation = insert(conn).await?;
            write_manifest(&pending, &installation)?;
            Ok(installation)
        })
    })
    .await
}

pub(crate) fn publish_manifest(pending: &Path, manifest: &Path) -> Result<(), InstallationError> {
    refuse_existing_manifest(manifest)?;
    fs::rename(pending, manifest)?;
    if let Some(parent) = manifest.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

pub async fn check(pool: &PgPool, manifest: &Path) -> Result<Installation, InstallationError> {
    let manifest = read_manifest(manifest)?;
    let installation: Installation =
        sqlx::query_as("select installation_id, restore_generation, owner_id from installation")
            .fetch_optional(pool)
            .await?
            .ok_or(InstallationError::NotInitialized)?;
    if installation.installation_id != manifest.installation_id
        || installation.restore_generation != manifest.restore_generation
    {
        return Err(InstallationError::ManifestMismatch);
    }
    Ok(installation)
}

pub fn check_manifest(manifest: &Path) -> Result<(), InstallationError> {
    read_manifest(manifest).map(|_| ())
}

pub(crate) fn read_manifest(manifest: &Path) -> Result<Manifest, InstallationError> {
    let text = fs::read_to_string(manifest).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            InstallationError::ManifestMissing
        } else {
            InstallationError::Io(error)
        }
    })?;
    let manifest: Manifest =
        toml::from_str(&text).map_err(|_| InstallationError::ManifestMismatch)?;
    if manifest.restore_in_progress {
        return Err(InstallationError::RestoreInProgress);
    }
    Ok(manifest)
}

fn refuse_existing_manifest(path: &Path) -> Result<(), InstallationError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(InstallationError::AlreadyInitialized),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn write_manifest(path: &Path, installation: &Installation) -> Result<(), InstallationError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let directory = File::open(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    write!(
        temporary,
        "installation_id = \"{}\"\nrestore_generation = \"{}\"\nrestore_in_progress = false\n",
        installation.installation_id, installation.restore_generation
    )?;
    temporary.as_file().sync_all()?;
    temporary.persist_noclobber(path).map_err(|error| {
        if error.error.kind() == io::ErrorKind::AlreadyExists {
            InstallationError::AlreadyInitialized
        } else {
            InstallationError::Io(error.error)
        }
    })?;
    directory.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Чужой подготовленный манифест не удаляется: он может быть единственным.
    #[tokio::test]
    async fn init_pending_keeps_the_staged_manifest_of_an_initialized_database() {
        let pool = crate::testkit::db().await;
        let dir = tempfile::tempdir().unwrap();
        let pending = dir.path().join("installation.toml.pending");
        init_pending(&pool, &pending).await.unwrap();
        let staged = fs::read(&pending).unwrap();
        assert!(matches!(
            init_pending(&pool, &pending).await,
            Err(InstallationError::AlreadyInitialized)
        ));
        assert_eq!(fs::read(&pending).unwrap(), staged);
    }
}
