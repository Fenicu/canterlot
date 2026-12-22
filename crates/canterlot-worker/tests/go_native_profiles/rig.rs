use std::{
    fs, mem::MaybeUninit, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration,
};

use canterlot_proto::{
    go_declarations::CAPABILITY_GO_DECLARATIONS_V1,
    worker::v1::{
        Command as WorkerCommand, ControlDown, GoDeclarations, GoExecutionBinding, GoPricing,
        GoSourceDeclaration, GoStart, GoUsagePoll, GoUsagePollFailureCode, Hello, LimitObservation,
        NamedGoCommandOutcomeKind, PollLimits, StartExecution, StreamKind, command, control_down,
        control_up, record_body,
    },
};
use canterlot_worker::{
    config,
    go_profiles::{GoProfiles, PublicProfile},
    session::{CAPABILITY_GO_EXECUTION_V1, CAPABILITY_GO_USAGE_POLL_V1},
};
use rustix::{
    fd::OwnedFd,
    fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags},
    io::Errno,
    process::{Pid, Signal, kill_process},
};
use serde_json::Value;
use tempfile::TempDir;
use tokio::{
    process::{Child, Command},
    time::timeout,
};
use uuid::Uuid;

use crate::support::{Behavior, Observed, ProtocolHub};

const DEADLINE: Duration = Duration::from_secs(20);

#[derive(Clone, Copy)]
pub struct NativeProfile {
    pub account: &'static str,
    pub harness: &'static str,
    pub revision: &'static str,
}

pub const MAIN: NativeProfile = NativeProfile {
    account: "main",
    harness: "opencode",
    revision: "00000000-0000-0000-0000-000000000011",
};
pub const SECONDARY: NativeProfile = NativeProfile {
    account: "secondary",
    harness: "pi",
    revision: "00000000-0000-0000-0000-000000000012",
};

pub struct ManagedSource {
    pub profile: PublicProfile,
    key_path: std::path::PathBuf,
    key_events: OwnedFd,
}

impl ManagedSource {
    fn new(profiles: &GoProfiles, spec: NativeProfile) -> Self {
        let marker = format!("fixture-usage-marker-{}", spec.account);
        let profile = profiles
            .create(
                spec.account,
                &[spec.harness.to_owned()],
                true,
                true,
                marker.as_bytes(),
            )
            .unwrap();
        let key_path = profiles
            .acquire(spec.account)
            .unwrap()
            .key_file()
            .to_owned();
        let key_events = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
        // CLOSE_NOWRITE разделяет последовательные открытия одного файла в очереди.
        inotify::add_watch(
            &key_events,
            &key_path,
            WatchFlags::OPEN | WatchFlags::CLOSE_NOWRITE,
        )
        .expect("watch synthetic key before worker startup");
        let source = Self {
            profile,
            key_path,
            key_events,
        };
        // Проверяем наблюдатель на синтетическом файле до запуска воркера.
        drop(fs::File::open(&source.key_path).unwrap());
        assert_eq!(source.opens(), 1, "key watch must see the fixture open");
        source
    }

