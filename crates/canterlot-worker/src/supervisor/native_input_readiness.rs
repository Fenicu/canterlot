#[cfg(feature = "test-seams")]
#[path = "native_input_reconcile.rs"]
mod reconcile;
#[cfg(feature = "test-seams")]
pub(super) use reconcile::InputAudit;

use std::{
    future::{Future, pending},
    pin::Pin,
};

use super::native_go::fingerprint;
use super::{
    CommittedInput, Input, InputState, Lifecycle, LocalFile, NativeAttachments, Supervisor,
    SupervisorError, Transmission, TransmissionBinding, Uuid, input_settings, input_text,
    input_with_fork_workdir_note, up,
};
use canterlot_proto::{
    go_native_execution::valid_native_input_switch,
    go_native_input_readiness::{
        CAPABILITY_GO_NATIVE_INPUT_READY_V1, valid_ipc_delivery, valid_probe, valid_reply,
    },
    release::ReleaseGates,
    worker::{
        ipc::{DeliverAck, GoNativeInputDelivery},
        v1::{
            GoNativeExecutionBinding, GoNativeInputProbe, GoNativeInputReadinessReply,
            GoNativeInputReadinessStatus as Status, command::Kind,
        },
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
    #[cfg(feature = "test-seams")]
    last_intent: Option<InputIntent>,
    #[cfg(feature = "test-seams")]
    negotiated: Option<std::sync::Arc<[String]>>,
    preparation: Option<Preparation>,
    #[cfg(test)]
    pub(super) before_verification: Option<tokio::sync::oneshot::Receiver<()>>,
}

struct Offer {
    attachment: u64,
    epoch: u64,
    correlation: GoNativeInputProbe,
    id: String,
    adapter_epoch: u64,
    #[cfg(feature = "test-seams")]
    journal: Uuid,
    #[cfg(feature = "test-seams")]
    through: u64,
    #[cfg(feature = "test-seams")]
    binding: GoNativeExecutionBinding,
    #[cfg(feature = "test-seams")]
    reconcile: bool,
}

struct Preparation {
    offer: Offer,
    digest: [u8; 32],
    effective: GoNativeExecutionBinding,
    #[cfg(feature = "test-seams")]
    conflict: bool,
    verification: Pin<Box<dyn Future<Output = PreparationResult> + Send>>,
}

type PreparationResult = Result<NativeInput, &'static str>;

// За время разбора приоритетных сообщений могла начаться другая проверка.
// Даже ошибка относится только к исходному предложению.
pub(super) struct PreparedInput {
    offer_id: String,
    pub(super) result: PreparationResult,
}

pub(super) struct NativeInput {
    transmission: Transmission,
    direct_owner_input: bool,
    attachments: NativeAttachments,
    binding: GoNativeExecutionBinding,
}

pub(super) async fn native_input_prepared(state: &mut InputReadiness) -> PreparedInput {
    match &mut state.preparation {
        Some(preparation) => PreparedInput {
            result: preparation.verification.as_mut().await,
            offer_id: preparation.offer.id.clone(),
        },
        None => pending().await,
    }
}

impl InputReadiness {
    pub(super) fn attach(&mut self, attachment: Option<u64>) {
        self.retire();
        self.attachment = attachment;
        #[cfg(feature = "test-seams")]
        {
            self.negotiated = None;
            self.last_intent = None;
        }
    }

    pub(super) fn retire(&mut self) {
        self.epoch += 1;
        self.offer = None;
        // На согласованной связи больше не ждём проверку прошлого
        // предложения. Поздний результат всё равно проверит свой UUID.
        #[cfg(feature = "test-seams")]
        if self.negotiated.is_some() {
            self.preparation = None;
        }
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

    fn native_input_adapter_epoch(&self) -> Option<u64> {
        self.adapter.as_ref()?.native_input_ready_epoch()
    }

    fn live_native_input_adapter(&self) -> bool {
        self.started.as_ref().is_some_and(|started| {
            crate::containment::stat(started.pid).is_ok_and(|process| {
                !process.zombie && process.member.start_ticks == started.start_ticks
            })
        })
    }

    pub(super) fn retire_ineligible_input_offer(&mut self) {
        let current = self.input_readiness.offer.as_ref().or_else(|| {
            self.input_readiness
                .preparation
                .as_ref()
                .map(|preparation| &preparation.offer)
        });
        if let Some(offer) = current
            && offer.epoch == self.input_readiness.epoch
            && (!self.readiness_attachment(offer.attachment)
                || !self.eligible_native_input()
                || self.native_input_adapter_epoch() != Some(offer.adapter_epoch))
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
            || self
                .inputs
                .keys()
                .any(|(id, attempt)| *id == command && *attempt >= probe.dispatch_attempt)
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
        let adapter_epoch = self.native_input_adapter_epoch();
        let status = if !scoped || self.obsolete_input_probe(&probe) {
            Status::ProbeStale
        } else if adapter_epoch.is_some()
            && self.input_readiness.preparation.is_none()
            && self.eligible_native_input()
            && self.live_native_input_adapter()
        {
            Status::ProbeReady
        } else {
            Status::ProbeBusy
        };
        let mut reply = GoNativeInputReadinessReply {
            go_native_input_reconcile_v1: None,
            correlation: Some(probe.clone()),
            status: status as i32,
            offer_id: String::new(),
        };
        if let (Status::ProbeReady, Some(adapter_epoch)) = (status, adapter_epoch) {
            reply.offer_id = Uuid::new_v4().to_string();
            #[cfg(feature = "test-seams")]
            if self.input_readiness.negotiated.is_some() {
                reply.go_native_input_reconcile_v1 = Some(true);
            }
            if !valid_reply(&reply) {
                return;
            }
            self.input_readiness.offer = Some(Offer {
                attachment: id,
                epoch: self.input_readiness.epoch,
                correlation: probe,
                id: reply.offer_id.clone(),
                adapter_epoch,
                #[cfg(feature = "test-seams")]
                journal: self.sj.journal_id(),
                #[cfg(feature = "test-seams")]
                through: self.sj.last_seq(),
                #[cfg(feature = "test-seams")]
                binding: self.native_go.effective.clone().expect("eligible binding"),
                #[cfg(feature = "test-seams")]
                reconcile: reply.go_native_input_reconcile_v1 == Some(true),
            });
        }
        // Между проверкой прикрепления и отправкой нет точки ожидания.
        self.send(up::Msg::GoNativeInputReadinessReply(reply));
    }

    fn take_native_input_offer(
        &mut self,
        id: u64,
        correlation: &GoNativeInputProbe,
        offer_id: &str,
    ) -> Option<Offer> {
        self.retire_ineligible_input_offer();
        let exact = self.input_readiness.offer.as_ref().is_some_and(|offer| {
            offer.attachment == id
                && offer.epoch == self.input_readiness.epoch
                && &offer.correlation == correlation
                && offer.id == offer_id
        });
        if !exact {
            return None;
        }
        let offer = self.input_readiness.offer.take()?;
        (!self.obsolete_input_probe(correlation) && self.live_native_input_adapter())
            .then_some(offer)
    }

    #[cfg(test)]
    pub(super) fn consume_native_input_offer(
        &mut self,
        id: u64,
        correlation: &GoNativeInputProbe,
        offer_id: &str,
    ) -> bool {
        self.take_native_input_offer(id, correlation, offer_id)
            .is_some()
    }

    fn reply_stale_delivery(&mut self, correlation: GoNativeInputProbe, offer_id: String) {
        self.send(up::Msg::GoNativeInputReadinessReply(
            GoNativeInputReadinessReply {
                go_native_input_reconcile_v1: None,
                correlation: Some(correlation),
                status: Status::DeliveryStale as i32,
                offer_id,
            },
        ));
    }

    pub(super) fn send_native_input_ack(&mut self, key: (Uuid, u32), result: &str) {
        self.send(up::Msg::DeliverAck(DeliverAck {
            command_id: key.0.to_string(),
            dispatch_attempt: key.1,
            result: result.into(),
        }));
    }

    pub(super) fn on_native_input_delivery(&mut self, id: u64, wrapper: GoNativeInputDelivery) {
        if !self.readiness_attachment(id) || !valid_ipc_delivery(&wrapper) {
            return;
        }
        let correlation = wrapper.correlation.unwrap();
        let frame = wrapper.delivery.unwrap();
        let deliver = frame.deliver.as_ref().unwrap();
        let command = deliver.command.as_ref().unwrap();
        let Some(Kind::GoNativeInput(operation)) = &command.kind else {
            return;
        };
        let input = operation.input.as_ref().unwrap();
        if correlation.execution_id != self.spec.execution_id.to_string()
            || correlation.execution_generation != self.spec.generation
            || input.conversation_id != self.spec.conversation_id.to_string()
        {
            self.reply_stale_delivery(correlation, wrapper.offer_id);
            return;
        }
        let key = (
            Uuid::parse_str(&correlation.command_id).unwrap(),
            correlation.dispatch_attempt,
        );
        let digest = fingerprint(&frame);
        if let Some(previous) = self.native_go.frames.get(&key.0) {
            self.send_native_input_ack(
                key,
                if *previous == digest {
                    "duplicate"
                } else {
                    "invalid"
                },
            );
            return;
        }
        if let Some(preparation) = &mut self.input_readiness.preparation
            && preparation.offer.attachment == id
            && preparation.offer.epoch == self.input_readiness.epoch
            && preparation.offer.correlation == correlation
            && preparation.offer.id == wrapper.offer_id
        {
            // Пока первая проверка идёт, повтор ждёт её исхода.
            if preparation.digest != digest {
                #[cfg(feature = "test-seams")]
                {
                    preparation.conflict = true;
                }
                self.send_native_input_ack(key, "invalid");
            }
            return;
        }
        let Some(offer) = self.take_native_input_offer(id, &correlation, &wrapper.offer_id) else {
            self.reply_stale_delivery(correlation, wrapper.offer_id);
            return;
        };
        let (Some(effective), Some(config), Some(text), Ok(settings)) = (
            self.native_go.effective.clone(),
            self.native_go.config.clone(),
            input_text(command),
            input_settings(command),
        ) else {
            self.reply_stale_delivery(offer.correlation, offer.id);
            return;
        };
        let binding = frame.binding.clone().unwrap();
        let settings_model = settings.as_ref().and_then(|change| change.model.as_deref());
        if !valid_native_input_switch(&effective, &binding, settings_model) {
            self.reply_stale_delivery(offer.correlation, offer.id);
            return;
        }
        #[cfg(feature = "test-seams")]
        let offer = {
            let mut offer = offer;
            // После разбора оставляем только признак допустимости и отпечаток
            // полного кадра. Текст команды для сверки больше не нужен.
            offer.reconcile &= offer.binding == effective
                && canterlot_proto::go_native_execution::valid_native_fixed_operation(
                    &effective, &binding,
                )
                && fixed_input(input, &binding)
                && deliver.files.is_empty();
            offer
        };
        let attachments = NativeAttachments::new(&self.exec_dir, &input.content);
        let direct_owner_input = input.direct_owner_input;
        let files = frame
            .deliver
            .unwrap()
            .files
            .into_iter()
            .map(|file| LocalFile {
                path: file.path.into(),
                name: file.name,
                mime: file.mime,
                size: file.size,
                image: file.image,
            })
            .collect();
        let transmission = Transmission {
            command_id: key.0,
            attempt: key.1,
            text,
            files,
            settings,
        };
        #[cfg(test)]
        let before_verification = self.input_readiness.before_verification.take();
        #[cfg(all(feature = "test-seams", feature = "fault-injection"))]
        let barrier = offer.reconcile.then(|| {
            (
                config.data_dir.join(format!("verify-{}", key.0)),
                offer.id.clone(),
                offer.through,
            )
        });
        self.input_readiness.preparation = Some(Preparation {
            offer,
            digest,
            effective,
            #[cfg(feature = "test-seams")]
            conflict: false,
            verification: Box::pin(async move {
                #[cfg(test)]
                if let Some(gate) = before_verification {
                    gate.await.map_err(|_| "test_verification_cancelled")?;
                }
                #[cfg(all(feature = "test-seams", feature = "fault-injection"))]
                if let Some((path, id, through)) = barrier {
                    hold_verification(&path, &id, through)
                        .await
                        .map_err(|_| "test_verification_cancelled")?;
                }
                attachments.verify(&transmission.files).await?;
                Self::recheck_native_binding(config, &binding).await?;
                Ok(NativeInput {
                    transmission,
                    direct_owner_input,
                    attachments,
                    binding,
                })
            }),
        });
    }

    pub(super) async fn on_native_input_prepared(
        &mut self,
        prepared: PreparedInput,
    ) -> Result<(), SupervisorError> {
        let Some(Preparation {
            offer,
            digest,
            effective,
            ..
        }) = self
            .input_readiness
            .preparation
            .take_if(|p| p.offer.id == prepared.offer_id)
        else {
            return Ok(());
        };
        if offer.epoch != self.input_readiness.epoch
            || !self.readiness_attachment(offer.attachment)
            || self.native_input_adapter_epoch() != Some(offer.adapter_epoch)
        {
            return Ok(());
        }
        let Ok(mut input) = prepared.result else {
            self.reply_stale_delivery(offer.correlation, offer.id);
            return Ok(());
        };
        if !self.eligible_native_input()
            || !self.live_native_input_adapter()
            || self.obsolete_input_probe(&offer.correlation)
            || self.native_go.effective.as_ref() != Some(&effective)
        {
            self.reply_stale_delivery(offer.correlation, offer.id);
            return Ok(());
        }
        let transformed = self.fork_workdir_note;
        if transformed {
            input.transmission.text =
                input_with_fork_workdir_note(self.workdir.as_deref(), &input.transmission.text);
        }
        if self
            .adapter
            .as_ref()
            .is_none_or(|adapter| adapter.validate_transmission(&input.transmission).is_err())
        {
            self.reply_stale_delivery(offer.correlation, offer.id);
            return Ok(());
        }
        let key = (input.transmission.command_id, input.transmission.attempt);
        let switching = input.binding != effective;
        let late_facts = self.late_fork.as_ref().map(|_| {
            super::super::evidence::TransmittedFacts::capture(
                &input.transmission.text,
                !input.transmission.files.is_empty(),
                input.transmission.settings.is_some(),
                transformed,
            )
        });

        // После проверки не уступаем циклу до записи намерения. До неё ни
        // таблица принятых команд, ни рецепт форка, ни адаптер не меняются.
        self.journal_input_intent(key)?;
        #[cfg(feature = "test-seams")]
        {
            self.input_readiness.last_intent = Some(InputIntent {
                offer,
                digest,
                seq: self.sj.last_seq(),
            });
        }
        self.native_go.frames.insert(key.0, digest);
        self.inputs.insert(
            key,
            Input {
                state: InputState::Transmitting,
                text: String::new(),
                accepted: false,
                files: Vec::new(),
                settings: None,
                merge_branches: Vec::new(),
                direct_owner_input: input.direct_owner_input,
                native_binding: Some(input.binding.clone()),
                native_steer: false,
                go_binding: None,
            },
        );
        self.transmitted.insert(key.0);
        self.suggestion_turn = None;
        self.turn_started = Some(tokio::time::Instant::now());
        self.fork_workdir_note = false;
        self.transmit_committed_input(CommittedInput {
            transmission: input.transmission,
            direct_owner_input: input.direct_owner_input,
            merge_branches: Vec::new(),
            late_facts,
            binding: TransmissionBinding::Native {
                proposed: Box::new(input.binding),
                switching,
                attachments: input.attachments,
            },
        })
        .await
    }
}

// Внешний стенд принимает сигнал от самого процесса сопровождения.
// Сокет живёт внутри будущего проверки: отзыв подготовки закрывает его
// без отдельного сообщения и не мешает чтению управления.
#[cfg(all(feature = "test-seams", feature = "fault-injection"))]
async fn hold_verification(
    path: &std::path::Path,
    offer: &str,
    through: u64,
) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut gate = match tokio::net::UnixStream::connect(path).await {
        Ok(stream) => stream,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    gate.write_all(Uuid::parse_str(offer).expect("issued offer").as_bytes())
        .await?;
    gate.write_u64(through).await?;
    if gate.read_u8().await? != 1 {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

// Помним только последнее намерение. Для более ранних предложений
// отсутствие этой записи не доказывает, что передачи не было.
#[cfg(feature = "test-seams")]
struct InputIntent {
    offer: Offer,
    digest: [u8; 32],
    seq: u64,
}

#[cfg(feature = "test-seams")]
fn fixed_input(
    input: &canterlot_proto::worker::v1::DeliverInput,
    binding: &GoNativeExecutionBinding,
) -> bool {
    use canterlot_proto::worker::v1::{GoPricing, content_block};
    binding.pricing == GoPricing::Paid as i32
        && input.settings.is_none()
        && !input.direct_owner_input
        && input.merge_branches.is_empty()
        && input
            .content
            .iter()
            .all(|block| matches!(block.block, Some(content_block::Block::Text(_))))
}

#[cfg(feature = "test-seams")]
enum Decision {
    Intent(u64),
    Retired {
        offered_at: u64,
        observed_frame: Option<[u8; 32]>,
    },
}

#[cfg(feature = "test-seams")]
impl Supervisor {
    // Общая точка решения для локальной проверки и IPC. До отзыва нет
    // ожидания, и только действующее предложение может дать отрицание.
    fn decide_input(
        &mut self,
        attachment: u64,
        digest: &[u8],
        matches: impl Fn(&Offer) -> bool,
    ) -> Option<Decision> {
        if !self.readiness_attachment(attachment) {
            return None;
        }
        let exact = |offer: &Offer| {
            offer.attachment == attachment
                && offer.journal == self.sj.journal_id()
                && matches(offer)
        };
        let state = &self.input_readiness;
        if let Some(intent) = &state.last_intent
            && exact(&intent.offer)
            && intent.digest.as_slice() == digest
            && intent.seq > intent.offer.through
            && i64::try_from(intent.seq).is_ok()
        {
            return Some(Decision::Intent(intent.seq));
        }

        let (offer, observed_frame) = match (&state.offer, &state.preparation) {
            (Some(offer), None) => (offer, None),
            (None, Some(p))
                if !p.conflict
                    && p.digest.as_slice() == digest
                    && p.effective == p.offer.binding =>
            {
                (&p.offer, Some(p.digest))
            }
            _ => return None,
        };
        if !exact(offer)
            || offer.epoch != state.epoch
            || self.native_input_adapter_epoch() != Some(offer.adapter_epoch)
            || self.native_go.effective.as_ref() != Some(&offer.binding)
            || self.obsolete_input_probe(&offer.correlation)
            || !self.eligible_native_input()
            || !self.live_native_input_adapter()
            || self.ship_stalled
        {
            return None;
        }
        let offered_at = offer.through;
        self.input_readiness.retire();
        self.input_readiness.preparation = None;
        Some(Decision::Retired {
            offered_at,
            observed_frame,
        })
    }
}

#[cfg(all(test, feature = "test-seams"))]
#[derive(PartialEq, Eq)]
pub(super) enum InputDecision {
    Unknown,
    Intent {
        journal: Uuid,
        seq: u64,
    },
    Prevented {
        journal: Uuid,
        through: u64,
        observed_frame: Option<[u8; 32]>,
    },
}

#[cfg(all(test, feature = "test-seams"))]
impl std::fmt::Debug for InputDecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unknown => "Unknown",
            Self::Intent { .. } => "Intent",
            Self::Prevented { .. } => "Prevented",
        })
    }
}

