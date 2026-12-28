use super::*;
use canterlot_proto::{
    go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1,
    go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1 as RECONCILE,
    worker::{
        ipc::{GoNativeInputReconcileReply as Reply, GoNativeInputReconcileRequest as Request},
        v1::{GoNativeInputDisposition as Disposition, GoNativeInputObservation},
    },
};
use tokio::net::UnixStream;

async fn fixture() -> Fixture {
    start_fixture(Fixture::new()).await
}

async fn start_fixture(mut f: Fixture) -> Fixture {
    let s = &mut f.supervisor;
    s.sj = Sj::create(&s.exec_dir).unwrap();
    s.record(Body::JournalOpened(JournalOpened {
        execution_id: s.spec.execution_id.to_string(),
        generation: s.spec.generation,
        supervisor_protocol_version: IPC_PROTOCOL_VERSION,
    }))
    .unwrap();
    let mut f = start_readiness_fixture(f).await;
    f.supervisor.sj.flush().unwrap();
    f.supervisor.drop_connection(f.conn_id);
    f
}

fn attach(s: &Supervisor, flag: Option<bool>) -> Down {
    Down::Attach(ipc::Attach {
        go_native_input_reconcile_v1: flag,
        protocol_version: IPC_PROTOCOL_VERSION,
        secret: s.secret.clone(),
        execution_id: s.spec.execution_id.to_string(),
        generation: s.spec.generation,
    })
}

async fn socket(f: &Fixture) -> (IpcServer, UnixStream) {
    let dir = f._dir.path().join("peer");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&dir)
        .unwrap();
    let server = IpcServer::bind(&dir, f.supervisor.secret.clone())
        .await
        .unwrap();
    let stream = UnixStream::connect(dir.join("ipc.sock")).await.unwrap();
    (server, stream)
}

async fn send(stream: &mut UnixStream, msg: Down) {
    write_message(stream, &ControlToSupervisor { msg: Some(msg) })
        .await
        .unwrap();
}

async fn receive(stream: &mut UnixStream) -> up::Msg {
    timeout(
        Duration::from_secs(5),
        read_message::<SupervisorToControl, _>(stream),
    )
    .await
    .expect("missing supervisor frame")
    .unwrap()
    .msg
    .unwrap()
}

fn request(delivery: &ipc::GoNativeInputDelivery, attached: &Attached) -> Request {
    let frame = delivery.delivery.as_ref().unwrap();
    Request {
        observation: Some(GoNativeInputObservation {
            observation_id: Uuid::new_v4().to_string(),
            correlation: delivery.correlation.clone(),
            offer_id: delivery.offer_id.clone(),
            sj_journal_id: attached.sj_journal_id.clone(),
        }),
        binding_sha256: native_go::fingerprint(frame.binding.as_ref().unwrap()).into(),
        delivery_sha256: native_go::fingerprint(frame).into(),
    }
}

fn check_reply(reply: Reply, request: &Request, outcome: Disposition, seq: u64, observed: bool) {
    assert_eq!(reply.observation, request.observation);
    assert_eq!(reply.disposition, outcome as i32);
    let sj = reply.sj.unwrap();
    assert_eq!(
        sj.journal_id,
        request.observation.as_ref().unwrap().sj_journal_id
    );
    assert_eq!(sj.frame_observed, Some(observed));
    assert_eq!(
        sj.intent_seq,
        (outcome == Disposition::Intent).then_some(seq)
    );
    assert_eq!(
        sj.through_seq,
        (outcome == Disposition::Prevented).then_some(seq)
    );
}

// Настоящие чтение и запись сокета. Границу между двумя решениями цикла
// задаёт сам тест, поэтому исход гонки не зависит от скорости диска.
struct Peer {
    stream: UnixStream,
    controls: mpsc::Receiver<Control>,
    attached: Attached,
}

impl Peer {
    async fn new(f: &mut Fixture, flag: Option<bool>) -> Self {
        let (server, mut stream) = socket(f).await;
        let (tx, mut controls) = mpsc::channel(CONTROL_QUEUE);
        let s = &mut f.supervisor;
        f.conn_id = s.next_conn;
        s.on_connection(server.accept().await.unwrap(), &tx);
        send(&mut stream, attach(s, flag)).await;
        s.on_control(controls.recv().await.unwrap()).await.unwrap();
        let up::Msg::Attached(attached) = receive(&mut stream).await else {
            panic!("missing attachment");
        };
        assert!(matches!(receive(&mut stream).await, up::Msg::CliStarted(_)));
        Self {
            stream,
            controls,
            attached,
        }
    }

