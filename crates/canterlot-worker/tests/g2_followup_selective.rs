#![forbid(unsafe_code)]

//! Выборочная проверка источника: метаданные только для назначенных
//! usage-only источников, полная проверка содержимого для остальных.

#[allow(dead_code)]
#[path = "go_native_profiles/rig.rs"]
mod rig;
#[path = "it/support/mod.rs"]
#[allow(dead_code)]
mod support;

use std::{
    fs,
    io::Write,
    mem::MaybeUninit,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use canterlot_proto::worker::v1::GoSourceState;
use canterlot_worker::go_profiles::{GoProfiles, PublicProfile};
use rustix::{
    fd::OwnedFd,
    fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags},
    io::Errno,
};
use serde_json::Value;
use tempfile::TempDir;

const WORKER: &str = env!("CARGO_BIN_EXE_canterlot-worker");
const LEGACY_KEY: &[u8] = b"SYNTHETIC-LEGACY-KEY-00001";
const LEGACY_REPLACED: &[u8] = b"SYNTHETIC-LEGACY-KEY-99999";
const USAGE_KEY: &[u8] = b"SYNTHETIC-USAGE-KEY-000001";
const USAGE_REPLACED: &[u8] = b"SYNTHETIC-USAGE-KEY-999999";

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

fn replace_same_size(path: &Path, bytes: &[u8]) {
    let original = fs::read(path).unwrap();
    assert_eq!(original.len(), bytes.len(), "replacement must keep size");
    assert_ne!(original.as_slice(), bytes, "replacement must change bytes");
    set_mode(path, 0o600);
    fs::write(path, bytes).unwrap();
    set_mode(path, 0o600);
    let stat = fs::metadata(path).unwrap();
    assert_eq!(stat.len() as usize, bytes.len());
}

fn key_file(profiles: &GoProfiles, account: &str) -> PathBuf {
    profiles
        .acquire(account)
        .expect("synthetic profile")
        .key_file()
        .to_owned()
}

struct KeyWatch {
    events: OwnedFd,
}

impl KeyWatch {
    fn new(path: &Path) -> Self {
        let events = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
        inotify::add_watch(&events, path, WatchFlags::OPEN | WatchFlags::CLOSE_NOWRITE)
            .expect("watch synthetic key");
        let watch = Self { events };
        drop(fs::File::open(path).unwrap());
        assert_eq!(watch.opens(), 1, "key watch must see calibration open");
        watch
    }

