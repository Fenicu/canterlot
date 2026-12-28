//! Сверка на исходном IPC. Один замер на привязку, без очереди ожидания
//! места. Актор не ждёт ни проверки журналов, ни ответа сопровождения.

use super::*;
use crate::store::NativeInputObservation as Cut;
use canterlot_proto::{
    go_native_input_reconcile::{
        CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1, Negotiation, Observation, Original,
    },
    worker::v1::{
        GoNativeInputDisposition as Disposition, GoNativeInputReceipt as Receipt,
        GoNativeInputReconcileReply as Reply, GoNativeInputReconcileRequest as Request,
        JournalCursor,
    },
};
use tokio::{
    sync::{Semaphore, oneshot},
    time::{Duration, Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;

const LIMIT: Duration = Duration::from_secs(2);

pub(super) struct Baseline {
    pub(super) data: Option<tokio::sync::watch::Receiver<bool>>,
    pub(super) deadline: Instant,
    cj: JournalCursor,
    agreed: [String; 3],
    pub(super) retired: CancellationToken,
}

impl Baseline {
    pub(super) fn expired(&self) -> bool {
        Instant::now() >= self.deadline
            || self
                .data
                .as_ref()
                .is_some_and(|data| !matches!(data.has_changed(), Ok(false)))
    }
}

// Только эти три возможности нужны для повторной проверки согласования.
// Произвольные списки от соседей не удерживаем.
fn capabilities() -> [String; 3] {
    [
        IPC_CAP_GO_NATIVE_EXECUTION_V1,
        CAPABILITY_GO_NATIVE_INPUT_READY_V1,
        CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1,
    ]
    .map(str::to_owned)
}

pub(in crate::exec::manager) struct Socket {
    attached: [String; 3],
    closed: CancellationToken,
    budget: Arc<Semaphore>,
    pending: Mutex<Option<Waiter>>,
}

impl Socket {
    pub(super) fn negotiated(attach: Option<bool>, caps: &[String]) -> Option<Arc<Self>> {
        let attached = capabilities();
        (attach == Some(true) && attached.iter().all(|cap| caps.contains(cap))).then(|| {
            Arc::new(Self {
                attached,
                closed: CancellationToken::new(),
                budget: Arc::new(Semaphore::new(1)),
                pending: Mutex::default(),
            })
        })
    }

    fn negotiation<'a>(&'a self, offered: &'a [String], accepted: &'a [String]) -> Negotiation<'a> {
        Negotiation {
            offered,
            accepted,
            attach: Some(true),
            attached: &self.attached,
        }
    }

    pub(in crate::exec::manager) fn close(&self) {
        self.closed.cancel();
        self.pending.lock().expect("observation lock").take();
    }

    // Чужое эхо и повторы до общей очереди не доходят. Единственный
    // подходящий ответ проходит за предыдущими записями SJ того же потока.
    pub(in crate::exec::manager) fn take(
        &self,
        reply: ipc::GoNativeInputReconcileReply,
    ) -> Option<Box<Response>> {
        let mut slot = self.pending.lock().expect("observation lock");
        let waiter = slot.as_ref()?;
        let status = waiter.expected.ipc_reply(&reply)?;
        if status != Disposition::Unknown
            && reply.sj.as_ref()?.frame_observed != Some(waiter.complete)
        {
            return None;
        }
        let waiter = slot.take()?;
        Some(Box::new(Response { waiter, reply }))
    }
}

fn covers(cut: &JournalCursor, previous: &JournalCursor) -> bool {
    cut.journal_id == previous.journal_id
        && cut.last_seq >= previous.last_seq
        && cut.acked_seq_known_to_worker >= previous.acked_seq_known_to_worker
        && cut.first_stored_seq >= previous.first_stored_seq
}

struct Waiter {
    original: Arc<Probe>,
    expected: Arc<Observation>,
    complete: bool,
    deadline: Instant,
    result: oneshot::Sender<Option<ipc::GoNativeInputReconcileReply>>,
}

pub(in crate::exec::manager) struct Response {
    waiter: Waiter,
    reply: ipc::GoNativeInputReconcileReply,
}

pub(in crate::exec::manager) struct Fence {
    waiter: Waiter,
    request: Option<ipc::GoNativeInputReconcileRequest>,
}

