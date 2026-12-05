//! Ссылка первого входа в `docker compose logs init`: когда у владельца нет ни пароля, ни
//! ключа доступа и когда сменился адрес, а вход есть только по ключам, привязанным к
//! прежнему. Логи читают root и группа docker, а они и так владеют хостом.

use std::io::{self, Write};

use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::{AioPaths, BootstrapEnv, BootstrapError, HUB_GID, HUB_UID, fsx};
use crate::{
    config::HubConfig,
    installation,
    owner_auth::{cli, recovery::DEFAULT_MINUTES},
};

/// Файл в `hub-data`: что запомнено с прошлого успешного запуска.
pub(super) const STATE_FILE: &str = "bootstrap-state.json";
const STATE_LIMIT: u64 = 4096;

#[derive(Serialize, Deserialize)]
struct State {
    last_origin: String,
}

/// Полная команда новой ссылки с хоста, где лежит `compose.yaml`.
pub fn recovery_command(paths: &AioPaths) -> String {
    format!(
        "docker compose exec hub canterlot-hub auth recovery-link --config {}",
        paths.hub_toml().display()
    )
}

pub(super) async fn announce(
    pool: &PgPool,
    env: &BootstrapEnv,
    paths: &AioPaths,
) -> Result<(), BootstrapError> {
    let failed = |detail: String| BootstrapError::failed("signin", detail);
    let io = |error: io::Error| BootstrapError::io("signin", &error);
    let owner = installation::check(pool, &paths.manifest())
        .await
        .map_err(|error| failed(error.to_string()))?
        .owner_id;
    let (password, passkeys): (bool, bool) = sqlx::query_as(
        "select exists(select 1 from owner_passwords where owner_id = $1),
                exists(select 1 from owner_passkeys where owner_id = $1)",
    )
    .bind(owner)
    .fetch_one(pool)
    .await
    .map_err(|error| BootstrapError::db("signin", &error))?;

    let origin = env.origin.origin().ascii_serialization();
    let state_path = paths.data.join(STATE_FILE);
    // Пишет в том и uid хаба: нечитаемое содержимое равно отсутствию памяти.
    let previous = fsx::read_short(&state_path, STATE_LIMIT)
        .map_err(io)?
        .and_then(|bytes| serde_json::from_slice::<State>(&bytes).ok())
        .map(|state| state.last_origin);
    let reason = if !password && !passkeys {
        Some("no_credential")
    } else if !password && previous.is_some_and(|previous| previous != origin) {
        Some("origin_changed")
    } else {
        None
    };
    if let Some(reason) = reason {
        let config =
            HubConfig::load(paths.hub_toml()).map_err(|error| failed(error.to_string()))?;
        let link = cli::recovery_link(pool, &config, owner, Some(DEFAULT_MINUTES), false)
            .await
            .map_err(failed)?;
        tracing::info!(
            kind = "auth_signin_link_issued",
            reason,
            minutes = DEFAULT_MINUTES,
            "sign-in link issued"
        );
        // Мимо журнала: строку ищут по началу и копируют из неё как есть.
        writeln!(
            io::stderr().lock(),
            "canterlot: sign-in link: {link} (valid {DEFAULT_MINUTES} minutes, single use); \
             for another one run: {}",
            recovery_command(paths)
        )
        .map_err(io)?;
    }

    // Адрес запоминается после ссылки: обрыв между ними повторит её, а не потеряет.
    let state = serde_json::to_string(&State {
        last_origin: origin,
    })
    .map_err(|error| failed(error.to_string()))?;
    fsx::write_if_changed(&state_path, format!("{state}\n").as_bytes(), 0o644).map_err(io)?;
    // Шаг `ownership` уже прошёл, а без root владельца не сменить (так идут только тесты).
    if fsx::running_as_root() {
        fsx::own_listed(&paths.data, &[STATE_FILE], HUB_UID, HUB_GID).map_err(io)?;
    }
    Ok(())
}
