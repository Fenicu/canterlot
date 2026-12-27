use super::*;
use canterlot_proto::{
    go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1 as READY,
    go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1 as AUDIT,
};

const NATIVE: ReleaseGates = ReleaseGates::tests_with_go_native_execution();

fn capabilities() -> Vec<String> {
    [CAP, READY, AUDIT, CAPABILITY_DATA_INCARNATION_V1]
        .map(str::to_owned)
        .into()
}

async fn offered(gates: ReleaseGates, opt_in: Option<ReleaseGates>) -> Vec<String> {
    let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
        capabilities: capabilities(),
        ..Default::default()
    })
    .await;
    let _profile = configure_native(&mut hub.config);
    let mut worker = Worker::new(hub.config.clone(), store).with_release_gates(gates);
    if let Some(opt_in) = opt_in {
        worker.install_test_actor = Some(Box::new(move |manager| {
            manager.set_input_reconciliation_for_tests(opt_in);
        }));
    }
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_live(&mut state).await;
    let hello = next_hello(&mut hub).await;
    stop.send_replace(true);
    join.await.unwrap().unwrap();
    hello.optional_capabilities
}

#[tokio::test]
async fn g2_600_opted_in_worker_offers_audit_on_control() {
    let caps = offered(NATIVE, Some(NATIVE)).await;
    assert!(caps.iter().any(|c| c == CAP));
    assert!(caps.iter().any(|c| c == READY));
    assert!(caps.iter().any(|c| c == AUDIT), "Control omitted audit");
}

#[tokio::test]
async fn g2_600_release_catalog_and_default_stay_closed() {
    let catalog = ReleaseGates::tests_with_native_input_and_catalog();
    for (gates, opt_in) in [
        (ReleaseGates::RELEASE, Some(NATIVE)),
        (NATIVE, None),
        (NATIVE, Some(ReleaseGates::RELEASE)),
        (NATIVE, Some(catalog)),
        (catalog, Some(NATIVE)),
    ] {
        let caps = offered(gates, opt_in).await;
        assert!(!caps.iter().any(|c| c == AUDIT));
    }
}
