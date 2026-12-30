use std::{fs, net::SocketAddr, path::PathBuf, process::Stdio, time::Duration};

use canterlot_hub::{
    installation::Installation,
    testkit::{self, Seed, TestClient, tls::TestPki},
};
use canterlot_proto::worker::v1::{
    ControlDown, ControlUp, Hello, HelloReply, StreamKind, control_down, control_up, hello_reply,
    worker_control_client::WorkerControlClient,
};
use sqlx::{ConnectOptions as _, PgPool};
use tokio::{
    io::{AsyncBufReadExt as _, BufReader},
    process::{Child, Command},
    sync::mpsc,
    time::timeout,
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Certificate, ClientTlsConfig, Endpoint};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(30);

pub(super) struct HubProfile {
    root: tempfile::TempDir,
    config: PathBuf,
    grpc: SocketAddr,
    http: SocketAddr,
    pki: TestPki,
    installation: Installation,
}

pub(super) struct RunningHub {
    process: Child,
    log: tokio::task::JoinHandle<()>,
}

impl HubProfile {
    pub async fn new(pool: &PgPool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let http = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let grpc = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let http_addr = http.local_addr().unwrap();
        let grpc_addr = grpc.local_addr().unwrap();
        let installation: Installation =
            sqlx::query_as("select installation_id,restore_generation,owner_id from installation")
                .fetch_one(pool)
                .await
                .unwrap();
        let pki = testkit::tls::test_pki();
        fs::write(root.path().join("cert.pem"), &pki.server_cert_pem).unwrap();
        fs::write(root.path().join("key.pem"), &pki.server_key_pem).unwrap();
        fs::write(
            root.path().join("database-url"),
            pool.connect_options().to_url_lossy().as_str(),
        )
        .unwrap();
        fs::write(
            root.path().join("installation.toml"),
            format!(
                "installation_id = \"{}\"\nrestore_generation = \"{}\"\nrestore_in_progress = false\n",
                installation.installation_id, installation.restore_generation,
            ),
        )
        .unwrap();
        let config = root.path().join("hub.toml");
        fs::write(
            &config,
            format!(
                r#"database_url_file = "database-url"
grpc_listen = "{grpc_addr}"
tls_cert = "cert.pem"
tls_key = "key.pem"
manifest = "installation.toml"

[http]
listen = "{http_addr}"
trusted_proxies = ["127.0.0.1/32"]
owner_login = "{login}"
allowed_origins = ["{origin}"]

[provider_status]
enabled = false

[updates]
check = false

[deployment]
started_file = "started"
"#,
                login = testkit::TEST_OWNER_LOGIN,
                origin = testkit::TEST_ORIGIN,
            ),
        )
        .unwrap();
        testkit::seed_test_session(pool, installation.owner_id).await;
        Self {
            root,
            config,
            grpc: grpc_addr,
            http: http_addr,
            pki,
            installation,
        }
    }

    pub async fn start(&self) -> RunningHub {
        let mut process = Command::new(env!("CARGO_BIN_EXE_canterlot-hub"))
            .args(["serve", "--config"])
            .arg(&self.config)
            .current_dir(self.root.path())
            .env_clear()
            .env("HOME", self.root.path())
            .env("TMPDIR", "/tmp")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(process.stderr.take().unwrap()).lines();
        timeout(WAIT, async {
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.contains("start_recorded") {
                    return;
                }
            }
            panic!(
                "test hub exited before announcing listeners: {:?}",
                process.wait().await
            );
        })
        .await
        .expect("test hub failed to announce its listeners");
        let log = tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        RunningHub { process, log }
    }

    pub async fn client(&self) -> TestClient {
        TestClient::over_socket(self.http).await.as_owner()
    }

    pub async fn connect_pilot(
        &self,
        seed: &Seed,
        journal: Uuid,
    ) -> (mpsc::Sender<ControlUp>, tonic::Streaming<ControlDown>) {
        timeout(WAIT, async {
            let channel = Endpoint::from_shared(format!("https://{}", self.grpc))
                .unwrap()
                .tls_config(
                    ClientTlsConfig::new()
                        .ca_certificate(Certificate::from_pem(&self.pki.ca_pem))
                        .domain_name("localhost"),
                )
                .unwrap()
                .connect()
                .await
                .unwrap();
            let (tx, rx) = mpsc::channel(16);
            tx.send(ControlUp {
                msg: Some(control_up::Msg::Hello(Hello {
                    installation_id: self.installation.installation_id.to_string(),
                    restore_generation: self.installation.restore_generation.to_string(),
                    machine_id: seed.machine_id.to_string(),
                    connection_id: Uuid::now_v7().to_string(),
                    boot_id: Uuid::now_v7().to_string(),
                    cj_journal_id: journal.to_string(),
                    protocol_version: 1,
                    stream_kind: StreamKind::Control as i32,
                    optional_capabilities: vec![
                        "pilot_v1".into(),
                        canterlot_proto::diagnostics::CAPABILITY.into(),
                    ],
                    ..Default::default()
                })),
            })
            .await
            .unwrap();
            let mut request = tonic::Request::new(ReceiverStream::new(rx));
            request.metadata_mut().insert(
                "authorization",
                format!("Bearer {}", seed.machine_id).parse().unwrap(),
            );
            let mut client = WorkerControlClient::new(channel);
            let mut down = client.control(request).await.unwrap().into_inner();
            let received = down.message().await.unwrap().unwrap();
            let Some(control_down::Msg::HelloReply(HelloReply {
                result: Some(hello_reply::Result::Accepted(hello)),
            })) = received.msg
            else {
                panic!("test hub did not accept the synthetic peer");
            };
            assert_eq!(
                hello.capabilities,
                ["pilot_v1", canterlot_proto::diagnostics::CAPABILITY]
            );
            (tx, down)
        })
        .await
        .expect("test hub Control handshake timed out")
    }
}

impl RunningHub {
    pub async fn stop(mut self) {
        self.process.start_kill().unwrap();
        let status = timeout(WAIT, self.process.wait()).await.unwrap().unwrap();
        assert!(!status.success());
        self.log.await.unwrap();
    }
}