    async fn step(&mut self, f: &mut Fixture, msg: Down) {
        send(&mut self.stream, msg).await;
        let control = timeout(Duration::from_secs(5), self.controls.recv())
            .await
            .unwrap()
            .unwrap();
        f.supervisor.on_control(control).await.unwrap();
    }

    async fn offer(&mut self, f: &mut Fixture) -> (ipc::GoNativeInputDelivery, Option<bool>) {
        let mut delivery = wrap_input(f);
        self.step(
            f,
            Down::GoNativeInputProbe(delivery.correlation.clone().unwrap()),
        )
        .await;
        let up::Msg::GoNativeInputReadinessReply(ready) = receive(&mut self.stream).await else {
            panic!("missing readiness");
        };
        assert_eq!(ready.correlation, delivery.correlation);
        assert_eq!(ready.status, Status::ProbeReady as i32);
        delivery.offer_id = ready.offer_id;
        (delivery, ready.go_native_input_reconcile_v1)
    }

    async fn stop(&mut self, f: &mut Fixture) {
        self.step(f, Down::Stop(Default::default())).await;
        assert!(matches!(f.supervisor.lifecycle, Lifecycle::Stopping(_)));
        assert_eq!(key_open_count(&f.key_watch), 0);
    }
}

#[tokio::test]
async fn g2_596_negotiated_attachment_marks_only_ready() {
    let mut f = fixture().await;
    let mut peer = Peer::new(&mut f, Some(true)).await;
    for name in [
        IPC_CAP_GO_NATIVE_EXECUTION_V1,
        CAPABILITY_GO_NATIVE_INPUT_READY_V1,
        RECONCILE,
    ] {
        assert!(
            peer.attached.ipc_capabilities.iter().any(|c| c == name),
            "{name}"
        );
    }
    let (_, flag) = peer.offer(&mut f).await;
    assert_eq!(flag, Some(true));
    let mut foreign = input_probe(&f);
    foreign.execution_generation += 1;
    peer.step(&mut f, Down::GoNativeInputProbe(foreign)).await;
    assert!(
        matches!(receive(&mut peer.stream).await, up::Msg::GoNativeInputReadinessReply(r)
        if r.status == Status::ProbeStale as i32 && r.go_native_input_reconcile_v1.is_none())
    );
    peer.stop(&mut f).await;
}

#[tokio::test]
async fn g2_596_legacy_and_release_keep_stop() {
    for (flag, gates) in [
        (None, ReleaseGates::tests_with_go_native_execution()),
        (Some(false), ReleaseGates::tests_with_go_native_execution()),
        (
            Some(true),
            ReleaseGates::tests_without_go_native_execution(),
        ),
        (Some(true), ReleaseGates::RELEASE),
    ] {
        let mut f = fixture().await;
        f.supervisor.release = gates;
        let mut peer = Peer::new(&mut f, flag).await;
        assert!(
            !peer
                .attached
                .ipc_capabilities
                .iter()
                .any(|c| c == RECONCILE)
        );
        if gates.go_native_execution() {
            let (delivery, got) = peer.offer(&mut f).await;
            assert_eq!(got, None);
            let req = request(&delivery, &peer.attached);
            peer.step(&mut f, Down::GoNativeInputReconcileRequest(req))
                .await;
            peer.step(&mut f, Down::GoNativeInputDelivery(delivery))
                .await;
            prepare_input(&mut f).await.unwrap();
            assert!(matches!(
                receive(&mut peer.stream).await,
                up::Msg::DeliverAck(_)
            ));
            assert_eq!(f.effects.lock().unwrap().transmit_calls.len(), 1);
        } else {
            assert!(
                !peer
                    .attached
                    .ipc_capabilities
                    .iter()
                    .any(|c| c == CAPABILITY_GO_NATIVE_INPUT_READY_V1)
            );
        }
        peer.stop(&mut f).await;
    }
}

