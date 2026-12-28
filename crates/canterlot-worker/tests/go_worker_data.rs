#![forbid(unsafe_code)]

//! Обычный каталог воркера и независимый агент Pi в одном домашнем каталоге.

use std::{fs, os::unix::fs::DirBuilderExt, path::Path, process::Command};

use canterlot_worker::{
    adapter::opencode::process::DataLayout,
    config::{self, WorkerConfig},
    machine::go_native::reconcile_profiles,
};
use uuid::Uuid;

fn private(path: &Path) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .unwrap();
}

fn fixture(
    home: &Path,
    layout: &str,
    selection: &str,
) -> Result<WorkerConfig, config::ConfigError> {
    let path = home.join("worker.toml");
    fs::write(
        &path,
        format!(
            r#"
hub_url = "https://hub.example.invalid"
ca_cert = "/srv/ca.pem"
token_file = "/srv/token"
machine_id = "{}"
installation_id = "{}"
restore_generation = "{}"
data_dir = "{home}/.local/state/worker"

[opencode]
{layout}

[pi]

[go_profiles.main]
{selection}
revision = "00000000-0000-0000-0000-000000000011"
usage_source = "main"

[go_profiles.secondary]
pi_home = "{home}"
revision = "00000000-0000-0000-0000-000000000012"
usage_source = "secondary"
"#,
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            home = home.display()
        ),
    )
    .unwrap();
    config::load(&path)
}

const WORKER: &str = "opencode_worker_data = true";

#[test]
fn standalone_control_and_conflicting_selections() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    private(&home);
    let standalone = format!("opencode_home = \"{}/other\"", root.path().display());
    assert!(fixture(&home, "", &standalone).is_ok());
    for choice in [
        format!("{WORKER}\n{standalone}"),
        format!("{WORKER}\npi_home = \"{}/other\"", root.path().display()),
        "opencode_worker_data = false".into(),
        format!(
            "{WORKER}\nrevision = \"{}\"\nusage_source = \"another\"\n[go_profiles.another]\n{WORKER}",
            Uuid::new_v4()
        ),
    ] {
        assert!(fixture(&home, "", &choice).is_err());
    }
    assert!(
        fixture(
            &home,
            &format!("data_root = \"{}/.pi/agent/storage\"", home.display()),
            WORKER
        )
        .is_err()
    );
}

fn check_layout(test: &str, overridden: bool) {
    // Отдельный процесс задаёт HOME, не меняя окружение параллельных тестов.
    if std::env::var_os("SYNTHETIC_WORKER_HOME").is_none() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        private(&home);
        assert!(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env_clear()
                .env("HOME", &home)
                .env("SYNTHETIC_WORKER_HOME", &home)
                .status()
                .unwrap()
                .success()
        );
        assert!(home.join("worker.toml").is_file());
        return;
    }
    let home = std::env::current_dir()
        .unwrap()
        .join(std::env::var_os("SYNTHETIC_WORKER_HOME").unwrap());
    let data = home.join(".local/state/worker");
    let root = if overridden {
        home.join("custom")
    } else {
        data.join("opencode")
    };
    for dir in [
        data,
        home.join(".config/opencode"),
        home.join(".pi/agent"),
        root.join("data/opencode"),
        root.join("cache"),
        root.join("state"),
    ] {
        private(&dir);
    }
    let db = root.join("data/opencode/opencode.db");
    fs::write(&db, "synthetic").unwrap();
    fs::write(root.join("credentials.changed"), "one").unwrap();
    fs::write(home.join(".pi/agent/auth.json"), "{}").unwrap();
    let layout = if overridden {
        format!("data_root = \"{}\"", root.display())
    } else {
        String::new()
    };
    let mut config = fixture(&home, &layout, WORKER).expect("explicit worker data selection");
    assert_eq!(
        DataLayout::for_worker(config.opencode.as_ref().unwrap(), &config.data_dir).root(),
        root
    );
    let first = reconcile_profiles(&config);
    assert_eq!(first.len(), 2);
    assert!(first.iter().all(|profile| profile.usable));
    assert_eq!(first[0].root, root);
    assert_eq!(reconcile_profiles(&config), first);
    fs::write(&db, "ordinary SQLite write").unwrap();
    assert_eq!(reconcile_profiles(&config), first);
    // Обычное создание каталога проекта в HOME не меняет ни один вход.
    private(&home.join("projects"));
    assert_eq!(reconcile_profiles(&config), first, "unrelated HOME change");
    for changed in [db, root.join("credentials.changed")] {
        let old = reconcile_profiles(&config);
        fs::rename(&changed, changed.with_extension("previous")).unwrap();
        fs::write(&changed, "replacement").unwrap();
        for _ in 0..2 {
            let stale = reconcile_profiles(&config);
            assert!(!stale[0].usable);
            assert_eq!(stale[1], first[1]);
        }
        config.go_profiles.get_mut("main").unwrap().revision = Uuid::new_v4().to_string();
        let next = reconcile_profiles(&config);
        assert!(next[0].usable);
        assert_ne!(old[0].native_profile_id, next[0].native_profile_id);
    }
    let owner = home.join(".config/other");
    private(&owner);
    config.opencode.as_mut().unwrap().owner_config = Some(owner.clone());
    assert!(!reconcile_profiles(&config)[0].usable);
    config.go_profiles.get_mut("main").unwrap().revision = Uuid::new_v4().to_string();
    assert!(reconcile_profiles(&config)[0].usable);
    std::os::unix::fs::symlink(home.join(".pi/agent/auth.json"), owner.join("auth.json")).unwrap();
    config.go_profiles.get_mut("main").unwrap().revision = Uuid::new_v4().to_string();
    assert!(!reconcile_profiles(&config)[0].usable);
}

#[test]
fn default_worker_data() {
    check_layout("default_worker_data", false);
}

#[test]
fn overridden_worker_data() {
    check_layout("overridden_worker_data", true);
}
