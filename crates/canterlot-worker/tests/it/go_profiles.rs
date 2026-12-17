//! Локальный CLI именованных профилей Go (`canterlot-worker go ...`).
//!
//! Проверки идут через настоящий бинарник воркера в изолированном временном
//! окружении и не запускают провайдеров, CLI харнессов или службу хаба.
//! Синтетические ключи передаются только в stdin; сообщения о падениях не
//! печатают захваченный вывод, чтобы секрет не попал в журнал проверки.

use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
};

use canterlot_worker::go_profiles::GoProfiles;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const WORKER: &str = env!("CARGO_BIN_EXE_canterlot-worker");
const SENTINEL_PREFIX: &str = "go-sentinel-test-key-";
const CONFIRM_CREATE: [&str; 2] = ["--confirm-extra-usage-off", "--confirm-distinct-quota"];
const CONFIRM_ROTATE: [&str; 3] = [
    "--confirm-same-subscription",
    "--confirm-extra-usage-off",
    "--confirm-distinct-quota",
];

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    account: String,
    profile_id: String,
    binding_revision: String,
    harnesses: Vec<String>,
    extra_usage_off_confirmed: bool,
    distinct_quota_confirmed: bool,
    source_state: String,
    provider_access: String,
    activation: String,
}

#[derive(PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct GoStatus {
    profiles: Vec<Profile>,
}

struct Rig {
    root: tempfile::TempDir,
    config: PathBuf,
    data_dir: PathBuf,
    home: PathBuf,
    xdg_config: PathBuf,
    xdg_data: PathBuf,
    xdg_state: PathBuf,
    xdg_cache: PathBuf,
    xdg_runtime: PathBuf,
}

impl Rig {
    fn new() -> Self {
        Self::build(true)
    }

    fn without_opencode() -> Self {
        Self::build(false)
    }

    fn build(with_opencode: bool) -> Self {
        let root = tempfile::tempdir().expect("create fixture root");
        set_mode(root.path(), 0o700);
        let base = root.path().to_path_buf();
        let data_dir = base.join("store");
        let home = base.join("home");
        let bin = base.join("bin");
        for dir in [&data_dir, &home, &bin] {
            fs::create_dir_all(dir).expect("create fixture directory");
            set_mode(dir, 0o700);
        }
        let xdg_config = base.join("xdg/config");
        let xdg_data = base.join("xdg/data");
        let xdg_state = base.join("xdg/state");
        let xdg_cache = base.join("xdg/cache");
        let xdg_runtime = base.join("xdg/run");
        for dir in [&xdg_config, &xdg_data, &xdg_state] {
            fs::create_dir_all(dir).expect("create XDG fixture directory");
            set_mode(dir, 0o700);
        }
        for dir in [&xdg_cache, &xdg_runtime] {
            fs::create_dir_all(dir).expect("create XDG fixture directory");
            set_mode(dir, 0o700);
        }
        let fake_opencode = bin.join("fake-opencode");
        if with_opencode {
            let record = base.join("legacy-opencode-args");
            fs::write(
                &fake_opencode,
                format!(
                    "#!/bin/sh\n\
                     for arg in \"$@\"; do printf '%s\\n' \"$arg\"; done > '{}'\n\
                     exit 0\n",
                    record.display()
                ),
            )
            .expect("write fake opencode");
            set_mode(&fake_opencode, 0o755);
        }
        let config = base.join("worker.toml");
        let mut text = format!(
            r#"hub_url = "https://hub.example.invalid"
ca_cert = "{base}/ca.pem"
token_file = "{base}/token"
machine_id = "00000000-0000-0000-0000-000000000001"
installation_id = "00000000-0000-0000-0000-000000000002"
restore_generation = "00000000-0000-0000-0000-000000000003"
data_dir = "{data_dir}"

[pi]
executable = "{base}/bin/pi"
account = "owner"
"#,
            base = base.display(),
            data_dir = data_dir.display(),
        );
        if with_opencode {
            text.push_str(&format!(
                r#"
[opencode]
executable = "{fake_opencode}"
account = "owner"
"#,
                fake_opencode = fake_opencode.display(),
            ));
        }
        fs::write(&config, text).expect("write worker config");
        set_mode(&config, 0o600);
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

    fn isolate(&self, command: &mut Command) {
        command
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
            .current_dir(&self.home);
    }

    fn go_command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(WORKER);
        command
            .arg("go")
            .args(args)
            .arg("--config")
            .arg(&self.config);
        self.isolate(&mut command);
        command
    }

    fn spawn_go(&self, args: &[&str]) -> Child {
        self.go_command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn worker")
    }

    fn go(&self, args: &[&str], stdin: &[u8]) -> Output {
        self.go_with_env(args, stdin, &[])
    }

    fn go_with_env(&self, args: &[&str], stdin: &[u8], env: &[(&str, &str)]) -> Output {
        let mut command = self.go_command(args);
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn worker");
        if let Some(mut input) = child.stdin.take() {
            let _ = input.write_all(stdin);
        }
        let output = child.wait_with_output().expect("wait for worker");
        self.assert_clean_output(&output);
        output
    }

    fn assert_clean_output(&self, output: &Output) {
        let root = self.root.path().to_string_lossy();
        let forbidden: [(&[u8], &str); 2] = [
            (SENTINEL_PREFIX.as_bytes(), "synthetic key sentinel"),
            (root.as_bytes(), "private fixture path"),
        ];
        for (needle, label) in forbidden {
            if contains_bytes(&output.stdout, needle) || contains_bytes(&output.stderr, needle) {
                panic!("go command output exposed {label}");
            }
        }
    }

    fn create(
        &self,
        account: &str,
        harnesses: &[&str],
        confirmations: &[&str],
        key: &str,
    ) -> Output {
        let input = format!("{key}\n");
        self.create_with_stdin(account, harnesses, confirmations, input.as_bytes())
    }

    fn create_with_stdin(
        &self,
        account: &str,
        harnesses: &[&str],
        confirmations: &[&str],
        stdin: &[u8],
    ) -> Output {
        let mut args = vec!["create", "--account", account];
        for harness in harnesses {
            args.push("--harness");
            args.push(*harness);
        }
        args.extend_from_slice(confirmations);
        self.go(&args, stdin)
    }

    fn rotate(
        &self,
        account: &str,
        expected_revision: &str,
        confirmations: &[&str],
        key: &str,
    ) -> Output {
        let mut args = vec![
            "rotate",
            "--account",
            account,
            "--expected-revision",
            expected_revision,
        ];
        args.extend_from_slice(confirmations);
        let input = format!("{key}\n");
        self.go(&args, input.as_bytes())
    }

    fn status(&self) -> GoStatus {
        let output = self.go(&["status", "--json"], b"");
        parse_status(&output)
    }

    fn key_source(&self, key: &str) -> PathBuf {
        let mut found = files_containing(self.root.path(), key.as_bytes());
        if found.len() != 1 {
            panic!("expected exactly one stored key source file under the fixture root");
        }
        found.remove(0)
    }

    fn keys_dir(&self, key: &str) -> PathBuf {
        self.key_source(key)
            .parent()
            .expect("key source has a parent")
            .to_path_buf()
    }

    fn profile_root(&self, key: &str) -> PathBuf {
        self.keys_dir(key)
            .parent()
            .expect("keys dir has a parent")
            .to_path_buf()
    }

    fn registry_root(&self) -> PathBuf {
        self.data_dir.join("go-profiles")
    }

    fn manifest_path(&self) -> PathBuf {
        self.registry_root().join("manifest.json")
    }
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set fixture permissions");
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut text = String::with_capacity(digest.len() * 2);
    for &byte in digest.iter() {
        text.push(HEX[(byte >> 4) as usize] as char);
        text.push(HEX[(byte & 0x0f) as usize] as char);
    }
    text
}

fn assert_no_key_digest(output: &Output, key: &str) {
    let with_newline = format!("{key}\n");
    for material in [key.as_bytes(), with_newline.as_bytes()] {
        let digest = sha256_hex(material);
        if contains_bytes(&output.stdout, digest.as_bytes())
            || contains_bytes(&output.stderr, digest.as_bytes())
        {
            panic!("go command output exposed a key fingerprint");
        }
    }
}

fn expect_success(output: &Output, context: &'static str) {
    if !output.status.success() {
        panic!("{context}: exit expected, got {:?}", output.status.code());
    }
    if !output.stderr.is_empty() {
        panic!("{context}: successful command wrote stderr");
    }
}

fn expect_failure(output: &Output, diagnostic: &'static str) {
    if output.status.code() != Some(1) {
        panic!(
            "{diagnostic}: expected exit 1, got {:?}",
            output.status.code()
        );
    }
    if !output.stdout.is_empty() {
        panic!("failed go command wrote stdout");
    }
    let stderr = match std::str::from_utf8(&output.stderr) {
        Ok(stderr) => stderr,
        Err(_) => panic!("failed go command wrote non-UTF-8 stderr"),
    };
    let expected = format!("go: {diagnostic}\n");
    if stderr != expected.as_str() {
        panic!("go command did not report the stable diagnostic {diagnostic}");
    }
}

fn expect_failure_named(output: &Output, diagnostic: &'static str, context: &str) {
    let expected = format!("go: {diagnostic}\n");
    if output.status.code() != Some(1)
        || !output.stdout.is_empty()
        || std::str::from_utf8(&output.stderr).ok() != Some(expected.as_str())
    {
        panic!("{context}: stable diagnostic {diagnostic} was not reported");
    }
}

fn parse_profile(output: &Output) -> Profile {
    expect_success(output, "go profile command");
    let text = match std::str::from_utf8(&output.stdout) {
        Ok(text) => text,
        Err(_) => panic!("go profile output was not UTF-8"),
    };
    let profile: Profile = match serde_json::from_str(text) {
        Ok(profile) => profile,
        Err(_) => panic!("go profile output was not one public profile JSON object"),
    };
    check_public_profile(&profile);
    profile
}