    fn opens(&self) -> usize {
        let mut buffer = [MaybeUninit::uninit(); 1024];
        let mut events = inotify::Reader::new(&self.events, &mut buffer);
        let mut opens = 0;
        loop {
            match events.next() {
                Ok(event) => {
                    assert!(
                        !event
                            .events()
                            .intersects(ReadFlags::QUEUE_OVERFLOW | ReadFlags::IGNORED)
                    );
                    opens += usize::from(event.events().contains(ReadFlags::OPEN));
                }
                Err(Errno::AGAIN) => return opens,
                Err(error) => panic!("read synthetic key observations: {error}"),
            }
        }
    }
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
        for needle in [root.as_bytes(), LEGACY_KEY, USAGE_KEY] {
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
fn cli_status_keeps_full_legacy_validation_and_skips_usage_only_key() {
    let env = CliEnv::new();
    let profiles = env.profiles();
    create_profile(&profiles, "legacy", "opencode", LEGACY_KEY);
    create_profile(&profiles, "usage", "pi", USAGE_KEY);
    let legacy_key = key_file(&profiles, "legacy");
    let usage_key = key_file(&profiles, "usage");
    set_mode(&legacy_key, 0o600);
    set_mode(&usage_key, 0o600);
    let usage_watch = KeyWatch::new(&usage_key);
    replace_same_size(&legacy_key, LEGACY_REPLACED);
    replace_same_size(&usage_key, USAGE_REPLACED);
    let _ = usage_watch.opens();
    env.write_config(&format!(
        r#"
[go_profiles.usage]
pi_home = "{root}/usage"
revision = "00000000-0000-0000-0000-000000000012"
usage_source = "usage"
"#,
        root = env.root.path().display()
    ));
    let rows = env.status();
    assert_eq!(row(&rows, "legacy")["source_state"], "changed");
    assert_eq!(
        row(&rows, "usage")["source_state"],
        "ok",
        "designated usage-only status must rely on metadata without reading the key"
    );
    assert_eq!(
        usage_watch.opens(),
        0,
        "incidental CLI status must not open the designated usage-only key"
    );

    let alone = CliEnv::new();
    let alone_profiles = alone.profiles();
    create_profile(&alone_profiles, "legacy", "opencode", LEGACY_KEY);
    let alone_key = key_file(&alone_profiles, "legacy");
    set_mode(&alone_key, 0o600);
    replace_same_size(&alone_key, LEGACY_REPLACED);
    alone.write_config("");
    let rows = alone.status();
    assert_eq!(
        row(&rows, "legacy")["source_state"],
        "changed",
        "legacy status without go_profiles must keep full hash validation"
    );
}

#[test]
fn cli_status_requires_owner_read_on_designated_usage_only_key_without_open() {
    let env = CliEnv::new();
    let profiles = env.profiles();
    create_profile(&profiles, "legacy", "opencode", LEGACY_KEY);
    create_profile(&profiles, "usage", "pi", USAGE_KEY);
    let legacy_key = key_file(&profiles, "legacy");
    let usage_key = key_file(&profiles, "usage");
    set_mode(&legacy_key, 0o600);
    set_mode(&usage_key, 0o600);
    let usage_watch = KeyWatch::new(&usage_key);
    env.write_config(&format!(
        r#"
[go_profiles.usage]
pi_home = "{root}/usage"
revision = "00000000-0000-0000-0000-000000000012"
usage_source = "usage"
"#,
        root = env.root.path().display()
    ));
    for (mode, expected) in [(0o200, "changed"), (0o400, "ok"), (0o600, "ok")] {
        set_mode(&usage_key, mode);
        let rows = env.status();
        assert_eq!(
            row(&rows, "usage")["source_state"],
            expected,
            "designated usage-only status for key mode {mode:o} must match nonroot poll"
        );
        assert_eq!(
            row(&rows, "legacy")["source_state"],
            "ok",
            "ordinary profile status must stay unchanged"
        );
        assert_eq!(
            usage_watch.opens(),
            0,
            "designated usage-only key must not open for status in mode {mode:o}"
        );
    }
}

struct WatchedSource {
    key_path: PathBuf,
    watch: KeyWatch,
}

impl WatchedSource {
    fn new(profiles: &GoProfiles, account: &str, harness: &str, key: &[u8]) -> Self {
        let _ = create_profile(profiles, account, harness, key);
        let key_path = key_file(profiles, account);
        set_mode(&key_path, 0o600);
        let watch = KeyWatch::new(&key_path);
        Self { key_path, watch }
    }
}

#[tokio::test]
async fn worker_discovery_keeps_full_legacy_validation_and_skips_designated_key() {
    let rig = rig::Rig::new();
    let root = rig.root_marker().to_owned();
    let sections = format!(
        r#"
[go_profiles.secondary]
pi_home = "{root}/secondary"
revision = "00000000-0000-0000-0000-000000000012"
usage_source = "secondary"
"#
    );
    let mut worker = rig
        .start(&sections, |data_dir| {
            let profiles = GoProfiles::new(data_dir);
            let main = WatchedSource::new(&profiles, "main", "opencode", LEGACY_KEY);
            let secondary = WatchedSource::new(&profiles, "secondary", "pi", USAGE_KEY);
            replace_same_size(&main.key_path, LEGACY_REPLACED);
            replace_same_size(&secondary.key_path, USAGE_REPLACED);
            let _ = main.watch.opens();
            let _ = secondary.watch.opens();
            (main, secondary)
        })
        .await;
    let declarations = worker.initial_declarations().await;
    let main = rig::source(&declarations, "main");
    assert_eq!(
        main.source_state,
        GoSourceState::Changed as i32,
        "legacy source must keep full hash validation in initial discovery"
    );
    let secondary = rig::source(&declarations, "secondary");
    assert_eq!(
        secondary.source_state,
        GoSourceState::Ready as i32,
        "designated usage-only source uses metadata checks in discovery"
    );
    assert!(
        !declarations
            .launches
            .iter()
            .any(|launch| launch.account == "secondary"),
        "designated usage-only source must not supply a launch"
    );
    assert_eq!(
        worker.seeded.1.watch.opens(),
        0,
        "designated usage-only key must not open during initial discovery"
    );
    worker.stop().await;
}

#[tokio::test]
async fn worker_discovery_legacy_alone_detects_equal_size_replacement() {
    let rig = rig::Rig::new();
    let mut worker = rig
        .start("", |data_dir| {
            let profiles = GoProfiles::new(data_dir);
            let main = WatchedSource::new(&profiles, "main", "opencode", LEGACY_KEY);
            replace_same_size(&main.key_path, LEGACY_REPLACED);
            let _ = main.watch.opens();
            main
        })
        .await;
    let declarations = worker.initial_declarations().await;
    let main = rig::source(&declarations, "main");
    assert_eq!(
        main.source_state,
        GoSourceState::Changed as i32,
        "legacy source alone must detect equal-size changed bytes in discovery"
    );
    worker.stop().await;
}

#[tokio::test]
async fn worker_discovery_requires_owner_read_on_designated_usage_only_key_without_open() {
    for (mode, expected) in [
        (0o200, GoSourceState::Changed as i32),
        (0o400, GoSourceState::Ready as i32),
        (0o600, GoSourceState::Ready as i32),
    ] {
        let rig = rig::Rig::new();
        let root = rig.root_marker().to_owned();
        let sections = format!(
            r#"
[go_profiles.secondary]
pi_home = "{root}/secondary"
revision = "00000000-0000-0000-0000-000000000012"
usage_source = "secondary"
"#
        );
        let mut worker = rig
            .start(&sections, |data_dir| {
                let profiles = GoProfiles::new(data_dir);
                let main = WatchedSource::new(&profiles, "main", "opencode", LEGACY_KEY);
                let secondary = WatchedSource::new(&profiles, "secondary", "pi", USAGE_KEY);
                set_mode(&secondary.key_path, mode);
                (main, secondary)
            })
            .await;
        let declarations = worker.initial_declarations().await;
        let main = rig::source(&declarations, "main");
        assert_eq!(
            main.source_state,
            GoSourceState::Ready as i32,
            "ordinary legacy source must stay ready for designated key mode {mode:o}"
        );
        let secondary = rig::source(&declarations, "secondary");
        assert_eq!(
            secondary.source_state, expected,
            "designated usage-only discovery for key mode {mode:o} must match nonroot poll"
        );
        assert!(
            !declarations
                .launches
                .iter()
                .any(|launch| launch.account == "secondary"),
            "designated usage-only source must not supply a launch"
        );
        assert_eq!(
            worker.seeded.1.watch.opens(),
            0,
            "designated usage-only key must not open during discovery in mode {mode:o}"
        );
        worker.stop().await;
        assert_eq!(
            worker.seeded.1.watch.opens(),
            0,
            "designated usage-only key must not open through shutdown in mode {mode:o}"
        );
    }
}