#[tokio::test]
async fn g2_596_untouched_offer_fenced_before_late_frame() {
    let mut f = fixture().await;
    let mut peer = Peer::new(&mut f, Some(true)).await;
    let (delivery, _) = peer.offer(&mut f).await;
    let req = request(&delivery, &peer.attached);
    peer.step(&mut f, Down::GoNativeInputReconcileRequest(req))
        .await;
    assert!(!f.supervisor.consume_native_input_offer(
        f.conn_id,
        delivery.correlation.as_ref().unwrap(),
        &delivery.offer_id
    ));
    peer.step(&mut f, Down::GoNativeInputDelivery(delivery))
        .await;
    assert!(
        matches!(receive(&mut peer.stream).await, up::Msg::GoNativeInputReadinessReply(r)
        if r.status == Status::DeliveryStale as i32 && r.go_native_input_reconcile_v1.is_none())
    );
    assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
    assert_eq!(f.supervisor.sj.next_seq(), peer.attached.last_sj_seq + 1);
    peer.stop(&mut f).await;
}

#[tokio::test]
async fn g2_596_fifo_fences_pending_frame() {
    let mut f = fixture().await;
    let mut peer = Peer::new(&mut f, Some(true)).await;
    let (delivery, _) = peer.offer(&mut f).await;
    let req = request(&delivery, &peer.attached);
    let (resume, gate) = tokio::sync::oneshot::channel();
    f.supervisor.input_readiness.before_verification = Some(gate);
    send(&mut peer.stream, Down::GoNativeInputDelivery(delivery)).await;
    send(&mut peer.stream, Down::GoNativeInputReconcileRequest(req)).await;
    for _ in 0..2 {
        f.supervisor
            .on_control(peer.controls.recv().await.unwrap())
            .await
            .unwrap();
    }
    assert!(resume.is_closed(), "verification still owns the frame");
    assert!(f.supervisor.received_table().is_empty());
    assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
    assert_eq!(f.supervisor.sj.next_seq(), peer.attached.last_sj_seq + 1);
    peer.stop(&mut f).await;
}

#[tokio::test]
async fn g2_596_intent_before_adapter_is_historical() {
    let mut f = fixture().await;
    let mut peer = Peer::new(&mut f, Some(true)).await;
    let (delivery, _) = peer.offer(&mut f).await;
    let req = request(&delivery, &peer.attached);
    peer.step(&mut f, Down::GoNativeInputDelivery(delivery))
        .await;
    let seq = f.supervisor.sj.next_seq();
    f.supervisor.sj.enable_ship(0);
    f.supervisor.sj.fail_reads = true;
    assert!(
        prepare_input(&mut f)
            .await
            .is_err_and(|e| e.is_storage_failure())
    );
    f.supervisor.sj.fail_reads = false;
    peer.step(&mut f, Down::GoNativeInputReconcileRequest(req.clone()))
        .await;
    let probe = req
        .observation
        .as_ref()
        .unwrap()
        .correlation
        .clone()
        .unwrap();
    peer.step(&mut f, Down::GoNativeInputProbe(probe)).await;
    let up::Msg::GoNativeInputReconcileReply(reply) = receive(&mut peer.stream).await else {
        panic!("probe overtook historical intent");
    };
    check_reply(reply, &req, Disposition::Intent, seq, true);
    assert_eq!(f.supervisor.sj.next_seq(), seq + 1);
    assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
    peer.stop(&mut f).await;
}

async fn finish_scan(f: &mut Fixture) {
    timeout(Duration::from_secs(5), f.supervisor.input_audit.wait())
        .await
        .expect("missing journal scan");
    f.supervisor.finish_input_audit();
}

async fn reply(peer: &mut Peer) -> Reply {
    let up::Msg::GoNativeInputReconcileReply(result) = receive(&mut peer.stream).await else {
        panic!("missing observation");
    };
    result
}

async fn unknown(peer: &mut Peer, req: &Request) {
    let result = reply(peer).await;
    assert_eq!(result.observation, req.observation);
    assert_eq!(result.disposition, Disposition::Unknown as i32);
    assert!(result.sj.is_none());
}

