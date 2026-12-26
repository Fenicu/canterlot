use super::{Actor, down, try_send_frame};
use crate::exec::{NativeDispatch, NativeHubLink, Shared};
use canterlot_proto::{
    go_native_input_readiness::{CAPABILITY_GO_NATIVE_INPUT_READY_V1, valid_probe, valid_reply},
    limits::IPC_CAP_GO_NATIVE_EXECUTION_V1,
    worker::v1::{
        ControlUp, GoNativeInputProbe, GoNativeInputReadinessReply,
        GoNativeInputReadinessStatus as Status, control_up,
    },
};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::mpsc;
use uuid::Uuid;

pub(in crate::exec) struct ProbeRoute {
    epoch: u64,
    generation: u64,
    send: mpsc::Sender<Probe>,
}

pub(super) struct ProbeAttachment {
    shared: Arc<Shared>,
    id: Uuid,
    epoch: u64,
    receive: mpsc::Receiver<Probe>,
    // Последний UUID сохраняется на этой IPC-привязке после ответа и смены Control.
    last_request: Option<String>,
    pending: Option<Arc<Probe>>,
    replies: ReplyGate,
}

pub(super) struct Probe {
    request: GoNativeInputProbe,
    dispatch: NativeDispatch,
    reply_to: mpsc::Sender<ControlUp>,
}

pub(super) type ReplyGate = Arc<Mutex<Option<Weak<Probe>>>>;

/// Сопоставление выполняется до очереди актора, пока ответ ещё на своём IPC.
pub(super) fn take_for_reply(
    gate: &ReplyGate,
    reply: &GoNativeInputReadinessReply,
) -> Option<Arc<Probe>> {
    if !probe_reply(reply) {
        return None;
    }
    let mut slot = gate.lock().expect("probe reply lock");
    let probe = slot.as_ref()?.upgrade()?;
    if reply.correlation.as_ref() != Some(&probe.request) || !probe.dispatch.is_live() {
        return None;
    }
    *slot = None;
    Some(probe)
}

impl NativeHubLink {
    pub(crate) fn try_probe(
        &self,
        request: GoNativeInputProbe,
        reply_to: &mpsc::Sender<ControlUp>,
    ) {
        let Some(dispatch) = self.dispatch.as_ref().filter(|dispatch| dispatch.is_live()) else {
            return;
        };
        if !valid_probe(&request) {
            return;
        }
        let Ok(id) = Uuid::parse_str(&request.execution_id) else {
            return;
        };
        let routes = self
            .shared
            .native_probe_routes
            .lock()
            .expect("probe routes lock");
        if let Some(route) = routes.get(&id)
            && route.generation == request.execution_generation
        {
            let _ = route.send.try_send(Probe {
                request,
                dispatch: dispatch.clone(),
                reply_to: reply_to.clone(),
            });
        }
    }
}

pub(super) fn attached_capable(explicit_capabilities: &[String]) -> bool {
    cfg!(feature = "test-seams")
        && [
            IPC_CAP_GO_NATIVE_EXECUTION_V1,
            CAPABILITY_GO_NATIVE_INPUT_READY_V1,
        ]
        .iter()
        .all(|required| explicit_capabilities.iter().any(|cap| cap == required))
}

impl ProbeAttachment {
    pub(super) fn attach(actor: &Actor, replies: ReplyGate) -> Option<Self> {
        let (send, receive) = mpsc::channel(1);
        let actors = actor.shared.actors.lock().expect("actors lock");
        if !actor.is_registered(&actors) {
            return None;
        }
        actor
            .shared
            .native_probe_routes
            .lock()
            .expect("probe routes lock")
            .insert(
                actor.id,
                ProbeRoute {
                    epoch: actor.attachment_epoch,
                    generation: actor.generation,
                    send,
                },
            );
        Some(Self {
            shared: actor.shared.clone(),
            id: actor.id,
            epoch: actor.attachment_epoch,
            receive,
            last_request: None,
            pending: None,
            replies,
        })
    }

    pub(super) fn pending_dispatch(&self) -> Option<NativeDispatch> {
        self.pending.as_ref().map(|probe| probe.dispatch.clone())
    }
}

impl Drop for ProbeAttachment {
    fn drop(&mut self) {
        let mut routes = self
            .shared
            .native_probe_routes
            .lock()
            .expect("probe routes lock");
        if routes
            .get(&self.id)
            .is_some_and(|route| route.epoch == self.epoch)
        {
            routes.remove(&self.id);
        }
    }
}

pub(super) async fn next_probe(attachment: &mut Option<ProbeAttachment>) -> Probe {
    if let Some(attachment) = attachment
        && let Some(probe) = attachment.receive.recv().await
    {
        return probe;
    }
    std::future::pending().await
}

