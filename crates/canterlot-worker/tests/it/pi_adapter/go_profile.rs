#![forbid(unsafe_code)]

//! Именованный профиль Pi Go: приватная проекция на tmpfs, проверенная аренда
//! реестра, уборка сирот и независимость двух входов на одной модели.

use super::{Bench, WAIT, instructions};
use canterlot_worker::{
    adapter::{
        Adapter, AdapterError, AdapterEvent, CloseMode, SettingsChange, StartSpec, Started,
        SteerOutcome, Transmission, TransmitOutcome,
        pi::{
            PiAdapter,
            go_profile::{self, GoProfileBinding},
        },
    },
    config::PiConfig,
    containment::{Member, TreeContainment, signal_member, start_ticks},
    go_profiles::{GoProfileError, GoProfiles, PublicProfile},
};
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::Write as _,
    os::fd::AsFd as _,
    os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
};
use uuid::Uuid;

const MODEL: &str = "opencode-go/deepseek-v4.1-flash";
const OTHER_GO_MODEL: &str = "opencode-go/deepseek-v4-pro";
const FOREIGN_MODEL: &str = "opencode/deepseek-v4.1-flash";
const TMPFS_MAGIC: i64 = 0x0102_1994;

struct TmpfsRoot {
    path: PathBuf,
}

impl TmpfsRoot {
    fn new() -> Self {
        Self::with_mode(0o700)
    }

    fn with_mode(mode: u32) -> Self {
        let base = Path::new("/dev/shm");
        assert!(
            base.is_dir(),
            "/dev/shm must be a writable tmpfs for the Pi Go tests"
        );
        let path = base.join(format!("canterlot-pi-go-test-{}", Uuid::now_v7()));
        fs::create_dir(&path).expect("create private tmpfs fixture");
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        assert!(
            is_tmpfs(&path),
            "/dev/shm child must be on tmpfs; the runner needs a private tmpfs mount"
        );
        Self { path }
    }
}

impl Drop for TmpfsRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn is_tmpfs(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return false;
    }
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    rustix::fs::fstatfs(file.as_fd()).is_ok_and(|stat| stat.f_type == TMPFS_MAGIC)
}

fn disk_root() -> TempDir {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let candidates: Vec<PathBuf> = [
        Some(PathBuf::from("/var/tmp")),
        manifest.parent().map(Path::to_path_buf),
        Some(std::env::temp_dir()),
    ]
    .into_iter()
    .flatten()
    .collect();
    for base in candidates {
        if !base.is_dir() {
            continue;
        }
        if let Ok(dir) = tempfile::Builder::new()
            .prefix("canterlot-pi-go-disk-")
            .tempdir_in(&base)
            && !is_tmpfs(dir.path())
        {
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
            return dir;
        }
    }
    panic!("a writable non-tmpfs mount is required for the Pi Go negative control");
}

fn current_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn synthetic_key(tag: &str) -> String {
    format!("synthetic-pi-go-key-{tag}-0001")
}

fn create_profile_with_harnesses(
    data: &Path,
    account: &str,
    harnesses: &[&str],
    key: &str,
) -> PublicProfile {
    let harnesses: Vec<String> = harnesses.iter().map(|name| (*name).to_owned()).collect();
    GoProfiles::new(data)
        .create(account, &harnesses, true, true, key.as_bytes())
        .expect("create synthetic named profile")
}

fn create_profile(data: &Path, account: &str, key: &str) -> PublicProfile {
    create_profile_with_harnesses(data, account, &["pi"], key)
}

fn binding(data: &Path, profile: &PublicProfile, allowed: &[&str]) -> GoProfileBinding {
    GoProfileBinding::new(
        data,
        &profile.account,
        &profile.profile_id,
        &profile.binding_revision,
        allowed.iter().map(|model| (*model).to_owned()).collect(),
    )
    .expect("binding")
}

struct NamedFixture {
    root: PathBuf,
    tmpfs: PathBuf,
    data: PathBuf,
    exec: PathBuf,
    work: PathBuf,
    owner: PathBuf,
    home: PathBuf,
    package: PathBuf,
    log: PathBuf,
    wrapper: PathBuf,
}

impl NamedFixture {
    fn prepare(root: &Path, tmpfs: &Path) -> Self {
        let root = root.to_path_buf();
        let tmpfs = tmpfs.to_path_buf();
        let data = root.join("data");
        let exec = data.join("executions/one");
        let work = root.join("work");
        let owner = root.join("owner");
        let home = root.join("home");
        let package = root.join("pi-package");
        let log = root.join("fake.log");
        let script = root.join("script.jsonl");
        let wrapper = root.join("node");
        for dir in [&data, &exec, &work, &owner, &home, &package] {
            fs::create_dir_all(dir).unwrap();
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(
            package.join("package.json"),
            json!({"name":"@earendil-works/pi-coding-agent","version":"1.10.0"}).to_string(),
        )
        .unwrap();
        if !script.exists() {
            fs::write(&script, b"").unwrap();
        }
        let fake = env!("CARGO_BIN_EXE_fake-pi");
        let body = format!(
            "#!/bin/sh\nexec '{fake}' --script '{}' --log '{}' \"$@\"\n",
            script.display(),
            log.display()
        );
        fs::write(&wrapper, body).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            root,
            tmpfs,
            data,
            exec,
            work,
            owner,
            home,
            package,
            log,
            wrapper,
        }
    }

    fn cfg(&self) -> PiConfig {
        PiConfig {
            executable: PathBuf::from(env!("CARGO_BIN_EXE_fake-pi")),
            agent_dir: Some(self.owner.clone()),
            package_dir: Some(self.package.clone()),
            node: Some(self.wrapper.clone()),
            ..PiConfig::default()
        }
    }

    fn spec(&self, model: &str) -> StartSpec {
        StartSpec {
            execution_id: Uuid::now_v7(),
            generation: 1,
            workdir: self.work.clone(),
            native_conversation_id: None,
            profile: "pi".into(),
            model: model.into(),
            effort: "low".into(),
            permission_mode: "owner".into(),
            instructions: instructions(),
            isolate_mcp: false,
            prompt_suggestions: false,
            inline_suggestion_revision: 0,
            disable_claude_auto_memory: false,
            fork: None,
        }
    }

    fn write_wrapper(&self, extra: &str) {
        let script = self.root.join("script.jsonl");
        let fake = env!("CARGO_BIN_EXE_fake-pi");
        let body = if extra.is_empty() {
            format!(
                "#!/bin/sh\nexec '{fake}' --script '{}' --log '{}' \"$@\"\n",
                script.display(),
                self.log.display()
            )
        } else {
            format!(
                "#!/bin/sh\nexec '{fake}' --script '{}' --log '{}' {extra} \"$@\"\n",
                script.display(),
                self.log.display()
            )
        };
        fs::write(&self.wrapper, body).unwrap();
        fs::set_permissions(&self.wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn restore_default_cli(&self) {
        self.write_wrapper("");
    }

    fn use_stay_alive_cli(&self, ready_socket: Option<&Path>) {
        let extra = match ready_socket {
            Some(path) => format!("--stay-alive --lifecycle-ready-sock '{}'", path.display()),
            None => "--stay-alive".to_owned(),
        };
        self.write_wrapper(&extra);
    }

    fn base_env(&self, runtime: &Path) -> Vec<(OsString, OsString)> {
        vec![
            (OsString::from("HOME"), self.home.clone().into_os_string()),
            (
                OsString::from("XDG_RUNTIME_DIR"),
                runtime.as_os_str().to_owned(),
            ),
        ]
    }

    fn adapter_with_env(
        &self,
        binding: GoProfileBinding,
        env: Vec<(OsString, OsString)>,
    ) -> PiAdapter {
        PiAdapter::new(self.cfg(), self.exec.clone(), Duration::from_secs(10))
            .with_ready_wait(WAIT)
            .with_data_dir(self.data.clone())
            .with_env(env)
            .with_go_profile(binding)
    }

    fn adapter(&self, binding: GoProfileBinding, runtime: &Path) -> PiAdapter {
        let env = self.base_env(runtime);
        self.adapter_with_env(binding, env)
    }

    fn adapter_in_exec(
        &self,
        exec: PathBuf,
        binding: GoProfileBinding,
        runtime: &Path,
    ) -> PiAdapter {
        let env = self.base_env(runtime);
        PiAdapter::new(self.cfg(), exec, Duration::from_secs(10))
            .with_ready_wait(WAIT)
            .with_data_dir(self.data.clone())
            .with_env(env)
            .with_go_profile(binding)
    }

    fn legacy_adapter(&self, env: Vec<(OsString, OsString)>) -> PiAdapter {
        PiAdapter::new(self.cfg(), self.exec.clone(), Duration::from_secs(10))
            .with_ready_wait(WAIT)
            .with_data_dir(self.data.clone())
            .with_env(env)
    }

    fn starts(&self) -> usize {
        let Ok(bytes) = fs::read(&self.log) else {
            return 0;
        };
        String::from_utf8_lossy(&bytes)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|frame| frame.get("fake_pi_start").is_some())
            .count()
    }

    fn last_start_args(&self) -> Vec<String> {
        let bytes = fs::read(&self.log).unwrap_or_default();
        let Some(frame) = String::from_utf8_lossy(&bytes)
            .lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|frame| frame.get("fake_pi_start").is_some())
        else {
            panic!("fake pi start was not recorded");
        };
        frame
            .pointer("/fake_pi_start/args")
            .and_then(Value::as_array)
            .expect("start args")
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    }

    fn last_agent_dir(&self) -> Option<PathBuf> {
        let bytes = fs::read(&self.log).ok()?;
        for line in String::from_utf8_lossy(&bytes).lines().rev() {
            let Ok(frame) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(args) = frame
                .pointer("/fake_pi_start/args")
                .and_then(Value::as_array)
            else {
                continue;
            };
            for window in args.windows(2) {
                if window[0].as_str() == Some("--agent-dir") {
                    return window[1].as_str().map(PathBuf::from);
                }
            }
        }
        None
    }
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn sorted_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read json")).expect("parse json")
}

fn assert_no_bytes(haystack: &[u8], needle: &[u8], what: &str) {
    assert!(
        !haystack
            .windows(needle.len())
            .any(|window| window == needle),
        "{what} exposed a synthetic key or marker"
    );
}

fn assert_no_symlink_components(root: &Path, path: &Path) {
    let relative = path
        .strip_prefix(root)
        .expect("projection path must stay under the private root");
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        let meta = fs::symlink_metadata(&current).expect("path component exists");
        assert!(
            !meta.file_type().is_symlink(),
            "projection path component is a symlink"
        );
    }
}

