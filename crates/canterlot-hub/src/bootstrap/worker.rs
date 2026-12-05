//! Воркер compose-установки: одна машина на месте `aio-worker` и её файлы в `worker-conf`.
//! Том пишет и uid воркера, поэтому файлы читаются без перехода по ссылкам и заменяются
//! переименованием. Владельца им отдаёт общий шаг `ownership`.

use std::{fs, io, path::PathBuf};

use sqlx::PgPool;
use uuid::Uuid;

use super::{AioPaths, BootstrapEnv, BootstrapError, Step, StepHooks, fsx};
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
///
/// Воркер может быть подключён с прежним токеном, а отказ по нему он считает окончательным.
/// Поэтому новые файлы ложатся в том до commit ротации: к моменту, когда прежний токен
/// перестаёт действовать, перезапущенный воркер находит годный.
pub(super) async fn deliver(
    pool: &PgPool,
    env: &BootstrapEnv,
    paths: &AioPaths,
    hooks: &dyn StepHooks,
) -> Result<(), BootstrapError> {
    let db = |error: sqlx::Error| BootstrapError::db("worker", &error);
    let io = |error: io::Error| BootstrapError::io("worker", &error);
    let installation = installation::check(pool, &paths.manifest())
        .await
        .map_err(|error| BootstrapError::failed("worker", error.to_string()))?;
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
            let current = fsx::read_short(&paths.worker_conf.join("token"), TOKEN_LIMIT)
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
                _ => {
                    let (rotation, token) =
                        match machines::begin_rotation_keep_revoked(pool, machine_id).await {
                            Ok(Some(rotation)) => rotation,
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
                        };
                    write_files(env, paths, &installation, machine_id, &token)?;
                    hooks.after(Step::TokenPublished);
                    rotation.commit().await.map_err(db)?;
                    tracing::warn!(
                        kind = "compose_worker_token_rotated",
                        machine_id = %machine_id,
                        "compose worker token was replaced: worker-conf held no current one"
                    );
                    token
                }
            };
            (machine_id, token)
        }
    };
    hooks.after(Step::WorkerCommitted);
    write_files(env, paths, &installation, machine_id, &token)
}

/// Файлы воркера в `worker-conf`. Токен читает только его uid, поэтому владелец задаётся до
/// того, как файл встанет на место; остальное доделывает шаг `ownership`.
fn write_files(
    env: &BootstrapEnv,
    paths: &AioPaths,
    installation: &Installation,
    machine_id: Uuid,
    token: &str,
) -> Result<(), BootstrapError> {
    let io = |error: io::Error| BootstrapError::io("worker", &error);
    let conf = &paths.worker_conf;
    // Без root владельца сменить нельзя: так идут только тесты, команда требует root.
    let owner = fsx::running_as_root().then_some((env.worker_uid, env.worker_gid));
    let ca = fs::read(paths.tls_dir().join("ca.crt")).map_err(io)?;
    fsx::write_if_changed(&conf.join("ca.pem"), &ca, 0o644).map_err(io)?;
    fsx::write_if_changed(
        &conf.join("worker.toml"),
        render_worker_toml(env, installation, machine_id, paths).as_bytes(),
        0o644,
    )
    .map_err(io)?;
    fsx::write_if_changed_as(&conf.join("token"), token.as_bytes(), 0o600, owner).map_err(io)
}

/// `worker.toml` целиком. Сервис `worker` монтирует `worker-conf` по тому же пути, что и
/// `init`; CLI ставит `canterlot-worker cli ensure` в `<prefix>/<name>/current`.
fn render_worker_toml(
    env: &BootstrapEnv,
    installation: &Installation,
    machine_id: Uuid,
    paths: &AioPaths,
) -> String {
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
         {opencode_models}\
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
        opencode_models = opencode_models(env),
        pi = cli("pi"),
    )
}

/// Выбор моделей OpenCode из `.env`. Незаданный ключ не пишется: действует умолчание воркера.
fn opencode_models(env: &BootstrapEnv) -> String {
    let text = |value: &String| toml::Value::String(value.clone());
    let texts = |values: &[String]| toml::Value::Array(values.iter().map(text).collect());
    let mut keys = Vec::new();
    if !env.opencode_providers.is_empty() {
        keys.push(("providers", texts(&env.opencode_providers)));
    }
    if !env.opencode_provider_models.is_empty() {
        // Таблица в одну строку: ключ провайдера с точкой берётся в кавычки сам.
        let filters = env
            .opencode_provider_models
            .iter()
            .map(|(provider, patterns)| (provider.clone(), texts(patterns)))
            .collect();
        keys.push(("provider_models", toml::Value::Table(filters)));
    }
    if let Some(model) = &env.opencode_default_model {
        keys.push(("default_model", text(model)));
    }
    keys.into_iter()
        .map(|(key, value)| format!("{key} = {value}\n"))
        .collect()
}
