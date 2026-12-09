#![forbid(unsafe_code)]

//! Харнесс OpenCode спрятан за таблицей `[opencode]`: без неё пилот не меняется.

use canterlot_worker::{
    adapter::{self, AdapterContext, opencode::catalog::ModelEntry},
    config::{self, ConfigErrorCategory, OpenCodeConfig, WorkerConfig},
    supervisor::SupervisorSpec,
};
use std::{path::PathBuf, time::Duration};
use uuid::Uuid;

fn worker_toml(extra: &str) -> String {
    let id = Uuid::now_v7();
    format!(
        r#"
hub_url = "https://hub.test"
ca_cert = "/tmp/ca.pem"
token_file = "/tmp/token"
machine_id = "{id}"
installation_id = "{id}"
restore_generation = "{id}"
data_dir = "/tmp/data"
{extra}
"#
    )
}

fn load_config(extra: &str) -> Result<WorkerConfig, config::ConfigError> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker.toml");
    std::fs::write(&path, worker_toml(extra)).unwrap();
    config::load(&path)
}

fn context(opencode: Option<OpenCodeConfig>) -> AdapterContext {
    AdapterContext {
        transmit_deadline: Duration::from_secs(1),
        ready_deadline: Duration::from_secs(1),
        exec_dir: PathBuf::from("/tmp/exec"),
        claude_code: None,
        codex: None,
        opencode,
        pi: None,
        delegate_mcp_servers: Vec::new(),
    }
}

#[test]
fn worker_without_table_has_no_opencode() {
    let config: WorkerConfig = toml::from_str(&worker_toml("")).unwrap();
    assert!(config.opencode.is_none());
    assert!(adapter::registry_with("opencode", &context(None)).is_none());
    let entries = adapter::catalog_with(None, None, None, None, None);
    assert!(entries.iter().all(|entry| entry.provider != "opencode"));
}

#[test]
fn empty_table_takes_defaults() {
    let config: WorkerConfig = toml::from_str(&worker_toml("[opencode]\n")).unwrap();
    let cfg = config.opencode.unwrap();
    assert_eq!(cfg.executable, PathBuf::from("opencode"));
    assert_eq!(cfg.data_root, None);
    assert!(cfg.refuse_paths.is_empty());
    assert!(adapter::registry_with("opencode", &context(Some(cfg))).is_some());
}

#[test]
fn table_reads_every_key() {
    let extra = r#"
[opencode]
executable = "/opt/opencode"
data_root = "/srv/canterlot/opencode"
refuse_paths = ["/srv/shared"]
providers = ["anthropic", "openrouter"]
owner_config = "/home/user/.config/opencode"
"#;
    let config: WorkerConfig = toml::from_str(&worker_toml(extra)).unwrap();
    let cfg = config.opencode.unwrap();
    assert_eq!(cfg.executable, PathBuf::from("/opt/opencode"));
    assert_eq!(
        cfg.data_root,
        Some(PathBuf::from("/srv/canterlot/opencode"))
    );
    assert_eq!(cfg.refuse_paths, vec![PathBuf::from("/srv/shared")]);
    assert_eq!(cfg.providers, ["anthropic", "openrouter"]);
    assert_eq!(
        cfg.owner_config,
        Some(PathBuf::from("/home/user/.config/opencode"))
    );
}

#[test]
fn provider_models_filter_is_read() {
    let config = load_config(
        r#"
[opencode]
providers = ["opencode"]

[opencode.provider_models]
opencode = ["*-free", "big-pickle", "*"]
"#,
    )
    .unwrap();
    let cfg = config.opencode.unwrap();
    assert_eq!(
        cfg.provider_models["opencode"],
        ["*-free", "big-pickle", "*"]
    );
}

#[test]
fn invalid_provider_model_pattern_is_refused() {
    for pattern in ["gpt*mini", "**x", "x**"] {
        let extra = format!(
            r#"
[opencode]
providers = ["opencode"]

[opencode.provider_models]
opencode = ["{pattern}"]
"#
        );
        let error = load_config(&extra).unwrap_err();
        match &error.category {
            ConfigErrorCategory::OpenCodeProviderModels {
                provider,
                pattern: Some(rejected),
            } => {
                assert_eq!(provider, "opencode");
                assert_eq!(rejected, pattern);
            }
            other => panic!("unexpected category for {pattern}: {other:?}"),
        }
        let message = error.to_string();
        assert!(message.contains("opencode.provider_models"), "{message}");
        assert!(message.contains(pattern), "{message}");
        assert!(message.contains("opencode"), "{message}");
    }
}

