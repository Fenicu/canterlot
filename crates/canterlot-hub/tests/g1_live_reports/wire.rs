use std::{future::Future, time::Duration};

use canterlot_hub::{
    grpc::PROTOCOL_VERSION, machines::NewMachine, session::CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
    testkit::TestHub,
};
use canterlot_proto::{
    go_declarations::CAPABILITY_GO_DECLARATIONS_V1,
    worker::v1::{control_down::Msg as Down, control_up::Msg as Up, *},
};
use tokio::{sync::mpsc, time::timeout};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Request, Streaming,
    transport::{Certificate, Channel, ClientTlsConfig, Endpoint},
};
use uuid::Uuid;

pub const WAIT: Duration = Duration::from_secs(15);

pub async fn within<T>(phase: &str, action: impl Future<Output = T>) -> T {
    timeout(WAIT, action)
        .await
        .unwrap_or_else(|_| panic!("timed out: {phase}"))
}

fn request<T>(value: T, machine: &NewMachine) -> Request<T> {
    let mut request = Request::new(value);
    let mut auth = format!("Bearer {}", machine.token)
        .parse::<tonic::metadata::MetadataValue<_>>()
        .unwrap();
    auth.set_sensitive(true);
    request.metadata_mut().insert("authorization", auth);
    request
}

pub struct Peer {
    pub machine_id: Uuid,
    pub connection: Uuid,
    pub journal: DataPeer,
    cj_journal_id: String,
    tx: mpsc::Sender<ControlUp>,
    rx: Streaming<ControlDown>,
    heartbeat: u64,
    pub snapshots: Vec<LimitsSnapshot>,
    pub polls: Vec<PollLimits>,
    pub commands: Vec<String>,
}

impl Peer {
    pub async fn connect(hub: &TestHub, machine: &NewMachine, account: &str) -> Self {
        Self::admit(hub, machine, account)
            .await
            .expect("fixture Control hello rejected")
    }

    pub async fn admit(hub: &TestHub, machine: &NewMachine, account: &str) -> Option<Self> {
        let connection = Uuid::now_v7();
        let caps = [
            "exec_v1",
            "pilot_v1",
            CAPABILITY_GO_DECLARATIONS_V1,
            CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
        ];
        let hello = Hello {
            installation_id: hub.installation.installation_id.to_string(),
            restore_generation: hub.installation.restore_generation.to_string(),
            machine_id: machine.machine_id.to_string(),
            connection_id: connection.to_string(),
            cj_journal_id: Uuid::now_v7().to_string(),
            boot_id: Uuid::now_v7().to_string(),
            protocol_version: PROTOCOL_VERSION,
            stream_kind: StreamKind::Control as i32,
            optional_capabilities: caps.iter().map(|s| (*s).into()).collect(),
            ..Default::default()
        };
        let channel = within(
            "connect loopback TLS",
            Endpoint::from_shared(format!("https://{}", hub.addr))
                .unwrap()
                .tls_config(
                    ClientTlsConfig::new()
                        .ca_certificate(Certificate::from_pem(&hub.pki.ca_pem))
                        .domain_name("localhost"),
                )
                .unwrap()
                .connect(),
        )
        .await
        .unwrap();
        let (tx, rx) = mpsc::channel(16);
        tx.send(ControlUp {
            msg: Some(Up::Hello(hello.clone())),
        })
        .await
        .unwrap();
        let result = within(
            "open Control",
            worker_control_client::WorkerControlClient::new(channel.clone())
                .control(request(ReceiverStream::new(rx), machine)),
        )
        .await;
        let mut rx = match result {
            Err(status) if status.code() == tonic::Code::PermissionDenied => {
                eprintln!("Control denied at admission: {status}");
                return None;
            }
            result => result.expect("open Control status").into_inner(),
        };
        let hello_frame = within("Control hello", rx.message()).await;
        let accepted = match hello_frame {
            Err(status) if status.code() == tonic::Code::PermissionDenied => {
                eprintln!("Control denied at hello: {status}");
                return None;
            }
            result => match result
                .expect("Control hello status")
                .expect("Control ended before hello")
                .msg
            {
                Some(Down::HelloReply(HelloReply {
                    result: Some(hello_reply::Result::Accepted(accepted)),
                })) => accepted,
                Some(Down::HelloReply(HelloReply {
                    result: Some(hello_reply::Result::Rejected(rejected)),
                })) if rejected.reason == RejectReason::InstallationMismatch as i32 => {
                    eprintln!("Control rejected installation mismatch: {rejected:?}");
                    assert!(
                        within("end after explicit rejection", rx.message())
                            .await
                            .unwrap()
                            .is_none(),
                        "rejected stream sent another frame",
                    );
                    return None;
                }
                other => panic!("unexpected Control hello: {other:?}"),
            },
        };
        for cap in caps {
            assert!(
                accepted.capabilities.iter().any(|c| c == cap),
                "missing {cap}"
            );
        }
        let peer = Self {
            machine_id: machine.machine_id,
            connection,
            journal: open_data(channel, hello.clone(), machine).await,
            cj_journal_id: hello.cj_journal_id,
            tx,
            rx,
            heartbeat: 0,
            snapshots: Vec::new(),
            polls: Vec::new(),
            commands: Vec::new(),
        };
        peer.send(Up::GoLegacyAccount(GoLegacyAccount {
            account: account.into(),
            ..Default::default()
        }))
        .await;
        eprintln!(
            "Control accepted machine={} connection={connection} declaration={account}",
            peer.machine_id
        );
        Some(peer)
    }

    pub async fn send(&self, msg: Up) {
        within(
            "send Control frame",
            self.tx.send(ControlUp { msg: Some(msg) }),
        )
        .await
        .unwrap();
    }