#[cfg(all(test, feature = "test-seams"))]
impl Supervisor {
    pub(super) fn reconcile_native_input(
        &mut self,
        attachment: u64,
        journal: Uuid,
        wrapper: &GoNativeInputDelivery,
    ) -> InputDecision {
        use InputDecision::{Intent, Prevented, Unknown};
        if journal.is_nil() || !valid_ipc_delivery(wrapper) {
            return Unknown;
        }
        let probe = wrapper.correlation.as_ref().expect("validated probe");
        let frame = wrapper.delivery.as_ref().expect("validated frame");
        let binding = frame.binding.as_ref().expect("validated binding");
        let command = frame
            .deliver
            .as_ref()
            .and_then(|d| d.command.as_ref())
            .expect("validated command");
        let Some(Kind::GoNativeInput(operation)) = &command.kind else {
            return Unknown;
        };
        let input = operation.input.as_ref().expect("validated input");
        if input.conversation_id != self.spec.conversation_id.to_string()
            || !fixed_input(input, binding)
        {
            return Unknown;
        }
        match self.decide_input(attachment, &fingerprint(frame), |offer| {
            offer.journal == journal
                && offer.id == wrapper.offer_id
                && offer.correlation == *probe
                && &offer.binding == binding
        }) {
            Some(Decision::Intent(seq)) => Intent { journal, seq },
            Some(Decision::Retired {
                offered_at,
                observed_frame,
            }) => {
                let Some(through) = self
                    .sj
                    .input_cut(
                        &self.exec_dir,
                        self.spec.execution_id,
                        self.spec.generation,
                        offered_at,
                    )
                    .and_then(|cut| cut.verify())
                else {
                    return Unknown;
                };
                Prevented {
                    journal,
                    through,
                    observed_frame,
                }
            }
            None => Unknown,
        }
    }
}