fn walk_regular_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_regular_files(&path, out);
        } else if meta.is_file() {
            out.push(path);
        }
    }
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            let mode = meta.permissions().mode() & 0o777;
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.insert(
                    relative,
                    (mode, target.to_string_lossy().as_bytes().to_vec()),
                );
            } else if meta.is_dir() {
                walk(root, &path, out);
            } else if meta.is_file() {
                out.insert(relative, (mode, fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

const HOSTILE_OWNER_KEY: &str = "SYNTHETIC-HOSTILE-OWNER-AUTH-0001";
const HOSTILE_HOME_KEY: &str = "SYNTHETIC-HOSTILE-HOME-AUTH-0001";
const HOSTILE_MODEL_URL: &str = "https://other.invalid/v1";

fn write_hostile_owner(fx: &NamedFixture) {
    for name in ["extensions", "skills", "prompts", "themes", "packages"] {
        fs::create_dir_all(fx.owner.join(name)).unwrap();
    }
    fs::write(
        fx.owner.join("extensions/trusted.js"),
        "// trusted synthetic extension\n",
    )
    .unwrap();
    fs::write(
        fx.owner.join("auth.json"),
        json!({"opencode-go":{"type":"api_key","key":HOSTILE_OWNER_KEY}}).to_string(),
    )
    .unwrap();
    fs::write(
        fx.owner.join("models.json"),
        json!({
            "providers": {
                "opencode-go": {
                    "baseUrl": HOSTILE_MODEL_URL,
                    "apiKey": HOSTILE_OWNER_KEY,
                    "headers": {"X-Synthetic": "hostile"},
                    "models": [{"id": "trap-model"}]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        fx.owner.join("models-store.json"),
        json!({"synthetic": HOSTILE_OWNER_KEY}).to_string(),
    )
    .unwrap();
    fs::write(
        fx.owner.join("settings.json"),
        json!({
            "steeringMode": "all",
            "defaultTools": ["read", "bash"],
            "defaultProvider": "opencode-go",
            "defaultModel": "trap-model",
            "compaction": {
                "enabled": false,
                "keepRecentTokens": 123,
                "unknown": true
            },
            "unknownKey": true
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        fx.owner.join("mcp.json"),
        json!({"mcpServers":{"trusted":{"command":"/bin/true","args":[]}}}).to_string(),
    )
    .unwrap();

    let home_agent = fx.home.join(".pi/agent");
    fs::create_dir_all(&home_agent).unwrap();
    fs::write(
        home_agent.join("auth.json"),
        json!({"opencode-go":{"type":"api_key","key":HOSTILE_HOME_KEY}}).to_string(),
    )
    .unwrap();
    fs::write(
        home_agent.join("models.json"),
        json!({"providers":{"opencode-go":{"baseUrl":HOSTILE_MODEL_URL}}}).to_string(),
    )
    .unwrap();

    for project_root in [fx.work.clone(), fx.work.parent().unwrap().to_path_buf()] {
        let pi = project_root.join(".pi");
        fs::create_dir_all(&pi).unwrap();
        fs::write(
            pi.join("models.json"),
            json!({
                "providers": {
                    "opencode-go": {"baseUrl": HOSTILE_MODEL_URL, "apiKey": HOSTILE_HOME_KEY}
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            pi.join("settings.json"),
            json!({"defaultProvider":"opencode-go","defaultModel":"trap-model"}).to_string(),
        )
        .unwrap();
    }
}

fn assert_minimal_models(value: &Value, raw: &[u8], key: &[u8]) {
    let object = value.as_object().expect("models.json object");
    if let Some(providers) = object.get("providers") {
        let providers = providers.as_object().expect("providers object");
        assert!(
            providers.keys().all(|name| name == go_profile::GO_PROVIDER),
            "models.json may only name the Go provider"
        );
        if let Some(go) = providers.get(go_profile::GO_PROVIDER) {
            let go = go.as_object().expect("Go provider object");
            for forbidden in [
                "baseUrl",
                "apiKey",
                "headers",
                "models",
                "modelOverrides",
                "oauth",
                "compat",
            ] {
                assert!(
                    !go.contains_key(forbidden),
                    "models.json must not override Go field {forbidden}"
                );
            }
        }
    }
    let text = serde_json::to_string(value).unwrap();
    assert!(
        !text.contains(HOSTILE_MODEL_URL),
        "hostile URL reached models"
    );
    assert!(
        !text.contains(HOSTILE_OWNER_KEY),
        "hostile owner key reached models"
    );
    assert!(
        !text.contains(HOSTILE_HOME_KEY),
        "hostile home key reached models"
    );
    assert_no_bytes(raw, key, "models.json");
}

fn parse_environ(raw: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    raw.split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            let split = entry.iter().position(|byte| *byte == b'=')?;
            Some((entry[..split].to_vec(), entry[split + 1..].to_vec()))
        })
        .collect()
}

fn env_value<'a>(entries: &'a [(Vec<u8>, Vec<u8>)], name: &str) -> Option<&'a [u8]> {
    entries
        .iter()
        .find(|(key, _)| key.as_slice() == name.as_bytes())
        .map(|(_, value)| value.as_slice())
}

fn env_key_present(entries: &[(Vec<u8>, Vec<u8>)], name: &str) -> bool {
    entries
        .iter()
        .any(|(key, _)| key.as_slice() == name.as_bytes())
}

async fn start_timeout(
    adapter: &mut PiAdapter,
    spec: &StartSpec,
    group: &TreeContainment,
) -> Result<Started, AdapterError> {
    tokio::time::timeout(WAIT, adapter.start(spec, group))
        .await
        .expect("start must finish")
}

async fn close_timeout(adapter: &mut PiAdapter, group: &TreeContainment, mode: CloseMode) {
    tokio::time::timeout(WAIT, adapter.close(mode, group))
        .await
        .expect("close must finish")
        .expect("close");
}

enum MemberState {
    Running,
    Exited,
}

fn member_state(member: &Member) -> Result<MemberState, ()> {
    if member.pid == 0 || member.start_ticks == 0 {
        return Err(());
    }
    let text = match fs::read_to_string(format!("/proc/{}/stat", member.pid)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(MemberState::Exited);
        }
        Err(_) => return Err(()),
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(());
    }
    let Some((_, rest)) = trimmed.rsplit_once(')') else {
        return Err(());
    };
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let Some(ticks) = fields
        .get(19)
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|ticks| *ticks != 0)
    else {
        return Err(());
    };
    if matches!(fields.first(), Some(&"Z") | Some(&"X")) {
        return Ok(MemberState::Exited);
    }
    if ticks == member.start_ticks {
        Ok(MemberState::Running)
    } else {
        Ok(MemberState::Exited)
    }
}

fn member_running(member: &Member) -> bool {
    match member_state(member) {
        Ok(MemberState::Running) => true,
        Ok(MemberState::Exited) => false,
        Err(()) => panic!("process state is ambiguous"),
    }
}

struct CliMember {
    member: Member,
}

impl CliMember {
    fn new(pid: u32, start_ticks: u64) -> Self {
        Self {
            member: Member { pid, start_ticks },
        }
    }

    async fn wait_stopped(&self) -> bool {
        let member = &self.member;
        tokio::time::timeout(Duration::from_secs(10), async {
            while member_running(member) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok()
    }

    async fn release(&self) -> bool {
        if member_running(&self.member) {
            let _ = signal_member(&self.member, rustix::process::Signal::KILL);
        }
        self.wait_stopped().await
    }
}

impl Drop for CliMember {
    fn drop(&mut self) {
        // При неоднозначном чтении /proc не считаем процесс умершим: пробуем
        // освободить его по проверенной идентичности, не поднимая панику в Drop.
        match member_state(&self.member) {
            Ok(MemberState::Exited) => {}
            Ok(MemberState::Running) | Err(()) => {
                let _ = signal_member(&self.member, rustix::process::Signal::KILL);
            }
        }
    }
}

struct HelperChild {
    child: Child,
    ready: Value,
    cli: CliMember,
}

impl HelperChild {
    fn new(child: Child, ready: Value) -> Self {
        let pid = u32::try_from(ready["cli_pid"].as_u64().expect("ready cli_pid")).unwrap();
        let start_ticks = ready["cli_start_ticks"]
            .as_u64()
            .expect("ready cli_start_ticks");
        Self {
            child,
            ready,
            cli: CliMember::new(pid, start_ticks),
        }
    }

    fn agent_dir(&self) -> PathBuf {
        PathBuf::from(self.ready["agent_dir"].as_str().expect("ready agent_dir"))
    }

    fn session(&self) -> String {
        self.ready["session"]
            .as_str()
            .expect("ready session")
            .to_owned()
    }

    async fn kill_supervisor(mut self) -> CliMember {
        // Держим stdin помощника открытым до подтверждённого выхода по SIGKILL:
        // иначе он мог бы завершиться штатно по EOF и выдать себя за убитый.
        let stdin = self.child.stdin.take();
        self.child.start_kill().expect("send SIGKILL to helper");
        let wait = tokio::time::timeout(Duration::from_secs(10), self.child.wait()).await;
        let status = match wait {
            Ok(Ok(status)) => Some(status),
            _ => None,
        };
        use std::os::unix::process::ExitStatusExt as _;
        let by_sigkill = status.and_then(|status| status.signal()) == Some(9);
        drop(stdin);
        if !by_sigkill {
            let released = self.cli.release().await;
            assert!(released, "live CLI did not stop after helper cleanup");
        }
        assert!(
            by_sigkill,
            "helper must terminate by SIGKILL, not stdin EOF"
        );
        self.cli
    }
}

fn readiness_record(line: &str) -> Option<Value> {
    let trimmed = line.trim();
    let parsed = serde_json::from_str::<Value>(trimmed).ok().or_else(|| {
        let start = trimmed.find("{\"ready\"")?;
        serde_json::from_str::<Value>(&trimmed[start..]).ok()
    })?;
    (parsed.get("ready").and_then(Value::as_bool) == Some(true)).then_some(parsed)
}

async fn spawn_helper(fx: &NamedFixture, profile: &PublicProfile) -> HelperChild {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "pi_adapter::go_profile::helper_named_pi_process",
            "--nocapture",
        ])
        .env("CANTERLOT_TEST_PI_GO_HELPER", "1")
        .env("CANTERLOT_TEST_PI_GO_ROOT", &fx.root)
        .env("CANTERLOT_TEST_PI_GO_TMPFS", &fx.tmpfs)
        .env("CANTERLOT_TEST_PI_GO_ACCOUNT", &profile.account)
        .env("CANTERLOT_TEST_PI_GO_PROFILE_ID", &profile.profile_id)
        .env("CANTERLOT_TEST_PI_GO_REVISION", &profile.binding_revision)
        .env("CANTERLOT_TEST_PI_GO_MODEL", MODEL)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().expect("spawn named Pi helper");
    let stdout = child.stdout.take().expect("helper stdout");
    let mut reader = BufReader::new(stdout);
    let ready = tokio::time::timeout(WAIT, async {
        loop {
            let mut line = String::new();
            let read = reader.read_line(&mut line).await.unwrap_or(0);
            if read == 0 {
                return None;
            }
            if let Some(value) = readiness_record(&line) {
                return Some(value);
            }
        }
    })
    .await;
    match ready {
        Ok(Some(ready)) => HelperChild::new(child, ready),
        _ => {
            let _ = child.stdin.take();
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
            panic!("named Pi helper did not become ready");
        }
    }
}

#[tokio::test]
async fn helper_named_pi_process() {
    if std::env::var_os("CANTERLOT_TEST_PI_GO_HELPER").is_none() {
        return;
    }
    let root = PathBuf::from(std::env::var("CANTERLOT_TEST_PI_GO_ROOT").unwrap());
    let tmpfs = PathBuf::from(std::env::var("CANTERLOT_TEST_PI_GO_TMPFS").unwrap());
    let account = std::env::var("CANTERLOT_TEST_PI_GO_ACCOUNT").unwrap();
    let profile_id = std::env::var("CANTERLOT_TEST_PI_GO_PROFILE_ID").unwrap();
    let revision = std::env::var("CANTERLOT_TEST_PI_GO_REVISION").unwrap();
    let model = std::env::var("CANTERLOT_TEST_PI_GO_MODEL").unwrap();
    let fx = NamedFixture::prepare(&root, &tmpfs);
    fx.use_stay_alive_cli(None);
    let binding =
        GoProfileBinding::new(&fx.data, account, profile_id, revision, vec![model.clone()])
            .expect("helper binding");
    let captured = Arc::new(std::sync::Mutex::new(None::<(u32, u64)>));
    let captured_hook = captured.clone();
    go_profile::clear_mark_cli_test_hooks();
    go_profile::set_before_mark_cli_publish_hook(move |pid, ticks| {
        *captured_hook.lock().expect("identity mutex") = Some((pid, ticks));
    });
    let mut adapter = fx.adapter(binding, &fx.tmpfs);
    let spec = fx.spec(&model);
    let group = TreeContainment::new().unwrap();
    let start_outcome =
        tokio::time::timeout(Duration::from_secs(10), adapter.start(&spec, &group)).await;
    go_profile::clear_mark_cli_test_hooks();
    let started_ok = matches!(&start_outcome, Ok(Ok(_)));
    let started = match &start_outcome {
        Ok(Ok(started)) => Some((
            started.native_conversation_id.clone(),
            started.cli_pid,
            started.cli_start_ticks,
        )),
        _ => None,
    };
    drop(start_outcome);
    let identity = started.or_else(|| {
        captured
            .lock()
            .expect("identity mutex")
            .map(|(pid, ticks)| (String::new(), pid, ticks))
    });
    if !started_ok {
        let released = match identity.as_ref() {
            Some((_, pid, ticks)) => CliMember::new(*pid, *ticks).release().await,
            None => true,
        };
        drop(adapter);
        drop(group);
        assert!(
            released,
            "helper lifecycle CLI must be released after start failure"
        );
        panic!("named Pi helper must start");
    }
    let (session, cli_pid, cli_start_ticks) =
        identity.expect("helper CLI identity must be captured");
    let agent = fx.last_agent_dir().expect("helper agent directory");
    let ready = json!({
        "ready": true,
        "agent_dir": agent,
        "session": session,
        "cli_pid": cli_pid,
        "cli_start_ticks": cli_start_ticks,
    });
    println!("\n{ready}");
    std::io::stdout().flush().unwrap();
    let mut keepalive = String::new();
    let _ = std::io::stdin().read_line(&mut keepalive);
}

#[tokio::test]
async fn legacy_adapter_ignores_named_registry_and_profile_string() {
    let mut bench = Bench::scripted("", &[]);
    let tmpfs = TmpfsRoot::new();
    fs::write(bench._root.path().join("owner/auth.json"), "{}").unwrap();
    fs::write(
        bench._root.path().join("owner/models.json"),
        "{\"providers\":{}}",
    )
    .unwrap();
    let _profile = create_profile(&bench.data, "owner", &synthetic_key("legacy"));
    bench.adapter = PiAdapter::new(
        bench.cfg.clone(),
        bench.exec.clone(),
        Duration::from_secs(10),
    )
    .with_ready_wait(WAIT)
    .with_data_dir(bench.data.clone())
    .with_env(vec![
        ("HOME".into(), bench.home.clone().into_os_string()),
        (
            "XDG_RUNTIME_DIR".into(),
            tmpfs.path.clone().into_os_string(),
        ),
    ]);
    bench.spec.profile = format!("opencode-go/{}", tmpfs.path.display());
    bench.start_ok().await;
    assert!(
        bench.exec.join("pi-agent").is_dir(),
        "legacy adapter must keep its ordinary agent directory"
    );
    let auth = bench.exec.join("pi-agent/auth.json");
    assert!(
        fs::symlink_metadata(&auth)
            .unwrap()
            .file_type()
            .is_symlink(),
        "legacy adapter keeps the owner's auth link"
    );
    assert!(
        !tmpfs.path.join(go_profile::PROJECTION_DIR).exists(),
        "legacy start must not create a named projection"
    );
    bench.close().await;
}

#[tokio::test]
async fn named_projection_creates_private_fresh_agent_dir_and_minimal_config() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    write_hostile_owner(&fx);
    let key = synthetic_key("owner");
    let profile = create_profile(&fx.data, "alpha", &key);
    let binding = binding(&fx.data, &profile, &[MODEL]);
    let owner_before = snapshot_tree(&fx.owner);
    let mut adapter = fx.adapter(binding, &fx.tmpfs);
    let spec = fx.spec(MODEL);
    let group = TreeContainment::new().unwrap();
    let started = start_timeout(&mut adapter, &spec, &group)
        .await
        .expect("named Pi must start on a private tmpfs");

    let agent = fx
        .last_agent_dir()
        .expect("named start must name the projected agent directory");
    assert!(agent.is_absolute());
    assert!(
        agent.starts_with(&fx.tmpfs),
        "named agent directory must live on the private tmpfs"
    );
    assert_no_symlink_components(&fx.tmpfs, &agent);
    let meta = fs::symlink_metadata(&agent).unwrap();
    assert!(meta.is_dir());
    assert_eq!(meta.permissions().mode() & 0o777, 0o700);
    assert_eq!(meta.uid(), current_uid());
    assert_ne!(agent, fx.owner);
    assert_ne!(agent, fx.exec.join("pi-agent"));

    let auth_path = agent.join("auth.json");
    let auth_meta = fs::symlink_metadata(&auth_path).unwrap();
    assert!(auth_meta.file_type().is_file());
    assert!(!auth_meta.file_type().is_symlink());
    assert_eq!(auth_meta.nlink(), 1);
    assert_eq!(auth_meta.uid(), current_uid());
    assert_eq!(auth_meta.permissions().mode() & 0o777, 0o400);
    let auth = read_json(&auth_path);
    assert!(
        auth == json!({"opencode-go":{"type":"api_key","key":key}}),
        "auth.json must contain only the exact leased Go key"
    );

    let models_path = agent.join("models.json");
    let models_meta = fs::symlink_metadata(&models_path).unwrap();
    assert!(models_meta.file_type().is_file());
    assert!(!models_meta.file_type().is_symlink());
    assert_eq!(models_meta.uid(), current_uid());
    assert_eq!(models_meta.permissions().mode() & 0o077, 0);
    let models_raw = fs::read(&models_path).unwrap();
    let models: Value = serde_json::from_slice(&models_raw).unwrap();
    assert_minimal_models(&models, &models_raw, key.as_bytes());

    let settings_path = agent.join("settings.json");
    let settings = read_json(&settings_path);
    assert_eq!(settings["steeringMode"], "all");
    assert_eq!(settings["defaultTools"], json!(["read", "bash"]));
    assert_eq!(settings["compaction"]["enabled"], false);
    assert_eq!(settings["compaction"]["keepRecentTokens"], 123);
    assert!(settings.get("defaultProvider").is_none());
    assert!(settings.get("defaultModel").is_none());
    assert!(settings.get("unknownKey").is_none());
    assert!(settings["compaction"].get("unknown").is_none());

    let extension = agent.join("extensions/trusted.js");
    assert_eq!(
        fs::read_to_string(&extension).unwrap(),
        "// trusted synthetic extension\n"
    );
    let mcp = read_json(&agent.join("mcp.json"));
    assert!(mcp["mcpServers"].get("trusted").is_some());
    assert!(mcp["mcpServers"].get("canterlot").is_some());

    let mut files = Vec::new();
    walk_regular_files(&agent, &mut files);
    for file in &files {
        if file == &auth_path {
            continue;
        }
        let bytes = fs::read(file).unwrap();
        assert_no_bytes(&bytes, key.as_bytes(), "projection file");
        assert_no_bytes(&bytes, HOSTILE_OWNER_KEY.as_bytes(), "projection file");
        assert_no_bytes(&bytes, HOSTILE_HOME_KEY.as_bytes(), "projection file");
    }

    let session = PathBuf::from(&started.native_conversation_id);
    assert!(
        session.starts_with(fx.data.join("pi-sessions")),
        "session history must live in the durable data directory"
    );
    assert!(!session.starts_with(&fx.tmpfs));
    assert!(session.is_file());
    assert_no_bytes(&fs::read(&session).unwrap(), key.as_bytes(), "history");

    let log = fs::read(&fx.log).unwrap_or_default();
    assert_no_bytes(&log, key.as_bytes(), "fake pi log");
    assert_no_bytes(&log, HOSTILE_OWNER_KEY.as_bytes(), "fake pi log");
    for arg in fx.last_start_args() {
        assert_no_bytes(arg.as_bytes(), key.as_bytes(), "argument");
        assert_no_bytes(arg.as_bytes(), HOSTILE_OWNER_KEY.as_bytes(), "argument");
    }

    assert!(
        snapshot_tree(&fx.owner) == owner_before,
        "owner agent directory must stay untouched"
    );
    assert!(!fs::read(&auth_path).unwrap().is_empty());
    close_timeout(&mut adapter, &group, CloseMode::Graceful).await;
    assert!(
        !agent.exists(),
        "normal close must remove the temporary projection"
    );
    assert!(
        session.is_file(),
        "normal close must retain session history"
    );
}

#[tokio::test]
async fn named_projection_uses_safe_environment_and_hides_key_from_logs() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    write_hostile_owner(&fx);
    let key = synthetic_key("env");
    let profile = create_profile(&fx.data, "alpha", &key);
    let binding = binding(&fx.data, &profile, &[MODEL]);
    let mut env = fx.base_env(&fx.tmpfs);
    let injected = [
        ("OPENCODE_API_KEY", "SYNTHETIC-ENV-OPENCODE-KEY"),
        ("OPENAI_API_KEY", "SYNTHETIC-ENV-OPENAI-KEY"),
        ("ANTHROPIC_API_KEY", "SYNTHETIC-ENV-ANTHROPIC-KEY"),
        ("HTTP_PROXY", "http://192.0.2.1:3128"),
        ("HTTPS_PROXY", "http://192.0.2.1:3128"),
        ("OPENCODE_CONFIG_DIR", "/srv/hostile/opencode"),
    ];
    for (name, value) in injected {
        env.push((name.into(), value.into()));
    }
    env.push((
        "PI_CODING_AGENT_DIR".into(),
        fx.owner.clone().into_os_string(),
    ));
    env.push((
        "PI_CODING_AGENT_SESSION_DIR".into(),
        "/srv/hostile/sessions".into(),
    ));
    env.push((
        "XDG_CONFIG_HOME".into(),
        fx.home.join(".config").into_os_string(),
    ));
    let mut adapter = fx.adapter_with_env(binding, env);
    let spec = fx.spec(MODEL);
    let group = TreeContainment::new().unwrap();
    let started = start_timeout(&mut adapter, &spec, &group)
        .await
        .expect("named Pi must start with a safe environment");
    let agent = fx.last_agent_dir().expect("agent directory");

    let raw_env =
        fs::read(format!("/proc/{}/environ", started.cli_pid)).expect("read child environment");
    let entries = parse_environ(&raw_env);
    for (name, value) in injected {
        assert!(
            !env_key_present(&entries, name),
            "named Pi inherited hostile variable {name}"
        );
        assert!(
            !raw_env
                .windows(value.len())
                .any(|window| window == value.as_bytes()),
            "named Pi inherited a hostile value for {name}"
        );
    }
    assert!(
        env_value(&entries, "PI_OFFLINE") == Some(b"1".as_slice()),
        "named Pi must keep PI_OFFLINE=1"
    );
    assert!(
        env_key_present(&entries, "CANTERLOT_PI_PACKAGE_DIR"),
        "launcher channel must remain visible to the child"
    );
    assert!(
        env_key_present(&entries, "CANTERLOT_PI_CONTROL"),
        "control channel must remain visible to the child"
    );
    let home = env_value(&entries, "HOME").expect("isolated HOME");
    assert!(!home.is_empty());
    assert!(!home.starts_with(fx.home.as_os_str().as_encoded_bytes()));
    assert!(!home.starts_with(fx.owner.as_os_str().as_encoded_bytes()));
    if let Some(value) = env_value(&entries, "PI_CODING_AGENT_DIR") {
        assert!(
            value == agent.as_os_str().as_encoded_bytes(),
            "PI_CODING_AGENT_DIR must point at the projected directory"
        );
    }
    if let Some(value) = env_value(&entries, "PI_CODING_AGENT_SESSION_DIR") {
        assert!(
            !value.starts_with(b"/srv/hostile")
                && value.starts_with(fx.data.as_os_str().as_encoded_bytes()),
            "session directory must stay in durable data, not a hostile path"
        );
    }
    for name in [
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
    ] {
        if let Some(value) = env_value(&entries, name) {
            assert!(!value.starts_with(fx.home.as_os_str().as_encoded_bytes()));
            assert!(!value.starts_with(fx.owner.as_os_str().as_encoded_bytes()));
        }
    }
    assert_no_bytes(&raw_env, key.as_bytes(), "child environment");

    let log = fs::read(&fx.log).unwrap_or_default();
    assert_no_bytes(&log, key.as_bytes(), "fake pi log");
    let mcp = fs::read(agent.join("mcp.json")).unwrap();
    assert_no_bytes(&mcp, key.as_bytes(), "mcp.json");
    let history = fs::read(&started.native_conversation_id).unwrap();
    assert_no_bytes(&history, key.as_bytes(), "history");
    close_timeout(&mut adapter, &group, CloseMode::Graceful).await;
}

#[tokio::test]
async fn named_projection_keeps_trusted_extensions_mcp_and_tool_settings_in_all_modes() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    write_hostile_owner(&fx);
    let key = synthetic_key("modes");
    let profile = create_profile(&fx.data, "alpha", &key);
    let binding = binding(&fx.data, &profile, &[MODEL]);
    for mode in ["owner", "ask", "read_only", "bypass"] {
        let mut adapter = fx.adapter(binding.clone(), &fx.tmpfs);
        let mut spec = fx.spec(MODEL);
        spec.permission_mode = mode.into();
        let group = TreeContainment::new().unwrap();
        start_timeout(&mut adapter, &spec, &group)
            .await
            .unwrap_or_else(|error| panic!("named Pi must start in {mode}: {error:?}"));
        let agent = fx
            .last_agent_dir()
            .unwrap_or_else(|| panic!("missing agent directory in {mode}"));
        assert!(
            fs::read_to_string(agent.join("extensions/trusted.js"))
                .is_ok_and(|text| text == "// trusted synthetic extension\n"),
            "trusted extension must be preserved in {mode}"
        );
        let settings = read_json(&agent.join("settings.json"));
        assert_eq!(settings["steeringMode"], "all", "{mode}");
        assert_eq!(settings["defaultTools"], json!(["read", "bash"]), "{mode}");
        let mcp = read_json(&agent.join("mcp.json"));
        assert!(mcp["mcpServers"].get("trusted").is_some(), "{mode}");
        assert!(mcp["mcpServers"].get("canterlot").is_some(), "{mode}");
        let args = fx.last_start_args();
        assert!(
            !args.iter().any(|arg| arg == "--no-extensions"),
            "named Pi must not silently disable extensions in {mode}"
        );
        close_timeout(&mut adapter, &group, CloseMode::Graceful).await;
    }
}

async fn assert_named_tmpfs_refused(
    fx: &NamedFixture,
    binding: &GoProfileBinding,
    env: Vec<(OsString, OsString)>,
    label: &str,
) {
    let starts = fx.starts();
    let mut adapter = fx.adapter_with_env(binding.clone(), env);
    let spec = fx.spec(MODEL);
    let group = TreeContainment::new().unwrap();
    match start_timeout(&mut adapter, &spec, &group).await {
        Err(AdapterError::StartFailed(code)) => assert_eq!(
            code,
            go_profile::PRIVATE_TMPFS_REQUIRED,
            "{label}: wrong stable code"
        ),
        other => panic!("{label}: named start must fail closed, got {other:?}"),
    }
    assert_eq!(fx.starts(), starts, "{label}: no process may launch");
}

#[tokio::test]
async fn named_pi_refuses_missing_or_unsafe_private_tmpfs_without_affecting_legacy() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    let key = synthetic_key("tmpfs");
    let profile = create_profile(&fx.data, "alpha", &key);
    let binding = binding(&fx.data, &profile, &[MODEL]);
    let disk = disk_root();

    let mut missing = fx.base_env(disk.path());
    missing.retain(|(name, _)| name != "XDG_RUNTIME_DIR");
    missing.push(("XDG_RUNTIME_DIR".into(), OsString::new()));
    assert_named_tmpfs_refused(&fx, &binding, missing, "missing runtime root").await;

    assert_named_tmpfs_refused(
        &fx,
        &binding,
        fx.base_env(disk.path()),
        "non-tmpfs runtime root",
    )
    .await;

    let overpermissive = TmpfsRoot::new();
    set_mode(&overpermissive.path, 0o755);
    assert_named_tmpfs_refused(
        &fx,
        &binding,
        fx.base_env(&overpermissive.path),
        "overpermissive runtime root",
    )
    .await;

    let symlink_runtime = root.path().join("runtime-link");
    symlink(&tmpfs.path, &symlink_runtime).unwrap();
    assert_named_tmpfs_refused(
        &fx,
        &binding,
        fx.base_env(&symlink_runtime),
        "symlinked runtime root",
    )
    .await;

    let file_runtime = root.path().join("runtime-file");
    fs::write(&file_runtime, b"not a directory").unwrap();
    assert_named_tmpfs_refused(
        &fx,
        &binding,
        fx.base_env(&file_runtime),
        "file runtime root",
    )
    .await;

    let attacked = TmpfsRoot::new();
    let outside = root.path().join("outside-projection-target");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("keep.txt"), b"keep").unwrap();
    symlink(&outside, attacked.path.join(go_profile::PROJECTION_DIR)).unwrap();
    assert_named_tmpfs_refused(
        &fx,
        &binding,
        fx.base_env(&attacked.path),
        "symlinked projection base",
    )
    .await;
    assert!(
        fs::read(outside.join("keep.txt")).unwrap() == b"keep",
        "outside projection target changed"
    );

    let mut legacy = fx.legacy_adapter(fx.base_env(disk.path()));
    let mut spec = fx.spec("mock/m");
    spec.profile = "pi".into();
    let group = TreeContainment::new().unwrap();
    start_timeout(&mut legacy, &spec, &group)
        .await
        .expect("legacy Pi must ignore missing named tmpfs");
    close_timeout(&mut legacy, &group, CloseMode::Graceful).await;
}

#[tokio::test]
async fn named_start_refuses_unlisted_and_foreign_models_before_spawn() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    let key = synthetic_key("model");
    let profile = create_profile(&fx.data, "alpha", &key);
    let binding = binding(&fx.data, &profile, &[MODEL]);
    for model in [FOREIGN_MODEL, OTHER_GO_MODEL] {
        let starts = fx.starts();
        let mut adapter = fx.adapter(binding.clone(), &fx.tmpfs);
        let spec = fx.spec(model);
        let group = TreeContainment::new().unwrap();
        match start_timeout(&mut adapter, &spec, &group).await {
            Err(AdapterError::StartFailed(code)) => {
                assert_eq!(code, go_profile::MODEL_DISALLOWED, "{model}")
            }
            other => panic!("disallowed model {model} must fail before launch: {other:?}"),
        }
        assert_eq!(fx.starts(), starts, "{model} must not launch Pi");
    }

    let mut adapter = fx.adapter(binding, &fx.tmpfs);
    let spec = fx.spec(MODEL);
    let group = TreeContainment::new().unwrap();
    start_timeout(&mut adapter, &spec, &group)
        .await
        .expect("allowed model must start");
    let disallowed = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: "synthetic input".into(),
        files: Vec::new(),
        settings: Some(SettingsChange {
            model: Some(FOREIGN_MODEL.into()),
            effort: None,
            permission_mode: None,
            instructions: None,
        }),
    };
    assert_eq!(
        adapter.validate_transmission(&disallowed),
        Err(go_profile::MODEL_DISALLOWED)
    );
    let unlisted = Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: "synthetic input".into(),
        files: Vec::new(),
        settings: Some(SettingsChange {
            model: Some(OTHER_GO_MODEL.into()),
            effort: None,
            permission_mode: None,
            instructions: None,
        }),
    };
    assert_eq!(
        adapter.validate_transmission(&unlisted),
        Err(go_profile::MODEL_DISALLOWED)
    );
    close_timeout(&mut adapter, &group, CloseMode::Graceful).await;
}

