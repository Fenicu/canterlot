use super::{InputState, Lifecycle, Supervisor, Uuid, up};
use canterlot_proto::{
    go_native_input_readiness::{CAPABILITY_GO_NATIVE_INPUT_READY_V1, valid_probe, valid_reply},
    release::ReleaseGates,
    worker::v1::{
        GoNativeInputProbe, GoNativeInputReadinessReply, GoNativeInputReadinessStatus as Status,
    },
};

pub(super) fn advertised_capability(release: ReleaseGates) -> Option<&'static str> {
    (cfg!(feature = "test-seams")
        && release != ReleaseGates::RELEASE
        && release.go_native_execution())
    .then_some(CAPABILITY_GO_NATIVE_INPUT_READY_V1)
}

#[derive(Default)]
pub(super) struct InputReadiness {
    attachment: Option<u64>,
    epoch: u64,
    offer: Option<Offer>,
    recovering: bool,
}

struct Offer {
    attachment: u64,
    epoch: u64,
    correlation: GoNativeInputProbe,
    id: String,
}

impl InputReadiness {
    pub(super) fn attach(&mut self, attachment: Option<u64>) {
        self.retire();
        self.attachment = attachment;
    }

    pub(super) fn retire(&mut self) {
        self.epoch += 1;
        self.offer = None;
    }

    pub(super) fn set_recovering(&mut self, recovering: bool) {
        self.recovering = recovering;
        self.retire();
    }

    pub(super) fn confirm_recovery(&mut self) {
        self.recovering = false;
    }
}

impl Supervisor {
    fn readiness_attachment(&self, id: u64) -> bool {
        advertised_capability(self.release).is_some()
            && self.input_readiness.attachment == Some(id)
            && self.attached == Some(id)
            && self
                .conns
                .get(&id)
                .is_some_and(|conn| conn.attached && !conn.tx.is_closed())
    }

    fn eligible_native_input(&self) -> bool {
        self.native_go.selected
            && self.native_go.config.is_some()
            && self.native_go.effective.is_some()
            && self.native_go.switching.is_none()
            && matches!(self.lifecycle, Lifecycle::Running)
            && self.adapter.is_some()
            && !self.adapter_exited
            && self.closing.is_none()
            && self.terminate.is_none()
            && !self.input_readiness.recovering
            && self.ready
            && self
                .last_phase
                .as_ref()
                .is_none_or(|phase| phase.phase == "awaiting_input")
            && self.active_turn.is_none()
            && self.adopted_turn.is_none()
            && !self.aborting_turn
            && self.pending_interrupts.is_empty()
            && self.pending_steers.is_empty()
            && self.pending_compaction.is_none()
            && self.compaction_episode.is_none()
            && self.pending_catalog.is_none()
            && self.agent_calls.is_empty()
            && self.unconfirmed_cleanups.is_empty()
            && self.queue.is_empty()
            && !self
                .inputs
                .values()
                .any(|input| matches!(input.state, InputState::Queued | InputState::Transmitting))
            && !self.sj.has_open_requests()
            && !self.sj.backlog_full()
            && self.storage_retry.is_none()
            && !self.faults.gate_held(&self.exec_dir)
    }

    fn live_native_input_adapter(&self) -> bool {
        self.started.as_ref().is_some_and(|started| {
            crate::containment::stat(started.pid).is_ok_and(|process| {
                !process.zombie && process.member.start_ticks == started.start_ticks
            })
        })
    }

    pub(super) fn retire_ineligible_input_offer(&mut self) {
        if let Some(offer) = &self.input_readiness.offer
            && (!self.readiness_attachment(offer.attachment) || !self.eligible_native_input())
        {
            self.input_readiness.retire();
        }
    }

    fn obsolete_input_probe(&self, probe: &GoNativeInputProbe) -> bool {
        let Ok(command) = Uuid::parse_str(&probe.command_id) else {
            return true;
        };
        self.native_go.has_frame(command)
            || self.transmitted.contains(&command)
            || self.inputs.contains_key(&(command, probe.dispatch_attempt))
            || self
                .cancel_marks
                .get(&command)
                .is_some_and(|from| probe.dispatch_attempt >= *from)
    }

    pub(super) fn on_native_input_probe(&mut self, id: u64, probe: GoNativeInputProbe) {
        if !self.readiness_attachment(id) || !valid_probe(&probe) {
            return;
        }
        let scoped = probe.execution_id == self.spec.execution_id.to_string()
            && probe.execution_generation == self.spec.generation;
        if scoped {
            // Даже повтор того же запроса получает другое предложение.
            self.input_readiness.retire();
        }
        let status = if !scoped || self.obsolete_input_probe(&probe) {
            Status::ProbeStale
        } else if self.eligible_native_input() && self.live_native_input_adapter() {
            Status::ProbeReady
        } else {
            Status::ProbeBusy
        };
        let mut reply = GoNativeInputReadinessReply {
            correlation: Some(probe.clone()),
            status: status as i32,
            offer_id: String::new(),
        };
        if status == Status::ProbeReady {
            reply.offer_id = Uuid::new_v4().to_string();
            if !valid_reply(&reply) {
                return;
            }
            self.input_readiness.offer = Some(Offer {
                attachment: id,
                epoch: self.input_readiness.epoch,
                correlation: probe,
                id: reply.offer_id.clone(),
            });
        }
        // Между проверкой прикрепления и отправкой нет точки ожидания.
        self.send(up::Msg::GoNativeInputReadinessReply(reply));
    }

    /// Проверка и погашение выполняются в цикле супервизора одним шагом.
    /// Приём доставки ещё не подключён к этой операции.
    #[allow(dead_code)]
    pub(super) fn consume_native_input_offer(
        &mut self,
        id: u64,
        correlation: &GoNativeInputProbe,
        offer_id: &str,
    ) -> bool {
        self.retire_ineligible_input_offer();
        let exact = self.input_readiness.offer.as_ref().is_some_and(|offer| {
            offer.attachment == id
                && offer.epoch == self.input_readiness.epoch
                && &offer.correlation == correlation
                && offer.id == offer_id
        });
        if !exact {
            return false;
        }
        self.input_readiness.retire();
        !self.obsolete_input_probe(correlation) && self.live_native_input_adapter()
    }
}
