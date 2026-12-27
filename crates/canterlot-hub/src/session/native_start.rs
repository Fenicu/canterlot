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
        if entry.key != scope.incarnation
            || entry.credential.is_empty()
            || !entry.reconciled
            || ![
                CAPABILITY_GO_NATIVE_EXECUTION_V1,
                CAPABILITY_INSTRUCTIONS_V1,
                go_native_execution::CAPABILITY_DATA_INCARNATION_V1,
            ]
            .into_iter()
            .all(|wanted| entry.capabilities.iter().any(|cap| cap == wanted))
        {
            return None;
        }
        let matches_report = self
            .current_native_catalog(entry, scope.owner, scope.connection, scope.restore)
            .is_some_and(|catalog| catalog.report_generation == scope.report_generation);
        if !matches_report || entry.availability != Availability::Available {
            return None;
        }
        entry
            .data
            .as_ref()
            .filter(|(_, cancel)| !cancel.is_cancelled())
            .map(|(key, _)| *key)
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
            CommandFrameKind::NativeStart(handoff),
        )?;
        drop(entries);
        if let Some(waiter) = waiter {
            waiter.wake();
        }
        Ok(())
    }
}
