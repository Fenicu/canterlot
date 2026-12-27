use super::*;
use canterlot_proto::{
    go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1, release::ReleaseGates,
};

const ENABLED: ReleaseGates = ReleaseGates::tests_with_go_native_execution();

fn capabilities() -> Vec<String> {
    [
        IPC_CAP_GO_NATIVE_EXECUTION_V1,
        CAPABILITY_GO_NATIVE_INPUT_READY_V1,
        CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1,
        IPC_CAP_SHUTDOWN_STOP,
    ]
    .map(str::to_owned)
    .into()
}

async fn attach(f: &mut Fixture, gates: ReleaseGates, caps: Vec<String>) -> Option<bool> {
    f.manager.set_release_gates(gates);
    let path = f._root.path().join("synthetic.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let secret = b"synthetic-attach";
    let (linked, (peer, flag)) = tokio::join!(
        spawn::connect_attach(&path, secret, f.actor.id, 1, Some(std::process::id()), None),
        async {
            let (mut client, _) = listener.accept().await.unwrap();
            let down::Msg::Attach(request) = read_catalog_down(&mut client).await else {
                panic!("expected attach");
            };
            assert!(request.secret == secret);
            assert_eq!(request.execution_id, f.actor.id.to_string());
            write_catalog_up(
                &mut client,
                up::Msg::Attached(Attached {
                    sj_journal_id: f.journal.to_string(),
                    last_sj_seq: 7,
                    acked_sj_seq: 3,
                    ipc_capabilities: caps,
                    ..Default::default()
                }),
            )
            .await;
            (client, request.go_native_input_reconcile_v1)
        }
    );
    let linked = linked.unwrap();
    linked.write.writable().await.unwrap();
    f.actor.relink(linked);
    f.peer = peer;
    flag
}

async fn probe(f: &mut Fixture, flag: Option<bool>) -> Option<GoNativeInputDelivery> {
    let (tx, mut rx) = mpsc::channel(1);
    let correlation = f.correlation();
    f.control.try_probe(correlation.clone(), &tx);
    let native_probe::Ingress::Probe(request) = f.ingress().await else {
        panic!("probe not admitted");
    };
    f.actor.on_native_probe(request);
    assert_eq!(
        read_catalog_down(&mut f.peer).await,
        down::Msg::GoNativeInputProbe(correlation.clone())
    );
    let reply = GoNativeInputReadinessReply {
        correlation: Some(correlation.clone()),
        status: GoNativeInputReadinessStatus::ProbeReady as i32,
        offer_id: Uuid::now_v7().to_string(),
        go_native_input_reconcile_v1: flag,
    };
    write_catalog_up(
        &mut f.peer,
        up::Msg::GoNativeInputReadinessReply(reply.clone()),
    )
    .await;
    // Маркер после ответа отличает отбрасывание в читателе от задержки.
    write_catalog_up(&mut f.peer, up::Msg::CliStarted(Default::default())).await;
    loop {
        match timeout(BOUND, recv_up(&mut f.actor.link)).await.unwrap() {
            Some(Up::ProbeReply(original, observed, _permit)) => {
                f.actor.on_native_probe_reply(original, observed)
            }
            Some(Up::Msg(up::Msg::CliStarted(_))) => break,
            _ => panic!("unexpected IPC event"),
        }
    }
    let control_up::Msg::GoNativeInputReadinessReply(relayed) = rx.try_recv().ok()?.msg? else {
        panic!("unexpected Control event")
    };
    assert_eq!(relayed, reply);
    Some(GoNativeInputDelivery {
        correlation: Some(correlation),
        offer_id: reply.offer_id,
        command: Some(f.input.clone()),
    })
}

#[tokio::test]
async fn g2_597_explicit_attach() {
    let mut f = text_fixture().await;
    let flag = attach(&mut f, ENABLED, capabilities()).await;
    f.close().await;
    assert_eq!(flag, Some(true));
}

#[tokio::test]
async fn g2_597_negotiated_ready_is_relayed() {
    let mut f = text_fixture().await;
    attach(&mut f, ENABLED, capabilities()).await;
    let ready = probe(&mut f, Some(true)).await;
    f.close().await;
    assert!(
        ready.is_some(),
        "negotiated Ready disappeared before the IPC marker"
    );
}

#[tokio::test]
async fn g2_597_release_ignores_unsolicited_flag() {
    let mut f = text_fixture().await;
    assert_eq!(
        attach(&mut f, ReleaseGates::RELEASE, capabilities()).await,
        None
    );
    assert!(probe(&mut f, Some(true)).await.is_none());
    assert!(probe(&mut f, None).await.is_some());
    f.close().await;
}
