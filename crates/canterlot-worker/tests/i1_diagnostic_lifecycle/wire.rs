use std::{
    fs,
    future::Future,
    os::unix::fs::PermissionsExt as _,
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use canterlot_hub::testkit::tls::test_pki;
use canterlot_proto::worker::v1::{
    Accepted, AgentCallRequest, AgentCallResponse, AttachmentChunk, CancelInput, Command,
    ControlDown, ControlUp, DataDown, DataUp, DiagnosticBatch, FetchAttachmentRequest,
    HeartbeatAck, Hello, HelloReply, JournalCommitted, JournalRangeAck, MediaChunk, MediaStored,
    command, control_down, control_up, data_down, data_up, hello_reply, record_body,
    worker_control_server::{WorkerControl, WorkerControlServer},
    worker_data_server::{WorkerData, WorkerDataServer},
};
use canterlot_worker::store::WorkerStore;
use tokio::{net::UnixListener, process::Child, sync::mpsc, time::timeout};
use tokio_stream::wrappers::{ReceiverStream, UnixListenerStream};
use tonic::{
    Request, Response, Status, Streaming,
    transport::{Identity, Server, ServerTlsConfig},
};
use uuid::Uuid;

pub(super) type Downlink = mpsc::Sender<Result<ControlDown, Status>>;

pub(super) enum Observed {
    Hello(Box<Hello>, Downlink),
    Batch(DiagnosticBatch),
    CommandStored(String, u64),
    Closed,
}

#[derive(Clone)]
struct Peer {
    generation: Uuid,
    negotiate: bool,
    observed: mpsc::Sender<Observed>,
    cj_committed: Arc<AtomicU64>,
}

impl Peer {
    fn hello(&self, hello: &Hello, control: bool) -> HelloReply {
        assert_eq!(hello.restore_generation, self.generation.to_string());
        HelloReply {
            result: Some(hello_reply::Result::Accepted(Accepted {
                restore_generation: self.generation.to_string(),
                capabilities: if self.negotiate
                    && control
                    && hello
                        .optional_capabilities
                        .iter()
                        .any(|c| c == canterlot_proto::diagnostics::CAPABILITY)
                {
                    vec![canterlot_proto::diagnostics::CAPABILITY.into()]
                } else {
                    vec![]
                },
                committed: vec![JournalCommitted {
                    journal_id: hello.cj_journal_id.clone(),
                    committed_seq: self.cj_committed.load(Ordering::Relaxed),
                }],
                ..Default::default()
            })),
        }
    }
}

#[tonic::async_trait]
impl WorkerControl for Peer {
    type ControlStream = ReceiverStream<Result<ControlDown, Status>>;

    async fn control(
        &self,
        request: Request<Streaming<ControlUp>>,
    ) -> Result<Response<Self::ControlStream>, Status> {
        let mut input = request.into_inner();
        let Some(control_up::Msg::Hello(hello)) =
            input.message().await?.and_then(|frame| frame.msg)
        else {
            return Err(Status::invalid_argument("missing_hello"));
        };
        let (out, stream) = mpsc::channel(16);
        let reply = self.hello(&hello, true);
        out.send(Ok(ControlDown {
            msg: Some(control_down::Msg::HelloReply(reply)),
        }))
        .await
        .unwrap();
        self.observed
            .send(Observed::Hello(Box::new(hello), out.clone()))
            .await
            .unwrap();
        let peer = self.clone();
        tokio::spawn(async move {
            while let Ok(Some(message)) = input.message().await {
                let response = match message.msg {
                    Some(control_up::Msg::Heartbeat(h)) => {
                        control_down::Msg::HeartbeatAck(HeartbeatAck { seq: h.seq })
                    }
                    Some(control_up::Msg::CjRecords(batch)) => {
                        let up_to_seq = batch.records.last().unwrap().seq;
                        peer.cj_committed.fetch_max(up_to_seq, Ordering::Relaxed);
                        for record in batch.records {
                            if let Some(record_body::Body::CommandStored(f)) =
                                record.body.and_then(|b| b.body)
                            {
                                let _ = peer
                                    .observed
                                    .send(Observed::CommandStored(f.command_id, record.seq))
                                    .await;
                            }
                        }
                        control_down::Msg::CjAck(JournalRangeAck {
                            journal_id: batch.journal_id,
                            up_to_seq,
                        })
                    }
                    Some(control_up::Msg::DiagnosticBatch(batch)) => {
                        // Потеря квитанции моделируется только на диагностическом канале.
                        let _ = peer.observed.send(Observed::Batch(batch)).await;
                        continue;
                    }
                    _ => continue,
                };
                if out
                    .send(Ok(ControlDown {
                        msg: Some(response),
                    }))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let _ = peer.observed.send(Observed::Closed).await;
        });
        Ok(Response::new(ReceiverStream::new(stream)))
    }
}

#[tonic::async_trait]
impl WorkerData for Peer {
    type DataStream = ReceiverStream<Result<DataDown, Status>>;
    type FetchAttachmentStream = ReceiverStream<Result<AttachmentChunk, Status>>;

    async fn data(
        &self,
        request: Request<Streaming<DataUp>>,
    ) -> Result<Response<Self::DataStream>, Status> {
        let mut input = request.into_inner();
        let Some(data_up::Msg::Hello(hello)) = input.message().await?.and_then(|frame| frame.msg)
        else {
            return Err(Status::invalid_argument("missing_hello"));
        };
        let (out, stream) = mpsc::channel(2);
        let reply = self.hello(&hello, false);
        out.send(Ok(DataDown {
            msg: Some(data_down::Msg::HelloReply(reply)),
        }))
        .await
        .unwrap();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = out.closed() => break,
                    frame = input.message() => {
                        if !matches!(frame, Ok(Some(_))) {
                            break;
                        }
                    }
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(stream)))
    }

    async fn fetch_attachment(
        &self,
        _: Request<FetchAttachmentRequest>,
    ) -> Result<Response<Self::FetchAttachmentStream>, Status> {
        Err(Status::unimplemented("test_peer"))
    }

    async fn put_media(
        &self,
        _: Request<Streaming<MediaChunk>>,
    ) -> Result<Response<MediaStored>, Status> {
        Err(Status::unimplemented("test_peer"))
    }

    async fn agent_call(
        &self,
        _: Request<AgentCallRequest>,
    ) -> Result<Response<AgentCallResponse>, Status> {
        Err(Status::unimplemented("test_peer"))
    }
}

