#[cfg(feature = "test-seams")]
mod reconciliation;
#[cfg(feature = "test-seams")]
pub(super) mod transport;

impl Shared {
    pub(in crate::exec) fn input_reconciliation_gates(
        &self,
        native: bool,
    ) -> canterlot_proto::release::ReleaseGates {
        #[cfg(feature = "test-seams")]
        if native && self.go_native_execution.load(Ordering::SeqCst) {
            let gates = self.native_test_gates.lock().expect("native gates");
            // Каталог существует только на Control. В IPC передаём прежний
            // нативный режим и только при совпадении обоих выборов стенда.
            if gates.opt_in == Some(gates.release) {
                return canterlot_proto::release::ReleaseGates::tests_with_go_native_execution();
            }
        }
        let _ = native;
        canterlot_proto::release::ReleaseGates::RELEASE
    }
}
#[cfg(feature = "test-seams")]
pub use reconciliation::NativeInputWitness;

use super::{Actor, Deliver, ExecError, LocalFile, Msg, down, native_key, open, try_send_frame};
use crate::exec::{NativeDispatch, NativeHubLink, Shared};
#[cfg(feature = "fault-injection")]
use crate::fault_injection::{NativeReadinessStage, NativeReadinessTrace};
use canterlot_proto::{
    go_native_input_readiness::{
        CAPABILITY_GO_NATIVE_INPUT_READY_V1, valid_control_delivery, valid_ipc_delivery,
        valid_probe, valid_reply,
    },
    limits::IPC_CAP_GO_NATIVE_EXECUTION_V1,
    worker::{
        ipc,
        v1::{
            Command, ControlUp, GoNativeInputDelivery, GoNativeInputProbe,
            GoNativeInputReadinessReply, GoNativeInputReadinessStatus as Status, command::Kind,
            control_up,
        },
    },
};
use prost::Message;
use std::sync::{Arc, Mutex, Weak, atomic::Ordering};
use tokio::sync::mpsc;
use uuid::Uuid;

pub(in crate::exec) struct ProbeRoute {
    #[cfg(feature = "test-seams")]
    registration: mpsc::WeakUnboundedSender<Msg>,
    #[cfg(feature = "test-seams")]
    socket: Option<Arc<transport::Socket>>,
    epoch: u64,
    generation: u64,
    send: mpsc::Sender<Ingress>,
    probes: Arc<tokio::sync::Semaphore>,
    ready: SharedOffer,
}

pub(super) struct ProbeAttachment {
    shared: Arc<Shared>,
    id: Uuid,
    epoch: u64,
    receive: mpsc::Receiver<Ingress>,
    // Последний UUID сохраняется на этой IPC-привязке после ответа и смены Control.
    last_request: Option<String>,
    pending: Option<Arc<Probe>>,
    replies: ReplyGate,
    #[cfg(feature = "test-seams")]
    observing: Weak<Probe>,
    ready: SharedOffer,
    offer: Option<Offer>,
}

type SharedOffer = Arc<Mutex<Option<Ready>>>;

// Одно предложение на привязку. Все копии в очереди и продолжения
// после ожиданий разделяют один отзывный допуск, включая время до inbox.
struct Ready {
    original: Arc<Probe>,
    id: String,
    dispatch: NativeDispatch,
    fingerprint: Option<Vec<u8>>,
    claimed: bool,
    #[cfg(feature = "test-seams")]
    trace: reconciliation::Trace,
}

impl Drop for Ready {
    fn drop(&mut self) {
        self.dispatch.revoke();
    }
}

impl Drop for ProbeRoute {
    fn drop(&mut self) {
        self.ready.lock().expect("offer lock").take();
    }
}

pub(super) struct OfferedInput {
    original: Arc<Probe>,
    command: Command,
    offer_id: String,
    pilot: bool,
}

struct Offer {
    original: Arc<Probe>,
    id: String,
    dispatch: NativeDispatch,
    key: (Uuid, u32),
    attempted: bool,
}

impl Drop for Offer {
    fn drop(&mut self) {
        self.dispatch.revoke();
    }
}

