//! Договор all-in-one установки: то, что `canterlot-hub bootstrap` кладёт в `worker-conf`,
//! воркер читает своим загрузчиком конфига и своим чтением токена.

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use canterlot_hub::bootstrap::{AioPaths, BootstrapEnv, NoHooks, create_secrets, run_steps};
use sqlx::ConnectOptions;

#[tokio::test]
async fn compose_delivery_is_a_loadable_worker_config() {
    let pool = canterlot_hub::testkit::db().await;
    let dir = tempfile::tempdir().unwrap();
    let paths = AioPaths::under(dir.path());
    for volume in [&paths.pg_secret, &paths.proxy_secret, &paths.pg_data] {
        fs::create_dir_all(volume).unwrap();
    }
    let mut url = url::Url::parse(pool.connect_options().to_url_lossy().as_str()).unwrap();
    let password = url.password().unwrap_or("canterlot").to_owned();
    url.set_password(None).unwrap();
    fs::write(paths.pg_password_file(), password).unwrap();
    create_secrets(&paths).unwrap();
    // Выбор моделей OpenCode приходит из `.env`; загрузчик воркера проверяет фильтр сам.
    let mut env = BootstrapEnv::from_lookup(|name| {
        let value = match name {
            "CANTERLOT_OPENCODE_PROVIDERS" => "openrouter,local.llm",
            "CANTERLOT_OPENCODE_PROVIDER_MODELS" => {
                "openrouter=anthropic/*,local.llm=*,openrouter=*:free,opencode-go=*mini*"
            }
            "CANTERLOT_OPENCODE_DEFAULT_MODEL" => "openrouter/anthropic/claude-sonnet-4.5",
            _ => return None,
        };
        Some(value.to_owned())
    })
    .unwrap();
    env.database = url;
    env.database_wait = Duration::from_secs(20);
    run_steps(&env, &paths, &NoHooks).await.unwrap();

    let config = canterlot_worker::config::load(&paths.worker_conf.join("worker.toml")).unwrap();
    let installation = canterlot_hub::installation::check(&pool, &paths.manifest())
        .await
        .unwrap();
    assert_eq!(config.installation_id, installation.installation_id);
    assert_eq!(config.restore_generation, installation.restore_generation);
    assert_eq!(config.hub_url, "https://hub:7443");
    assert!(config.container.enabled);
    assert_eq!(
        config.execution.allowed_workdir_roots,
        [PathBuf::from("/workspace")]
    );
    assert_eq!(
        config.data_dir,
        Path::new("/home/canterlot/.local/state/canterlot-worker")
    );
    // Раскладка `canterlot-worker cli ensure`: `<prefix>/<name>/current/node_modules/.bin`.
    let cli = |name: &str| {
        PathBuf::from(format!(
            "/home/canterlot/.local/share/canterlot-cli/{name}/current/node_modules/.bin/{name}"
        ))
    };
    assert_eq!(config.claude_code.unwrap().executable, cli("claude"));
    assert_eq!(config.codex.unwrap().executable, cli("codex"));
    let opencode = config.opencode.unwrap();
    assert_eq!(opencode.executable, cli("opencode"));
    assert_eq!(opencode.providers, ["openrouter", "local.llm"]);
    let patterns = |list: &[&str]| list.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        opencode.provider_models,
        [
            ("local.llm".to_owned(), patterns(&["*"])),
            ("opencode-go".to_owned(), patterns(&["*mini*"])),
            (
                "openrouter".to_owned(),
                patterns(&["anthropic/*", "*:free"])
            ),
        ]
        .into()
    );
    assert_eq!(
        opencode.default_model.as_deref(),
        Some("openrouter/anthropic/claude-sonnet-4.5")
    );
    assert_eq!(config.pi.unwrap().executable, cli("pi"));

    let token = canterlot_worker::config::read_token(&config.token_file).unwrap();
    assert_eq!(
        canterlot_hub::machines::verify(&pool, &token)
            .await
            .unwrap(),
        Some(config.machine_id)
    );
    let ca = fs::read_to_string(&config.ca_cert).unwrap();
    assert_eq!(
        ca,
        fs::read_to_string(paths.tls_dir().join("ca.crt")).unwrap()
    );
}
