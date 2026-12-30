use std::{
    collections::BTreeMap,
    fs,
    net::IpAddr,
    os::unix::fs::{MetadataExt, PermissionsExt},
    panic::AssertUnwindSafe,
    path::Path,
    time::Duration,
};

use std::sync::Mutex;

use canterlot_hub::{
    bootstrap::{
        AioPaths, BootstrapEnv, BootstrapError, BrokenReason, EXIT_PRE_MIGRATION, InstallState,
        NoHooks, PgTools, Step, StepHooks, TlsMode, caddy_upstream_ip, classify, create_secrets,
        exit_code, open_attempt, record_start, render_hub_toml, run_steps, run_steps_with,
    },
    config::{DeploymentKind, HubConfig},
    db::MIGRATOR,
};
use futures_util::FutureExt;
use sqlx::{
    ConnectOptions, Connection as _, PgPool, SqlSafeStr,
    migrate::{Migration, MigrationType, Migrator},
};
use uuid::Uuid;

use crate::support::cases::{Snapshot, restore, run_cases};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

struct Fx {
    _dir: tempfile::TempDir,
    paths: AioPaths,
    env: BootstrapEnv,
}

fn env_with(extra: &[(&str, &str)]) -> Result<BootstrapEnv, BootstrapError> {
    let vars: BTreeMap<String, String> = extra
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    BootstrapEnv::from_lookup(|name| vars.get(name).cloned())
}

/// `pg_dump` из PATH, если он не старше сервера (гейт); иначе тот, что лежит в контейнере
/// тестовой базы из `scripts/test-db.sh`.
fn pg_tools(database: &reqwest::Url) -> PgTools {
    let major = std::process::Command::new("pg_dump")
        .arg("--version")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|text| {
            let version = text.split_whitespace().nth(2)?;
            version.split('.').next()?.parse::<u32>().ok()
        });
    if major.is_some_and(|major| major >= 18) {
        return PgTools::default();
    }
    let container = match database.port() {
        Some(55440) | None => "canterlot-test-pg".to_owned(),
        Some(port) => format!("canterlot-test-pg-{port}"),
    };
    let tool = |name: &str| {
        [
            "docker",
            "exec",
            "-i",
            "-e",
            "PGDATABASE",
            &container,
            name,
            "-U",
            "canterlot",
        ]
        .map(String::from)
        .to_vec()
    };
    PgTools {
        pg_dump: tool("pg_dump"),
        pg_restore: tool("pg_restore"),
    }
}

/// Тома во временном каталоге, база — клон теста.
fn fx(pool: &PgPool) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let paths = AioPaths {
        etc: root.join("etc"),
        data: root.join("data"),
        backups: root.join("backups"),
        worker_conf: root.join("worker-conf"),
        pg_secret: root.join("pg-secret"),
        proxy_secret: root.join("proxy-secret"),
        pg_data: root.join("pg-data"),
    };
    for path in [
        &paths.etc,
        &paths.data,
        &paths.pg_secret,
        &paths.proxy_secret,
        &paths.pg_data,
    ] {
        fs::create_dir_all(path).unwrap();
    }
    let mut url = reqwest::Url::parse(pool.connect_options().to_url_lossy().as_str()).unwrap();
    let password = url.password().unwrap_or("canterlot").to_owned();
    url.set_password(None).unwrap();
    fs::write(paths.pg_password_file(), password).unwrap();
    create_secrets(&paths).unwrap();
    let mut env = env_with(&[]).unwrap();
    env.pg_tools = pg_tools(&url);
    env.database = url;
    env.database_wait = Duration::from_secs(20);
    // Тесты идут не от root: владельцем остаётся тот, кто запустил.
    let meta = fs::metadata(root).unwrap();
    env.worker_uid = meta.uid();
    env.worker_gid = meta.gid();
    Fx {
        _dir: dir,
        paths,
        env,
    }
}

async fn bootstrap(fx: &Fx) -> Result<(), BootstrapError> {
    run_steps(&fx.env, &fx.paths, &NoHooks).await
}

struct AbortAfter(Step);

impl StepHooks for AbortAfter {
    fn after(&self, step: Step) {
        assert_ne!(step, self.0, "injected crash");
    }
}

async fn crash_after(fx: &Fx, step: Step) {
    let result = AssertUnwindSafe(run_steps(&fx.env, &fx.paths, &AbortAfter(step)))
        .catch_unwind()
        .await;
    assert!(result.is_err(), "no crash at {step:?}: {result:?}");
}

async fn count(pool: &PgPool, table: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {table}")))
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn state(pool: &PgPool, fx: &Fx) -> InstallState {
    classify(pool, &fx.paths).await.unwrap()
}

fn broken(reason: BrokenReason) -> InstallState {
    InstallState::Broken(reason)
}

/// Все файлы томов: путь → (inode, mtime). Перезапись через rename меняет inode.
fn files(fx: &Fx) -> BTreeMap<String, (u64, i64, i64)> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, (u64, i64, i64)>) {
        for entry in fs::read_dir(dir).into_iter().flatten() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(
                    path.strip_prefix(root).unwrap().display().to_string(),
                    (meta.ino(), meta.mtime(), meta.mtime_nsec()),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(fx._dir.path(), fx._dir.path(), &mut out);
    out
}

async fn classify_empty_is_fresh(pool: PgPool) {
    assert_eq!(state(&pool, &fx(&pool)).await, InstallState::Fresh);
}

async fn classify_manifest_with_row_is_consistent(pool: PgPool) {
    let fx = fx(&pool);
    bootstrap(&fx).await.unwrap();
    assert_eq!(state(&pool, &fx).await, InstallState::Consistent);
}

async fn classify_pending_marker_is_interrupted(pool: PgPool) {
    let fx = fx(&pool);
    crash_after(&fx, Step::Marker).await;
    assert_eq!(state(&pool, &fx).await, InstallState::InterruptedFresh);
}

async fn classify_db_without_manifest(pool: PgPool) {
    let fx = fx(&pool);
    bootstrap(&fx).await.unwrap();
    fs::remove_file(fx.paths.manifest()).unwrap();
    assert_eq!(
        state(&pool, &fx).await,
        broken(BrokenReason::DbWithoutManifest)
    );
}

async fn classify_manifest_without_db(pool: PgPool) {
    let fx = fx(&pool);
    bootstrap(&fx).await.unwrap();
    sqlx::query("delete from installation")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        state(&pool, &fx).await,
        broken(BrokenReason::ManifestWithoutDb)
    );
}

async fn classify_generation_mismatch(pool: PgPool) {
    let fx = fx(&pool);
    bootstrap(&fx).await.unwrap();
    sqlx::query("update installation set restore_generation=$1")
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        state(&pool, &fx).await,
        broken(BrokenReason::IdentityMismatch)
    );
}

async fn classify_restore_pending(pool: PgPool) {
    let fx = fx(&pool);
    bootstrap(&fx).await.unwrap();
    let manifest = fs::read_to_string(fx.paths.manifest()).unwrap();
    fs::write(
        fx.paths.manifest(),
        manifest.replace("restore_in_progress = false", "restore_in_progress = true"),
    )
    .unwrap();
    assert_eq!(
        state(&pool, &fx).await,
        broken(BrokenReason::RestorePending)
    );
}

async fn classify_ca_missing_with_machines(pool: PgPool) {
    let fx = fx(&pool);
    bootstrap(&fx).await.unwrap();
    let owner: Uuid = sqlx::query_scalar("select owner_id from installation")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("insert into machines (id, owner_id, name) values ($1, $2, 'synthetic')")
        .bind(Uuid::now_v7())
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    fs::remove_file(fx.paths.tls_dir().join("ca.key")).unwrap();
    assert_eq!(state(&pool, &fx).await, broken(BrokenReason::CaMissing));
}

async fn classify_lost_hub_data(pool: PgPool) {
    let fx = fx(&pool);
    bootstrap(&fx).await.unwrap();
    fs::remove_dir_all(&fx.paths.data).unwrap();
    fs::create_dir(&fx.paths.data).unwrap();
    assert_eq!(state(&pool, &fx).await, broken(BrokenReason::DataMissing));
}

async fn classify_leftover_data_is_not_fresh(pool: PgPool) {
    let fx = fx(&pool);
    fs::create_dir_all(fx.paths.data.join("attachments/ab")).unwrap();
    // Пустые каталоги образа не считаются данными.
    assert_eq!(state(&pool, &fx).await, InstallState::Fresh);
    fs::write(fx.paths.data.join("attachments/ab/blob"), "x").unwrap();
    assert_eq!(
        state(&pool, &fx).await,
        broken(BrokenReason::DataWithoutIdentity)
    );
}

async fn bootstrap_creates_installation_and_loadable_config(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    let config = HubConfig::load(fx.paths.hub_toml())?;
    let installation = canterlot_hub::installation::check(&pool, &config.manifest).await?;
    assert_eq!(count(&pool, "installation").await, 1);
    assert_eq!(
        fs::read_to_string(fx.paths.data_identity())?.trim(),
        installation.installation_id.to_string()
    );
    assert!(!fx.paths.pending_marker().exists());
    assert!(!fx.paths.pending_manifest().exists());
    let http = config.http.unwrap();
    assert_eq!(http.trusted_proxies, ["172.30.232.10/32".parse()?]);
    assert_eq!(http.allowed_origins, ["http://localhost:8480"]);
    assert_eq!(http.owner_login, "owner");
    assert_eq!(config.enroll.grpc_endpoint.as_deref(), Some("hub:7443"));
    assert!(config.dictation.enabled);
    assert_eq!(config.tls_ca, Some(fx.paths.tls_dir().join("ca.crt")));
    let url = fs::read_to_string(&config.database_url_file)?;
    let reconnected = canterlot_hub::db::connect(url.trim()).await?;
    assert_eq!(count(&reconnected, "installation").await, 1);
    reconnected.close().await;
    let names = cert_names(&fx);
    assert_eq!(names, ["hub", "hub-upstream", "localhost"]);
    let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o777;
    assert_eq!(mode(&fx.paths.tls_dir().join("ca.key")), 0o600);
    assert_eq!(mode(&fx.paths.tls_dir().join("hub.key")), 0o400);
    assert_eq!(mode(&fx.paths.database_url_file()), 0o400);
    assert_eq!(mode(&fx.paths.pg_password_file()), 0o400);
    assert_eq!(mode(&fx.paths.proxy_secret_file()), 0o400);
    Ok(())
}

fn cert_names(fx: &Fx) -> Vec<String> {
    let pem = fs::read_to_string(fx.paths.tls_dir().join("hub.crt")).unwrap();
    let mut names = canterlot_pki::cert_names(&pem).unwrap();
    names.sort();
    names
}

async fn bootstrap_twice_is_noop(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    let before = files(&fx);
    let rows = (
        count(&pool, "installation").await,
        count(&pool, "owners").await,
        count(&pool, "machines").await,
        count(&pool, "instruction_presets").await,
    );
    bootstrap(&fx).await?;
    let mut after = files(&fx);
    let mut before = before;
    assert!(after.remove("etc/hub/hub.toml").is_some());
    before.remove("etc/hub/hub.toml");
    assert_eq!(after, before);
    assert_eq!(
        rows,
        (
            count(&pool, "installation").await,
            count(&pool, "owners").await,
            count(&pool, "machines").await,
            count(&pool, "instruction_presets").await,
        )
    );
    Ok(())
}

