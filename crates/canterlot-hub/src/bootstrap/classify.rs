//! Классификация установки по трём свидетельствам: `hub-etc`, база и `hub-data`.
//! Ничего не пишет: по частично потерянным томам новая личность не создаётся.

use std::{fs, io, path::Path};

use sqlx::PgPool;
use uuid::Uuid;

use super::{AioPaths, BootstrapError, fsx};
use crate::installation::{self, InstallationError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallState {
    Fresh,
    Consistent,
    /// Первая установка оборвалась и может быть продолжена.
    InterruptedFresh,
    Broken(BrokenReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokenReason {
    DbWithoutManifest,
    ManifestWithoutDb,
    IdentityMismatch,
    RestorePending,
    CaMissing,
    /// Имя секрета: `pg` или `proxy`.
    SecretMissing(&'static str),
    DataMissing,
    DataWithoutIdentity,
}

impl BrokenReason {
    pub fn code(&self) -> &'static str {
        match self {
            Self::DbWithoutManifest => "db_without_manifest",
            Self::ManifestWithoutDb => "manifest_without_db",
            Self::IdentityMismatch => "identity_mismatch",
            Self::RestorePending => "restore_pending",
            Self::CaMissing => "ca_missing",
            Self::SecretMissing("pg") => "secret_missing_pg",
            Self::SecretMissing(_) => "secret_missing_proxy",
            Self::DataMissing => "data_missing",
            Self::DataWithoutIdentity => "data_without_identity",
        }
    }

    /// Чего не хватает, словами и с именем тома.
    pub fn hint(&self) -> &'static str {
        match self {
            Self::DbWithoutManifest => {
                "the database holds an installation but volume hub-etc has no manifest"
            }
            Self::ManifestWithoutDb => {
                "volume hub-etc holds a manifest but the database (volume postgres) has no installation"
            }
            Self::IdentityMismatch => {
                "volumes hub-etc, hub-data and postgres belong to different installations or restore generations"
            }
            Self::RestorePending => "the manifest says a restore is not finished",
            Self::CaMissing => "volume hub-etc lost the installation CA",
            Self::SecretMissing("pg") => {
                "volume pg-secret lost the password of the existing PostgreSQL cluster"
            }
            Self::SecretMissing(_) => "volume proxy-secret has no proxy secret",
            Self::DataMissing => "volume hub-data is empty or lost",
            Self::DataWithoutIdentity => {
                "volumes hold data of an installation but neither the database nor a manifest does"
            }
        }
    }
}

struct Identity {
    installation_id: Uuid,
    restore_generation: Uuid,
}

/// Манифест по пути: `Ok(None)` — файла нет.
fn manifest(path: &Path) -> Result<Option<Identity>, BrokenReason> {
    match installation::read_manifest(path) {
        Ok(found) => Ok(Some(Identity {
            installation_id: found.installation_id,
            restore_generation: found.restore_generation,
        })),
        Err(InstallationError::ManifestMissing) => Ok(None),
        Err(InstallationError::RestoreInProgress) => Err(BrokenReason::RestorePending),
        Err(_) => Err(BrokenReason::IdentityMismatch),
    }
}

async fn database(pool: &PgPool) -> Result<Option<Identity>, sqlx::Error> {
    let exists: bool = sqlx::query_scalar("select to_regclass('installation') is not null")
        .fetch_one(pool)
        .await?;
    if !exists {
        return Ok(None);
    }
    let row: Option<(Uuid, Uuid)> =
        sqlx::query_as("select installation_id, restore_generation from installation")
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(installation_id, restore_generation)| Identity {
        installation_id,
        restore_generation,
    }))
}

fn same(a: &Identity, b: &Identity) -> bool {
    a.installation_id == b.installation_id && a.restore_generation == b.restore_generation
}

pub async fn classify(pool: &PgPool, paths: &AioPaths) -> Result<InstallState, BootstrapError> {
    let row = database(pool)
        .await
        .map_err(|error| BootstrapError::db("classify", &error))?;
    let io = |error: io::Error| BootstrapError::io("classify", &error);
    classify_files(row, paths).map_err(io)
}

fn classify_files(row: Option<Identity>, paths: &AioPaths) -> io::Result<InstallState> {
    use BrokenReason as Why;
    use InstallState::{Broken, Consistent, Fresh, InterruptedFresh};

    let interrupted = fsx::exists(&paths.pending_marker())?;
    let published = match manifest(&paths.manifest()) {
        Ok(found) => found,
        Err(reason) => return Ok(Broken(reason)),
    };
    let ca = fsx::exists(&paths.tls_dir().join("ca.crt"))?
        && fsx::exists(&paths.tls_dir().join("ca.key"))?;
    let data_identity = match fs::read_to_string(paths.data_identity()) {
        Ok(text) => Some(text.trim().to_owned()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let data_matches = |row: &Identity| {
        data_identity
            .as_deref()
            .is_none_or(|id| id == row.installation_id.to_string())
    };

    if interrupted {
        // Обрыв первой установки: манифест становится на место только после commit,
        // а пишется под временным именем до него.
        return Ok(match (row, published) {
            (None, None) => InterruptedFresh,
            (None, Some(_)) => Broken(Why::ManifestWithoutDb),
            (Some(row), published) => {
                let found = match published {
                    Some(found) => Some(found),
                    None => match manifest(&paths.pending_manifest()) {
                        Ok(found) => found,
                        Err(reason) => return Ok(Broken(reason)),
                    },
                };
                match found {
                    None => Broken(Why::DbWithoutManifest),
                    Some(found) if !same(&found, &row) || !data_matches(&row) => {
                        Broken(Why::IdentityMismatch)
                    }
                    Some(_) if !ca => Broken(Why::CaMissing),
                    Some(_) => InterruptedFresh,
                }
            }
        });
    }
    Ok(match (row, published) {
        (Some(_), None) => Broken(Why::DbWithoutManifest),
        (None, Some(_)) => Broken(Why::ManifestWithoutDb),
        (None, None) if ca || fsx::holds_files(&paths.data)? => Broken(Why::DataWithoutIdentity),
        (None, None) => Fresh,
        (Some(row), Some(found)) if !same(&found, &row) || !data_matches(&row) => {
            Broken(Why::IdentityMismatch)
        }
        (Some(_), Some(_)) if data_identity.is_none() => Broken(Why::DataMissing),
        (Some(_), Some(_)) if !ca => Broken(Why::CaMissing),
        (Some(_), Some(_)) => Consistent,
    })
}
