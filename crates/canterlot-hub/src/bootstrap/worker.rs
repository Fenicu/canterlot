//! Воркер compose-установки: одна машина на месте `aio-worker` и её файлы в `worker-conf`.
//! Том пишет и uid воркера, поэтому файлы читаются без перехода по ссылкам и заменяются
//! переименованием. Владельца им отдаёт общий шаг `ownership`.

use std::{fs, io, path::PathBuf};

use sqlx::PgPool;
use uuid::Uuid;

use super::{AioPaths, BootstrapError, Step, StepHooks, fsx};
use crate::{
    installation::{self, Installation},
    machines::{self, RotateTokenError, SLOT_AIO_WORKER},
};

/// Имя машины в PWA при первом создании.
const MACHINE_NAME: &str = "compose";
/// Сервис `hub` в сети `core`; это имя есть в сертификате хаба.
const HUB_URL: &str = "https://hub:7443";
/// Домашний каталог пользователя воркера в образе, том `worker-home`.
const WORKER_HOME: &str = "/home/canterlot";
/// Токен — 43 знака; всё заметно длиннее токеном не является.
const TOKEN_LIMIT: u64 = 256;

/// Машина создаётся один раз. Если в томе нет действующего токена этой машины (обрыв после
/// commit, потерянный том), токен меняется; отозванная машина остаётся без файлов.
pub(super) async fn deliver(
    pool: &PgPool,
    paths: &AioPaths,
    hooks: &dyn StepHooks,
) -> Result<(), BootstrapError> {
    let db = |error: sqlx::Error| BootstrapError::db("worker", &error);
    let io = |error: io::Error| BootstrapError::io("worker", &error);
    let installation = installation::check(pool, &paths.manifest())
        .await
        .map_err(|error| BootstrapError::failed("worker", error.to_string()))?;
    let token_path = paths.worker_conf.join("token");
    let found = machines::find_slot(pool, installation.owner_id, SLOT_AIO_WORKER)
        .await
        .map_err(db)?;
    let (machine_id, token) = match found {
        None => {
            let machine =
                machines::add_with_slot(pool, installation.owner_id, MACHINE_NAME, SLOT_AIO_WORKER)
                    .await
                    .map_err(db)?;
            (machine.machine_id, machine.token)
        }
        Some(machine_id) => {
            let current = fsx::read_short(&token_path, TOKEN_LIMIT)
                .map_err(io)?
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .map(|text| text.trim().to_owned());
            let token = match current {
                Some(token)
                    if machines::token_is_current(pool, machine_id, &token)
                        .await
                        .map_err(db)? =>
                {
                    token
                }
                _ => match machines::rotate_token_keep_revoked(pool, machine_id).await {
                    Ok(Some(token)) => token,
                    Ok(None) => {
                        return Err(BootstrapError::failed("worker", "machine_not_found"));
                    }
                    Err(RotateTokenError::MachineRevoked) => {
                        tracing::warn!(
                            kind = "compose_worker_revoked",
                            machine_id = %machine_id,
                            "compose worker is revoked"
                        );
                        return Ok(());
                    }
                    Err(RotateTokenError::Database(error)) => return Err(db(error)),
                },
            };
            (machine_id, token)
        }
    };
    hooks.after(Step::WorkerCommitted);

    let conf = &paths.worker_conf;
    let ca = fs::read(paths.tls_dir().join("ca.crt")).map_err(io)?;
    fsx::write_if_changed(&conf.join("ca.pem"), &ca, 0o644).map_err(io)?;
    fsx::write_if_changed(&token_path, token.as_bytes(), 0o600).map_err(io)?;
    fsx::write_if_changed(
        &conf.join("worker.toml"),
        render_worker_toml(&installation, machine_id, paths).as_bytes(),
        0o644,
    )
    .map_err(io)
}

/// `worker.toml` целиком. Сервис `worker` монтирует `worker-conf` по тому же пути, что и
/// `init`; CLI ставит `canterlot-worker cli ensure` в `<prefix>/<name>/current`.
fn render_worker_toml(installation: &Installation, machine_id: Uuid, paths: &AioPaths) -> String {
    let text = |value: &str| toml::Value::String(value.to_owned()).to_string();
    let path = |value: PathBuf| text(&value.to_string_lossy());
    let cli = |name: &str| {
        text(&format!(
            "{WORKER_HOME}/.local/share/canterlot-cli/{name}/current/node_modules/.bin/{name}"
        ))
    };
    format!(
        "# Файл пересоздаётся при каждом запуске `canterlot-hub bootstrap`: правки руками\n\
         # пропадут.\n\
         hub_url = {hub}\n\
         ca_cert = {ca}\n\
         token_file = {token}\n\
         machine_id = \"{machine_id}\"\n\
         installation_id = \"{installation_id}\"\n\
         restore_generation = \"{restore_generation}\"\n\
         data_dir = {data_dir}\n\
         \n\
         [container]\n\
         enabled = true\n\
         \n\
         [execution]\n\
         allowed_workdir_roots = [\"/workspace\"]\n\
         \n\
         [claude_code]\n\
         executable = {claude}\n\
         \n\
         [codex]\n\
         executable = {codex}\n\
         \n\
         [opencode]\n\
         executable = {opencode}\n\
         \n\
         [pi]\n\
         executable = {pi}\n",
        hub = text(HUB_URL),
        ca = path(paths.worker_conf.join("ca.pem")),
        token = path(paths.worker_conf.join("token")),
        installation_id = installation.installation_id,
        restore_generation = installation.restore_generation,
        data_dir = text(&format!("{WORKER_HOME}/.local/state/canterlot-worker")),
        claude = cli("claude"),
        codex = cli("codex"),
        opencode = cli("opencode"),
        pi = cli("pi"),
    )
}
