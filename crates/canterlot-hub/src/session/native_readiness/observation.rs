//! Однократная сверка на исходном Control. Даже точный ответ ещё требует
//! независимой проверки применённой истории обоих журналов.

use super::*;
use canterlot_proto::{
    go_native_input_reconcile::{
        Negotiation, Original,
        hub::{HubObservation, JournalMinimum},
    },
    worker::{
        ipc,
        v1::{
            GoNativeInputDisposition as Disposition, GoNativeInputObservation,
            GoNativeInputReceipt as Receipt, GoNativeInputReconcileReply as Reply,
            GoNativeInputReconcileRequest as Request, JournalCursor,
        },
    },
};
use sha2::{Digest, Sha256};
use std::time::Duration;

mod result;
pub use result::{InputObservationCurrency, RecordedInputObservation};

/// Состояние отправки в момент ограждения. Attempted допускает уже
/// переданный кадр, в том числе при потере подтверждения транзакции.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GrantFence {
    Ready,
    Queued,
    Attempted,
}

/// Срезы из Hello лишь ограничивают ответ снизу. Точную позицию Ready,
/// непрерывность IPC и исключительность передачи проверяет воркер.
pub struct ProvisionalInputObservation {
    pub disposition: Disposition,
    pub reply: Reply,
    pub fence: GrantFence,
    pub scope: NativeCommandScope,
    pub operation: Uuid,
    pub conversation: Uuid,
    pub input: Uuid,
    pub cj_hello: JournalCursor,
    pub sj_hello: Option<JournalCursor>,
    pub cj_lower_bound: JournalMinimum,
    pub sj_lower_bound: JournalMinimum,
}

/// Создаётся только из результата подтверждённой выдачи A. Не даёт права
/// на доставку. Несколько экземпляров конкурируют за один и тот же слот.
pub struct NativeInputObserver {
    registry: Registry,
    target: ReadinessTarget,
    probe: GrantProbe,
}

impl PersistedInputGrant {
    pub fn observer(&self) -> Option<NativeInputObserver> {
        let probe = self.ticket.persisted_probe(&self.binding)?;
        probe.proof.then(|| NativeInputObserver {
            registry: self.ticket.guard.registry.clone(),
            target: self.ticket.guard.target,
            probe,
        })
    }
}

struct Plan {
    binding: NativeInputGrantBinding,
    data_key: Uuid,
    probe: GrantProbe,
    request: Request,
    validator: HubObservation,
    cj_hello: JournalCursor,
    sj_hello: Option<JournalCursor>,
    cj: JournalMinimum,
    sj: JournalMinimum,
    deadline: Instant,
}

