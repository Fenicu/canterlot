use super::{
    Decision, GoNativeInputReadinessReply, Offer, ReleaseGates, Status, Supervisor, Uuid, up,
};
use crate::supervisor::sj::InputCut;
use canterlot_proto::{
    go_declarations::canonical_uuid,
    go_native_input_reconcile::{
        CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1, IpcMatch, SupervisorOffer,
    },
    worker::{
        ipc::{
            GoNativeInputReconcileReply as Reply, GoNativeInputReconcileRequest as Request,
            SupervisorToControl,
        },
        v1::{
            GoNativeInputDisposition as Disposition, GoNativeInputObservation,
            GoNativeInputSjEvidence,
        },
    },
};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::{
    sync::Mutex,
    task::JoinHandle,
    time::{Instant, timeout_at},
};

// По исчерпании бюджета не вытесняем старые UUID: повтор не должен
// получить действие на следующем предложении даже после переподключения.
const MAX_OBSERVATIONS: usize = 256;
const CHECK_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(in crate::supervisor::run) struct InputAudit {
    seen: HashSet<Uuid>,
    pending: Option<Pending>,
    // Таймаут не прерывает системный вызов. Пока он идёт, не запускаем другой.
    reader: Arc<Mutex<()>>,
    #[cfg(test)]
    pub(in crate::supervisor::run) before_scan: Option<tokio::sync::oneshot::Receiver<()>>,
}

struct Pending {
    attachment: u64,
    observation: GoNativeInputObservation,
    frame_observed: bool,
    offered_at: u64,
    cut: InputCut,
    deadline: Instant,
    scan: JoinHandle<Option<u64>>,
    verified: bool,
}

impl InputAudit {
    pub(in crate::supervisor::run) async fn wait(&mut self) {
        let Some(pending) = &mut self.pending else {
            return std::future::pending().await;
        };
        pending.verified = matches!(
            timeout_at(pending.deadline, &mut pending.scan).await,
            Ok(Ok(Some(seq))) if seq == pending.cut.through
        );
    }
}

impl Offer {
    fn accepts(
        &self,
        release: ReleaseGates,
        caps: &[String],
        nonce: &str,
        request: &Request,
    ) -> bool {
        if !self.reconcile {
            return false;
        }
        let ready = GoNativeInputReadinessReply {
            correlation: Some(self.correlation.clone()),
            status: Status::ProbeReady as i32,
            offer_id: self.id.clone(),
            go_native_input_reconcile_v1: Some(true),
        };
        let original = SupervisorOffer {
            attach: Some(true),
            attached: caps,
            ready: &ready,
            sj_journal_id: &self.journal.to_string(),
            effective: &self.binding,
        };
        // Кадр уже разобран. Сверяем предложение общим валидатором,
        // а отпечаток фактической передачи проверяет decide_input.
        original.check_request(release, nonce, request, None) == Some(IpcMatch::OfferOnly)
    }
}

impl Supervisor {
    pub(in crate::supervisor::run) fn negotiate_input_audit(
        &mut self,
        flag: Option<bool>,
        caps: &mut Vec<String>,
    ) {
        if flag == Some(true)
            && self.release == ReleaseGates::tests_with_go_native_execution()
            && self.native_only()
            && self.input_readiness.attachment.is_some()
        {
            caps.push(CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1.to_owned());
            self.input_readiness.negotiated = Some(Arc::from(caps.as_slice()));
        }
    }