pub(super) fn launch(root: &Path, log: &Path) -> Child {
    let output = fs::File::create(log).unwrap();
    tokio::process::Command::new(env!("CARGO_BIN_EXE_canterlot-worker"))
        .args(["run", "--config"])
        .arg(root.join("worker.toml"))
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("XDG_RUNTIME_DIR", root.join("runtime"))
        .stdin(Stdio::null())
        .stdout(output.try_clone().unwrap())
        .stderr(output)
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

fn log_tail(path: &Path) -> String {
    let bytes = fs::read(path).unwrap();
    String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(4096)..]).into_owned()
}

pub(super) async fn step<T>(
    child: &mut Child,
    log: &Path,
    name: &str,
    observed: impl Future<Output = T>,
) -> T {
    tokio::select! {
        outcome = child.wait() => panic!("{name}: worker exited early ({outcome:?})\n{}", log_tail(log)),
        outcome = timeout(Duration::from_secs(30), observed) => {
            outcome.unwrap_or_else(|_| panic!("{name}: worker observation timed out\n{}", log_tail(log)))
        }
    }
}

pub(super) struct Fixture {
    pub root: tempfile::TempDir,
    pub generation: Uuid,
    pub journal: Uuid,
    pub events: mpsc::Receiver<Observed>,
    server: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
}