impl Actor {
    fn observation_current(&self, waiter: &Waiter) -> bool {
        let Some(attachment) = &self.native_probe else {
            return false;
        };
        let request = &waiter.original.request;
        let key = (
            Uuid::parse_str(&request.command_id).expect("validated probe"),
            request.dispatch_attempt,
        );
        Instant::now() < waiter.deadline
            && !waiter.result.is_closed()
            && attachment
                .observing
                .ptr_eq(&Arc::downgrade(&waiter.original))
            && waiter
                .original
                .baseline
                .as_ref()
                .is_some_and(|b| !b.retired.is_cancelled())
            && attachment
                .replies
                .socket
                .as_ref()
                .is_some_and(|s| !s.closed.is_cancelled())
            && self
                .shared
                .input_reconciliation_gates(true)
                .go_native_input_reconcile()
            && self.shared.hub_go_native_execution.load(Ordering::SeqCst)
            && self.input_link_current(attachment, &waiter.original)
            && !self.cancelled_local.contains(&key)
            && !self.native_received.contains(&key)
            && self.handed.contains(&key) == waiter.complete
    }

    // Только этот актор владеет писателем. Вход сюда после отзыва дочернего
    // допуска означает, что исходная запись завершилась либо не начиналась.
    // При прерванной записи link_lost уже снял этот маршрут.
    pub(in crate::exec::manager) fn observe_input(&mut self, fence: Fence) {
        let Fence { waiter, request } = fence;
        if !self.observation_current(&waiter) {
            return;
        }
        let Some(request) = request else {
            let _ = waiter.result.send(None);
            return;
        };
        let Some(socket) = self
            .native_probe
            .as_ref()
            .and_then(|a| a.replies.socket.clone())
        else {
            return;
        };
        let mut pending = socket.pending.lock().expect("observation lock");
        if socket.closed.is_cancelled()
            || pending.as_ref().is_some_and(|old| !old.result.is_closed())
        {
            return;
        }
        let Some(link) = self.link.as_mut() else {
            return;
        };
        let sent = try_send_frame(link, down::Msg::GoNativeInputReconcileRequest(request));
        if sent == Ok(true) {
            *pending = Some(waiter);
        }
        drop(pending);
        if sent.is_err() {
            self.link_lost();
        }
    }

    pub(in crate::exec::manager) fn finish_observation(&self, response: Response) {
        let Response { waiter, reply } = response;
        if self.observation_current(&waiter) {
            let _ = waiter.result.send(Some(reply));
        }
    }
}

pub(crate) struct Source {
    registration: mpsc::WeakUnboundedSender<Msg>,
    socket: Arc<Socket>,
    ingress: mpsc::Sender<Ingress>,
    original: Arc<Probe>,
    wrapper: Arc<GoNativeInputDelivery>,
    witness: NativeInputWitness,
    sj: JournalCursor,
    epoch: u64,
    permit: Arc<tokio::sync::OwnedSemaphorePermit>,
}

impl Drop for Source {
    fn drop(&mut self) {
        let mut slot = self.socket.pending.lock().expect("observation lock");
        if slot
            .as_ref()
            .is_some_and(|w| Arc::ptr_eq(&w.original, &self.original))
        {
            slot.take();
        }
    }
}

impl NativeHubLink {
    // Копию версии Data никогда не продвигаем. Даже два слитых уведомления
    // об обрыве и восстановлении оставляют исходный замер недействительным.
    pub(crate) fn original_data_live(&self) -> bool {
        self.original_data
            .as_ref()
            .is_none_or(|data| matches!(data.has_changed(), Ok(false)))
    }

    pub(crate) fn input_deadline() -> Instant {
        Instant::now() + LIMIT
    }