fn parse_status(output: &Output) -> GoStatus {
    expect_success(output, "go status");
    let text = match std::str::from_utf8(&output.stdout) {
        Ok(text) => text,
        Err(_) => panic!("go status output was not UTF-8"),
    };
    let status: GoStatus = match serde_json::from_str(text) {
        Ok(status) => status,
        Err(_) => panic!("go status output was not the public status JSON shape"),
    };
    let mut accounts = std::collections::BTreeSet::new();
    let mut identities = std::collections::BTreeSet::new();
    for profile in &status.profiles {
        check_public_profile(profile);
        if !accounts.insert(profile.account.as_str()) {
            panic!("status listed one account more than once");
        }
        if !identities.insert(profile.profile_id.as_str()) {
            panic!("status listed one profile identity more than once");
        }
    }
    status
}

fn check_public_profile(profile: &Profile) {
    if !valid_account(&profile.account) {
        panic!("profile account is not a public valid account");
    }
    check_opaque_token(&profile.profile_id, "profile_id");
    if profile.profile_id == profile.account {
        panic!("profile_id must be a stable opaque identity, not the account name");
    }
    check_opaque_token(&profile.binding_revision, "binding_revision");
    if profile.harnesses.is_empty()
        || profile
            .harnesses
            .iter()
            .any(|harness| harness != "pi" && harness != "opencode")
    {
        panic!("profile harnesses must name only pi and opencode");
    }
    let mut sorted = profile.harnesses.clone();
    sorted.sort();
    sorted.dedup();
    if sorted != profile.harnesses {
        panic!("profile harnesses must be a unique sorted set");
    }
    if !profile.extra_usage_off_confirmed || !profile.distinct_quota_confirmed {
        panic!("a listed profile must carry both owner confirmations");
    }
    if !matches!(
        profile.source_state.as_str(),
        "ok" | "missing" | "changed" | "linked" | "overpermissive"
    ) {
        panic!("profile source_state is not a public stable state");
    }
    if profile.provider_access != "unverified" {
        panic!("local profile state must not claim provider access");
    }
    if profile.activation != "disabled" {
        panic!("named live activation must stay disabled");
    }
}

fn valid_account(account: &str) -> bool {
    !account.is_empty()
        && account.len() <= 40
        && account
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn harnesses_are(actual: &[String], expected: &[&str]) -> bool {
    actual.len() == expected.len()
        && actual
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual.as_str() == *expected)
}

fn check_opaque_token(value: &str, field: &'static str) {
    if value.is_empty()
        || value.len() > 256
        || !value.bytes().all(|byte| byte.is_ascii_graphic())
        || value.contains(SENTINEL_PREFIX)
    {
        panic!("{field} must be a non-empty opaque printable token");
    }
}

fn profile_of<'a>(status: &'a GoStatus, account: &str) -> &'a Profile {
    let mut found = status.profiles.iter().filter(|p| p.account == account);
    let profile = match found.next() {
        Some(profile) => profile,
        None => panic!("status omitted an expected profile account"),
    };
    if found.next().is_some() {
        panic!("status listed an expected account more than once");
    }
    profile
}

fn expect_same_profile(left: &Profile, right: &Profile, message: &'static str) {
    if left != right {
        panic!("{message}");
    }
}

fn files_containing(root: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => panic!("fixture directory is readable"),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => panic!("fixture directory entry is readable"),
            };
            let path = entry.path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(_) => panic!("fixture metadata is readable"),
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                dirs.push(path);
            } else if metadata.is_file() && metadata.len() <= 1_048_576 {
                let bytes = match fs::read(&path) {
                    Ok(bytes) => bytes,
                    Err(_) => panic!("fixture file is readable"),
                };
                if contains_bytes(&bytes, needle) {
                    found.push(path);
                }
            }
        }
    }
    found.sort();
    found
}

fn key(label: &str) -> String {
    format!("{SENTINEL_PREFIX}{label}-000000000000000000000000")
}

fn write_key_copy(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        set_mode(parent, 0o700);
    }
    if path.exists() {
        set_mode(path, 0o600);
    }
    fs::write(path, bytes).expect("write tampered key source");
    set_mode(path, 0o600);
}

#[test]
fn legacy_opencode_command_still_works_without_named_profiles() {
    let rig = Rig::new();
    let mut command = Command::new(WORKER);
    command
        .args(["opencode", "auth", "list", "--config"])
        .arg(&rig.config);
    rig.isolate(&mut command);
    let output = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run legacy opencode command");
    expect_success(&output, "legacy opencode auth list");
    let record = fs::read_to_string(rig.root.path().join("legacy-opencode-args"))
        .expect("fake opencode recorded its arguments");
    let args: Vec<&str> = record.lines().collect();
    if args != ["auth", "list", "--standalone"] {
        panic!("legacy opencode auth arguments changed");
    }
}

#[test]
fn shared_and_pi_only_profiles_keep_explicit_distinct_identities() {
    let rig = Rig::new();
    let key_a = key("shared-alpha");
    let created_a = rig.create("alpha", &["opencode", "pi"], &CONFIRM_CREATE, &key_a);
    let profile_a = parse_profile(&created_a);
    if profile_a.account != "alpha"
        || !harnesses_are(&profile_a.harnesses, &["opencode", "pi"])
        || profile_a.source_state != "ok"
    {
        panic!("shared profile metadata is wrong");
    }

    let key_b = key("pi-only-beta");
    let created_b = rig.create("beta", &["pi"], &CONFIRM_CREATE, &key_b);
    let profile_b = parse_profile(&created_b);
    if profile_b.account != "beta"
        || !harnesses_are(&profile_b.harnesses, &["pi"])
        || profile_b.source_state != "ok"
    {
        panic!("pi-only profile metadata is wrong");
    }
    if profile_a.profile_id == profile_b.profile_id {
        panic!("distinct accounts must have distinct opaque profile identities");
    }

    let status = rig.status();
    if status.profiles.len() != 2 {
        panic!("status must show exactly one current version per account");
    }
    expect_same_profile(
        profile_of(&status, "alpha"),
        &profile_a,
        "alpha changed across restart",
    );
    expect_same_profile(
        profile_of(&status, "beta"),
        &profile_b,
        "beta changed across restart",
    );
}

#[test]
fn pi_only_profile_does_not_require_or_add_opencode() {
    let rig = Rig::without_opencode();
    let output = rig.create("gamma", &["pi"], &CONFIRM_CREATE, &key("pi-only-gamma"));
    let profile = parse_profile(&output);
    if !harnesses_are(&profile.harnesses, &["pi"]) || profile.source_state != "ok" {
        panic!("pi-only profile must stay pi-only without OpenCode");
    }
    let status = rig.status();
    if status.profiles.len() != 1
        || !harnesses_are(&profile_of(&status, "gamma").harnesses, &["pi"])
    {
        panic!("status added a harness that the owner did not enable");
    }
}

#[test]
fn invalid_accounts_are_rejected_without_creating_profile_or_path() {
    let rig = Rig::new();
    let invalid_key = key("invalid-account");
    let too_long = "a".repeat(41);
    for bad in [
        "",
        "Upper",
        "has space",
        "under_score",
        "ünï",
        "..",
        "../alpha",
        "alpha/beta",
        too_long.as_str(),
    ] {
        let args = [
            "create",
            "--account",
            bad,
            "--harness",
            "pi",
            "--confirm-extra-usage-off",
            "--confirm-distinct-quota",
        ];
        let input = format!("{invalid_key}\n");
        let output = rig.go(&args, input.as_bytes());
        expect_failure(&output, "go_profile_account_invalid");
    }
    if !files_containing(rig.root.path(), invalid_key.as_bytes()).is_empty() {
        panic!("an invalid account attempt stored key material");
    }
    if !rig.status().profiles.is_empty() {
        panic!("an invalid account attempt created a profile");
    }

    let good = rig.create("alpha", &["pi"], &CONFIRM_CREATE, &invalid_key);
    let profile = parse_profile(&good);
    if profile.account != "alpha" {
        panic!("valid account could not be created after rejected inputs");
    }
}

#[test]
fn unknown_harness_is_rejected_without_creating_profile() {
    let rig = Rig::new();
    let rejected_key = key("unknown-harness");
    for harnesses in [&["codex"][..], &["pi", "codex"][..]] {
        let output = rig.create("alpha", harnesses, &CONFIRM_CREATE, &rejected_key);
        expect_failure(&output, "go_profile_harness_invalid");
    }
    if !files_containing(rig.root.path(), rejected_key.as_bytes()).is_empty() {
        panic!("a rejected harness attempt stored key material");
    }
    if !rig.status().profiles.is_empty() {
        panic!("a rejected harness attempt created a profile");
    }
    let output = rig.create("alpha", &["pi"], &CONFIRM_CREATE, &rejected_key);
    parse_profile(&output);
}

#[test]
fn duplicate_account_creation_is_rejected_without_reassignment() {
    let rig = Rig::new();
    let original = parse_profile(&rig.create(
        "alpha",
        &["opencode", "pi"],
        &CONFIRM_CREATE,
        &key("duplicate-original"),
    ));
    let second_key = key("duplicate-second");
    let output = rig.create("alpha", &["pi"], &CONFIRM_CREATE, &second_key);
    expect_failure(&output, "go_profile_already_exists");
    if !files_containing(rig.root.path(), second_key.as_bytes()).is_empty() {
        panic!("a rejected duplicate account stored its key");
    }
    let status = rig.status();
    if status.profiles.len() != 1 {
        panic!("duplicate account attempt changed the profile count");
    }
    expect_same_profile(
        profile_of(&status, "alpha"),
        &original,
        "duplicate account attempt reassigned the existing profile",
    );
}

