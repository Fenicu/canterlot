//! Форма непостоянных сообщений готовности нативного ввода Go.
//!
//! Сопоставление с живым запросом, срок действия и однократное использование
//! предложения проверяет получатель по своему текущему состоянию.

use prost::Message;

use crate::{
    go_declarations::canonical_uuid,
    go_native_execution::{
        execution_capability, length_delimited_field_len, valid_command, valid_ipc_deliver,
    },
    limits::{IPC_MAX_MESSAGE_BYTES, MAX_MESSAGE_BYTES},
    release::ReleaseGates,
    worker::{
        ipc,
        v1::{
            Command, GoNativeInputDelivery, GoNativeInputProbe, GoNativeInputReadinessReply,
            GoNativeInputReadinessStatus as Status, command, content_block,
        },
    },
};

pub const CAPABILITY_GO_NATIVE_INPUT_READY_V1: &str = "go_native_input_ready_v1";

/// Проверяет явное согласование обеих возможностей на текущих Control и IPC.
pub fn input_readiness_capability(
    release: ReleaseGates,
    native_offered: bool,
    readiness_offered: bool,
    accepted: &[String],
    ipc_capabilities: &[String],
) -> bool {
    let has_readiness = |capabilities: &[String]| {
        capabilities
            .iter()
            .any(|capability| capability == CAPABILITY_GO_NATIVE_INPUT_READY_V1)
    };
    readiness_offered
        && execution_capability(release, native_offered, accepted, ipc_capabilities)
        && has_readiness(accepted)
        && has_readiness(ipc_capabilities)
}

// Теги запланированы в docs/design/go-native-execution.md. Здесь учитываются
// ключ oneof, длина поля, тело и префикс кадра. Старые правила не меняются.
pub(super) fn control_frame_fits(tag: u32, message: &impl Message) -> bool {
    const GRPC_PREFIX_BYTES: usize = 5;
    length_delimited_field_len(tag, message) <= MAX_MESSAGE_BYTES - GRPC_PREFIX_BYTES
}

pub(super) fn ipc_frame_fits(tag: u32, message: &impl Message) -> bool {
    const IPC_PREFIX_BYTES: usize = 4;
    length_delimited_field_len(tag, message) <= IPC_MAX_MESSAGE_BYTES - IPC_PREFIX_BYTES
}

pub fn valid_probe(probe: &GoNativeInputProbe) -> bool {
    canonical_uuid(&probe.request_id)
        && canonical_uuid(&probe.command_id)
        && canonical_uuid(&probe.execution_id)
        && probe.request_id != probe.command_id
        && probe.request_id != probe.execution_id
        && probe.command_id != probe.execution_id
        && probe.execution_generation > 0
        && probe.dispatch_attempt > 0
        && i32::try_from(probe.dispatch_attempt).is_ok()
        && control_frame_fits(31, probe)
        && ipc_frame_fits(27, probe)
}

fn valid_offer(probe: &GoNativeInputProbe, offer_id: &str) -> bool {
    canonical_uuid(offer_id)
        && offer_id != probe.request_id
        && offer_id != probe.command_id
        && offer_id != probe.execution_id
}

pub fn valid_reply(reply: &GoNativeInputReadinessReply) -> bool {
    let Some(probe) = reply.correlation.as_ref() else {
        return false;
    };
    if reply.go_native_input_reconcile_v1.is_some() && reply.status != Status::ProbeReady as i32 {
        return false;
    }
    valid_probe(probe)
        && match Status::try_from(reply.status) {
            Ok(Status::ProbeReady | Status::DeliveryBusy | Status::DeliveryStale) => {
                valid_offer(probe, &reply.offer_id)
            }
            Ok(Status::ProbeBusy | Status::ProbeStale) => reply.offer_id.is_empty(),
            Ok(Status::Unspecified) | Err(_) => false,
        }
        && control_frame_fits(34, reply)
        && ipc_frame_fits(13, reply)
}

