use canterlot_proto::worker::{
    ipc::{Attach, ControlToSupervisor, SupervisorToControl},
    v1::{ControlDown, ControlUp, GoNativeInputReadinessReply},
};
use prost::Message;

// Старый декодер пропускает неизвестный тег. Сохранение его при повторном
// кодировании проверяет наличие варианта независимо от имени в Rust.
fn preserves<M: Message + Default>(bytes: &[u8]) {
    let frame = M::decode(bytes).unwrap();
    assert_eq!(frame.encode_to_vec(), bytes);
}

#[test]
fn reconcile_control_request_tag_33() {
    preserves::<ControlDown>(&[0x8a, 2, 0]);
}

#[test]
fn reconcile_control_reply_tag_35() {
    preserves::<ControlUp>(&[0x9a, 2, 0]);
}

#[test]
fn reconcile_ipc_request_tag_29() {
    preserves::<ControlToSupervisor>(&[0xea, 1, 0]);
}

#[test]
fn reconcile_ipc_reply_tag_14() {
    preserves::<SupervisorToControl>(&[0x72, 0]);
}

#[test]
fn reconcile_attach_opt_in_tag_5() {
    preserves::<Attach>(&[0x28, 1]);
}

#[test]
fn reconcile_ready_indication_tag_4() {
    preserves::<GoNativeInputReadinessReply>(&[0x20, 1]);
}

#[test]
fn legacy_attach_and_ready_stay_byte_identical() {
    preserves::<Attach>(&[8, 1, 32, 7]);
    preserves::<GoNativeInputReadinessReply>(&[16, 1]);
}

#[test]
fn legacy_probe_delivery_reply_and_stop_tags_stay_byte_identical() {
    preserves::<ControlDown>(&[0xfa, 1, 0]);
    preserves::<ControlDown>(&[0x82, 2, 0]);
    preserves::<ControlUp>(&[0x92, 2, 0]);
    preserves::<ControlToSupervisor>(&[0xda, 1, 0]);
    preserves::<ControlToSupervisor>(&[0xe2, 1, 0]);
    preserves::<SupervisorToControl>(&[0x6a, 0]);
    preserves::<ControlToSupervisor>(&[0x3a, 0]);
}