#[tokio::test]
async fn g2_596_mismatches_and_reused_nonce_preserve_the_actual_frame() {
    let mut f = fixture().await;
    let mut peer = Peer::new(&mut f, Some(true)).await;
    let (delivery, _) = peer.offer(&mut f).await;
    peer.step(&mut f, Down::GoNativeInputDelivery(delivery.clone()))
        .await;
    for field in ["frame", "binding", "sj", "probe", "offer", "nonce"] {
        let mut req = request(&delivery, &peer.attached);
        let key = req.observation.as_mut().unwrap();
        match field {
            "frame" => req.delivery_sha256[0] ^= 1,
            "binding" => req.binding_sha256[0] ^= 1,
            "sj" => key.sj_journal_id = Uuid::new_v4().to_string(),
            "probe" => key.correlation.as_mut().unwrap().dispatch_attempt += 1,
            "offer" => key.offer_id = Uuid::new_v4().to_string(),
            "nonce" => key.observation_id.clone_from(&key.offer_id),
            _ => unreachable!(),
        }
        peer.step(&mut f, Down::GoNativeInputReconcileRequest(req.clone()))
            .await;
        unknown(&mut peer, &req).await;
        let mut corrected = request(&delivery, &peer.attached);
        corrected.observation.as_mut().unwrap().observation_id =
            req.observation.unwrap().observation_id;
        peer.step(&mut f, Down::GoNativeInputReconcileRequest(corrected))
            .await;
    }
    let seq = f.supervisor.sj.next_seq();
    prepare_input(&mut f).await.unwrap();
    assert!(
        matches!(receive(&mut peer.stream).await, up::Msg::DeliverAck(ack) if ack.result == "accepted_for_gate")
    );
    let req = request(&delivery, &peer.attached);
    for _ in 0..2 {
        peer.step(&mut f, Down::GoNativeInputReconcileRequest(req.clone()))
            .await;
    }
    check_reply(reply(&mut peer).await, &req, Disposition::Intent, seq, true);
    peer.step(&mut f, Down::GoNativeInputDelivery(delivery))
        .await;
    assert!(
        matches!(receive(&mut peer.stream).await, up::Msg::DeliverAck(ack) if ack.result == "duplicate")
    );
    assert_eq!(f.effects.lock().unwrap().transmit_calls.len(), 1);
    let bodies = shipped_bodies(&mut f.supervisor);
    assert_eq!(
        bodies
            .iter()
            .filter(|b| matches!(b, Body::TransmissionStarted(_)))
            .count(),
        1
    );
    assert_eq!(
        bodies
            .iter()
            .filter(|b| matches!(b, Body::InputAccepted(_)))
            .count(),
        1
    );
    peer.stop(&mut f).await;
}

#[tokio::test]
async fn g2_596_direct_or_switched_delivery_is_not_fixed_text() {
    for switched in [false, true] {
        let mut f = fixture().await;
        let mut peer = Peer::new(&mut f, Some(true)).await;
        let (mut delivery, _) = peer.offer(&mut f).await;
        let frame = delivery.delivery.as_mut().unwrap();
        let command = frame.deliver.as_mut().unwrap().command.as_mut().unwrap();
        let Some(Kind::GoNativeInput(operation)) = &mut command.kind else {
            unreachable!()
        };
        if switched {
            frame.binding.as_mut().unwrap().pricing = GoPricing::Free as i32;
            operation.binding.clone_from(&frame.binding);
        } else {
            operation.input.as_mut().unwrap().direct_owner_input = true;
        }
        assert!(canterlot_proto::go_native_input_readiness::valid_ipc_delivery(&delivery));
        let mut req = request(&delivery, &peer.attached);
        req.binding_sha256 = native_go::fingerprint(&f.binding).into();
        let (resume, gate) = tokio::sync::oneshot::channel();
        f.supervisor.input_readiness.before_verification = Some(gate);
        peer.step(&mut f, Down::GoNativeInputDelivery(delivery))
            .await;
        peer.step(&mut f, Down::GoNativeInputReconcileRequest(req.clone()))
            .await;
        unknown(&mut peer, &req).await;
        assert!(!resume.is_closed());
        peer.stop(&mut f).await;
        assert!(resume.is_closed());
        assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
    }
}

