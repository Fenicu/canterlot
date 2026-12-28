use std::time::Duration;

use canterlot_hub::{
    grpc::PROTOCOL_VERSION,
    machines::NewMachine,
    session::{Availability, CAPABILITY_GO_LEGACY_SUPPRESSION_V1, CAPABILITY_GO_USAGE_POLL_V1},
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

pub const WAIT: Duration = Duration::from_secs(20);
pub const PILOT: &[&str] = &["pilot_v1"];
pub const WITH_SUPPRESSION: &[&str] = &[
    "pilot_v1",
    CAPABILITY_GO_USAGE_POLL_V1,
    CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
];

fn request<T>(value: T, machine: &NewMachine) -> Request<T> {
    let mut request = Request::new(value);
    let mut auth = format!("Bearer {}", machine.token)
        .parse::<tonic::metadata::MetadataValue<_>>()
        .unwrap();
    auth.set_sensitive(true);
    request.metadata_mut().insert("authorization", auth);
    request
}

#[derive(Default)]
pub struct Frames {
    pub snapshots: Vec<pb::LimitsSnapshot>,
    pub polls: Vec<pb::PollLimits>,
    pub statuses: Vec<(String, bool)>,
    pub commands: Vec<pb::Command>,
}

impl Frames {
    pub fn counts(&self, provider: &str, account: &str) -> (usize, usize) {
        (
            self.snapshots
                .iter()
                .filter(|s| s.provider == provider && s.account == account)
                .count(),
            self.polls
                .iter()
                .filter(|p| p.provider == provider && p.account == account)
                .count(),
        )
    }

    pub fn assert_addresses(&self, allowed: &[(&str, &str)]) {
        for s in &self.snapshots {
            assert!(
                allowed.contains(&(s.provider.as_str(), s.account.as_str())),
                "unexpected snapshot {s:?}"
            );
            assert!(
                s.current
                    .iter()
                    .all(|w| w.provider == s.provider && w.account == s.account),
                "foreign window in {s:?}"
            );
        }
        for p in &self.polls {
            assert!(
                allowed.contains(&(p.provider.as_str(), p.account.as_str())),
                "unexpected poll {p:?}"
            );
        }
    }
}

pub struct Peer {
    pub machine: Uuid,
    pub connection: Uuid,
    #[cfg_attr(not(feature = "fault-injection"), allow(dead_code))]
    journal: Uuid,
    tx: mpsc::Sender<pb::ControlUp>,
    stream: Streaming<pb::ControlDown>,
    #[cfg_attr(not(feature = "fault-injection"), allow(dead_code))]
    pub data: mpsc::Sender<pb::DataUp>,
    #[cfg_attr(not(feature = "fault-injection"), allow(dead_code))]
    pub data_down: Streaming<pb::DataDown>,
    seq: u64,
    pub frames: Frames,
}

impl Peer {
    pub async fn connect(
        hub: &TestHub,
        machine: &NewMachine,
        journal: Uuid,
        caps: &[&str],
    ) -> Self {
        timeout(WAIT, async {
            let connection = Uuid::now_v7();
            let hello = pb::Hello {
                installation_id: hub.installation.installation_id.to_string(),
                restore_generation: hub.installation.restore_generation.to_string(),
                machine_id: machine.machine_id.to_string(),
                connection_id: connection.to_string(),
                cj_journal_id: journal.to_string(),
                boot_id: Uuid::now_v7().to_string(),
                protocol_version: PROTOCOL_VERSION,
                stream_kind: pb::StreamKind::Control as i32,
                optional_capabilities: caps.iter().map(|cap| (*cap).to_owned()).collect(),
                ..Default::default()
            };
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
                .expect("fixture transport");
            let (tx, rx) = mpsc::channel(16);
            tx.send(pb::ControlUp {
                msg: Some(Up::Hello(hello.clone())),
            })
            .await
            .unwrap();
            let mut stream = pb::worker_control_client::WorkerControlClient::new(channel.clone())
                .control(request(ReceiverStream::new(rx), machine))
                .await
                .unwrap()
                .into_inner();
            let Some(Down::HelloReply(pb::HelloReply {
                result: Some(pb::hello_reply::Result::Accepted(accepted)),
            })) = stream.message().await.unwrap().unwrap().msg
            else {
                panic!("fixture control hello rejected");
            };
            assert!(
                caps.iter()
                    .all(|cap| accepted.capabilities.iter().any(|a| a.as_str() == *cap)),
                "fixture negotiation: {:?}",
                accepted.capabilities
            );
            let (data, rx) = mpsc::channel(8);
            data.send(pb::DataUp {
                msg: Some(pb::data_up::Msg::Hello(pb::Hello {
                    stream_kind: pb::StreamKind::Data as i32,
                    ..hello
                })),
            })
            .await
            .unwrap();
            let mut data_down = pb::worker_data_client::WorkerDataClient::new(channel)
                .data(request(ReceiverStream::new(rx), machine))
                .await
                .unwrap()
                .into_inner();
            assert!(
                matches!(
                    data_down.message().await.unwrap().unwrap().msg,
                    Some(pb::data_down::Msg::HelloReply(pb::HelloReply {
                        result: Some(pb::hello_reply::Result::Accepted(_))
                    }))
                ),
                "fixture data hello rejected"
            );
            eprintln!(
                "connected machine={} connection={connection}",
                machine.machine_id
            );
            Self {
                machine: machine.machine_id,
                connection,
                journal,
                tx,
                stream,
                data,
                data_down,
                seq: 0,
                frames: Frames::default(),
            }
        })
        .await
        .expect("fixture handshake timed out")
    }

    pub async fn close(mut self, hub: &TestHub) {
        drop(self.tx);
        timeout(WAIT, async {
            while self.stream.message().await.unwrap().is_some() {}
            while hub.registry.connection_id(self.machine).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fixture stream did not disconnect");
    }

    async fn send(&self, msg: Up) {
        timeout(WAIT, self.tx.send(pb::ControlUp { msg: Some(msg) }))
            .await
            .expect("fixture upstream blocked")
            .expect("control sender closed");
    }

    pub async fn until(&mut self, phase: &str, done: impl FnMut(&Down) -> bool) {
        timeout(WAIT, self.read_until(phase, done))
            .await
            .unwrap_or_else(|_| panic!("missing {phase} frame on {}", self.connection));
    }

    pub async fn read_until(&mut self, phase: &str, mut done: impl FnMut(&Down) -> bool) {
        loop {
            let msg = self
                .stream
                .message()
                .await
                .unwrap_or_else(|e| panic!("{phase}: control stream error {e}"))
                .unwrap_or_else(|| panic!("{phase}: control stream ended"))
                .msg
                .expect("missing control payload");
            let reached = done(&msg);
            let connection = self.connection;
            match msg {
                Down::LimitsSnapshot(s) => {
                    eprintln!(
                        "{phase} {connection} snapshot {}/{} windows={:?}",
                        s.provider,
                        s.account,
                        s.current
                            .iter()
                            .map(|w| (&w.provider, &w.account, w.used_permille))
                            .collect::<Vec<_>>()
                    );
                    self.frames.snapshots.push(s);
                }
                Down::PollLimits(p) => {
                    eprintln!("{phase} {connection} poll {}/{}", p.provider, p.account);
                    self.frames.polls.push(p);
                }
                Down::GoLegacySuppression(s) => {
                    eprintln!(
                        "{phase} {connection} suppression {}/{}",
                        s.account, s.suppressed
                    );
                    self.frames.statuses.push((s.account, s.suppressed));
                }
                Down::Command(c) => {
                    eprintln!(
                        "{phase} {connection} command={} attempt={}",
                        c.command_id, c.dispatch_attempt
                    );
                    self.frames.commands.push(c);
                }
                Down::HeartbeatAck(a) => eprintln!("{phase} {connection} heartbeat={}", a.seq),
                Down::CjAck(a) => eprintln!(
                    "{phase} {connection} CJ receipt={} up_to={}",
                    a.journal_id, a.up_to_seq
                ),
                other => panic!("{phase}: unexpected control frame {other:?}"),
            }
            if reached {
                return;
            }
        }
    }

    pub async fn heartbeat(&mut self, phase: &str) {
        let seq = self.send_heartbeat().await;
        self.until(
            phase,
            |m| matches!(m, Down::HeartbeatAck(a) if a.seq == seq),
        )
        .await;
    }

    pub async fn send_heartbeat(&mut self) -> u64 {
        self.seq += 1;
        self.send(Up::Heartbeat(pb::Heartbeat {
            seq: self.seq,
            machine_time_ms: 0,
        }))
        .await;
        self.seq
    }

    pub async fn announce(&mut self, account: &str) {
        self.send(Up::GoLegacyAccount(pb::GoLegacyAccount {
            account: account.into(),
            ..Default::default()
        }))
        .await;
        self.heartbeat("announcement processed").await;
    }

    pub async fn fence(&mut self, hub: &TestHub, phase: &str) -> Frames {
        // Сердцебиение проверяет вход, а команда-маркер дожидается исходящей очереди.
        let id = Uuid::now_v7().to_string();
        hub.registry
            .command_sender(self.machine)
            .expect("fixture command channel")
            .try_send(pb::ControlDown {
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
            })
            .expect("fixture queue marker");
        self.until(
            phase,
            |m| matches!(m, Down::Command(c) if c.command_id == id),
        )
        .await;
        self.heartbeat(phase).await;
        self.assert_live(hub);
        let mut frames = std::mem::take(&mut self.frames);
        let before = frames.commands.len();
        frames.commands.retain(|c| c.command_id != id);
        assert_eq!(before - frames.commands.len(), 1, "duplicate queue marker");
        eprintln!(
            "{phase} drained snapshots={} polls={} statuses={} nonmarker_commands={}",
            frames.snapshots.len(),
            frames.polls.len(),
            frames.statuses.len(),
            frames.commands.len()
        );
        frames
    }

    pub fn assert_live(&self, hub: &TestHub) {
        assert_eq!(
            hub.registry.connection_id(self.machine),
            Some(self.connection)
        );
        assert_eq!(
            hub.registry.availability(self.machine),
            Availability::Available
        );
    }

    #[cfg(feature = "fault-injection")]
    pub async fn stored(&mut self, command: &pb::Command, seq: u64) {
        let journal = self.journal.to_string();
        self.send(Up::CjRecords(pb::JournalRecords {
            journal_id: journal.clone(),
            records: vec![pb::JournalRecord {
                seq,
                body: Some(pb::RecordBody {
                    body: Some(pb::record_body::Body::CommandStored(pb::CommandStored {
                        command_id: command.command_id.clone(),
                        dispatch_attempt: command.dispatch_attempt,
                        machine_time_ms: 0,
                    })),
                }),
            }],
        }))
        .await;
        self.read_until(
            "command stored",
            |m| matches!(m, Down::CjAck(a) if a.journal_id == journal && a.up_to_seq == seq),
        )
        .await;
    }
}