pub(super) async fn control_closed(dispatch: Option<NativeDispatch>) {
    match dispatch {
        Some(dispatch) => dispatch.live.cancelled().await,
        None => std::future::pending().await,
    }
}

pub(super) fn probe_reply(reply: &GoNativeInputReadinessReply) -> bool {
    valid_reply(reply)
        && matches!(
            Status::try_from(reply.status),
            Ok(Status::ProbeReady | Status::ProbeBusy | Status::ProbeStale)
        )
}

impl Actor {
    fn is_registered(
        &self,
        actors: &std::collections::HashMap<Uuid, mpsc::UnboundedSender<super::Msg>>,
    ) -> bool {
        self.registration
            .as_ref()
            .and_then(mpsc::WeakUnboundedSender::upgrade)
            .zip(actors.get(&self.id))
            .is_some_and(|(own, current)| own.same_channel(current))
    }

    pub(super) fn clear_revoked_probe(&mut self) {
        if let Some(attachment) = &mut self.native_probe
            && attachment
                .pending
                .as_ref()
                .is_some_and(|p| !p.dispatch.is_live())
        {
            attachment.pending = None;
        }
    }

    pub(super) fn on_native_probe(&mut self, probe: Probe) {
        let Some(attachment) = self.native_probe.as_ref() else {
            return;
        };
        if self.finished
            || self.released
            || self.orphaned
            || *self.shutdown.borrow()
            || attachment.epoch != self.attachment_epoch
            || probe.request.execution_generation != self.generation
            || attachment.last_request.as_ref() == Some(&probe.request.request_id)
        {
            return;
        }
        let actors = self.shared.actors.lock().expect("actors lock");
        let current = self
            .shared
            .native_dispatch
            .lock()
            .expect("native dispatch lock");
        if !self.is_registered(&actors) || !current_dispatch(current.as_ref(), &probe.dispatch) {
            return;
        }
        let (Some(attachment), Some(link)) = (&mut self.native_probe, &mut self.link) else {
            return;
        };
        let mut gate = attachment.replies.lock().expect("probe reply lock");
        *gate = None;
        attachment.pending = None;
        attachment.last_request = Some(probe.request.request_id.clone());
        let sent = try_send_frame(link, down::Msg::GoNativeInputProbe(probe.request.clone()));
        if sent == Ok(true) {
            let probe = Arc::new(probe);
            *gate = Some(Arc::downgrade(&probe));
            attachment.pending = Some(probe);
        }
        drop(gate);
        drop(current);
        drop(actors);
        if sent.is_err() {
            self.link_lost();
        }
    }

    pub(super) fn on_native_probe_reply(
        &mut self,
        original: Arc<Probe>,
        reply: GoNativeInputReadinessReply,
    ) {
        let Some(attachment) = &mut self.native_probe else {
            return;
        };
        if attachment.epoch != self.attachment_epoch
            || !attachment
                .pending
                .as_ref()
                .is_some_and(|probe| Arc::ptr_eq(probe, &original))
        {
            return;
        }
        // Даже при заполненном Control ответ завершает ожидание.
        attachment.pending = None;
        let actors = self.shared.actors.lock().expect("actors lock");
        let current = self
            .shared
            .native_dispatch
            .lock()
            .expect("native dispatch lock");
        if self.is_registered(&actors)
            && current_dispatch(current.as_ref(), &original.dispatch)
            && !self.finished
            && !self.released
            && !self.orphaned
            && !*self.shutdown.borrow()
        {
            let _ = original.reply_to.try_send(ControlUp {
                msg: Some(control_up::Msg::GoNativeInputReadinessReply(reply)),
            });
        }
    }
}

fn current_dispatch(current: Option<&NativeDispatch>, original: &NativeDispatch) -> bool {
    original.is_live() && current.is_some_and(|dispatch| dispatch.same_link(original))
}

#[cfg(all(test, feature = "test-seams"))]
mod tests {
    use super::*;
    use crate::{
        config::ExecutionConfig,
        exec::{
            ExecutionManager,
            manager::{Msg, spawn},
        },
        store::{NativeGoLocalOptInAuthorized, WorkerStore},
        supervisor::ipc::read_message,
    };
    use canterlot_proto::{
        limits::IPC_CAP_SHUTDOWN_STOP,
        worker::ipc::{Attached, ControlToSupervisor},
    };
    use std::time::Duration;
    use tokio::{net::UnixStream, sync::oneshot};

    fn capabilities() -> Vec<String> {
        [
            IPC_CAP_GO_NATIVE_EXECUTION_V1,
            CAPABILITY_GO_NATIVE_INPUT_READY_V1,
            IPC_CAP_SHUTDOWN_STOP,
        ]
        .map(str::to_owned)
        .into()
    }