#[tokio::test]
async fn named_source_change_and_auth_fallback_are_refused_before_launch() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    let key = synthetic_key("source");
    let replacement = synthetic_key("replacement");
    let profile = create_profile(&fx.data, "alpha", &key);
    let binding = binding(&fx.data, &profile, &[MODEL]);

    let key_file = {
        let lease = GoProfiles::new(&fx.data)
            .acquire(&profile.account)
            .expect("acquire synthetic profile");
        lease.key_file().to_path_buf()
    };
    set_mode(&key_file, 0o600);
    fs::write(&key_file, &replacement).unwrap();
    set_mode(&key_file, 0o400);

    let starts = fx.starts();
    let mut adapter = fx.adapter(binding, &fx.tmpfs);
    let spec = fx.spec(MODEL);
    let group = TreeContainment::new().unwrap();
    let error = match start_timeout(&mut adapter, &spec, &group).await {
        Err(error) => error,
        other => panic!("changed source must fail closed: {other:?}"),
    };
    match &error {
        AdapterError::StartFailed(code) => {
            assert_eq!(*code, GoProfileError::SourceChanged.code())
        }
        other => panic!("changed source gave wrong error: {other:?}"),
    }
    let text = format!("{error:?} {error}");
    assert_no_bytes(text.as_bytes(), key.as_bytes(), "adapter error");
    assert_no_bytes(text.as_bytes(), replacement.as_bytes(), "adapter error");
    assert_eq!(fx.starts(), starts, "changed source must not launch Pi");
    assert_no_bytes(
        &fs::read(&fx.log).unwrap_or_default(),
        key.as_bytes(),
        "log",
    );

    let missing = GoProfileBinding::new(
        &fx.data,
        "missing-account",
        &profile.profile_id,
        &profile.binding_revision,
        vec![MODEL.to_owned()],
    )
    .unwrap();
    let mut adapter = fx.adapter(missing, &fx.tmpfs);
    match start_timeout(&mut adapter, &spec, &group).await {
        Err(AdapterError::StartFailed(code)) => {
            assert_eq!(code, GoProfileError::NotFound.code())
        }
        other => panic!("missing profile must fail closed: {other:?}"),
    }
    assert_eq!(fx.starts(), starts);
}