    pub(crate) async fn try_reconcilable_probe(
        &self,
        request: GoNativeInputProbe,
        reply_to: &mpsc::Sender<ControlUp>,
        offered: &[String],
        accepted: &[String],
        deadline: Instant,
    ) {
        if Instant::now() >= deadline {
            return;
        }
        let Some(dispatch) = self.dispatch.as_ref().filter(|d| d.is_live()) else {
            return;
        };
        if !valid_probe(&request) {
            return;
        }
        let execution = Uuid::parse_str(&request.execution_id).expect("validated execution");
        let (send, permit, socket) = {
            let routes = self
                .shared
                .native_probe_routes
                .lock()
                .expect("probe routes lock");
            let Some(route) = routes
                .get(&execution)
                .filter(|r| r.generation == request.execution_generation)
            else {
                return;
            };
            let Ok(permit) = route.probes.clone().try_acquire_owned() else {
                return;
            };
            (route.send.clone(), permit, route.socket.clone())
        };
        let baseline = if let Some(socket) = socket
            && socket
                .negotiation(offered, accepted)
                .supported(self.shared.input_reconciliation_gates(true))
            && self.shared.hub_go_native_execution.load(Ordering::SeqCst)
        {
            let job = self.shared.store.call(|slot| Ok(open(slot)?.cj_cursor()?));
            let Ok(Ok(cj)) = timeout_at(deadline, job).await else {
                return;
            };
            if socket.closed.is_cancelled()
                || !dispatch.is_live()
                || !self.original_data_live()
                || Instant::now() >= deadline
            {
                return;
            }
            Some(Box::new(Baseline {
                data: self.original_data.clone(),
                deadline,
                cj,
                // До обращения к хранилищу проверены оба списка Control.
                agreed: capabilities(),
                retired: CancellationToken::new(),
            }))
        } else {
            None
        };
        let _ = send.try_send(Ingress::Probe(Probe {
            request,
            dispatch: dispatch.clone(),
            reply_to: reply_to.clone(),
            ingress: Some(permit),
            #[cfg(feature = "fault-injection")]
            trace: self.probe_trace.clone(),
            baseline,
        }));
    }

    pub(crate) fn issued_input(&self, request: &Request) -> Option<Source> {
        let dispatch = self.dispatch.as_ref().filter(|d| d.is_live())?;
        let key = request.observation.as_ref()?;
        let probe = key.correlation.as_ref()?;
        let execution = Uuid::parse_str(&probe.execution_id).ok()?;
        let routes = self
            .shared
            .native_probe_routes
            .lock()
            .expect("probe routes lock");
        let route = routes.get(&execution)?;
        let socket = route.socket.clone()?;
        let slot = route.ready.lock().expect("offer lock");
        let ready = slot.as_ref()?;
        if !ready.original.dispatch.same_link(dispatch)
            || ready.original.request != *probe
            || ready.id != key.offer_id
            || ready.fingerprint.as_ref() != Some(&request.command_sha256)
        {
            return None;
        }
        let sj = ready.trace.ready_sj.as_ref()?;
        if sj.journal_id != key.sj_journal_id {
            return None;
        }
        Some(Source {
            registration: route.registration.clone(),
            permit: Arc::new(socket.budget.clone().try_acquire_owned().ok()?),
            socket,
            ingress: route.send.clone(),
            original: ready.original.clone(),
            wrapper: ready.trace.pinned.clone()?,
            witness: NativeInputWitness(Arc::downgrade(&ready.trace.identity)),
            sj: sj.clone(),
            epoch: route.epoch,
        })
    }

    /// Вызывать только за барьером всех более ранних ручных команд Control,
    /// включая ещё не переданные хранилищу. Поток Control не должен ждать
    /// замер в своём цикле. Результат не даёт разрешения на отправку.
    pub(crate) async fn observe_native_input(
        &self,
        request: &Request,
        offered: &[String],
        accepted: &[String],
        source: Source,
        deadline: Instant,
    ) -> Option<Reply> {
        if !self.dispatch.as_ref()?.same_link(&source.original.dispatch) {
            return None;
        }
        let baseline = source.original.baseline.as_ref()?;
        tokio::select! {
            biased;
            () = source.original.dispatch.live.cancelled() => None,
            () = source.socket.closed.cancelled() => None,
            () = baseline.retired.cancelled() => None,
            result = timeout_at(deadline, self.observe(&source, request, offered, accepted, deadline)) =>
                result.ok().flatten().filter(|_| Instant::now() < deadline),
        }
    }

