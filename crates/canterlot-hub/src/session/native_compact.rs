use std::time::Duration;

use canterlot_proto::worker::v1::Command;

use super::*;
use crate::go_native_approval::compact::Handoff;

impl Registry {
    pub(crate) fn native_compact_data(&self, scope: NativeCommandScope) -> Option<Uuid> {
        let mut entries = self.entries.lock().expect("session registry lock");
        self.current_native_compact_data(entries.get_mut(&scope.machine)?, scope)
    }

    fn current_native_compact_data(
        &self,
        entry: &mut SessionEntry,
        scope: NativeCommandScope,
    ) -> Option<Uuid> {
        if ![
            CAPABILITY_COMPACT_V1,
            go_native_execution::CAPABILITY_DATA_INCARNATION_V1,
        ]
        .into_iter()
        .all(|wanted| entry.capabilities.iter().any(|cap| cap == wanted))
        {
            return None;
        }
        self.current_native_input_data(entry, scope)
    }

    pub(crate) fn enqueue_native_compact(
        &self,
        handoff: Handoff,
        command: &Command,
    ) -> Result<(), (NativeCommandEnqueueError, Box<Handoff>)> {
        use NativeCommandEnqueueError::{InvalidFrame, StaleScope};

        let scope = handoff.scope();
        let data_key = handoff.data_key();
        let mut handoff = Some(Box::new(handoff));
        let result = (|| {
            if !matches!(&command.kind, Some(command::Kind::GoNativeCompact(_)))
                || !go_native_execution::valid_command(command)
            {
                return Err(InvalidFrame);
            }
            let frame = ControlDown {
                msg: Some(control_down::Msg::Command(command.clone())),
            };
            if frame.encoded_len() > MAX_MESSAGE_BYTES {
                return Err(InvalidFrame);
            }
            let mut entries = self.entries.lock().expect("session registry lock");
            let entry = entries.get_mut(&scope.machine).ok_or(StaleScope)?;
            if self.current_native_compact_data(entry, scope) != Some(data_key) {
                return Err(StaleScope);
            }
            // Очередь забирает билет только после получения места.
            native_queue::Queue::enqueue_with(
                entry,
                frame,
                tokio::time::Instant::now() + Duration::from_secs(1),
                || CommandFrameKind::NativeCompact(handoff.take().expect("Compact ticket")),
            )
        })();
        let waiter = result.map_err(|error| (error, handoff.expect("unqueued Compact ticket")))?;
        if let Some(waiter) = waiter {
            waiter.wake();
        }
        Ok(())
    }
}