#[test]
fn the_same_key_under_another_account_is_rejected_on_create_and_rotation() {
    let rig = Rig::new();
    let shared_key = key("same-source-alpha");
    let alpha = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &shared_key));

    let duplicate_create = rig.create("beta", &["pi"], &CONFIRM_CREATE, &shared_key);
    expect_failure(&duplicate_create, "go_profile_source_duplicate");
    let status = rig.status();
    if status.profiles.len() != 1 {
        panic!("duplicate source creation must not add another account");
    }
    expect_same_profile(
        profile_of(&status, "alpha"),
        &alpha,
        "alpha changed after duplicate source",
    );

    let beta_key = key("same-source-beta");
    let beta = parse_profile(&rig.create("beta", &["pi"], &CONFIRM_CREATE, &beta_key));
    if beta.profile_id == alpha.profile_id {
        panic!("another account with another key needs its own identity");
    }

    let duplicate_rotation =
        rig.rotate("alpha", &alpha.binding_revision, &CONFIRM_ROTATE, &beta_key);
    expect_failure(&duplicate_rotation, "go_profile_source_duplicate");
    let status = rig.status();
    expect_same_profile(
        profile_of(&status, "alpha"),
        &alpha,
        "alpha changed after duplicate rotation",
    );
    expect_same_profile(
        profile_of(&status, "beta"),
        &beta,
        "beta changed after duplicate rotation",
    );

    let rotated = parse_profile(&rig.rotate(
        "alpha",
        &alpha.binding_revision,
        &CONFIRM_ROTATE,
        &key("same-source-alpha-next"),
    ));
    if rotated.binding_revision == alpha.binding_revision || rotated.profile_id != alpha.profile_id
    {
        panic!("valid rotation did not advance the revision of the same profile");
    }
}

#[test]
fn missing_attestations_block_creation_and_rotation() {
    let rig = Rig::new();
    let first_key = key("attestation-first");
    for confirmations in [
        &["--confirm-distinct-quota"][..],
        &["--confirm-extra-usage-off"][..],
    ] {
        let output = rig.create("alpha", &["pi"], confirmations, &first_key);
        expect_failure(&output, "go_profile_confirmation_required");
    }
    if !files_containing(rig.root.path(), first_key.as_bytes()).is_empty() {
        panic!("a create without confirmations stored key material");
    }
    let original = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &first_key));

    let next_key = key("attestation-next");
    let missing_rotate: [&[&str]; 3] = [
        &["--confirm-extra-usage-off", "--confirm-distinct-quota"],
        &["--confirm-same-subscription", "--confirm-distinct-quota"],
        &["--confirm-same-subscription", "--confirm-extra-usage-off"],
    ];
    for confirmations in missing_rotate {
        let output = rig.rotate(
            "alpha",
            &original.binding_revision,
            confirmations,
            &next_key,
        );
        expect_failure(&output, "go_profile_confirmation_required");
    }
    if !files_containing(rig.root.path(), next_key.as_bytes()).is_empty() {
        panic!("a rotation without renewed confirmations stored key material");
    }
    let status = rig.status();
    if status.profiles.len() != 1 {
        panic!("a blocked rotation changed the profile count");
    }
    expect_same_profile(
        profile_of(&status, "alpha"),
        &original,
        "a blocked rotation changed the current profile revision or source",
    );

    let rotated = parse_profile(&rig.rotate(
        "alpha",
        &original.binding_revision,
        &CONFIRM_ROTATE,
        &next_key,
    ));
    if rotated.profile_id != original.profile_id
        || rotated.binding_revision == original.binding_revision
        || rotated.source_state != "ok"
    {
        panic!("rotation with all renewed confirmations did not succeed");
    }
}

#[test]
fn rotation_preserves_identity_and_rejects_stale_revision() {
    let rig = Rig::new();
    let original = parse_profile(&rig.create(
        "alpha",
        &["opencode", "pi"],
        &CONFIRM_CREATE,
        &key("rotation-first"),
    ));
    let rotated = parse_profile(&rig.rotate(
        "alpha",
        &original.binding_revision,
        &CONFIRM_ROTATE,
        &key("rotation-second"),
    ));
    if rotated.account != original.account
        || rotated.profile_id != original.profile_id
        || rotated.binding_revision == original.binding_revision
        || rotated.harnesses != original.harnesses
        || rotated.source_state != "ok"
    {
        panic!("rotation did not preserve the profile identity with a new revision");
    }
    let status = rig.status();
    if status.profiles.len() != 1 {
        panic!("rotation must leave exactly one current version for the account");
    }
    expect_same_profile(
        profile_of(&status, "alpha"),
        &rotated,
        "rotated profile changed across restart",
    );

    let stale_key = key("rotation-stale");
    let stale = rig.rotate(
        "alpha",
        &original.binding_revision,
        &CONFIRM_ROTATE,
        &stale_key,
    );
    expect_failure(&stale, "go_profile_revision_stale");
    if !files_containing(rig.root.path(), stale_key.as_bytes()).is_empty() {
        panic!("a stale rotation wrote its key material");
    }
    let status = rig.status();
    if status.profiles.len() != 1 {
        panic!("stale rotation changed the profile count");
    }
    expect_same_profile(
        profile_of(&status, "alpha"),
        &rotated,
        "stale rotation changed the current profile",
    );

    let next = parse_profile(&rig.rotate(
        "alpha",
        &rotated.binding_revision,
        &CONFIRM_ROTATE,
        &key("rotation-third"),
    ));
    if next.profile_id != original.profile_id || next.binding_revision == rotated.binding_revision {
        panic!("valid rotation after stale attempt did not advance the revision");
    }
}

#[test]
fn wrong_or_changed_source_content_is_reported() {
    for copy_other_profile in [false, true] {
        let rig = Rig::new();
        let alpha_key = key("source-alpha");
        let alpha = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &alpha_key));
        let beta_key = key("source-beta");
        let beta = parse_profile(&rig.create("beta", &["pi"], &CONFIRM_CREATE, &beta_key));
        let alpha_source = rig.key_source(&alpha_key);

        if copy_other_profile {
            let beta_source = rig.key_source(&beta_key);
            let bytes = fs::read(&beta_source).expect("read beta key source");
            write_key_copy(&alpha_source, &bytes);
        } else {
            let wrong_key = key("changed-arbitrary");
            write_key_copy(&alpha_source, wrong_key.as_bytes());
        }

        let status = rig.status();
        if status.profiles.len() != 2 {
            panic!("tampering source content changed the profile list");
        }
        let alpha_after = profile_of(&status, "alpha");
        let beta_after = profile_of(&status, "beta");
        if alpha_after.source_state != "changed" {
            panic!("changed or wrong key source content was not reported as changed");
        }
        if beta_after.source_state != "ok" {
            panic!("one profile's source corruption affected another profile");
        }
        let mut expected_alpha = alpha.clone();
        expected_alpha.source_state = "changed".to_owned();
        expect_same_profile(
            alpha_after,
            &expected_alpha,
            "tampered alpha metadata changed",
        );
        expect_same_profile(beta_after, &beta, "beta metadata changed");
    }
}

#[test]
fn missing_source_is_reported() {
    let rig = Rig::new();
    let source_key = key("missing-source");
    let created = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &source_key));
    let source = rig.key_source(&source_key);
    set_mode(source.parent().expect("source has a parent"), 0o700);
    fs::remove_file(&source).expect("remove key source");

    let status = rig.status();
    if status.profiles.len() != 1 {
        panic!("missing source removed the profile metadata");
    }
    let mut expected = created;
    expected.source_state = "missing".to_owned();
    expect_same_profile(
        profile_of(&status, "alpha"),
        &expected,
        "missing source state was not reported",
    );
}

#[test]
fn linked_source_is_reported() {
    let rig = Rig::new();
    let source_key = key("linked-source");
    let created = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &source_key));
    let source = rig.key_source(&source_key);
    let target = rig.root.path().join("linked-source-target");
    fs::write(&target, source_key.as_bytes()).expect("write link target");
    set_mode(&target, 0o600);
    set_mode(source.parent().expect("source has a parent"), 0o700);
    fs::remove_file(&source).expect("remove regular key source");
    symlink(&target, &source).expect("link key source");

    let status = rig.status();
    if status.profiles.len() != 1 {
        panic!("linked source removed the profile metadata");
    }
    let mut expected = created;
    expected.source_state = "linked".to_owned();
    expect_same_profile(
        profile_of(&status, "alpha"),
        &expected,
        "linked source state was not reported",
    );
}

#[test]
fn overpermissive_source_is_reported() {
    let rig = Rig::new();
    let source_key = key("overpermissive-source");
    let created = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &source_key));
    let source = rig.key_source(&source_key);
    set_mode(&source, 0o644);

    let status = rig.status();
    if status.profiles.len() != 1 {
        panic!("overpermissive source removed the profile metadata");
    }
    let mut expected = created;
    expected.source_state = "overpermissive".to_owned();
    expect_same_profile(
        profile_of(&status, "alpha"),
        &expected,
        "overpermissive source state was not reported",
    );
}

#[test]
fn key_material_comes_only_from_bounded_stdin() {
    let rig = Rig::new();
    let env_key = key("env-only");
    let output = rig.go_with_env(
        &[
            "create",
            "--account",
            "alpha",
            "--harness",
            "pi",
            "--confirm-extra-usage-off",
            "--confirm-distinct-quota",
        ],
        b"",
        &[
            ("OPENCODE_GO_API_KEY", env_key.as_str()),
            ("CANTERLOT_GO_KEY", env_key.as_str()),
            ("GO_PROFILE_KEY", env_key.as_str()),
        ],
    );
    expect_failure(&output, "go_profile_key_missing");
    if !files_containing(rig.root.path(), env_key.as_bytes()).is_empty() {
        panic!("key material was read from the environment");
    }

    let args = [
        "create",
        "--account",
        "alpha",
        "--harness",
        "pi",
        "--confirm-extra-usage-off",
        "--confirm-distinct-quota",
    ];
    for empty_input in [&b""[..], &b"\n"[..], &b"  \r\n"[..]] {
        let output = rig.go(&args, empty_input);
        expect_failure(&output, "go_profile_key_missing");
    }

    let oversized = format!("{SENTINEL_PREFIX}{}", "x".repeat(8192));
    let huge = rig.create("alpha", &["pi"], &CONFIRM_CREATE, &oversized);
    expect_failure(&huge, "go_profile_key_too_large");
    if !files_containing(rig.root.path(), SENTINEL_PREFIX.as_bytes()).is_empty() {
        panic!("oversized stdin key material was stored");
    }
    if !rig.status().profiles.is_empty() {
        panic!("a rejected stdin key created a profile");
    }

    let valid_key = key("bounded-valid");
    let profile = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &valid_key));
    if profile.source_state != "ok" {
        panic!("bounded valid stdin key was not accepted after rejected inputs");
    }
}

