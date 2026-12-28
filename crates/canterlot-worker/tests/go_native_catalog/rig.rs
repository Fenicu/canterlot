use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use canterlot_proto::{
    go_declarations::CAPABILITY_GO_DECLARATIONS_V1,
    worker::v1::{
        Accepted, ControlDown, Hello, HelloReply, MachineReport, PollLimits, StreamKind,
        control_down, control_up, hello_reply,
    },
};
use canterlot_worker::session::CAPABILITY_GO_USAGE_POLL_V1;
use rustix::process::{Pid, Signal, kill_process};
use serde_json::Value;
use tempfile::TempDir;
use tokio::{
    net::UnixDatagram,
    process::{Child, Command},
    time::timeout,
};

use crate::{
    CAPABILITY_NATIVE_CATALOG,
    frozen::{ManagedSource, managed_sources},
    support::{Behavior, Observed, ProtocolHub},
};

const DEADLINE: Duration = Duration::from_secs(20);
const ROOTS: [&str; 2] = ["prepared-main", "prepared-pi"];
pub const REVISIONS: [&str; 2] = [
    "00000000-0000-0000-0000-000000000011",
    "00000000-0000-0000-0000-000000000012",
];

pub struct Rig {
    root: TempDir,
    runtime: TempDir,
    notify: UnixDatagram,
}

