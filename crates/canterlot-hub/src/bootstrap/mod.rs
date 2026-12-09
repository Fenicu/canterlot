//! Первичная настройка и ежезапускная сверка all-in-one установки в compose
//! (`canterlot-hub bootstrap`). Выполняется одноразовым контейнером `init` от root,
//! каждый шаг идемпотентен. Манифест никогда не восстанавливается из базы
//! (docs/design/recovery.md, R1).

use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

use sqlx::{Connection, PgPool, migrate::Migrator};
use tokio::time::{Instant, sleep_until, timeout};

mod backup;
mod classify;
mod config;
mod fresh;
mod fsx;
mod secrets;
mod signin;
mod worker;

pub use backup::{PgTools, open_attempt, record_start};
pub use classify::{BrokenReason, InstallState, classify};
pub use config::{BootstrapEnv, HostPort, TlsMode, caddy_upstream_ip, render_hub_toml};
pub use secrets::create_secrets;
pub use signin::recovery_command;

/// Пользователь, от которого образ хаба выполняет `serve`.
pub const HUB_UID: u32 = 980;
pub const HUB_GID: u32 = 980;

/// Код выхода `bootstrap run`, когда сбой случился до шага миграций и открытой попытки
/// обновления нет: прежние compose-файлы вернуть безопасно (docs/deploy/compose.md).
pub const EXIT_PRE_MIGRATION: i32 = 3;

/// Где в контейнере лежат тома. Все пути — поля, чтобы тесты работали во временном каталоге.
#[derive(Debug, Clone)]
pub struct AioPaths {
    pub etc: PathBuf,
    pub data: PathBuf,
    pub backups: PathBuf,
    pub worker_conf: PathBuf,
    /// Том `pg-secret`: пароль PostgreSQL в файле `password`.
    pub pg_secret: PathBuf,
    /// Том `proxy-secret`: секрет прокси в файле `secret`.
    pub proxy_secret: PathBuf,
    /// Том PostgreSQL, только на чтение: по нему видно, есть ли уже кластер.
    pub pg_data: PathBuf,
}

impl Default for AioPaths {
    fn default() -> Self {
        Self {
            etc: "/etc/canterlot".into(),
            data: "/var/lib/canterlot/hub".into(),
            backups: "/var/lib/canterlot/backups".into(),
            worker_conf: "/worker-conf".into(),
            pg_secret: "/run/secrets/pg".into(),
            proxy_secret: "/run/secrets/proxy".into(),
            pg_data: "/var/lib/postgresql".into(),
        }
    }
}

impl AioPaths {
    /// Тома каталогами внутри `root`: для проверки команды вне контейнера.
    pub fn under(root: &Path) -> Self {
        Self {
            etc: root.join("etc"),
            data: root.join("data"),
            backups: root.join("backups"),
            worker_conf: root.join("worker-conf"),
            pg_secret: root.join("pg-secret"),
            proxy_secret: root.join("proxy-secret"),
            pg_data: root.join("pg-data"),
        }
    }
    pub fn hub_dir(&self) -> PathBuf {
        self.etc.join("hub")
    }
    pub fn hub_toml(&self) -> PathBuf {
        self.hub_dir().join("hub.toml")
    }
    pub fn database_url_file(&self) -> PathBuf {
        self.hub_dir().join("db.url")
    }
    pub fn tls_dir(&self) -> PathBuf {
        self.hub_dir().join("tls")
    }
    pub fn manifest(&self) -> PathBuf {
        self.etc.join("manifest/installation.toml")
    }
    /// Манифест, записанный до commit и ещё не вставший на место.
    pub fn pending_manifest(&self) -> PathBuf {
        self.etc.join("manifest/installation.toml.pending")
    }
    /// Пометка незаконченной первой установки.
    pub fn pending_marker(&self) -> PathBuf {
        self.etc.join("bootstrap.pending")
    }
    /// `installation_id` внутри `hub-data`: по нему видно потерю этого тома.
    pub fn data_identity(&self) -> PathBuf {
        self.data.join("installation-id")
    }
    /// Версия схемы, на которой хаб последний раз стартовал. Пишет `serve`, читает
    /// следующий `bootstrap`: у хаба нет доступа к тому `backups`.
    pub fn started_marker(&self) -> PathBuf {
        self.data.join("started-schema")
    }
    /// Копия `backups/attempt.json` в `hub-etc`, который пишет только root: потеря тома
    /// `backups` между повторами обновления не должна стирать память о начатой попытке.
    pub fn attempt_copy(&self) -> PathBuf {
        self.etc.join("update-attempt.json")
    }
    pub fn pg_password_file(&self) -> PathBuf {
        self.pg_secret.join("password")
    }
    pub fn proxy_secret_file(&self) -> PathBuf {
        self.proxy_secret.join("secret")
    }
}

