use super::*;
use crate::{exec::ExecutionManager, store::NativeInputObservation};
use canterlot_proto::worker::v1::{GoPricing, content_block};

/// Локальная идентичность конкретной выдачи. UUID из Hello может повториться.
/// Свидетель не содержит текста и не восстанавливается из запроса сверки.
#[doc(hidden)]
#[derive(Clone)]
pub struct NativeInputWitness(NativeDispatch);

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
        ready.fingerprint.as_ref()?;
        Some(NativeInputWitness(ready.dispatch.clone()))
    }

    /// Отзывает одну уже наблюдавшуюся доставку. Проверка журнала и отзыв
    /// упорядочены той же очередью, что запись inbox и резервирование IPC.
    #[doc(hidden)]
    pub async fn reconcile_native_input(
        &self,
        witness: NativeInputWitness,
        wrapper: GoNativeInputDelivery,
    ) -> NativeInputObservation {
        use NativeInputObservation::*;
        if !valid_control_delivery(&wrapper) {
            return Unknown;
        }
        let command = wrapper.command.expect("validated command");
        let Some(Kind::GoNativeInput(operation)) = &command.kind else {
            return Unknown;
        };
        let input = operation.input.as_ref().expect("validated input");
        if operation
            .binding
            .as_ref()
            .is_none_or(|b| b.pricing != GoPricing::Paid as i32)
            || input.settings.is_some()
            || !input.merge_branches.is_empty()
            || !input
                .content
                .iter()
                .all(|block| matches!(block.block, Some(content_block::Block::Text(_))))
        {
            return Unknown;
        }
        let execution = Uuid::parse_str(&command.execution_id).expect("validated execution");
        let fingerprint = super::super::sha256(&command.encode_to_vec());
        let shared = self.shared.clone();
        self.shared
            .store
            .call(move |slot| {
                let store = open(slot)?;
                // Под блокировкой входа нельзя ждать диск. Сначала убираем ровно
                // старое предложение и гасим все копии его допуска. Новая выдача
                // не пройдёт через хранилище до конца этого задания.
                let (journal, observed_handoff) = {
                    let routes = shared
                        .native_probe_routes
                        .lock()
                        .expect("probe routes lock");
                    let Some(route) = routes.get(&execution) else {
                        return Ok(Unknown);
                    };
                    let mut available = route.ready.lock().expect("offer lock");
                    let Some(ready) = available.as_ref() else {
                        return Ok(Unknown);
                    };
                    if !ready.dispatch.same_link(&witness.0)
                        || wrapper.correlation.as_ref() != Some(&ready.original.request)
                        || wrapper.offer_id != ready.id
                        || ready.fingerprint.as_ref() != Some(&fingerprint)
                    {
                        return Ok(Unknown);
                    }
                    let observation = (ready.journal, ready.observed_handoff);
                    available.take();
                    observation
                };
                let Some(journal) = journal.filter(|id| !id.is_nil()) else {
                    return Ok(Unknown);
                };
                if observed_handoff {
                    return Ok(RequiresSupervisor);
                }
                if shared.machine_shutdown.load(Ordering::SeqCst) {
                    return Ok(Unknown);
                }
                Ok(store.observe_retired_input(&command, journal, witness.0.admission)?)
            })
            .await
            .unwrap_or(Unknown)
    }
}