#[test]
fn status_exposes_only_safe_public_metadata() {
    let rig = Rig::new();
    let source_key = key("status-safe");
    let created_output = rig.create("alpha", &["opencode", "pi"], &CONFIRM_CREATE, &source_key);
    assert_no_key_digest(&created_output, &source_key);
    let created = parse_profile(&created_output);

    let output = rig.go(&["status", "--json"], b"");
    assert_no_key_digest(&output, &source_key);
    let status = parse_status(&output);
    if status.profiles.len() != 1
        || !harnesses_are(&profile_of(&status, "alpha").harnesses, &["opencode", "pi"])
    {
        panic!("status did not list exactly one current profile");
    }
    let listed = profile_of(&status, "alpha");
    expect_same_profile(
        listed,
        &created,
        "status metadata diverged from created metadata",
    );
    if listed.profile_id == source_key || listed.binding_revision == source_key {
        panic!("opaque metadata repeated key material");
    }
}

#[test]
fn status_maps_broken_config_to_safe_diagnostic() {
    let rig = Rig::new();
    fs::write(
        &rig.config,
        format!("hub_url = \"{}\"\nthis is not toml\n", SENTINEL_PREFIX),
    )
    .expect("break fixture config");
    let output = rig.go(&["status", "--json"], b"");
    expect_failure(&output, "go_profile_config_invalid");
}

fn expect_go_error<T>(
    result: Result<T, canterlot_worker::go_profiles::GoProfileError>,
    expected: &'static str,
) {
    let error = match result {
        Ok(_) => panic!("operation must fail with {expected}"),
        Err(error) => error,
    };
    if error.code() != expected {
        panic!(
            "unexpected error code; expected {expected}, got {}",
            error.code()
        );
    }
}

fn sized_key(label: &str, len: usize) -> String {
    let mut value = format!("{SENTINEL_PREFIX}{label}");
    while value.len() < len {
        value.push('k');
    }
    if value.len() != len {
        panic!("fixture key prefix is too long");
    }
    value
}

#[test]
fn strict_key_validation_bounds_material_and_line_endings() {
    let rig = Rig::new();
    let invalid = vec![
        format!("{SENTINEL_PREFIX}space key\n").into_bytes(),
        format!("{SENTINEL_PREFIX}tab\tkey\n").into_bytes(),
        format!("{SENTINEL_PREFIX}multi\nline\n").into_bytes(),
        format!("{SENTINEL_PREFIX}cr\rkey\n").into_bytes(),
        format!("{SENTINEL_PREFIX}trailing \n").into_bytes(),
        format!("{SENTINEL_PREFIX}nul\0key\n").into_bytes(),
        format!("{SENTINEL_PREFIX}del\x7fkey\n").into_bytes(),
        format!("{SENTINEL_PREFIX}non-ascii-é\n").into_bytes(),
    ];
    for input in &invalid {
        let output = rig.create_with_stdin("alpha", &["pi"], &CONFIRM_CREATE, input);
        expect_failure(&output, "go_profile_key_invalid");
    }
    if !files_containing(rig.root.path(), SENTINEL_PREFIX.as_bytes()).is_empty() {
        panic!("an invalid key input stored key material");
    }
    if !rig.status().profiles.is_empty() {
        panic!("an invalid key input created a profile");
    }
    let accepted = parse_profile(&rig.create(
        "alpha",
        &["pi"],
        &CONFIRM_CREATE,
        &key("valid-after-invalid"),
    ));
    if accepted.source_state != "ok" {
        panic!("valid key was not accepted after invalid inputs");
    }

    let boundary = Rig::new();
    let key_crlf = sized_key("edge-crlf", 4096);
    let mut input_crlf = key_crlf.clone().into_bytes();
    input_crlf.extend_from_slice(b"\r\n");
    let created =
        parse_profile(&boundary.create_with_stdin("alpha", &["pi"], &CONFIRM_CREATE, &input_crlf));
    if created.source_state != "ok" {
        panic!("4096 byte key with terminal CRLF must be accepted");
    }
    let source = boundary.key_source(&key_crlf);
    let stored = fs::read(&source).expect("read stored bounded key");
    if stored.as_slice() != key_crlf.as_bytes() {
        panic!("stored key must have only the terminal line ending removed");
    }

    let key_lf = sized_key("edge-lf", 4096);
    let mut input_lf = key_lf.clone().into_bytes();
    input_lf.push(b'\n');
    let created_lf =
        parse_profile(&boundary.create_with_stdin("beta", &["pi"], &CONFIRM_CREATE, &input_lf));
    if created_lf.source_state != "ok" {
        panic!("4096 byte key with terminal LF must be accepted");
    }

    let over_lf = sized_key("over-lf", 4097);
    let mut input = over_lf.clone().into_bytes();
    input.push(b'\n');
    let output = boundary.create_with_stdin("gamma", &["pi"], &CONFIRM_CREATE, &input);
    expect_failure(&output, "go_profile_key_too_large");
    if !files_containing(boundary.root.path(), over_lf.as_bytes()).is_empty() {
        panic!("an oversized key was stored");
    }

    let over_crlf = sized_key("over-crlf", 4097);
    let mut input = over_crlf.clone().into_bytes();
    input.extend_from_slice(b"\r\n");
    let output = boundary.create_with_stdin("delta", &["pi"], &CONFIRM_CREATE, &input);
    expect_failure(&output, "go_profile_key_too_large");
    if !files_containing(boundary.root.path(), over_crlf.as_bytes()).is_empty() {
        panic!("an oversized CRLF key was stored");
    }

    let over_raw = sized_key("over-raw", 4098);
    let output =
        boundary.create_with_stdin("epsilon", &["pi"], &CONFIRM_CREATE, over_raw.as_bytes());
    expect_failure(&output, "go_profile_key_too_large");
    if !files_containing(boundary.root.path(), over_raw.as_bytes()).is_empty() {
        panic!("an oversized raw key was stored");
    }
    if boundary.status().profiles.len() != 2 {
        panic!("rejected oversized keys changed the profile list");
    }
}

#[test]
fn concurrent_creates_for_one_key_publish_exactly_one_profile() {
    let rig = Rig::new();
    let shared_key = key("concurrent-shared");
    let create_a = [
        "create",
        "--account",
        "racer-a",
        "--harness",
        "pi",
        "--confirm-extra-usage-off",
        "--confirm-distinct-quota",
    ];
    let create_b = [
        "create",
        "--account",
        "racer-b",
        "--harness",
        "pi",
        "--confirm-extra-usage-off",
        "--confirm-distinct-quota",
    ];
    let mut child_a = rig.spawn_go(&create_a);
    let mut child_b = rig.spawn_go(&create_b);
    let input = format!("{shared_key}\n");
    for child in [&mut child_a, &mut child_b] {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.as_bytes());
        }
    }
    let output_a = child_a.wait_with_output().expect("wait racer-a");
    rig.assert_clean_output(&output_a);
    let output_b = child_b.wait_with_output().expect("wait racer-b");
    rig.assert_clean_output(&output_b);
    let success_a = output_a.status.success();
    let success_b = output_b.status.success();
    if success_a == success_b {
        panic!("exactly one concurrent create for one key must succeed");
    }
    let (winner, losing_output) = if success_a {
        let profile = parse_profile(&output_a);
        if profile.account != "racer-a" {
            panic!("winning concurrent profile has the wrong account");
        }
        (profile, output_b)
    } else {
        let profile = parse_profile(&output_b);
        if profile.account != "racer-b" {
            panic!("winning concurrent profile has the wrong account");
        }
        (profile, output_a)
    };
    expect_failure(&losing_output, "go_profile_source_duplicate");
    let status = rig.status();
    if status.profiles.len() != 1 {
        panic!("concurrent duplicate source created more than one profile");
    }
    expect_same_profile(
        profile_of(&status, &winner.account),
        &winner,
        "concurrent winner metadata changed",
    );
    if files_containing(rig.root.path(), shared_key.as_bytes()).len() != 1 {
        panic!("concurrent duplicate source left extra key copies");
    }
}