impl Rig {
    pub fn new(oc_login: &str, pi_login: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir_in("/dev/shm").expect("synthetic private Pi runtime");
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let p = root.path();
        for dir in [
            "bin",
            "project",
            "unrelated/pi",
            "unrelated/config/opencode",
            "unrelated/tmp",
            "pi-package",
            ROOTS[0],
            ROOTS[1],
        ] {
            fs::create_dir_all(p.join(dir)).unwrap();
            fs::set_permissions(p.join(dir), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let notify = UnixDatagram::bind(p.join("calls.sock")).unwrap();
        fs::File::create(p.join("calls.jsonl")).unwrap();

        fs::write(p.join(ROOTS[0]).join("fixture-login"), oc_login).unwrap();
        fs::write(p.join("unrelated/fixture-login"), "unrelated").unwrap();
        fs::write(
            p.join("unrelated/config/opencode/opencode.json"),
            r#"{"fixture":"fixture-unrelated-config"}"#,
        )
        .unwrap();
        for (dir, marker) in [("unrelated/pi", "unrelated"), (ROOTS[1], "ready-pi")] {
            if marker == "unrelated" || pi_login {
                // Двойник Pi использует вход из реально переданного agent-dir.
                let auth = format!(r#"{{"opencode-go":{{"type":"api_key","key":"{marker}"}}}}"#);
                fs::write(p.join(dir).join("auth.json"), &auth).unwrap();
                fs::set_permissions(
                    p.join(dir).join("auth.json"),
                    fs::Permissions::from_mode(0o600),
                )
                .unwrap();
                if marker == "ready-pi" {
                    let agent = p.join(dir).join(".pi/agent");
                    fs::create_dir_all(&agent).unwrap();
                    let auth_path = agent.join("auth.json");
                    fs::write(&auth_path, &auth).unwrap();
                    fs::set_permissions(auth_path, fs::Permissions::from_mode(0o600)).unwrap();
                }
            }
        }
        fs::write(p.join("pi-package/package.json"), r#"{"version":"1.10.0"}"#).unwrap();
        for cli in ["codexbar", "opencode", "pi", "claude", "node"] {
            let path = p.join("bin").join(cli);
            fs::write(&path, include_bytes!("cli.py")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::os::unix::fs::symlink("/usr/bin/nice", p.join("bin/nice")).unwrap();
        Self {
            root,
            runtime,
            notify,
        }
    }

    pub fn native_root(&self, harness: &str) -> PathBuf {
        let index = usize::from(harness == "pi");
        self.root.path().join(ROOTS[index])
    }

    pub fn read_calls(&self) -> Vec<Value> {
        fs::read_to_string(self.root.path().join("calls.jsonl"))
            .unwrap()
            .split_inclusive('\n')
            .filter(|line| line.ends_with('\n'))
            .map(|line| serde_json::from_str(line).expect("complete fixture observation"))
            .collect()
    }

    pub async fn calls_when(&self, observed: impl Fn(&[Value]) -> bool) -> Option<Vec<Value>> {
        timeout(DEADLINE, async {
            loop {
                let calls = self.read_calls();
                if observed(&calls) {
                    break calls;
                }
                self.notify.recv(&mut [0]).await.unwrap();
            }
        })
        .await
        .ok()
    }

    pub fn native_calls<'a>(&self, calls: &'a [Value]) -> Vec<&'a Value> {
        let roots = ROOTS.map(|dir| self.root.path().join(dir));
        calls
            .iter()
            .filter(|call| {
                call["env"]
                    .as_object()
                    .unwrap()
                    .values()
                    .chain(std::iter::once(&call["cwd"]))
                    .filter_map(Value::as_str)
                    .any(|value| roots.iter().any(|root| Path::new(value).starts_with(root)))
            })
            .collect()
    }

    pub fn profile_receivers<'a>(&self, calls: &'a [Value]) -> Vec<&'a Value> {
        let paths = fs::read_to_string(self.root.path().join("store-path")).unwrap();
        let data = Path::new(paths.lines().next().unwrap());
        calls
            .iter()
            .filter(|call| {
                let cwd = Path::new(call["cwd"].as_str().unwrap());
                if call["op"] == "version" {
                    return false;
                }
                // Обычное обнаружение остаётся отдельным даже при наличии подготовленных входов.
                match call["cli"].as_str() {
                    Some("opencode") => cwd != data.join("opencode/tmp"),
                    Some("node") => !cwd.strip_prefix(data).ok().is_some_and(|path| {
                        path.components().count() == 1
                            && path.to_string_lossy().starts_with("pi-probe-")
                    }),
                    Some("pi") => true,
                    _ => false,
                }
            })
            .collect()
    }

    pub fn assert_no_prompts(&self, calls: &[Value]) {
        for call in calls {
            if !matches!(call["cli"].as_str(), Some("opencode" | "node" | "pi")) {
                continue;
            }
            assert!(
                matches!(
                    call["op"].as_str(),
                    Some(
                        "version"
                            | "spawn"
                            | "usage"
                            | "/api/model"
                            | "/api/model/default"
                            | "/api/integration/opencode"
                            | "/api/command"
                            | "/api/skill"
                            | "get_commands"
                            | "get_available_models"
                            | "set_model"
                            | "get_state"
                            | "get_available_thinking_levels"
                    )
                ),
                "unexpected CLI/receiver operation: {call}"
            );
        }
    }

    pub fn assert_private(&self, call: &Value, harness: &str) {
        let root = self.native_root(harness);
        let env_path = |key| Path::new(call["env"][key].as_str().unwrap_or(""));
        if harness == "opencode" {
            assert!(env_path("HOME").starts_with(&root), "{call}");
            for name in [
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_STATE_HOME",
                "XDG_CACHE_HOME",
            ] {
                assert!(env_path(name).starts_with(&root), "wrong {name}: {call}");
            }
            for name in ["OPENCODE_CONFIG_DIR", "OPENCODE_CONFIG"] {
                let path = env_path(name);
                assert!(
                    path.as_os_str().is_empty() || path.starts_with(&root),
                    "wrong {name}: {call}"
                );
            }
        } else {
            assert!(env_path("agent_arg").starts_with(&root), "{call}");
            let agent_env = env_path("PI_CODING_AGENT_DIR");
            assert!(
                agent_env.as_os_str().is_empty() || agent_env == env_path("agent_arg"),
                "{call}"
            );
        }
        let other = self.native_root(if harness == "opencode" {
            "pi"
        } else {
            "opencode"
        });
        let unrelated = self.root.path().join("unrelated");
        for (name, value) in call["env"].as_object().unwrap() {
            if let Some(value) = value.as_str() {
                let path = Path::new(value);
                assert!(
                    !path.starts_with(&unrelated) && !path.starts_with(&other),
                    "{harness} imported {name} from another login: {call}"
                );
            }
        }
        for name in [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
            "TMPDIR",
        ] {
            assert!(
                env_path(name).is_absolute(),
                "{harness} did not isolate {name}: {call}"
            );
        }
        let cwd = Path::new(call["cwd"].as_str().unwrap());
        assert!(
            cwd.is_absolute()
                && !cwd.starts_with(unrelated)
                && !cwd.starts_with(other)
                && !cwd.starts_with(self.root.path().join("project")),
            "catalog used a foreign working directory: {call}"
        );
        assert_eq!(call["tmp_private"], true, "{call}");
        assert_eq!(call["inherited"], false, "{call}");
        assert_eq!(call["credentials"], serde_json::json!([]), "{call}");
        assert_eq!(call["managed"], false, "{call}");
        assert_eq!(call["config"], false, "{call}");
        assert_ne!(call["login"], "unrelated", "{call}");
    }

    pub async fn start(&self, configured: bool) -> Worker {
        self.start_layout(configured, false).await
    }

    pub async fn start_layout(&self, configured: bool, worker_data: bool) -> Worker {
        canterlot_worker::tls::install_crypto_provider();
        let (hub, store) = ProtocolHub::start(Behavior {
            capabilities: [
                "pilot_v1",
                CAPABILITY_GO_DECLARATIONS_V1,
                CAPABILITY_NATIVE_CATALOG,
            ]
            .map(str::to_owned)
            .into(),
            hello_reply: false,
            ..Default::default()
        })
        .await;
        drop(store);
        let fleet = &hub.config;
        let seeded = managed_sources(&fleet.data_dir);
        let p = self.root.path();
        fs::write(
            p.join("store-path"),
            format!(
                "{}\n{}\n",
                fleet.data_dir.display(),
                self.runtime.path().display()
            ),
        )
        .unwrap();
        let main = self.native_root("opencode");
        let pi = self.native_root("pi");
        let profiles = if configured {
            format!(
                r#"
[go_profiles.main]
opencode_home = "{main}"
revision = "{main_revision}"
usage_source = "main"

[go_profiles.pi-native]
pi_home = "{pi}"
revision = "{pi_revision}"
usage_source = "secondary"
"#,
                main = main.display(),
                pi = pi.display(),
                main_revision = REVISIONS[0],
                pi_revision = REVISIONS[1],
            )
        } else {
            String::new()
        };

        let (profiles, home, xdg, extra) = if worker_data {
            let root = pi.join(".local/state/worker/opencode");
            let config = pi.join(".config/opencode");
            for dir in [
                root.join("data/opencode"),
                root.join("cache"),
                root.join("state"),
                root.join("tmp"),
                config.clone(),
                pi.join(".pi/agent"),
            ] {
                fs::create_dir_all(&dir).unwrap();
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            }
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(root.join("data/opencode/fixture-login"), "ready-main").unwrap();
            fs::write(root.join("data/opencode/opencode.db"), "fixture").unwrap();
            let profiles = profiles.replace(
                &format!("opencode_home = \"{}\"", main.display()),
                "opencode_worker_data = true",
            );
            (
                profiles,
                pi.clone(),
                pi.join(".config"),
                format!("data_root = \"{}\"", root.display()),
            )
        } else {
            (
                profiles,
                p.join("unrelated"),
                p.join("unrelated/config"),
                String::new(),
            )
        };
        let config_path = p.join("worker.toml");
        fs::write(
            &config_path,
            format!(
                r#"
hub_url = "{hub}"
ca_cert = "{ca}"
token_file = "{token}"
machine_id = "{machine}"
installation_id = "{installation}"
restore_generation = "{generation}"
data_dir = "{data}"

[secrets]
base_dir = "{secret_base}"

[execution]
allowed_workdir_roots = ["{root}/project"]

[machine]
codexbar_path = "{root}/bin/codexbar"

[opencode]
account = "legacy"
executable = "{root}/bin/opencode"
owner_config = "{xdg}/opencode"
{extra}

[pi]
executable = "{root}/bin/pi"
package_dir = "{root}/pi-package"
node = "{root}/bin/node"
agent_dir = "{root}/unrelated/pi"

[claude_code]
account = "ordinary"
executable = "{root}/bin/claude"

{profiles}
"#,
                xdg = xdg.display(),
                hub = fleet.hub_url,
                ca = fleet.ca_cert.display(),
                token = fleet.token_file.display(),
                machine = fleet.machine_id,
                installation = fleet.installation_id,
                generation = fleet.restore_generation,
                data = fleet.data_dir.display(),
                secret_base = fleet.secrets.base_dir.as_ref().unwrap().display(),
                root = p.display(),
            ),
        )
        .unwrap();

        let child = Command::new(env!("CARGO_BIN_EXE_canterlot-worker"))
            .args(["run", "--config"])
            .arg(config_path)
            .env_clear()
            .env("PATH", p.join("bin"))
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", xdg)
            .env("XDG_DATA_HOME", p.join("unrelated/data"))
            .env("XDG_STATE_HOME", p.join("unrelated/state"))
            .env("XDG_CACHE_HOME", p.join("unrelated/cache"))
            .env("XDG_RUNTIME_DIR", self.runtime.path())
            .env("TMPDIR", p.join("unrelated/tmp"))
            .env("PI_CODING_AGENT_DIR", p.join("unrelated/pi"))
            .env("OPENCODE_CONFIG_DIR", p.join("unrelated/config/opencode"))
            .env("OPENCODE_API_KEY", "fixture-inherited-opencode")
            .env("OPENCODE_GO_API_KEY", "fixture-inherited-go")
            .env("OPENAI_API_KEY", "fixture-inherited-other")
            .env("CANTERLOT_TEST_INHERITED", "fixture-inherited-custom")
            .env(
                "RUST_LOG",
                "info,canterlot_worker::session::go_catalog=debug",
            )
            .current_dir(p.join("project"))
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("start isolated worker");
        Worker { hub, child, seeded }
    }
}

pub struct Worker {
    hub: ProtocolHub,
    child: Child,
    pub seeded: [ManagedSource; 2],
}

impl Worker {
    pub async fn receive<T>(
        &mut self,
        what: &str,
        mut choose: impl FnMut(Observed) -> Option<T>,
    ) -> T {
        timeout(DEADLINE, async {
            loop {
                tokio::select! {
                    status = self.child.wait() => panic!("worker exited awaiting {what}: {status:?}"),
                    event = self.hub.events.recv() => {
                        if let Some(value) = choose(event.expect("worker control receiver")) {
                            return value;
                        }
                    }
                }
            }
        }).await.unwrap_or_else(|_| panic!("worker did not send {what}"))
    }

    pub async fn hello(&mut self) -> Hello {
        self.receive("control Hello", |event| match event {
            Observed::Hello(hello, _) if hello.stream_kind == StreamKind::Control as i32 => {
                Some(hello)
            }
            _ => None,
        })
        .await
    }

    pub async fn accept(&self, hello: &Hello, native: bool) {
        let mut capabilities = [
            "pilot_v1",
            "exec_v1",
            CAPABILITY_GO_DECLARATIONS_V1,
            CAPABILITY_GO_USAGE_POLL_V1,
        ]
        .map(str::to_owned)
        .into_iter()
        .filter(|cap| hello.optional_capabilities.contains(cap))
        .collect::<Vec<_>>();
        // Ответ скриптового хаба проверяет реакцию на Accepted отдельно от предложения в Hello.
        if native {
            capabilities.push(CAPABILITY_NATIVE_CATALOG.to_owned());
        }
        self.send(control_down::Msg::HelloReply(HelloReply {
            result: Some(hello_reply::Result::Accepted(Accepted {
                capabilities,
                restore_generation: hello.restore_generation.clone(),
                ..Default::default()
            })),
        }))
        .await;
    }

    async fn send(&self, msg: control_down::Msg) {
        self.hub.send(ControlDown { msg: Some(msg) }).await;
    }

    pub async fn report(&mut self, matches: impl Fn(&MachineReport) -> bool) -> MachineReport {
        self.receive("matching MachineReport", |event| match event {
            Observed::Control(up) => match up.msg {
                Some(control_up::Msg::MachineReport(report)) if matches(&report) => Some(report),
                _ => None,
            },
            _ => None,
        })
        .await
    }

    pub async fn legacy_poll(&mut self) {
        self.send(control_down::Msg::PollLimits(PollLimits {
            provider: "claude".into(),
            account: "ordinary".into(),
            owner_refresh: true,
        }))
        .await;
        let used = self
            .receive("unrelated Claude limit observation", |event| match event {
                Observed::Control(up) => match up.msg {
                    Some(control_up::Msg::LimitsReport(report)) => report
                        .observations
                        .into_iter()
                        .find(|row| row.provider == "claude" && row.account == "ordinary")
                        .map(|row| row.used_permille),
                    _ => None,
                },
                _ => None,
            })
            .await;
        assert_eq!(used, 600);
    }

    pub async fn disconnect(&self) {
        self.hub
            .fail(tonic::Status::unavailable("synthetic old peer reconnect"))
            .await;
    }

    pub async fn stop(&mut self) {
        let pid =
            Pid::from_raw(i32::try_from(self.child.id().expect("worker pid")).unwrap()).unwrap();
        kill_process(pid, Signal::TERM).expect("signal the fixture worker");
        let status = timeout(DEADLINE, self.child.wait())
            .await
            .expect("worker shutdown")
            .unwrap();
        assert!(status.success(), "worker exit: {status}");
    }
}