impl Fixture {
    pub fn new(negotiate: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pki = test_pki();
        fs::create_dir(root.join("runtime")).unwrap();
        let journal = WorkerStore::open(&root.join("store"))
            .unwrap()
            .cj_journal_id()
            .unwrap();
        fs::write(root.join("ca.pem"), &pki.ca_pem).unwrap();
        let token = root.join("test-token");
        fs::write(&token, "synthetic-peer").unwrap();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();

        let generation = Uuid::now_v7();
        let socket = root.join("hub.sock");
        fs::write(
        root.join("worker.toml"),
        format!(
            "hub_url = \"https://localhost:1\"\nhub_dial = {:?}\nca_cert = {:?}\ntoken_file = {:?}\n\
             machine_id = \"{}\"\ninstallation_id = \"{}\"\nrestore_generation = \"{}\"\ndata_dir = {:?}\n\
             [timers]\nhandshake = \"30s\"\nrange_ack = \"180s\"\nheartbeat_ack = \"180s\"\n",
            format!("unix:{}", socket.display()), root.join("ca.pem"), token,
            Uuid::now_v7(), Uuid::now_v7(), generation, root.join("store"),
        ),
    ).unwrap();
        let listener = UnixListener::bind(socket).unwrap();
        let (observed, events) = mpsc::channel(64);
        let peer = Peer {
            negotiate,
            generation,
            observed,
            cj_committed: Arc::default(),
        };
        let server = tokio::spawn(
            Server::builder()
                .tls_config(
                    ServerTlsConfig::new()
                        .identity(Identity::from_pem(pki.server_cert_pem, pki.server_key_pem)),
                )
                .unwrap()
                .add_service(WorkerControlServer::new(peer.clone()))
                .add_service(WorkerDataServer::new(peer))
                .serve_with_incoming(UnixListenerStream::new(listener)),
        );
        Self {
            root: dir,
            journal,
            generation,
            events,
            server,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

pub(super) async fn hello(observed: &mut mpsc::Receiver<Observed>) -> (Hello, Downlink) {
    match observed.recv().await.unwrap() {
        Observed::Hello(hello, out) => (*hello, out),
        _ => panic!("expected a new Control hello"),
    }
}

pub(super) async fn next_batch(observed: &mut mpsc::Receiver<Observed>) -> DiagnosticBatch {
    loop {
        match observed.recv().await.unwrap() {
            Observed::Batch(batch) => return batch,
            Observed::Hello(..) | Observed::Closed => panic!("Control ended before retry"),
            Observed::CommandStored(..) => {}
        }
    }
}

// Возвращаем диагностические кадры, пришедшие по тому же потоку до квитанции CJ.
pub(super) async fn command_receipt(
    observed: &mut mpsc::Receiver<Observed>,
    out: &Downlink,
    minimum_seq: u64,
) -> Vec<DiagnosticBatch> {
    let id = Uuid::now_v7().to_string();
    out.send(Ok(ControlDown {
        msg: Some(control_down::Msg::Command(Command {
            command_id: id.clone(),
            kind: Some(command::Kind::CancelInput(CancelInput::default())),
            ..Default::default()
        })),
    }))
    .await
    .unwrap();
    let mut batches = Vec::new();
    loop {
        match observed.recv().await.unwrap() {
            Observed::CommandStored(command, actual) if command == id => {
                assert!(actual >= minimum_seq, "CJ sequence moved backwards");
                return batches;
            }
            Observed::Hello(..) | Observed::Closed => panic!("Control ended before the CJ receipt"),
            Observed::Batch(batch) => batches.push(batch),
            _ => {}
        }
    }
}

pub(super) async fn drain_closed(observed: &mut mpsc::Receiver<Observed>) -> Vec<DiagnosticBatch> {
    timeout(Duration::from_secs(30), async {
        let mut batches = Vec::new();
        loop {
            match observed.recv().await.unwrap() {
                Observed::Batch(batch) => batches.push(batch),
                Observed::Closed => return batches,
                Observed::CommandStored(..) => {}
                Observed::Hello(..) => panic!("unexpected reconnect before process restart"),
            }
        }
    })
    .await
    .expect("disconnected worker did not close its Control")
}

pub(super) async fn stop(child: &mut Child) {
    child.start_kill().unwrap();
    assert!(
        !timeout(Duration::from_secs(30), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}
