//! Классификация установки по трём свидетельствам: `hub-etc`, база и `hub-data`.
//! Ничего не пишет: по частично потерянным томам новая личность не создаётся.

use std::{io, path::Path};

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
    /// Ключ УЦ не от этого сертификата.
    CaMismatch,
    CaExpired,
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
            Self::CaMismatch => "ca_mismatch",
            Self::CaExpired => "ca_expired",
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
            Self::CaMismatch => "the CA key in volume hub-etc does not match the CA certificate",
            Self::CaExpired => "the installation CA in volume hub-etc has expired",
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

struct Database {
    row: Option<Identity>,
    owners: bool,
    machines: bool,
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

async fn database(pool: &PgPool) -> Result<Database, sqlx::Error> {
    let present = |table: &'static str| {
        sqlx::query_scalar::<_, bool>("select to_regclass($1) is not null")
            .bind(table)
            .fetch_one(pool)
    };
    let row: Option<(Uuid, Uuid)> = if present("installation").await? {
        sqlx::query_as("select installation_id, restore_generation from installation")
            .fetch_optional(pool)
            .await?
    } else {
        None
    };
    let owners: bool = present("owners").await?
        && sqlx::query_scalar("select exists(select 1 from owners)")
            .fetch_one(pool)
            .await?;
    let machines: bool = present("machines").await?
        && sqlx::query_scalar("select exists(select 1 from machines)")
            .fetch_one(pool)
            .await?;
    Ok(Database {
        row: row.map(|(installation_id, restore_generation)| Identity {
            installation_id,
            restore_generation,
        }),
        owners,
        machines,
    })
}

/// Есть ли в базе зафиксированная установка.
pub(super) async fn installed(pool: &PgPool) -> Result<bool, BootstrapError> {
    Ok(database(pool)
        .await
        .map_err(|error| BootstrapError::db("classify", &error))?
        .row
        .is_some())
}

fn same(a: &Identity, b: &Identity) -> bool {
    a.installation_id == b.installation_id && a.restore_generation == b.restore_generation
}

pub async fn classify(pool: &PgPool, paths: &AioPaths) -> Result<InstallState, BootstrapError> {
    let database = database(pool)
        .await
        .map_err(|error| BootstrapError::db("classify", &error))?;
    classify_files(database, paths).map_err(|error| BootstrapError::io("classify", &error))
}

/// Что лежит в `hub-etc/hub/tls`.
struct CaFiles {
    cert: bool,
    key: bool,
}

impl CaFiles {
    fn both(&self) -> bool {
        self.cert && self.key
    }
}

/// Пара УЦ на месте должна быть парой и не быть просроченной.
fn check_ca(paths: &AioPaths) -> io::Result<Option<BrokenReason>> {
    let read = |name: &str| std::fs::read_to_string(paths.tls_dir().join(name));
    Ok(
        match canterlot_pki::Ca::from_pem(read("ca.crt")?, read("ca.key")?) {
            Err(_) => Some(BrokenReason::CaMismatch),
            Ok(ca) if ca.is_expired() => Some(BrokenReason::CaExpired),
            Ok(_) => None,
        },
    )
}

fn classify_files(database: Database, paths: &AioPaths) -> io::Result<InstallState> {
    use InstallState::Broken;

    let ca = CaFiles {
        cert: fsx::exists(&paths.tls_dir().join("ca.crt"))?,
        key: fsx::exists(&paths.tls_dir().join("ca.key"))?,
    };
    if ca.both()
        && let Some(reason) = check_ca(paths)?
    {
        return Ok(Broken(reason));
    }
    let published = match manifest(&paths.manifest()) {
        Ok(found) => found,
        Err(reason) => return Ok(Broken(reason)),
    };
    if fsx::exists(&paths.pending_marker())? {
        interrupted(database, published, &ca, paths)
    } else {
        settled(database, published, &ca, paths)
    }
}

fn data_identity(paths: &AioPaths) -> io::Result<Option<String>> {
    Ok(fsx::read_plain(&paths.data_identity())?.map(|text| text.trim().to_owned()))
}

/// Без пометки: либо всё на месте, либо все хранилища пусты.
fn settled(
    database: Database,
    published: Option<Identity>,
    ca: &CaFiles,
    paths: &AioPaths,
) -> io::Result<InstallState> {
    use BrokenReason as Why;
    use InstallState::{Broken, Consistent, Fresh};

    Ok(match (database.row, published) {
        (Some(_), None) => Broken(Why::DbWithoutManifest),
        (None, Some(_)) => Broken(Why::ManifestWithoutDb),
        // Новая личность заводится только при доказанной пустоте всех хранилищ.
        (None, None)
            if database.owners
                || database.machines
                || ca.cert
                || ca.key
                || fsx::exists(&paths.pending_manifest())?
                || fsx::holds_files(&paths.data)? =>
        {
            Broken(Why::DataWithoutIdentity)
        }
        (None, None) => Fresh,
        (Some(row), Some(found)) => match data_identity(paths)? {
            _ if !same(&found, &row) => Broken(Why::IdentityMismatch),
            None => Broken(Why::DataMissing),
            Some(id) if id != row.installation_id.to_string() => Broken(Why::IdentityMismatch),
            Some(_) if !ca.both() => Broken(Why::CaMissing),
            Some(_) => Consistent,
        },
    })
}

/// С пометкой допустимы только состояния, достижимые при обрыве первой установки. Порядок
/// записи: пометка, ключ УЦ, сертификат УЦ, подготовленный манифест, commit, манифест,
/// `installation-id`, снятие пометки.
fn interrupted(
    database: Database,
    published: Option<Identity>,
    ca: &CaFiles,
    paths: &AioPaths,
) -> io::Result<InstallState> {
    use BrokenReason as Why;
    use InstallState::{Broken, InterruptedFresh};

    let staged = match manifest(&paths.pending_manifest()) {
        Ok(found) => found,
        Err(reason) => return Ok(Broken(reason)),
    };
    let identity = data_identity(paths)?;
    let Some(row) = database.row else {
        return Ok(if published.is_some() {
            Broken(Why::ManifestWithoutDb)
        } else if database.owners || database.machines || fsx::holds_files(&paths.data)? {
            Broken(Why::DataWithoutIdentity)
        } else if (ca.cert && !ca.key) || (staged.is_some() && !ca.both()) {
            Broken(Why::CaMissing)
        } else {
            InterruptedFresh
        });
    };
    // `installation-id` пишется после того, как манифест встал на место.
    let early_identity = published.is_none() && identity.is_some();
    let Some(found) = published.or(staged) else {
        return Ok(Broken(Why::DbWithoutManifest));
    };
    let foreign_identity = identity.is_some_and(|id| id != row.installation_id.to_string());
    Ok(
        // Машина воркера заводится после снятия пометки.
        if !same(&found, &row) || early_identity || foreign_identity || database.machines {
            Broken(Why::IdentityMismatch)
        } else if !ca.both() {
            Broken(Why::CaMissing)
        } else {
            InterruptedFresh
        },
    )
}