#[test]
fn active_shared_leases_block_rotation_and_stale_access_is_rejected() {
    let rig = Rig::new();
    let first_key = key("lease-first");
    let first =
        parse_profile(&rig.create("alpha", &["opencode", "pi"], &CONFIRM_CREATE, &first_key));
    let lock_path = rig.profile_root(&first_key).join("lock");
    let lock_inode = fs::metadata(&lock_path).expect("lock metadata").ino();
    let profiles = GoProfiles::new(rig.data_dir.to_path_buf());
    let lease = match profiles.acquire("alpha") {
        Ok(lease) => lease,
        Err(error) => panic!("acquire failed: {}", error.code()),
    };
    if lease.profile_id() != first.profile_id
        || lease.binding_revision() != first.binding_revision
        || fs::read(lease.key_file()).ok().as_deref() != Some(first_key.as_bytes())
    {
        panic!("verified lease does not expose the current profile and key source");
    }
    let second_lease = match profiles.acquire("alpha") {
        Ok(lease) => lease,
        Err(error) => panic!("second shared acquire failed: {}", error.code()),
    };
    let second_key = key("lease-second");
    let blocked = rig.rotate(
        "alpha",
        &first.binding_revision,
        &CONFIRM_ROTATE,
        &second_key,
    );
    expect_failure(&blocked, "go_profile_rotation_busy");
    if !files_containing(rig.root.path(), second_key.as_bytes()).is_empty() {
        panic!("blocked rotation wrote its key material");
    }
    drop(lease);
    let still_blocked = rig.rotate(
        "alpha",
        &first.binding_revision,
        &CONFIRM_ROTATE,
        &second_key,
    );
    expect_failure(&still_blocked, "go_profile_rotation_busy");
    let status = rig.status();
    if status.profiles.len() != 1 {
        panic!("blocked rotation changed the profile list");
    }
    expect_same_profile(
        profile_of(&status, "alpha"),
        &first,
        "blocked rotation changed the current profile",
    );
    drop(second_lease);

    let second = parse_profile(&rig.rotate(
        "alpha",
        &first.binding_revision,
        &CONFIRM_ROTATE,
        &second_key,
    ));
    if second.profile_id != first.profile_id
        || second.binding_revision == first.binding_revision
        || second.source_state != "ok"
    {
        panic!("rotation after lease release did not preserve identity with a new revision");
    }
    if fs::metadata(&lock_path)
        .expect("lock metadata after rotation")
        .ino()
        != lock_inode
    {
        panic!("rotation replaced the stable profile lock file");
    }
    if !files_containing(rig.root.path(), first_key.as_bytes()).is_empty() {
        panic!("rotated-out key remains stored under the fixture root");
    }
    let current = match profiles.acquire("alpha") {
        Ok(lease) => lease,
        Err(error) => panic!("acquire after rotation failed: {}", error.code()),
    };
    if current.binding_revision() != second.binding_revision
        || fs::read(current.key_file()).ok().as_deref() != Some(second_key.as_bytes())
    {
        panic!("verified access after rotation did not use the new version");
    }
    let stale = profiles.acquire_pinned("alpha", &first.profile_id, &first.binding_revision);
    expect_go_error(stale, "go_profile_revision_stale");
    let wrong_profile = profiles.acquire_pinned(
        "alpha",
        "00000000-0000-4000-8000-000000000099",
        &second.binding_revision,
    );
    expect_go_error(wrong_profile, "go_profile_revision_stale");
}

#[test]
fn invalid_sources_reject_verified_access_and_rotation() {
    for (variant, expected_state, expected_code) in [
        ("missing", "missing", "go_profile_source_missing"),
        ("changed", "changed", "go_profile_source_changed"),
        ("linked", "linked", "go_profile_source_linked"),
        (
            "overpermissive",
            "overpermissive",
            "go_profile_source_overpermissive",
        ),
        ("hardlink", "linked", "go_profile_source_linked"),
    ] {
        let rig = Rig::new();
        let label = format!("access-{variant}");
        let source_key = key(&label);
        let profile = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &source_key));
        let source = rig.key_source(&source_key);
        match variant {
            "missing" => {
                set_mode(source.parent().expect("source parent"), 0o700);
                fs::remove_file(&source).expect("remove key source");
            }
            "changed" => {
                let changed_key = key("access-altered");
                if changed_key == source_key || changed_key.len() != source_key.len() {
                    panic!("changed source fixture must differ at the same length for {variant}");
                }
                write_key_copy(&source, changed_key.as_bytes());
            }
            "linked" => {
                let target = rig.root.path().join("access-link-target");
                fs::write(&target, source_key.as_bytes()).expect("write link target");
                set_mode(&target, 0o600);
                set_mode(source.parent().expect("source parent"), 0o700);
                fs::remove_file(&source).expect("remove key source");
                symlink(&target, &source).expect("link key source");
            }
            "overpermissive" => set_mode(&source, 0o644),
            "hardlink" => {
                let extra = rig.root.path().join("access-hardlink");
                fs::hard_link(&source, &extra).expect("hard link key source");
            }
            _ => unreachable!(),
        }
        let status = rig.status();
        let actual_state = status
            .profiles
            .iter()
            .find(|profile| profile.account == "alpha")
            .map(|profile| profile.source_state.as_str());
        if status.profiles.len() != 1 || actual_state != Some(expected_state) {
            panic!(
                "invalid source {variant} reported state {actual_state:?}, expected {expected_state}"
            );
        }
        let profiles = GoProfiles::new(rig.data_dir.to_path_buf());
        match profiles.acquire("alpha") {
            Err(error) if error.code() == expected_code => {}
            Err(error) => panic!(
                "invalid source {variant} acquire code {}, expected {expected_code}",
                error.code()
            ),
            Ok(_) => panic!("invalid source {variant} acquire unexpectedly succeeded"),
        }
        let next_key = key("access-next");
        let rotate = rig.rotate(
            "alpha",
            &profile.binding_revision,
            &CONFIRM_ROTATE,
            &next_key,
        );
        let context = format!("invalid source {variant} rotation");
        expect_failure_named(&rotate, expected_code, &context);
        if !files_containing(rig.root.path(), next_key.as_bytes()).is_empty() {
            panic!("rotation of invalid source {variant} wrote new key material");
        }
    }
}

#[test]
fn bad_private_directories_are_not_followed() {
    let overpermissive = Rig::new();
    let key_a = key("bad-profile-mode");
    parse_profile(&overpermissive.create("alpha", &["pi"], &CONFIRM_CREATE, &key_a));
    set_mode(&overpermissive.profile_root(&key_a), 0o755);
    let status = overpermissive.status();
    if status.profiles.len() != 1 || profile_of(&status, "alpha").source_state != "overpermissive" {
        panic!("overpermissive profile directory was not reported");
    }
    let profiles = GoProfiles::new(overpermissive.data_dir.to_path_buf());
    expect_go_error(
        profiles.acquire("alpha"),
        "go_profile_source_overpermissive",
    );
    let rotate = overpermissive.rotate(
        "alpha",
        &status.profiles[0].binding_revision,
        &CONFIRM_ROTATE,
        &key("bad-profile-mode-next"),
    );
    expect_failure(&rotate, "go_profile_source_overpermissive");

    let linked_root = Rig::new();
    let key_b = key("bad-profile-link");
    let profile = parse_profile(&linked_root.create("alpha", &["pi"], &CONFIRM_CREATE, &key_b));
    let profile_root = linked_root.profile_root(&key_b);
    let moved = linked_root.root.path().join("moved-profile-root");
    fs::rename(&profile_root, &moved).expect("move profile root");
    symlink(&moved, &profile_root).expect("link profile root");
    let status = linked_root.status();
    if status.profiles.len() != 1 || profile_of(&status, "alpha").source_state != "linked" {
        panic!("symlinked profile directory was not reported as linked");
    }
    let profiles = GoProfiles::new(linked_root.data_dir.to_path_buf());
    expect_go_error(profiles.acquire("alpha"), "go_profile_source_linked");
    let rotate = linked_root.rotate(
        "alpha",
        &profile.binding_revision,
        &CONFIRM_ROTATE,
        &key("bad-profile-link-next"),
    );
    expect_failure(&rotate, "go_profile_source_linked");

    let linked_keys = Rig::new();
    let key_c = key("bad-keys-link");
    let profile = parse_profile(&linked_keys.create("alpha", &["pi"], &CONFIRM_CREATE, &key_c));
    let keys_dir = linked_keys.keys_dir(&key_c);
    let moved_keys = linked_keys.root.path().join("moved-keys-dir");
    fs::rename(&keys_dir, &moved_keys).expect("move keys dir");
    symlink(&moved_keys, &keys_dir).expect("link keys dir");
    let status = linked_keys.status();
    if status.profiles.len() != 1 || profile_of(&status, "alpha").source_state != "linked" {
        panic!("symlinked keys directory was not reported as linked");
    }
    let profiles = GoProfiles::new(linked_keys.data_dir.to_path_buf());
    expect_go_error(profiles.acquire("alpha"), "go_profile_source_linked");
    let rotate = linked_keys.rotate(
        "alpha",
        &profile.binding_revision,
        &CONFIRM_ROTATE,
        &key("bad-keys-link-next"),
    );
    expect_failure(&rotate, "go_profile_source_linked");

    let registry = Rig::new();
    let key_d = key("bad-registry-mode");
    let profile = parse_profile(&registry.create("alpha", &["pi"], &CONFIRM_CREATE, &key_d));
    set_mode(&registry.registry_root(), 0o755);
    let status_output = registry.go(&["status", "--json"], b"");
    expect_failure(&status_output, "go_profile_state_invalid");
    let profiles = GoProfiles::new(registry.data_dir.to_path_buf());
    expect_go_error(profiles.acquire("alpha"), "go_profile_state_invalid");
    let rotate = registry.rotate(
        "alpha",
        &profile.binding_revision,
        &CONFIRM_ROTATE,
        &key("bad-registry-mode-next"),
    );
    expect_failure(&rotate, "go_profile_state_invalid");
}

#[test]
fn bad_manifest_links_and_modes_are_refused() {
    for (variant, expected_code) in [
        ("hardlink", "go_profile_state_invalid"),
        ("overpermissive", "go_profile_state_invalid"),
        ("symlink", "go_profile_state_invalid"),
    ] {
        let rig = Rig::new();
        let label = format!("bad-manifest-{variant}");
        let source_key = key(&label);
        let profile = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &source_key));
        let manifest = rig.manifest_path();
        match variant {
            "hardlink" => {
                let extra = rig.root.path().join("manifest-hardlink");
                fs::hard_link(&manifest, &extra).expect("hard link manifest");
            }
            "overpermissive" => set_mode(&manifest, 0o644),
            "symlink" => {
                let moved = rig.root.path().join("moved-manifest");
                fs::rename(&manifest, &moved).expect("move manifest");
                symlink(&moved, &manifest).expect("link manifest");
            }
            _ => unreachable!(),
        }
        let status = rig.go(&["status", "--json"], b"");
        expect_failure(&status, expected_code);
        let profiles = GoProfiles::new(rig.data_dir.to_path_buf());
        expect_go_error(profiles.acquire("alpha"), expected_code);
        let next_key = key("bad-manifest-next");
        let rotate = rig.rotate(
            "alpha",
            &profile.binding_revision,
            &CONFIRM_ROTATE,
            &next_key,
        );
        expect_failure(&rotate, expected_code);
        if !files_containing(rig.root.path(), next_key.as_bytes()).is_empty() {
            panic!("rotation with a bad manifest wrote its new key");
        }
    }
}

