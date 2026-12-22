#![forbid(unsafe_code)]

//! Структурная конфигурация go_profiles и восстановление отсутствующего
//! источника через настоящий CLI на синтетическом состоянии.

use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use canterlot_proto::go_declarations::valid_declarations;
use canterlot_worker::{
    config,
    go_profiles::{GoProfiles, PublicProfile},
    machine::go_discovery::{UnsupportedCatalogDiscovery, declarations_from_status_excluding},
};
use serde_json::Value;
use tempfile::TempDir;

const WORKER: &str = env!("CARGO_BIN_EXE_canterlot-worker");
const MAIN_KEY: &[u8] = b"SYNTHETIC-MAIN-KEY-0000001";
const SECONDARY_KEY: &[u8] = b"SYNTHETIC-SECONDARY-KEY-0001";

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn create_profile(
    profiles: &GoProfiles,
    account: &str,
    harness: &str,
    key: &[u8],
) -> PublicProfile {
    profiles
        .create(account, &[harness.to_owned()], true, true, key)
        .expect("create synthetic profile")
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

struct CliEnv {
    root: TempDir,
    config: PathBuf,
    data_dir: PathBuf,
    home: PathBuf,
    xdg_config: PathBuf,
    xdg_data: PathBuf,
    xdg_state: PathBuf,
    xdg_cache: PathBuf,
    xdg_runtime: PathBuf,
}

impl CliEnv {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        set_mode(root.path(), 0o700);
        let base = root.path().to_path_buf();
        let data_dir = base.join("store");
        let home = base.join("home");
        let xdg_config = base.join("xdg/config");
        let xdg_data = base.join("xdg/data");
        let xdg_state = base.join("xdg/state");
        let xdg_cache = base.join("xdg/cache");
        let xdg_runtime = base.join("xdg/run");
        for dir in [
            &data_dir,
            &home,
            &xdg_config,
            &xdg_data,
            &xdg_state,
            &xdg_cache,
            &xdg_runtime,
        ] {
            fs::create_dir_all(dir).unwrap();
            set_mode(dir, 0o700);
        }
        let config = base.join("worker.toml");
        Self {
            root,
            config,
            data_dir,
            home,
            xdg_config,
            xdg_data,
            xdg_state,
            xdg_cache,
            xdg_runtime,
        }
    }

    fn write_config(&self, sections: &str) {
        let root = self.root.path().display();
        let data_dir = self.data_dir.display();
        let text = format!(
            r#"hub_url = "https://hub.example.invalid"
ca_cert = "{root}/ca.pem"
token_file = "{root}/token"
machine_id = "00000000-0000-0000-0000-000000000001"
installation_id = "00000000-0000-0000-0000-000000000002"
restore_generation = "00000000-0000-0000-0000-000000000003"
data_dir = "{data_dir}"
{sections}
"#
        );
        fs::write(&self.config, text).unwrap();
        set_mode(&self.config, 0o600);
    }

    fn profiles(&self) -> GoProfiles {
        GoProfiles::new(&self.data_dir)
    }

    fn run_go(&self, args: &[&str], stdin: &[u8]) -> Output {
        let mut child = Command::new(WORKER)
            .arg("go")
            .args(args)
            .arg("--config")
            .arg(&self.config)
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_DATA_HOME", &self.xdg_data)
            .env("XDG_STATE_HOME", &self.xdg_state)
            .env("XDG_CACHE_HOME", &self.xdg_cache)
            .env("XDG_RUNTIME_DIR", &self.xdg_runtime)
            .env("TMPDIR", self.root.path())
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C")
            .current_dir(&self.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn worker");
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        let output = child.wait_with_output().expect("wait for worker");
        let root = self.root.path().to_string_lossy();
        for needle in [root.as_bytes(), MAIN_KEY, SECONDARY_KEY] {
            if contains_bytes(&output.stdout, needle) || contains_bytes(&output.stderr, needle) {
                panic!("go command output exposed private fixture data");
            }
        }
        output
    }

    fn status(&self) -> Vec<Value> {
        let output = self.run_go(&["status", "--json"], b"");
        assert!(
            output.status.success(),
            "go status failed: {:?}",
            output.status.code()
        );
        let parsed: Value = serde_json::from_slice(&output.stdout).expect("status JSON");
        parsed["profiles"].as_array().cloned().expect("profiles")
    }
}

fn row<'a>(rows: &'a [Value], account: &str) -> &'a Value {
    rows.iter()
        .find(|row| row["account"] == account)
        .unwrap_or_else(|| panic!("missing synthetic profile row for {account}"))
}