#[tokio::test]
async fn g2_596_loss_or_progress_during_scan_holds_unknown() {
    for fault in ["loss", "progress", "size"] {
        let mut f = fixture().await;
        let mut peer = Peer::new(&mut f, Some(true)).await;
        let (delivery, _) = peer.offer(&mut f).await;
        let (resume, gate) = tokio::sync::oneshot::channel();
        f.supervisor.input_audit.before_scan = Some(gate);
        let req = request(&delivery, &peer.attached);
        peer.step(&mut f, Down::GoNativeInputReconcileRequest(req.clone()))
            .await;
        let sj = f.supervisor.exec_dir.join("sj");
        match fault {
            "loss" => std::fs::write(sj.join("truncated"), b"1").unwrap(),
            "size" => std::fs::File::create(sj.join("extra"))
                .unwrap()
                .set_len(3 * 1024 * 1024)
                .unwrap(),
            _ => {
                f.supervisor
                    .record(Body::PhaseChanged(Default::default()))
                    .unwrap();
                f.supervisor.sj.flush().unwrap();
            }
        }
        resume.send(()).unwrap();
        finish_scan(&mut f).await;
        unknown(&mut peer, &req).await;
        peer.step(&mut f, Down::GoNativeInputDelivery(delivery))
            .await;
        assert!(
            matches!(receive(&mut peer.stream).await, up::Msg::GoNativeInputReadinessReply(r) if r.status == Status::DeliveryStale as i32)
        );
        assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
        assert_eq!(f.supervisor.sj.acked_seq(), 0);
        peer.stop(&mut f).await;
    }
}

#[tokio::test]
async fn g2_596_replacement_drops_old_scan_and_verified_completion() {
    let mut f = fixture().await;
    let mut old = Peer::new(&mut f, Some(true)).await;
    let (first, _) = old.offer(&mut f).await;
    let req = request(&first, &old.attached);
    old.step(&mut f, Down::GoNativeInputDelivery(first.clone()))
        .await;
    let prepared =
        native_input_readiness::native_input_prepared(&mut f.supervisor.input_readiness).await;
    assert!(prepared.result.is_ok());
    let (resume, gate) = tokio::sync::oneshot::channel();
    f.supervisor.input_audit.before_scan = Some(gate);
    send(
        &mut old.stream,
        Down::GoNativeInputReconcileRequest(req.clone()),
    )
    .await;
    let control = old.controls.recv().await.unwrap();
    let (tx, mut rx) = mpsc::channel(1);
    tx.try_send(control).unwrap();
    f.supervisor
        .finish_native_input_preparation(prepared, &mut rx)
        .await
        .unwrap();

    let mut peer = Peer::new(&mut f, Some(true)).await;
    let (second, _) = peer.offer(&mut f).await;
    let second_req = request(&second, &peer.attached);
    old.step(&mut f, Down::GoNativeInputReconcileRequest(second_req))
        .await;
    peer.step(&mut f, Down::GoNativeInputDelivery(second)).await;
    resume.send(()).unwrap();
    finish_scan(&mut f).await;
    let stale = request(&first, &old.attached);
    peer.step(&mut f, Down::GoNativeInputReconcileRequest(stale.clone()))
        .await;
    unknown(&mut peer, &stale).await;
    prepare_input(&mut f).await.unwrap();
    assert!(matches!(
        receive(&mut peer.stream).await,
        up::Msg::DeliverAck(_)
    ));
    assert_eq!(f.effects.lock().unwrap().transmit_calls.len(), 1);
    peer.stop(&mut f).await;
}

#[tokio::test]
async fn g2_596_late_verification_and_replayed_nonce_cannot_retire_successor() {
    let mut f = fixture().await;
    let mut peer = Peer::new(&mut f, Some(true)).await;
    let (delivery, _) = peer.offer(&mut f).await;
    let req = request(&delivery, &peer.attached);
    peer.step(&mut f, Down::GoNativeInputDelivery(delivery))
        .await;
    let prepared =
        native_input_readiness::native_input_prepared(&mut f.supervisor.input_readiness).await;
    assert!(prepared.result.is_ok());
    peer.step(&mut f, Down::GoNativeInputReconcileRequest(req.clone()))
        .await;
    let (next, _) = peer.offer(&mut f).await;
    let mut replay = request(&next, &peer.attached);
    replay
        .observation
        .as_mut()
        .unwrap()
        .observation_id
        .clone_from(&req.observation.as_ref().unwrap().observation_id);
    peer.step(&mut f, Down::GoNativeInputDelivery(next)).await;
    peer.step(&mut f, Down::GoNativeInputReconcileRequest(replay))
        .await;
    f.supervisor
        .on_native_input_prepared(prepared)
        .await
        .unwrap();
    finish_scan(&mut f).await;
    let seq = peer.attached.last_sj_seq;
    check_reply(
        reply(&mut peer).await,
        &req,
        Disposition::Prevented,
        seq,
        true,
    );
    assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
    prepare_input(&mut f).await.unwrap();
    assert!(matches!(
        receive(&mut peer.stream).await,
        up::Msg::DeliverAck(_)
    ));
    assert_eq!(f.effects.lock().unwrap().transmit_calls.len(), 1);
    peer.stop(&mut f).await;
}