    async fn observe(
        &self,
        source: &Source,
        request: &Request,
        offered: &[String],
        accepted: &[String],
        deadline: Instant,
    ) -> Option<Reply> {
        if Instant::now() >= deadline || !self.original_data_live() {
            return None;
        }
        // На живом Control после очередей сеанса проходим очередь обычных
        // команд актора. Разрешение остаётся и у сообщения до обработки,
        // чтобы при таймаутах за зависшим актором не росла очередь барьеров.
        if self.original_data.is_some() {
            let (reply, result) = oneshot::channel();
            source
                .registration
                .upgrade()?
                .send(Msg::InputBarrier {
                    epoch: source.epoch,
                    permit: source.permit.clone(),
                    reply,
                })
                .ok()?;
            result.await.ok()?;
            if Instant::now() >= deadline || !self.original_data_live() {
                return None;
            }
        }
        let key = request.observation.as_ref()?;
        let baseline = source.original.baseline.as_ref()?;
        let ready = GoNativeInputReadinessReply {
            correlation: Some(source.original.request.clone()),
            status: Status::ProbeReady as i32,
            offer_id: source.wrapper.offer_id.clone(),
            go_native_input_reconcile_v1: Some(true),
        };
        let command = source.wrapper.command.as_ref()?;
        let binding = crate::go_execution::native_command_binding(command)?;
        let delivery = ipc::GoNativeInputDelivery {
            correlation: source.wrapper.correlation.clone(),
            offer_id: source.wrapper.offer_id.clone(),
            delivery: Some(ipc::GoNativeDeliver {
                binding: Some(binding.clone()),
                deliver: Some(Deliver {
                    command: Some(command.clone()),
                    files: vec![],
                }),
            }),
        };
        let gates = self.shared.input_reconciliation_gates(true);
        let current = source.socket.negotiation(offered, accepted);
        let expected = Arc::new(Observation::new(
            gates,
            Original {
                negotiation: source
                    .socket
                    .negotiation(&baseline.agreed, &baseline.agreed),
                ready: &ready,
                issuance_id: &source.wrapper.offer_id,
                effective: binding,
                delivery: &delivery,
                cj: &baseline.cj,
                sj: &source.sj,
            },
            current,
            &key.observation_id,
        )?);
        if !expected.matches_control_request(request)
            || !self.shared.hub_go_native_execution.load(Ordering::SeqCst)
        {
            return None;
        }
        drop(delivery);
        if Instant::now() >= deadline {
            return None;
        }
        let (retired, cut) = reconciliation::retire(
            self.shared.clone(),
            source.witness.clone(),
            source.wrapper.clone(),
        )
        .await?;
        let (issuance, pre, initial) = match cut {
            Cut::RequiresSupervisor { issuance, cj, .. } => (issuance, false, cj),
            Cut::PreIpc { issuance, cj, .. } if !retired.complete => (issuance, true, cj),
            _ => return None,
        };
        let ipc = ipc::GoNativeInputReconcileRequest {
            observation: Some(key.clone()),
            binding_sha256: issuance.binding_digest.clone(),
            delivery_sha256: issuance.delivery_digest.clone(),
        };
        if Instant::now() >= deadline
            || !covers(&initial, &baseline.cj)
            || issuance.probe != source.original.request
            || issuance.offer_id != key.offer_id
            || issuance.command_digest != request.command_sha256
            || issuance.attachment_epoch != source.epoch
            || !expected.matches_ipc_request(&ipc)
            || !retired.current(&self.shared)
        {
            return None;
        }
        let (result, receive) = oneshot::channel();
        source
            .ingress
            .try_send(Ingress::Observe(Box::new(Fence {
                waiter: Waiter {
                    original: source.original.clone(),
                    expected: expected.clone(),
                    complete: retired.complete,
                    deadline,
                    result,
                },
                request: (!pre).then_some(ipc),
            })))
            .ok()?;
        let response = receive.await.ok()?;
        if Instant::now() >= deadline {
            return None;
        }
        let (retired, cut) = retired.recheck(self.shared.clone(), issuance).await?;
        let mut reply = Reply {
            observation: Some(key.clone()),
            ..Default::default()
        };
        match (cut, response) {
            (Cut::PreIpc { cj, inbox_seq, .. }, None) if pre && covers(&cj, &initial) => {
                reply.disposition = Disposition::PreIpc as i32;
                reply.receipt = if inbox_seq.is_some() {
                    Receipt::Pending
                } else {
                    Receipt::Absent
                } as i32;
                reply.cj = Some(cj);
            }
            (Cut::RequiresSupervisor { cj, .. }, Some(response))
                if !pre && covers(&cj, &initial) =>
            {
                match expected.ipc_reply(&response)? {
                    Disposition::Prevented => {
                        reply.receipt = Receipt::ExactHandoff as i32;
                        reply.cj = Some(cj);
                    }
                    Disposition::Intent => {}
                    _ => return None,
                }
                reply.disposition = response.disposition;
                reply.sj = response.sj;
            }
            _ => return None,
        }
        expected.control_reply(&reply)?;
        (retired.current(&self.shared)
            && !baseline.retired.is_cancelled()
            && !source.socket.closed.is_cancelled()
            && self.shared.hub_go_native_execution.load(Ordering::SeqCst)
            && current.supported(self.shared.input_reconciliation_gates(true)))
        .then_some(reply)
    }
}