/// Неизменяемые поля сверяются со вложенной командой, форму которой
/// проверяет вызывающий. У готовности ввода есть только один вид команды.
fn matches_input(probe: &GoNativeInputProbe, offer_id: &str, command: &Command) -> bool {
    let Some(command::Kind::GoNativeInput(operation)) = &command.kind else {
        return false;
    };
    valid_probe(probe)
        && valid_offer(probe, offer_id)
        && probe.command_id == command.command_id
        && probe.execution_id == command.execution_id
        && probe.execution_generation == command.execution_generation
        && probe.dispatch_attempt == command.dispatch_attempt
        && operation.input.as_ref().is_some_and(|input| {
            input.content.iter().any(|block| match &block.block {
                Some(content_block::Block::Text(text)) => !text.text.is_empty(),
                Some(content_block::Block::Attachment(_)) => true,
                None => false,
            })
        })
}

pub fn valid_control_delivery(value: &GoNativeInputDelivery) -> bool {
    let (Some(probe), Some(command)) = (&value.correlation, &value.command) else {
        return false;
    };
    matches_input(probe, &value.offer_id, command)
        && control_frame_fits(32, value)
        && valid_command(command)
}

pub fn valid_ipc_delivery(value: &ipc::GoNativeInputDelivery) -> bool {
    let (Some(probe), Some(delivery)) = (&value.correlation, &value.delivery) else {
        return false;
    };
    let Some(command) = delivery
        .deliver
        .as_ref()
        .and_then(|inner| inner.command.as_ref())
    else {
        return false;
    };
    matches_input(probe, &value.offer_id, command)
        && ipc_frame_fits(28, value)
        && valid_ipc_deliver(delivery)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::worker::{
        ipc::{
            ControlToSupervisor, SupervisorToControl, control_to_supervisor, supervisor_to_control,
        },
        v1::{ControlDown, ControlUp, control_down, control_up},
    };

    macro_rules! boundary {
        ($name:ident, $outer:ident, $arm:path, $inner:ident, $field:ident, $tag:literal,
         $fits:ident, $prefix:literal, $max:ident, $key_bytes:literal) => {
            #[test]
            fn $name() {
                // На границе обе длины занимают по три байта.
                let mut payload = $inner {
                    $field: "x".repeat($max - $prefix - $key_bytes - 3 - 1 - 3),
                    ..Default::default()
                };
                for extra in 0..=1 {
                    let frame = $outer {
                        msg: Some($arm(payload.clone())),
                    };
                    assert_eq!($prefix + frame.encode_to_vec().len(), $max + extra);
                    assert_eq!($fits($tag, &payload), extra == 0);
                    payload.$field.push('x');
                }
            }
        };
    }

    boundary!(
        control_probe_frame_boundary,
        ControlDown,
        control_down::Msg::GoNativeInputProbe,
        GoNativeInputProbe,
        request_id,
        31,
        control_frame_fits,
        5,
        MAX_MESSAGE_BYTES,
        2
    );
    boundary!(
        control_delivery_frame_boundary,
        ControlDown,
        control_down::Msg::GoNativeInputDelivery,
        GoNativeInputDelivery,
        offer_id,
        32,
        control_frame_fits,
        5,
        MAX_MESSAGE_BYTES,
        2
    );
    boundary!(
        control_reply_frame_boundary,
        ControlUp,
        control_up::Msg::GoNativeInputReadinessReply,
        GoNativeInputReadinessReply,
        offer_id,
        34,
        control_frame_fits,
        5,
        MAX_MESSAGE_BYTES,
        2
    );
    boundary!(
        ipc_probe_frame_boundary,
        ControlToSupervisor,
        control_to_supervisor::Msg::GoNativeInputProbe,
        GoNativeInputProbe,
        request_id,
        27,
        ipc_frame_fits,
        4,
        IPC_MAX_MESSAGE_BYTES,
        2
    );
    use ipc::GoNativeInputDelivery as IpcDelivery;
    boundary!(
        ipc_delivery_frame_boundary,
        ControlToSupervisor,
        control_to_supervisor::Msg::GoNativeInputDelivery,
        IpcDelivery,
        offer_id,
        28,
        ipc_frame_fits,
        4,
        IPC_MAX_MESSAGE_BYTES,
        2
    );
    boundary!(
        ipc_reply_frame_boundary,
        SupervisorToControl,
        supervisor_to_control::Msg::GoNativeInputReadinessReply,
        GoNativeInputReadinessReply,
        offer_id,
        13,
        ipc_frame_fits,
        4,
        IPC_MAX_MESSAGE_BYTES,
        1
    );
}
