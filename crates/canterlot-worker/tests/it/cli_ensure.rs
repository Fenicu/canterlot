#![forbid(unsafe_code)]

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};

use canterlot_proto::worker::v1::{MachineReport, MissingCli};
use canterlot_worker::{
    config::{ClaudeCodeConfig, WorkerConfig},
    machine::{build_report, gated_report},
};
use uuid::Uuid;

struct Rig {
    _root: tempfile::TempDir,
    manifest: PathBuf,
    prefix: PathBuf,
    home: PathBuf,
    log: PathBuf,
    path: std::ffi::OsString,
}

fn rig() -> Rig {
    let root = tempfile::tempdir().unwrap();
    let fake_bin = root.path().join("bin");
    fs::create_dir(&fake_bin).unwrap();
    let npm = fake_bin.join("npm");
    fs::write(
        &npm,
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$NPM_TEST_LOG"
if [ "${NPM_TEST_OFFLINE:-}" = "1" ]; then
  echo "${NPM_TEST_ERROR:-npm registry unreachable}" >&2
  exit 1
fi
prefix=
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--prefix" ]; then
    prefix=$2
    shift 2
  else
    shift
  fi
done
mkdir -p "$prefix/node_modules/.bin"
cat > "$prefix/node_modules/.bin/fake-cli" <<'EOF'
#!/bin/sh
if [ "${NPM_TEST_INVALID_CLI:-}" = "1" ]; then
  echo "broken cli" >&2
  exit 1
fi
echo "fake-cli ${NPM_TEST_INSTALLED_VERSION:-1.0.0}"
EOF
chmod +x "$prefix/node_modules/.bin/fake-cli"
"#,
    )
    .unwrap();
    fs::set_permissions(&npm, fs::Permissions::from_mode(0o755)).unwrap();
    let manifest = root.path().join("cli-manifest.json");
    let prefix = root.path().join("prefix");
    let home = root.path().join("home");
    fs::create_dir(&home).unwrap();
    let log = root.path().join("npm.log");
    let path =
        std::env::join_paths([fake_bin, PathBuf::from("/usr/bin"), PathBuf::from("/bin")]).unwrap();
    Rig {
        _root: root,
        manifest,
        prefix,
        home,
        log,
        path,
    }
}

fn manifest(rig: &Rig, version: &str) {
    let lock = rig.manifest.parent().unwrap().join("locks/claude");
    fs::create_dir_all(&lock).unwrap();
    fs::write(lock.join("package-lock.json"), "{}\n").unwrap();
    fs::write(
        &rig.manifest,
        serde_json::json!({
            "clis": [{
                "name": "claude",
                "package": "@example/fake-cli",
                "version": version,
                "bin": "fake-cli",
                "lock": "locks/claude/package-lock.json"
            }]
        })
        .to_string(),
    )
    .unwrap();
}

