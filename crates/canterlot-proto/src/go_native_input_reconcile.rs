//! Сверка ровно одной выдачи. Проверка формы и корреляции не доказывает
//! непрерывность связи, отсутствие других передач или применение журналов.

use prost::Message;
use sha2::{Digest, Sha256};

use crate::{
    go_declarations::canonical_uuid,
    go_native_execution::{
        CAPABILITY_GO_NATIVE_EXECUTION_V1, valid_binding, valid_native_fixed_operation,
    },
    go_native_input_readiness::{
        CAPABILITY_GO_NATIVE_INPUT_READY_V1, control_frame_fits, input_readiness_capability,
        ipc_frame_fits, valid_ipc_delivery, valid_reply,
    },
    release::ReleaseGates,
    worker::{
        ipc,
        v1::{
            GoNativeExecutionBinding, GoNativeInputDisposition as Disposition,
            GoNativeInputObservation, GoNativeInputReadinessReply, GoNativeInputReadinessStatus,
            GoNativeInputReceipt as Receipt, GoNativeInputReconcileReply,
            GoNativeInputReconcileRequest, GoNativeInputSjEvidence, GoPricing, JournalCursor,
            command, content_block,
        },
    },
};

pub const CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1: &str = "go_native_input_reconcile_v1";

/// Снимок согласования на одной паре связей. От Attach нужен только
/// необязательный признак, секрет прикрепления здесь не хранится.
#[derive(Clone, Copy)]
pub struct Negotiation<'a> {
    pub offered: &'a [String],
    pub accepted: &'a [String],
    pub attach: Option<bool>,
    pub attached: &'a [String],
}

impl Negotiation<'_> {
    pub fn supported(self, release: ReleaseGates) -> bool {
        let offered = |name: &str| self.offered.iter().any(|item| item == name);
        release.go_native_input_reconcile()
            && self.attach == Some(true)
            && input_readiness_capability(
                release,
                offered(CAPABILITY_GO_NATIVE_EXECUTION_V1),
                offered(CAPABILITY_GO_NATIVE_INPUT_READY_V1),
                self.accepted,
                self.attached,
            )
            && [self.offered, self.accepted, self.attached]
                .iter()
                .all(|list| {
                    list.iter()
                        .any(|item| item == CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1)
                })
    }
}

/// Доверенные данные исходной выдачи. Воркер и хаб могут построить точный
/// конверт IPC из сохранённой команды без чтения файлов.
#[derive(Clone, Copy)]
pub struct Original<'a, S = &'a JournalCursor> {
    pub negotiation: Negotiation<'a>,
    pub ready: &'a GoNativeInputReadinessReply,
    pub issuance_id: &'a str,
    pub effective: &'a GoNativeExecutionBinding,
    pub delivery: &'a ipc::GoNativeInputDelivery,
    pub cj: &'a JournalCursor,
    pub sj: S,
}

/// Локальный эталон. Не содержит команду, не регистрирует запрос и не
/// предоставляет права отправки. Однократность UUID проверяет вызывающий.
pub struct Observation {
    key: GoNativeInputObservation,
    cj: JournalCursor,
    sj_minimum: u64,
    command: [u8; 32],
    binding: [u8; 32],
    delivery: [u8; 32],
}

fn digest(message: &impl Message) -> [u8; 32] {
    Sha256::digest(message.encode_to_vec()).into()
}

fn valid_cursor(cursor: &JournalCursor) -> bool {
    canonical_uuid(&cursor.journal_id)
        && i64::try_from(cursor.last_seq).is_ok()
        && cursor.acked_seq_known_to_worker <= cursor.last_seq
        && (1..=cursor.acked_seq_known_to_worker.saturating_add(1))
            .contains(&cursor.first_stored_seq)
}

fn key(
    ready: &GoNativeInputReadinessReply,
    sj: &str,
    observation_id: &str,
) -> Option<GoNativeInputObservation> {
    if !valid_reply(ready)
        || ready.status != GoNativeInputReadinessStatus::ProbeReady as i32
        || ready.go_native_input_reconcile_v1 != Some(true)
        || !canonical_uuid(observation_id)
        || !canonical_uuid(sj)
    {
        return None;
    }
    let probe = ready.correlation.as_ref()?;
    let ids = [
        observation_id,
        &ready.offer_id,
        &probe.request_id,
        &probe.command_id,
        &probe.execution_id,
        sj,
    ];
    if ids.iter().enumerate().any(|(i, id)| ids[..i].contains(id)) {
        return None;
    }
    Some(GoNativeInputObservation {
        observation_id: observation_id.to_owned(),
        correlation: ready.correlation.clone(),
        offer_id: ready.offer_id.clone(),
        sj_journal_id: sj.to_owned(),
    })
}

