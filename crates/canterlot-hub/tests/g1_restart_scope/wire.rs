use std::{future::Future, time::Duration};

use canterlot_hub::{
    grpc::PROTOCOL_VERSION, machines::NewMachine, session::CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
    testkit::TestHub,
};
use canterlot_proto::worker::v1::{self as pb, control_down::Msg as Down, control_up::Msg as Up};
use tokio::{sync::mpsc, time::timeout};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Request, Streaming,
    transport::{Certificate, ClientTlsConfig, Endpoint},
};
use uuid::Uuid;

pub const PILOT: &[&str] = &["exec_v1", "pilot_v1"];
pub const GO: &[&str] = &["exec_v1", "pilot_v1", CAPABILITY_GO_LEGACY_SUPPRESSION_V1];

pub async fn within<T>(label: &str, action: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(15), action)
        .await
        .unwrap_or_else(|_| panic!("missing {label}"))
}

fn authenticated<T>(value: T, machine: &NewMachine) -> Request<T> {
    let mut request = Request::new(value);
    let mut token: tonic::metadata::MetadataValue<_> =
        format!("Bearer {}", machine.token).parse().unwrap();
    token.set_sensitive(true);
    request.metadata_mut().insert("authorization", token);
    request
}

pub struct Peer {
    pub machine: Uuid,
    pub connection: Uuid,
    pub frames: Vec<Down>,
    tx: mpsc::Sender<pb::ControlUp>,
    rx: Streaming<pb::ControlDown>,
    pub journal: String,
    heartbeat: u64,
    pub data: Option<Data>,
}

impl Peer {
    pub async fn connect(hub: &TestHub, machine: &NewMachine, caps: &[&str]) -> Self {
        Self::connect_with_journal(hub, machine, caps, Uuid::now_v7().to_string()).await
    }

    pub async fn connect_with_journal(
        hub: &TestHub,
        machine: &NewMachine,
        caps: &[&str],
        journal: String,
    ) -> Self {
        within("both gRPC handshakes", async {
            let channel = Endpoint::from_shared(format!("https://{}", hub.addr))
                .unwrap()
                .tls_config(
                    ClientTlsConfig::new()
                        .ca_certificate(Certificate::from_pem(&hub.pki.ca_pem))
                        .domain_name("localhost"),
                )
                .unwrap()
                .connect()
                .await
                .unwrap();
            let connection = Uuid::now_v7();
            let hello = pb::Hello {
                installation_id: hub.installation.installation_id.to_string(),
                restore_generation: hub.installation.restore_generation.to_string(),
                machine_id: machine.machine_id.to_string(),
                connection_id: connection.to_string(),
                cj_journal_id: journal.clone(),
                boot_id: Uuid::now_v7().to_string(),
                protocol_version: PROTOCOL_VERSION,
                stream_kind: pb::StreamKind::Control as i32,
                optional_capabilities: caps.iter().map(|cap| (*cap).into()).collect(),
                ..Default::default()
            };
            let (tx, incoming) = mpsc::channel(16);
            tx.send(pb::ControlUp {
                msg: Some(Up::Hello(hello.clone())),
            })
            .await
            .unwrap();
            let mut rx = pb::worker_control_client::WorkerControlClient::new(channel.clone())
                .control(authenticated(ReceiverStream::new(incoming), machine))
                .await
                .expect("fixture Control admission")
                .into_inner();
            let reply = rx.message().await.unwrap().unwrap().msg;
            let Some(Down::HelloReply(pb::HelloReply {
                result: Some(pb::hello_reply::Result::Accepted(accepted)),
            })) = reply
            else {
                panic!("fixture Control hello rejected: {reply:?}");
            };
            assert!(
                caps.iter()
                    .all(|cap| accepted.capabilities.iter().any(|a| a == cap))
            );
            let (data_tx, incoming) = mpsc::channel(8);
            data_tx
                .send(pb::DataUp {
                    msg: Some(pb::data_up::Msg::Hello(pb::Hello {
                        stream_kind: pb::StreamKind::Data as i32,
                        ..hello
                    })),
                })
                .await
                .unwrap();
            let mut data_rx = pb::worker_data_client::WorkerDataClient::new(channel)
                .data(authenticated(ReceiverStream::new(incoming), machine))
                .await
                .expect("fixture Data admission")
                .into_inner();
            assert!(matches!(
                data_rx.message().await.unwrap().unwrap().msg,
                Some(pb::data_down::Msg::HelloReply(pb::HelloReply {
                    result: Some(pb::hello_reply::Result::Accepted(_)),
                }))
            ));
            eprintln!("connected {connection} capabilities={caps:?}");
            Self {
                machine: machine.machine_id,
                connection,
                frames: Vec::new(),
                tx,
                rx,
                journal,
                heartbeat: 0,
                data: Some(Data {
                    tx: data_tx,
                    rx: data_rx,
                }),
            }
        })
        .await
    }

    pub async fn send(&self, msg: Up) {
        within(
            "send Control packet",
            self.tx.send(pb::ControlUp { msg: Some(msg) }),
        )
        .await
        .unwrap();
    }

    pub async fn until(&mut self, label: &str, ready: impl Fn(&Down) -> bool) {
        within(label, self.receive_until(label, ready)).await;
    }