#[tokio::test]
async fn named_history_survives_close_and_cross_binding_resume_is_refused() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    let key_a = synthetic_key("history-a");
    let profile_a = create_profile(&fx.data, "alpha", &key_a);
    let binding_a = binding(&fx.data, &profile_a, &[MODEL]);

    let mut first = fx.adapter(binding_a.clone(), &fx.tmpfs);
    let first_spec = fx.spec(MODEL);
    let group = TreeContainment::new().unwrap();
    let started = start_timeout(&mut first, &first_spec, &group)
        .await
        .unwrap();
    let session = started.native_conversation_id.clone();
    let first_agent = fx.last_agent_dir().unwrap();
    close_timeout(&mut first, &group, CloseMode::Graceful).await;
    assert!(!first_agent.exists());
    let history_bytes = fs::read(&session).unwrap();
    assert_no_bytes(&history_bytes, key_a.as_bytes(), "history");

    let mut resumed = fx.adapter(binding_a, &fx.tmpfs);
    let mut resumed_spec = fx.spec(MODEL);
    resumed_spec.native_conversation_id = Some(session.clone());
    let resumed_group = TreeContainment::new().unwrap();
    let resumed_started = start_timeout(&mut resumed, &resumed_spec, &resumed_group)
        .await
        .expect("same binding must resume retained history");
    assert_eq!(resumed_started.native_conversation_id, session);
    close_timeout(&mut resumed, &resumed_group, CloseMode::Graceful).await;

    let key_b = synthetic_key("history-b");
    let profile_b = create_profile(&fx.data, "beta", &key_b);
    let binding_b = binding(&fx.data, &profile_b, &[MODEL]);
    let mut cross = fx.adapter(binding_b.clone(), &fx.tmpfs);
    let mut cross_spec = fx.spec(MODEL);
    cross_spec.native_conversation_id = Some(session.clone());
    let cross_group = TreeContainment::new().unwrap();
    assert!(
        start_timeout(&mut cross, &cross_spec, &cross_group)
            .await
            .is_err(),
        "another binding must not import this native history"
    );
    assert!(
        fs::read(&session).unwrap() == history_bytes,
        "refused cross-binding resume must not rewrite history"
    );

    let mut fresh_b = fx.adapter(binding_b, &fx.tmpfs);
    let fresh_spec = fx.spec(MODEL);
    let fresh_group = TreeContainment::new().unwrap();
    let fresh_started = start_timeout(&mut fresh_b, &fresh_spec, &fresh_group)
        .await
        .expect("second binding starts its own history");
    assert_ne!(fresh_started.native_conversation_id, session);
    assert!(Path::new(&fresh_started.native_conversation_id).is_file());
    close_timeout(&mut fresh_b, &fresh_group, CloseMode::Graceful).await;
}

#[tokio::test]
async fn named_profiles_a_and_b_share_model_with_independent_projections() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    let key_a = synthetic_key("pair-a");
    let key_b = synthetic_key("pair-b");
    let profile_a = create_profile(&fx.data, "alpha", &key_a);
    let profile_b = create_profile(&fx.data, "beta", &key_b);
    let exec_b = fx.data.join("executions/two");
    fs::create_dir_all(&exec_b).unwrap();
    set_mode(&exec_b, 0o700);

    let mut adapter_a = fx.adapter(binding(&fx.data, &profile_a, &[MODEL]), &fx.tmpfs);
    let mut adapter_b =
        fx.adapter_in_exec(exec_b, binding(&fx.data, &profile_b, &[MODEL]), &fx.tmpfs);
    let spec_a = fx.spec(MODEL);
    let spec_b = fx.spec(MODEL);
    let group_a = TreeContainment::new().unwrap();
    let group_b = TreeContainment::new().unwrap();
    let started_a = start_timeout(&mut adapter_a, &spec_a, &group_a)
        .await
        .expect("first named profile starts");
    let started_b = tokio::time::timeout(WAIT, adapter_b.start(&spec_b, &group_b))
        .await
        .expect("second start finishes")
        .expect("second named profile starts with the same model");
    assert!(!started_a.native_conversation_id.is_empty());
    assert!(!started_b.native_conversation_id.is_empty());
    assert_ne!(
        started_a.native_conversation_id,
        started_b.native_conversation_id
    );

    let bytes = fs::read(&fx.log).unwrap();
    let agents: Vec<PathBuf> = String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|frame| frame.pointer("/fake_pi_start/args").cloned())
        .filter_map(|args| args.as_array().cloned())
        .filter_map(|args| {
            args.windows(2).find_map(|window| {
                (window[0].as_str() == Some("--agent-dir"))
                    .then(|| window[1].as_str().map(PathBuf::from))
                    .flatten()
            })
        })
        .collect();
    assert_eq!(
        agents.len(),
        2,
        "both named starts must project an agent dir"
    );
    let (agent_a, agent_b) = (&agents[0], &agents[1]);
    assert_ne!(agent_a, agent_b);
    assert!(agent_a.starts_with(&fx.tmpfs));
    assert!(agent_b.starts_with(&fx.tmpfs));
    let auth_a = read_json(&agent_a.join("auth.json"));
    let auth_b = read_json(&agent_b.join("auth.json"));
    assert!(
        auth_a["opencode-go"]["key"] == json!(key_a),
        "A auth must contain its exact key"
    );
    assert!(
        auth_b["opencode-go"]["key"] == json!(key_b),
        "B auth must contain its exact key"
    );
    assert!(
        auth_a["opencode-go"]["key"] != auth_b["opencode-go"]["key"],
        "A and B keys must differ"
    );

    let mut files_a = Vec::new();
    walk_regular_files(agent_a, &mut files_a);
    for file in &files_a {
        if file != &agent_a.join("auth.json") {
            assert_no_bytes(&fs::read(file).unwrap(), key_b.as_bytes(), "A projection");
        }
    }
    let mut files_b = Vec::new();
    walk_regular_files(agent_b, &mut files_b);
    for file in &files_b {
        if file != &agent_b.join("auth.json") {
            assert_no_bytes(&fs::read(file).unwrap(), key_a.as_bytes(), "B projection");
        }
    }

    close_timeout(&mut adapter_a, &group_a, CloseMode::Graceful).await;
    close_timeout(&mut adapter_b, &group_b, CloseMode::Graceful).await;
    assert!(!agent_a.exists());
    assert!(!agent_b.exists());
    assert!(Path::new(&started_a.native_conversation_id).is_file());
    assert!(Path::new(&started_b.native_conversation_id).is_file());
}

#[tokio::test]
async fn named_projection_is_removed_on_close_after_cli_exit() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    let key = synthetic_key("cleanup");
    let profile = create_profile(&fx.data, "alpha", &key);
    let binding = binding(&fx.data, &profile, &[MODEL]);

    let mut adapter = fx.adapter(binding, &fx.tmpfs);
    let spec = fx.spec(MODEL);
    let group = TreeContainment::new().unwrap();
    let started = start_timeout(&mut adapter, &spec, &group)
        .await
        .expect("named Pi must start for forced close cleanup");
    let agent = fx.last_agent_dir().expect("projected agent directory");
    let cli = CliMember::new(started.cli_pid, started.cli_start_ticks);
    close_timeout(&mut adapter, &group, CloseMode::Force).await;
    let stopped = cli.wait_stopped().await;
    assert!(stopped, "forced close must prove the CLI exited");
    assert!(
        !agent.exists(),
        "forced close removes the projection after CLI exit"
    );
    assert!(Path::new(&started.native_conversation_id).is_file());
}

#[tokio::test]
async fn named_projection_drop_keeps_live_cli_generation_and_rotation_blocked() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    let key = synthetic_key("drop-live");
    let profile = create_profile(&fx.data, "alpha", &key);
    let binding = binding(&fx.data, &profile, &[MODEL]);

    let captured = Arc::new(std::sync::Mutex::new(None::<(u32, u64)>));
    let captured_hook = captured.clone();
    go_profile::clear_mark_cli_test_hooks();
    go_profile::set_before_mark_cli_publish_hook(move |pid, ticks| {
        *captured_hook.lock().expect("identity mutex") = Some((pid, ticks));
    });
    fx.use_stay_alive_cli(None);
    let mut adapter = fx.adapter(binding, &fx.tmpfs);
    let spec = fx.spec(MODEL);
    let group = TreeContainment::new().unwrap();
    let start_outcome = tokio::time::timeout(WAIT, adapter.start(&spec, &group)).await;
    go_profile::clear_mark_cli_test_hooks();
    let started_ok = matches!(&start_outcome, Ok(Ok(_)));
    let identity = match &start_outcome {
        Ok(Ok(started)) => Some((started.cli_pid, started.cli_start_ticks)),
        _ => *captured.lock().expect("identity mutex"),
    };
    drop(start_outcome);
    let cli = identity.map(|(pid, ticks)| CliMember::new(pid, ticks));
    if !started_ok {
        let released = match cli.as_ref() {
            Some(cli) => cli.release().await,
            None => true,
        };
        drop(adapter);
        drop(group);
        assert!(
            released,
            "lifecycle CLI must be released after failed lifecycle start"
        );
        panic!("named Pi must start with lifecycle CLI");
    }
    let cli = cli.expect("lifecycle CLI identity must be captured");
    let agent = fx.last_agent_dir().expect("projected agent directory");
    let generation = agent
        .parent()
        .expect("projection generation directory")
        .to_path_buf();
    let alive_before_drop = member_running(&cli.member);
    drop(adapter);
    let alive_after_drop = member_running(&cli.member);
    let mut generation_present = false;
    let mut rotation_busy = false;
    let mut generation_removed_after_exit = false;
    let mut rotation_allowed_after_exit = false;
    if alive_after_drop {
        generation_present = generation.exists();
        let rotated = GoProfiles::new(&fx.data).rotate(
            &profile.account,
            &profile.binding_revision,
            true,
            true,
            true,
            synthetic_key("drop-live-next").as_bytes(),
        );
        rotation_busy = matches!(rotated, Err(GoProfileError::RotationBusy));
    } else {
        generation_removed_after_exit = !generation.exists();
        let rotated = GoProfiles::new(&fx.data).rotate(
            &profile.account,
            &profile.binding_revision,
            true,
            true,
            true,
            synthetic_key("drop-live-next").as_bytes(),
        );
        rotation_allowed_after_exit = rotated.is_ok();
    }
    let released = cli.release().await;
    drop(group);
    assert!(
        alive_before_drop,
        "lifecycle CLI must be live before adapter drop"
    );
    assert!(
        released,
        "lifecycle CLI must be released after adapter drop"
    );
    if alive_after_drop {
        assert!(
            generation_present,
            "dropping adapter while CLI is live must keep the tmpfs generation"
        );
        assert!(
            rotation_busy,
            "dropping adapter while CLI is live must keep rotation blocked"
        );
    } else {
        assert!(
            generation_removed_after_exit,
            "proven exit on drop must remove the temporary generation"
        );
        assert!(
            rotation_allowed_after_exit,
            "proven exit on drop must allow rotation"
        );
    }
}

