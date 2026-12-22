use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use canterlot_proto::{
    release::ReleaseGates,
    worker::v1::{
        ControlDown, GoDeclarations, GoLegacySuppression, GoUsagePoll, Hello, LimitObservation,
        LimitWindow, PollLimits, StreamKind, control_down, control_up,
    },
};
use canterlot_worker::{
    config::{ClaudeCodeConfig, OpenCodeConfig},
    go_profiles::{GoProfiles, PublicProfile},
    machine::{
        go_catalog::{GoCatalogProber, GoCatalogSchedule},
        limits::LimitsSource,
    },
    session::{SessionState, Worker, WorkerError},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinHandle,
    time::timeout,
};

use crate::support::{Behavior, Observed, ProtocolHub};

pub const LEGACY: &str = "alpha";
const LIMIT: Duration = Duration::from_secs(10);

struct LoopbackSource(SocketAddr);

#[async_trait]
impl LimitsSource for LoopbackSource {
    async fn poll(&self, provider: &str) -> Vec<LimitObservation> {
        let mut connection = TcpStream::connect(self.0)
            .await
            .expect("connect fixture provider");
        connection.write_all(provider.as_bytes()).await.unwrap();
        connection.write_all(b"\n").await.unwrap();
        let used_permille = connection
            .read_u32()
            .await
            .expect("read fixture provider reply");
        vec![LimitObservation {
            provider: provider.to_owned(),
            window: LimitWindow::Weekly as i32,
            used_permille,
            ..Default::default()
        }]
    }
}

pub struct ProviderCall {
    pub provider: String,
    stream: TcpStream,
}

impl ProviderCall {
    pub async fn reply(mut self, percent: u32) {
        self.stream.write_u32(percent * 10).await.unwrap();
    }
}

pub struct Fixture {
    pub hub: ProtocolHub,
    pub profiles: GoProfiles,
    provider: TcpListener,
    status: watch::Receiver<Option<bool>>,
    state: watch::Receiver<SessionState>,
    stop: watch::Sender<bool>,
    join: JoinHandle<Result<(), WorkerError>>,
}