/// Граница, после которой тест может уронить прогон.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Database,
    Classify,
    Marker,
    /// Ключ УЦ записан, сертификата ещё нет.
    CaKey,
    Ca,
    /// Ключ хаба записан, сертификата ещё нет.
    HubKey,
    HubCert,
    Config,
    Backup,
    Migrations,
    /// Транзакция установки зафиксирована, манифест ещё не переименован.
    InstallCommitted,
    Install,
    /// Новый токен действующей машины уже в томе, ротация ещё не зафиксирована.
    TokenPublished,
    /// Машина compose-воркера или новый токен зафиксированы. У новой машины файлы ещё не
    /// записаны.
    WorkerCommitted,
    Worker,
    Ownership,
    Signin,
}

pub trait StepHooks: Sync {
    fn after(&self, step: Step);
}

pub struct NoHooks;

impl StepHooks for NoHooks {
    fn after(&self, _step: Step) {}
}

#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    #[error("bootstrap failed at environment: invalid {0}")]
    Env(&'static str),
    #[error("bootstrap failed at {step}: {}: {}; see docs/deploy/compose.md#restore", .reason.code(), .reason.hint())]
    Broken {
        step: &'static str,
        reason: BrokenReason,
    },
    /// Отказ, из которого выводит только восстановление из дампа.
    #[error("bootstrap failed at {step}: {reason}; see docs/deploy/compose.md#restore")]
    Restore { step: &'static str, reason: String },
    #[error("bootstrap failed at database: db_unreachable")]
    DbUnreachable,
    /// К базе подключён кто-то ещё, обычно старый хаб: дамп и миграции под пишущим
    /// клиентом запрещены. Отказ до миграций: код выхода — [`EXIT_PRE_MIGRATION`].
    #[error("hub_still_running: {0}")]
    HubStillRunning(String),
    #[error("bootstrap failed at {step}: {detail}")]
    Failed { step: &'static str, detail: String },
}

impl BootstrapError {
    fn failed(step: &'static str, detail: impl Into<String>) -> Self {
        Self::Failed {
            step,
            detail: detail.into(),
        }
    }

    /// Сбой случился на шаге миграций или после него: база могла уйти вперёд, и прежние
    /// compose-файлы ей уже не пара.
    pub fn reached_migrations(&self) -> bool {
        const AFTER: [&str; 5] = ["migrations", "install", "worker", "ownership", "signin"];
        match self {
            Self::Broken { step, .. } | Self::Restore { step, .. } | Self::Failed { step, .. } => {
                AFTER.contains(step)
            }
            // Оба отказа случаются до первого шага.
            Self::Env(_) | Self::DbUnreachable | Self::HubStillRunning(_) => false,
        }
    }

    /// Только SQLSTATE и класс: текст драйвера может нести значения строк.
    fn db(step: &'static str, error: &sqlx::Error) -> Self {
        let info = crate::dberr::describe(error);
        Self::failed(
            step,
            format!(
                "db_error class={} sqlstate={}",
                info.class,
                info.sqlstate.as_deref().unwrap_or("none")
            ),
        )
    }

    fn io(step: &'static str, error: &io::Error) -> Self {
        Self::failed(step, format!("io_error: {error}"))
    }
}

/// Код выхода `bootstrap run`. Отдельный [`EXIT_PRE_MIGRATION`] зовёт обновлялку вернуть
/// прежние файлы: так можно только после сбоя до миграций и без открытой попытки
/// обновления. Любой другой сбой остаётся кодом 1.
pub fn exit_code(err: &BootstrapError, reached_migrations: bool, open_attempt: bool) -> i32 {
    if reached_migrations || err.reached_migrations() || open_attempt {
        1
    } else {
        EXIT_PRE_MIGRATION
    }
}

/// Ключ advisory-блокировки: один `bootstrap run` на базу. Табличная блокировка
/// `installation` не годится: до миграций таблицы нет.
const BOOTSTRAP_LOCK: i64 = 0x0063_616e_626f_6f74;

/// `bootstrap run`: шаги по порядку, каждый идемпотентен.
pub async fn run_steps(
    env: &BootstrapEnv,
    paths: &AioPaths,
    hooks: &dyn StepHooks,
) -> Result<(), BootstrapError> {
    run_steps_with(env, paths, hooks, &crate::db::MIGRATOR).await
}

/// [`run_steps`] с другим набором миграций: тесты изображают им обновление выпуска.
pub async fn run_steps_with(
    env: &BootstrapEnv,
    paths: &AioPaths,
    hooks: &dyn StepHooks,
    migrator: &Migrator,
) -> Result<(), BootstrapError> {
    let url = database_url(env, paths)?;
    let pool = wait_for_database(url.as_str(), env).await?;
    hooks.after(Step::Database);
    // Отдельное соединение вне пула: блокировка снимается вместе с ним при любом исходе.
    let locked = async {
        let mut lock = pool.acquire().await?.detach();
        sqlx::query("set lock_timeout = '10min'")
            .execute(&mut lock)
            .await?;
        sqlx::query("select pg_advisory_lock($1)")
            .bind(BOOTSTRAP_LOCK)
            .execute(&mut lock)
            .await?;
        Ok::<_, sqlx::Error>(lock)
    };
    let lock = locked
        .await
        .map_err(|error| BootstrapError::db("lock", &error))?;
    let result = run_on(&pool, &url, env, paths, hooks, migrator).await;
    // Ошибка закрытия не меняет исхода: сервер снимет блокировку с разрывом соединения.
    let _ = lock.close().await;
    pool.close().await;
    result
}

async fn run_on(
    pool: &PgPool,
    url: &reqwest::Url,
    env: &BootstrapEnv,
    paths: &AioPaths,
    hooks: &dyn StepHooks,
    migrator: &Migrator,
) -> Result<(), BootstrapError> {
    // До первой записи: отказ не должен менять ни одного тома.
    let state = classify(pool, paths).await?;
    if let InstallState::Broken(reason) = state {
        return Err(BootstrapError::Broken {
            step: "classify",
            reason,
        });
    }
    require_proxy_secret(paths)?;
    // Тоже до первой записи: прежний выпуск не должен переписывать тома нового.
    if let Some(newer) = crate::db::schema_newer_than(pool, migrator)
        .await
        .map_err(|error| BootstrapError::db("schema", &error))?
    {
        return Err(BootstrapError::Restore {
            step: "schema",
            reason: newer.to_string(),
        });
    }
    hooks.after(Step::Classify);
    tracing::info!(kind = "bootstrap_state", state = ?state, "installation classified");

    layout(paths).map_err(|error| BootstrapError::io("layout", &error))?;
    let first_install = state != InstallState::Consistent;
    if first_install {
        fresh::mark(paths).map_err(|error| BootstrapError::io("marker", &error))?;
        hooks.after(Step::Marker);
    }

    // УЦ создаётся только в первой установке: классификация не пропустит её потерю.
    let ca = if first_install {
        ensure_ca(paths, hooks)?
    } else {
        load_ca(paths)?
    };
    hooks.after(Step::Ca);
    ensure_hub_cert(env, paths, &ca, hooks)?;
    hooks.after(Step::HubCert);
    write_config(env, paths, url.as_str())?;
    hooks.after(Step::Config);

    // По базе, а не по классификации: оборванная после commit установка уже инициализирована.
    if classify::installed(pool).await? {
        backup::before_migration(pool, url, &env.pg_tools, paths, migrator).await?;
        hooks.after(Step::Backup);
    }
    migrator.run(pool).await.map_err(|error| {
        BootstrapError::failed("migrations", crate::db::migration_error_code(&error))
    })?;
    hooks.after(Step::Migrations);
    if first_install {
        fresh::install(pool, paths, hooks).await?;
    }
    hooks.after(Step::Install);

    worker::deliver(pool, env, paths, hooks).await?;
    hooks.after(Step::Worker);
    apply_ownership(env, paths).map_err(|error| BootstrapError::io("ownership", &error))?;
    hooks.after(Step::Ownership);
    signin::announce(pool, env, paths).await?;
    hooks.after(Step::Signin);
    Ok(())
}

fn read_secret(path: PathBuf, name: &'static str) -> Result<String, BootstrapError> {
    let missing = || BootstrapError::Broken {
        step: "secrets",
        reason: BrokenReason::SecretMissing(name),
    };
    match fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => Ok(text.trim().to_owned()),
        Ok(_) => Err(missing()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(missing()),
        Err(error) => Err(BootstrapError::io("secrets", &error)),
    }
}

fn require_proxy_secret(paths: &AioPaths) -> Result<(), BootstrapError> {
    read_secret(paths.proxy_secret_file(), "proxy").map(drop)
}

fn database_url(env: &BootstrapEnv, paths: &AioPaths) -> Result<reqwest::Url, BootstrapError> {
    let password = read_secret(paths.pg_password_file(), "pg")?;
    let mut url = env.database.clone();
    url.set_password(Some(&password))
        .map_err(|()| BootstrapError::failed("database", "database_url_invalid"))?;
    Ok(url)
}

async fn wait_for_database(url: &str, env: &BootstrapEnv) -> Result<PgPool, BootstrapError> {
    let deadline = Instant::now() + env.database_wait;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(BootstrapError::DbUnreachable);
        }
        if let Ok(Ok(pool)) = timeout(deadline - now, crate::db::connect_bootstrap(url)).await {
            return Ok(pool);
        }
        sleep_until((Instant::now() + Duration::from_millis(500)).min(deadline)).await;
    }
}

