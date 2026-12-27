//! Настоящие Control и Data, актор и оба конца IPC. Только ход цикла
//! сопровождения задаёт тест, чтобы точно удержать подготовку до намерения.

use super::*;
use crate::session::ControlPeer;
use canterlot_proto::worker::v1::{
    GoNativeInputDelivery, GoNativeInputReceipt, GoNativeInputReconcileRequest, StopExecution,
    WithdrawInput, control_down::Msg as Hub,
};
use prost::Message;
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

struct Pair {
    worker: ControlPeer,
    f: Fixture,
    controls: mpsc::Receiver<Control>,
    request: GoNativeInputReconcileRequest,
    verification: oneshot::Sender<()>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Frame {
    Ship,
    Ack,
    Probe,
    Delivery,
    Audit,
    Cancel,
    Withdraw,
    Stop,
}

async fn step(f: &mut Fixture, controls: &mut mpsc::Receiver<Control>, expected: Frame) {
    let control = timeout(Duration::from_secs(5), controls.recv())
        .await
        .unwrap_or_else(|_| panic!("missing {expected:?}"))
        .unwrap();
    let Control::Message(id, message) = &control else {
        panic!("lost original IPC")
    };
    assert_eq!(*id, f.conn_id);
    let frame = match &message.msg {
        Some(Down::ShipFrom(_)) => Frame::Ship,
        Some(Down::SjAck(_)) => Frame::Ack,
        Some(Down::GoNativeInputProbe(_)) => Frame::Probe,
        Some(Down::GoNativeInputDelivery(_)) => Frame::Delivery,
        Some(Down::GoNativeInputReconcileRequest(_)) => Frame::Audit,
        Some(Down::Cancel(_)) => Frame::Cancel,
        Some(Down::Withdraw(_)) => Frame::Withdraw,
        Some(Down::Stop(_)) => Frame::Stop,
        _ => panic!("unexpected IPC frame"),
    };
    assert_eq!(frame, expected);
    f.supervisor.on_control(control).await.unwrap();
}

impl Pair {
    async fn start(accept: bool) -> Self {
        let f = Fixture::new();
        let config = f.supervisor.native_config().unwrap();
        let mut worker = ControlPeer::start(&config, accept).await;
        let mut f = start_fixture(f).await;
        let start = f.start_frame().command.unwrap();
        let journal = f.supervisor.sj.journal_id();
        worker.seed(start.clone(), journal).await;
        let dir = f._dir.path().join("paired");
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let secret = f.supervisor.secret.clone();
        let server = IpcServer::bind(&dir, secret.clone()).await.unwrap();
        let path = dir.join("ipc.sock");
        let (tx, mut controls) = mpsc::channel(CONTROL_QUEUE);
        f.conn_id = f.supervisor.next_conn;
        tokio::join!(
            crate::exec::install_paired_actor(worker.shared.clone(), start, &path, &secret),
            async {
                f.supervisor
                    .on_connection(server.accept().await.unwrap(), &tx);
                let attach = controls.recv().await.unwrap();
                assert!(matches!(&attach, Control::Message(_, control)
                    if matches!(&control.msg, Some(Down::Attach(a)) if a.go_native_input_reconcile_v1 == Some(true))));
                f.supervisor.on_control(attach).await.unwrap();
            }
        );
        // Первая пересылка и подтверждение проходят через Data до замера SJ.
        step(&mut f, &mut controls, Frame::Ship).await;
        f.supervisor.pump_shipping().unwrap();
        step(&mut f, &mut controls, Frame::Ack).await;
        // При открытом журнале подтверждение сначала накапливается в памяти.
        f.supervisor.sj.flush().unwrap();
        assert!(f.supervisor.sj.fully_acked());

        let frame = wrap_input(&f);
        let probe = frame.correlation.unwrap();
        let command = frame.delivery.unwrap().deliver.unwrap().command.unwrap();
        worker.send(Hub::GoNativeInputProbe(probe.clone())).await;
        step(&mut f, &mut controls, Frame::Probe).await;
        let ready = worker.ready().await;
        assert_eq!(ready.status, Status::ProbeReady as i32);
        assert_eq!(ready.go_native_input_reconcile_v1, accept.then_some(true));
        assert_eq!(ready.correlation.as_ref(), Some(&probe));
        let request = GoNativeInputReconcileRequest {
            observation: Some(GoNativeInputObservation {
                observation_id: Uuid::new_v4().to_string(),
                correlation: Some(probe.clone()),
                offer_id: ready.offer_id.clone(),
                sj_journal_id: journal.to_string(),
            }),
            command_sha256: Sha256::digest(command.encode_to_vec()).to_vec(),
        };
        let delivery = GoNativeInputDelivery {
            correlation: Some(probe),
            offer_id: ready.offer_id,
            command: Some(command),
        };
        let (verification, gate) = oneshot::channel();
        f.supervisor.input_readiness.before_verification = Some(gate);
        worker.send(Hub::GoNativeInputDelivery(delivery)).await;
        step(&mut f, &mut controls, Frame::Delivery).await;
        assert!(f.supervisor.input_readiness.before_verification.is_none());
        assert!(!verification.is_closed());
        Self {
            worker,
            f,
            controls,
            request,
            verification,
        }
    }