fn fixed_frame<'a>(
    key: &GoNativeInputObservation,
    effective: &GoNativeExecutionBinding,
    delivery: &'a ipc::GoNativeInputDelivery,
) -> Option<(&'a ipc::GoNativeDeliver, &'a crate::worker::v1::Command)> {
    if delivery.offer_id != key.offer_id
        || delivery.correlation != key.correlation
        || !valid_ipc_delivery(delivery)
    {
        return None;
    }
    let frame = delivery.delivery.as_ref()?;
    let binding = frame.binding.as_ref()?;
    let inner = frame.deliver.as_ref()?;
    let command = inner.command.as_ref()?;
    let command::Kind::GoNativeInput(operation) = command.kind.as_ref()? else {
        return None;
    };
    let input = operation.input.as_ref()?;
    if !valid_native_fixed_operation(effective, binding)
        || binding.pricing != GoPricing::Paid as i32
        || !inner.files.is_empty()
        || input.settings.is_some()
        || !input.merge_branches.is_empty()
        || input.direct_owner_input
        || !input
            .content
            .iter()
            .all(|block| matches!(block.block, Some(content_block::Block::Text(_))))
    {
        return None;
    }

    Some((frame, command))
}

/// До получения кадра сопровождение может проверить лишь предложение и
/// привязку. Оно не знает команду и не подтверждает её отпечаток.
#[derive(Debug, PartialEq, Eq)]
pub enum IpcMatch {
    OfferOnly,
    ExactFrame,
}

/// Сохранённые данные того же непрерывного прикрепления. Для проверки
/// нужна исходная пара Attach и Attached, а не возможности новой связи.
pub struct SupervisorOffer<'a> {
    pub attach: Option<bool>,
    pub attached: &'a [String],
    pub ready: &'a GoNativeInputReadinessReply,
    pub sj_journal_id: &'a str,
    pub effective: &'a GoNativeExecutionBinding,
}

impl SupervisorOffer<'_> {
    pub fn check_request(
        &self,
        release: ReleaseGates,
        observation_id: &str,
        request: &ipc::GoNativeInputReconcileRequest,
        observed: Option<&ipc::GoNativeInputDelivery>,
    ) -> Option<IpcMatch> {
        let key = key(self.ready, self.sj_journal_id, observation_id)?;
        if !release.go_native_input_reconcile()
            || !release.go_native_execution()
            || self.attach != Some(true)
            || ![
                CAPABILITY_GO_NATIVE_EXECUTION_V1,
                CAPABILITY_GO_NATIVE_INPUT_READY_V1,
                CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1,
            ]
            .into_iter()
            .all(|name| self.attached.iter().any(|item| item == name))
            || request.observation.as_ref() != Some(&key)
            || !valid_binding(self.effective)
            || self.effective.pricing != GoPricing::Paid as i32
            || request.binding_sha256 != digest(self.effective)
            || request.delivery_sha256.len() != 32
            || request.delivery_sha256 == request.binding_sha256
            || !ipc_frame_fits(29, request)
        {
            return None;
        }
        let Some(observed) = observed else {
            return Some(IpcMatch::OfferOnly);
        };
        let (frame, _) = fixed_frame(&key, self.effective, observed)?;
        (request.delivery_sha256 == digest(frame)).then_some(IpcMatch::ExactFrame)
    }
}

impl Observation {
    pub fn new(
        release: ReleaseGates,
        original: Original<'_>,
        current: Negotiation<'_>,
        observation_id: &str,
    ) -> Option<Self> {
        let sj = original.sj;
        if !valid_cursor(sj) || sj.last_seq == 0 {
            return None;
        }
        Self::build(
            release,
            original,
            current,
            observation_id,
            &sj.journal_id,
            sj.last_seq,
        )
    }