#[tokio::test]
async fn g2_596_full_reply_queue_drops_proof_and_preserves_stop() {
    let mut f = fixture().await;
    let mut peer = Peer::new(&mut f, Some(true)).await;
    let (delivery, _) = peer.offer(&mut f).await;
    let req = request(&delivery, &peer.attached);
    // Управляем заполнением очереди, не полагаясь на размер буфера ядра.
    let (tx, mut rx) = mpsc::channel(2);
    for _ in 0..2 {
        tx.try_send(SupervisorToControl::default()).unwrap();
    }
    f.supervisor.conns.get_mut(&f.conn_id).unwrap().tx = tx;
    peer.step(&mut f, Down::GoNativeInputReconcileRequest(req.clone()))
        .await;
    finish_scan(&mut f).await;
    assert_eq!(f.supervisor.attached, Some(f.conn_id));
    assert_eq!(rx.len(), 2);
    for _ in 0..2 {
        rx.try_recv().unwrap();
    }
    peer.step(&mut f, Down::GoNativeInputReconcileRequest(req))
        .await;
    peer.step(&mut f, Down::GoNativeInputDelivery(delivery))
        .await;
    assert!(
        matches!(rx.try_recv().unwrap().msg, Some(up::Msg::GoNativeInputReadinessReply(r)) if r.status == Status::DeliveryStale as i32)
    );
    assert!(rx.try_recv().is_err());
    assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
    peer.stop(&mut f).await;
}

#[tokio::test]
async fn g2_596_timeout_never_restarts_a_blocked_reader() {
    let mut f = fixture().await;
    let mut peer = Peer::new(&mut f, Some(true)).await;
    let (first, _) = peer.offer(&mut f).await;
    let (resume, gate) = tokio::sync::oneshot::channel();
    f.supervisor.input_audit.before_scan = Some(gate);
    let req = request(&first, &peer.attached);
    peer.step(&mut f, Down::GoNativeInputReconcileRequest(req.clone()))
        .await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(3)).await;
    finish_scan(&mut f).await;
    tokio::time::resume();
    unknown(&mut peer, &req).await;
    let (next, _) = peer.offer(&mut f).await;
    let second = request(&next, &peer.attached);
    peer.step(&mut f, Down::GoNativeInputReconcileRequest(second.clone()))
        .await;
    unknown(&mut peer, &second).await;
    peer.stop(&mut f).await;
    resume.send(()).unwrap();
}