async fn bootstrap_resumes_after_crash_in_fresh_install(pool: PgPool) -> TestResult {
    for step in [Step::Ca, Step::InstallCommitted] {
        restore(pool.clone()).await;
        let fx = fx(&pool);
        crash_after(&fx, step).await;
        assert!(!fx.paths.manifest().exists());
        assert_eq!(state(&pool, &fx).await, InstallState::InterruptedFresh);
        let ca = fs::read(fx.paths.tls_dir().join("ca.crt"))?;
        let ids: Option<Uuid> = sqlx::query_scalar("select installation_id from installation")
            .fetch_optional(&pool)
            .await?;
        assert_eq!(ids.is_some(), step == Step::InstallCommitted);
        bootstrap(&fx).await?;
        assert_eq!(state(&pool, &fx).await, InstallState::Consistent);
        assert_eq!(count(&pool, "installation").await, 1);
        assert_eq!(count(&pool, "owners").await, 1);
        assert_eq!(fs::read(fx.paths.tls_dir().join("ca.crt"))?, ca);
        if let Some(id) = ids {
            assert_eq!(
                canterlot_hub::installation::check(&pool, &fx.paths.manifest())
                    .await?
                    .installation_id,
                id
            );
        }
    }
    Ok(())
}

/// Потеря тома: одна строка с кодом и ссылкой, ничего не создано заново.
async fn refusal(pool: &PgPool, fx: &Fx, code: &str) {
    let before = files(fx);
    let installations = count(pool, "installation").await;
    let line = bootstrap(fx).await.unwrap_err().to_string();
    assert!(line.contains(code), "{line}");
    assert!(line.contains("docs/deploy/compose.md#restore"), "{line}");
    assert!(!line.contains('\n'), "{line}");
    assert_eq!(files(fx), before);
    assert_eq!(count(pool, "installation").await, installations);
}

async fn bootstrap_refuses_partial_loss_hub_etc(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    fs::remove_dir_all(&fx.paths.etc)?;
    fs::create_dir(&fx.paths.etc)?;
    refusal(&pool, &fx, "db_without_manifest").await;
    assert!(!fx.paths.manifest().exists());
    Ok(())
}

async fn bootstrap_refuses_partial_loss_secret(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    fs::create_dir_all(fx.paths.pg_data.join("18/docker"))?;
    fs::write(fx.paths.pg_data.join("18/docker/PG_VERSION"), "18\n")?;
    fs::remove_file(fx.paths.pg_password_file())?;
    let line = create_secrets(&fx.paths).unwrap_err().to_string();
    assert!(line.contains("secret_missing_pg"), "{line}");
    assert!(line.contains("pg-secret"), "{line}");
    assert!(line.contains("docs/deploy/compose.md#restore"), "{line}");
    assert!(!fx.paths.pg_password_file().exists());
    refusal(&pool, &fx, "secret_missing_pg").await;
    Ok(())
}

async fn origin_change_rewrites_only_hub_toml(pool: PgPool) -> TestResult {
    let mut fx = fx(&pool);
    bootstrap(&fx).await?;
    let mut before = files(&fx);
    let new = env_with(&[("CANTERLOT_ORIGIN", "https://chat.example.com")])?;
    fx.env.origin = new.origin;
    bootstrap(&fx).await?;
    let mut after = files(&fx);
    for changed in ["etc/hub/hub.toml", "data/bootstrap-state.json"] {
        assert_ne!(before.remove(changed), after.remove(changed), "{changed}");
    }
    assert_eq!(after, before);
    let config = HubConfig::load(fx.paths.hub_toml())?;
    assert_eq!(
        config.http.unwrap().allowed_origins,
        ["https://chat.example.com"]
    );
    Ok(())
}

async fn san_change_reissues_only_hub_cert(pool: PgPool) -> TestResult {
    let mut fx = fx(&pool);
    bootstrap(&fx).await?;
    let before = files(&fx);
    let ca = ca_files(&fx);
    let new = env_with(&[("CANTERLOT_GRPC_PUBLIC", "hub.example.internal:7443")])?;
    fx.env.grpc_public = new.grpc_public;
    bootstrap(&fx).await?;
    let after = files(&fx);
    assert_eq!(ca_files(&fx), ca);
    assert_eq!(
        after.keys().collect::<Vec<_>>(),
        before.keys().collect::<Vec<_>>()
    );
    let changed: Vec<&str> = after
        .iter()
        .filter(|(path, stamp)| before.get(*path) != Some(stamp))
        .map(|(path, _)| path.as_str())
        .collect();
    assert_eq!(
        changed,
        [
            "etc/hub/hub.toml",
            "etc/hub/tls/hub.crt",
            "etc/hub/tls/hub.key"
        ]
    );
    assert_eq!(
        cert_names(&fx),
        ["hub", "hub-upstream", "hub.example.internal", "localhost"]
    );
    assert_eq!(
        HubConfig::load(fx.paths.hub_toml())?.enroll.grpc_endpoint,
        Some("hub.example.internal:7443".into())
    );
    Ok(())
}

async fn unreachable_database_is_named(pool: PgPool) -> TestResult {
    let mut fx = fx(&pool);
    fx.env.database.set_port(Some(1)).unwrap();
    fx.env.database_wait = Duration::ZERO;
    assert_eq!(
        bootstrap(&fx).await.unwrap_err().to_string(),
        "bootstrap failed at database: db_unreachable"
    );
    assert!(!fx.paths.pending_marker().exists());
    Ok(())
}

/// Код выхода `bootstrap run`, как его считает `main.rs`.
fn exit(error: &BootstrapError, fx: &Fx) -> i32 {
    exit_code(error, error.reached_migrations(), open_attempt(&fx.paths))
}

/// Запись о попытке обновления в том виде, в каком её оставляет `bootstrap`.
fn write_attempt(fx: &Fx, state: &str) -> TestResult {
    fs::write(
        fx.paths.attempt_copy(),
        serde_json::json!({
            "from": "100",
            "to": "101",
            "dump": "pre-100-to-101-20260101T000000Z.dump",
            "state": state,
        })
        .to_string(),
    )?;
    Ok(())
}

/// Сбой до миграций без открытой попытки: обновлялка вправе вернуть прежние файлы.
async fn failure_before_migrations_exits_3(pool: PgPool) -> TestResult {
    let mut fx = fx(&pool);
    fx.env.database.set_port(Some(1)).unwrap();
    fx.env.database_wait = Duration::ZERO;
    let error = bootstrap(&fx).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "bootstrap failed at database: db_unreachable"
    );
    assert_eq!(exit(&error, &fx), EXIT_PRE_MIGRATION);
    Ok(())
}

/// Открытая попытка означает, что база могла уйти на промежуточную схему: прежние файлы ей
/// больше не пара.
async fn failure_with_open_attempt_keeps_old_code(pool: PgPool) -> TestResult {
    let mut fx = fx(&pool);
    write_attempt(&fx, "migrating")?;
    fx.env.database.set_port(Some(1)).unwrap();
    fx.env.database_wait = Duration::ZERO;
    let error = bootstrap(&fx).await.unwrap_err();
    assert!(open_attempt(&fx.paths));
    assert_eq!(exit(&error, &fx), 1);

    // Закрытая попытка откату не мешает.
    write_attempt(&fx, "complete")?;
    assert!(!open_attempt(&fx.paths));
    assert_eq!(exit(&error, &fx), EXIT_PRE_MIGRATION);
    Ok(())
}

/// Отказ классификации не пишет в тома и выходит кодом 3: возвращать файлы безопасно.
async fn classify_refusal_writes_nothing(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    fs::remove_dir_all(&fx.paths.etc)?;
    fs::create_dir(&fx.paths.etc)?;
    let before = files(&fx);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_canterlot-hub"))
        .args(["bootstrap", "run", "--root"])
        .arg(fx._dir.path())
        .args(["--database", fx.env.database.as_str()])
        .env_clear()
        .output()?;
    assert_eq!(output.status.code(), Some(EXIT_PRE_MIGRATION));
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.lines().last().is_some_and(
            |line| line.starts_with("bootstrap failed at classify: db_without_manifest:")
        ),
        "{stderr}"
    );
    assert_eq!(files(&fx), before);
    Ok(())
}

/// От root смена `CANTERLOT_UID` передаёт тома новому владельцу. Без root сменить
/// владельца нельзя, и случай пропускается с названной причиной.
async fn ownership_follows_worker_uid(pool: PgPool) -> TestResult {
    let mut fx = fx(&pool);
    if fs::metadata(fx._dir.path())?.uid() != 0 {
        eprintln!("skipped: ownership_follows_worker_uid needs root to change file owners");
        return Ok(());
    }
    fx.env.worker_uid = 1000;
    fx.env.worker_gid = 1000;
    bootstrap(&fx).await?;
    fs::write(fx.paths.worker_conf.join("foreign"), "x")?;
    fx.env.worker_uid = 1001;
    fx.env.worker_gid = 1002;
    bootstrap(&fx).await?;
    let owner = |path: &Path| {
        let meta = fs::metadata(path).unwrap();
        (meta.uid(), meta.gid())
    };
    assert_eq!(owner(&fx.paths.worker_conf), (1001, 1002));
    for name in WORKER_FILE_NAMES {
        assert_eq!(
            owner(&fx.paths.worker_conf.join(name)),
            (1001, 1002),
            "{name}"
        );
    }
    assert_eq!(
        owner(&fx.paths.data.join("bootstrap-state.json")),
        (980, 980)
    );
    // Чужих файлов тома воркера `init` не трогает.
    assert_eq!(owner(&fx.paths.worker_conf.join("foreign")), (0, 0));
    assert_eq!(owner(&fx.paths.hub_toml()), (980, 980));
    assert_eq!(owner(&fx.paths.database_url_file()), (980, 980));
    assert_eq!(owner(&fx.paths.data), (980, 980));
    assert_eq!(owner(&fx.paths.proxy_secret_file()), (980, 980));
    assert_eq!(owner(&fx.paths.tls_dir().join("ca.key")), (0, 0));
    Ok(())
}

fn ca_files(fx: &Fx) -> (Vec<u8>, Vec<u8>) {
    let tls = fx.paths.tls_dir();
    (
        fs::read(tls.join("ca.crt")).unwrap(),
        fs::read(tls.join("ca.key")).unwrap(),
    )
}

/// Подготовка пустых томов и базы не должна меняться отказом.
async fn untouched_refusal(pool: &PgPool, fx: &Fx, code: &str) {
    refusal(pool, fx, code).await;
    assert!(!fx.paths.manifest().exists());
}

async fn survivors_are_not_a_fresh_install(pool: PgPool) -> TestResult {
    for leftover in ["ca.key", "ca.crt", "pending", "data-identity", "owner"] {
        restore(pool.clone()).await;
        let fx = fx(&pool);
        let put = |path: std::path::PathBuf| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "leftover").unwrap();
        };
        match leftover {
            "pending" => put(fx.paths.pending_manifest()),
            "data-identity" => put(fx.paths.data_identity()),
            "owner" => {
                sqlx::query("insert into owners (id) values ($1)")
                    .bind(Uuid::now_v7())
                    .execute(&pool)
                    .await?;
            }
            name => put(fx.paths.tls_dir().join(name)),
        }
        assert_eq!(
            state(&pool, &fx).await,
            broken(BrokenReason::DataWithoutIdentity),
            "{leftover}"
        );
        untouched_refusal(&pool, &fx, "data_without_identity").await;
    }
    Ok(())
}