pub(super) struct Probe {
    request: GoNativeInputProbe,
    dispatch: NativeDispatch,
    reply_to: mpsc::Sender<ControlUp>,
    ingress: Option<tokio::sync::OwnedSemaphorePermit>,
    #[cfg(feature = "fault-injection")]
    trace: Option<NativeReadinessTrace>,
    #[cfg(feature = "test-seams")]
    baseline: Option<Box<transport::Baseline>>,
}

#[cfg(feature = "fault-injection")]
impl Probe {
    fn trace(&self, stage: NativeReadinessStage) {
        if let Some(trace) = &self.trace {
            trace.record(&self.request.request_id, stage);
        }
    }
}

pub(super) type ReplyGate = Arc<Replies>;

pub(super) struct Replies {
    probe: Mutex<Option<ReplyExpectation>>,
    #[cfg(feature = "test-seams")]
    pub(super) socket: Option<Arc<transport::Socket>>,
}

pub(super) fn reply_gate(attach: Option<bool>, caps: &[String]) -> ReplyGate {
    let _ = (attach, caps);
    Arc::new(Replies {
        probe: Mutex::default(),
        #[cfg(feature = "test-seams")]
        socket: transport::Socket::negotiated(attach, caps),
    })
}

pub(super) struct ReplyExpectation {
    probe: Weak<Probe>,
    offer_id: Option<String>,
}

/// Сопоставление выполняется до очереди актора, пока ответ ещё на своём IPC.
pub(super) fn take_for_reply(
    gate: &ReplyGate,
    reply: &GoNativeInputReadinessReply,
) -> Option<Arc<Probe>> {
    if !valid_reply(reply) {
        return None;
    }
    if reply.go_native_input_reconcile_v1.is_some() {
        #[cfg(not(feature = "test-seams"))]
        return None;
        #[cfg(feature = "test-seams")]
        gate.socket.as_ref()?;
    }
    let mut slot = gate.probe.lock().expect("probe reply lock");
    let expected = slot.as_ref()?;
    let probe = expected.probe.upgrade()?;
    let matching_phase = match &expected.offer_id {
        None => probe_reply(reply),
        Some(offer) => offer == &reply.offer_id && delivery_reply(reply),
    };
    if !matching_phase
        || reply.correlation.as_ref() != Some(&probe.request)
        || !probe.dispatch.is_live()
    {
        return None;
    }
    *slot = None;
    Some(probe)
}

fn delivery_reply(reply: &GoNativeInputReadinessReply) -> bool {
    matches!(
        Status::try_from(reply.status),
        Ok(Status::DeliveryBusy | Status::DeliveryStale)
    )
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
            && let Ok(permit) = route.probes.clone().try_acquire_owned()
        {
            let _ = route.send.try_send(Ingress::Probe(Probe {
                request,
                dispatch: dispatch.clone(),
                reply_to: reply_to.clone(),
                ingress: Some(permit),
                #[cfg(feature = "fault-injection")]
                trace: self.probe_trace.clone(),
                #[cfg(feature = "test-seams")]
                baseline: None,
            }));
        }
    }

    pub(crate) fn try_input_delivery(&self, wrapper: GoNativeInputDelivery, pilot: bool) {
        let Some(dispatch) = self.dispatch.as_ref().filter(|dispatch| dispatch.is_live()) else {
            return;
        };
        if self.shared.machine_shutdown.load(Ordering::SeqCst) || !valid_control_delivery(&wrapper)
        {
            return;
        }
        #[cfg(feature = "test-seams")]
        let projection = reconciliation::Trace::project(&wrapper);
        let correlation = wrapper.correlation.as_ref().expect("validated correlation");
        let id = Uuid::parse_str(&correlation.execution_id).expect("validated execution");
        let routes = self
            .shared
            .native_probe_routes
            .lock()
            .expect("probe routes lock");
        let Some(route) = routes
            .get(&id)
            .filter(|route| route.generation == correlation.execution_generation)
        else {
            return;
        };
        let mut slot = route.ready.lock().expect("offer lock");
        let Some(ready) = slot.as_mut() else { return };
        if !ready.original.dispatch.same_link(dispatch)
            || ready.original.request != *correlation
            || ready.id != wrapper.offer_id
        {
            return;
        }
        #[cfg(feature = "test-seams")]
        let pinned =
            (ready.trace.ready_sj.is_some() && ready.fingerprint.is_none() && projection.is_some())
                .then(|| Arc::new(wrapper.clone()));
        let command = wrapper.command.expect("validated command");
        let fingerprint = super::sha256(&command.encode_to_vec());
        if ready
            .fingerprint
            .as_ref()
            .is_some_and(|first| first != &fingerprint)
        {
            // Два тела на одно предложение исключают однозначную сверку.
            slot.take();
            return;
        }
        if !ready.claimed
            && ready.dispatch.is_live()
            && route
                .send
                .try_send(Ingress::Delivery(Box::new(OfferedInput {
                    original: ready.original.clone(),
                    command,
                    offer_id: wrapper.offer_id,
                    pilot,
                })))
                .is_ok()
        {
            ready.fingerprint = Some(fingerprint);
            #[cfg(feature = "test-seams")]
            {
                if let Some(pinned) = pinned {
                    ready.trace.pinned = Some(pinned);
                }
                ready.trace.queued(projection, route.epoch);
            }
        }
    }
}

