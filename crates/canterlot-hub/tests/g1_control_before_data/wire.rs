use canterlot_hub::{
    grpc::PROTOCOL_VERSION, machines::NewMachine, session::Availability, testkit::TestHub,
};
use canterlot_proto::worker::v1::{self as pb, control_down::Msg as Down, control_up::Msg as Up};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Request, Streaming,
    transport::{Certificate, Channel, ClientTlsConfig, Endpoint},
};
use uuid::Uuid;

use crate::full_wire::within;

pub struct Control {
    hello: pb::Hello,
    channel: Channel,
    tx: mpsc::Sender<pb::ControlUp>,
    rx: Streaming<pb::ControlDown>,
    frames: Vec<Down>,
    heartbeat: u64,
    machine: Uuid,
    pub connection: Uuid,
}

fn authenticated<T>(value: T, machine: &NewMachine) -> Request<T> {
    let mut request = Request::new(value);
    let mut token: tonic::metadata::MetadataValue<_> =
        format!("Bearer {}", machine.token).parse().unwrap();
    token.set_sensitive(true);
    request.metadata_mut().insert("authorization", token);
    request
}

impl Control {
    pub async fn connect(
        hub: &TestHub,
        machine: &NewMachine,
        caps: &[&str],
        journal: String,
    ) -> Self {
        within("Control hello", async {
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
                cj_journal_id: journal,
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
            eprintln!(
                "Control accepted without Data: connection={connection}, capabilities={caps:?}"
            );
            Self {
                hello,
                channel,
                tx,
                rx,
                frames: Vec::new(),
                heartbeat: 0,
                machine: machine.machine_id,
                connection,
            }
        })
        .await
    }

    pub async fn attach(&self, machine: &NewMachine) -> Data {
        within("Data hello", async {
            let (tx, incoming) = mpsc::channel(8);
            tx.send(pb::DataUp {
                msg: Some(pb::data_up::Msg::Hello(pb::Hello {
                    stream_kind: pb::StreamKind::Data as i32,
                    ..self.hello.clone()
                })),
            })
            .await
            .unwrap();
            let mut rx = pb::worker_data_client::WorkerDataClient::new(self.channel.clone())
                .data(authenticated(ReceiverStream::new(incoming), machine))
                .await
                .expect("fixture Data admission")
                .into_inner();
            assert!(matches!(
                rx.message().await.unwrap().unwrap().msg,
                Some(pb::data_down::Msg::HelloReply(pb::HelloReply {
                    result: Some(pb::hello_reply::Result::Accepted(_)),
                }))
            ));
            Data { _tx: tx, _rx: rx }
        })
        .await
    }

    pub async fn detach(&self, hub: &TestHub, data: Data) {
        let mut changes = hub.registry.subscribe_changes();
        drop(data);
        within("Data detach", async {
            while changes.recv().await.unwrap() != (self.machine, Availability::Degraded) {}
        })
        .await;
        self.assert_data(hub, false);
    }

    pub fn assert_data(&self, hub: &TestHub, attached: bool) {
        let session = hub
            .registry
            .session_info(self.machine)
            .expect("live session");
        assert_eq!(session.connection_id, self.connection);
        assert_eq!(session.data_attached, attached);
        assert_eq!(
            hub.registry.availability(self.machine),
            if attached {
                Availability::Available
            } else {
                Availability::Degraded
            }
        );
    }

    pub async fn send(&self, msg: Up) {
        within(
            "send Control",
            self.tx.send(pb::ControlUp { msg: Some(msg) }),
        )
        .await
        .unwrap();
    }

    pub async fn until(&mut self, phase: &str, ready: impl Fn(&Down) -> bool) {
        within(phase, async {
            loop {
                let frame = self
                    .rx
                    .message()
                    .await
                    .unwrap_or_else(|e| panic!("{phase}: {e}"))
                    .unwrap_or_else(|| panic!("{phase}: Control ended"))
                    .msg
                    .expect("missing Control packet");
                let done = ready(&frame);
                self.frames.push(frame);
                if done {
                    return;
                }
            }
        })
        .await;
    }

    pub async fn pulse(&mut self, clock: u64) {
        self.heartbeat += 1;
        let seq = self.heartbeat;
        self.send(Up::Heartbeat(pb::Heartbeat {
            seq,
            machine_time_ms: clock,
        }))
        .await;
        self.until(
            "heartbeat",
            |m| matches!(m, Down::HeartbeatAck(a) if a.seq == seq),
        )
        .await;
    }

    pub async fn catalog(&mut self, report: pb::MachineReport) {
        self.send(Up::MachineReport(report)).await;
        let journal = self.hello.cj_journal_id.clone();
        self.send(Up::CjRecords(pb::JournalRecords {
            journal_id: journal.clone(),
            records: vec![],
        }))
        .await;
        self.until(
            "current catalog committed",
            |m| matches!(m, Down::CjAck(a) if a.journal_id == journal && a.up_to_seq == 0),
        )
        .await;
    }

    pub async fn announce(&mut self, account: &str) {
        self.send(Up::GoLegacyAccount(pb::GoLegacyAccount {
            account: account.into(),
            ..Default::default()
        }))
        .await;
        self.pulse(0).await;
    }

    pub async fn fence(&mut self, hub: &TestHub, phase: &str) -> Vec<Down> {
        // Маяк следует за снимками в общей очереди, даже если heartbeat обогнал их.
        let id = Uuid::now_v7().to_string();
        within(
            phase,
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
            phase,
            |m| matches!(m, Down::Command(c) if c.command_id == id),
        )
        .await;
        self.pulse(0).await;
        assert_eq!(
            hub.registry.connection_id(self.machine),
            Some(self.connection)
        );
        std::mem::take(&mut self.frames)
    }
}

pub struct Data {
    _tx: mpsc::Sender<pb::DataUp>,
    _rx: Streaming<pb::DataDown>,
}