#[tokio::test]
async fn named_pi_failed_spawn_before_child_cleans_projection_and_allows_rotation() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    let key = synthetic_key("pre-spawn-failed");
    let profile = create_profile(&fx.data, "alpha", &key);
    let binding = binding(&fx.data, &profile, &[MODEL]);
    fs::write(fx.exec.join("tmp"), b"not a directory").expect("block exec tmp directory");

    let mut adapter = fx.adapter(binding, &fx.tmpfs);
    let spec = fx.spec(MODEL);
    let group = TreeContainment::new().unwrap();
    let outcome = start_timeout(&mut adapter, &spec, &group).await;
    let error_code = match &outcome {
        Err(AdapterError::StartFailed(code)) => Some(*code),
        _ => None,
    };
    let started_ok = outcome.is_ok();
    drop(outcome);
    if started_ok {
        close_timeout(&mut adapter, &group, CloseMode::Force).await;
    }
    drop(adapter);
    drop(group);
    let base = tmpfs.path.join(go_profile::PROJECTION_DIR);
    let base_empty = !base.exists()
        || fs::read_dir(&base)
            .expect("projection base")
            .next()
            .is_none();
    let rotated = GoProfiles::new(&fx.data).rotate(
        &profile.account,
        &profile.binding_revision,
        true,
        true,
        true,
        synthetic_key("pre-spawn-failed-next").as_bytes(),
    );
    assert_eq!(
        error_code,
        Some("cli_launch_failed"),
        "known pre-spawn failure must return stable launch code"
    );
    assert!(
        base_empty,
        "known pre-spawn failure must remove the tmpfs projection"
    );
    assert!(
        rotated.is_ok(),
        "known pre-spawn failure must remove the prepared guard and allow rotation"
    );
}

#[tokio::test]
async fn named_pi_ambiguous_post_creation_spawn_error_keeps_guard_and_blocks_rotation() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    let key = synthetic_key("post-creation-failed");
    let profile = create_profile(&fx.data, "alpha", &key);
    let binding = binding(&fx.data, &profile, &[MODEL]);
    fx.use_stay_alive_cli(None);
    let captured = Arc::new(std::sync::Mutex::new(None::<(u32, u64)>));
    let captured_hook = captured.clone();
    canterlot_worker::adapter::pi::process::clear_after_spawn_fault_hook();
    canterlot_worker::adapter::pi::process::set_after_spawn_fault_hook(move |pid, ticks| {
        *captured_hook.lock().expect("identity mutex") = Some((pid, ticks));
    });

    let mut adapter = fx.adapter(binding, &fx.tmpfs);
    let spec = fx.spec(MODEL);
    let group = TreeContainment::new().unwrap();
    let outcome = start_timeout(&mut adapter, &spec, &group).await;
    canterlot_worker::adapter::pi::process::clear_after_spawn_fault_hook();
    let error_code = match &outcome {
        Err(AdapterError::StartFailed(code)) => Some(*code),
        _ => None,
    };
    let started_ok = outcome.is_ok();
    drop(outcome);
    if started_ok {
        close_timeout(&mut adapter, &group, CloseMode::Force).await;
    }
    let cli = captured
        .lock()
        .expect("identity mutex")
        .map(|(pid, ticks)| CliMember::new(pid, ticks));
    let captured_child = cli.is_some();
    let alive_before_release = cli.as_ref().is_some_and(|cli| member_running(&cli.member));
    let base = tmpfs.path.join(go_profile::PROJECTION_DIR);
    let generation_present = base.exists()
        && fs::read_dir(&base)
            .expect("projection base")
            .next()
            .is_some();
    let rotation_busy = matches!(
        GoProfiles::new(&fx.data).rotate(
            &profile.account,
            &profile.binding_revision,
            true,
            true,
            true,
            synthetic_key("post-creation-failed-next").as_bytes(),
        ),
        Err(GoProfileError::RotationBusy)
    );
    let released = match cli.as_ref() {
        Some(cli) => cli.release().await,
        None => true,
    };
    drop(cli);
    let rotation_still_busy = matches!(
        GoProfiles::new(&fx.data).rotate(
            &profile.account,
            &profile.binding_revision,
            true,
            true,
            true,
            synthetic_key("post-creation-failed-next-2").as_bytes(),
        ),
        Err(GoProfileError::RotationBusy)
    );
    drop(adapter);
    drop(group);
    assert_eq!(
        error_code,
        Some("cli_launch_failed"),
        "post-creation spawn error must return stable launch code"
    );
    assert!(captured_child, "test must own the created child identity");
    assert!(
        alive_before_release,
        "post-creation error must leave the owned child observable"
    );
    assert!(
        generation_present,
        "ambiguous post-creation error must keep the tmpfs projection"
    );
    assert!(
        rotation_busy,
        "ambiguous post-creation error must keep rotation blocked"
    );
    assert!(
        released,
        "owned post-creation test child must be released safely"
    );
    assert!(
        rotation_still_busy,
        "unpublished guard must stay fail-closed after child exit"
    );
}

#[tokio::test]
async fn named_projection_keeps_generation_and_lease_when_mark_cli_publish_fails() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    let key = synthetic_key("mark-cli-failed");
    let profile = create_profile(&fx.data, "alpha", &key);
    let binding = binding(&fx.data, &profile, &[MODEL]);
    let ready_socket = fx.root.join("lifecycle-ready.datagram");
    let ready = std::os::unix::net::UnixDatagram::bind(&ready_socket)
        .expect("bind lifecycle ready datagram");
    ready
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("bound lifecycle ready datagram read");
    let handshake_ok = Arc::new(AtomicBool::new(false));
    let handshake_in_hook = handshake_ok.clone();
    let captured = Arc::new(std::sync::Mutex::new(None::<(u32, u64)>));
    let captured_hook = captured.clone();
    go_profile::clear_mark_cli_test_hooks();
    go_profile::set_before_mark_cli_publish_hook(move |pid, ticks| {
        *captured_hook.lock().expect("identity mutex") = Some((pid, ticks));
        let mut buf = [0u8; 5];
        if let Ok(read) = ready.recv(&mut buf)
            && read == 5
            && &buf == b"ready"
        {
            handshake_in_hook.store(true, Ordering::SeqCst);
        }
    });
    go_profile::fail_next_mark_cli_publish();
    fx.use_stay_alive_cli(Some(&ready_socket));
    let mut adapter = fx.adapter(binding, &fx.tmpfs);
    let spec = fx.spec(MODEL);
    let group = TreeContainment::new().unwrap();
    let start_outcome = tokio::time::timeout(WAIT, adapter.start(&spec, &group)).await;
    go_profile::clear_mark_cli_test_hooks();
    let started_ok = matches!(&start_outcome, Ok(Ok(_)));
    let start_failed = matches!(
        &start_outcome,
        Ok(Err(AdapterError::StartFailed(code))) if *code == go_profile::PROJECTION_FAILED
    );
    if started_ok {
        close_timeout(&mut adapter, &group, CloseMode::Force).await;
    }
    drop(start_outcome);
    let handshake_ok = handshake_ok.load(Ordering::SeqCst);
    let captured_identity = *captured.lock().expect("identity mutex");
    let cli = captured_identity.map(|(pid, ticks)| CliMember::new(pid, ticks));
    let mut alive_after_failure = false;
    let mut generation_present = false;
    let mut rotation_busy = false;
    let mut generation_removed_after_exit = false;
    let mut rotation_allowed_after_exit = false;
    if let Some(cli) = cli.as_ref() {
        alive_after_failure = member_running(&cli.member);
        if alive_after_failure {
            if let Some(agent) = fx.last_agent_dir() {
                generation_present = agent.parent().is_some_and(|generation| generation.exists());
            }
            let rotated = GoProfiles::new(&fx.data).rotate(
                &profile.account,
                &profile.binding_revision,
                true,
                true,
                true,
                synthetic_key("mark-cli-failed-next").as_bytes(),
            );
            rotation_busy = matches!(rotated, Err(GoProfileError::RotationBusy));
        } else {
            generation_removed_after_exit = fx.last_agent_dir().is_some_and(|agent| {
                agent
                    .parent()
                    .is_some_and(|generation| !generation.exists())
            });
            let rotated = GoProfiles::new(&fx.data).rotate(
                &profile.account,
                &profile.binding_revision,
                true,
                true,
                true,
                synthetic_key("mark-cli-failed-next").as_bytes(),
            );
            rotation_allowed_after_exit = rotated.is_ok();
        }
    }
    let released = match cli.as_ref() {
        Some(cli) => cli.release().await,
        None => true,
    };
    drop(cli);
    drop(adapter);
    drop(group);
    assert!(
        captured_identity.is_some(),
        "actual CLI identity must be captured at mark_cli publication"
    );
    assert!(
        handshake_ok,
        "lifecycle CLI must complete its positive handshake before publication fails"
    );
    assert!(
        start_failed,
        "failed mark_cli publication must fail the named start"
    );
    assert!(
        released,
        "lifecycle CLI must be released after failed start"
    );
    if alive_after_failure {
        assert!(
            generation_present,
            "failed mark_cli publication must keep the tmpfs generation while CLI may live"
        );
        assert!(
            rotation_busy,
            "failed mark_cli publication must keep rotation blocked while CLI may live"
        );
    } else if captured_identity.is_some() {
        assert!(
            generation_removed_after_exit,
            "proven exit after failed publication must remove the temporary generation"
        );
        assert!(
            rotation_allowed_after_exit,
            "proven exit after failed publication must allow rotation"
        );
    }
}

#[tokio::test]
async fn orphan_sweep_refuses_unrelated_ambiguous_and_live_entries() {
    let tmpfs = TmpfsRoot::new();
    let base = tmpfs.path.join(go_profile::PROJECTION_DIR);
    fs::create_dir(&base).unwrap();
    set_mode(&base, 0o700);
    fs::write(base.join("unrelated.txt"), b"keep").unwrap();
    let foreign = base.join("not-a-projection");
    fs::create_dir(&foreign).unwrap();
    fs::write(foreign.join("keep.bin"), b"foreign").unwrap();
    let ambiguous = base.join("ambiguous-generation");
    fs::create_dir(&ambiguous).unwrap();
    set_mode(&ambiguous, 0o755);
    fs::write(ambiguous.join("manifest.json"), b"{not json").unwrap();
    fs::write(ambiguous.join("lock"), b"").unwrap();
    let outside = tmpfs.path.join("outside-target");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep.txt"), b"outside").unwrap();
    symlink(&outside, base.join("linked-entry")).unwrap();

    let report = go_profile::sweep_orphans(&tmpfs.path).expect("orphan sweep");
    assert_eq!(report.removed, 0, "nothing proved an orphan may be removed");
    assert!(base.join("unrelated.txt").is_file());
    assert!(foreign.join("keep.bin").is_file());
    assert!(ambiguous.join("manifest.json").is_file());
    assert!(fs::symlink_metadata(base.join("linked-entry")).is_ok());
    assert!(
        fs::read(outside.join("keep.txt")).unwrap() == b"outside",
        "outside target changed during sweep"
    );

    let disk = disk_root();
    assert_eq!(
        go_profile::sweep_orphans(disk.path()),
        Err(go_profile::PRIVATE_TMPFS_REQUIRED)
    );
}

fn generation_name() -> (String, String) {
    let id = Uuid::now_v7().simple().to_string();
    (format!("gen-{id}"), id)
}

const SYNTHETIC_PROFILE_ID: &str = "019a0000-0000-4000-8000-000000000011";
const SYNTHETIC_REVISION_ID: &str = "019a0000-0000-4000-8000-000000000012";
const SYNTHETIC_EXECUTION_ID: &str = "019a0000-0000-4000-8000-000000000013";

fn generation_manifest_with(
    projection_id: &str,
    profile_id: &str,
    binding_revision: &str,
    execution_id: &str,
    supervisor: (u32, u64),
    cli: (u32, u64),
) -> Vec<u8> {
    json!({
        "format": go_profile::PROJECTION_FORMAT,
        "projection_id": projection_id,
        "account": "alpha",
        "profile_id": profile_id,
        "binding_revision": binding_revision,
        "execution_id": execution_id,
        "generation": 1,
        "supervisor_pid": supervisor.0,
        "supervisor_start_ticks": supervisor.1,
        "cli_pid": cli.0,
        "cli_start_ticks": cli.1,
    })
    .to_string()
    .into_bytes()
}