pub(super) fn attached_capable(explicit_capabilities: &[String]) -> bool {
    [
        IPC_CAP_GO_NATIVE_EXECUTION_V1,
        CAPABILITY_GO_NATIVE_INPUT_READY_V1,
    ]
    .iter()
    .all(|required| explicit_capabilities.iter().any(|cap| cap == required))
}

impl ProbeAttachment {
    pub(super) fn attach(actor: &Actor, replies: ReplyGate) -> Option<Self> {
        let (send, receive) = mpsc::channel(2);
        let ready = SharedOffer::default();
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
                    #[cfg(feature = "test-seams")]
                    socket: replies.socket.clone(),
                    #[cfg(feature = "test-seams")]
                    registration: actor.registration.clone().expect("registered actor"),
                    epoch: actor.attachment_epoch,
                    generation: actor.generation,
                    send,
                    probes: Arc::new(tokio::sync::Semaphore::new(1)),
                    ready: ready.clone(),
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
            #[cfg(feature = "test-seams")]
            observing: Weak::new(),
            ready,
            offer: None,
        })
    }

    pub(super) fn pending_dispatch(&self) -> Option<NativeDispatch> {
        self.pending
            .as_ref()
            .map(|probe| probe.dispatch.clone())
            .or_else(|| {
                self.offer
                    .as_ref()
                    .map(|offer| offer.original.dispatch.clone())
            })
            .or_else(|| {
                self.ready
                    .lock()
                    .expect("offer lock")
                    .as_ref()
                    .map(|ready| ready.original.dispatch.clone())
            })
    }

    fn observes(&self, id: Uuid, attempt: u32) -> bool {
        #[cfg(feature = "test-seams")]
        if let Some(probe) = self.observing.upgrade() {
            return Uuid::parse_str(&probe.request.command_id) == Ok(id)
                && probe.request.dispatch_attempt == attempt;
        }
        let _ = (id, attempt);
        false
    }

    fn retire_offer(&mut self) {
        #[cfg(feature = "test-seams")]
        if let Some(probe) = std::mem::take(&mut self.observing).upgrade()
            && let Some(baseline) = &probe.baseline
        {
            baseline.retired.cancel();
        }
        self.ready.lock().expect("offer lock").take();
        self.offer = None;
    }
}

impl Drop for ProbeAttachment {
    fn drop(&mut self) {
        #[cfg(feature = "test-seams")]
        if let Some(socket) = &self.replies.socket {
            socket.close();
        }
        let mut routes = self
            .shared
            .native_probe_routes
            .lock()
            .expect("probe routes lock");
        if routes.get(&self.id).is_some_and(|route| {
            route.epoch == self.epoch && Arc::ptr_eq(&route.ready, &self.ready)
        }) {
            routes.remove(&self.id);
        }
    }
}

pub(super) enum Ingress {
    Probe(Probe),
    Delivery(Box<OfferedInput>),
    #[cfg(feature = "test-seams")]
    Observe(Box<transport::Fence>),
}