/// Каталоги томов. Секретные файлы защищены своими правами.
fn layout(paths: &AioPaths) -> io::Result<()> {
    for dir in [
        &paths.etc,
        &paths.hub_dir(),
        &paths.tls_dir(),
        &paths.etc.join("manifest"),
        &paths.data,
    ] {
        fsx::ensure_dir(dir, 0o755)?;
    }
    fsx::ensure_dir(&paths.backups, 0o700)?;
    fsx::ensure_dir(&paths.worker_conf, 0o700)
}

fn ensure_ca(paths: &AioPaths, hooks: &dyn StepHooks) -> Result<canterlot_pki::Ca, BootstrapError> {
    let tls = paths.tls_dir();
    let io = |error: io::Error| BootstrapError::io("ca", &error);
    if fsx::exists(&tls.join("ca.crt")).map_err(io)?
        && fsx::exists(&tls.join("ca.key")).map_err(io)?
    {
        return load_ca(paths);
    }
    let ca =
        canterlot_pki::new_ca().map_err(|error| BootstrapError::failed("ca", error.to_string()))?;
    fsx::write_atomic(&tls.join("ca.key"), ca.key_pem().as_bytes(), 0o600).map_err(io)?;
    hooks.after(Step::CaKey);
    fsx::write_atomic(&tls.join("ca.crt"), ca.cert_pem.as_bytes(), 0o644).map_err(io)?;
    Ok(ca)
}