#[test]
fn cli_create_recovers_missing_usage_source_and_keeps_exclusion() {
    let env = CliEnv::new();
    let profiles = env.profiles();
    let main = create_profile(&profiles, "main", "opencode", MAIN_KEY);
    env.write_config(&format!(
        r#"
[go_profiles.main]
opencode_home = "{root}/main"
revision = "00000000-0000-0000-0000-000000000011"
usage_source = "main"

[go_profiles.secondary]
pi_home = "{root}/secondary"
revision = "00000000-0000-0000-0000-000000000012"
usage_source = "secondary"
"#,
        root = env.root.path().display()
    ));
    let config = config::load(&env.config).expect("structural config with missing secondary");
    assert_eq!(
        config.usage_only_sources(),
        BTreeSet::from(["main".to_owned(), "secondary".to_owned()])
    );
    let rows = env.status();
    assert_eq!(rows.len(), 1);
    assert_eq!(row(&rows, "main")["source_state"], "ok");
    assert!(
        profiles
            .acquire_pinned("secondary", &main.profile_id, &main.binding_revision)
            .is_err_and(|error| error.code() == "go_profile_not_found"),
        "missing usage source must fail closed without falling back to main"
    );
    let lease = profiles
        .acquire_pinned("main", &main.profile_id, &main.binding_revision)
        .expect("main remains usable for usage");
    assert_eq!(lease.read_key_bounded().unwrap(), MAIN_KEY);
    drop(lease);

    let created = env.run_go(
        &[
            "create",
            "--account",
            "secondary",
            "--harness",
            "pi",
            "--confirm-extra-usage-off",
            "--confirm-distinct-quota",
        ],
        b"SYNTHETIC-SECONDARY-KEY-0001\n",
    );
    assert!(
        created.status.success(),
        "real CLI create must recover absent source: {:?}",
        created.status.code()
    );
    let created_json: Value = serde_json::from_slice(&created.stdout).expect("create JSON");
    assert_eq!(created_json["account"], "secondary");
    let rows = env.status();
    assert_eq!(rows.len(), 2);
    assert_eq!(row(&rows, "secondary")["source_state"], "ok");

    let config = config::load(&env.config).expect("config after explicit create");
    let usage_only = config.usage_only_sources();
    assert_eq!(
        usage_only,
        BTreeSet::from(["main".to_owned(), "secondary".to_owned()])
    );
    let status = profiles.status().unwrap();
    let secondary = status
        .profiles
        .iter()
        .find(|profile| profile.account == "secondary")
        .expect("created secondary");
    let lease = profiles
        .acquire_pinned(
            "secondary",
            &secondary.profile_id,
            &secondary.binding_revision,
        )
        .expect("created source is usable for verified usage");
    assert_eq!(lease.read_key_bounded().unwrap(), SECONDARY_KEY);
    drop(lease);
    let declarations =
        declarations_from_status_excluding(&status, &UnsupportedCatalogDiscovery, &usage_only)
            .unwrap();
    assert!(valid_declarations(&declarations));
    assert_eq!(declarations.sources.len(), 2);
    assert!(
        declarations.launches.is_empty(),
        "explicit create must not silently enable v1 launch for designated sources"
    );
}

#[test]
fn config_loads_with_unavailable_registry_and_dynamic_checks_fail_closed() {
    let env = CliEnv::new();
    env.write_config(&format!(
        r#"
[go_profiles.main]
opencode_home = "{root}/main"
revision = "00000000-0000-0000-0000-000000000011"
usage_source = "main"
"#,
        root = env.root.path().display()
    ));
    let config = config::load(&env.config).expect("structural config with absent registry");
    assert_eq!(
        config.usage_only_sources(),
        BTreeSet::from(["main".to_owned()])
    );
    assert!(env.status().is_empty());
    assert!(!env.data_dir.join("go-profiles").exists());
    let created = env.run_go(
        &[
            "create",
            "--account",
            "main",
            "--harness",
            "opencode",
            "--confirm-extra-usage-off",
            "--confirm-distinct-quota",
        ],
        b"SYNTHETIC-MAIN-KEY-0000001\n",
    );
    assert!(
        created.status.success(),
        "real CLI create must initialize absent registry: {:?}",
        created.status.code()
    );
    assert_eq!(env.status().len(), 1);

    let corrupt = CliEnv::new();
    let registry = corrupt.data_dir.join("go-profiles");
    fs::create_dir(&registry).unwrap();
    set_mode(&registry, 0o700);
    let manifest = registry.join("manifest.json");
    fs::write(&manifest, b"{not-valid-json").unwrap();
    set_mode(&manifest, 0o600);
    corrupt.write_config(&format!(
        r#"
[go_profiles.main]
opencode_home = "{root}/main"
revision = "00000000-0000-0000-0000-000000000011"
usage_source = "main"
"#,
        root = corrupt.root.path().display()
    ));
    let config = config::load(&corrupt.config).expect("structural config with corrupt registry");
    assert_eq!(
        config.usage_only_sources(),
        BTreeSet::from(["main".to_owned()])
    );
    let status = corrupt.run_go(&["status", "--json"], b"");
    assert!(!status.status.success());
    assert!(contains_bytes(
        &status.stderr,
        b"go: go_profile_state_invalid"
    ));
    let create = corrupt.run_go(
        &[
            "create",
            "--account",
            "main",
            "--harness",
            "opencode",
            "--confirm-extra-usage-off",
            "--confirm-distinct-quota",
        ],
        b"SYNTHETIC-MAIN-KEY-0000001\n",
    );
    assert!(!create.status.success());
    assert!(contains_bytes(
        &create.stderr,
        b"go: go_profile_state_invalid"
    ));
    assert_eq!(fs::read(&manifest).unwrap(), b"{not-valid-json");
}