impl Fixture {
    pub async fn start(
        seed: impl FnOnce(&GoProfiles),
        prober: Option<Arc<dyn GoCatalogProber>>,
    ) -> Self {
        let (hub, store) = ProtocolHub::start(Behavior {
            capabilities: [
                "pilot_v1",
                "go_usage_poll_v1",
                "go_legacy_suppression_v1",
                "go_declarations_v1",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            ..Default::default()
        })
        .await;
        let mut config = hub.config.clone();
        config.timers.handshake = LIMIT;
        config.timers.heartbeat = Duration::from_millis(250);
        config.timers.heartbeat_ack = Duration::from_secs(3);
        config.opencode = Some(OpenCodeConfig {
            executable: PathBuf::from("/bin/false"),
            account: LEGACY.into(),
            ..Default::default()
        });
        config.claude_code = Some(ClaudeCodeConfig {
            executable: PathBuf::from("/bin/false"),
            account: LEGACY.into(),
            ..Default::default()
        });
        let profiles = GoProfiles::new(config.data_dir.clone());
        seed(&profiles);
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (status_tx, status) = watch::channel(None);
        let runtime_dir = config.data_dir.join("runtime");
        let release = if prober.is_some() {
            ReleaseGates::tests_with_go_declarations_and_usage_poll()
        } else {
            ReleaseGates::tests_with_go_usage_poll()
        };
        let mut worker = Worker::new(config, store)
            .with_runtime_dir(runtime_dir)
            .with_release_gates(release)
            .with_legacy_go_status_watch(status_tx)
            .with_limits_source(Arc::new(LoopbackSource(provider.local_addr().unwrap())));
        if let Some(prober) = prober {
            worker = worker
                .with_go_catalog_prober(prober)
                .with_go_catalog_schedule(GoCatalogSchedule {
                    watch_interval: Duration::from_secs(60),
                    refresh_interval: Duration::from_secs(900),
                    retry_delays: vec![Duration::from_secs(900)],
                    probe_timeout: LIMIT,
                    max_concurrency: 3,
                });
        }
        let state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        let mut fixture = Self {
            hub,
            profiles,
            provider,
            status,
            state,
            stop,
            join,
        };
        fixture.wait_live().await;
        fixture
    }

    async fn wait_live(&mut self) {
        let _ = timeout(
            LIMIT,
            self.state.wait_for(|state| *state == SessionState::Live),
        )
        .await
        .expect("worker became live")
        .expect("worker state channel");
    }

    pub async fn hello(&mut self) -> Hello {
        let hello = timeout(LIMIT, async {
            loop {
                if let Observed::Hello(hello, _) = self.hub.event().await
                    && hello.stream_kind == StreamKind::Control as i32
                {
                    assert!(
                        hello
                            .optional_capabilities
                            .iter()
                            .any(|cap| cap == "go_usage_poll_v1")
                    );
                    return hello;
                }
            }
        })
        .await
        .expect("worker control hello");
        timeout(LIMIT, async {
            loop {
                if let control_up::Msg::GoLegacyAccount(account) = self.control().await {
                    assert_eq!(account.account, LEGACY);
                    return hello;
                }
            }
        })
        .await
        .expect("legacy address on the negotiated control stream")
    }

    pub async fn send(&self, message: control_down::Msg) {
        self.hub.send(ControlDown { msg: Some(message) }).await;
    }

    pub async fn poll_legacy(&self, provider: &str) {
        self.send(control_down::Msg::PollLimits(PollLimits {
            provider: provider.into(),
            account: LEGACY.into(),
            owner_refresh: true,
        }))
        .await;
    }

    pub async fn legacy_status(&mut self, suppressed: bool) {
        let _ = self.status.borrow_and_update();
        self.send(control_down::Msg::GoLegacySuppression(
            GoLegacySuppression {
                account: LEGACY.into(),
                suppressed,
            },
        ))
        .await;
        timeout(LIMIT, self.status.changed())
            .await
            .expect("worker applied legacy status")
            .expect("worker status channel");
        assert_eq!(*self.status.borrow_and_update(), Some(suppressed));
    }

    pub async fn provider_call(&self) -> ProviderCall {
        timeout(LIMIT, async {
            let (stream, peer) = self.provider.accept().await.unwrap();
            assert!(peer.ip().is_loopback());
            let mut reader = BufReader::new(stream);
            let mut provider = String::new();
            reader.read_line(&mut provider).await.unwrap();
            assert!(provider.ends_with('\n'));
            provider.pop();
            ProviderCall {
                provider,
                stream: reader.into_inner(),
            }
        })
        .await
        .expect("fixture provider received a call")
    }

    pub async fn control(&mut self) -> control_up::Msg {
        timeout(LIMIT, async {
            loop {
                if let Observed::Control(message) = self.hub.event().await
                    && let Some(message) = message.msg
                {
                    return message;
                }
            }
        })
        .await
        .expect("worker control message")
    }

    pub async fn legacy_reading(&mut self, provider: &str) -> LimitObservation {
        timeout(LIMIT, async {
            loop {
                if let control_up::Msg::LimitsReport(report) = self.control().await
                    && let Some(reading) = report
                        .observations
                        .into_iter()
                        .find(|row| row.provider == provider)
                {
                    assert_eq!(reading.account, LEGACY);
                    return reading;
                }
            }
        })
        .await
        .expect("legacy reading reaches the control stream")
    }

    pub async fn complete_legacy_poll(&mut self, provider: &str, percent: u32) {
        self.poll_legacy(provider).await;
        let call = self.provider_call().await;
        assert_eq!(call.provider, provider);
        eprintln!("loopback provider received {provider}, replying with {percent}%");
        call.reply(percent).await;
        assert_eq!(
            self.legacy_reading(provider).await.used_permille,
            percent * 10
        );
    }

    pub async fn declarations(
        &mut self,
        matches: impl Fn(&GoDeclarations) -> bool,
    ) -> GoDeclarations {
        timeout(LIMIT, async {
            loop {
                if let control_up::Msg::MachineReport(report) = self.control().await
                    && let Some(declarations) = report.go_declarations
                    && matches(&declarations)
                {
                    return declarations;
                }
            }
        })
        .await
        .expect("worker reports completed profile catalog probes")
    }

    pub async fn disconnect(&self) {
        self.hub
            .fail(tonic::Status::unavailable("synthetic reconnect"))
            .await;
    }

    pub async fn stop(self) {
        self.stop.send_replace(true);
        timeout(LIMIT, self.join)
            .await
            .expect("worker stopped")
            .expect("worker task did not panic")
            .expect("worker shut down cleanly");
    }
}

pub fn create_profile(profiles: &GoProfiles, account: &str, harnesses: &[&str]) -> PublicProfile {
    let harnesses: Vec<_> = harnesses.iter().map(|name| (*name).to_owned()).collect();
    profiles
        .create(
            account,
            &harnesses,
            true,
            true,
            format!("synthetic-fixture-key-for-{account}").as_bytes(),
        )
        .expect("create synthetic profile")
}

pub fn poll_request(profile: &PublicProfile, hello: &Hello, attempt: u64) -> GoUsagePoll {
    GoUsagePoll {
        account: profile.account.clone(),
        profile_id: profile.profile_id.clone(),
        binding_revision: profile.binding_revision.clone(),
        attempt,
        restore_generation: hello.restore_generation.clone(),
        connection_id: hello.connection_id.clone(),
    }
}