/// Пометка обрыва не отменяет свидетельств, которых до commit быть не может.
async fn stale_marker_does_not_hide_contradictions(pool: PgPool) -> TestResult {
    for leftover in [
        "data-identity",
        "data-file",
        "owner",
        "ca-crt-only",
        "pending-no-ca",
    ] {
        restore(pool.clone()).await;
        let fx = fx(&pool);
        crash_after(&fx, Step::Ca).await;
        match leftover {
            "data-identity" => fs::write(fx.paths.data_identity(), Uuid::now_v7().to_string())?,
            "data-file" => fs::write(fx.paths.data.join("blob"), "x")?,
            "owner" => {
                sqlx::query("insert into owners (id) values ($1)")
                    .bind(Uuid::now_v7())
                    .execute(&pool)
                    .await?;
            }
            "ca-crt-only" => fs::remove_file(fx.paths.tls_dir().join("ca.key"))?,
            _ => {
                fs::remove_file(fx.paths.tls_dir().join("ca.key"))?;
                fs::remove_file(fx.paths.tls_dir().join("ca.crt"))?;
                fs::create_dir_all(fx.paths.pending_manifest().parent().unwrap())?;
                fs::write(
                    fx.paths.pending_manifest(),
                    format!(
                        "installation_id = \"{}\"\nrestore_generation = \"{}\"\nrestore_in_progress = false\n",
                        Uuid::now_v7(),
                        Uuid::now_v7()
                    ),
                )?;
            }
        }
        let found = state(&pool, &fx).await;
        assert!(
            matches!(found, InstallState::Broken(_)),
            "{leftover}: {found:?}"
        );
        let before = files(&fx);
        assert!(bootstrap(&fx).await.is_err(), "{leftover}");
        assert_eq!(files(&fx), before, "{leftover}");
        assert_eq!(count(&pool, "installation").await, 0);
    }
    Ok(())
}

async fn crash_between_key_and_certificate_recovers(pool: PgPool) -> TestResult {
    for step in [Step::CaKey, Step::HubKey] {
        restore(pool.clone()).await;
        let fx = fx(&pool);
        crash_after(&fx, step).await;
        assert_eq!(state(&pool, &fx).await, InstallState::InterruptedFresh);
        bootstrap(&fx).await?;
        assert_eq!(state(&pool, &fx).await, InstallState::Consistent);
        let (cert, key) = ca_files(&fx);
        let ca = canterlot_pki::Ca::from_pem(String::from_utf8(cert)?, String::from_utf8(key)?)?;
        assert!(canterlot_pki::hub_cert_matches(
            &ca,
            &fs::read_to_string(fx.paths.tls_dir().join("hub.crt"))?,
            &fs::read_to_string(fx.paths.tls_dir().join("hub.key"))?,
            &["hub", "hub-upstream", "localhost"].map(String::from),
        ));
    }
    Ok(())
}

struct Trace<'a> {
    run: u8,
    log: &'a Mutex<Vec<(u8, Step)>>,
}

impl StepHooks for Trace<'_> {
    fn after(&self, step: Step) {
        self.log.lock().unwrap().push((self.run, step));
    }
}

/// Два `init` разом: второй ждёт, пока первый снимет пометку.
async fn concurrent_runs_are_serialised(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    let log = Mutex::new(Vec::new());
    let (first, second) = (Trace { run: 1, log: &log }, Trace { run: 2, log: &log });
    let (a, b) = tokio::join!(
        run_steps(&fx.env, &fx.paths, &first),
        run_steps(&fx.env, &fx.paths, &second)
    );
    a?;
    b?;
    let sections: Vec<u8> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, step)| matches!(step, Step::Classify | Step::Install))
        .map(|(run, _)| *run)
        .collect();
    assert!(
        sections == [1, 1, 2, 2] || sections == [2, 2, 1, 1],
        "{sections:?}"
    );
    assert_eq!(count(&pool, "installation").await, 1);
    assert_eq!(state(&pool, &fx).await, InstallState::Consistent);
    Ok(())
}

/// Дамп перед миграцией решается по базе: после commit она уже инициализирована.
async fn committed_database_is_backed_up_before_migrations(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    let steps = |log: &Mutex<Vec<(u8, Step)>>| {
        log.lock()
            .unwrap()
            .iter()
            .map(|(_, step)| *step)
            .collect::<Vec<_>>()
    };
    crash_after(&fx, Step::InstallCommitted).await;
    let log = Mutex::new(Vec::new());
    run_steps(&fx.env, &fx.paths, &Trace { run: 1, log: &log }).await?;
    let seen = steps(&log);
    let at = |step| seen.iter().position(|seen| *seen == step);
    assert!(at(Step::Backup).is_some(), "{seen:?}");
    assert!(at(Step::Backup) < at(Step::Migrations));

    restore(pool.clone()).await;
    let fresh = self::fx(&pool);
    let log = Mutex::new(Vec::new());
    run_steps(&fresh.env, &fresh.paths, &Trace { run: 1, log: &log }).await?;
    assert!(!steps(&log).contains(&Step::Backup));
    Ok(())
}

async fn foreign_ca_key_is_refused(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    let other = canterlot_pki::new_ca()?;
    let key = fx.paths.tls_dir().join("ca.key");
    fs::remove_file(&key)?;
    fs::write(&key, other.key_pem())?;
    assert_eq!(state(&pool, &fx).await, broken(BrokenReason::CaMismatch));
    refusal(&pool, &fx, "ca_mismatch").await;
    Ok(())
}

fn past_validity(params: &mut rcgen::CertificateParams) {
    params.not_before = rcgen::date_time_ymd(2000, 1, 1);
    params.not_after = rcgen::date_time_ymd(2001, 1, 1);
}

async fn expired_certificates(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    let tls = fx.paths.tls_dir();
    let (ca_cert, ca_key) = ca_files(&fx);
    let (ca_cert, ca_key) = (String::from_utf8(ca_cert)?, String::from_utf8(ca_key)?);
    let issuer = rcgen::Issuer::from_ca_cert_pem(&ca_cert, rcgen::KeyPair::from_pem(&ca_key)?)?;
    let names = ["hub", "hub-upstream", "localhost"].map(String::from);
    let mut params = rcgen::CertificateParams::new(names.to_vec())?;
    past_validity(&mut params);
    let key = rcgen::KeyPair::generate()?;
    let expired = params.signed_by(&key, &issuer)?.pem();
    for (name, text) in [("hub.crt", &expired), ("hub.key", &key.serialize_pem())] {
        fs::remove_file(tls.join(name))?;
        fs::write(tls.join(name), text)?;
    }
    bootstrap(&fx).await?;
    assert_ne!(fs::read_to_string(tls.join("hub.crt"))?, expired);
    assert_eq!(cert_names(&fx), names);

    let mut params = rcgen::CertificateParams::default();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    past_validity(&mut params);
    let key = rcgen::KeyPair::from_pem(&ca_key)?;
    let old_ca = params.self_signed(&key)?.pem();
    fs::write(tls.join("ca.crt"), old_ca)?;
    assert_eq!(state(&pool, &fx).await, broken(BrokenReason::CaExpired));
    refusal(&pool, &fx, "ca_expired").await;
    Ok(())
}

async fn private_key_permissions_are_repaired(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    let keys = ["ca.key", "hub.key"].map(|name| fx.paths.tls_dir().join(name));
    for key in &keys {
        fs::set_permissions(key, fs::Permissions::from_mode(0o644))?;
    }
    bootstrap(&fx).await?;
    assert_eq!(
        keys.map(|key| fs::metadata(key).unwrap().mode() & 0o777),
        [0o600, 0o400]
    );
    Ok(())
}

async fn ipv6_spellings_keep_the_certificate(pool: PgPool) -> TestResult {
    let mut fx = fx(&pool);
    let public = env_with(&[("CANTERLOT_GRPC_PUBLIC", "[2001:0DB8:0:0::0001]:7443")])?.grpc_public;
    assert_eq!(public.as_ref().unwrap().to_string(), "[2001:db8::1]:7443");
    fx.env.grpc_public = public;
    bootstrap(&fx).await?;
    let first = fs::read(fx.paths.tls_dir().join("hub.crt"))?;
    bootstrap(&fx).await?;
    assert_eq!(fs::read(fx.paths.tls_dir().join("hub.crt"))?, first);
    Ok(())
}

/// Срок ожидания базы точен: после него не начинается новая попытка.
async fn no_connection_attempt_after_the_deadline(pool: PgPool) -> TestResult {
    let mut fx = fx(&pool);
    fx.env.database_wait = Duration::ZERO;
    assert!(matches!(
        bootstrap(&fx).await,
        Err(BootstrapError::DbUnreachable)
    ));
    Ok(())
}

/// Отказ так, как его видит `docker compose logs`: одна строка stderr.
async fn cli_refusals_are_one_line(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    let run = |command: &str| {
        std::process::Command::new(env!("CARGO_BIN_EXE_canterlot-hub"))
            .args(["bootstrap", command, "--root"])
            .arg(fx._dir.path())
            .args(["--database", fx.env.database.as_str()])
            .env_clear()
            .output()
    };
    let check = |output: std::process::Output, start: &str| {
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        let line = stderr.lines().last().unwrap().to_owned();
        assert!(line.starts_with(start), "{stderr}");
        assert!(
            line.ends_with("see docs/deploy/compose.md#restore"),
            "{line}"
        );
    };
    fs::remove_dir_all(&fx.paths.etc)?;
    fs::create_dir(&fx.paths.etc)?;
    check(
        run("run")?,
        "bootstrap failed at classify: db_without_manifest:",
    );
    fs::create_dir_all(fx.paths.pg_data.join("18/docker"))?;
    fs::write(fx.paths.pg_data.join("18/docker/PG_VERSION"), "18\n")?;
    fs::remove_file(fx.paths.pg_password_file())?;
    check(
        run("secrets")?,
        "bootstrap failed at secrets: secret_missing_pg:",
    );
    Ok(())
}

fn slot_token(fx: &Fx) -> String {
    fs::read_to_string(fx.paths.worker_conf.join("token")).unwrap()
}

