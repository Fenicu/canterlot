use std::time::Duration;

use canterlot_proto::worker::v1::Command;

use super::*;
use crate::go_native_approval::start::Handoff;

impl Registry {
    pub(crate) fn go_native_start_data(&self, scope: NativeCommandScope) -> Option<Uuid> {
        let mut entries = self.entries.lock().expect("session registry lock");
        self.current_go_native_start_data(entries.get_mut(&scope.machine)?, scope)
    }

    fn current_go_native_start_data(
        &self,
        entry: &mut SessionEntry,
        scope: NativeCommandScope,
    ) -> Option<Uuid> {
        if ![
            CAPABILITY_INSTRUCTIONS_V1,
            go_native_execution::CAPABILITY_DATA_INCARNATION_V1,
        ]
        .into_iter()
        .all(|wanted| entry.capabilities.iter().any(|cap| cap == wanted))
        {
            return None;
        }
        self.current_native_input_data(entry, scope)
    }

    pub(crate) fn enqueue_go_native_start(
        &self,
        handoff: Handoff,
        command: Command,
    ) -> Result<(), NativeCommandEnqueueError> {
        use NativeCommandEnqueueError::{InvalidFrame, StaleScope};

        if !matches!(&command.kind, Some(command::Kind::GoNativeStart(_)))
            || !go_native_execution::valid_command(&command)
        {
            return Err(InvalidFrame);
        }
        let frame = ControlDown {
            msg: Some(control_down::Msg::Command(command)),
        };
        if frame.encoded_len() > MAX_MESSAGE_BYTES {
            return Err(InvalidFrame);
        }
        let scope = handoff.scope();
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&scope.machine).ok_or(StaleScope)?;
        if self.current_go_native_start_data(entry, scope) != Some(handoff.data_key()) {
            return Err(StaleScope);
        }
        let waiter = native_queue::Queue::enqueue(
            entry,
            frame,
            tokio::time::Instant::now() + Duration::from_secs(1),
            CommandFrameKind::NativeStart(Box::new(handoff)),
        )?;
        drop(entries);
        if let Some(waiter) = waiter {
            waiter.wake();
        }
        Ok(())
    }
}
