use super::*;
use crate::{
    exec::ExecutionManager,
    store::{
        InputReservation, NativeHandoffReservation, NativeInputIssuance, NativeInputObservation,
    },
};
use canterlot_proto::worker::v1::{GoPricing, content_block};

/// Слабая ссылка на одну выдачу, без текста, канала или допуска к исполнению.
#[doc(hidden)]
#[derive(Clone)]
pub struct NativeInputWitness(pub(super) Weak<()>);

pub(super) struct Trace {
    pub(super) ready_sj: Option<canterlot_proto::worker::v1::JournalCursor>,
    pub(super) pinned: Option<Arc<GoNativeInputDelivery>>,
    pub(super) identity: Arc<()>,
    journal: Option<Uuid>,
    binding_digest: Option<Vec<u8>>,
    issuance: Option<Box<NativeInputIssuance>>,
    frame_checked: bool,
    reservation: InputReservation,
    writing: bool,
    complete: bool,
}

fn digest(message: &impl Message) -> Vec<u8> {
    super::super::sha256(&message.encode_to_vec())
}

impl Trace {
    pub(super) fn new(actor: &Actor, key: (Uuid, u32)) -> Self {
        let eligible = actor.cli_started
            && !actor.journal_closed
            && !actor.cancelled_local.contains(&key)
            && !actor.native_received.contains(&key)
            && !actor.handed.contains(&key);
        Self {
            ready_sj: None,
            pinned: None,
            identity: Arc::new(()),
            journal: actor.journal_id,
            binding_digest: actor.native_binding.as_ref().map(digest),
            issuance: None,
            frame_checked: false,
            reservation: if eligible {
                InputReservation::Unreserved
            } else {
                InputReservation::Uncertain
            },
            writing: false,
            complete: false,
        }
    }

    pub(super) fn project(wrapper: &GoNativeInputDelivery) -> Option<Box<NativeInputIssuance>> {
        let command = wrapper.command.as_ref()?;
        let Kind::GoNativeInput(operation) = command.kind.as_ref()? else {
            return None;
        };
        let input = operation.input.as_ref()?;
        let binding = operation.binding.as_ref()?;
        if binding.pricing != GoPricing::Paid as i32
            || input.settings.is_some()
            || !input.merge_branches.is_empty()
            || !input
                .content
                .iter()
                .all(|block| matches!(block.block, Some(content_block::Block::Text(_))))
        {
            return None;
        }
        let delivery = ipc::GoNativeDeliver {
            binding: Some(binding.clone()),
            deliver: Some(Deliver {
                command: Some(command.clone()),
                files: vec![],
            }),
        };
        Some(Box::new(NativeInputIssuance {
            probe: wrapper.correlation.clone()?,
            offer_id: wrapper.offer_id.clone(),
            attachment_epoch: 0,
            command_digest: digest(command),
            binding_digest: digest(binding),
            delivery_digest: digest(&delivery),
        }))
    }

    pub(super) fn queued(&mut self, issuance: Option<Box<NativeInputIssuance>>, epoch: u64) {
        if let Some(mut issuance) = issuance {
            if self.binding_digest.as_ref() != Some(&issuance.binding_digest) {
                self.reservation = InputReservation::Uncertain;
            }
            issuance.attachment_epoch = epoch;
            self.issuance = Some(issuance);
        }
    }

    pub(super) fn check_frame(&mut self, frame: &ipc::GoNativeInputDelivery) {
        self.frame_checked = self.issuance.as_ref().is_some_and(|issued| {
            frame.correlation.as_ref() == Some(&issued.probe)
                && frame.offer_id == issued.offer_id
                && frame
                    .delivery
                    .as_ref()
                    .is_some_and(|d| digest(d) == issued.delivery_digest)
        });
        if !self.frame_checked {
            self.reservation = InputReservation::Uncertain;
        }
    }

    // Вызывается до выхода из того же задания хранилища, которое записало
    // квитанцию. Existing никогда не наследует связь с первой выдачей.
    pub(super) fn reserved(&mut self, result: &NativeHandoffReservation, inbox: Option<u64>) {
        self.reservation = match (self.reservation, result, inbox) {
            (InputReservation::Unreserved, NativeHandoffReservation::New, Some(seq))
                if self.frame_checked =>
            {
                InputReservation::First(seq)
            }
            _ => InputReservation::Uncertain,
        };
    }

    pub(super) fn writing(&mut self, writing: bool) {
        self.writing = writing;
        // Неудачная отправка всегда снимает привязку вместе со следом.
        self.complete = !writing;
    }
}

impl ExecutionManager {
    #[doc(hidden)]
    pub fn native_input_witness(&self, execution: Uuid) -> Option<NativeInputWitness> {
        let routes = self
            .shared
            .native_probe_routes
            .lock()
            .expect("probe routes lock");
        let slot = routes.get(&execution)?.ready.lock().expect("offer lock");
        let ready = slot.as_ref()?;
        ready.trace.issuance.as_ref()?;
        Some(NativeInputWitness(Arc::downgrade(&ready.trace.identity)))
    }

    /// Отзывает одну уже наблюдавшуюся доставку. Проверка журнала и отзыв
    /// упорядочены той же очередью, что запись inbox и резервирование IPC.
    /// Перед запросом к сопровождению всё равно нужен барьер актора на том
    /// же потоке IPC. Срез хранилища не подтверждает завершение записи.
    #[doc(hidden)]
    pub async fn reconcile_native_input(
        &self,
        witness: NativeInputWitness,
        wrapper: GoNativeInputDelivery,
    ) -> NativeInputObservation {
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            retire(self.shared.clone(), witness, Arc::new(wrapper)),
        )
        .await
        .ok()
        .flatten()
        .map(|(_, observation)| observation)
        .unwrap_or(NativeInputObservation::Unknown)
    }
}

