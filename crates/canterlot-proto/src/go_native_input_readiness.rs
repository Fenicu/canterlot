use crate::{
    go_native_execution::{execution_capability, valid_command, valid_ipc_deliver},
    release::ReleaseGates,
    worker::{
        ipc,
        v1::{GoNativeInputDelivery, GoNativeInputProbe, GoNativeInputReadinessReply},
    },
};

pub const CAPABILITY_GO_NATIVE_INPUT_READY_V1: &str = "go_native_input_ready_v1";

pub fn input_readiness_capability(
    release: ReleaseGates,
    native_offered: bool,
    _readiness_offered: bool,
    accepted: &[String],
    ipc_capabilities: &[String],
) -> bool {
    execution_capability(release, native_offered, accepted, ipc_capabilities)
}

pub fn valid_probe(_probe: &GoNativeInputProbe) -> bool {
    true
}

pub fn valid_reply(reply: &GoNativeInputReadinessReply) -> bool {
    reply.correlation.is_some()
}

pub fn valid_control_delivery(value: &GoNativeInputDelivery) -> bool {
    value.command.as_ref().is_some_and(valid_command)
}

pub fn valid_ipc_delivery(value: &ipc::GoNativeInputDelivery) -> bool {
    value.delivery.as_ref().is_some_and(valid_ipc_deliver)
}