    async fn step(&mut self, frame: Frame) {
        step(&mut self.f, &mut self.controls, frame).await;
    }

    async fn begin(&mut self) {
        self.worker.audit(&self.request).await;
        self.worker.received(true).await;
        self.step(Frame::Audit).await;
        assert!(self.verification.is_closed());
    }

    async fn prevent(&mut self) {
        self.begin().await;
        let through = self.f.supervisor.sj.last_seq();
        finish_scan(&mut self.f).await;
        self.worker.finished().await;
        let reply = self.worker.proof().await;
        assert_eq!(reply.observation, self.request.observation);
        assert_eq!(reply.disposition, Disposition::Prevented as i32);
        assert_eq!(reply.receipt, GoNativeInputReceipt::ExactHandoff as i32);
        let cj = reply.cj.unwrap();
        assert_eq!(cj.journal_id, self.worker.cj);
        assert!(cj.last_seq > 0);
        let sj = reply.sj.unwrap();
        assert_eq!(sj.journal_id, self.f.supervisor.sj.journal_id().to_string());
        assert_eq!(sj.frame_observed, Some(true));
        assert_eq!(sj.through_seq, Some(through));
        assert!(sj.intent_seq.is_none());
    }

    fn manual(&self, frame: Frame) -> Command {
        let target = self
            .request
            .observation
            .as_ref()
            .unwrap()
            .correlation
            .as_ref()
            .unwrap();
        self.f.command(match frame {
            Frame::Cancel => Kind::CancelInput(CancelInput {
                target_command_id: target.command_id.clone(),
                target_dispatch_attempt: target.dispatch_attempt,
            }),
            Frame::Withdraw => Kind::WithdrawInput(WithdrawInput {
                target_command_id: target.command_id.clone(),
                target_dispatch_attempt: target.dispatch_attempt,
            }),
            Frame::Stop => Kind::StopExecution(StopExecution::default()),
            _ => unreachable!(),
        })
    }

    async fn later(&mut self, frame: Frame) {
        self.worker.gate.notify_one();
        self.worker.send(Hub::Command(self.manual(frame))).await;
        self.step(frame).await;
    }