#[test]
fn missing_or_corrupt_manifest_is_not_treated_as_empty() {
    for variant in ["missing", "corrupt", "empty"] {
        let rig = Rig::new();
        let label = format!("bad-state-{variant}");
        let source_key = key(&label);
        let profile = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &source_key));
        let manifest = rig.manifest_path();
        match variant {
            "missing" => fs::remove_file(&manifest).expect("remove manifest"),
            "corrupt" => fs::write(&manifest, b"{not valid manifest").expect("corrupt manifest"),
            "empty" => fs::write(&manifest, br#"{"version":1,"profiles":{}}"#)
                .expect("write empty manifest"),
            _ => unreachable!(),
        }
        let status = rig.go(&["status", "--json"], b"");
        expect_failure(&status, "go_profile_state_invalid");
        let new_key = key("bad-state-new");
        let created = rig.create("beta", &["pi"], &CONFIRM_CREATE, &new_key);
        expect_failure(&created, "go_profile_state_invalid");
        if !files_containing(rig.root.path(), new_key.as_bytes()).is_empty() {
            panic!("create on corrupt state stored key material");
        }
        let profiles = GoProfiles::new(rig.data_dir.to_path_buf());
        expect_go_error(profiles.acquire("alpha"), "go_profile_state_invalid");
        let next_key = key("bad-state-next");
        let rotate = rig.rotate(
            "alpha",
            &profile.binding_revision,
            &CONFIRM_ROTATE,
            &next_key,
        );
        expect_failure(&rotate, "go_profile_state_invalid");
        if !files_containing(rig.root.path(), next_key.as_bytes()).is_empty() {
            panic!("rotate on corrupt state stored key material");
        }
    }
}

#[test]
fn interrupted_publish_leaves_old_current_and_recovers_leftovers() {
    let rig = Rig::new();
    let first_key = key("publish-first");
    let first = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &first_key));
    let keys_dir = rig.keys_dir(&first_key);
    let registry_root = rig.registry_root();
    let abandoned_key = key("publish-abandoned");
    let orphaned_key = key("publish-orphaned");
    let temp_key = keys_dir.join(".tmp-key-00000000-0000-4000-8000-000000000001");
    fs::write(&temp_key, abandoned_key.as_bytes()).expect("write abandoned key temp");
    set_mode(&temp_key, 0o600);
    let orphan_key_path = keys_dir.join("00000000-0000-4000-8000-000000000099.key");
    fs::write(&orphan_key_path, orphaned_key.as_bytes()).expect("write orphan key");
    set_mode(&orphan_key_path, 0o600);
    let manifest_temp = registry_root.join(".manifest.tmp-00000000-0000-4000-8000-000000000002");
    fs::write(&manifest_temp, b"{not valid temp manifest").expect("write manifest temp");
    set_mode(&manifest_temp, 0o600);

    let status = rig.status();
    if status.profiles.len() != 1 {
        panic!("interrupted publish exposed uncommitted membership");
    }
    expect_same_profile(
        profile_of(&status, "alpha"),
        &first,
        "interrupted publish changed the committed profile",
    );
    let profiles = GoProfiles::new(rig.data_dir.to_path_buf());
    let lease = match profiles.acquire("alpha") {
        Ok(lease) => lease,
        Err(error) => panic!("acquire after interrupted publish failed: {}", error.code()),
    };
    if fs::read(lease.key_file()).ok().as_deref() != Some(first_key.as_bytes()) {
        panic!("interrupted publish replaced the active key source");
    }
    drop(lease);

    let second_key = key("publish-second");
    let second = parse_profile(&rig.rotate(
        "alpha",
        &first.binding_revision,
        &CONFIRM_ROTATE,
        &second_key,
    ));
    if second.binding_revision == first.binding_revision || second.source_state != "ok" {
        panic!("rotation after interrupted publish did not publish a new version");
    }
    for path in [&temp_key, &orphan_key_path, &manifest_temp] {
        if path.exists() {
            panic!("rotation did not clean proven interrupted-publish leftovers");
        }
    }
    if !files_containing(rig.root.path(), abandoned_key.as_bytes()).is_empty()
        || !files_containing(rig.root.path(), orphaned_key.as_bytes()).is_empty()
        || !files_containing(rig.root.path(), first_key.as_bytes()).is_empty()
    {
        panic!("superseded or uncommitted key material remains stored");
    }

    let old_key_path = keys_dir.join(format!("{}.key", first.binding_revision));
    fs::write(&old_key_path, first_key.as_bytes()).expect("plant post-commit old key");
    set_mode(&old_key_path, 0o600);
    let status = rig.status();
    if status.profiles.len() != 1
        || profile_of(&status, "alpha").binding_revision != second.binding_revision
    {
        panic!("post-commit old key leftover changed the current profile");
    }
    let lease = match profiles.acquire("alpha") {
        Ok(lease) => lease,
        Err(error) => panic!("acquire with old leftover failed: {}", error.code()),
    };
    if fs::read(lease.key_file()).ok().as_deref() != Some(second_key.as_bytes()) {
        panic!("old key leftover became active");
    }
    drop(lease);
    let stale = profiles.acquire_pinned("alpha", &first.profile_id, &first.binding_revision);
    expect_go_error(stale, "go_profile_revision_stale");

    let third_key = key("publish-third");
    let third = parse_profile(&rig.rotate(
        "alpha",
        &second.binding_revision,
        &CONFIRM_ROTATE,
        &third_key,
    ));
    if third.binding_revision == second.binding_revision || third.source_state != "ok" {
        panic!("next rotation after post-commit leftover did not succeed");
    }
    if old_key_path.exists()
        || !files_containing(rig.root.path(), first_key.as_bytes()).is_empty()
        || !files_containing(rig.root.path(), second_key.as_bytes()).is_empty()
    {
        panic!("old key material survived the next rotation cleanup");
    }
}

#[test]
fn one_bad_source_does_not_break_another_profile_access() {
    let rig = Rig::new();
    let alpha_key = key("isolated-alpha");
    let beta_key = key("isolated-beta");
    let alpha = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &alpha_key));
    let beta = parse_profile(&rig.create("beta", &["opencode", "pi"], &CONFIRM_CREATE, &beta_key));
    let alpha_source = rig.key_source(&alpha_key);
    set_mode(alpha_source.parent().expect("alpha source parent"), 0o700);
    fs::remove_file(&alpha_source).expect("remove alpha key source");

    let status = rig.status();
    if status.profiles.len() != 2
        || profile_of(&status, "alpha").source_state != "missing"
        || profile_of(&status, "beta").source_state != "ok"
    {
        panic!("one bad source poisoned another profile's status");
    }
    let profiles = GoProfiles::new(rig.data_dir.to_path_buf());
    expect_go_error(profiles.acquire("alpha"), "go_profile_source_missing");
    let lease = match profiles.acquire("beta") {
        Ok(lease) => lease,
        Err(error) => panic!("healthy profile access failed: {}", error.code()),
    };
    if lease.profile_id() != beta.profile_id
        || lease.binding_revision() != beta.binding_revision
        || fs::read(lease.key_file()).ok().as_deref() != Some(beta_key.as_bytes())
    {
        panic!("healthy profile lease did not return its own verified version");
    }
    if alpha.profile_id == beta.profile_id {
        panic!("distinct profiles share identities");
    }
}

#[test]
fn status_inspects_each_profile_directory_and_isolates_failures() {
    let rig = Rig::new();
    let alpha_key = key("status-dir-alpha");
    let beta_key = key("status-dir-beta");
    let alpha = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &alpha_key));
    let beta = parse_profile(&rig.create("beta", &["opencode", "pi"], &CONFIRM_CREATE, &beta_key));
    let beta_root = rig.profile_root(&beta_key);
    set_mode(&beta_root, 0o755);

    let status = rig.status();
    if status.profiles.len() != 2 {
        panic!("status did not list both profiles");
    }
    expect_same_profile(
        profile_of(&status, "alpha"),
        &alpha,
        "healthy profile status changed when another profile directory was bad",
    );
    let beta_status = profile_of(&status, "beta");
    if beta_status.binding_revision != beta.binding_revision
        || beta_status.source_state != "overpermissive"
    {
        panic!("status did not inspect the individual profile directory");
    }
    let profiles = GoProfiles::new(rig.data_dir.to_path_buf());
    let lease = match profiles.acquire("alpha") {
        Ok(lease) => lease,
        Err(error) => panic!("healthy profile access failed: {}", error.code()),
    };
    if lease.binding_revision() != alpha.binding_revision
        || lease.read_key_bounded().ok().as_deref() != Some(alpha_key.as_bytes())
    {
        panic!("healthy profile access did not return its own verified key");
    }
    expect_go_error(profiles.acquire("beta"), "go_profile_source_overpermissive");
}