    async fn until(&mut self, phase: &str, ready: impl Fn(&Down) -> bool) {
        within(phase, async {
            loop {
                let frame = self
                    .rx
                    .message()
                    .await
                    .expect("Control status")
                    .expect("Control ended")
                    .msg
                    .expect("missing Control body");
                let done = ready(&frame);
                match frame {
                    Down::LimitsSnapshot(s) => {
                        let readings: Vec<_> = s
                            .current
                            .iter()
                            .map(|w| (&w.provider, &w.account, w.window, w.used_permille))
                            .collect();
                        eprintln!(
                            "{phase} machine={} snapshot={}/{} windows={readings:?} reserve={}",
                            self.machine_id, s.provider, s.account, s.weekly_reserve_active
                        );
                        self.snapshots.push(s);
                    }
                    Down::Command(command) => {
                        eprintln!(
                            "{phase} machine={} command={}",
                            self.machine_id, command.command_id
                        );
                        self.commands.push(command.command_id);
                    }
                    Down::CjAck(ack) => eprintln!("{phase} CJ ack={ack:?}"),
                    Down::HeartbeatAck(ack) => eprintln!("{phase} heartbeat ack={}", ack.seq),
                    Down::GoLegacySuppression(status) => {
                        eprintln!("{phase} suppression={status:?}")
                    }
                    Down::PollLimits(poll) => {
                        eprintln!("{phase} poll={}/{}", poll.provider, poll.account);
                        self.polls.push(poll);
                    }
                    other => panic!("unexpected Control frame in {phase}: {other:?}"),
                }
                if done {
                    break;
                }
            }
        })
        .await;
    }

    pub async fn transport_fence(&mut self, machine_time_ms: u64) {
        self.heartbeat += 1;
        let seq = self.heartbeat;
        self.send(Up::Heartbeat(Heartbeat {
            seq,
            machine_time_ms,
        }))
        .await;
        self.until(
            "Control transport fence",
            |d| matches!(d, Down::HeartbeatAck(a) if a.seq == seq),
        )
        .await;
    }

    pub async fn catalog(&mut self, report: MachineReport) {
        self.send(Up::MachineReport(report)).await;
        let journal_id = self.cj_journal_id.clone();
        // Квитанция журнала следует за отчётом машины в той же очереди приёма.
        self.send(Up::CjRecords(JournalRecords {
            journal_id: journal_id.clone(),
            records: vec![],
        }))
        .await;
        self.until(
            "catalog ingest fence",
            |d| matches!(d, Down::CjAck(a) if a.journal_id == journal_id && a.up_to_seq == 0),
        )
        .await;
    }

    pub async fn snapshot(&mut self, provider: &str, account: &str, weekly: u32) {
        self.until("accepted legacy reading", |d| matches!(d, Down::LimitsSnapshot(s)
            if s.provider == provider && s.account == account
            && s.current.iter().any(|w| w.window == LimitWindow::Weekly as i32 && w.used_permille == weekly))).await;
    }

    pub async fn command_fence(&mut self, hub: &TestHub) {
        let command_id = Uuid::now_v7().to_string();
        let command = Command {
            command_id: command_id.clone(),
            dispatch_attempt: 1,
            execution_id: Uuid::now_v7().to_string(),
            execution_generation: 1,
            kind: Some(command::Kind::CancelInput(CancelInput {
                target_command_id: Uuid::now_v7().to_string(),
                target_dispatch_attempt: 1,
            })),
        };
        let sender = hub
            .registry
            .command_sender(self.machine_id)
            .expect("live command sender");
        within(
            "queue command fence",
            sender.send(ControlDown {
                msg: Some(Down::Command(command)),
            }),
        )
        .await
        .unwrap();
        self.until(
            "command fence",
            |d| matches!(d, Down::Command(c) if c.command_id == command_id),
        )
        .await;
        assert_eq!(
            self.commands.iter().filter(|id| **id == command_id).count(),
            1
        );
        assert_eq!(
            hub.registry.connection_id(self.machine_id),
            Some(self.connection)
        );
    }
}

async fn open_data(channel: Channel, hello: Hello, machine: &NewMachine) -> DataPeer {
    let (tx, rx) = mpsc::channel(4);
    tx.send(DataUp {
        msg: Some(data_up::Msg::Hello(Hello {
            stream_kind: StreamKind::Data as i32,
            ..hello
        })),
    })
    .await
    .unwrap();
    let mut rx = within(
        "open Data",
        worker_data_client::WorkerDataClient::new(channel)
            .data(request(ReceiverStream::new(rx), machine)),
    )
    .await
    .unwrap()
    .into_inner();
    assert!(matches!(
        within("Data hello", rx.message())
            .await
            .unwrap()
            .unwrap()
            .msg,
        Some(data_down::Msg::HelloReply(HelloReply {
            result: Some(hello_reply::Result::Accepted(_)),
        }))
    ));
    DataPeer { tx, rx }
}

pub struct DataPeer {
    tx: mpsc::Sender<DataUp>,
    rx: Streaming<DataDown>,
}

impl DataPeer {
    pub async fn commit(&mut self, batch: JournalRecords, seq: u64) {
        let expected = JournalRangeAck {
            journal_id: batch.journal_id.clone(),
            up_to_seq: seq,
        };
        within(
            "send SJ records",
            self.tx.send(DataUp {
                msg: Some(data_up::Msg::SjRecords(batch)),
            }),
        )
        .await
        .unwrap();
        let frame = within("SJ receipt", self.rx.message())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame.msg, Some(data_down::Msg::SjAck(expected.clone())));
        eprintln!("SJ ack={expected:?}");
    }
}