async fn slot_machines(pool: &PgPool) -> Vec<Uuid> {
    sqlx::query_scalar("select id from machines where slot = 'aio-worker'")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// (всего выдано токенов, действующих).
async fn credentials(pool: &PgPool) -> (i64, i64) {
    sqlx::query_as(
        "select count(*), count(*) filter (where revoked_at is null) from machine_credentials",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn verified(pool: &PgPool, token: &str) -> Option<Uuid> {
    canterlot_hub::machines::verify(pool, token).await.unwrap()
}

const WORKER_FILE_NAMES: [&str; 3] = ["worker.toml", "token", "ca.pem"];

async fn worker_slot_created_once(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    let machines = slot_machines(&pool).await;
    assert_eq!(machines.len(), 1);
    assert_eq!(count(&pool, "machines").await, 1);
    let token = slot_token(&fx);
    assert_eq!(verified(&pool, &token).await, Some(machines[0]));
    let mode = |name: &str| {
        fs::metadata(fx.paths.worker_conf.join(name))
            .unwrap()
            .mode()
            & 0o777
    };
    assert_eq!(
        WORKER_FILE_NAMES.map(mode),
        [0o644, 0o600, 0o644],
        "worker.toml, token, ca.pem"
    );
    assert_eq!(
        fs::read(fx.paths.worker_conf.join("ca.pem"))?,
        fs::read(fx.paths.tls_dir().join("ca.crt"))?
    );
    let before = files(&fx);
    bootstrap(&fx).await?;
    assert_eq!(slot_machines(&pool).await, machines);
    assert_eq!(slot_token(&fx), token);
    assert_eq!(credentials(&pool).await, (1, 1));
    assert_eq!(
        WORKER_FILE_NAMES.map(|name| files(&fx)[&format!("worker-conf/{name}")]),
        WORKER_FILE_NAMES.map(|name| before[&format!("worker-conf/{name}")])
    );
    Ok(())
}

/// `worker.toml` переписывается каждым запуском: выбор провайдеров OpenCode приходит и
/// уходит вместе с переменной.
async fn worker_config_follows_opencode_providers(pool: PgPool) -> TestResult {
    let mut fx = fx(&pool);
    let opencode = |fx: &Fx| -> Result<toml::Table, Box<dyn std::error::Error + Send + Sync>> {
        let text = fs::read_to_string(fx.paths.worker_conf.join("worker.toml"))?;
        Ok(text.parse::<toml::Table>()?["opencode"]
            .as_table()
            .ok_or("no [opencode]")?
            .clone())
    };
    bootstrap(&fx).await?;
    assert_eq!(opencode(&fx)?.keys().collect::<Vec<_>>(), ["executable"]);

    let mut chosen = env_with(&[(
        "CANTERLOT_OPENCODE_PROVIDERS",
        "anthropic,openrouter,anthropic",
    )])?;
    chosen.database = fx.env.database.clone();
    chosen.database_wait = fx.env.database_wait;
    chosen.pg_tools = fx.env.pg_tools.clone();
    (chosen.worker_uid, chosen.worker_gid) = (fx.env.worker_uid, fx.env.worker_gid);
    let plain = std::mem::replace(&mut fx.env, chosen);
    bootstrap(&fx).await?;
    assert_eq!(
        opencode(&fx)?["providers"],
        toml::Value::from(vec!["anthropic", "openrouter"])
    );

    fx.env = plain;
    bootstrap(&fx).await?;
    assert_eq!(opencode(&fx)?.keys().collect::<Vec<_>>(), ["executable"]);
    Ok(())
}

async fn worker_delivery_recovers_by_rotation(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    crash_after(&fx, Step::WorkerCommitted).await;
    let machines = slot_machines(&pool).await;
    assert_eq!(machines.len(), 1);
    for name in WORKER_FILE_NAMES {
        assert!(!fx.paths.worker_conf.join(name).exists(), "{name}");
    }
    bootstrap(&fx).await?;
    assert_eq!(slot_machines(&pool).await, machines);
    assert_eq!(count(&pool, "machines").await, 1);
    assert_eq!(verified(&pool, &slot_token(&fx)).await, Some(machines[0]));
    assert_eq!(credentials(&pool).await, (2, 1));
    Ok(())
}

async fn worker_lost_volume_rotates(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    let machines = slot_machines(&pool).await;
    let first = slot_token(&fx);
    fs::remove_dir_all(&fx.paths.worker_conf)?;
    bootstrap(&fx).await?;
    let second = slot_token(&fx);
    assert_ne!(second, first);
    assert_eq!(slot_machines(&pool).await, machines);
    assert_eq!(verified(&pool, &first).await, None);
    assert_eq!(verified(&pool, &second).await, Some(machines[0]));

    // Негодный токен в томе равен потерянному.
    fs::write(fx.paths.worker_conf.join("token"), "garbage")?;
    bootstrap(&fx).await?;
    assert_eq!(verified(&pool, &slot_token(&fx)).await, Some(machines[0]));
    assert_eq!(credentials(&pool).await, (3, 1));

    // Слишком открытые права воркер не примет: токен тот же, права исправлены.
    let token = fx.paths.worker_conf.join("token");
    fs::set_permissions(&token, fs::Permissions::from_mode(0o644))?;
    let kept = slot_token(&fx);
    bootstrap(&fx).await?;
    assert_eq!(slot_token(&fx), kept);
    assert_eq!(fs::metadata(&token)?.mode() & 0o777, 0o600);
    Ok(())
}

async fn worker_revoked_stays_revoked(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    let machine = slot_machines(&pool).await[0];
    assert!(canterlot_hub::machines::revoke(&pool, machine).await?);
    let revoked_at = || async {
        sqlx::query_scalar::<_, String>("select revoked_at::text from machine_credentials")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let at = revoked_at().await;

    fs::remove_dir_all(&fx.paths.worker_conf)?;
    let (ok, log) = cli_run(&fx, ORIGIN);
    assert!(ok, "{log}");
    assert!(log.contains("compose worker is revoked"), "{log}");
    for name in WORKER_FILE_NAMES {
        assert!(!fx.paths.worker_conf.join(name).exists(), "{name}");
    }
    assert_eq!(slot_machines(&pool).await, [machine]);
    assert_eq!(count(&pool, "machines").await, 1);
    assert_eq!(credentials(&pool).await, (1, 0));
    assert_eq!(revoked_at().await, at);

    // Отзыв при целом томе тоже не снимается и файлы не переписываются.
    fs::write(fx.paths.worker_conf.join("token"), "left over")?;
    bootstrap(&fx).await?;
    assert_eq!(slot_token(&fx), "left over");
    assert_eq!(credentials(&pool).await, (1, 0));
    Ok(())
}

/// Том `worker-conf` пишет и uid воркера: подложенная ссылка не разыменовывается.
async fn worker_conf_symlinks_are_not_followed(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    let outside = fx._dir.path().join("outside");
    fs::create_dir(&outside)?;
    let mut planted = Vec::new();
    for name in WORKER_FILE_NAMES {
        let path = fx.paths.worker_conf.join(name);
        let target = outside.join(name);
        // Цель повторяет настоящее содержимое: пройдя по ссылке, `init` счёл бы файл годным.
        fs::copy(&path, &target)?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640))?;
        fs::remove_file(&path)?;
        std::os::unix::fs::symlink(&target, &path)?;
        planted.push((path, target.clone(), fs::read(&target)?));
    }
    bootstrap(&fx).await?;
    for (path, target, contents) in planted {
        assert!(fs::symlink_metadata(&path)?.is_file(), "{path:?}");
        assert_eq!(fs::read(&target)?, contents, "{target:?}");
        assert_eq!(fs::metadata(&target)?.mode() & 0o777, 0o640, "{target:?}");
    }
    assert!(verified(&pool, &slot_token(&fx)).await.is_some());
    Ok(())
}

/// Том пишет и uid воркера: огромный разреженный файл на месте любого из трёх не должен
/// читаться в память целиком ради сравнения.
async fn worker_conf_huge_leftovers_are_replaced(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    let ca = fs::read(fx.paths.worker_conf.join("ca.pem"))?;
    let config = fs::read(fx.paths.worker_conf.join("worker.toml"))?;
    for name in WORKER_FILE_NAMES {
        fs::File::options()
            .write(true)
            .open(fx.paths.worker_conf.join(name))?
            .set_len(1 << 43)?;
    }
    bootstrap(&fx).await?;
    assert_eq!(fs::read(fx.paths.worker_conf.join("ca.pem"))?, ca);
    assert_eq!(fs::read(fx.paths.worker_conf.join("worker.toml"))?, config);
    assert!(verified(&pool, &slot_token(&fx)).await.is_some());
    Ok(())
}

/// Файл токена пропал при подключённом воркере. Прежний токен перестаёт действовать только
/// после того, как новый лёг в том: отказ по нему воркер считает окончательным, а при
/// перезапуске он должен найти уже годный.
async fn worker_repair_publishes_before_revoking(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    let machine = slot_machines(&pool).await[0];
    let token = fx.paths.worker_conf.join("token");
    let first = slot_token(&fx);

    // Обрыв между записью нового токена и commit: прежний всё ещё действует.
    fs::remove_file(&token)?;
    crash_after(&fx, Step::TokenPublished).await;
    assert_ne!(slot_token(&fx), first);
    assert_eq!(verified(&pool, &first).await, Some(machine));
    assert_eq!(credentials(&pool).await, (1, 1));

    // Обрыв сразу после commit: годный токен уже в томе.
    fs::remove_file(&token)?;
    crash_after(&fx, Step::WorkerCommitted).await;
    assert_eq!(verified(&pool, &slot_token(&fx)).await, Some(machine));
    assert_eq!(verified(&pool, &first).await, None);
    assert_eq!(fs::metadata(&token)?.mode() & 0o777, 0o600);
    Ok(())
}

async fn worker_repair_is_logged_without_the_token(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    fs::remove_file(fx.paths.worker_conf.join("token"))?;
    let (ok, log) = cli_run(&fx, ORIGIN);
    assert!(ok, "{log}");
    assert!(log.contains("compose worker token was replaced"), "{log}");
    assert!(!log.contains(&slot_token(&fx)), "{log}");
    Ok(())
}

const ORIGIN: &str = "http://localhost:8480";

/// `bootstrap run` так, как его видит `docker compose logs init`.
fn cli_run(fx: &Fx, origin: &str) -> (bool, String) {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_canterlot-hub"));
    command
        .args(["bootstrap", "run", "--root"])
        .arg(fx._dir.path())
        .args(["--database", fx.env.database.as_str()])
        .env_clear()
        .env("CANTERLOT_ORIGIN", origin);
    // От root нулевой uid воркера отвергается, и действует значение по умолчанию.
    if fx.env.worker_uid != 0 {
        command
            .env("CANTERLOT_UID", fx.env.worker_uid.to_string())
            .env("CANTERLOT_GID", fx.env.worker_gid.to_string());
    }
    let output = command.output().unwrap();
    (
        output.status.success(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn signin_lines(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|line| line.starts_with("canterlot: sign-in link:"))
        .collect()
}

/// Строки со ссылкой одного успешного запуска.
fn signin_run(fx: &Fx, origin: &str) -> Vec<String> {
    let (ok, log) = cli_run(fx, origin);
    assert!(ok, "{log}");
    signin_lines(&log).into_iter().map(String::from).collect()
}

/// Токен из строки; ссылка должна вести на `origin`.
fn linked_token(line: &str, origin: &str) -> String {
    line.split_whitespace()
        .find_map(|word| word.strip_prefix(&format!("{origin}/recover#")))
        .unwrap_or_else(|| panic!("no link on {origin}: {line}"))
        .to_owned()
}

async fn redeem(pool: &PgPool, token: &str) -> Option<Uuid> {
    let mut conn = pool.acquire().await.unwrap();
    canterlot_hub::owner_auth::recovery::redeem(&mut conn, token)
        .await
        .unwrap()
}

async fn owner_id(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("select owner_id from installation")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn add_password(pool: &PgPool) {
    sqlx::query("insert into owner_passwords (owner_id, phc) values ($1, 'synthetic')")
        .bind(owner_id(pool).await)
        .execute(pool)
        .await
        .unwrap();
}

async fn add_passkey(pool: &PgPool) {
    sqlx::query(
        "insert into owner_passkeys (id, owner_id, credential_id, passkey, name)
         values ($1, $2, '\x01'::bytea, '{}'::jsonb, 'synthetic')",
    )
    .bind(Uuid::now_v7())
    .bind(owner_id(pool).await)
    .execute(pool)
    .await
    .unwrap();
}

fn recorded_origin(fx: &Fx) -> String {
    let text = fs::read_to_string(fx.paths.data.join("bootstrap-state.json")).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    value["last_origin"].as_str().unwrap().to_owned()
}

async fn signin_link_when_no_credential(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    let lines = signin_run(&fx, ORIGIN);
    assert_eq!(lines.len(), 1, "{lines:?}");
    let minutes: f64 = sqlx::query_scalar(
        "select extract(epoch from expires_at-created_at)::float8/60 from owner_recovery_tokens",
    )
    .fetch_one(&pool)
    .await?;
    assert!((9.9..=10.1).contains(&minutes), "{minutes}");
    assert_eq!(
        redeem(&pool, &linked_token(&lines[0], ORIGIN)).await,
        Some(owner_id(&pool).await)
    );
    assert_eq!(recorded_origin(&fx), ORIGIN);
    // Пока входа нет, каждый запуск даёт свежую ссылку.
    assert_eq!(signin_run(&fx, ORIGIN).len(), 1);
    Ok(())
}

async fn no_signin_link_with_password(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    bootstrap(&fx).await?;
    sqlx::query("delete from owner_recovery_tokens")
        .execute(&pool)
        .await?;
    add_password(&pool).await;
    assert_eq!(signin_run(&fx, ORIGIN), Vec::<String>::new());
    // С паролем смена адреса не мешает войти, даже если есть и ключи доступа.
    add_passkey(&pool).await;
    assert_eq!(
        signin_run(&fx, "https://chat.example.com"),
        Vec::<String>::new()
    );
    assert_eq!(count(&pool, "owner_recovery_tokens").await, 0);
    // Адрес запоминается и без ссылки: иначе позже сравнивать было бы не с чем.
    assert_eq!(recorded_origin(&fx), "https://chat.example.com");
    Ok(())
}

async fn signin_link_after_origin_change(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    assert_eq!(signin_run(&fx, ORIGIN).len(), 1);
    add_passkey(&pool).await;
    assert_eq!(signin_run(&fx, ORIGIN), Vec::<String>::new());

    let moved = "https://chat.example.com";
    let lines = signin_run(&fx, moved);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(
        redeem(&pool, &linked_token(&lines[0], moved)).await,
        Some(owner_id(&pool).await)
    );
    assert_eq!(recorded_origin(&fx), moved);
    assert_eq!(signin_run(&fx, moved), Vec::<String>::new());
    Ok(())
}

async fn printed_recovery_command_runs(pool: PgPool) -> TestResult {
    let fx = fx(&pool);
    let lines = signin_run(&fx, ORIGIN);
    let (_, command) = lines[0].split_once("run: ").expect(&lines[0]);
    assert_eq!(
        command,
        format!(
            "docker compose exec hub canterlot-hub auth recovery-link --config {}",
            fx.paths.hub_toml().display()
        )
    );
    let args = command
        .strip_prefix("docker compose exec hub canterlot-hub ")
        .unwrap()
        .split(' ');
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_canterlot-hub"))
        .args(args)
        .env_clear()
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    assert_eq!(
        redeem(&pool, &linked_token(stdout.trim_end(), ORIGIN)).await,
        Some(owner_id(&pool).await)
    );
    Ok(())
}

/// Строка из `docker compose logs init` рассчитана на копирование как есть.
#[test]
fn recovery_command_in_the_container_is_the_documented_one() {
    assert_eq!(
        canterlot_hub::bootstrap::recovery_command(&AioPaths::default()),
        "docker compose exec hub canterlot-hub auth recovery-link --config /etc/canterlot/hub/hub.toml"
    );
}

/// `bootstrap run` по этапам: классификация, первая установка и её обрыв, потеря томов,
/// повторные запуски и смена настроек. Перед каждым случаем база возвращается к пустой.
#[tokio::test]
async fn bootstrap_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        classify_empty_is_fresh,
        classify_manifest_with_row_is_consistent,
        classify_pending_marker_is_interrupted,
        classify_db_without_manifest,
        classify_manifest_without_db,
        classify_generation_mismatch,
        classify_restore_pending,
        classify_ca_missing_with_machines,
        classify_lost_hub_data,
        classify_leftover_data_is_not_fresh,
        bootstrap_creates_installation_and_loadable_config,
        bootstrap_twice_is_noop,
        bootstrap_resumes_after_crash_in_fresh_install,
        bootstrap_refuses_partial_loss_hub_etc,
        bootstrap_refuses_partial_loss_secret,
        origin_change_rewrites_only_hub_toml,
        san_change_reissues_only_hub_cert,
        unreachable_database_is_named,
        failure_before_migrations_exits_3,
        failure_with_open_attempt_keeps_old_code,
        classify_refusal_writes_nothing,
        ownership_follows_worker_uid,
        survivors_are_not_a_fresh_install,
        stale_marker_does_not_hide_contradictions,
        crash_between_key_and_certificate_recovers,
        concurrent_runs_are_serialised,
        committed_database_is_backed_up_before_migrations,
        foreign_ca_key_is_refused,
        expired_certificates,
        private_key_permissions_are_repaired,
        ipv6_spellings_keep_the_certificate,
        no_connection_attempt_after_the_deadline,
        cli_refusals_are_one_line,
        worker_slot_created_once,
        worker_config_follows_opencode_providers,
        worker_delivery_recovers_by_rotation,
        worker_lost_volume_rotates,
        worker_revoked_stays_revoked,
        worker_conf_symlinks_are_not_followed,
        worker_conf_huge_leftovers_are_replaced,
        worker_repair_publishes_before_revoking,
        worker_repair_is_logged_without_the_token,
        signin_link_when_no_credential,
        no_signin_link_with_password,
        signin_link_after_origin_change,
        printed_recovery_command_runs,
    );
}

#[test]
fn environment_defaults_and_values() -> TestResult {
    let env = env_with(&[("CANTERLOT_ORIGIN", ""), ("CANTERLOT_GRPC_PUBLIC", "")])?;
    assert_eq!(env.origin.as_str(), "http://localhost:8480/");
    assert_eq!(env.tls, TlsMode::Off);
    assert_eq!(env.owner_login, "owner");
    assert_eq!(env.grpc_public, None);
    assert_eq!(env.upstream_subnet, "172.30.232.0/24".parse()?);
    assert_eq!(env.core_subnet, "172.30.233.0/24".parse()?);
    assert!(env.dictation);
    assert_eq!(
        env.speech_socket,
        Path::new("/run/canterlot-speech/speech.sock")
    );
    assert_eq!((env.worker_uid, env.worker_gid), (1000, 1000));
    assert_eq!(
        env.database.as_str(),
        "postgres://canterlot@postgres/canterlot"
    );
    assert_eq!(env.database_wait, Duration::from_secs(60));

    let env = env_with(&[
        ("CANTERLOT_ORIGIN", "https://Chat.Example.com:443/"),
        ("CANTERLOT_TLS", "acme"),
        ("CANTERLOT_OWNER_LOGIN", "admin"),
        ("CANTERLOT_GRPC_PUBLIC", "192.0.2.5:9443"),
        ("CANTERLOT_UPSTREAM_SUBNET", "198.51.100.16/28"),
        ("CANTERLOT_DICTATION", "off"),
        ("CANTERLOT_UID", "1001"),
        ("CANTERLOT_GID", "1002"),
    ])?;
    assert_eq!(
        env.origin.origin().ascii_serialization(),
        "https://chat.example.com"
    );
    assert_eq!(env.tls, TlsMode::Acme);
    assert_eq!(env.grpc_public.unwrap().to_string(), "192.0.2.5:9443");
    assert!(!env.dictation);
    assert_eq!((env.worker_uid, env.worker_gid), (1001, 1002));
    assert_eq!(
        caddy_upstream_ip(env.upstream_subnet),
        Some("198.51.100.26".parse::<IpAddr>()?)
    );
    for unsupported in ["192.0.2.0/29", "2001:db8::/64"] {
        assert_eq!(
            caddy_upstream_ip(unsupported.parse()?),
            None,
            "{unsupported}"
        );
    }
    // Правило десятого адреса только у `upstream`.
    let core = env_with(&[("CANTERLOT_CORE_SUBNET", "192.0.2.0/29")])?;
    assert_eq!(core.core_subnet, "192.0.2.0/29".parse()?);

    for (name, value) in [
        ("CANTERLOT_ORIGIN", "chat.example.com"),
        ("CANTERLOT_ORIGIN", "ftp://chat.example.com"),
        ("CANTERLOT_ORIGIN", "https://chat.example.com/app"),
        ("CANTERLOT_ORIGIN", "https://user@chat.example.com"),
        ("CANTERLOT_ORIGIN", "https://chat.exam\nple.com"),
        ("CANTERLOT_ORIGIN", "https://chat\t.example.com"),
        ("CANTERLOT_ORIGIN", "https://my_host.example.com"),
        ("CANTERLOT_TLS", "on"),
        ("CANTERLOT_OWNER_LOGIN", "a b"),
        ("CANTERLOT_GRPC_PUBLIC", "hub.example.internal"),
        ("CANTERLOT_UPSTREAM_SUBNET", "192.0.2.0/29"),
        ("CANTERLOT_UPSTREAM_SUBNET", "2001:db8::/64"),
        ("CANTERLOT_CORE_SUBNET", "x"),
        ("CANTERLOT_DICTATION", "maybe"),
        ("CANTERLOT_UID", "0"),
        ("CANTERLOT_GID", "-1"),
        // Не идентификаторы провайдеров, в том числе попытки дописать TOML.
        ("CANTERLOT_OPENCODE_PROVIDERS", "anthropic openrouter"),
        ("CANTERLOT_OPENCODE_PROVIDERS", "anthropic\"]\n[pi]"),
        ("CANTERLOT_OPENCODE_PROVIDERS", "openrouter/some-model"),
        ("CANTERLOT_OPENCODE_PROVIDERS", "-anthropic"),
    ] {
        let error = env_with(&[(name, value)]).expect_err(value).to_string();
        assert_eq!(
            error,
            format!("bootstrap failed at environment: invalid {name}")
        );
    }
    Ok(())
}

/// `provider_models` и `default_model` называют только `opencode-go` и провайдеров из
/// списка: иначе воркер не стартует (фильтр) или молча не покажет модель (выбор).
#[test]
fn opencode_model_settings_are_checked_against_the_providers() -> TestResult {
    let providers = ("CANTERLOT_OPENCODE_PROVIDERS", " openrouter, ,anthropic,");
    env_with(&[
        providers,
        (
            "CANTERLOT_OPENCODE_PROVIDER_MODELS",
            "openrouter=anthropic/*, openrouter=*:free,opencode-go=*",
        ),
        (
            "CANTERLOT_OPENCODE_DEFAULT_MODEL",
            "openrouter/anthropic/claude-sonnet-4.5",
        ),
    ])?;
    env_with(&[("CANTERLOT_OPENCODE_DEFAULT_MODEL", "opencode-go/some-model")])?;

    for (name, value) in [
        ("CANTERLOT_OPENCODE_PROVIDER_MODELS", "openrouter"),
        ("CANTERLOT_OPENCODE_PROVIDER_MODELS", "openrouter="),
        ("CANTERLOT_OPENCODE_PROVIDER_MODELS", "openrouter=gpt*mini"),
        ("CANTERLOT_OPENCODE_PROVIDER_MODELS", "openrouter=a\"b"),
        ("CANTERLOT_OPENCODE_PROVIDER_MODELS", "openai=*"),
        ("CANTERLOT_OPENCODE_DEFAULT_MODEL", "claude-sonnet"),
        ("CANTERLOT_OPENCODE_DEFAULT_MODEL", "anthropic/"),
        ("CANTERLOT_OPENCODE_DEFAULT_MODEL", "anthropic/a b"),
        ("CANTERLOT_OPENCODE_DEFAULT_MODEL", "anthropic/a\"\nb"),
        ("CANTERLOT_OPENCODE_DEFAULT_MODEL", "openai/some-model"),
    ] {
        let error = env_with(&[providers, (name, value)])
            .expect_err(value)
            .to_string();
        assert_eq!(
            error,
            format!("bootstrap failed at environment: invalid {name}")
        );
    }
    Ok(())
}

#[test]
fn hub_toml_says_it_is_regenerated_and_can_disable_dictation() -> TestResult {
    let env = env_with(&[
        ("CANTERLOT_DICTATION", "off"),
        ("CANTERLOT_RELEASE_CHECK", "off"),
        (
            "CANTERLOT_MODEL_BENCHMARKS_KEY_FILE",
            "/run/secrets/artificial-analysis/key",
        ),
    ])?;
    let text = render_hub_toml(&env, &AioPaths::default());
    assert!(text.starts_with("# Файл пересоздаётся при каждом запуске"));
    let value: toml::Value = toml::from_str(&text)?;
    assert_eq!(value["dictation"]["enabled"].as_bool(), Some(false));
    // Проверка выпусков выключается тем же способом: переменной в `.env`.
    assert_eq!(value["updates"]["check"].as_bool(), Some(false));
    // Том speech-run: служба compose-сборки создаёт сокет ровно здесь.
    assert_eq!(
        value["dictation"]["socket"].as_str(),
        Some("/run/canterlot-speech/speech.sock")
    );
    assert_eq!(
        value["manifest"].as_str(),
        Some("/etc/canterlot/manifest/installation.toml")
    );
    assert_eq!(
        value["http"]["proxy_secret_file"].as_str(),
        Some("/run/secrets/proxy/secret")
    );
    // Ключ Artificial Analysis необязателен: переменная задаёт файл, таблица без неё пуста.
    assert_eq!(
        value["model_benchmarks"]["key_file"].as_str(),
        Some("/run/secrets/artificial-analysis/key")
    );
    let plain: toml::Value =
        toml::from_str(&render_hub_toml(&env_with(&[])?, &AioPaths::default()))?;
    assert!(plain.get("model_benchmarks").is_none());
    Ok(())
}

/// Стенд подменяет GitHub локальным сервером выпусков: адрес приходит из `.env` и
/// попадает в `hub.toml`, где его читает хаб. Обычная установка строки не получает.
#[test]
fn hub_toml_points_the_release_check_at_the_configured_base() -> TestResult {
    let env = env_with(&[("CANTERLOT_RELEASE_BASE", "http://192.0.2.10:8081")])?;
    let text = render_hub_toml(&env, &AioPaths::default());
    let value: toml::Value = toml::from_str(&text)?;
    assert_eq!(
        value["updates"]["base"].as_str(),
        Some("http://192.0.2.10:8081")
    );
    assert_eq!(value["updates"]["check"].as_bool(), Some(true));

    let plain: toml::Value =
        toml::from_str(&render_hub_toml(&env_with(&[])?, &AioPaths::default()))?;
    assert!(plain["updates"].get("base").is_none());
    Ok(())
}

#[test]
fn release_base_must_be_an_http_url() -> TestResult {
    let error = env_with(&[("CANTERLOT_RELEASE_BASE", "file:///tmp/releases")])
        .expect_err("a file URL must be refused");
    assert_eq!(
        error.to_string(),
        "bootstrap failed at environment: invalid CANTERLOT_RELEASE_BASE"
    );
    Ok(())
}

/// Команда рассчитана на контейнер `init`: без root она не смогла бы раздать тома и
/// отказывается до первой записи.
#[test]
fn cli_bootstrap_requires_root() -> TestResult {
    if fs::metadata(tempfile::tempdir()?.path())?.uid() == 0 {
        eprintln!("skipped: cli_bootstrap_requires_root needs an unprivileged user");
        return Ok(());
    }
    for command in ["secrets", "run"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_canterlot-hub"))
            .args(["bootstrap", command])
            .env_clear()
            .output()?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr)?,
            format!("bootstrap failed at {command}: root_required\n")
        );
    }
    Ok(())
}

// Дамп перед миграцией и учёт попытки обновления. Эти случаи меняют схему, поэтому
// каждый берёт свою базу.

/// Миграции бинаря плюс тестовые: так выглядит обновление на следующий выпуск.
fn migrator_with(extra: &[(i64, &'static str)]) -> Migrator {
    let mut all = MIGRATOR.migrations.to_vec();
    for (version, sql) in extra {
        all.push(Migration::new(
            *version,
            "test".into(),
            MigrationType::Simple,
            (*sql).into_sql_str(),
            false,
        ));
    }
    Migrator::with_migrations(all)
}

const FIRST: (i64, &str) = (900_001, "create table aio_first (id int)");
const SECOND: (i64, &str) = (900_002, "create table aio_second (id int)");
const BROKEN_SECOND: (i64, &str) = (900_002, "select 1/0");

async fn upgrade(fx: &Fx, extra: &[(i64, &'static str)]) -> Result<(), BootstrapError> {
    run_steps_with(&fx.env, &fx.paths, &NoHooks, &migrator_with(extra)).await
}

/// Первая установка текущим бинарём.
async fn installed() -> (PgPool, Fx) {
    let pool = canterlot_hub::testkit::db().await;
    let fx = fx(&pool);
    bootstrap(&fx).await.unwrap();
    (pool, fx)
}

fn schema_of_binary() -> i64 {
    MIGRATOR
        .iter()
        .map(|migration| migration.version)
        .max()
        .unwrap()
}

/// Всё, что лежит в `backups`, кроме записи о попытке.
fn dumps(fx: &Fx) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(&fx.paths.backups)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "attempt.json")
        .collect();
    names.sort();
    names
}

fn attempt(fx: &Fx) -> serde_json::Value {
    let text = fs::read_to_string(fx.paths.backups.join("attempt.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

async fn has_table(pool: &PgPool, table: &str) -> bool {
    sqlx::query_scalar("select to_regclass($1) is not null")
        .bind(table)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Оглавление дампа тем же `pg_restore`, которым пользуется `bootstrap`.
fn table_of_contents(fx: &Fx, dump: &str) -> String {
    let tool = &fx.env.pg_tools.pg_restore;
    let output = std::process::Command::new(&tool[0])
        .args(&tool[1..])
        .arg("--list")
        .stdin(fs::File::open(fx.paths.backups.join(dump)).unwrap())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
async fn backup_before_migration_verified() -> TestResult {
    let (pool, fx) = installed().await;
    assert!(dumps(&fx).is_empty(), "nothing to migrate, nothing to dump");
    upgrade(&fx, &[FIRST]).await?;

    let from = schema_of_binary();
    let files = dumps(&fx);
    assert_eq!(files.len(), 1, "{files:?}");
    let name = &files[0];
    let stamp = name
        .strip_prefix(&format!("pre-{from}-to-900001-"))
        .and_then(|rest| rest.strip_suffix(".dump"))
        .unwrap_or_else(|| panic!("unexpected dump name {name}"));
    chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%SZ")?;
    let mode = fs::metadata(fx.paths.backups.join(name))?
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(
        attempt(&fx),
        serde_json::json!({
            "from": from.to_string(),
            "to": "900001",
            "dump": name,
            "state": "migrating",
        })
    );
    let contents = table_of_contents(&fx, name);
    assert!(contents.contains("_sqlx_migrations"), "{contents}");
    assert!(
        !contents.contains("aio_first"),
        "dumped after the migration"
    );
    assert!(has_table(&pool, "aio_first").await);
    Ok(())
}

/// Живой клиент в базе — это старый хаб: `init` отказывает до дампа и миграций.
#[tokio::test]
async fn live_client_blocks_the_update_before_the_dump() -> TestResult {
    let (pool, fx) = installed().await;
    // Как у хаба прежних выпусков: имя не задано. Оно и не должно спасать от отказа.
    let unnamed = (*pool.connect_options()).clone().application_name("");
    let foreign = sqlx::PgConnection::connect_with(&unnamed).await?;

    let error = upgrade(&fx, &[FIRST]).await.unwrap_err().to_string();
    assert!(error.starts_with("hub_still_running:"), "{error}");
    assert!(
        error.contains("unnamed pid="),
        "the refusal does not name the client: {error}"
    );
    assert!(
        !has_table(&pool, "aio_first").await,
        "migrated over a live client"
    );
    assert!(
        dumps(&fx).is_empty(),
        "dumped over a live client: {:?}",
        dumps(&fx)
    );
    assert!(!fx.paths.backups.join("attempt.json").exists());
    assert!(!fx.paths.attempt_copy().exists());

    // Новый хаб называет себя, и отказ называет его же.
    foreign.close().await?;
    let named = (*pool.connect_options())
        .clone()
        .application_name("canterlot-hub");
    let foreign = sqlx::PgConnection::connect_with(&named).await?;
    let error = upgrade(&fx, &[FIRST]).await.unwrap_err().to_string();
    assert!(error.contains("canterlot-hub"), "{error}");
    assert!(!has_table(&pool, "aio_first").await);

    // Без чужого соединения обновление идёт как раньше.
    foreign.close().await?;
    upgrade(&fx, &[FIRST]).await?;
    assert!(has_table(&pool, "aio_first").await);
    assert_eq!(dumps(&fx).len(), 1, "{:?}", dumps(&fx));
    Ok(())
}

/// `up -d` без миграций (например, после правки `.env`) пересоздаёт `init` при живом хабе:
/// ограда не должна мешать, ведь dump и schema не трогаются.
#[tokio::test]
async fn live_client_does_not_block_a_restart_without_migrations() -> TestResult {
    let (pool, fx) = installed().await;
    let live = (*pool.connect_options())
        .clone()
        .application_name("canterlot-hub");
    let foreign = sqlx::PgConnection::connect_with(&live).await?;

    bootstrap(&fx).await?;
    assert!(dumps(&fx).is_empty(), "{:?}", dumps(&fx));
    assert!(!fx.paths.backups.join("attempt.json").exists());
    foreign.close().await?;
    Ok(())
}

/// Обрезан хвост данных: оглавление читается, и отличить дамп можно только полным чтением.
///
/// `pg_dump` пишет здесь в канал: тогда архив — оглавление и за ним данные. В файл напрямую он
/// после данных кладёт вторую копию оглавления, и отрезанный от неё хвост ничего не теряет.
#[tokio::test]
async fn truncated_dump_rejected() -> TestResult {
    let (pool, mut fx) = installed().await;
    let cut = "t=$(mktemp) && \"$@\" | cat >\"$t\" && head -c $(($(stat -c %s \"$t\") - 200)) \"$t\"; \
               code=$?; rm -f \"$t\"; exit $code";
    let mut tool = vec!["sh".to_owned(), "-c".into(), cut.into(), "sh".into()];
    tool.extend(fx.env.pg_tools.pg_dump.clone());
    fx.env.pg_tools.pg_dump = tool;
    // Коды выхода pg_restore: оглавление обязано пройти, отказ — только на полном чтении.
    let log = fx._dir.path().join("pg_restore.log");
    let record = "log=$1; shift; \"$@\"; code=$?; for last; do :; done; \
                  echo \"$last $code\" >>\"$log\"; exit $code";
    let mut tool = ["sh", "-c", record, "sh"].map(String::from).to_vec();
    tool.push(log.display().to_string());
    tool.extend(fx.env.pg_tools.pg_restore.clone());
    fx.env.pg_tools.pg_restore = tool;

    let error = upgrade(&fx, &[FIRST]).await.unwrap_err().to_string();
    assert_eq!(
        error,
        "bootstrap failed at backup: pg_restore_failed status=1"
    );
    // Тот же отказ дал бы и сбой на оглавлении: оно прошло, не прошло только полное чтение.
    assert_eq!(fs::read_to_string(&log)?, "--list 0\n/dev/null 1\n");
    assert!(dumps(&fx).is_empty(), "{:?}", dumps(&fx));
    assert!(!fx.paths.backups.join("attempt.json").exists());
    assert!(
        !has_table(&pool, "aio_first").await,
        "migrated without a dump"
    );
    Ok(())
}

#[tokio::test]
async fn failed_dump_stops_the_migration() -> TestResult {
    let (pool, mut fx) = installed().await;
    fx.env.pg_tools.pg_dump = vec!["false".into()];
    let error = upgrade(&fx, &[FIRST]).await.unwrap_err().to_string();
    assert_eq!(error, "bootstrap failed at backup: pg_dump_failed status=1");
    assert!(dumps(&fx).is_empty());
    assert!(!has_table(&pool, "aio_first").await);
    Ok(())
}

#[tokio::test]
async fn retry_after_second_migration_failure_keeps_original_dump() -> TestResult {
    let (pool, mut fx) = installed().await;
    let error = upgrade(&fx, &[FIRST, BROKEN_SECOND]).await.unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("bootstrap failed at migrations:"),
        "{error}"
    );
    assert!(
        has_table(&pool, "aio_first").await,
        "the first one is applied"
    );
    let original = dumps(&fx);
    assert_eq!(original.len(), 1);
    let bytes = fs::read(fx.paths.backups.join(&original[0]))?;
    let record = attempt(&fx);

    // Повтор не вправе снимать новый дамп: нерабочий pg_dump это доказывает.
    fx.env.pg_tools.pg_dump = vec!["false".into()];
    upgrade(&fx, &[FIRST, BROKEN_SECOND]).await.unwrap_err();
    assert_eq!(dumps(&fx), original);
    assert_eq!(attempt(&fx), record);

    // Исправленный выпуск идёт по той же попытке: откатываться нужно к исходной схеме.
    upgrade(&fx, &[FIRST, SECOND, (900_003, "select 1")]).await?;
    assert_eq!(dumps(&fx), original);
    assert_eq!(fs::read(fx.paths.backups.join(&original[0]))?, bytes);
    assert_eq!(attempt(&fx)["from"], record["from"]);
    assert_eq!(attempt(&fx)["dump"], record["dump"]);
    assert_eq!(attempt(&fx)["to"], "900003");
    assert!(has_table(&pool, "aio_second").await);
    Ok(())
}

/// Миграции начались: частично применённая схема означает, что возврат прежних файлов делу
/// не поможет.
#[tokio::test]
async fn failure_in_migrations_keeps_old_code() -> TestResult {
    let (_pool, fx) = installed().await;
    let error = upgrade(&fx, &[(900_001, "select 1/0")]).await.unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("bootstrap failed at migrations:"),
        "{error}"
    );
    assert!(error.reached_migrations());
    assert_eq!(exit(&error, &fx), 1);
    Ok(())
}

/// Прежний хаб поработал между попытками: в базе появились записи, которых нет в дампе.
#[tokio::test]
async fn successful_start_ends_the_attempt() -> TestResult {
    let (_pool, fx) = installed().await;
    upgrade(&fx, &[(900_001, "select 1/0")]).await.unwrap_err();
    let first = dumps(&fx);
    record_start(&fx.paths.started_marker(), schema_of_binary())?;
    upgrade(&fx, &[FIRST]).await?;
    let both = dumps(&fx);
    assert_eq!(both.len(), 2, "{both:?}");
    assert!(both.contains(&first[0]));
    assert_ne!(attempt(&fx)["dump"], first[0].as_str());
    assert!(
        !fx.paths.started_marker().exists(),
        "a marker older than the attempt must not finish it"
    );
    Ok(())
}

#[tokio::test]
async fn lost_dump_of_a_half_done_attempt_is_refused() -> TestResult {
    let (pool, fx) = installed().await;
    upgrade(&fx, &[FIRST, BROKEN_SECOND]).await.unwrap_err();
    fs::remove_file(fx.paths.backups.join(&dumps(&fx)[0]))?;
    let error = upgrade(&fx, &[FIRST, SECOND])
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.starts_with("bootstrap failed at backup: backup_unusable"),
        "{error}"
    );
    assert!(
        error.ends_with("see docs/deploy/compose.md#restore"),
        "{error}"
    );
    assert!(
        dumps(&fx).is_empty(),
        "no snapshot of an intermediate schema"
    );
    assert!(!has_table(&pool, "aio_second").await);
    Ok(())
}

/// Первая из двух миграций прошла, вторая упала, а том `backups` (или только запись о
/// попытке) пропал. Повтор не вправе принять промежуточную схему за исходную и снять с неё
/// «проверенный» дамп: откатываться тогда было бы не к чему.
#[tokio::test]
async fn lost_backups_of_a_half_done_attempt_are_refused() -> TestResult {
    let (pool, fx) = installed().await;
    upgrade(&fx, &[FIRST, BROKEN_SECOND]).await.unwrap_err();
    let original = dumps(&fx)[0].clone();
    fs::remove_dir_all(&fx.paths.backups)?;
    for _ in 0..2 {
        let error = upgrade(&fx, &[FIRST, SECOND])
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(&format!(
                "bootstrap failed at backup: backup_unusable dump={original} "
            )),
            "{error}"
        );
        assert!(
            error.ends_with("see docs/deploy/compose.md#restore"),
            "{error}"
        );
        assert!(dumps(&fx).is_empty(), "{:?}", dumps(&fx));
        assert!(!has_table(&pool, "aio_second").await);
    }
    Ok(())
}

/// Пропала только запись в `backups`, а дамп цел: повтор берёт его, а не снимает новый.
#[tokio::test]
async fn lost_attempt_record_keeps_the_original_dump() -> TestResult {
    let (_pool, mut fx) = installed().await;
    upgrade(&fx, &[FIRST, BROKEN_SECOND]).await.unwrap_err();
    let original = dumps(&fx);
    let record = attempt(&fx);
    fs::remove_file(fx.paths.backups.join("attempt.json"))?;
    fx.env.pg_tools.pg_dump = vec!["false".into()];
    upgrade(&fx, &[FIRST, SECOND]).await?;
    assert_eq!(dumps(&fx), original);
    assert_eq!(attempt(&fx)["from"], record["from"]);
    assert_eq!(attempt(&fx)["dump"], record["dump"]);
    Ok(())
}

/// Оконченная попытка потерей `backups` следующему обновлению не мешает.
#[tokio::test]
async fn lost_backups_after_a_successful_start_do_not_block() -> TestResult {
    let (pool, fx) = installed().await;
    upgrade(&fx, &[FIRST]).await?;
    record_start(&fx.paths.started_marker(), 900_001)?;
    upgrade(&fx, &[FIRST]).await?;
    fs::remove_dir_all(&fx.paths.backups)?;
    upgrade(&fx, &[FIRST, SECOND]).await?;
    assert_eq!(dumps(&fx).len(), 1);
    assert!(has_table(&pool, "aio_second").await);
    Ok(())
}

/// Чистка трогает только имена, которые составил сам `bootstrap`: копия, названная
/// человеком, остаётся, даже если оканчивается временем.
#[tokio::test]
async fn prune_leaves_manually_named_dumps() -> TestResult {
    let (_pool, fx) = installed().await;
    let manual = [
        "pre-manual-20200101T000000Z.dump",
        "pre-upgrade-to-new-host-20200101T000000Z.dump",
        "pre-1-to-2-keep-20200101T000000Z.dump",
        "pre-1-to--20200101T000000Z.dump",
        "pre-+1-to-2-20200101T000000Z.dump",
        "pre-1-to-2-202011T000Z.dump",
    ];
    let old = (1..=6).map(|day| format!("pre-1-to-2-2026010{day}T000000Z.dump"));
    for name in manual.map(String::from).into_iter().chain(old) {
        fs::write(fx.paths.backups.join(name), "old")?;
    }
    upgrade(&fx, &[FIRST]).await?;
    record_start(&fx.paths.started_marker(), 900_001)?;
    upgrade(&fx, &[FIRST]).await?;
    let kept = dumps(&fx);
    for name in manual {
        assert!(kept.iter().any(|kept| kept == name), "{name}: {kept:?}");
    }
    assert_eq!(kept.len(), manual.len() + 5, "{kept:?}");
    Ok(())
}

#[tokio::test]
async fn prune_only_after_successful_start() -> TestResult {
    let (_pool, fx) = installed().await;
    let old: Vec<String> = (1..=6)
        .map(|day| format!("pre-{}-to-{}-2026010{day}T000000Z.dump", 10 - day, 11 - day))
        .collect();
    for name in &old {
        fs::write(fx.paths.backups.join(name), "old")?;
    }
    upgrade(&fx, &[FIRST]).await?;
    assert_eq!(dumps(&fx).len(), 7);
    // Миграции прошли, но хаб не стартовал: старые дампы остаются.
    upgrade(&fx, &[FIRST]).await?;
    assert_eq!(dumps(&fx).len(), 7);
    assert_eq!(attempt(&fx)["state"], "migrating");

    record_start(&fx.paths.started_marker(), 900_001)?;
    upgrade(&fx, &[FIRST]).await?;
    assert_eq!(attempt(&fx)["state"], "complete");
    let kept = dumps(&fx);
    assert_eq!(kept.len(), 5, "{kept:?}");
    assert!(kept.contains(&attempt(&fx)["dump"].as_str().unwrap().to_owned()));
    // Порядок по времени в имени, а не по версиям в начале имени.
    for name in &old[..2] {
        assert!(!kept.contains(name), "{kept:?}");
    }
    for name in &old[2..] {
        assert!(kept.contains(name), "{kept:?}");
    }
    Ok(())
}

/// Конфиг, написанный `bootstrap`, на свободных портах loopback.
fn serving_config(fx: &Fx) -> std::path::PathBuf {
    let text = fs::read_to_string(fx.paths.hub_toml())
        .unwrap()
        .replace("\"0.0.0.0:7443\"", "\"127.0.0.1:0\"")
        .replace("\"0.0.0.0:8080\"", "\"127.0.0.1:0\"");
    let path = fx._dir.path().join("serving.toml");
    fs::write(&path, text).unwrap();
    path
}

/// `serve` с конфигом `config`, пока в журнале не встретится `needle` или процесс не выйдет:
/// строки журнала и сам процесс, чтобы он жил, пока тест на него смотрит.
async fn serve_until(
    config: &Path,
    needle: &str,
) -> std::io::Result<(Vec<String>, tokio::process::Child)> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut hub = tokio::process::Command::new(env!("CARGO_BIN_EXE_canterlot-hub"))
        .args(["serve", "--config"])
        .arg(config)
        .env_clear()
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut lines = BufReader::new(hub.stderr.take().unwrap()).lines();
    let seen = tokio::time::timeout(Duration::from_secs(60), async {
        let mut seen = Vec::new();
        while let Some(line) = lines.next_line().await? {
            let found = line.contains(needle);
            seen.push(line);
            if found {
                break;
            }
        }
        Ok::<_, std::io::Error>(seen)
    })
    .await??;
    Ok((seen, hub))
}

/// `serve` пишет отметку, по которой следующий `bootstrap` закрывает попытку обновления.
#[tokio::test]
async fn serve_records_successful_start() -> TestResult {
    let (_pool, fx) = installed().await;
    let (seen, mut hub) = serve_until(&serving_config(&fx), "start_recorded").await?;
    assert!(
        seen.last()
            .is_some_and(|line| line.contains("start_recorded")),
        "{seen:?}"
    );
    assert_eq!(
        fs::read_to_string(fx.paths.started_marker())?,
        format!("{}\n", schema_of_binary())
    );
    hub.kill().await?;
    Ok(())
}

#[tokio::test]
async fn installer_serve_reconciles_external_record_before_seeding() -> TestResult {
    let (pool, fx) = installed().await;
    let owner: Uuid = sqlx::query_scalar("select owner_id from installation")
        .fetch_one(&pool)
        .await?;
    sqlx::query("update owners set presets_seeded_at=null where id=$1")
        .bind(owner)
        .execute(&pool)
        .await?;
    let root = fx._dir.path();
    let hub_dir = root.join("hub");
    fs::create_dir_all(hub_dir.join("attachments"))?;
    fs::write(
        hub_dir.join("maintenance-external-operation.json"),
        b"{corrupt",
    )?;
    let original = fs::read_to_string(fx.paths.hub_toml())?;
    let old_blob = format!(
        "blob_dir = {}",
        toml::Value::String(
            fx.paths
                .data
                .join("attachments")
                .to_string_lossy()
                .into_owned()
        )
    );
    let new_blob = format!(
        "blob_dir = {}",
        toml::Value::String(hub_dir.join("attachments").to_string_lossy().into_owned())
    );
    let text = original
        .replace(&old_blob, &new_blob)
        .replace("\"0.0.0.0:7443\"", "\"127.0.0.1:0\"")
        .replace("\"0.0.0.0:8080\"", "\"127.0.0.1:0\"");
    assert!(text.contains(&new_blob), "{text}");
    let deployment = text.find("[deployment]").expect("deployment table");
    let mut installer = text[..deployment].to_owned();
    installer.push_str("[deployment]\nkind = \"installer\"\n");
    let config = root.join("installer-serving.toml");
    fs::write(&config, installer)?;
    let parsed = HubConfig::load(&config)?;
    assert_eq!(parsed.deployment.kind, DeploymentKind::Installer);
    assert_eq!(parsed.deployment.started_file, None);

    let output = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_canterlot-hub"))
            .args(["serve", "--config"])
            .arg(&config)
            .env_clear()
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert_eq!(
        stderr.lines().last(),
        Some("maintenance_startup_record_corrupt"),
        "{stderr}"
    );
    let seeded: bool =
        sqlx::query_scalar("select presets_seeded_at is not null from owners where id=$1")
            .bind(owner)
            .fetch_one(&pool)
            .await?;
    assert!(!seeded, "startup seeded presets before reconciliation");
    assert!(!fx.paths.started_marker().exists());
    Ok(())
}

/// Занятый порт gRPC или негодный TLS роняют `serve` уже после настройки HTTP. Отметка,
/// записанная раньше, дала бы следующему `bootstrap` закрыть попытку и убрать дампы, хотя
/// хаб ни разу не обслуживал.
#[tokio::test]
async fn start_is_not_recorded_when_grpc_cannot_serve() -> TestResult {
    let (_pool, fx) = installed().await;
    let refuses = |config: &Path| -> TestResult {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_canterlot-hub"))
            .args(["serve", "--config"])
            .arg(config)
            .env_clear()
            .output()?;
        assert!(!output.status.success());
        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(stderr.lines().last(), Some("grpc_server_error"), "{stderr}");
        assert!(
            !fx.paths.started_marker().exists(),
            "recorded a start that failed: {stderr}"
        );
        Ok(())
    };

    let busy = std::net::TcpListener::bind("127.0.0.1:0")?;
    let config = serving_config(&fx);
    let text = fs::read_to_string(&config)?.replacen(
        "grpc_listen = \"127.0.0.1:0\"",
        &format!("grpc_listen = \"{}\"", busy.local_addr()?),
        1,
    );
    assert!(text.contains(&busy.local_addr()?.to_string()), "{text}");
    fs::write(&config, text)?;
    refuses(&config)?;

    let key = fx.paths.tls_dir().join("hub.key");
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600))?;
    fs::write(&key, "not a key")?;
    refuses(&serving_config(&fx))?;
    Ok(())
}

/// Убирает из базы только миграцию 0196 «управление машинами»: снимает созданные
/// ею триггеры, функции и колонки и затем её запись в журнале, оставляя прочие
/// применённые миграции, в том числе более поздние независимые, на месте.
/// Без CASCADE и без остатка применённой миграции, иначе это была бы полуснятая
/// схема, а не настоящее ожидающее обновление.
async fn forget_machine_management(pool: &PgPool) {
    sqlx::raw_sql(
        "drop trigger machine_access_revision on machine_credentials;
         drop trigger machine_card_revision on machines;
         drop function bump_machine_access_revision();
         drop function bump_machine_card_revision();
         alter table machines
             drop column archived,
             drop column management_revision;
         delete from _sqlx_migrations
             where version = 196 and description = 'machine management';",
    )
    .execute(pool)
    .await
    .unwrap();
}

/// Объекты миграции 0196 и её строка в журнале: по ним видно и полное применение,
/// и полный откат перед ожидающим запуском.
async fn machine_management_objects(pool: &PgPool) -> Vec<(&'static str, bool)> {
    let present: (bool, bool, bool, bool, bool, bool, bool) = sqlx::query_as(
        "select
            exists(select 1 from information_schema.columns
              where table_schema = current_schema() and table_name = 'machines'
                and column_name = 'archived'),
            exists(select 1 from information_schema.columns
              where table_schema = current_schema() and table_name = 'machines'
                and column_name = 'management_revision'),
            exists(select 1 from pg_trigger t
              join pg_class c on c.oid = t.tgrelid
              join pg_namespace n on n.oid = c.relnamespace
              where n.nspname = current_schema() and c.relname = 'machines'
                and t.tgname = 'machine_card_revision' and not t.tgisinternal),
            exists(select 1 from pg_trigger t
              join pg_class c on c.oid = t.tgrelid
              join pg_namespace n on n.oid = c.relnamespace
              where n.nspname = current_schema() and c.relname = 'machine_credentials'
                and t.tgname = 'machine_access_revision' and not t.tgisinternal),
            to_regprocedure('bump_machine_card_revision()') is not null,
            to_regprocedure('bump_machine_access_revision()') is not null,
            exists(select 1 from _sqlx_migrations
              where version = 196 and description = 'machine management' and success)",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    vec![
        ("machines.archived", present.0),
        ("machines.management_revision", present.1),
        ("trigger machine_card_revision", present.2),
        ("trigger machine_access_revision", present.3),
        ("function bump_machine_card_revision", present.4),
        ("function bump_machine_access_revision", present.5),
        ("migration 196 machine management", present.6),
    ]
}

async fn assert_machine_management(pool: &PgPool, applied: bool, context: &str) {
    let state = machine_management_objects(pool).await;
    let expected: Vec<(&'static str, bool)> =
        state.iter().map(|(name, _)| (*name, applied)).collect();
    assert_eq!(state, expected, "{context}");
    let rows: i64 = sqlx::query_scalar("select count(*) from _sqlx_migrations where version = 196")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        rows,
        i64::from(applied),
        "{context}: migration 196 row must exist only as one applied row"
    );
}

/// В compose миграции делает только `init`: он сначала снимает и проверяет дамп. Хаб,
/// запущенный напрямую на прежней схеме (в том числе после неудачного `init`), обошёл бы это.
/// Установщик и ручной запуск по-прежнему мигрируют из `serve`.
#[tokio::test]
async fn compose_serve_leaves_pending_migrations_to_init() -> TestResult {
    let (pool, fx) = installed().await;
    assert_machine_management(&pool, true, "after installation").await;
    forget_machine_management(&pool).await;
    assert_machine_management(&pool, false, "before compose serve").await;
    let from: i64 = sqlx::query_scalar("select max(version) from _sqlx_migrations")
        .fetch_one(&pool)
        .await?;
    let rows: i64 = sqlx::query_scalar("select count(*) from _sqlx_migrations where version = 196")
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 0, "migration 196 row must be absent entirely");
    let schema = canterlot_hub::db::schema_state(&pool, &MIGRATOR).await?;
    assert!(schema.pending, "migration 196 must be pending: {schema:?}");
    assert_eq!(
        (schema.from, schema.to),
        (from, schema_of_binary()),
        "pending diagnostic must use the applied bounds"
    );
    let compose = serving_config(&fx);
    let (seen, mut hub) = serve_until(&compose, "migrations_applied").await?;
    assert_machine_management(&pool, false, "after compose serve refusal").await;
    assert!(!hub.wait().await?.success());
    assert_eq!(
        seen.last().map(String::as_str),
        Some(
            format!(
                "pending_migrations from={from} to={}; run the init service first \
                 (docker compose up -d); see docs/deploy/compose.md#restore",
                schema_of_binary()
            )
            .as_str()
        ),
        "{seen:?}"
    );
    assert!(!fx.paths.started_marker().exists());

    let text = fs::read_to_string(&compose)?;
    let manual = text[..text.find("[deployment]").unwrap()].to_owned();
    let installer = text.replace("kind = \"compose\"", "kind = \"installer\"");
    assert_ne!(installer, text);
    for (kind, text) in [("manual", manual), ("installer", installer)] {
        let config = fx._dir.path().join(format!("{kind}.toml"));
        fs::write(&config, text)?;
        let (seen, mut hub) = serve_until(&config, "migrations_applied").await?;
        let applied = format!("{kind}: {seen:?}");
        assert_machine_management(&pool, true, &applied).await;
        hub.kill().await?;
        forget_machine_management(&pool).await;
        let reset = format!("after resetting {kind}");
        assert_machine_management(&pool, false, &reset).await;
    }
    Ok(())
}