fn load_ca(paths: &AioPaths) -> Result<canterlot_pki::Ca, BootstrapError> {
    let tls = paths.tls_dir();
    fsx::ensure_mode(&tls.join("ca.key"), 0o600)
        .map_err(|error| BootstrapError::io("ca", &error))?;
    let read = |name: &str| {
        fs::read_to_string(tls.join(name)).map_err(|error| BootstrapError::io("ca", &error))
    };
    canterlot_pki::Ca::from_pem(read("ca.crt")?, read("ca.key")?)
        .map_err(|error| BootstrapError::failed("ca", error.to_string()))
}

/// Имена gRPC-сертификата: сервис compose, его адрес в `upstream`, localhost и то имя,
/// под которым хаб видят другие машины.
fn hub_names(env: &BootstrapEnv) -> Vec<String> {
    let mut names: Vec<String> = ["hub", "hub-upstream", "localhost"]
        .map(String::from)
        .to_vec();
    if let Some(public) = &env.grpc_public {
        let host = public.host.to_ascii_lowercase();
        if !names.contains(&host) {
            names.push(host);
        }
    }
    names
}

fn ensure_hub_cert(
    env: &BootstrapEnv,
    paths: &AioPaths,
    ca: &canterlot_pki::Ca,
    hooks: &dyn StepHooks,
) -> Result<(), BootstrapError> {
    let io = |error: io::Error| BootstrapError::io("hub_cert", &error);
    let cert_path = paths.tls_dir().join("hub.crt");
    let key_path = paths.tls_dir().join("hub.key");
    let names = hub_names(env);
    if let (Ok(cert), Ok(key)) = (
        fs::read_to_string(&cert_path),
        fs::read_to_string(&key_path),
    ) && canterlot_pki::hub_cert_matches(ca, &cert, &key, &names)
    {
        return fsx::ensure_mode(&key_path, 0o400).map_err(io);
    }
    let (cert, key) = canterlot_pki::issue_hub_cert(ca, &names)
        .map_err(|error| BootstrapError::failed("hub_cert", error.to_string()))?;
    fsx::write_atomic(&key_path, key.as_bytes(), 0o400).map_err(io)?;
    hooks.after(Step::HubKey);
    fsx::write_atomic(&cert_path, cert.as_bytes(), 0o644).map_err(io)
}