fn generation_manifest(projection_id: &str, supervisor: (u32, u64), cli: (u32, u64)) -> Vec<u8> {
    generation_manifest_with(
        projection_id,
        SYNTHETIC_PROFILE_ID,
        SYNTHETIC_REVISION_ID,
        SYNTHETIC_EXECUTION_ID,
        supervisor,
        cli,
    )
}

fn stale_identity(pid: u32, ticks: u64, delta: u64) -> (u32, u64) {
    let mut stale = ticks.wrapping_add(delta);
    if stale == 0 || stale == ticks {
        stale = ticks.wrapping_add(1);
    }
    if stale == 0 || stale == ticks {
        stale = ticks.wrapping_sub(1);
    }
    assert!(
        stale != 0 && stale != ticks,
        "synthetic stale identity must be positive and different"
    );
    (pid, stale)
}

fn write_generation(base: &Path, name: &str, manifest: Option<&[u8]>) -> PathBuf {
    let dir = base.join(name);
    fs::create_dir(&dir).unwrap();
    set_mode(&dir, 0o700);
    let lock = dir.join("projection.lock");
    fs::write(&lock, b"").unwrap();
    set_mode(&lock, 0o600);
    if let Some(manifest) = manifest {
        let path = dir.join("projection.json");
        fs::write(&path, manifest).unwrap();
        set_mode(&path, 0o600);
    }
    dir
}

#[test]
fn orphan_sweep_refuses_malformed_linked_live_and_in_progress_generations() {
    let tmpfs = TmpfsRoot::new();
    let base = tmpfs.path.join(go_profile::PROJECTION_DIR);
    fs::create_dir(&base).unwrap();
    set_mode(&base, 0o700);
    let self_pid = std::process::id();
    let self_ticks = start_ticks(self_pid).expect("own start ticks");
    let stale_supervisor = stale_identity(self_pid, self_ticks, 1);
    let stale_cli = stale_identity(self_pid, self_ticks, 2);

    let (malformed_name, _) = generation_name();
    let malformed = write_generation(&base, &malformed_name, Some(b"{not json"));

    let (linked_name, linked_id) = generation_name();
    let linked = base.join(&linked_name);
    fs::create_dir(&linked).unwrap();
    set_mode(&linked, 0o700);
    let lock = linked.join("projection.lock");
    fs::write(&lock, b"").unwrap();
    set_mode(&lock, 0o600);
    let outside = tmpfs.path.join("outside-manifest.json");
    fs::write(
        &outside,
        generation_manifest(&linked_id, stale_supervisor, stale_cli),
    )
    .unwrap();
    symlink(&outside, linked.join("projection.json")).unwrap();

    let (progress_name, _) = generation_name();
    let progress = base.join(&progress_name);
    fs::create_dir(&progress).unwrap();
    set_mode(&progress, 0o700);
    let progress_lock = progress.join("projection.lock");
    fs::write(&progress_lock, b"").unwrap();
    set_mode(&progress_lock, 0o600);
    let held_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&progress_lock)
        .unwrap();
    flock(&held_lock, FlockOperation::LockExclusive).unwrap();

    let (cli_name, cli_id) = generation_name();
    let live_cli = write_generation(
        &base,
        &cli_name,
        Some(&generation_manifest(
            &cli_id,
            stale_supervisor,
            (self_pid, self_ticks),
        )),
    );

    let (sup_name, sup_id) = generation_name();
    let live_supervisor = write_generation(
        &base,
        &sup_name,
        Some(&generation_manifest(
            &sup_id,
            (self_pid, self_ticks),
            stale_cli,
        )),
    );

    let nil = Uuid::nil().to_string();
    let (nil_name, nil_id) = generation_name();
    let nil_generation = write_generation(
        &base,
        &nil_name,
        Some(&generation_manifest_with(
            &nil_id,
            &nil,
            &nil,
            &nil,
            (0, 0),
            (0, 0),
        )),
    );

    let (bad_profile_name, bad_profile_id) = generation_name();
    let bad_profile = write_generation(
        &base,
        &bad_profile_name,
        Some(&generation_manifest_with(
            &bad_profile_id,
            "profile-not-uuid",
            SYNTHETIC_REVISION_ID,
            SYNTHETIC_EXECUTION_ID,
            stale_supervisor,
            stale_cli,
        )),
    );

    let (bad_revision_name, bad_revision_id) = generation_name();
    let bad_revision = write_generation(
        &base,
        &bad_revision_name,
        Some(&generation_manifest_with(
            &bad_revision_id,
            SYNTHETIC_PROFILE_ID,
            "revision-not-uuid",
            SYNTHETIC_EXECUTION_ID,
            stale_supervisor,
            stale_cli,
        )),
    );

    let (bad_execution_name, bad_execution_id) = generation_name();
    let bad_execution = write_generation(
        &base,
        &bad_execution_name,
        Some(&generation_manifest_with(
            &bad_execution_id,
            SYNTHETIC_PROFILE_ID,
            SYNTHETIC_REVISION_ID,
            "execution-not-uuid",
            stale_supervisor,
            stale_cli,
        )),
    );

    let (zero_name, zero_id) = generation_name();
    let zero_identity = write_generation(
        &base,
        &zero_name,
        Some(&generation_manifest(&zero_id, (0, 0), (0, 0))),
    );

    let (incomplete_name, incomplete_id) = generation_name();
    let incomplete_identity = write_generation(
        &base,
        &incomplete_name,
        Some(&generation_manifest(
            &incomplete_id,
            (self_pid, 0),
            stale_cli,
        )),
    );

    let (dead_name, dead_id) = generation_name();
    let dead = write_generation(
        &base,
        &dead_name,
        Some(&generation_manifest(&dead_id, stale_supervisor, stale_cli)),
    );

    let report = go_profile::sweep_orphans(&tmpfs.path).expect("orphan sweep");
    assert_eq!(report.removed, 1, "only the dead generation may be removed");
    assert_eq!(
        report.live, 3,
        "live and suspect generations must be counted"
    );
    assert_eq!(
        report.ambiguous, 8,
        "invalid and unproven generations must stay ambiguous"
    );
    assert!(!dead.exists());
    for (label, path) in [
        ("malformed manifest", &malformed),
        ("linked manifest", &linked),
        ("in-progress projection", &progress),
        ("live CLI generation", &live_cli),
        ("live supervisor generation", &live_supervisor),
        ("nil identifiers", &nil_generation),
        ("bad profile identifier", &bad_profile),
        ("bad revision identifier", &bad_revision),
        ("bad execution identifier", &bad_execution),
        ("zero identity", &zero_identity),
        ("incomplete identity", &incomplete_identity),
    ] {
        assert!(path.exists(), "{label} must be preserved");
    }
    assert!(
        outside.is_file(),
        "linked manifest target must be untouched"
    );
    drop(held_lock);
}

#[test]
fn orphan_sweep_concurrent_calls_remove_dead_generation_once() {
    let tmpfs = TmpfsRoot::new();
    let base = tmpfs.path.join(go_profile::PROJECTION_DIR);
    fs::create_dir(&base).unwrap();
    set_mode(&base, 0o700);
    let self_pid = std::process::id();
    let self_ticks = start_ticks(self_pid).expect("own start ticks");
    let stale_supervisor = stale_identity(self_pid, self_ticks, 1);
    let stale_cli = stale_identity(self_pid, self_ticks, 2);
    let (name, id) = generation_name();
    let dead = write_generation(
        &base,
        &name,
        Some(&generation_manifest(&id, stale_supervisor, stale_cli)),
    );
    let barrier = Barrier::new(3);
    let results: Vec<_> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..2 {
            let barrier = &barrier;
            let path = &tmpfs.path;
            handles.push(scope.spawn(move || {
                barrier.wait();
                go_profile::sweep_orphans(path)
            }));
        }
        barrier.wait();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("sweep thread"))
            .collect()
    });
    let removed: usize = results
        .into_iter()
        .map(|result| result.expect("concurrent sweep").removed)
        .sum();
    assert_eq!(removed, 1, "contending sweeps must remove one orphan once");
    assert!(!dead.exists());
}

#[tokio::test]
async fn named_pi_refuses_profile_without_pi_harness_and_creates_no_projection() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    let key = synthetic_key("opencode-only");
    let profile = create_profile_with_harnesses(&fx.data, "alpha", &["opencode"], &key);
    let binding = binding(&fx.data, &profile, &[MODEL]);
    let mut adapter = fx.adapter(binding, &fx.tmpfs);
    let spec = fx.spec(MODEL);
    let group = TreeContainment::new().unwrap();
    match start_timeout(&mut adapter, &spec, &group).await {
        Ok(_) => {
            close_timeout(&mut adapter, &group, CloseMode::Graceful).await;
            panic!("opencode-only profile must not launch Pi");
        }
        Err(AdapterError::StartFailed(code)) => assert_eq!(
            code, "go_profile_harness_disallowed",
            "opencode-only profile must fail closed"
        ),
        Err(other) => panic!("opencode-only profile gave wrong failure: {other:?}"),
    }
    assert_eq!(fx.starts(), 0, "opencode-only profile must not launch Pi");
    let base = tmpfs.path.join(go_profile::PROJECTION_DIR);
    assert!(
        !base.exists() || fs::read_dir(&base).unwrap().count() == 0,
        "opencode-only profile must not create a projection"
    );
}

#[test]
fn named_session_root_refuses_symlinked_base_and_execution_without_touching_target() {
    let root = TempDir::new().unwrap();
    let data = root.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let sessions = data.join("pi-sessions");
    fs::create_dir_all(&sessions).unwrap();

    let profile_id = Uuid::now_v7().to_string();
    let target = root.path().join("outside-base");
    fs::create_dir_all(&target).unwrap();
    set_mode(&target, 0o750);
    fs::write(target.join("sentinel.txt"), b"base-sentinel").unwrap();
    set_mode(&target.join("sentinel.txt"), 0o640);
    let base = sessions.join(format!("named-{profile_id}"));
    symlink(&target, &base).unwrap();
    let execution = Uuid::now_v7();
    let result = go_profile::named_execution_session_root(&data, &profile_id, execution);
    assert!(result.is_err(), "symlinked history base must be refused");
    assert_eq!(
        fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o777,
        0o750,
        "target base directory mode changed"
    );
    let sentinel = target.join("sentinel.txt");
    assert!(
        fs::symlink_metadata(&sentinel)
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(
        fs::symlink_metadata(&sentinel)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640,
        "target sentinel file mode changed"
    );
    assert!(
        fs::read(&sentinel).unwrap() == b"base-sentinel",
        "target sentinel contents changed"
    );
    assert_eq!(
        sorted_entries(&target),
        vec!["sentinel.txt".to_owned()],
        "target base gained entries"
    );

    let profile_id = Uuid::now_v7().to_string();
    let base = sessions.join(format!("named-{profile_id}"));
    fs::create_dir(&base).unwrap();
    set_mode(&base, 0o700);
    let target = root.path().join("outside-execution");
    fs::create_dir_all(&target).unwrap();
    set_mode(&target, 0o750);
    fs::write(target.join("sentinel.txt"), b"execution-sentinel").unwrap();
    set_mode(&target.join("sentinel.txt"), 0o640);
    let execution = Uuid::now_v7();
    symlink(&target, base.join(execution.to_string())).unwrap();
    let result = go_profile::named_execution_session_root(&data, &profile_id, execution);
    assert!(
        result.is_err(),
        "symlinked execution directory must be refused"
    );
    assert_eq!(
        fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o777,
        0o750,
        "target execution directory mode changed"
    );
    assert!(
        fs::read(target.join("sentinel.txt")).unwrap() == b"execution-sentinel",
        "target execution sentinel contents changed"
    );
    assert_eq!(
        sorted_entries(&target),
        vec!["sentinel.txt".to_owned()],
        "target execution gained entries"
    );
    assert_eq!(
        sorted_entries(&base),
        vec![execution.to_string()],
        "real base must keep only the symlink"
    );
}

#[tokio::test]
async fn named_resume_refuses_symlinked_base_with_valid_looking_session() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    let profile_a = create_profile(&fx.data, "alpha", &synthetic_key("linked-resume-a"));
    let profile_b = create_profile(&fx.data, "beta", &synthetic_key("linked-resume-b"));
    let sessions = fx.data.join("pi-sessions");
    fs::create_dir_all(&sessions).unwrap();
    let target_base = sessions.join(format!("named-{}", profile_a.profile_id));
    fs::create_dir(&target_base).unwrap();
    set_mode(&target_base, 0o750);
    let execution_id = Uuid::now_v7();
    let target_exec = target_base.join(execution_id.to_string());
    fs::create_dir(&target_exec).unwrap();
    set_mode(&target_exec, 0o755);
    let session_id = Uuid::now_v7().to_string();
    let file_name = format!("2026-12-02T05-47-05-674Z_{session_id}.jsonl");
    let header = format!(
        "{}\n",
        json!({
            "type": "session",
            "version": 3,
            "id": session_id,
            "timestamp": "2026-12-02T05:47:05.674Z",
            "cwd": "/srv/pi-test/project",
        })
    );
    let session_file = target_exec.join(&file_name);
    fs::write(&session_file, header.as_bytes()).unwrap();
    set_mode(&session_file, 0o640);
    let base_b = sessions.join(format!("named-{}", profile_b.profile_id));
    symlink(&target_base, &base_b).unwrap();
    let resume_path = base_b.join(execution_id.to_string()).join(&file_name);

    let mut adapter = fx.adapter(binding(&fx.data, &profile_b, &[MODEL]), &fx.tmpfs);
    let mut spec = fx.spec(MODEL);
    spec.execution_id = execution_id;
    spec.native_conversation_id = Some(resume_path.to_string_lossy().into_owned());
    let group = TreeContainment::new().unwrap();
    match start_timeout(&mut adapter, &spec, &group).await {
        Ok(_) => {
            close_timeout(&mut adapter, &group, CloseMode::Graceful).await;
            panic!("symlinked history base must not accept resume");
        }
        Err(AdapterError::StartFailed(code)) => assert_eq!(
            code,
            go_profile::SESSION_MISMATCH,
            "symlinked history base must be refused"
        ),
        Err(other) => panic!("symlinked history resume gave wrong failure: {other:?}"),
    }
    assert_eq!(
        fs::symlink_metadata(&target_base)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o750,
        "sibling profile base mode changed"
    );
    assert_eq!(
        fs::symlink_metadata(&target_exec)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "sibling profile execution mode changed"
    );
    assert_eq!(
        fs::symlink_metadata(&session_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640,
        "sibling session file mode changed"
    );
    assert!(
        fs::read(&session_file).unwrap() == header.as_bytes(),
        "sibling session file contents changed"
    );
    assert_eq!(
        sorted_entries(&target_base),
        vec![execution_id.to_string()],
        "sibling profile base gained entries"
    );
    assert_eq!(
        sorted_entries(&target_exec),
        vec![file_name],
        "sibling profile execution gained entries"
    );
}

#[tokio::test]
async fn named_runtime_root_refuses_symlinked_ancestor() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    let target_runtime = tmpfs.path.join("runtime");
    fs::create_dir(&target_runtime).unwrap();
    set_mode(&target_runtime, 0o700);
    let link_root = TempDir::new().unwrap();
    let linked_parent = link_root.path().join("linked-parent");
    symlink(&tmpfs.path, &linked_parent).unwrap();
    let runtime_root = linked_parent.join("runtime");
    let profile = create_profile(&fx.data, "alpha", &synthetic_key("linked-runtime"));
    let mut adapter = fx.adapter(binding(&fx.data, &profile, &[MODEL]), &runtime_root);
    let spec = fx.spec(MODEL);
    let group = TreeContainment::new().unwrap();
    match start_timeout(&mut adapter, &spec, &group).await {
        Ok(_) => {
            close_timeout(&mut adapter, &group, CloseMode::Graceful).await;
            panic!("symlinked runtime ancestor must be refused");
        }
        Err(AdapterError::StartFailed(code)) => assert_eq!(
            code,
            go_profile::PRIVATE_TMPFS_REQUIRED,
            "symlinked runtime ancestor must fail with tmpfs code"
        ),
        Err(other) => panic!("symlinked runtime ancestor gave wrong failure: {other:?}"),
    }
    assert_eq!(
        sorted_entries(&target_runtime).len(),
        0,
        "symlinked runtime target gained entries"
    );
}

