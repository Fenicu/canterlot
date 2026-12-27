//! У закрытой части очереди тот же бюджет, что у обычных команд.
//! Под одной блокировкой с чтением запоминаем число предшествующих
//! обычных кадров. Более поздние отправки не могут их обогнать.
//! Реестр берёт блокировку очереди последней, чтение не входит в реестр.

use super::*;
use std::task::{Poll, Waker};

pub(super) struct Queue {
    ordinary: mpsc::Receiver<ControlDown>,
    private: VecDeque<Item>,
    waiter: Option<Waker>,
}

struct Item {
    ahead: usize,
    _permit: mpsc::OwnedPermit<ControlDown>,
    frame: ControlDown,
    kind: CommandFrameKind,
}

pub(crate) struct CommandQueue(Arc<Mutex<Queue>>);

impl Registry {
    pub(crate) fn control_queue(
        &self,
        lease: &ControlLease,
        ordinary: mpsc::Receiver<ControlDown>,
    ) -> CommandQueue {
        let queue = Arc::new(Mutex::new(Queue {
            ordinary,
            private: VecDeque::new(),
            waiter: None,
        }));
        if let Some(entry) = self
            .entries
            .lock()
            .expect("session registry lock")
            .get_mut(&lease.machine_id)
            .filter(|e| e.key == lease.key)
        {
            entry.queue = Arc::downgrade(&queue);
        }
        CommandQueue(queue)
    }
}

impl Queue {
    pub(super) fn enqueue(
        entry: &SessionEntry,
        frame: ControlDown,
        deadline: tokio::time::Instant,
        kind: CommandFrameKind,
    ) -> Result<Option<Waker>, NativeCommandEnqueueError> {
        Self::enqueue_with(entry, frame, deadline, || kind)
    }

    pub(super) fn enqueue_with(
        entry: &SessionEntry,
        frame: ControlDown,
        deadline: tokio::time::Instant,
        kind: impl FnOnce() -> CommandFrameKind,
    ) -> Result<Option<Waker>, NativeCommandEnqueueError> {
        use NativeCommandEnqueueError::{Closed, Full};
        let queue = entry.queue.upgrade().ok_or(Closed)?;
        let mut queue = queue.lock().expect("control queue lock");
        if deadline <= tokio::time::Instant::now() {
            return Err(NativeCommandEnqueueError::StaleScope);
        }
        let permit = entry
            .commands
            .clone()
            .try_reserve_owned()
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => Full,
                mpsc::error::TrySendError::Closed(_) => Closed,
            })?;
        let ahead = queue.ordinary.len();
        queue.private.push_back(Item {
            ahead,
            _permit: permit,
            frame,
            kind: kind(),
        });
        Ok(queue.waiter.take())
    }
}

impl CommandQueue {
    pub(crate) async fn recv(&mut self) -> Option<(ControlDown, CommandFrameKind)> {
        std::future::poll_fn(|cx| {
            let mut queue = self.0.lock().expect("control queue lock");
            if let Some(item) = queue.private.pop_front_if(|item| item.ahead == 0) {
                return Poll::Ready(Some((item.frame, item.kind)));
            }
            match queue.ordinary.poll_recv(cx) {
                Poll::Ready(Some(frame)) => {
                    for item in &mut queue.private {
                        item.ahead -= 1;
                    }
                    Poll::Ready(Some((frame, CommandFrameKind::Ordinary)))
                }
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => {
                    queue.waiter = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await
    }
}