    pub async fn receive_until(&mut self, label: &str, ready: impl Fn(&Down) -> bool) {
        loop {
            let frame = self
                .rx
                .message()
                .await
                .unwrap_or_else(|e| panic!("{label}: {e}"))
                .unwrap_or_else(|| panic!("{label}: Control ended"))
                .msg
                .expect("missing Control packet");
            let done = ready(&frame);
            match &frame {
                Down::LimitsSnapshot(s) => eprintln!(
                    "{label} {} snapshot {}/{} windows={:?}",
                    self.connection,
                    s.provider,
                    s.account,
                    s.current
                        .iter()
                        .map(|w| (w.window, w.used_permille))
                        .collect::<Vec<_>>()
                ),
                Down::PollLimits(p) => eprintln!(
                    "{label} {} poll {}/{}",
                    self.connection, p.provider, p.account
                ),
                Down::GoLegacySuppression(s) => {
                    eprintln!("{label} {} status={s:?}", self.connection)
                }
                Down::Command(c) => eprintln!(
                    "{label} {} command={} attempt={}",
                    self.connection, c.command_id, c.dispatch_attempt
                ),
                Down::HeartbeatAck(a) => {
                    eprintln!("{label} {} heartbeat={}", self.connection, a.seq)
                }
                Down::CjAck(a) => eprintln!("{label} {} CJ up_to={}", self.connection, a.up_to_seq),
                other => panic!("{label}: unexpected Control packet {other:?}"),
            }
            self.frames.push(frame);
            if done {
                return;
            }
        }
    }

    pub async fn send_heartbeat(&mut self, at: u64) -> u64 {
        self.heartbeat += 1;
        self.send(Up::Heartbeat(pb::Heartbeat {
            seq: self.heartbeat,
            machine_time_ms: at,
        }))
        .await;
        self.heartbeat
    }

    pub async fn pulse(&mut self, at: u64) {
        let seq = self.send_heartbeat(at).await;
        self.until(
            "heartbeat",
            |m| matches!(m, Down::HeartbeatAck(a) if a.seq == seq),
        )
        .await;
    }

    pub async fn announce(&self, account: &str) {
        self.send(Up::GoLegacyAccount(pb::GoLegacyAccount {
            account: account.into(),
        }))
        .await;
    }

    pub async fn cj(&mut self, records: Vec<pb::JournalRecord>, seq: u64) {
        let journal = self.journal.clone();
        self.send(Up::CjRecords(pb::JournalRecords {
            journal_id: journal.clone(),
            records,
        }))
        .await;
        self.until(
            "CJ receipt",
            |m| matches!(m, Down::CjAck(a) if a.journal_id == journal && a.up_to_seq == seq),
        )
        .await;
    }

    pub async fn catalog(&mut self, report: pb::MachineReport) {
        self.send(Up::MachineReport(report)).await;
        self.cj(vec![], 0).await;
    }

    pub async fn snapshot(&mut self, provider: &str, account: &str, used: u32) {
        self.until("committed snapshot", |m| {
            matches!(m, Down::LimitsSnapshot(s)
            if s.provider == provider && s.account == account
            && s.current.iter().any(|w| w.used_permille == used))
        })
        .await;
    }

    pub async fn fence(&mut self, hub: &TestHub, label: &str) -> Vec<Down> {
        // Маркер следует за уже поставленными исходящими сообщениями.
        let id = Uuid::now_v7().to_string();
        within(
            label,
            hub.registry
                .command_sender(self.machine)
                .expect("live Control sender")
                .send(pb::ControlDown {
                    msg: Some(Down::Command(pb::Command {
                        command_id: id.clone(),
                        dispatch_attempt: 1,
                        execution_id: Uuid::now_v7().to_string(),
                        execution_generation: 1,
                        kind: Some(pb::command::Kind::CancelInput(pb::CancelInput {
                            target_command_id: Uuid::now_v7().to_string(),
                            target_dispatch_attempt: 1,
                        })),
                    })),
                }),
        )
        .await
        .unwrap();
        self.until(
            label,
            |frame| matches!(frame, Down::Command(c) if c.command_id == id),
        )
        .await;
        assert_eq!(
            hub.registry.connection_id(self.machine),
            Some(self.connection)
        );
        std::mem::take(&mut self.frames)
    }
}

pub struct Data {
    tx: mpsc::Sender<pb::DataUp>,
    rx: Streaming<pb::DataDown>,
}

impl Data {
    pub async fn submit(
        &mut self,
        journal: &str,
        records: Vec<pb::JournalRecord>,
    ) -> Result<Option<pb::DataDown>, tonic::Status> {
        within("SJ response", async {
            self.tx
                .send(pb::DataUp {
                    msg: Some(pb::data_up::Msg::SjRecords(pb::JournalRecords {
                        journal_id: journal.into(),
                        records,
                    })),
                })
                .await
                .unwrap();
            self.rx.message().await
        })
        .await
    }

    pub async fn sj(&mut self, journal: &str, records: Vec<pb::JournalRecord>, seq: u64) {
        let frame = self.submit(journal, records).await.unwrap().unwrap();
        assert_eq!(
            frame.msg,
            Some(pb::data_down::Msg::SjAck(pb::JournalRangeAck {
                journal_id: journal.into(),
                up_to_seq: seq,
            }))
        );
        eprintln!("SJ receipt {journal} up_to={seq}");
    }
}