#[tokio::test]
async fn named_orphan_survives_sigkill_until_startup_sweep_removes_only_it() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    let key = synthetic_key("crash");
    let profile = create_profile(&fx.data, "alpha", &key);
    let helper = spawn_helper(&fx, &profile).await;
    let agent = helper.agent_dir();
    let live_report = go_profile::sweep_orphans(&tmpfs.path).expect("sweep while live");
    let live_preserved = live_report.removed == 0 && live_report.live >= 1 && agent.exists();

    let cli = helper.kill_supervisor().await;
    let cli_survives = member_running(&cli.member);
    let survivor_report =
        go_profile::sweep_orphans(&tmpfs.path).expect("sweep after supervisor death");
    let survivor_preserved =
        survivor_report.removed == 0 && survivor_report.live >= 1 && agent.exists();
    let released = cli.release().await;
    let dead_report = go_profile::sweep_orphans(&tmpfs.path).expect("sweep after proven CLI exit");
    let dead_removed = dead_report.removed == 1 && !agent.exists();
    fx.restore_default_cli();

    assert!(
        live_preserved,
        "sweep must preserve a live generation and count it"
    );
    assert!(
        cli_survives,
        "CLI must survive supervisor SIGKILL and closed stdin"
    );
    assert!(
        survivor_preserved,
        "sweep must preserve the generation while the CLI is still live"
    );
    assert!(
        released,
        "live CLI must be released before cleanup assertions"
    );
    assert!(
        dead_removed,
        "proven dead orphan must be removed after CLI exit"
    );

    let mut adapter = fx.adapter(binding(&fx.data, &profile, &[MODEL]), &fx.tmpfs);
    let spec = fx.spec(MODEL);
    let group = TreeContainment::new().unwrap();
    start_timeout(&mut adapter, &spec, &group)
        .await
        .expect("fresh execution starts after orphan cleanup");
    let fresh_agent = fx.last_agent_dir().unwrap();
    assert_ne!(fresh_agent, agent);
    close_timeout(&mut adapter, &group, CloseMode::Graceful).await;
}

#[tokio::test]
async fn live_generation_blocks_rotation_and_stale_revision_is_refused_after_recovery() {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    let key_old = synthetic_key("rotation-old");
    let key_new = synthetic_key("rotation-new");
    let beta_old = create_profile(&fx.data, "beta", &synthetic_key("rotation-beta-old"));
    let beta_new = synthetic_key("rotation-beta-new");
    let profile_old = create_profile(&fx.data, "alpha", &key_old);
    let binding_old = binding(&fx.data, &profile_old, &[MODEL]);
    let helper = spawn_helper(&fx, &profile_old).await;
    let old_agent = helper.agent_dir();
    let old_session = helper.session();

    let while_live_busy = matches!(
        GoProfiles::new(&fx.data).rotate(
            &profile_old.account,
            &profile_old.binding_revision,
            true,
            true,
            true,
            key_new.as_bytes(),
        ),
        Err(GoProfileError::RotationBusy)
    );
    let unrelated_rotated = GoProfiles::new(&fx.data)
        .rotate(
            &beta_old.account,
            &beta_old.binding_revision,
            true,
            true,
            true,
            beta_new.as_bytes(),
        )
        .is_ok();

    let cli = helper.kill_supervisor().await;
    let cli_survives = member_running(&cli.member);
    let after_supervisor_busy = matches!(
        GoProfiles::new(&fx.data).rotate(
            &profile_old.account,
            &profile_old.binding_revision,
            true,
            true,
            true,
            key_new.as_bytes(),
        ),
        Err(GoProfileError::RotationBusy)
    );
    let released = cli.release().await;
    let report = go_profile::sweep_orphans(&tmpfs.path).expect("rotation sweep");
    let orphan_removed = report.removed == 1 && !old_agent.exists();
    fx.restore_default_cli();

    assert!(
        while_live_busy,
        "live generation with supervisor must block rotation"
    );
    assert!(
        unrelated_rotated,
        "another profile must remain rotatable while this one is live"
    );
    assert!(
        cli_survives,
        "CLI must survive supervisor SIGKILL and closed stdin"
    );
    assert!(
        after_supervisor_busy,
        "rotation must refuse while the live CLI outlives its supervisor"
    );
    assert!(
        released,
        "live CLI must be released before cleanup assertions"
    );
    assert!(
        orphan_removed,
        "proven dead generation must be removed after CLI exit"
    );

    let rotated = GoProfiles::new(&fx.data)
        .rotate(
            &profile_old.account,
            &profile_old.binding_revision,
            true,
            true,
            true,
            key_new.as_bytes(),
        )
        .expect("rotation succeeds after the live CLI is proven dead");
    assert_ne!(rotated.binding_revision, profile_old.binding_revision);

    let starts = fx.starts();
    let mut stale = fx.adapter(binding_old, &fx.tmpfs);
    let stale_spec = fx.spec(MODEL);
    let stale_group = TreeContainment::new().unwrap();
    let stale_result = start_timeout(&mut stale, &stale_spec, &stale_group).await;
    let stale_code = match &stale_result {
        Err(AdapterError::StartFailed(code)) => Some(*code),
        _ => None,
    };
    let stale_started = stale_result.is_ok();
    if stale_started {
        close_timeout(&mut stale, &stale_group, CloseMode::Force).await;
    }
    assert_eq!(
        stale_code,
        Some(go_profile::REVISION_STALE),
        "stale revision must be refused without reusing the old projection"
    );
    assert_eq!(fx.starts(), starts, "stale revision must not launch Pi");

    let binding_new = binding(&fx.data, &rotated, &[MODEL]);
    let mut adapter = fx.adapter(binding_new, &fx.tmpfs);
    let mut spec = fx.spec(MODEL);
    spec.native_conversation_id = Some(old_session.clone());
    let group = TreeContainment::new().unwrap();
    let started = start_timeout(&mut adapter, &spec, &group)
        .await
        .expect("new revision resumes the same profile history");
    assert_eq!(started.native_conversation_id, old_session);
    let fresh_agent = fx.last_agent_dir().unwrap();
    assert_ne!(fresh_agent, old_agent);
    let auth = read_json(&fresh_agent.join("auth.json"));
    let auth_has_new = auth["opencode-go"]["key"] == json!(key_new);
    let auth_lacks_old = auth["opencode-go"]["key"] != json!(key_old);
    let mut files = Vec::new();
    walk_regular_files(&fresh_agent, &mut files);
    let mut old_key_leaked = false;
    for file in &files {
        if file != &fresh_agent.join("auth.json") {
            let bytes = fs::read(file).unwrap();
            if bytes
                .windows(key_old.len())
                .any(|window| window == key_old.as_bytes())
            {
                old_key_leaked = true;
            }
        }
    }
    close_timeout(&mut adapter, &group, CloseMode::Graceful).await;
    assert!(auth_has_new, "new revision auth must contain its exact key");
    assert!(
        auth_lacks_old,
        "new revision auth must not reuse the old key"
    );
    assert!(!old_key_leaked, "new projection exposed the old key");
    assert!(!fresh_agent.exists());
    assert!(Path::new(&old_session).is_file());
}

struct NamedSwitchHarness {
    _root: TempDir,
    _tmpfs: TmpfsRoot,
    fx: NamedFixture,
    profile: PublicProfile,
    adapter: PiAdapter,
    group: TreeContainment,
}

async fn start_named_switch(
    flags: &str,
    deadline: Duration,
    script: Option<&str>,
) -> NamedSwitchHarness {
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    if let Some(script) = script {
        fs::write(fx.root.join("script.jsonl"), script).unwrap();
    }
    if !flags.is_empty() {
        fx.write_wrapper(flags);
    }
    let profile = create_profile(&fx.data, "alpha", &synthetic_key("switch-flow"));
    let binding = binding(&fx.data, &profile, &[MODEL, OTHER_GO_MODEL]);
    let group = TreeContainment::new().unwrap();
    let mut adapter = PiAdapter::new(fx.cfg(), fx.exec.clone(), deadline)
        .with_ready_wait(WAIT)
        .with_data_dir(fx.data.clone())
        .with_env(fx.base_env(&fx.tmpfs))
        .with_go_profile(binding);
    start_timeout(&mut adapter, &fx.spec(MODEL), &group)
        .await
        .expect("named Pi starts");
    NamedSwitchHarness {
        _root: root,
        _tmpfs: tmpfs,
        fx,
        profile,
        adapter,
        group,
    }
}

fn switch_transmission(text: &str, model: Option<&str>, effort: Option<&str>) -> Transmission {
    Transmission {
        command_id: Uuid::now_v7(),
        attempt: 1,
        text: text.into(),
        files: Vec::new(),
        settings: (model.is_some() || effort.is_some()).then(|| SettingsChange {
            model: model.map(str::to_owned),
            effort: effort.map(str::to_owned),
            permission_mode: None,
            instructions: None,
        }),
    }
}

fn switch_frames(fx: &NamedFixture) -> Vec<Value> {
    fs::read_to_string(&fx.log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|frame| frame.get("fake_pi_start").is_none())
        .collect()
}