    fn build<S>(
        release: ReleaseGates,
        original: Original<'_, S>,
        current: Negotiation<'_>,
        observation_id: &str,
        sj_id: &str,
        sj_minimum: u64,
    ) -> Option<Self> {
        let Original {
            negotiation,
            ready,
            issuance_id,
            effective,
            delivery,
            cj,
            sj: _,
        } = original;
        let key = key(ready, sj_id, observation_id)?;
        let probe = key.correlation.as_ref()?;
        if !negotiation.supported(release)
            || !current.supported(release)
            || issuance_id != ready.offer_id
            || !valid_cursor(cj)
            || [
                observation_id,
                issuance_id,
                &probe.request_id,
                &probe.command_id,
                &probe.execution_id,
                sj_id,
            ]
            .contains(&cj.journal_id.as_str())
        {
            return None;
        }
        let (frame, command) = fixed_frame(&key, effective, delivery)?;
        Some(Self {
            key,
            cj: cj.clone(),
            sj_minimum,
            command: digest(command),
            binding: digest(effective),
            delivery: digest(frame),
        })
    }

    pub fn matches_control_request(&self, request: &GoNativeInputReconcileRequest) -> bool {
        request.observation.as_ref() == Some(&self.key)
            && request.command_sha256 == self.command
            && control_frame_fits(33, request)
    }

    pub fn matches_ipc_request(&self, request: &ipc::GoNativeInputReconcileRequest) -> bool {
        request.observation.as_ref() == Some(&self.key)
            && request.binding_sha256 == self.binding
            && request.delivery_sha256 == self.delivery
            && ipc_frame_fits(29, request)
    }

    fn matches_sj(&self, status: Disposition, sj: Option<&GoNativeInputSjEvidence>) -> bool {
        let Some(sj) = sj else {
            return false;
        };
        if sj.journal_id != self.key.sj_journal_id {
            return false;
        }
        match (status, sj.through_seq, sj.frame_observed, sj.intent_seq) {
            (Disposition::Prevented, Some(seq), Some(_), None) => {
                self.sj_minimum <= seq && i64::try_from(seq).is_ok()
            }
            // Историческое намерение не утверждает непрерывность журнала.
            (Disposition::Intent, None, Some(true), Some(seq)) => {
                self.sj_minimum < seq && i64::try_from(seq).is_ok()
            }
            _ => false,
        }
    }

    /// Даже правильный Prevented без кадра относится только к предложению.
    /// При объединении нужен независимый срез воркера с ExactHandoff.
    pub fn ipc_reply(&self, reply: &ipc::GoNativeInputReconcileReply) -> Option<Disposition> {
        if reply.observation.as_ref() != Some(&self.key) || !ipc_frame_fits(14, reply) {
            return None;
        }
        let status = Disposition::try_from(reply.disposition).ok()?;
        match status {
            Disposition::Unknown if reply.sj.is_none() => Some(status),
            _ if self.matches_sj(status, reply.sj.as_ref()) => Some(status),
            _ => None,
        }
    }

    fn covers_cj(&self, cursor: Option<&JournalCursor>) -> bool {
        cursor.is_some_and(|cut| {
            valid_cursor(cut)
                && cut.journal_id == self.cj.journal_id
                && cut.last_seq >= self.cj.last_seq
                && cut.acked_seq_known_to_worker >= self.cj.acked_seq_known_to_worker
                && cut.first_stored_seq >= self.cj.first_stored_seq
        })
    }

    /// None означает ошибку протокола. Unknown также не является доказательством.
    pub fn control_reply(&self, reply: &GoNativeInputReconcileReply) -> Option<Disposition> {
        if reply.observation.as_ref() != Some(&self.key) || !control_frame_fits(35, reply) {
            return None;
        }
        let status = Disposition::try_from(reply.disposition).ok()?;
        let receipt = Receipt::try_from(reply.receipt).ok()?;
        let valid = match (status, receipt) {
            (Disposition::Unknown, Receipt::Unspecified) => {
                reply.cj.is_none() && reply.sj.is_none()
            }
            (Disposition::PreIpc, Receipt::Absent | Receipt::Pending) => {
                self.covers_cj(reply.cj.as_ref()) && reply.sj.is_none()
            }
            (Disposition::Prevented, Receipt::ExactHandoff) => {
                self.covers_cj(reply.cj.as_ref()) && self.matches_sj(status, reply.sj.as_ref())
            }
            (Disposition::Intent, Receipt::Unspecified) => {
                reply.cj.is_none() && self.matches_sj(status, reply.sj.as_ref())
            }
            _ => false,
        };
        valid.then_some(status)
    }
}

#[cfg(feature = "test-seams")]
pub mod hub;
