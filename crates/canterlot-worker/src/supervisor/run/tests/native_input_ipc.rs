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
    let mut f = Fixture::new();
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
    for flag in [None, Some(false), Some(true)] {
        let mut f = fixture().await;
        if flag == Some(true) {
            f.supervisor.release = ReleaseGates::RELEASE;
        }
        let mut peer = Peer::new(&mut f, flag).await;
        assert!(
            !peer
                .attached
                .ipc_capabilities
                .iter()
                .any(|c| c == RECONCILE)
        );
        if flag != Some(true) {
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