impl Plan {
    fn build(
        slot: &ProbeSlot,
        control: &ProofControl,
        probe: GrantProbe,
        deadline: Instant,
    ) -> Option<Self> {
        let binding = slot.persisted.as_ref()?;
        let launch = binding.launch?;
        let hello = control.hello.as_ref()?;
        if control.data_key != Some(slot.data_key) || hello.cj != launch.cj.to_string() {
            return None;
        }
        let cj_hello = hello.cursors.get(&hello.cj)?;
        let sj_id = launch.sj.to_string();
        let sj_hello = hello.cursors.get(&sj_id);
        let cj = JournalMinimum::from_launch(hello.cj.clone(), launch.stored, Some(cj_hello))?;
        let sj = JournalMinimum::from_launch(sj_id, launch.running, sj_hello)?;
        // Исторический запуск с другого Control допустим только при полном
        // покрытии обоих фактов исходными удалёнными снимками.
        if !launch.same_control
            && (cj_hello.last_seq < cj.last_seq
                || sj_hello.is_none_or(|c| c.last_seq < sj.last_seq))
        {
            return None;
        }
        let ready = slot.proof_ready.as_ref()?;
        if ready.go_native_input_reconcile_v1 != Some(true)
            || ready.correlation.as_ref() != Some(&slot.wire)
            || slot.wire.request_id != probe.request_id.to_string()
        {
            return None;
        }
        // Явный ProbeReady удостоверяет ровно эти три возможности исходного
        // прикрепления. Хаб не получает полного списка Attached и не может
        // подтвердить, что воркер сохранил это прикрепление до ответа.
        let attested = [
            CAPABILITY_GO_NATIVE_EXECUTION_V1,
            CAPABILITY_GO_NATIVE_INPUT_READY_V1,
            PROOF,
        ]
        .map(str::to_owned);
        let negotiation = Negotiation {
            offered: &control.offered,
            accepted: &control.accepted,
            attach: ready.go_native_input_reconcile_v1,
            attached: &attested,
        };
        let command = binding.decode_command()?;
        let command::Kind::GoNativeInput(body) = command.kind.as_ref()? else {
            return None;
        };
        let effective = body.binding.clone()?;
        let delivery = ipc::GoNativeInputDelivery {
            correlation: Some(slot.wire.clone()),
            offer_id: probe.issuance_id.to_string(),
            delivery: Some(ipc::GoNativeDeliver {
                binding: Some(effective.clone()),
                deliver: Some(ipc::Deliver {
                    command: Some(command),
                    files: Vec::new(),
                }),
            }),
        };
        let observation_id = Uuid::now_v7().to_string();
        let validator = HubObservation::new(
            slot.release,
            Original {
                negotiation,
                ready,
                issuance_id: &delivery.offer_id,
                effective: &effective,
                delivery: &delivery,
                cj: cj_hello,
                sj: &sj,
            },
            &cj,
            negotiation,
            &observation_id,
        )?;
        let request = Request {
            observation: Some(GoNativeInputObservation {
                observation_id,
                correlation: delivery.correlation,
                offer_id: delivery.offer_id,
                sj_journal_id: sj.journal_id.clone(),
            }),
            command_sha256: Sha256::digest(&binding.command_bytes).to_vec(),
        };
        validator.matches_control_request(&request).then(|| Self {
            binding: binding.clone(),
            data_key: slot.data_key,
            probe,
            request,
            validator,
            cj_hello: cj_hello.clone(),
            sj_hello: sj_hello.cloned(),
            cj,
            sj,
            deadline: deadline.min(slot.deadline),
        })
    }

    fn current_scope(&self, registry: &Registry, entry: &mut SessionEntry) -> bool {
        registry.readiness_current(entry, self.binding.scope)
            && proof_supported(entry)
            && entry
                .proof_control
                .as_ref()
                .and_then(|control| control.data_key)
                == Some(self.data_key)
            && entry
                .data
                .as_ref()
                .is_some_and(|(key, cancel)| *key == self.data_key && !cancel.is_cancelled())
    }

    async fn check(
        &self,
        pool: &PgPool,
        registry: &Registry,
        limits: &LimitsConfig,
    ) -> Option<(Instant, Option<i64>)> {
        use crate::go_native_approval::lifecycle::grant::observation_in_tx;
        let result = timeout_at(
            self.deadline
                .min(Instant::now() + Duration::from_millis(1200)),
            async {
                let mut tx = crate::db::begin(pool).await.ok()?;
                for setting in [
                    "set local lock_timeout = '300ms'",
                    "set local statement_timeout = '800ms'",
                ] {
                    sqlx::query(setting).execute(&mut *tx).await.ok()?;
                }
                let checked =
                    observation_in_tx(&mut tx, registry, &self.binding, self.probe, limits).await;
                tx.rollback().await.ok()?;
                checked.ok().flatten()
            },
        )
        .await
        .ok()??;
        (result.0.min(self.deadline) > Instant::now()).then_some(result)
    }
}

pub(super) struct Waiter {
    plan: Arc<Plan>,
    reply: Option<oneshot::Sender<(Disposition, Reply)>>,
    sent: bool,
}

impl Waiter {
    pub(super) fn offer(&self) -> String {
        self.plan.probe.issuance_id.to_string()
    }
}

