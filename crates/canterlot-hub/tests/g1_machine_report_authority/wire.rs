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

pub async fn within<T>(phase: &str, action: impl std::future::Future<Output = T>) -> T {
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

    pub fn has_allowing_status(&self, account: &str) -> bool {
        self.statuses
            .iter()
            .any(|(known, blocked)| known == account && !blocked)
    }
}

pub struct Peer {
    pub machine: Uuid,
    pub connection: Uuid,
    tx: mpsc::Sender<pb::ControlUp>,
    stream: Streaming<pb::ControlDown>,
    _data_tx: mpsc::Sender<pb::DataUp>,
    _data_down: Streaming<pb::DataDown>,
    seq: u64,
    pub frames: Frames,
}

impl Peer {
    pub async fn connect(hub: &TestHub, machine: &NewMachine, caps: &[&str]) -> Self {
        within("connect peer", async {
            let connection = Uuid::now_v7();
            let hello = pb::Hello {
                installation_id: hub.installation.installation_id.to_string(),
                restore_generation: hub.installation.restore_generation.to_string(),
                machine_id: machine.machine_id.to_string(),
                connection_id: connection.to_string(),
                cj_journal_id: Uuid::now_v7().to_string(),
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
            let (data_tx, data_rx) = mpsc::channel(8);
            data_tx
                .send(pb::DataUp {
                    msg: Some(pb::data_up::Msg::Hello(pb::Hello {
                        stream_kind: pb::StreamKind::Data as i32,
                        ..hello
                    })),
                })
                .await
                .unwrap();
            let mut data_down = pb::worker_data_client::WorkerDataClient::new(channel)
                .data(request(ReceiverStream::new(data_rx), machine))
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
            Self {
                machine: machine.machine_id,
                connection,
                tx,
                stream,
                _data_tx: data_tx,
                _data_down: data_down,
                seq: 0,
                frames: Frames::default(),
            }
        })
        .await
    }

    pub async fn close(mut self, hub: &TestHub) {
        drop(self.tx);
        within("close peer", async {
            while self.stream.message().await.unwrap().is_some() {}
            while hub.registry.connection_id(self.machine).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    async fn send(&self, msg: Up) {
        self.tx
            .send(pb::ControlUp { msg: Some(msg) })
            .await
            .expect("fixture control sender");
    }

    async fn read_until(&mut self, phase: &str, mut done: impl FnMut(&Down) -> bool) {
        within(phase, async {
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
                match msg {
                    Down::LimitsSnapshot(snapshot) => self.frames.snapshots.push(snapshot),
                    Down::PollLimits(poll) => self.frames.polls.push(poll),
                    Down::GoLegacySuppression(status) => self
                        .frames
                        .statuses
                        .push((status.account, status.suppressed)),
                    Down::Command(command) => self.frames.commands.push(command),
                    _ => {}
                }
                if reached {
                    break;
                }
            }
        })
        .await;
    }

    async fn until(&mut self, phase: &str, ready: impl FnMut(&Down) -> bool) {
        self.read_until(phase, ready).await;
    }

    pub async fn announce(&mut self, account: &str) {
        self.send(Up::GoLegacyAccount(pb::GoLegacyAccount {
            account: account.into(),
            ..Default::default()
        }))
        .await;
        self.heartbeat("announcement processed").await;
    }

    async fn heartbeat(&mut self, phase: &str) {
        self.seq += 1;
        let seq = self.seq;
        self.send(Up::Heartbeat(pb::Heartbeat {
            seq,
            machine_time_ms: 0,
        }))
        .await;
        self.until(
            phase,
            |msg| matches!(msg, Down::HeartbeatAck(ack) if ack.seq == seq),
        )
        .await;
    }

    pub async fn pulse(&mut self, machine_time_ms: u64) {
        self.seq += 1;
        let seq = self.seq;
        self.send(Up::Heartbeat(pb::Heartbeat {
            seq,
            machine_time_ms,
        }))
        .await;
        self.until(
            "clock pulse",
            |msg| matches!(msg, Down::HeartbeatAck(ack) if ack.seq == seq),
        )
        .await;
    }

    pub async fn fence(&mut self, hub: &TestHub, phase: &str) -> Frames {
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
            |msg| matches!(msg, Down::Command(command) if command.command_id == id),
        )
        .await;
        self.heartbeat(phase).await;
        self.assert_live(hub);
        let mut frames = std::mem::take(&mut self.frames);
        let before = frames.commands.len();
        frames.commands.retain(|command| command.command_id != id);
        assert_eq!(before - frames.commands.len(), 1, "duplicate queue marker");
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
}