    pub(in crate::supervisor::run) fn on_input_audit(&mut self, attachment: u64, request: Request) {
        if !self.readiness_attachment(attachment) {
            return;
        }
        let Some(caps) = self.input_readiness.negotiated.clone() else {
            return;
        };
        let Some(key) = &request.observation else {
            return;
        };
        let nonce = &key.observation_id;
        if !canonical_uuid(nonce)
            || !canonical_uuid(&key.sj_journal_id)
            || !canonical_uuid(&key.offer_id)
            || !key
                .correlation
                .as_ref()
                .is_some_and(canterlot_proto::go_native_input_readiness::valid_probe)
            || request.binding_sha256.len() != 32
            || request.delivery_sha256.len() != 32
            || self.input_audit.seen.len() >= MAX_OBSERVATIONS
            || !self
                .input_audit
                .seen
                .insert(Uuid::parse_str(nonce).expect("canonical UUID"))
        {
            return;
        }
        let release = self.release;
        let decision = self.decide_input(attachment, &request.delivery_sha256, |offer| {
            offer.accepts(release, &caps, nonce, &request)
        });
        let observation = request.observation.expect("validated observation");
        match decision {
            Some(Decision::Intent(seq)) => {
                self.reply_input_audit(
                    attachment,
                    observation,
                    Disposition::Intent,
                    Some((seq, true)),
                );
            }
            Some(Decision::Retired {
                offered_at,
                observed_frame,
            }) => {
                let Some((cut, guard)) = self
                    .audit_cut(offered_at)
                    .filter(|_| self.input_audit.pending.is_none())
                    .zip(self.input_audit.reader.clone().try_lock_owned().ok())
                else {
                    return self.reply_input_audit(
                        attachment,
                        observation,
                        Disposition::Unknown,
                        None,
                    );
                };
                let deadline = Instant::now() + CHECK_TIMEOUT;
                let expected = cut.clone();
                #[cfg(test)]
                let before_scan = self.input_audit.before_scan.take();
                self.input_audit.pending = Some(Pending {
                    attachment,
                    observation,
                    frame_observed: observed_frame.is_some(),
                    offered_at,
                    cut,
                    deadline,
                    scan: tokio::task::spawn_blocking(move || {
                        let _guard = guard;
                        #[cfg(test)]
                        if let Some(gate) = before_scan {
                            gate.blocking_recv().ok()?;
                        }
                        expected.verify()
                    }),
                    verified: false,
                });
            }
            None => self.reply_input_audit(attachment, observation, Disposition::Unknown, None),
        }
    }

    fn audit_cut(&self, offered_at: u64) -> Option<InputCut> {
        self.sj.input_cut(
            &self.exec_dir,
            self.spec.execution_id,
            self.spec.generation,
            offered_at,
        )
    }

    pub(in crate::supervisor::run) fn finish_input_audit(&mut self) {
        let Some(pending) = self.input_audit.pending.take() else {
            return;
        };
        // Отзыв уже состоялся. Результат чтения не меняет ни предложение,
        // ни проверку преемника, даже если исходный ответ потерян.
        let verified = pending.verified
            && Instant::now() < pending.deadline
            && !self.ship_stalled
            && self.storage_retry.is_none()
            && self.audit_cut(pending.offered_at).as_ref() == Some(&pending.cut);
        self.reply_input_audit(
            pending.attachment,
            pending.observation,
            if verified {
                Disposition::Prevented
            } else {
                Disposition::Unknown
            },
            verified.then_some((pending.cut.through, pending.frame_observed)),
        );
    }

    fn reply_input_audit(
        &self,
        attachment: u64,
        observation: GoNativeInputObservation,
        disposition: Disposition,
        evidence: Option<(u64, bool)>,
    ) {
        if !self.readiness_attachment(attachment) || self.input_readiness.negotiated.is_none() {
            return;
        }
        let tx = &self.conns[&attachment].tx;
        // Не вытесняем ответы управления и журнал. Обычный send при
        // переполнении разорвал бы соединение вместе с возможностью Stop.
        if tx.capacity() <= tx.max_capacity() / 2 {
            return;
        }
        let sj = evidence.map(|(seq, observed)| GoNativeInputSjEvidence {
            journal_id: observation.sj_journal_id.clone(),
            through_seq: (disposition == Disposition::Prevented).then_some(seq),
            frame_observed: Some(observed),
            intent_seq: (disposition == Disposition::Intent).then_some(seq),
        });
        let _ = tx.try_send(SupervisorToControl {
            msg: Some(up::Msg::GoNativeInputReconcileReply(Reply {
                observation: Some(observation),
                disposition: disposition as i32,
                sj,
            })),
        });
    }
}