fn write_config(env: &BootstrapEnv, paths: &AioPaths, url: &str) -> Result<(), BootstrapError> {
    let io = |error: io::Error| BootstrapError::io("config", &error);
    fsx::write_if_changed(
        &paths.database_url_file(),
        format!("{url}\n").as_bytes(),
        0o400,
    )
    .map_err(io)?;
    fsx::write_atomic(
        &paths.hub_toml(),
        render_hub_toml(env, paths).as_bytes(),
        0o644,
    )
    .map_err(io)
}

/// Файлы, которые `init` сам пишет в тома, где пишет и другой uid. Только им и корню тома
/// он меняет владельца: обходить такие тома от root нельзя.
const WORKER_FILES: [&str; 3] = ["worker.toml", "token", "ca.pem"];
const DATA_FILES: [&str; 2] = ["installation-id", signin::STATE_FILE];

/// `hub-etc` и `hub-data` читает `serve` от uid 980, `worker-conf` — воркер. Повторяется
/// каждый запуск, поэтому смена `CANTERLOT_UID` доходит до тома. Ключ УЦ хабу не нужен и
/// остаётся у root. `worker-home` готовит `worker-init`.
fn apply_ownership(env: &BootstrapEnv, paths: &AioPaths) -> io::Result<()> {
    // Без root владельца сменить нельзя: так идут только тесты, команда требует root.
    if !fsx::running_as_root() {
        return Ok(());
    }
    // `hub-etc` хаб монтирует только на чтение: пишет в него один root.
    let ca_key = paths.tls_dir().join("ca.key");
    fsx::own_tree(&paths.etc, HUB_UID, HUB_GID, &[&ca_key], &mut |_| {})?;
    fsx::own(&ca_key, 0, 0)?;
    // В `hub-data` пишет сам хаб, и uid у него постоянный: обход нужен, только пока корень
    // тома чужой (первая установка, перенесённый том).
    let data = fs::symlink_metadata(&paths.data)?;
    if (data.uid(), data.gid()) != (HUB_UID, HUB_GID) {
        fsx::own_tree(&paths.data, HUB_UID, HUB_GID, &[], &mut |_| {})?;
    }
    fsx::own_listed(&paths.data, &DATA_FILES, HUB_UID, HUB_GID)?;
    fsx::own(&paths.proxy_secret_file(), HUB_UID, HUB_GID)?;
    fsx::own_listed(
        &paths.worker_conf,
        &WORKER_FILES,
        env.worker_uid,
        env.worker_gid,
    )
}