    pub fn opens(&self) -> usize {
        let mut buffer = [MaybeUninit::uninit(); 1024];
        let mut events = inotify::Reader::new(&self.key_events, &mut buffer);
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

    pub fn make_overpermissive(&self) {
        fs::set_permissions(&self.key_path, fs::Permissions::from_mode(0o644)).unwrap();
    }
}

pub fn managed_sources(data_dir: &Path) -> [ManagedSource; 2] {
    let profiles = GoProfiles::new(data_dir);
    [MAIN, SECONDARY].map(|spec| ManagedSource::new(&profiles, spec))
}

pub struct Rig {
    root: TempDir,
}

impl Rig {
    pub fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for dir in [
            "bin",
            "project",
            "unrelated",
            "unrelated/pi",
            "unrelated/config",
            "unrelated/config/opencode",
            "runtime",
            "pi-package",
            MAIN.account,
            SECONDARY.account,
        ] {
            let path = root.path().join(dir);
            fs::create_dir(&path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        for (dir, marker) in [
            (MAIN.account, "fixture-main-login"),
            (SECONDARY.account, "fixture-secondary-login"),
            ("unrelated", "fixture-unrelated-login"),
            ("unrelated/pi", "fixture-unrelated-pi-login"),
            (
                "unrelated/config/opencode",
                "fixture-unrelated-opencode-login",
            ),
        ] {
            fs::write(root.path().join(dir).join("fixture-login"), marker).unwrap();
        }
        fs::write(
            root.path().join("pi-package/package.json"),
            r#"{"version":"1.10.0"}"#,
        )
        .unwrap();
        for cli in ["codexbar", "opencode", "pi", "claude", "node"] {
            let path = root.path().join("bin").join(cli);
            fs::write(&path, include_bytes!("cli.py")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        // CodexBar запускается через nice. Остальные программы в PATH принадлежат стенду.
        std::os::unix::fs::symlink("/usr/bin/nice", root.path().join("bin/nice")).unwrap();
        Self { root }
    }

    pub fn root_marker(&self) -> &str {
        self.root.path().to_str().unwrap()
    }

    pub fn remove_login(&self, spec: NativeProfile) {
        fs::remove_file(self.root.path().join(spec.account).join("fixture-login")).unwrap();
    }

    pub fn profiles(&self) -> String {
        let root = self.root_marker();
        let main_revision = MAIN.revision;
        let secondary_revision = SECONDARY.revision;
        format!(
            r#"
[go_profiles.main]
opencode_home = "{root}/main"
revision = "{main_revision}"
usage_source = "main"

[go_profiles.secondary]
pi_home = "{root}/secondary"
revision = "{secondary_revision}"
usage_source = "secondary"
"#
        )
    }

    pub async fn start<T>(&self, profiles: &str, seed: impl FnOnce(&Path) -> T) -> Worker<T> {
        canterlot_worker::tls::install_crypto_provider();
        let (hub, store) = ProtocolHub::start(Behavior {
            capabilities: [
                "pilot_v1",
                "exec_v1",
                CAPABILITY_GO_DECLARATIONS_V1,
                CAPABILITY_GO_USAGE_POLL_V1,
                CAPABILITY_GO_EXECUTION_V1,
            ]
            .map(str::to_owned)
            .into(),
            ..Default::default()
        })
        .await;
        drop(store);
        let fleet = &hub.config;
        let seeded = seed(&fleet.data_dir);
        let root = self.root.path();
        let location = root.display();
        let config_path = root.join("worker.toml");
        fs::write(
            &config_path,
            format!(
                r#"
hub_url = "{hub_url}"
ca_cert = "{ca}"
token_file = "{token_file}"
machine_id = "{machine}"
installation_id = "{installation}"
restore_generation = "{generation}"
data_dir = "{data}"

[secrets]
base_dir = "{secret_base}"

[execution]
allowed_workdir_roots = ["{location}/project"]

[machine]
codexbar_path = "{location}/bin/codexbar"

[opencode]
account = "legacy"
executable = "{location}/bin/opencode"
owner_config = "{location}/unrelated/config/opencode"

[pi]
executable = "{location}/bin/pi"
package_dir = "{location}/pi-package"
node = "{location}/bin/node"
agent_dir = "{location}/unrelated/pi"

[claude_code]
account = "ordinary"
executable = "{location}/bin/claude"

{profiles}
"#,
                hub_url = fleet.hub_url,
                ca = fleet.ca_cert.display(),
                token_file = fleet.token_file.display(),
                machine = fleet.machine_id,
                installation = fleet.installation_id,
                generation = fleet.restore_generation,
                data = fleet.data_dir.display(),
                secret_base = fleet.secrets.base_dir.as_ref().unwrap().display(),
            ),
        )
        .unwrap();
        config::load(&config_path).unwrap_or_else(|error| {
            let input = if profiles.is_empty() {
                "legacy fixture"
            } else {
                "static native profile and usage-only source fixture"
            };
            panic!("config::load rejected {input} before worker startup: {error}");
        });

        let child = Command::new(env!("CARGO_BIN_EXE_canterlot-worker"))
            .args(["run", "--config"])
            .arg(config_path)
            .env_clear()
            .env("PATH", root.join("bin"))
            .env("HOME", root.join("unrelated"))
            .env("XDG_CONFIG_HOME", root.join("unrelated/config"))
            .env("XDG_DATA_HOME", root.join("unrelated/data"))
            .env("XDG_STATE_HOME", root.join("unrelated/state"))
            .env("XDG_CACHE_HOME", root.join("unrelated/cache"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("PI_CODING_AGENT_DIR", root.join("unrelated/pi"))
            .env(
                "OPENCODE_CONFIG_DIR",
                root.join("unrelated/config/opencode"),
            )
            .env("OPENCODE_API_KEY", "fixture-unrelated-environment-marker")
            .env("TMPDIR", "/tmp")
            .env("CANTERLOT_TEST_INHERITED", "synthetic")
            .current_dir(root.join("project"))
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("start isolated worker");

        let mut worker = Worker {
            hub,
            child,
            hello: Hello::default(),
            attempt: 0,
            workdir: root.join("project").to_str().unwrap().to_owned(),
            seeded,
        };
        worker.hello = worker
            .receive(
                "worker control hello after config acceptance",
                |event| match event {
                    Observed::Hello(hello, _)
                        if hello.stream_kind == StreamKind::Control as i32 =>
                    {
                        Some(hello)
                    }
                    _ => None,
                },
            )
            .await;
        worker
    }

    pub fn log(&self, name: &str) -> Vec<Value> {
        let path = self.root.path().join("bin").join(format!("{name}.jsonl"));
        match fs::read_to_string(path) {
            Ok(text) => text
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => panic!("read {name} receiver log: {err}"),
        }
    }

    pub fn assert_no_profile_cli(&self) {
        let project = self.root.path().join("project");
        for call in self.log("harness") {
            if !matches!(call["cli"].as_str(), Some("opencode" | "pi" | "node")) {
                continue;
            }
            let args = call["argv"].as_array().unwrap();
            let cwd = Path::new(call["cwd"].as_str().unwrap());
            let project_launch =
                cwd.starts_with(&project) && !args.iter().any(|arg| arg == "--version");
            // Обычное обнаружение OpenCode тоже использует `serve --stdio`.
            assert!(
                !cwd.components().any(|part| part
                    .as_os_str()
                    .to_string_lossy()
                    .starts_with("go-catalog-"))
                    && !project_launch
                    && !args.iter().any(|arg| matches!(
                        arg.as_str(),
                        Some("run" | "prompt" | "import" | "--model" | "experimental.usage.limits")
                    ))
                    && !call["env"]
                        .as_object()
                        .unwrap()
                        .values()
                        .filter_map(Value::as_str)
                        .map(Path::new)
                        .any(|path| [MAIN, SECONDARY]
                            .iter()
                            .any(|spec| path.starts_with(self.root.path().join(spec.account)))),
                "unexpected profile CLI invocation: {call}"
            );
        }
    }
}

pub fn source<'a>(declarations: &'a GoDeclarations, account: &str) -> &'a GoSourceDeclaration {
    declarations
        .sources
        .iter()
        .find(|row| row.account == account)
        .unwrap_or_else(|| panic!("v1 usage source {account} missing from {declarations:?}"))
}

pub struct Worker<T> {
    hub: ProtocolHub,
    child: Child,
    hello: Hello,
    attempt: u64,
    workdir: String,
    pub seeded: T,
}

impl<T> Worker<T> {
    async fn receive<U>(&mut self, what: &str, mut choose: impl FnMut(Observed) -> Option<U>) -> U {
        timeout(DEADLINE, async {
            loop {
                tokio::select! {
                    status = self.child.wait() => panic!("worker exited waiting for {what}: {status:?}"),
                    event = self.hub.events.recv() => {
                        if let Some(value) = choose(event.expect("worker control receiver")) {
                            return value;
                        }
                    }
                }
            }
        }).await.unwrap_or_else(|_| panic!("worker did not send {what}"))
    }

    async fn control<U>(
        &mut self,
        what: &str,
        mut choose: impl FnMut(control_up::Msg) -> Option<U>,
    ) -> U {
        self.receive(what, |event| match event {
            Observed::Control(up) => up.msg.and_then(&mut choose),
            _ => None,
        })
        .await
    }

    async fn send(&self, msg: control_down::Msg) {
        self.hub.send(ControlDown { msg: Some(msg) }).await;
    }

    pub async fn initial_declarations(&mut self) -> GoDeclarations {
        self.control("initial machine report", |msg| match msg {
            control_up::Msg::MachineReport(report) => Some(report.go_declarations),
            _ => None,
        })
        .await
        .expect("negotiated v1 declaration snapshot")
    }

    pub async fn legacy_poll(&mut self, provider: &str, account: &str) -> LimitObservation {
        self.send(control_down::Msg::PollLimits(PollLimits {
            provider: provider.into(),
            account: account.into(),
            owner_refresh: true,
        }))
        .await;
        self.control(provider, |msg| match msg {
            control_up::Msg::LimitsReport(report) => report
                .observations
                .into_iter()
                .find(|row| row.provider == provider && row.account == account),
            _ => None,
        })
        .await
    }

    pub async fn expect_poll_failure(
        &mut self,
        account: &str,
        (profile_id, revision): (&str, &str),
        expected: GoUsagePollFailureCode,
    ) {
        self.attempt += 1;
        let request = GoUsagePoll {
            account: account.into(),
            profile_id: profile_id.into(),
            binding_revision: revision.into(),
            attempt: self.attempt,
            restore_generation: self.hello.restore_generation.clone(),
            connection_id: self.hello.connection_id.clone(),
        };
        self.send(control_down::Msg::GoUsagePoll(request.clone()))
            .await;
        let reply = self
            .control(account, |msg| match msg {
                control_up::Msg::GoUsagePollResult(result) if result.attempt == request.attempt => {
                    Some(result)
                }
                _ => None,
            })
            .await;
        assert_eq!(
            (
                &reply.account,
                &reply.profile_id,
                &reply.binding_revision,
                &reply.restore_generation,
                &reply.connection_id
            ),
            (
                &request.account,
                &request.profile_id,
                &request.binding_revision,
                &request.restore_generation,
                &request.connection_id
            )
        );
        assert!(
            reply.success.is_none(),
            "unexpected quota success: {reply:?}"
        );
        assert_eq!(
            reply
                .failure
                .expect("correlated local poll rejection")
                .code(),
            expected
        );
        println!(
            "{account}: attempt {} reached {expected:?}",
            request.attempt
        );
    }

    pub async fn reject_v1_start(&mut self, source: &PublicProfile, harness: &str) {
        let id = Uuid::now_v7().to_string();
        let model = format!("opencode-go/{}-fixture", source.account);
        self.send(control_down::Msg::Command(WorkerCommand {
            command_id: id.clone(),
            dispatch_attempt: 1,
            execution_id: Uuid::now_v7().to_string(),
            execution_generation: 1,
            kind: Some(command::Kind::GoStart(GoStart {
                binding: Some(GoExecutionBinding {
                    account: source.account.clone(),
                    profile_id: source.profile_id.clone(),
                    binding_revision: source.binding_revision.clone(),
                    harness: harness.into(),
                    model: model.clone(),
                    pricing: GoPricing::Paid as i32,
                }),
                start: Some(StartExecution {
                    conversation_id: Uuid::now_v7().to_string(),
                    harness: harness.into(),
                    workdir: self.workdir.clone(),
                    model,
                    ..Default::default()
                }),
            })),
        }))
        .await;
        let hello = self.hello.clone();
        let reason = self
            .control("v1 launch rejection", |msg| match msg {
                control_up::Msg::NamedGoCommandOutcome(row) if row.command_id == id => {
                    assert_eq!(row.dispatch_attempt, 1);
                    assert_eq!(row.restore_generation, hello.restore_generation);
                    assert_eq!(row.connection_id, hello.connection_id);
                    assert_eq!(
                        row.kind,
                        NamedGoCommandOutcomeKind::Rejected as i32,
                        "v1 start was not rejected: {row:?}"
                    );
                    Some(row.reason)
                }
                control_up::Msg::CjRecords(batch) => {
                    batch
                        .records
                        .into_iter()
                        .find_map(|record| match record.body?.body? {
                            record_body::Body::CommandRejected(row) if row.command_id == id => {
                                assert_eq!(row.dispatch_attempt, 1);
                                Some(row.reason)
                            }
                            _ => None,
                        })
                }
                _ => None,
            })
            .await;
        assert!(!reason.is_empty());
        println!("{harness}/{}: v1 start rejected ({reason})", source.account);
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