pub(super) struct Retired {
    wrapper: Arc<GoNativeInputDelivery>,
    conversation: String,
    execution: Uuid,
    journal: Uuid,
    epoch: u64,
    parent: NativeDispatch,
    reservation: InputReservation,
    pub(super) complete: bool,
}

impl Retired {
    fn command(&self) -> &Command {
        self.wrapper.command.as_ref().expect("validated command")
    }

    pub(super) fn current(&self, shared: &Shared) -> bool {
        let (execution, epoch, journal) = (self.execution, self.epoch, self.journal);

        if shared.machine_shutdown.load(Ordering::SeqCst)
            || *shared.shutdown.borrow()
            || shared
                .sealed_journals
                .lock()
                .expect("sealed journals lock")
                .contains(&journal)
        {
            return false;
        }
        let actors = shared.actors.lock().expect("actors lock");
        let current = shared.native_dispatch.lock().expect("native dispatch lock");
        let routes = shared
            .native_probe_routes
            .lock()
            .expect("probe routes lock");
        current_dispatch(current.as_ref(), &self.parent)
            && routes.get(&execution).is_some_and(|route| {
                route.epoch == epoch
                    && !route.send.is_closed()
                    && route
                        .registration
                        .upgrade()
                        .zip(actors.get(&execution))
                        .is_some_and(|(own, actor)| own.same_channel(actor) && !actor.is_closed())
            })
            && shared
                .infos
                .lock()
                .expect("infos lock")
                .get(&execution)
                .is_some_and(|info| {
                    info.attached
                        && !info.retired
                        && !info.lost_journal
                        && info.cj_terminal_seq.is_none()
                        && info.conversation_id.to_string() == self.conversation
                        && info.generation == self.command().execution_generation
                        && info.attachment_epoch == epoch
                        && info.sj_journal_id == Some(journal)
                        && !matches!(info.state.as_str(), "stopped" | "failed" | "owner_lost")
                })
    }

    fn observe(
        &self,
        shared: &Shared,
        slot: &mut Option<crate::store::WorkerStore>,
        issuance: Box<NativeInputIssuance>,
    ) -> Result<NativeInputObservation, crate::session::WorkerError> {
        use NativeInputObservation::Unknown;
        if !self.current(shared) {
            return Ok(Unknown);
        }
        let result = open(slot)?.observe_retired_input(
            self.command(),
            self.journal,
            self.parent.admission,
            issuance,
            self.reservation,
        )?;
        Ok(if self.current(shared) {
            result
        } else {
            Unknown
        })
    }

    // За время IPC могли появиться ручная команда, передача или потеря журнала.
    pub(super) async fn recheck(
        self,
        shared: Arc<Shared>,
        issuance: Box<NativeInputIssuance>,
    ) -> Option<(Self, NativeInputObservation)> {
        shared
            .store
            .clone()
            .call(move |slot| {
                let result = self.observe(&shared, slot, issuance)?;
                Ok((self, result))
            })
            .await
            .ok()
    }
}

pub(super) async fn retire(
    shared: Arc<Shared>,
    witness: NativeInputWitness,
    wrapper: Arc<GoNativeInputDelivery>,
) -> Option<(Retired, NativeInputObservation)> {
    if !valid_control_delivery(&wrapper) {
        return None;
    }
    let command = wrapper.command.as_ref().expect("validated command");
    let execution = Uuid::parse_str(&command.execution_id).expect("validated execution");
    let Some(Kind::GoNativeInput(operation)) = &command.kind else {
        return None;
    };
    let conversation = operation
        .input
        .as_ref()
        .expect("validated input")
        .conversation_id
        .clone();
    let fingerprint = digest(command);
    let store = shared.store.clone();
    store
        .call(move |slot| {
            // Отзыв выполняется и для уже закрытого хранилища. На чтение
            // диска не переносим ни блокировку маршрута, ни дочерний допуск.
            let (journal, issuance, reservation, parent, epoch, complete) = {
                let routes = shared
                    .native_probe_routes
                    .lock()
                    .expect("probe routes lock");
                let Some(route) = routes.get(&execution) else {
                    return Ok(None);
                };
                let mut available = route.ready.lock().expect("offer lock");
                let Some(ready) = available.as_ref() else {
                    return Ok(None);
                };
                if !witness.0.ptr_eq(&Arc::downgrade(&ready.trace.identity))
                    || wrapper.correlation.as_ref() != Some(&ready.original.request)
                    || wrapper.offer_id != ready.id
                    || ready.fingerprint.as_ref() != Some(&fingerprint)
                {
                    return Ok(None);
                }
                let mut ready = available.take().expect("matched offer");
                let trace = &mut ready.trace;
                let Some(journal) = trace.journal.filter(|id| !id.is_nil()) else {
                    return Ok(None);
                };
                let Some(issuance) = trace.issuance.take() else {
                    return Ok(None);
                };
                let reservation = if trace.writing || !ready.dispatch.is_live() {
                    InputReservation::Uncertain
                } else {
                    trace.reservation
                };
                (
                    journal,
                    issuance,
                    reservation,
                    ready.original.dispatch.clone(),
                    route.epoch,
                    trace.complete,
                )
            };

            let retired = Retired {
                wrapper,
                execution,
                conversation,
                journal,
                epoch,
                parent,
                reservation,
                complete,
            };
            let result = retired.observe(&shared, slot, issuance)?;
            Ok(Some((retired, result)))
        })
        .await
        .ok()
        .flatten()
}
