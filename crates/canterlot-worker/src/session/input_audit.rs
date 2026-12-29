//! Один замер на исходной паре Control и Data. Ожидания живут внутри
//! соединения и удаляются вместе с ним без фоновых задач.

use super::*;
use crate::exec::NativeHubLink;
use canterlot_proto::go_declarations::canonical_uuid;
use canterlot_proto::go_native_input_readiness::valid_probe;
pub(super) use canterlot_proto::go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1 as CAP;

const MAX_REQUESTS: usize = 256;
type Work<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

#[cfg(test)]
#[derive(Debug, PartialEq)]
pub(crate) enum Event {
    Received {
        queued: usize,
        storing: bool,
        executing: bool,
        admitted: bool,
    },
    Finished,
}

pub(super) struct Lane<'a> {
    link: &'a NativeHubLink,
    tx: &'a mpsc::Sender<ControlUp>,
    offered: &'a [String],
    accepted: &'a [String],
    enabled: bool,
    seen: HashSet<Uuid>,
    offers: HashSet<Uuid>,
    queued: Option<(Instant, Work<'a>)>,
    observing: Option<Work<'a>>,
    probing: Option<Work<'a>>,
    #[cfg(test)]
    pub(super) events: Option<mpsc::Sender<Event>>,
}

impl<'a> Lane<'a> {
    pub(super) fn new(
        link: &'a NativeHubLink,
        tx: &'a mpsc::Sender<ControlUp>,
        offered: &'a [String],
        accepted: &'a [String],
        readiness: bool,
    ) -> Self {
        Self {
            link,
            tx,
            offered,
            accepted,
            enabled: readiness
                && [offered, accepted]
                    .iter()
                    .all(|list| list.iter().any(|c| c == CAP)),
            #[cfg(test)]
            events: None,
            seen: HashSet::new(),
            offers: HashSet::new(),
            queued: None,
            observing: None,
            probing: None,
        }
    }

    pub(super) fn probe(&mut self, probe: GoNativeInputProbe, reply_to: &mpsc::Sender<ControlUp>) {
        if !self.enabled || !self.link.original_data_live() {
            self.link.try_probe(probe, reply_to);
        } else if self.probing.is_none() && valid_probe(&probe) {
            // Сверяемая проба тоже отвечает через очередь Ready. В обычной
            // очереди после heartbeat остаётся лишь последнее место, занимать его нельзя.
            self.probing = Some(Box::pin(self.link.try_reconcilable_probe(
                probe,
                reply_to.clone(),
                self.offered,
                self.accepted,
                NativeHubLink::input_deadline(),
            )));
        }
    }

    pub(super) fn submit(&mut self, request: GoNativeInputReconcileRequest) {
        let deadline = NativeHubLink::input_deadline();
        if !self.enabled
            || !self.link.original_data_live()
            || self.seen.len() >= MAX_REQUESTS
            || request.command_sha256.len() != 32
        {
            return;
        }
        let Some(key) = &request.observation else {
            return;
        };
        let Some(probe) = key.correlation.as_ref().filter(|probe| valid_probe(probe)) else {
            return;
        };
        if !canonical_uuid(&key.observation_id)
            || !canonical_uuid(&key.offer_id)
            || !canonical_uuid(&key.sj_journal_id)
            || [
                key.offer_id.as_str(),
                key.sj_journal_id.as_str(),
                probe.request_id.as_str(),
                probe.command_id.as_str(),
                probe.execution_id.as_str(),
            ]
            .contains(&key.observation_id.as_str())
        {
            return;
        }
        let nonce = Uuid::parse_str(&key.observation_id).expect("canonical nonce");
        let offer = Uuid::parse_str(&key.offer_id).expect("canonical offer");
        if !self.seen.insert(nonce)
            || self.queued.is_some()
            || self.observing.is_some()
            || self.offers.contains(&offer)
        {
            return;
        }
        // Фиксируем исходное предложение до ожидания очереди. Замена
        // маршрута не подменит его даже при совпадении всех UUID.
        let Some(source) = self.link.issued_input(&request) else {
            return;
        };
        self.offers.insert(offer);
        let (link, tx, offered, accepted) = (self.link, self.tx, self.offered, self.accepted);
        self.queued = Some((
            deadline,
            Box::pin(async move {
                if let Some(reply) = link
                    .observe_native_input(&request, offered, accepted, source, deadline)
                    .await
                    && Instant::now() < deadline
                    && link.original_data_live()
                    && link.dispatch.as_ref().is_some_and(|d| d.is_live())
                    && let Ok(permit) = tx.try_reserve()
                    && tx.capacity() > 0
                {
                    permit.send(ControlUp {
                        msg: Some(control_up::Msg::GoNativeInputReconcileReply(reply)),
                    });
                }
            }),
        ));
    }

    // Более поздняя команда не ждёт замера. Даже если отзыв успел
    // состояться, теряем ответ и оставляем решение хабу.
    pub(super) fn command(&mut self) {
        self.queued = None;
        self.observing = None;
    }

    pub(super) fn advance(&mut self, drained: bool) {
        if !self.link.original_data_live() {
            self.command();
            self.probing = None;
            self.enabled = false;
        }
        if !drained {
            return;
        }
        if let Some((_, work)) = self.queued.take() {
            self.observing = Some(work);
        }
    }

    fn finish(&mut self) {
        self.queued = None;
        self.observing = None;
        #[cfg(test)]
        if let Some(events) = &self.events {
            let _ = events.try_send(Event::Finished);
        }
    }

    #[cfg(test)]
    pub(super) fn received(&self, queued: usize, storing: bool, executing: bool) {
        if let Some(events) = &self.events {
            let _ = events.try_send(Event::Received {
                queued,
                storing,
                executing,
                admitted: self.queued.is_some(),
            });
        }
    }

    pub(super) async fn progress(&mut self) {
        let deadline = self.queued.as_ref().map(|(deadline, _)| *deadline);
        tokio::select! {
            () = async { self.probing.as_mut().unwrap().await }, if self.probing.is_some() => self.probing = None,
            () = async { self.observing.as_mut().unwrap().await }, if self.observing.is_some() => self.finish(),
            () = async { sleep_until(deadline.unwrap()).await }, if deadline.is_some() => self.finish(),
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.queued.is_some() || self.observing.is_some() || self.probing.is_some()
    }
}