struct Guard {
    registry: Registry,
    plan: Arc<Plan>,
}

impl Guard {
    fn current<'a>(&self, entry: &'a mut SessionEntry) -> Option<&'a mut Waiter> {
        let binding = &self.plan.binding;
        if !self.plan.current_scope(&self.registry, entry) || self.plan.deadline <= Instant::now() {
            return None;
        }
        let slot = entry.readiness.get_mut(&binding.execution)?;
        if slot.data_key != self.plan.data_key || slot.original.is_some() {
            return None;
        }
        let Phase::Observing(waiter) = &mut slot.phase else {
            return None;
        };
        Arc::ptr_eq(&waiter.plan, &self.plan).then_some(waiter)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let binding = &self.plan.binding;
        let mut entries = self.registry.entries.lock().expect("session registry lock");
        if let Some(entry) = entries.get_mut(&binding.scope.machine)
            && entry.key == binding.scope.incarnation
            && let Some(slot) = entry.readiness.get(&binding.execution)
            && matches!(&slot.phase, Phase::Observing(w) if Arc::ptr_eq(&w.plan,&self.plan))
        {
            entry.readiness.remove(&binding.execution);
        }
    }
}

pub struct PendingInputObservation {
    guard: Guard,
    fence: GrantFence,
    reply: oneshot::Receiver<(Disposition, Reply)>,
    pool: PgPool,
    limits: LimitsConfig,
    #[cfg(feature = "fault-injection")]
    backlog: Arc<Notify>,
}

impl NativeInputObserver {
    /// Ограждение предшествует ожиданиям БД. Отказ, истечение срока или
    /// отмена после него не возвращают право постановки исходного кадра.
    pub async fn start(
        self,
        pool: &PgPool,
        limits: &LimitsConfig,
        budget: Duration,
    ) -> Option<PendingInputObservation> {
        let deadline = Instant::now() + budget.min(Duration::from_secs(5));
        let target = self.target;
        let (sender, reply) = oneshot::channel();
        let (plan, fence) = {
            let mut entries = self.registry.entries.lock().expect("session registry lock");
            let entry = entries.get_mut(&target.scope.machine)?;
            if !self.registry.readiness_current(entry, target.scope) || !proof_supported(entry) {
                return None;
            }
            let slot = entry.readiness.get_mut(&target.execution)?;
            if slot.target != target
                || slot.data_key != entry.data.as_ref()?.0
                || slot.deadline.min(deadline) <= Instant::now()
            {
                return None;
            }
            let (id, fence) = match slot.phase {
                Phase::Ready(id) => (id, GrantFence::Ready),
                Phase::Queued(id) => (id, GrantFence::Queued),
                Phase::Attempted(id) => (id, GrantFence::Attempted),
                _ => return None,
            };
            if id != self.probe.issuance_id {
                return None;
            }
            let plan = Arc::new(Plan::build(
                slot,
                entry.proof_control.as_ref()?,
                self.probe,
                deadline,
            )?);
            slot.phase = Phase::Observing(Waiter {
                plan: plan.clone(),
                reply: Some(sender),
                sent: false,
            });
            slot.deadline = plan.deadline;
            slot.original = None;
            (plan, fence)
        };
        let guard = Guard {
            registry: self.registry,
            plan,
        };
        let (paid, _) = guard.plan.check(pool, &guard.registry, limits).await?;
        let wake = {
            let mut entries = guard
                .registry
                .entries
                .lock()
                .expect("session registry lock");
            let entry = entries.get_mut(&target.scope.machine)?;
            guard.current(entry)?;
            let frame = ControlDown {
                msg: Some(control_down::Msg::GoNativeInputReconcileRequest(
                    guard.plan.request.clone(),
                )),
            };
            native_queue::Queue::enqueue(
                entry,
                frame,
                guard.plan.deadline.min(paid),
                CommandFrameKind::GrantObservation,
            )
            .ok()?
        };
        drop(QueueWake(wake));
        Some(PendingInputObservation {
            guard,
            fence,
            reply,
            pool: pool.clone(),
            limits: limits.clone(),
            #[cfg(feature = "fault-injection")]
            backlog: Arc::new(Notify::new()),
        })
    }
}

