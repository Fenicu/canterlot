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
        (catalog, None),
        (catalog, Some(ReleaseGates::RELEASE)),
    ] {
        let caps = offered(gates, opt_in).await;
        assert!(!caps.iter().any(|c| c == AUDIT));
    }
}

#[tokio::test]
async fn g2_609_opted_in_catalog_offers_reconciliation() {
    let catalog = ReleaseGates::tests_with_native_input_and_catalog();
    let caps = offered(catalog, Some(catalog)).await;
    assert!(caps.iter().any(|c| c == AUDIT));
}

use crate::session::input_audit::Event;
use canterlot_proto::worker::v1::{
    GoNativeInputReadinessReply, GoNativeInputReconcileReply, GoNativeInputReconcileRequest,
};
use std::sync::Arc;
use tokio::sync::{Notify, mpsc, oneshot};

pub(crate) struct ControlPeer {
    hub: support::ProtocolHub,
    pub shared: Arc<crate::exec::Shared>,
    pub gate: Arc<Notify>,
    pub cj: String,
    events: mpsc::Receiver<Event>,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<Result<(), crate::session::WorkerError>>,
}

impl ControlPeer {
    pub async fn start(config: &crate::config::WorkerConfig, accept: bool) -> Self {
        let mut caps = capabilities();
        caps.extend(["exec_v1".into(), "pilot_v1".into()]);
        caps.retain(|c| accept || c != AUDIT);
        let (mut hub, unused) = support::ProtocolHub::start(support::Behavior {
            generation: config.restore_generation,
            capabilities: caps,
            ..Default::default()
        })
        .await;
        drop(unused);
        hub.config.machine_id = config.machine_id;
        hub.config.go_profiles.clone_from(&config.go_profiles);
        hub.config.data_dir.clone_from(&config.data_dir);
        support::seed_npm_cache(&config.data_dir, "0.0.0");
        let store = WorkerStore::open(&config.data_dir).unwrap();
        let mut worker = Worker::new(hub.config.clone(), store)
            .with_release_gates(NATIVE)
            .with_input_reconciliation_for_tests();
        let gate = Arc::new(Notify::new());
        worker.command_gate = Some(gate.clone());
        let (tx, events) = mpsc::channel(16);
        worker.audit_events = Some(tx);
        let (send, shared) = oneshot::channel();
        worker.install_test_actor = Some(Box::new(move |manager| {
            assert!(send.send(manager.shared()).is_ok());
        }));
        let mut state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let task = tokio::spawn(worker.run(shutdown));
        wait_live(&mut state).await;
        let hello = next_hello(&mut hub).await;
        assert!(hello.optional_capabilities.iter().any(|c| c == AUDIT));
        let data = next_data_hello(&mut hub).await;
        assert_eq!(hello.connection_id, data.connection_id);
        assert!(data.data_incarnation.is_some());
        Self {
            hub,
            shared: shared.await.unwrap(),
            gate,
            cj: hello.cj_journal_id,
            events,
            stop,
            task,
        }
    }

    pub async fn seed(&self, start: Command, journal: Uuid) {
        super::native_probe_relay::seed_attached_owner(self.shared.store.clone(), start, journal)
            .await;
    }

    pub async fn send(&self, msg: control_down::Msg) {
        self.hub.send(ControlDown { msg: Some(msg) }).await;
    }

    pub async fn audit(&self, request: &GoNativeInputReconcileRequest) {
        self.send(control_down::Msg::GoNativeInputReconcileRequest(
            request.clone(),
        ))
        .await;
    }

    pub async fn ready(&mut self) -> GoNativeInputReadinessReply {
        super::native_probe_relay::next_readiness_reply(&mut self.hub).await
    }

    pub async fn stored(&mut self, command: &Command) {
        super::super::wait_command_stored(&mut self.hub, &command.command_id).await;
    }

    pub async fn received(&mut self, expected: bool) -> (usize, bool, bool) {
        let Some(Event::Received {
            queued,
            storing,
            executing,
            admitted,
        }) = self.events.recv().await
        else {
            panic!("missing Control request")
        };
        assert_eq!(admitted, expected);
        (queued, storing, executing)
    }

    pub async fn finished(&mut self) {
        assert_eq!(self.events.recv().await, Some(Event::Finished));
    }

    pub async fn proof(&mut self) -> GoNativeInputReconcileReply {
        loop {
            if let support::Observed::Control(message) = self.hub.event().await
                && let Some(control_up::Msg::GoNativeInputReconcileReply(reply)) = message.msg
            {
                return reply;
            }
        }
    }

    pub async fn heartbeat_without_proof(&mut self) {
        // Пропускаем ранее принятые heartbeat. Любой ответ до следующего
        // heartbeat на том же упорядоченном потоке был бы виден здесь.
        loop {
            let (event, fresh) = match self.hub.events.try_recv() {
                Ok(event) => (event, false),
                Err(_) => (self.hub.event().await, true),
            };
            match event {
                support::Observed::Control(message) => match message.msg {
                    Some(control_up::Msg::GoNativeInputReconcileReply(_)) => {
                        panic!("unexpected proof")
                    }
                    Some(control_up::Msg::Heartbeat(_)) if fresh => return,
                    _ => {}
                },
                support::Observed::Hello(..) => panic!("unexpected reconnect"),
                _ => {}
            }
        }
    }

    pub async fn replace(&mut self, data: bool) {
        let failure = tonic::Status::unavailable("synthetic disconnect");
        if data {
            self.hub.fail_data(failure).await;
        } else {
            self.hub.fail(failure).await;
        }
        loop {
            match self.hub.event().await {
                support::Observed::Hello(h, _)
                    if data && h.stream_kind == StreamKind::Data as i32 =>
                {
                    return;
                }
                support::Observed::Hello(h, _)
                    if !data && h.stream_kind == StreamKind::Control as i32 =>
                {
                    assert!(!h.optional_capabilities.iter().any(|c| c == AUDIT));
                    next_data_hello(&mut self.hub).await;
                    return;
                }
                support::Observed::Control(m)
                    if matches!(m.msg, Some(control_up::Msg::GoNativeInputReconcileReply(_))) =>
                {
                    panic!("proof escaped before disconnect")
                }
                _ => {}
            }
        }
    }

    pub async fn close(self) {
        self.stop.send_replace(true);
        drop(self.shared);
        self.task.await.unwrap().unwrap();
    }
}