#[tokio::test]
async fn compose_config_names_the_deployment() -> TestResult {
    let (_pool, fx) = installed().await;
    let config = HubConfig::load(fx.paths.hub_toml())?;
    assert_eq!(config.deployment.kind, DeploymentKind::Compose);
    assert_eq!(
        config.deployment.started_file,
        Some(fx.paths.started_marker())
    );

    // Без таблицы установка считается ручной, а отметку писать некуда.
    let text = fs::read_to_string(fx.paths.hub_toml())?;
    let bare = &text[..text.find("[deployment]").unwrap()];
    let path = fx._dir.path().join("manual.toml");
    fs::write(&path, bare)?;
    let config = HubConfig::load(&path)?;
    assert_eq!(config.deployment.kind, DeploymentKind::Manual);
    assert_eq!(config.deployment.started_file, None);
    Ok(())
}

/// База, мигрированная выпуском новее этого бинаря: ни `bootstrap`, ни `serve` её не
/// трогают и называют обе версии схемы.
#[tokio::test]
async fn older_binary_refuses() -> TestResult {
    let (pool, fx) = installed().await;
    upgrade(&fx, &[FIRST]).await?;
    let (from, to) = (900_001, schema_of_binary());
    let versions = format!("schema_newer_than_binary from={from} to={to}");
    let before = files(&fx);

    let error = bootstrap(&fx).await.unwrap_err().to_string();
    assert_eq!(
        error,
        format!("bootstrap failed at schema: {versions}; see docs/deploy/compose.md#restore")
    );
    assert_eq!(files(&fx), before, "a refusal must not change any volume");

    let serve = |config: &Path| {
        std::process::Command::new(env!("CARGO_BIN_EXE_canterlot-hub"))
            .args(["serve", "--config"])
            .arg(config)
            .env_clear()
            .output()
    };
    let compose = serving_config(&fx);
    let text = fs::read_to_string(&compose)?;
    let manual = fx._dir.path().join("manual.toml");
    fs::write(&manual, &text[..text.find("[deployment]").unwrap()])?;
    for (config, line) in [
        (
            &compose,
            format!("{versions}; see docs/deploy/compose.md#restore"),
        ),
        (&manual, versions.clone()),
    ] {
        let output = serve(config)?;
        assert!(!output.status.success());
        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(stderr.lines().last(), Some(line.as_str()), "{stderr}");
    }
    assert!(!fx.paths.started_marker().exists());
    assert_eq!(count(&pool, "aio_first").await, 0);
    Ok(())
}

