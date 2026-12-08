//! `canterlot-worker opencode auth` запускает OpenCode с окружением каталога воркера
//! и после успешного входа метит каталог для повторной пробы.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output},
};

const WORKER: &str = env!("CARGO_BIN_EXE_canterlot-worker");

struct Rig {
    root: tempfile::TempDir,
    config: PathBuf,
    record: PathBuf,
    data_dir: PathBuf,
}

impl Rig {
    /// Настоящий `opencode` не запускается: обёртка пишет argv и каталог данных.
    fn new(exit: i32) -> Self {
        let root = tempfile::TempDir::new().unwrap();
        let record = root.path().join("record");
        fs::create_dir(&record).unwrap();
        let fake = root.path().join("fake-opencode");
        fs::write(
            &fake,
            format!(
                "#!/bin/sh\n\
                 for arg in \"$@\"; do printf '%s\\n' \"$arg\"; done > '{record}/args'\n\
                 printf '%s\\n' \"${{XDG_DATA_HOME:-}}\" > '{record}/data_home'\n\
                 exit {exit}\n",
                record = record.display(),
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&fake).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fake, permissions).unwrap();
        let data_dir = root.path().join("store");
        let config = root.path().join("worker.toml");
        fs::write(
            &config,
            format!(
                r#"
hub_url = "https://hub.test"
ca_cert = "{root}/ca.pem"
token_file = "{root}/token"
machine_id = "00000000-0000-0000-0000-000000000001"
installation_id = "00000000-0000-0000-0000-000000000002"
restore_generation = "00000000-0000-0000-0000-000000000003"
data_dir = "{data_dir}"
[opencode]
executable = "{fake}"
"#,
                root = root.path().display(),
                data_dir = data_dir.display(),
                fake = fake.display(),
            ),
        )
        .unwrap();
        Self {
            root,
            config,
            record,
            data_dir,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(WORKER)
            .args(["opencode", "auth"])
            .args(args)
            .env("CANTERLOT_WORKER_CONFIG", &self.config)
            .output()
            .unwrap()
    }

    fn lines(&self, name: &str) -> Vec<String> {
        fs::read_to_string(self.record.join(name))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn stamp(&self) -> PathBuf {
        self.data_dir.join("opencode").join("credentials.changed")
    }
}

fn output_of(output: &Output) -> String {
    format!(
        "status {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn login_runs_opencode_in_the_worker_data_root_and_marks_it() {
    let rig = Rig::new(0);
    let output = rig.run(&["login"]);
    assert_eq!(output.status.code(), Some(0), "{}", output_of(&output));
    assert_eq!(rig.lines("args"), ["auth", "login", "--standalone"]);
    assert_eq!(
        PathBuf::from(&rig.lines("data_home")[0]),
        rig.data_dir.join("opencode").join("data")
    );
    let stamp = fs::read_to_string(rig.stamp()).expect("stamp after a successful sign-in");
    assert!(!stamp.trim().is_empty(), "the stamp carries the time");
}

#[test]
fn a_failed_login_keeps_the_exit_code_and_leaves_no_stamp() {
    let rig = Rig::new(3);
    let output = rig.run(&["login"]);
    assert_eq!(output.status.code(), Some(3), "{}", output_of(&output));
    assert!(
        !rig.stamp().exists(),
        "a failed sign-in must not ask for a catalog re-probe"
    );
}

#[test]
fn listing_sign_ins_writes_no_stamp() {
    let rig = Rig::new(0);
    let output = rig.run(&["list"]);
    assert_eq!(output.status.code(), Some(0), "{}", output_of(&output));
    assert_eq!(rig.lines("args"), ["auth", "list", "--standalone"]);
    assert!(!rig.stamp().exists(), "`list` changes nothing to re-probe");
}

#[test]
fn a_config_without_the_opencode_table_is_refused() {
    let rig = Rig::new(0);
    let text = fs::read_to_string(&rig.config).unwrap();
    let without = text
        .split("[opencode]")
        .next()
        .expect("[opencode] follows the worker keys");
    let bare = rig.root.path().join("bare.toml");
    fs::write(&bare, without).unwrap();
    let output = Command::new(WORKER)
        .args(["opencode", "auth", "login"])
        .env("CANTERLOT_WORKER_CONFIG", &bare)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", output_of(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not configured"),
        "the error must say OpenCode is off: {stderr}"
    );
    assert!(!rig.stamp().exists());
}

#[test]
fn config_may_follow_the_command() {
    let rig = Rig::new(0);
    let output = Command::new(WORKER)
        .args(["opencode", "auth", "login", "--config"])
        .arg(&rig.config)
        .env_remove("CANTERLOT_WORKER_CONFIG")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", output_of(&output));
    assert!(
        rig.stamp().exists(),
        "the wrapper consumed --config, not OpenCode"
    );
}