#[test]
fn manifest_before_rename_fault_preserves_old_state_and_cleans_new() {
    let rig = Rig::new();
    let alpha_key = key("fault-pre-alpha");
    let alpha = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &alpha_key));
    let profiles = GoProfiles::new(rig.data_dir.to_path_buf());

    let beta_key = key("fault-pre-beta");
    canterlot_worker::go_profiles::set_manifest_fault(Some(
        canterlot_worker::go_profiles::ManifestFault::BeforeRename,
    ));
    let created = profiles.create("beta", &["pi".to_owned()], true, true, beta_key.as_bytes());
    expect_go_error(created, "go_profile_state_invalid");
    if !files_containing(rig.root.path(), beta_key.as_bytes()).is_empty() {
        panic!("precommit create failure retained uncommitted key material");
    }
    let status = rig.status();
    if status.profiles.len() != 1 {
        panic!("precommit create failure published a profile");
    }
    expect_same_profile(
        profile_of(&status, "alpha"),
        &alpha,
        "precommit create failure changed the existing profile",
    );

    let next_key = key("fault-pre-alpha-next");
    canterlot_worker::go_profiles::set_manifest_fault(Some(
        canterlot_worker::go_profiles::ManifestFault::BeforeRename,
    ));
    let rotated = profiles.rotate(
        "alpha",
        &alpha.binding_revision,
        true,
        true,
        true,
        next_key.as_bytes(),
    );
    expect_go_error(rotated, "go_profile_state_invalid");
    if !files_containing(rig.root.path(), next_key.as_bytes()).is_empty() {
        panic!("precommit rotation failure retained its new key");
    }
    let status = rig.status();
    expect_same_profile(
        profile_of(&status, "alpha"),
        &alpha,
        "precommit rotation failure changed the current profile",
    );
    let lease = match profiles.acquire_pinned("alpha", &alpha.profile_id, &alpha.binding_revision) {
        Ok(lease) => lease,
        Err(error) => panic!(
            "old revision unusable after precommit failure: {}",
            error.code()
        ),
    };
    if fs::read(lease.key_file()).ok().as_deref() != Some(alpha_key.as_bytes()) {
        panic!("old key source changed after precommit failure");
    }
}

#[test]
fn manifest_post_rename_fault_retains_both_targets_and_reports_uncertainty() {
    let rig = Rig::new();
    let alpha_key = key("fault-post-alpha");
    let alpha = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &alpha_key));
    let old_manifest = fs::read(rig.manifest_path()).expect("read old manifest");
    let profiles = GoProfiles::new(rig.data_dir.to_path_buf());
    let next_key = key("fault-post-alpha-next");
    canterlot_worker::go_profiles::set_manifest_fault(Some(
        canterlot_worker::go_profiles::ManifestFault::AfterRenameBeforeRootSync,
    ));
    let rotated = profiles.rotate(
        "alpha",
        &alpha.binding_revision,
        true,
        true,
        true,
        next_key.as_bytes(),
    );
    expect_go_error(rotated, "go_profile_commit_uncertain");
    if files_containing(rig.root.path(), alpha_key.as_bytes()).len() != 1
        || files_containing(rig.root.path(), next_key.as_bytes()).len() != 1
    {
        panic!("uncertain commit did not retain both possible key sources");
    }
    let status = rig.status();
    let new_revision = profile_of(&status, "alpha").binding_revision.clone();
    if new_revision == alpha.binding_revision || status.profiles.len() != 1 {
        panic!("new manifest target is not coherent after uncertain commit");
    }
    let lease = match profiles.acquire("alpha") {
        Ok(lease) => lease,
        Err(error) => panic!(
            "new target unusable after uncertain commit: {}",
            error.code()
        ),
    };
    if lease.read_key_bounded().ok().as_deref() != Some(next_key.as_bytes()) {
        panic!("new target source does not match new manifest");
    }
    drop(lease);

    fs::write(rig.manifest_path(), &old_manifest).expect("restore old manifest target");
    let status = rig.status();
    expect_same_profile(
        profile_of(&status, "alpha"),
        &alpha,
        "old manifest target no longer matches retained old source",
    );
    let old_lease =
        match profiles.acquire_pinned("alpha", &alpha.profile_id, &alpha.binding_revision) {
            Ok(lease) => lease,
            Err(error) => panic!("old manifest target unusable: {}", error.code()),
        };
    if fs::read(old_lease.key_file()).ok().as_deref() != Some(alpha_key.as_bytes()) {
        panic!("old manifest target does not match old source");
    }
    drop(old_lease);

    let third_key = key("fault-post-alpha-third");
    let third = parse_profile(&rig.rotate(
        "alpha",
        &alpha.binding_revision,
        &CONFIRM_ROTATE,
        &third_key,
    ));
    if third.binding_revision == alpha.binding_revision || third.source_state != "ok" {
        panic!("rotation after uncertain rollback did not recover");
    }
    if !files_containing(rig.root.path(), alpha_key.as_bytes()).is_empty()
        || !files_containing(rig.root.path(), next_key.as_bytes()).is_empty()
    {
        panic!("old or uncommitted key survived recovery rotation");
    }

    let created_rig = Rig::new();
    let base_key = key("fault-post-base");
    let base = parse_profile(&created_rig.create("base", &["pi"], &CONFIRM_CREATE, &base_key));
    let old_base_manifest = fs::read(created_rig.manifest_path()).expect("read base manifest");
    let new_key = key("fault-post-new");
    let new_profiles = GoProfiles::new(created_rig.data_dir.to_path_buf());
    canterlot_worker::go_profiles::set_manifest_fault(Some(
        canterlot_worker::go_profiles::ManifestFault::AfterRenameBeforeRootSync,
    ));
    let created = new_profiles.create("beta", &["pi".to_owned()], true, true, new_key.as_bytes());
    expect_go_error(created, "go_profile_commit_uncertain");
    if files_containing(created_rig.root.path(), new_key.as_bytes()).len() != 1
        || files_containing(created_rig.root.path(), base_key.as_bytes()).len() != 1
    {
        panic!("uncertain create did not retain both possible key sources");
    }
    fs::write(created_rig.manifest_path(), &old_base_manifest)
        .expect("restore base manifest target");
    let status = created_rig.status();
    if status.profiles.len() != 1 {
        panic!("old create target exposes uncommitted membership");
    }
    expect_same_profile(
        profile_of(&status, "base"),
        &base,
        "base profile changed after uncertain create rollback",
    );
    let lease = match new_profiles.acquire_pinned("base", &base.profile_id, &base.binding_revision)
    {
        Ok(lease) => lease,
        Err(error) => panic!("base unusable after uncertain create: {}", error.code()),
    };
    if lease.read_key_bounded().ok().as_deref() != Some(base_key.as_bytes()) {
        panic!("base key mismatch after uncertain create");
    }
}

#[test]
fn interrupted_create_before_manifest_publish_keeps_healthy_profile_usable() {
    let rig = Rig::new();
    let alpha_key = key("interrupt-alpha");
    let alpha = parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &alpha_key));
    let profiles_fd_path = rig.registry_root().join("profiles");
    let before_dirs: Vec<_> = fs::read_dir(&profiles_fd_path)
        .expect("read profiles dir")
        .map(|entry| entry.expect("profile entry").file_name())
        .collect();
    let profiles = GoProfiles::new(rig.data_dir.to_path_buf());
    let beta_key = key("interrupt-beta");
    let writer_key = beta_key.clone();
    let writer_profiles = profiles.clone();
    let crash = std::thread::spawn(move || {
        canterlot_worker::go_profiles::set_before_manifest_publish_hook(|| {
            panic!("simulated crash before manifest publish");
        });
        let _ = writer_profiles.create(
            "beta",
            &["pi".to_owned()],
            true,
            true,
            writer_key.as_bytes(),
        );
    });
    if crash.join().is_ok() {
        panic!("crashing create seam did not abort the writer");
    }
    let after_dirs: Vec<_> = fs::read_dir(&profiles_fd_path)
        .expect("read profiles dir after crash")
        .map(|entry| entry.expect("profile entry").file_name())
        .collect();
    if after_dirs.len() != before_dirs.len() + 1 {
        panic!("interrupted create did not leave its uncommitted profile directory");
    }
    if files_containing(rig.root.path(), beta_key.as_bytes()).len() != 1 {
        panic!("interrupted create did not leave its uncommitted key file");
    }

    let status = rig.status();
    if status.profiles.len() != 1 {
        panic!("interrupted create published uncommitted membership");
    }
    expect_same_profile(
        profile_of(&status, "alpha"),
        &alpha,
        "interrupted create changed the healthy profile",
    );
    let lease = match profiles.acquire_pinned("alpha", &alpha.profile_id, &alpha.binding_revision) {
        Ok(lease) => lease,
        Err(error) => panic!("healthy pinned profile unusable: {}", error.code()),
    };
    if lease.read_key_bounded().ok().as_deref() != Some(alpha_key.as_bytes()) {
        panic!("healthy pinned key changed after interrupted create");
    }
    drop(lease);

    let retry_key = key("interrupt-beta-retry");
    let retry = parse_profile(&rig.create("beta", &["pi"], &CONFIRM_CREATE, &retry_key));
    if retry.source_state != "ok" {
        panic!("create after interrupted create did not succeed");
    }
    let final_dirs: Vec<_> = fs::read_dir(&profiles_fd_path)
        .expect("read profiles dir after retry")
        .map(|entry| entry.expect("profile entry").file_name())
        .collect();
    if final_dirs.len() != before_dirs.len() + 2 {
        panic!("retry deleted an unproven orphan directory or reused it");
    }
    let status = rig.status();
    if status.profiles.len() != 2
        || profile_of(&status, "alpha").source_state != "ok"
        || profile_of(&status, "beta").source_state != "ok"
    {
        panic!("retry after interrupted create is not healthy");
    }
}