/// Прежний хаб перезапустился, пока `init` обновлял: его отметка относится к схеме, с
/// которой база уже ушла, и не разрешает снять дамп промежуточной.
#[tokio::test]
async fn start_on_a_left_schema_keeps_the_attempt() -> TestResult {
    let (_pool, mut fx) = installed().await;
    upgrade(&fx, &[FIRST, BROKEN_SECOND]).await.unwrap_err();
    let original = dumps(&fx);
    record_start(&fx.paths.started_marker(), schema_of_binary())?;
    fx.env.pg_tools.pg_dump = vec!["false".into()];
    upgrade(&fx, &[FIRST, SECOND]).await?;
    assert_eq!(dumps(&fx), original);
    Ok(())
}

/// Базу вернули на схему старше той, с которой начиналась попытка: её дамп не про эту базу.
#[tokio::test]
async fn database_behind_the_attempt_is_dumped_anew() -> TestResult {
    let (_pool, fx) = installed().await;
    upgrade(&fx, &[(900_001, "select 1/0")]).await.unwrap_err();
    let first = dumps(&fx);
    let mut record = attempt(&fx);
    record["from"] = "900000".into();
    for path in [
        fx.paths.backups.join("attempt.json"),
        fx.paths.attempt_copy(),
    ] {
        fs::write(path, record.to_string())?;
    }
    upgrade(&fx, &[FIRST]).await?;
    assert_eq!(dumps(&fx).len(), 2);
    assert_ne!(attempt(&fx)["dump"], first[0].as_str());
    assert_eq!(attempt(&fx)["from"], schema_of_binary().to_string());
    Ok(())
}
