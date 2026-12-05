use std::{
    collections::BTreeMap, fs, net::IpAddr, os::unix::fs::MetadataExt, panic::AssertUnwindSafe,
    path::Path, time::Duration,
};

use canterlot_hub::{
    bootstrap::{
        AioPaths, BootstrapEnv, BootstrapError, BrokenReason, InstallState, NoHooks, Step,
        StepHooks, TlsMode, caddy_upstream_ip, classify, create_secrets, render_hub_toml,
        run_steps,
    },
    config::HubConfig,
};
use futures_util::FutureExt;
use sqlx::{ConnectOptions, PgPool};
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
    before.remove("etc/hub/hub.toml");
    after.remove("etc/hub/hub.toml");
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
    let new = env_with(&[("CANTERLOT_GRPC_PUBLIC", "hub.example.internal:7443")])?;
    fx.env.grpc_public = new.grpc_public;
    bootstrap(&fx).await?;
    let after = files(&fx);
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
    fs::write(fx.paths.worker_conf.join("probe"), "x")?;
    fx.env.worker_uid = 1001;
    fx.env.worker_gid = 1002;
    bootstrap(&fx).await?;
    let owner = |path: &Path| {
        let meta = fs::metadata(path).unwrap();
        (meta.uid(), meta.gid())
    };
    assert_eq!(owner(&fx.paths.worker_conf), (1001, 1002));
    assert_eq!(owner(&fx.paths.worker_conf.join("probe")), (1001, 1002));
    assert_eq!(owner(&fx.paths.hub_toml()), (980, 980));
    assert_eq!(owner(&fx.paths.database_url_file()), (980, 980));
    assert_eq!(owner(&fx.paths.data), (980, 980));
    assert_eq!(owner(&fx.paths.proxy_secret_file()), (980, 980));
    assert_eq!(owner(&fx.paths.tls_dir().join("ca.key")), (0, 0));
    Ok(())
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
        ownership_follows_worker_uid,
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
        "198.51.100.26".parse::<IpAddr>()?
    );

    for (name, value) in [
        ("CANTERLOT_ORIGIN", "chat.example.com"),
        ("CANTERLOT_ORIGIN", "ftp://chat.example.com"),
        ("CANTERLOT_ORIGIN", "https://chat.example.com/app"),
        ("CANTERLOT_ORIGIN", "https://user@chat.example.com"),
        ("CANTERLOT_TLS", "on"),
        ("CANTERLOT_OWNER_LOGIN", "a b"),
        ("CANTERLOT_GRPC_PUBLIC", "hub.example.internal"),
        ("CANTERLOT_UPSTREAM_SUBNET", "192.0.2.0/29"),
        ("CANTERLOT_UPSTREAM_SUBNET", "2001:db8::/64"),
        ("CANTERLOT_CORE_SUBNET", "x"),
        ("CANTERLOT_DICTATION", "maybe"),
        ("CANTERLOT_UID", "0"),
        ("CANTERLOT_GID", "-1"),
    ] {
        let error = env_with(&[(name, value)]).expect_err(value).to_string();
        assert_eq!(
            error,
            format!("bootstrap failed at environment: invalid {name}")
        );
    }
    Ok(())
}

#[test]
fn hub_toml_says_it_is_regenerated_and_can_disable_dictation() -> TestResult {
    let env = env_with(&[("CANTERLOT_DICTATION", "off")])?;
    let text = render_hub_toml(&env, &AioPaths::default());
    assert!(text.starts_with("# Файл пересоздаётся при каждом запуске"));
    let value: toml::Value = toml::from_str(&text)?;
    assert_eq!(value["dictation"]["enabled"].as_bool(), Some(false));
    assert_eq!(
        value["manifest"].as_str(),
        Some("/etc/canterlot/manifest/installation.toml")
    );
    assert_eq!(
        value["http"]["proxy_secret_file"].as_str(),
        Some("/run/secrets/proxy/secret")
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