pub(super) async fn next_ingress(attachment: &mut Option<ProbeAttachment>) -> Ingress {
    if let Some(attachment) = attachment
        && let Some(message) = attachment.receive.recv().await
    {
        return message;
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
                .pending_dispatch()
                .is_some_and(|dispatch| !dispatch.is_live())
        {
            attachment.pending = None;
            attachment.retire_offer();
            *attachment.replies.probe.lock().expect("probe reply lock") = None;
        }
    }

    pub(super) fn invalidate_input_offer(&mut self, target: Option<(Uuid, u32)>) {
        if let Some(attachment) = &mut self.native_probe {
            let matches_target = target.is_none_or(|(id, attempt)| {
                let ready = attachment.ready.lock().expect("offer lock");
                ready.as_ref().is_some_and(|ready| {
                    let probe = &ready.original;
                    Uuid::parse_str(&probe.request.command_id) == Ok(id)
                        && probe.request.dispatch_attempt == attempt
                }) || attachment.observes(id, attempt)
                    || attachment
                        .offer
                        .as_ref()
                        .is_some_and(|offer| offer.key == (id, attempt))
                    || attachment.pending.as_ref().is_some_and(|probe| {
                        Uuid::parse_str(&probe.request.command_id) == Ok(id)
                            && probe.request.dispatch_attempt == attempt
                    })
            });
            if matches_target {
                attachment.pending = None;
                attachment.retire_offer();
                *attachment.replies.probe.lock().expect("probe reply lock") = None;
            }
        }
    }

    pub(super) fn on_native_probe(&mut self, mut probe: Probe) {
        drop(probe.ingress.take());
        #[cfg(feature = "test-seams")]
        if probe.baseline.as_ref().is_some_and(|b| b.expired()) {
            return;
        }
        let Some(attachment) = self.native_probe.as_ref() else {
            return;
        };
        if self.finished
            || self.released
            || self.orphaned
            || *self.shutdown.borrow()
            || self.shared.machine_shutdown.load(Ordering::SeqCst)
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
        attachment.retire_offer();
        let mut gate = attachment.replies.probe.lock().expect("probe reply lock");
        *gate = None;
        attachment.pending = None;
        attachment.last_request = Some(probe.request.request_id.clone());
        let sent = try_send_frame(link, down::Msg::GoNativeInputProbe(probe.request.clone()));
        #[cfg(feature = "fault-injection")]
        probe.trace(if sent == Ok(true) {
            NativeReadinessStage::IpcSent
        } else {
            NativeReadinessStage::IpcNotSent
        });
        if sent == Ok(true) {
            let probe = Arc::new(probe);
            *gate = Some(ReplyExpectation {
                probe: Arc::downgrade(&probe),
                offer_id: None,
            });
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
        #[cfg(feature = "fault-injection")]
        original.trace(NativeReadinessStage::ReplyMatched);
        let actors = self.shared.actors.lock().expect("actors lock");
        let current = self
            .shared
            .native_dispatch
            .lock()
            .expect("native dispatch lock");
        if !self.is_registered(&actors)
            || !current_dispatch(current.as_ref(), &original.dispatch)
            || self.finished
            || self.released
            || self.orphaned
            || *self.shutdown.borrow()
            || self.shared.machine_shutdown.load(Ordering::SeqCst)
            || !self.native_stops_sent.is_empty()
        {
            return;
        }
        #[cfg(feature = "test-seams")]
        let trace = reconciliation::Trace::new(
            self,
            (
                Uuid::parse_str(&original.request.command_id).expect("validated command"),
                original.request.dispatch_attempt,
            ),
        );
        let Some(attachment) = &mut self.native_probe else {
            return;
        };
        if attachment.epoch != self.attachment_epoch {
            return;
        }
        if delivery_reply(&reply) {
            if !attachment.offer.as_ref().is_some_and(|offer| {
                offer.attempted
                    && offer.dispatch.is_live()
                    && Arc::ptr_eq(&offer.original, &original)
                    && offer.id == reply.offer_id
            }) {
                return;
            }
            attachment.retire_offer();
        } else {
            if !attachment
                .pending
                .as_ref()
                .is_some_and(|probe| Arc::ptr_eq(probe, &original))
            {
                return;
            }
            attachment.pending = None;
        }

        #[cfg(feature = "test-seams")]
        let (reply, trace) = {
            let mut reply = reply;
            let mut trace = trace;
            if !delivery_reply(&reply) && original.baseline.as_ref().is_some_and(|b| b.expired()) {
                return;
            }
            if reply.go_native_input_reconcile_v1 == Some(true)
                && original.baseline.is_some()
                && attachment.replies.socket.is_some()
                && self
                    .shared
                    .input_reconciliation_gates(true)
                    .go_native_input_reconcile()
                && self.shared.hub_go_native_execution.load(Ordering::SeqCst)
                && self.last_seq > 0
                && self.acked_seq <= self.last_seq
                && let Some(journal) = self.journal_id
            {
                trace.ready_sj = Some(canterlot_proto::worker::v1::JournalCursor {
                    journal_id: journal.to_string(),
                    first_stored_seq: self.acked_seq.saturating_add(1),
                    last_seq: self.last_seq,
                    acked_seq_known_to_worker: self.acked_seq,
                });
                attachment.observing = Arc::downgrade(&original);
            } else {
                reply.go_native_input_reconcile_v1 = None;
            }
            (reply, trace)
        };
        let ready = (reply.status == Status::ProbeReady as i32).then(|| reply.offer_id.clone());
        // При ответе Ready публикация и проверка предложения синхронизированы.
        let mut available = attachment.ready.lock().expect("offer lock");
        let permit = match original.reply_to.try_reserve() {
            Ok(permit) => permit,
            Err(_error) => {
                #[cfg(feature = "fault-injection")]
                original.trace(match _error {
                    mpsc::error::TrySendError::Full(()) => NativeReadinessStage::ReplyBackpressured,
                    mpsc::error::TrySendError::Closed(()) => {
                        NativeReadinessStage::ReplyControlClosed
                    }
                });
                return;
            }
        };
        #[cfg(feature = "test-seams")]
        if original.baseline.as_ref().is_some_and(|b| b.data.is_some())
            && original.reply_to.capacity() == 0
        {
            #[cfg(feature = "fault-injection")]
            original.trace(NativeReadinessStage::ReplyNoSpareSlot);
            return;
        }
        #[cfg(feature = "fault-injection")]
        original.trace(NativeReadinessStage::ReplyQueued);
        permit.send(ControlUp {
            msg: Some(control_up::Msg::GoNativeInputReadinessReply(reply)),
        });
        if let Some(id) = ready {
            *available = Some(Ready {
                dispatch: original.dispatch.for_input_offer(),
                original,
                id,
                fingerprint: None,
                claimed: false,
                #[cfg(feature = "test-seams")]
                trace,
            });
        }
    }

    fn input_link_current(&self, attachment: &ProbeAttachment, original: &Probe) -> bool {
        if !self.cli_started
            || self.finished
            || self.released
            || self.orphaned
            || self.journal_closed
            || *self.shutdown.borrow()
            || self.shared.machine_shutdown.load(Ordering::SeqCst)
            || self.link.is_none()
            || !self.native_stops_sent.is_empty()
            || attachment.epoch != self.attachment_epoch
        {
            return false;
        }
        let actors = self.shared.actors.lock().expect("actors lock");
        let current = self
            .shared
            .native_dispatch
            .lock()
            .expect("native dispatch lock");
        self.is_registered(&actors) && current_dispatch(current.as_ref(), &original.dispatch)
    }

    pub(super) async fn on_offered_input(
        &mut self,
        delivery: OfferedInput,
    ) -> Result<(), ExecError> {
        let (Some(attachment), Some(journal)) = (self.native_probe.as_ref(), self.journal_id)
        else {
            return Ok(());
        };
        let OfferedInput {
            original,
            command,
            offer_id,
            pilot,
        } = delivery;
        let key = native_key(&command)?;
        if !self.input_link_current(attachment, &original)
            || self.cancelled_local.contains(&key)
            || self.native_received.contains(&key)
        {
            return Ok(());
        }
        let dispatch = {
            let slot = attachment.ready.lock().expect("offer lock");
            let Some(ready) = slot.as_ref().filter(|ready| {
                Arc::ptr_eq(&ready.original, &original)
                    && ready.id == offer_id
                    && !ready.claimed
                    && ready.dispatch.is_live()
            }) else {
                return Ok(());
            };
            ready.dispatch.clone()
        };
        let Some(Kind::GoNativeInput(operation)) = command.kind.as_ref() else {
            return Ok(());
        };
        if !operation
            .binding
            .as_ref()
            .zip(self.native_binding.as_ref())
            .is_some_and(|(incoming, owner)| {
                canterlot_proto::go_native_execution::same_native_execution_identity(
                    owner, incoming,
                )
            })
            || self.shared.verify_native_profile(&command).await?.is_err()
        {
            return Ok(());
        }
        let content = operation
            .input
            .as_ref()
            .expect("validated input")
            .content
            .clone();
        #[cfg(test)]
        pause_input(&self.shared.native_receipt_barrier).await;
        let issued = command.clone();
        let authority = dispatch.clone();
        let shared = self.shared.clone();
        if !self
            .shared
            .store
            .call(move |slot| {
                if shared.machine_shutdown.load(Ordering::SeqCst) {
                    return Ok(false);
                }
                authority.admit_input_offer(open(slot)?, &issued, journal, pilot)
            })
            .await?
        {
            return Ok(());
        }
        let Some(attachment) = self.native_probe.as_ref() else {
            return Ok(());
        };
        if !self.input_link_current(attachment, &original) {
            return Ok(());
        }
        self.cancel_fetch(key).await;
        let attachment = self.native_probe.as_mut().expect("current attachment");
        {
            let mut slot = attachment.ready.lock().expect("offer lock");
            let Some(ready) = slot
                .as_mut()
                .filter(|ready| ready.dispatch.same_link(&dispatch) && dispatch.is_live())
            else {
                return Ok(());
            };
            ready.claimed = true;
        }
        attachment.offer = Some(Offer {
            original,
            id: offer_id,
            key,
            dispatch: dispatch.clone(),
            attempted: false,
        });
        self.deliver_native_input(command, content, key, dispatch)
            .await
    }

    fn current_input_offer(&self, dispatch: &NativeDispatch) -> Option<&Offer> {
        let attachment = self.native_probe.as_ref()?;
        let offer = attachment.offer.as_ref()?;
        (!offer.attempted
            && offer.dispatch.same_link(dispatch)
            && dispatch.is_live()
            && self.input_link_current(attachment, &offer.original))
        .then_some(offer)
    }

    pub(super) async fn send_offered_input(
        &mut self,
        command: Command,
        files: Vec<LocalFile>,
        dispatch: NativeDispatch,
    ) -> Result<(), ExecError> {
        let (Some(offer), Some(journal)) = (self.current_input_offer(&dispatch), self.journal_id)
        else {
            return Ok(());
        };
        let key = offer.key;
        if self.cancelled_local.contains(&key) || self.native_received.contains(&key) {
            return Ok(());
        }
        let original = offer.original.clone();
        let frame = ipc::GoNativeInputDelivery {
            correlation: Some(original.request.clone()),
            offer_id: offer.id.clone(),
            delivery: Some(ipc::GoNativeDeliver {
                binding: crate::go_execution::native_command_binding(&command).cloned(),
                deliver: Some(Deliver {
                    command: Some(command.clone()),
                    files,
                }),
            }),
        };
        if !valid_ipc_delivery(&frame)
            || self.shared.verify_native_profile(&command).await?.is_err()
        {
            return Ok(());
        }
        #[cfg(feature = "test-seams")]
        self.trace_offer(&dispatch, |trace| trace.check_frame(&frame));
        #[cfg(test)]
        pause_input(&self.shared.native_preparation_barrier).await;
        if !self
            .reserve_offered_input(command, journal, &dispatch, key)
            .await?
        {
            return Ok(());
        }
        #[cfg(test)]
        pause_input(&self.shared.native_handoff_barrier).await;
        if self.current_input_offer(&dispatch).is_none() {
            return Ok(());
        }
        let attachment = self.native_probe.as_mut().expect("current attachment");
        attachment.offer.as_mut().expect("current offer").attempted = true;
        *attachment.replies.probe.lock().expect("probe reply lock") = Some(ReplyExpectation {
            probe: Arc::downgrade(&original),
            offer_id: Some(frame.offer_id.clone()),
        });
        self.handed.insert(key);
        #[cfg(feature = "test-seams")]
        self.trace_offer(&dispatch, |trace| trace.writing(true));
        // Погашение и квитанция предшествуют любому байту. При обрыве записи
        // закрываем поток целиком и сохраняем возможную передачу в квитанции.
        tokio::select! {
            biased;
            () = dispatch.live.cancelled() => self.link_lost(),
            _ = self.send(down::Msg::GoNativeInputDelivery(frame)) => {}
        }
        #[cfg(feature = "test-seams")]
        self.trace_offer(&dispatch, |trace| trace.writing(false));
        Ok(())
    }

    #[cfg(feature = "test-seams")]
    fn trace_offer(
        &self,
        dispatch: &NativeDispatch,
        update: impl FnOnce(&mut reconciliation::Trace),
    ) {
        if let Some(attachment) = &self.native_probe
            && let Some(ready) = attachment.ready.lock().expect("offer lock").as_mut()
            && ready.dispatch.same_link(dispatch)
        {
            update(&mut ready.trace);
        }
    }

    pub(super) async fn reserve_offered_input(
        &mut self,
        command: Command,
        journal: Uuid,
        dispatch: &NativeDispatch,
        key: (Uuid, u32),
    ) -> Result<bool, ExecError> {
        let authority = dispatch.clone();
        let shared = self.shared.clone();
        #[cfg(feature = "test-seams")]
        let offer = self
            .native_probe
            .as_ref()
            .map(|attachment| attachment.ready.clone());
        let reservation = self
            .shared
            .store
            .call(move |slot| {
                let store = open(slot)?;
                if shared.machine_shutdown.load(Ordering::SeqCst)
                    || !authority.permits_receipt(store, &command)
                    || !store.native_input_owner_current(&command, journal)
                {
                    return Ok(None);
                }
                let result = store.reserve_native_handoff(&command, authority.admission)?;
                #[cfg(feature = "test-seams")]
                if let (Some(slot), Some(reserved)) = (offer, result.as_ref())
                    && let Some(ready) = slot.lock().expect("offer lock").as_mut()
                    && ready.dispatch.same_link(&authority)
                    && ready.claimed
                    && authority.is_live()
                {
                    ready.trace.reserved(
                        reserved,
                        store.native_pending_inbox_seq(
                            &command.command_id,
                            command.dispatch_attempt,
                        ),
                    );
                }
                Ok(result)
            })
            .await?;
        match reservation {
            Some(crate::store::NativeHandoffReservation::PendingInputControls(controls)) => {
                self.invalidate_input_offer(Some(key));
                for control in controls.into_iter().rev() {
                    self.pending.push_front(Msg::Command(control));
                }
                return Ok(false);
            }
            Some(
                crate::store::NativeHandoffReservation::New
                | crate::store::NativeHandoffReservation::Existing,
            ) => {}
            _ => return Ok(false),
        }
        Ok(true)
    }
}

#[cfg(test)]
async fn pause_input(barrier: &Mutex<Option<crate::exec::NativePreparationBarrier>>) {
    let gate = barrier.lock().unwrap().take();
    if let Some((reached, resume)) = gate {
        let _ = reached.send(());
        let _ = resume.await;
    }
}

fn current_dispatch(current: Option<&NativeDispatch>, original: &NativeDispatch) -> bool {
    original.is_live() && current.is_some_and(|dispatch| dispatch.same_link(original))
}

#[cfg(test)]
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

    #[test]
    fn ready_requires_both_explicit_ipc_capabilities() {
        for caps in [
            vec![],
            vec![IPC_CAP_GO_NATIVE_EXECUTION_V1.into()],
            vec![CAPABILITY_GO_NATIVE_INPUT_READY_V1.into()],
            vec![
                canterlot_proto::limits::IPC_CAP_GO_EXECUTION_V1.into(),
                CAPABILITY_GO_NATIVE_INPUT_READY_V1.into(),
            ],
        ] {
            assert!(!attached_capable(&caps));
        }
    }

    #[test]
    fn explicit_native_and_ready_ipc_support_direct_input() {
        assert!(
            attached_capable(&capabilities()),
            "missing direct IPC route"
        );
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
            go_native_input_reconcile_v1: None,
            correlation: Some(request.clone()),
            status: Status::ProbeReady as i32,
            offer_id: Uuid::now_v7().to_string(),
        }
    }

    fn queued(actor: &mut Actor) -> Probe {
        let Ingress::Probe(probe) = actor
            .native_probe
            .as_mut()
            .unwrap()
            .receive
            .try_recv()
            .unwrap()
        else {
            panic!("expected probe ingress");
        };
        probe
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