    async fn close(mut self) {
        self.worker.heartbeat_without_proof().await;
        assert!(self.f.effects.lock().unwrap().transmit_calls.is_empty());
        assert!(self.f.supervisor.transmitted.is_empty());
        self.worker.close().await;
    }
}

#[tokio::test]
async fn g2_600_paired_prevention_is_one_shot_before_manual_controls() {
    timeout(Duration::from_secs(20), async {
        for frame in [Frame::Cancel, Frame::Withdraw, Frame::Stop] {
            let mut pair = Pair::start(true).await;
            let mut wrong = pair.request.clone();
            wrong.command_sha256[0] ^= 1;
            pair.worker.audit(&wrong).await;
            pair.worker.received(false).await;
            pair.worker.audit(&pair.request).await;
            pair.worker.received(false).await;
            pair.request.observation.as_mut().unwrap().observation_id = Uuid::new_v4().to_string();
            pair.prevent().await;
            pair.worker.audit(&pair.request).await;
            pair.worker.received(false).await;
            pair.later(frame).await;
            pair.close().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn g2_600_pending_commands_precede_the_actor_cut() {
    timeout(Duration::from_secs(20), async {
        for frame in [Frame::Cancel, Frame::Withdraw, Frame::Stop] {
            let mut pair = Pair::start(true).await;
            let mut blocker = pair.manual(Frame::Stop);
            blocker.execution_id = Uuid::new_v4().to_string();
            pair.worker.send(Hub::Command(blocker.clone())).await;
            pair.worker.stored(&blocker).await;
            let manual = pair.manual(frame);
            pair.worker.send(Hub::Command(manual.clone())).await;
            pair.worker.audit(&pair.request).await;
            let (queued, _, executing) = pair.worker.received(true).await;
            assert_eq!(queued, 1);
            assert!(executing);
            pair.worker.heartbeat_without_proof().await;
            pair.worker.gate.notify_one();
            pair.worker.stored(&manual).await;
            pair.worker.heartbeat_without_proof().await;
            pair.worker.gate.notify_one();
            pair.step(frame).await;
            pair.worker.finished().await;
            assert!(pair.controls.try_recv().is_err());
            pair.close().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn g2_600_store_hold_keeps_heartbeat_and_stop_moving() {
    timeout(Duration::from_secs(10), async {
        let mut pair = Pair::start(true).await;
        let (entered, wait) = oneshot::channel();
        let (release, gate) = oneshot::channel();
        let job = tokio::spawn(pair.worker.shared.store.call(move |_| {
            let _ = entered.send(());
            let _ = gate.blocking_recv();
            Ok(())
        }));
        wait.await.unwrap();
        pair.worker
            .send(Hub::Command(pair.manual(Frame::Stop)))
            .await;
        pair.worker.audit(&pair.request).await;
        let (queued, storing, _) = pair.worker.received(true).await;
        assert!(storing || queued == 1);
        pair.worker.heartbeat_without_proof().await;
        pair.worker.gate.notify_one();
        release.send(()).unwrap();
        job.await.unwrap().unwrap();
        pair.step(Frame::Stop).await;
        pair.worker.finished().await;
        pair.close().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn g2_600_later_stop_does_not_wait_for_pending_scan() {
    timeout(Duration::from_secs(10), async {
        let mut pair = Pair::start(true).await;
        pair.begin().await;
        pair.worker.heartbeat_without_proof().await;
        pair.later(Frame::Stop).await;
        finish_scan(&mut pair.f).await;
        pair.close().await;
    })
    .await
    .unwrap();
}

async fn lost_response(replacement: Option<bool>) {
    timeout(Duration::from_secs(10), async {
        let mut pair = Pair::start(true).await;
        pair.begin().await;
        if let Some(data) = replacement {
            pair.worker.replace(data).await;
        } else {
            pair.worker.finished().await;
        }
        finish_scan(&mut pair.f).await;
        pair.worker.audit(&pair.request).await;
        pair.worker.received(false).await;
        pair.close().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn g2_600_lost_response_cannot_be_retried() {
    lost_response(None).await;
}

#[tokio::test]
async fn g2_600_replaced_data_loses_pending_proof() {
    lost_response(Some(true)).await;
}

#[tokio::test]
async fn g2_600_replaced_control_loses_pending_proof() {
    lost_response(Some(false)).await;
}

#[tokio::test]
async fn g2_600_unaccepted_control_keeps_legacy_ready_and_stop() {
    timeout(Duration::from_secs(10), async {
        let mut pair = Pair::start(false).await;
        for _ in 0..64 {
            pair.worker
                .audit(&GoNativeInputReconcileRequest::default())
                .await;
            pair.worker.received(false).await;
        }
        pair.worker.audit(&pair.request).await;
        pair.worker.received(false).await;
        pair.later(Frame::Stop).await;
        pair.close().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn g2_600_interrupted_pending_offer_cannot_restart_with_fresh_nonce() {
    timeout(Duration::from_secs(10), async {
        let mut pair = Pair::start(true).await;
        let mut blocker = pair.manual(Frame::Stop);
        blocker.execution_id = Uuid::new_v4().to_string();
        pair.worker.send(Hub::Command(blocker.clone())).await;
        pair.worker.stored(&blocker).await;
        pair.worker.audit(&pair.request).await;
        assert!(pair.worker.received(true).await.2);
        let stop = pair.manual(Frame::Stop);
        pair.worker.send(Hub::Command(stop.clone())).await;
        pair.request.observation.as_mut().unwrap().observation_id = Uuid::new_v4().to_string();
        pair.worker.audit(&pair.request).await;
        pair.worker.received(false).await;
        pair.worker.gate.notify_one();
        pair.worker.stored(&stop).await;
        pair.worker.gate.notify_one();
        pair.step(Frame::Stop).await;
        pair.close().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn g2_600_queue_expiry_does_not_buy_another_ipc_deadline() {
    timeout(Duration::from_secs(10), async {
        let mut pair = Pair::start(true).await;
        let mut blocker = pair.manual(Frame::Stop);
        blocker.execution_id = Uuid::new_v4().to_string();
        pair.worker.send(Hub::Command(blocker.clone())).await;
        pair.worker.stored(&blocker).await;
        pair.worker.audit(&pair.request).await;
        assert!(pair.worker.received(true).await.2);
        pair.worker.finished().await;
        pair.worker.heartbeat_without_proof().await;
        assert!(!pair.verification.is_closed());
        pair.worker.gate.notify_one();
        let stop = pair.manual(Frame::Stop);
        pair.worker.send(Hub::Command(stop.clone())).await;
        pair.worker.stored(&stop).await;
        pair.worker.gate.notify_one();
        pair.step(Frame::Stop).await;
        pair.close().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn g2_600_wrong_frames_exhaust_only_the_bounded_observation_budget() {
    timeout(Duration::from_secs(10), async {
        let mut pair = Pair::start(true).await;
        let mut wrong = pair.request.clone();
        wrong.command_sha256[0] ^= 1;
        for _ in 0..256 {
            wrong.observation.as_mut().unwrap().observation_id = Uuid::new_v4().to_string();
            pair.worker.audit(&wrong).await;
            pair.worker.received(false).await;
        }
        pair.worker.audit(&pair.request).await;
        pair.worker.received(false).await;
        pair.worker.heartbeat_without_proof().await;
        assert!(!pair.verification.is_closed());
        pair.later(Frame::Stop).await;
        pair.close().await;
    })
    .await
    .unwrap();
}