impl PendingInputObservation {
    pub async fn wait(self) -> Option<ProvisionalInputObservation> {
        let guard = self.guard;
        let plan = &guard.plan;
        let (disposition, reply) = timeout_at(plan.deadline, self.reply).await.ok()?.ok()?;
        if disposition == Disposition::Unknown {
            return None;
        }
        let (paid, stored) = plan
            .check(&self.pool, &guard.registry, &self.limits)
            .await?;
        if let Some(stored) = stored
            && disposition != Disposition::Intent
            && (reply.receipt == Receipt::Absent as i32
                || reply.cj.as_ref()?.last_seq < u64::try_from(stored).ok()?)
        {
            return None;
        }
        let binding = &plan.binding;
        {
            let mut entries = guard
                .registry
                .entries
                .lock()
                .expect("session registry lock");
            guard.current(entries.get_mut(&binding.scope.machine)?)?;
            if paid <= Instant::now() {
                return None;
            }
        }
        Some(ProvisionalInputObservation {
            disposition,
            reply,
            fence: self.fence,
            scope: binding.scope,
            operation: binding.operation,
            conversation: binding.conversation,
            input: binding.input_id,
            cj_hello: plan.cj_hello.clone(),
            sj_hello: plan.sj_hello.clone(),
            cj_lower_bound: plan.cj.clone(),
            sj_lower_bound: plan.sj.clone(),
        })
    }
}

impl Registry {
    pub(crate) async fn send_observation(
        &self,
        pool: &PgPool,
        limits: &LimitsConfig,
        lease: &ControlLease,
        credential: &[u8],
        request: &Request,
    ) -> bool {
        let Some(wire) = request
            .observation
            .as_ref()
            .and_then(|key| key.correlation.as_ref())
        else {
            return false;
        };
        let Some(Some(plan)) =
            self.with_readiness_slot(lease, credential, wire, |entry, execution| {
                let Phase::Observing(waiter) = &entry.readiness[&execution].phase else {
                    return None;
                };
                (!waiter.sent
                    && proof_supported(entry)
                    && waiter.plan.validator.matches_control_request(request))
                .then(|| waiter.plan.clone())
            })
        else {
            return false;
        };
        let check = plan.check(pool, self, limits).await;
        self.with_readiness_slot(lease, credential, wire, |entry, execution| {
            let supported = proof_supported(entry);
            let slot = entry
                .readiness
                .get_mut(&execution)
                .expect("live observation");
            let Phase::Observing(waiter) = &mut slot.phase else {
                return false;
            };
            if waiter.sent || !Arc::ptr_eq(&plan, &waiter.plan) {
                return false;
            }
            if !supported || check.is_none_or(|(paid, _)| paid.min(plan.deadline) <= Instant::now())
            {
                entry.readiness.remove(&execution);
                return false;
            }
            waiter.sent = true;
            true
        })
        .unwrap_or(false)
    }

    pub(crate) fn receive_observation(
        &self,
        lease: &ControlLease,
        credential: &[u8],
        reply: Reply,
    ) {
        let Some(wire) = reply
            .observation
            .as_ref()
            .and_then(|key| key.correlation.clone())
        else {
            return;
        };
        self.with_readiness_slot(lease, credential, &wire, |entry, execution| {
            if !proof_supported(entry) {
                return;
            }
            let slot = entry
                .readiness
                .get_mut(&execution)
                .expect("live observation");
            if let Phase::Observing(waiter) = &mut slot.phase
                && waiter.sent
                && waiter.reply.is_some()
                && let Some(status) = waiter.plan.validator.control_reply(&reply)
                && waiter.plan.deadline > Instant::now()
                && let Some(sender) = waiter.reply.take()
            {
                let _ = sender.send((status, reply));
            }
        });
    }
}