    async fn relink(actor: &mut Actor, ipc_capabilities: Vec<String>) -> UnixStream {
        let (local, peer) = UnixStream::pair().unwrap();
        local.writable().await.unwrap();
        let (read, write) = local.into_split();
        actor.relink(spawn::Linked {
            read,
            write,
            attached: Attached {
                ipc_capabilities,
                ..Default::default()
            },
        });
        peer
    }

    fn actor_for(manager: &ExecutionManager, execution: Uuid) -> Actor {
        let shared = manager.shared();
        let (send, receive) = mpsc::unbounded_channel();
        let mut actor = Actor::new(shared.clone(), execution, 4, receive);
        actor.native_binding = Some(Default::default());
        actor.registration = Some(send.downgrade());
        shared.actors.lock().unwrap().insert(execution, send);
        actor
    }

    fn request(execution: Uuid) -> GoNativeInputProbe {
        GoNativeInputProbe {
            execution_id: execution.to_string(),
            execution_generation: 4,
            dispatch_attempt: 2,
            command_id: Uuid::now_v7().to_string(),
            request_id: Uuid::now_v7().to_string(),
        }
    }

    fn ready(request: &GoNativeInputProbe) -> GoNativeInputReadinessReply {
        GoNativeInputReadinessReply {
            correlation: Some(request.clone()),
            status: Status::ProbeReady as i32,
            offer_id: Uuid::now_v7().to_string(),
        }
    }

    fn queued(actor: &mut Actor) -> Probe {
        actor
            .native_probe
            .as_mut()
            .unwrap()
            .receive
            .try_recv()
            .unwrap()
    }

    fn correlate(actor: &mut Actor, reply: GoNativeInputReadinessReply) -> bool {
        let gate = &actor.native_probe.as_ref().unwrap().replies;
        let Some(original) = take_for_reply(gate, &reply) else {
            return false;
        };
        actor.on_native_probe_reply(original, reply);
        true
    }

    async fn read_down(peer: &mut UnixStream) -> down::Msg {
        tokio::time::timeout(
            Duration::from_secs(5),
            read_message::<ControlToSupervisor, _>(peer),
        )
        .await
        .unwrap()
        .unwrap()
        .msg
        .unwrap()
    }

    #[tokio::test]
    async fn native_probe_supersedes_and_bounds_the_ingress_and_reply_queues() {
        let root = tempfile::tempdir().unwrap();
        let mut store = WorkerStore::open(&root.path().join("store")).unwrap();
        store.set_restore_generation(Uuid::now_v7()).unwrap();
        let admission = store
            .activate_native_go_local_opt_in(NativeGoLocalOptInAuthorized::for_test())
            .unwrap()
            .admission()
            .unwrap();
        let thread = crate::session_store::StoreThread::new(store);
        let (sj, _sj_rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            sj,
            None,
        );
        let control = manager.native_hub_link(Uuid::now_v7(), Some(admission));
        let execution = Uuid::now_v7();
        let mut actor = actor_for(&manager, execution);
        let mut peer = relink(&mut actor, capabilities()).await;
        let (tx, mut rx) = mpsc::channel(1);
        let first = request(execution);
        let second = GoNativeInputProbe {
            request_id: Uuid::now_v7().to_string(),
            ..first.clone()
        };
        assert!(!correlate(&mut actor, ready(&first)));
        for wrong in [
            GoNativeInputProbe {
                execution_generation: 3,
                ..first.clone()
            },
            GoNativeInputProbe {
                request_id: "bad".into(),
                ..first.clone()
            },
            GoNativeInputProbe {
                execution_id: Uuid::now_v7().to_string(),
                ..first.clone()
            },
        ] {
            control.try_probe(wrong, &tx);
        }
        control.try_probe(first.clone(), &tx);
        control.try_probe(second.clone(), &tx);
        let probe = queued(&mut actor);
        assert_eq!(probe.request, first);
        assert!(
            actor
                .native_probe
                .as_mut()
                .unwrap()
                .receive
                .try_recv()
                .is_err()
        );
        actor.on_native_probe(probe);
        assert_eq!(
            read_down(&mut peer).await,
            down::Msg::GoNativeInputProbe(first.clone())
        );

        control.try_probe(second.clone(), &tx);
        let probe = queued(&mut actor);
        actor.on_native_probe(probe);
        assert_eq!(
            read_down(&mut peer).await,
            down::Msg::GoNativeInputProbe(second.clone())
        );
        assert!(!correlate(&mut actor, ready(&first)));
        let good = ready(&second);
        assert!(!correlate(
            &mut actor,
            GoNativeInputReadinessReply {
                offer_id: String::new(),
                ..good.clone()
            }
        ));
        assert!(!correlate(
            &mut actor,
            GoNativeInputReadinessReply {
                status: Status::DeliveryStale as i32,
                ..good.clone()
            }
        ));

        tx.try_send(ControlUp::default()).unwrap();
        assert!(correlate(&mut actor, good.clone()));
        assert_eq!(rx.try_recv().unwrap(), ControlUp::default());
        assert!(!correlate(&mut actor, good));
        assert!(rx.try_recv().is_err());
        control.try_probe(second, &tx);
        let repeat = queued(&mut actor);
        actor.on_native_probe(repeat);
        assert!(actor.native_probe.as_ref().unwrap().pending.is_none());

        drop(actor);
        drop(control);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }

    #[tokio::test]
    async fn native_probe_drops_old_control_actor_and_ipc_state_and_preserves_stop() {
        let root = tempfile::tempdir().unwrap();
        let mut store = WorkerStore::open(&root.path().join("store")).unwrap();
        store.set_restore_generation(Uuid::now_v7()).unwrap();
        let admission = store
            .activate_native_go_local_opt_in(NativeGoLocalOptInAuthorized::for_test())
            .unwrap()
            .admission()
            .unwrap();
        let thread = crate::session_store::StoreThread::new(store);
        let (sj, _sj_rx) = mpsc::channel(1);
        let manager = ExecutionManager::new_with_runtime_dir(
            ExecutionConfig::default(),
            thread.client(),
            sj,
            None,
        );
        let hello = Uuid::now_v7();
        let control = manager.native_hub_link(hello, Some(admission));
        let execution = Uuid::now_v7();
        let mut actor = actor_for(&manager, execution);
        for caps in [
            vec![IPC_CAP_GO_NATIVE_EXECUTION_V1.into()],
            vec![CAPABILITY_GO_NATIVE_INPUT_READY_V1.into()],
        ] {
            let _peer = relink(&mut actor, caps).await;
            assert!(actor.native_probe.is_none());
        }
        let mut peer = relink(&mut actor, capabilities()).await;
        let (tx_a, mut rx_a) = mpsc::channel(1);
        let first = request(execution);
        control.try_probe(first.clone(), &tx_a);
        let probe = queued(&mut actor);
        actor.on_native_probe(probe);
        assert_eq!(
            read_down(&mut peer).await,
            down::Msg::GoNativeInputProbe(first.clone())
        );
        let reply_a = ready(&first);
        let old_gate = actor.native_probe.as_ref().unwrap().replies.clone();
        let old = take_for_reply(&old_gate, &reply_a).unwrap();

        let replacement = manager.native_hub_link(hello, Some(admission));
        actor.on_native_probe_reply(old, reply_a.clone());
        assert!(rx_a.try_recv().is_err());
        let (tx_b, mut rx_b) = mpsc::channel(1);
        let second = request(execution);
        replacement.try_probe(second.clone(), &tx_b);
        let probe = queued(&mut actor);
        actor.on_native_probe(probe);
        assert_eq!(
            read_down(&mut peer).await,
            down::Msg::GoNativeInputProbe(second.clone())
        );
        assert!(!correlate(&mut actor, reply_a));

        let reply_b = ready(&second);
        let old = take_for_reply(&old_gate, &reply_b).unwrap();
        let mut new_peer = relink(&mut actor, capabilities()).await;
        actor.on_native_probe_reply(old, reply_b.clone());
        assert!(!correlate(&mut actor, reply_b));
        assert!(rx_b.try_recv().is_err());

        let (stop, stopped) = oneshot::channel();
        actor
            .on_msg(Msg::MachineShutdown {
                deadline: Duration::from_secs(1),
                reply: stop,
            })
            .await
            .unwrap();
        assert!(stopped.await.unwrap());
        assert!(matches!(read_down(&mut new_peer).await, down::Msg::Stop(_)));

        let third = request(execution);
        replacement.try_probe(third.clone(), &tx_b);
        let probe = queued(&mut actor);
        actor.on_native_probe(probe);
        assert_eq!(
            read_down(&mut new_peer).await,
            down::Msg::GoNativeInputProbe(third.clone())
        );
        let old = take_for_reply(
            &actor.native_probe.as_ref().unwrap().replies,
            &ready(&third),
        )
        .unwrap();
        let mut next = actor_for(&manager, execution);
        let _next_peer = relink(&mut next, capabilities()).await;
        actor.on_native_probe_reply(old, ready(&third));
        assert!(rx_b.try_recv().is_err());

        let downgraded = manager.native_hub_link(hello, None);
        downgraded.try_probe(request(execution), &tx_b);
        assert!(
            next.native_probe
                .as_mut()
                .unwrap()
                .receive
                .try_recv()
                .is_err()
        );
        drop(actor);
        drop(next);
        drop(downgraded);
        drop(replacement);
        drop(control);
        manager.shutdown().await;
        thread.close().await.unwrap();
    }
}