fn ensure(rig: &Rig, env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_canterlot-worker"))
        .args(["cli", "ensure", "--manifest"])
        .arg(&rig.manifest)
        .arg("--prefix")
        .arg(&rig.prefix)
        .env_clear()
        .env("PATH", &rig.path)
        .env("HOME", &rig.home)
        .env("NPM_TEST_LOG", &rig.log)
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn current(rig: &Rig) -> PathBuf {
    fs::read_link(rig.prefix.join("claude/current")).unwrap()
}

fn previous(rig: &Rig, version: &str) {
    let release = rig.prefix.join(format!("claude/claude-{version}"));
    fs::create_dir_all(&release).unwrap();
    fs::write(release.join("marker"), version).unwrap();
    fs::create_dir_all(release.parent().unwrap()).unwrap();
    symlink(
        format!("claude-{version}"),
        rig.prefix.join("claude/current"),
    )
    .unwrap();
}

#[test]
fn cli_ensure_installs_missing() {
    let rig = rig();
    manifest(&rig, "1.0.0");
    let output = ensure(&rig, &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(current(&rig), Path::new("claude-1.0.0"));
    assert!(
        rig.prefix
            .join("claude/claude-1.0.0/node_modules/.bin/fake-cli")
            .is_file()
    );
    let log = fs::read_to_string(&rig.log).unwrap();
    assert!(log.starts_with("ci --prefix "), "{log}");
    assert!(log.contains(&format!("--cache {}/.npm", rig.home.display())));
}

#[test]
fn cli_ensure_switches_on_mismatch() {
    let rig = rig();
    manifest(&rig, "1.0.0");
    previous(&rig, "0.9.0");
    let output = ensure(&rig, &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(current(&rig), Path::new("claude-1.0.0"));
    assert!(
        rig.prefix.join("claude/claude-0.9.0/marker").is_file(),
        "the previous release stays until the new one has switched"
    );
}

#[test]
fn cli_ensure_override_without_lock_logs() {
    let rig = rig();
    manifest(&rig, "1.0.0");
    let output = ensure(&rig, &[("CANTERLOT_CLI_CLAUDE", "9.9.9")]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(current(&rig), Path::new("claude-9.9.9"));
    assert!(stderr(&output).contains("integrity pinning is off"));
    let log = fs::read_to_string(&rig.log).unwrap();
    assert!(log.starts_with("install --prefix "), "{log}");
    assert!(log.contains("@example/fake-cli@9.9.9"), "{log}");
}

#[test]
fn cli_ensure_offline_keeps_previous() {
    let rig = rig();
    manifest(&rig, "1.0.0");
    previous(&rig, "0.9.0");
    let output = ensure(&rig, &[("NPM_TEST_OFFLINE", "1")]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(current(&rig), Path::new("claude-0.9.0"));
    assert!(stderr(&output).contains("npm registry unreachable"));
}

#[test]
fn cli_ensure_offline_nothing_installed_reports() {
    let rig = rig();
    manifest(&rig, "1.0.0");
    let output = ensure(&rig, &[("NPM_TEST_OFFLINE", "1")]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!rig.prefix.join("claude/current").exists());
    let error = stderr(&output);
    assert!(error.contains("claude is not installed"), "{error}");
    assert!(error.contains("restart the worker to retry"), "{error}");
}

#[test]
fn cli_ensure_validation_failure_keeps_previous() {
    let rig = rig();
    manifest(&rig, "1.0.0");
    previous(&rig, "0.9.0");
    let output = ensure(&rig, &[("NPM_TEST_INVALID_CLI", "1")]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(current(&rig), Path::new("claude-0.9.0"));
    assert!(stderr(&output).contains("validation failed"));
}

/// Конфигурация контейнерного воркера над манифестом и томом оснастки.
fn container_config(rig: &Rig) -> WorkerConfig {
    let mut config: WorkerConfig = toml::from_str(&format!(
        "hub_url='https://localhost'\nca_cert='ca'\ntoken_file='token'\nmachine_id='{}'\n\
         installation_id='{}'\nrestore_generation='{}'\ndata_dir='{}'\n[container]\nenabled=true",
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        rig.home.display()
    ))
    .unwrap();
    config.claude_code = Some(ClaudeCodeConfig::default());
    config.container.cli_manifest = rig.manifest.clone();
    config.container.cli_prefix = Some(rig.prefix.clone());
    config
}

/// Отчёт воркера, у которого ни одна проба харнесса не прошла.
fn report(rig: &Rig) -> MachineReport {
    build_report(&container_config(rig), &[])
}

fn only_missing(report: &MachineReport) -> &MissingCli {
    assert_eq!(report.missing_clis.len(), 1, "{:?}", report.missing_clis);
    &report.missing_clis[0]
}

#[test]
fn report_names_the_cli_that_failed_to_install() {
    let rig = rig();
    manifest(&rig, "1.0.0");
    ensure(&rig, &[("NPM_TEST_OFFLINE", "1")]);
    let report = report(&rig);
    assert!(report.harnesses.is_empty(), "{:?}", report.harnesses);
    let missing = only_missing(&report);
    assert_eq!(missing.harness, "claude_code");
    assert_eq!(missing.title, "Claude Code");
    assert!(
        missing.error.contains("npm registry unreachable"),
        "{}",
        missing.error
    );
    // Командная строка npm с путями тома владельцу не нужна.
    assert!(
        !missing.error.contains(rig.prefix.to_str().unwrap()),
        "{}",
        missing.error
    );
}

#[test]
fn report_names_the_cli_that_failed_validation() {
    let rig = rig();
    manifest(&rig, "1.0.0");
    ensure(&rig, &[("NPM_TEST_INVALID_CLI", "1")]);
    let report = report(&rig);
    let error = &only_missing(&report).error;
    assert!(error.contains("validation failed"), "{error}");
    assert!(error.contains("broken cli"), "{error}");
}

#[test]
fn report_drops_the_cli_and_its_error_after_a_successful_retry() {
    let rig = rig();
    manifest(&rig, "1.0.0");
    ensure(&rig, &[("NPM_TEST_OFFLINE", "1")]);
    ensure(&rig, &[]);
    assert!(report(&rig).missing_clis.is_empty());
    // Том потерял рабочую версию: старая причина к новой пропаже не относится.
    fs::remove_file(rig.prefix.join("claude/current")).unwrap();
    assert_eq!(only_missing(&report(&rig)).error, "");
}

#[test]
fn report_keeps_the_error_short_and_without_registry_credentials() {
    let rig = rig();
    manifest(&rig, "1.0.0");
    let noise = format!(
        "request to https://robot:hunter2@registry.example.internal/pkg failed {}",
        "x".repeat(5000)
    );
    ensure(
        &rig,
        &[("NPM_TEST_OFFLINE", "1"), ("NPM_TEST_ERROR", &noise)],
    );
    let report = report(&rig);
    let error = &only_missing(&report).error;
    assert!(
        error.contains("https://***@registry.example.internal/pkg"),
        "{error}"
    );
    assert!(!error.contains("hunter2"), "{error}");
    assert!(error.chars().count() <= 600, "{}", error.chars().count());
}

#[test]
fn report_lists_missing_clis_only_in_container_mode_and_for_enabled_harnesses() {
    let rig = rig();
    manifest(&rig, "1.0.0");
    let mut native = container_config(&rig);
    native.container.enabled = false;
    assert!(build_report(&native, &[]).missing_clis.is_empty());
    let mut disabled = container_config(&rig);
    disabled.claude_code = None;
    assert!(build_report(&disabled, &[]).missing_clis.is_empty());
}

#[test]
fn missing_clis_reach_only_a_hub_that_declared_the_capability() {
    let rig = rig();
    manifest(&rig, "1.0.0");
    let full = report(&rig);
    assert!(!full.missing_clis.is_empty());
    assert!(
        gated_report(
            full.clone(),
            &["cli_versions_v1".into(), "slash_catalog_v1".into()]
        )
        .missing_clis
        .is_empty()
    );
    assert_eq!(
        gated_report(full.clone(), &["cli_missing_v1".into()]).missing_clis,
        full.missing_clis
    );
}

#[test]
fn cli_ensure_reinstalls_when_the_binary_is_gone() {
    // Повтор из подсказки должен лечить и том, где `current` цел, а бинарника нет.
    let rig = rig();
    manifest(&rig, "1.0.0");
    ensure(&rig, &[]);
    let binary = rig.prefix.join("claude/current/node_modules/.bin/fake-cli");
    fs::remove_file(&binary).unwrap();
    assert_eq!(only_missing(&report(&rig)).harness, "claude_code");
    ensure(&rig, &[]);
    assert!(binary.is_file());
}