#[test]
fn provider_models_entry_for_an_unlisted_provider_is_refused() {
    let error = load_config(
        r#"
[opencode]
providers = ["opencode"]

[opencode.provider_models]
anthropic = ["*"]
"#,
    )
    .unwrap_err();
    match &error.category {
        ConfigErrorCategory::OpenCodeProviderModels {
            provider,
            pattern: None,
        } => assert_eq!(provider, "anthropic"),
        other => panic!("unexpected category: {other:?}"),
    }
    let message = error.to_string();
    assert!(message.contains("opencode.provider_models"), "{message}");
    assert!(message.contains("anthropic"), "{message}");
}

#[test]
fn go_provider_models_entry_needs_no_providers_listing() {
    let config = load_config(
        r#"
[opencode]

[opencode.provider_models]
opencode-go = ["*-free"]
"#,
    )
    .unwrap();
    assert_eq!(
        config.opencode.unwrap().provider_models["opencode-go"],
        ["*-free"]
    );
}

#[test]
fn unknown_key_is_refused() {
    let error = toml::from_str::<WorkerConfig>(&worker_toml("[opencode]\npassword = \"x\"\n"));
    assert!(error.is_err());
}

// Спека супервизора читается с deny_unknown_fields: таблица обязана дойти до него целой.
#[test]
fn table_survives_the_supervisor_spec() {
    let cfg = OpenCodeConfig {
        executable: PathBuf::from("/opt/opencode"),
        data_root: None,
        refuse_paths: vec![PathBuf::from("/srv/shared")],
        providers: vec!["anthropic".into()],
        provider_models: Default::default(),
        owner_config: Some(PathBuf::from("/home/user/.config/opencode")),
        default_model: None,
        account: "owner".into(),
    };
    let mut spec: toml::Value = toml::from_str(&format!(
        "execution_id = \"{id}\"\ngeneration = 1\nconversation_id = \"{id}\"\nprotocol_version = 1\n",
        id = Uuid::now_v7()
    ))
    .unwrap();
    spec.as_table_mut()
        .unwrap()
        .insert("opencode".into(), toml::Value::try_from(cfg).unwrap());
    let parsed: SupervisorSpec = toml::from_str(&toml::to_string(&spec).unwrap()).unwrap();
    let cfg = parsed.opencode.unwrap();
    assert_eq!(cfg.executable, PathBuf::from("/opt/opencode"));
    assert_eq!(cfg.refuse_paths, vec![PathBuf::from("/srv/shared")]);
    assert_eq!(cfg.providers, ["anthropic"]);
}

#[test]
fn harness_is_known_to_the_registry() {
    assert!(adapter::known_harness("opencode"));
    assert_eq!(
        canterlot_proto::harness::provider_of("opencode"),
        Some("opencode")
    );
}

#[test]
fn catalog_shows_the_harness_only_with_a_probe_result() {
    let catalog = adapter::opencode::OpenCodeCatalog {
        version: adapter::cli_version::CliVersion::Verified("2.1.4".into()),
        auth_required: Vec::new(),
        models: vec![ModelEntry {
            id: "opencode-go/muse-spark".into(),
            title: "Muse Spark".into(),
            efforts: vec!["low".into(), "high".into()],
            images: Some(true),
            context_window: Some(1_048_576),
            free: Some(true),
        }],
        available: Vec::new(),
    };
    let entries = adapter::catalog_with(None, None, None, Some(&catalog), None);
    let entry = entries
        .iter()
        .find(|entry| entry.harness == "opencode")
        .expect("catalog entry");
    assert_eq!(entry.provider, "opencode");
    assert_eq!(entry.title, "OpenCode");
    assert!(entry.settings_midsession);
    assert!(entry.settings_midsession_effort);
    assert_eq!(
        entry.permission_modes,
        ["owner", "ask", "bypass", "read_only"]
    );
    assert_eq!(entry.models[0].id, "opencode-go/muse-spark");
    assert_eq!(entry.models[0].title, "Muse Spark");
    assert_eq!(entry.models[0].efforts, ["low", "high"]);
    assert_eq!(entry.models[0].free, Some(true));
}