// Настоящий цикл обслуживает и приём, и подготовку, и доставку журнала до
// подтверждения последней записи. Проверку кадра удерживает одноразовый канал.
async fn loop_case(observed: bool, slow: bool) {
    let mut f = fixture().await;
    let (server, mut stream) = socket(&f).await;
    let hello = attach(&f.supervisor, Some(true));
    let mut delivery = wrap_input(&f);
    let (verification, gate) = tokio::sync::oneshot::channel();
    f.supervisor.input_readiness.before_verification = Some(gate);
    let (scan, gate) = tokio::sync::oneshot::channel();
    f.supervisor.input_audit.before_scan = slow.then_some(gate);
    let peer = async move {
        send(&mut stream, hello).await;
        let up::Msg::Attached(attached) = receive(&mut stream).await else {
            panic!("missing attachment")
        };
        assert!(attached.received.is_empty());
        assert!(matches!(receive(&mut stream).await, up::Msg::CliStarted(_)));
        send(
            &mut stream,
            Down::GoNativeInputProbe(delivery.correlation.clone().unwrap()),
        )
        .await;
        let up::Msg::GoNativeInputReadinessReply(ready) = receive(&mut stream).await else {
            panic!("missing offer")
        };
        assert_eq!(ready.go_native_input_reconcile_v1, Some(true));
        delivery.offer_id = ready.offer_id;
        let req = request(&delivery, &attached);
        if observed {
            send(&mut stream, Down::GoNativeInputDelivery(delivery.clone())).await;
        }
        for _ in 0..2 {
            send(
                &mut stream,
                Down::GoNativeInputReconcileRequest(req.clone()),
            )
            .await;
        }
        if !slow {
            let up::Msg::GoNativeInputReconcileReply(result) = receive(&mut stream).await else {
                panic!("missing prevention");
            };
            check_reply(
                result,
                &req,
                Disposition::Prevented,
                attached.last_sj_seq,
                observed,
            );
        }
        send(&mut stream, Down::GoNativeInputDelivery(delivery)).await;
        assert!(
            matches!(receive(&mut stream).await, up::Msg::GoNativeInputReadinessReply(r)
            if r.status == Status::DeliveryStale as i32 && r.go_native_input_reconcile_v1.is_none())
        );
        assert_eq!(verification.is_closed(), observed);
        // Повреждённые запросы не занимают очередь ответов.
        for _ in 0..=CONTROL_QUEUE {
            send(
                &mut stream,
                Down::GoNativeInputReconcileRequest(Request::default()),
            )
            .await;
        }
        send(&mut stream, Down::ShipFrom(Default::default())).await;
        let up::Msg::SjBatch(initial) = receive(&mut stream).await else {
            panic!("missing initial journal")
        };
        assert_eq!(initial.journal_id, attached.sj_journal_id);
        assert_eq!(initial.records.last().unwrap().seq, attached.last_sj_seq);
        assert!(initial.records.iter().all(|r| !matches!(
            r.body.as_ref().and_then(|b| b.body.as_ref()),
            Some(Body::TransmissionStarted(_) | Body::InputAccepted(_))
        )));
        let mut last = attached.last_sj_seq;
        send(&mut stream, Down::SjAck(ipc::SjAck { up_to_seq: last })).await;
        send(&mut stream, Down::Stop(Default::default())).await;
        let mut closed = false;
        loop {
            match receive(&mut stream).await {
                up::Msg::SjBatch(batch) => {
                    assert_eq!(batch.journal_id, attached.sj_journal_id);
                    for record in batch.records {
                        last += 1;
                        assert_eq!(record.seq, last);
                        match record.body.unwrap().body.unwrap() {
                            Body::JournalClosed(c) => {
                                assert_eq!(c.reason, "user_stop");
                                closed = true;
                            }
                            Body::TransmissionStarted(_) | Body::InputAccepted(_) => {
                                panic!("unexpected input")
                            }
                            _ => {}
                        }
                    }
                    send(&mut stream, Down::SjAck(ipc::SjAck { up_to_seq: last })).await;
                }
                up::Msg::Exited(_) => break,
                _ => panic!("unexpected response while stopping"),
            }
        }
        assert!(closed);
        if slow {
            scan.send(()).unwrap();
        }
    };
    let run = f.supervisor.event_loop(
        server,
        mpsc::unbounded_channel().1,
        mpsc::unbounded_channel().1,
    );
    let (result, ()) = timeout(Duration::from_secs(12), async { tokio::join!(run, peer) })
        .await
        .expect("loop did not exit");
    assert_eq!(result.unwrap(), ExitCode::SUCCESS);
    assert!(f.supervisor.received_table().is_empty());
    assert_eq!(f.supervisor.sj.next_seq(), f.supervisor.sj.acked_seq() + 1);
    assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
    assert_eq!(key_open_count(&f.key_watch), 0);
}

#[tokio::test]
async fn g2_596_loop_observes_only_preceding_frames() {
    for observed in [false, true] {
        loop_case(observed, false).await;
    }
}

#[tokio::test]
async fn g2_596_loop_stalled_scan_allows_relay_stop_and_exit() {
    loop_case(true, true).await;
}

#[path = "native_input_control.rs"]
mod control;
