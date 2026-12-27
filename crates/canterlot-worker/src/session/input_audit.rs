//! Один замер на исходной паре Control и Data. Ожидания живут внутри
//! соединения и удаляются вместе с ним без фоновых задач.

use super::*;
use crate::exec::NativeHubLink;
use canterlot_proto::go_native_input_readiness::valid_probe;
pub(super) use canterlot_proto::go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1 as CAP;
use tokio::time::timeout_at;

const LIMIT: Duration = Duration::from_secs(2);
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
    queued: Option<(Instant, GoNativeInputReconcileRequest)>,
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
            queued: None,
            observing: None,
            probing: None,
        }
    }

    pub(super) fn probe(&mut self, probe: GoNativeInputProbe) {
        if !self.enabled || !self.link.original_data_live() {
            self.link.try_probe(probe, self.tx);
        } else if self.probing.is_none() && valid_probe(&probe) {
            self.probing = Some(Box::pin(self.link.try_reconcilable_probe(
                probe,
                self.tx,
                self.offered,
                self.accepted,
            )));
        }
    }

    pub(super) fn submit(&mut self, request: GoNativeInputReconcileRequest) {
        let deadline = Instant::now() + LIMIT;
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
        let Ok(nonce) = Uuid::parse_str(&key.observation_id) else {
            return;
        };
        if nonce.is_nil()
            || nonce.to_string() != key.observation_id
            || !key.correlation.as_ref().is_some_and(valid_probe)
            || key.offer_id.len() != 36
            || key.sj_journal_id.len() != 36
            || !self.seen.insert(nonce)
            || self.queued.is_some()
            || self.observing.is_some()
            || !self.link.issued_input(&request)
        {
            return;
        }
        self.queued = Some((deadline, request));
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
        let Some((deadline, request)) = self.queued.take() else {
            return;
        };
        if Instant::now() >= deadline {
            return;
        }
        let (link, tx, offered, accepted) = (self.link, self.tx, self.offered, self.accepted);
        self.observing = Some(Box::pin(async move {
            let observe = async {
                if !link.input_barrier(&request).await || Instant::now() >= deadline {
                    return None;
                }
                link.observe_native_input(&request, offered, accepted).await
            };
            if let Ok(Some(reply)) = timeout_at(deadline, observe).await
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
        }));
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
        tokio::select! {
            () = async { self.probing.as_mut().unwrap().await }, if self.probing.is_some() => self.probing = None,
            () = async { self.observing.as_mut().unwrap().await }, if self.observing.is_some() => {
                self.observing = None;
                #[cfg(test)]
                if let Some(events) = &self.events {
                    let _ = events.try_send(Event::Finished);
                }
            },
            () = async { sleep_until(self.queued.as_ref().unwrap().0).await }, if self.queued.is_some() => self.queued = None,
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.queued.is_some() || self.observing.is_some() || self.probing.is_some()
    }
}