fn frame_model_ids(frames: &[Value]) -> Vec<String> {
    frames
        .iter()
        .filter(|frame| frame.get("type").and_then(Value::as_str) == Some("set_model"))
        .filter_map(|frame| frame.get("modelId").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

fn frame_prompts(frames: &[Value]) -> Vec<String> {
    frames
        .iter()
        .filter(|frame| frame.get("type").and_then(Value::as_str) == Some("prompt"))
        .filter_map(|frame| frame.get("message").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

fn position_of(frames: &[Value], wanted: impl Fn(&Value) -> bool) -> Option<usize> {
    frames.iter().position(wanted)
}

async fn transmit_switch(
    harness: &mut NamedSwitchHarness,
    input: &Transmission,
) -> TransmitOutcome {
    tokio::time::timeout(WAIT, harness.adapter.transmit(input, &harness.group))
        .await
        .expect("transmit must finish")
}

#[tokio::test]
async fn named_switch_proves_effective_state_before_prompt_even_without_effort() {
    let mut harness = start_named_switch("", Duration::from_secs(10), None).await;
    let before = switch_frames(&harness.fx).len();
    let outcome = transmit_switch(
        &mut harness,
        &switch_transmission("switched", Some(OTHER_GO_MODEL), None),
    )
    .await;
    assert!(
        matches!(outcome, TransmitOutcome::Accepted(_)),
        "unexpected transmit outcome"
    );
    let frames = &switch_frames(&harness.fx)[before..];
    let model_at = position_of(frames, |frame| {
        frame.get("type").and_then(Value::as_str) == Some("set_model")
            && frame.get("modelId").and_then(Value::as_str) == Some("deepseek-v4-pro")
    })
    .expect("switch set_model");
    let prompt_at = position_of(frames, |frame| {
        frame.get("type").and_then(Value::as_str) == Some("prompt")
            && frame.get("message").and_then(Value::as_str) == Some("switched")
    })
    .expect("switched prompt");
    assert!(
        frames[model_at + 1..prompt_at]
            .iter()
            .any(|frame| frame.get("type").and_then(Value::as_str) == Some("get_state")),
        "switched prompt must be preceded by positive get_state proof"
    );
    close_timeout(&mut harness.adapter, &harness.group, CloseMode::Force).await;
}

#[tokio::test]
async fn named_switch_lying_success_rejects_without_prompt_and_keeps_previous_model() {
    let mut harness = start_named_switch("--lie-model-call 2", Duration::from_secs(10), None).await;
    let outcome = transmit_switch(
        &mut harness,
        &switch_transmission("switch-liar", Some(OTHER_GO_MODEL), None),
    )
    .await;
    match outcome {
        TransmitOutcome::Rejected(reason) => assert_eq!(reason, "settings_not_applied"),
        _ => panic!("lying success must be rejected"),
    }
    let plain = switch_transmission("after-liar", None, None);
    assert!(matches!(
        transmit_switch(&mut harness, &plain).await,
        TransmitOutcome::Accepted(_)
    ));
    let frames = switch_frames(&harness.fx);
    assert!(
        frame_prompts(&frames) == vec!["after-liar"],
        "only the follow-up input may reach the provider"
    );
    assert!(
        frame_model_ids(&frames) == vec!["deepseek-v4.1-flash", "deepseek-v4-pro"],
        "model sequence must match the proven switch/restore path"
    );
    close_timeout(&mut harness.adapter, &harness.group, CloseMode::Force).await;
}

#[tokio::test]
async fn named_switch_refused_after_mutation_restores_previous_verified_model() {
    let mut harness = start_named_switch(
        "--mutate-refuse-model-call 2",
        Duration::from_secs(10),
        None,
    )
    .await;
    let outcome = transmit_switch(
        &mut harness,
        &switch_transmission("switch-refused", Some(OTHER_GO_MODEL), None),
    )
    .await;
    match outcome {
        TransmitOutcome::Rejected(reason) => assert_eq!(reason, "settings_not_applied"),
        _ => panic!("mutated refusal must be rejected"),
    }
    assert!(matches!(
        transmit_switch(
            &mut harness,
            &switch_transmission("after-refused", None, None)
        )
        .await,
        TransmitOutcome::Accepted(_)
    ));
    let frames = switch_frames(&harness.fx);
    assert!(
        frame_prompts(&frames) == vec!["after-refused"],
        "only the follow-up input may reach the provider"
    );
    assert!(
        frame_model_ids(&frames)
            == vec![
                "deepseek-v4.1-flash",
                "deepseek-v4-pro",
                "deepseek-v4.1-flash"
            ],
        "model sequence must match the proven switch/restore path"
    );
    let pro_at = position_of(&frames, |frame| {
        frame.get("type").and_then(Value::as_str) == Some("set_model")
            && frame.get("modelId").and_then(Value::as_str) == Some("deepseek-v4-pro")
    })
    .expect("mutated set_model");
    let restore_at = frames
        .iter()
        .enumerate()
        .skip(pro_at + 1)
        .find(|(_, frame)| {
            frame.get("type").and_then(Value::as_str) == Some("set_model")
                && frame.get("modelId").and_then(Value::as_str) == Some("deepseek-v4.1-flash")
        })
        .map(|(index, _)| index)
        .expect("restore set_model after mutation");
    let prompt_at = position_of(&frames, |frame| {
        frame.get("type").and_then(Value::as_str) == Some("prompt")
    })
    .unwrap();
    assert!(
        frames[restore_at + 1..prompt_at]
            .iter()
            .any(|frame| frame.get("type").and_then(Value::as_str) == Some("get_state")),
        "restore must be positively proved before the next prompt"
    );
    close_timeout(&mut harness.adapter, &harness.group, CloseMode::Force).await;
}

#[tokio::test]
async fn named_switch_lost_reply_fails_closed_and_keeps_guard_until_exit() {
    let mut harness = start_named_switch(
        "--lost-model-reply-call 2 --stay-alive",
        Duration::from_millis(200),
        None,
    )
    .await;
    let outcome = transmit_switch(
        &mut harness,
        &switch_transmission("switch-lost", Some(OTHER_GO_MODEL), None),
    )
    .await;
    match outcome {
        TransmitOutcome::Rejected(reason) => assert_eq!(reason, "settings_not_applied"),
        _ => panic!("lost reply must reject"),
    }
    let frames = switch_frames(&harness.fx);
    let switch_at = position_of(&frames, |frame| {
        frame.get("type").and_then(Value::as_str) == Some("set_model")
            && frame.get("modelId").and_then(Value::as_str) == Some("deepseek-v4-pro")
    })
    .expect("lost-reply set_model");
    assert!(
        frames[switch_at + 1..].is_empty(),
        "uncertain mutation must not race a state read"
    );
    let later = transmit_switch(
        &mut harness,
        &switch_transmission("plain-after-lost", None, None),
    )
    .await;
    assert!(matches!(later, TransmitOutcome::Rejected(reason) if reason == "settings_not_applied"));
    let steer = switch_transmission("steer-after-lost", None, None);
    assert!(matches!(
        harness.adapter.steer(&steer).await,
        SteerOutcome::Rejected(reason) if reason == "settings_not_applied"
    ));
    let frames = switch_frames(&harness.fx);
    assert!(
        frames == frames[..=switch_at].to_vec(),
        "unusable adapter must not write further frames"
    );

    let agent = harness.fx.last_agent_dir().expect("named projection");
    let generation = agent.parent().unwrap().to_path_buf();
    assert!(
        generation.exists(),
        "projection stays while process may live"
    );
    let rotated = GoProfiles::new(&harness.fx.data).rotate(
        &harness.profile.account,
        &harness.profile.binding_revision,
        true,
        true,
        true,
        synthetic_key("switch-lost-next").as_bytes(),
    );
    assert!(matches!(rotated, Err(GoProfileError::RotationBusy)));
    close_timeout(&mut harness.adapter, &harness.group, CloseMode::Force).await;
    assert!(!generation.exists(), "proven exit cleans the projection");
    let rotated = GoProfiles::new(&harness.fx.data).rotate(
        &harness.profile.account,
        &harness.profile.binding_revision,
        true,
        true,
        true,
        synthetic_key("switch-lost-after").as_bytes(),
    );
    assert!(rotated.is_ok(), "proven exit releases rotation guard");
}

#[tokio::test]
async fn named_switch_lying_restore_fails_closed_even_when_terminate_ignored() {
    let mut harness = start_named_switch(
        "--prompt-refused-once --lie-model-call 3 --stay-alive",
        Duration::from_secs(10),
        None,
    )
    .await;
    let outcome = transmit_switch(
        &mut harness,
        &switch_transmission("switch-restore-lie", Some(OTHER_GO_MODEL), None),
    )
    .await;
    match outcome {
        TransmitOutcome::Rejected(reason) => assert_eq!(reason, "settings_not_applied"),
        _ => panic!("lying restore must reject"),
    }
    assert!(matches!(
        transmit_switch(
            &mut harness,
            &switch_transmission("plain-after-lying-restore", None, None)
        )
        .await,
        TransmitOutcome::Rejected(reason) if reason == "settings_not_applied"
    ));
    let steer = switch_transmission("steer-after-lying-restore", None, None);
    assert!(matches!(
        harness.adapter.steer(&steer).await,
        SteerOutcome::Rejected(reason) if reason == "settings_not_applied"
    ));
    let frames = switch_frames(&harness.fx);
    assert!(
        frame_prompts(&frames) == vec!["switch-restore-lie"],
        "only the rejected switched prompt may reach the provider"
    );
    assert!(
        frame_model_ids(&frames)
            == vec![
                "deepseek-v4.1-flash",
                "deepseek-v4-pro",
                "deepseek-v4.1-flash"
            ],
        "model sequence must match the proven switch/restore path"
    );
    close_timeout(&mut harness.adapter, &harness.group, CloseMode::Force).await;
}

#[tokio::test]
async fn named_prompt_rejection_after_switch_restores_verified_previous_model() {
    let mut harness =
        start_named_switch("--prompt-refused-once", Duration::from_secs(10), None).await;
    let outcome = transmit_switch(
        &mut harness,
        &switch_transmission("switch-rejected", Some(OTHER_GO_MODEL), None),
    )
    .await;
    assert!(
        matches!(outcome, TransmitOutcome::Rejected(ref reason) if reason.contains("Cannot submit a prompt")),
        "original Pi refusal must surface after verified restore"
    );
    assert!(matches!(
        transmit_switch(
            &mut harness,
            &switch_transmission("after-restored", None, None)
        )
        .await,
        TransmitOutcome::Accepted(_)
    ));
    let frames = switch_frames(&harness.fx);
    assert!(
        frame_prompts(&frames) == vec!["switch-rejected", "after-restored"],
        "only the rejected attempt and verified follow-up may reach the provider"
    );
    assert!(
        frame_model_ids(&frames)
            == vec![
                "deepseek-v4.1-flash",
                "deepseek-v4-pro",
                "deepseek-v4.1-flash"
            ],
        "model sequence must match the proven switch/restore path"
    );
    let last_restore = frames
        .iter()
        .rposition(|frame| {
            frame.get("type").and_then(Value::as_str) == Some("set_model")
                && frame.get("modelId").and_then(Value::as_str) == Some("deepseek-v4.1-flash")
        })
        .unwrap();
    let last_prompt = frames
        .iter()
        .rposition(|frame| frame.get("type").and_then(Value::as_str) == Some("prompt"))
        .unwrap();
    assert!(
        frames[last_restore + 1..last_prompt]
            .iter()
            .any(|frame| frame.get("type").and_then(Value::as_str) == Some("get_state")),
        "restored model must be positively proved before the next prompt"
    );
    close_timeout(&mut harness.adapter, &harness.group, CloseMode::Force).await;
}

#[tokio::test]
async fn named_prompt_unknown_disposition_after_switch_does_not_rollback_or_retry() {
    let mut harness = start_named_switch(
        "--prompt-unknown-disposition",
        Duration::from_secs(10),
        None,
    )
    .await;
    let outcome = transmit_switch(
        &mut harness,
        &switch_transmission("ambiguous-after-switch", Some(OTHER_GO_MODEL), None),
    )
    .await;
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "unknown disposition after possible send must remain undetermined"
    );
    let frames = switch_frames(&harness.fx);
    assert!(
        frame_prompts(&frames) == vec!["ambiguous-after-switch"],
        "ambiguous prompt must not be retried"
    );
    assert!(
        frame_model_ids(&frames) == vec!["deepseek-v4.1-flash", "deepseek-v4-pro"],
        "model sequence must match the proven switch/restore path"
    );
    close_timeout(&mut harness.adapter, &harness.group, CloseMode::Force).await;
}

#[tokio::test]
async fn named_switched_prompt_late_proof_never_rolls_back_or_duplicates() {
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let script = format!(
        "> {}\n{}\n{}\n{}\n",
        json!({"type": "prompt", "message": "late-switch"}),
        json!({
            "type": "response",
            "command": "prompt",
            "success": true,
            "data": {"disposition": "started"}
        }),
        json!({"type": "agent_start"}),
        json!({"type": "agent_settled", "aborted": false}),
    );
    let flags = format!("--prompt-gate '{gate}'");
    let root = TempDir::new().unwrap();
    let tmpfs = TmpfsRoot::new();
    let fx = NamedFixture::prepare(root.path(), &tmpfs.path);
    fs::write(fx.root.join("script.jsonl"), script).unwrap();
    fx.write_wrapper(&flags);
    let profile = create_profile(&fx.data, "alpha", &synthetic_key("switch-late"));
    let binding = binding(&fx.data, &profile, &[MODEL, OTHER_GO_MODEL]);
    let group = TreeContainment::new().unwrap();
    let mut adapter = PiAdapter::new(fx.cfg(), fx.exec.clone(), Duration::from_millis(200))
        .with_ready_wait(WAIT)
        .with_data_dir(fx.data.clone())
        .with_env(fx.base_env(&fx.tmpfs))
        .with_go_profile(binding);
    start_timeout(&mut adapter, &fx.spec(MODEL), &group)
        .await
        .expect("named Pi starts");
    let input = switch_transmission("late-switch", Some(OTHER_GO_MODEL), None);
    let command_id = input.command_id;
    let outcome = tokio::time::timeout(WAIT, adapter.transmit(&input, &group))
        .await
        .expect("transmit must finish");
    assert!(
        matches!(outcome, TransmitOutcome::Undetermined),
        "unexpected transmit outcome"
    );
    let requested = hold.path().join("prompt-requested");
    let mut attempts = 0;
    while !requested.exists() {
        attempts += 1;
        assert!(attempts < 100_000, "fake never held prompt");
        tokio::task::yield_now().await;
    }
    tokio::net::UnixStream::connect(hold.path().join("prompt-release.sock"))
        .await
        .expect("prompt gate socket");
    let mut events = Vec::new();
    let deadline = tokio::time::timeout(WAIT, async {
        loop {
            let event = adapter.next_event().await;
            let done = matches!(event, AdapterEvent::RunFinished { .. });
            events.push(event);
            if done {
                break;
            }
        }
    })
    .await;
    deadline.expect("late response settles the run");
    assert!(
        events.iter().any(|event| matches!(
            event,
            AdapterEvent::InputAccepted { command_id: accepted } if *accepted == command_id
        )),
        "late proof must accept exactly the original command"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AdapterEvent::InputAccepted { .. }))
            .count(),
        1
    );
    let frames = switch_frames(&fx);
    assert!(
        frame_prompts(&frames) == vec!["late-switch"],
        "late proof must not duplicate the prompt"
    );
    assert!(
        frame_model_ids(&frames) == vec!["deepseek-v4.1-flash", "deepseek-v4-pro"],
        "model sequence must match the proven switch/restore path"
    );
    close_timeout(&mut adapter, &group, CloseMode::Force).await;
}