#[test]
fn reader_snapshot_lock_blocks_manifest_replacement_during_read() {
    use rustix::fs::{FlockOperation, flock};

    let rig = Rig::new();
    let source_key = key("reader-lock");
    parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &source_key));
    let profiles = GoProfiles::new(rig.data_dir.to_path_buf());
    let (opened_tx, opened) = std::sync::mpsc::channel();
    let (release_tx, release) = std::sync::mpsc::channel::<()>();
    let reader = std::thread::spawn(move || {
        canterlot_worker::go_profiles::set_before_manifest_read_fstat_hook(move || {
            let _ = opened_tx.send(());
            let _ = release.recv();
        });
        profiles.acquire("alpha")
    });
    opened.recv().expect("reader reached manifest read");
    let lock_path = rig.registry_root().join("registry.lock");
    let lock = fs::File::open(&lock_path).expect("open registry lock");
    if flock(&lock, FlockOperation::NonBlockingLockExclusive).is_ok() {
        let _ = flock(&lock, FlockOperation::Unlock);
        let _ = release_tx.send(());
        let _ = reader.join();
        panic!("manifest reader did not hold a shared registry snapshot lock");
    }
    let _ = release_tx.send(());
    let lease = match reader.join().expect("join reader") {
        Ok(lease) => lease,
        Err(error) => panic!("reader failed after snapshot release: {}", error.code()),
    };
    if lease.read_key_bounded().ok().as_deref() != Some(source_key.as_bytes()) {
        panic!("reader did not return the verified key after snapshot");
    }
}

#[test]
fn linked_or_writable_parent_data_dir_is_refused_and_normal_mode_works() {
    let linked = Rig::new();
    let data_dir = linked.data_dir.clone();
    let real = linked.root.path().join("store-real");
    fs::rename(&data_dir, &real).expect("move data dir");
    symlink(&real, &data_dir).expect("link data dir");
    let status = linked.go(&["status", "--json"], b"");
    expect_failure(&status, "go_profile_state_invalid");
    let created = linked.create("alpha", &["pi"], &CONFIRM_CREATE, &key("linked-data-dir"));
    expect_failure(&created, "go_profile_state_invalid");
    if real.join("go-profiles").exists() {
        panic!("linked data dir was followed and written");
    }

    let writable_parent = Rig::new();
    set_mode(writable_parent.root.path(), 0o775);
    let status = writable_parent.go(&["status", "--json"], b"");
    expect_failure(&status, "go_profile_state_invalid");
    let created =
        writable_parent.create("alpha", &["pi"], &CONFIRM_CREATE, &key("writable-parent"));
    expect_failure(&created, "go_profile_state_invalid");
    if writable_parent.registry_root().exists() {
        panic!("writable parent data dir was written");
    }

    let normal = Rig::new();
    set_mode(&normal.data_dir, 0o755);
    let profile =
        parse_profile(&normal.create("alpha", &["pi"], &CONFIRM_CREATE, &key("normal-mode")));
    if profile.source_state != "ok" {
        panic!("normal owner directory mode was rejected");
    }
}

#[test]
fn verified_key_read_is_bounded_repeatable_and_detects_replaced_source() {
    let rig = Rig::new();
    let source_key = key("read-first");
    parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &source_key));
    let profiles = GoProfiles::new(rig.data_dir.to_path_buf());
    let lease = match profiles.acquire("alpha") {
        Ok(lease) => lease,
        Err(error) => panic!("acquire failed: {}", error.code()),
    };
    if lease.read_key_bounded().ok().as_deref() != Some(source_key.as_bytes())
        || lease.read_key_bounded().ok().as_deref() != Some(source_key.as_bytes())
    {
        panic!("bounded key read from the verified descriptor failed");
    }
    let debug = format!("{lease:?}");
    let root_text = rig.root.path().to_string_lossy();
    if debug.contains(SENTINEL_PREFIX) || debug.contains(root_text.as_ref()) {
        panic!("verified lease Debug exposed private data");
    }
    let source = rig.key_source(&source_key);
    let replacement = source.with_file_name("replacement-key");
    fs::write(&replacement, source_key.as_bytes()).expect("write replacement key");
    set_mode(&replacement, 0o600);
    fs::rename(&replacement, &source).expect("replace key source inode");
    expect_go_error(lease.read_key_bounded(), "go_profile_source_changed");
    drop(lease);

    let missing_rig = Rig::new();
    let missing_key = key("read-missing");
    parse_profile(&missing_rig.create("alpha", &["pi"], &CONFIRM_CREATE, &missing_key));
    let missing_profiles = GoProfiles::new(missing_rig.data_dir.to_path_buf());
    let lease = match missing_profiles.acquire("alpha") {
        Ok(lease) => lease,
        Err(error) => panic!("acquire failed: {}", error.code()),
    };
    let source = missing_rig.key_source(&missing_key);
    set_mode(source.parent().expect("source parent"), 0o700);
    fs::remove_file(&source).expect("remove key source");
    expect_go_error(lease.read_key_bounded(), "go_profile_source_missing");
    drop(lease);

    let hardlink_rig = Rig::new();
    let hardlink_key = key("read-hardlink");
    parse_profile(&hardlink_rig.create("alpha", &["pi"], &CONFIRM_CREATE, &hardlink_key));
    let hardlink_profiles = GoProfiles::new(hardlink_rig.data_dir.to_path_buf());
    let lease = match hardlink_profiles.acquire("alpha") {
        Ok(lease) => lease,
        Err(error) => panic!("acquire failed: {}", error.code()),
    };
    let source = hardlink_rig.key_source(&hardlink_key);
    let extra = hardlink_rig.root.path().join("read-hardlink-extra");
    fs::hard_link(&source, &extra).expect("add hard link to key source");
    expect_go_error(lease.read_key_bounded(), "go_profile_source_linked");
    drop(lease);

    let modified_rig = Rig::new();
    let modified_key = key("read-modified");
    parse_profile(&modified_rig.create("alpha", &["pi"], &CONFIRM_CREATE, &modified_key));
    let modified_profiles = GoProfiles::new(modified_rig.data_dir.to_path_buf());
    let lease = match modified_profiles.acquire("alpha") {
        Ok(lease) => lease,
        Err(error) => panic!("acquire failed: {}", error.code()),
    };
    let source = modified_rig.key_source(&modified_key);
    write_key_copy(&source, key("read-modified-wrong").as_bytes());
    expect_go_error(lease.read_key_bounded(), "go_profile_source_changed");
    drop(lease);

    let huge_rig = Rig::new();
    let huge_key = key("read-huge");
    parse_profile(&huge_rig.create("alpha", &["pi"], &CONFIRM_CREATE, &huge_key));
    let huge_profiles = GoProfiles::new(huge_rig.data_dir.to_path_buf());
    let lease = match huge_profiles.acquire("alpha") {
        Ok(lease) => lease,
        Err(error) => panic!("acquire failed: {}", error.code()),
    };
    let source = huge_rig.key_source(&huge_key);
    let oversized = "x".repeat(4097);
    write_key_copy(&source, oversized.as_bytes());
    expect_go_error(lease.read_key_bounded(), "go_profile_source_changed");
    drop(lease);

    let linked_rig = Rig::new();
    let linked_key = key("read-linked");
    parse_profile(&linked_rig.create("alpha", &["pi"], &CONFIRM_CREATE, &linked_key));
    let linked_profiles = GoProfiles::new(linked_rig.data_dir.to_path_buf());
    let lease = match linked_profiles.acquire("alpha") {
        Ok(lease) => lease,
        Err(error) => panic!("acquire failed: {}", error.code()),
    };
    let source = linked_rig.key_source(&linked_key);
    let target = linked_rig.root.path().join("read-link-target");
    fs::write(&target, linked_key.as_bytes()).expect("write link target");
    set_mode(&target, 0o600);
    set_mode(source.parent().expect("source parent"), 0o700);
    fs::remove_file(&source).expect("remove key source");
    symlink(&target, &source).expect("link key source");
    expect_go_error(lease.read_key_bounded(), "go_profile_source_linked");
}

#[test]
fn managed_cleanup_preserves_unknown_entries() {
    let rig = Rig::new();
    let first_key = key("cleanup-first");
    parse_profile(&rig.create("alpha", &["pi"], &CONFIRM_CREATE, &first_key));
    let keys_dir = rig.keys_dir(&first_key);
    let registry_root = rig.registry_root();
    let unknown_key_note = keys_dir.join("notes.txt");
    fs::write(&unknown_key_note, b"keep this unknown file\n").expect("write unknown key note");
    let bad_prefix = keys_dir.join(".tmp-key-not-a-uuid");
    fs::write(&bad_prefix, b"unknown prefix temp\n").expect("write unknown prefix temp");
    set_mode(&bad_prefix, 0o600);
    let managed_temp = keys_dir.join(".tmp-key-00000000-0000-4000-8000-000000000033");
    fs::write(&managed_temp, b"managed temp\n").expect("write managed temp");
    set_mode(&managed_temp, 0o600);
    let linked_temp_target = rig.root.path().join("linked-temp-target");
    fs::write(&linked_temp_target, b"target\n").expect("write link target");
    set_mode(&linked_temp_target, 0o600);
    let linked_managed_temp = keys_dir.join(".tmp-key-00000000-0000-4000-8000-000000000034");
    symlink(&linked_temp_target, &linked_managed_temp).expect("link managed temp name");
    let unknown_manifest_temp = registry_root.join(".manifest.tmp-not-a-uuid");
    fs::write(&unknown_manifest_temp, b"unknown manifest temp\n")
        .expect("write unknown manifest temp");
    set_mode(&unknown_manifest_temp, 0o600);

    let second_key = key("cleanup-second");
    let profile = parse_profile(&rig.rotate(
        "alpha",
        &parse_status(&rig.go(&["status", "--json"], b"")).profiles[0].binding_revision,
        &CONFIRM_ROTATE,
        &second_key,
    ));
    if profile.source_state != "ok" {
        panic!("rotation with unknown files failed");
    }
    for preserved in [
        &unknown_key_note,
        &bad_prefix,
        &linked_managed_temp,
        &unknown_manifest_temp,
    ] {
        if !preserved.exists() {
            panic!("cleanup deleted an unknown or unproven entry");
        }
    }
    if managed_temp.exists() {
        panic!("cleanup did not remove a proven managed key temp");
    }
    if fs::read(&unknown_key_note).ok().as_deref() != Some(b"keep this unknown file\n") {
        panic!("cleanup changed an unknown file");
    }
}
