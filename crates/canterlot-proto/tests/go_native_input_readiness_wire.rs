use canterlot_proto::{
    worker::ipc::{ControlToSupervisor, SupervisorToControl},
    worker::v1::{ControlDown, ControlUp},
};
use prost::Message;

macro_rules! outer_arm {
    ($name:ident, $outer:ty, $bytes:expr) => {
        #[test]
        fn $name() {
            let bytes = $bytes;
            let message = <$outer>::decode(bytes.as_slice()).unwrap();
            assert!(message.msg.is_some(), "oneof tag missing");
            assert_eq!(message.encode_to_vec(), bytes);
        }
    };
}

outer_arm!(control_down_probe, ControlDown, [0xfa, 0x01, 0]);
outer_arm!(control_down_delivery, ControlDown, [0x82, 0x02, 0]);
outer_arm!(control_up_reply, ControlUp, [0x92, 0x02, 0]);
outer_arm!(control_down_legacy_drain, ControlDown, [0xf2, 0x01, 0]);
outer_arm!(
    control_up_legacy_suppression_ack,
    ControlUp,
    [0x8a, 0x02, 0]
);

outer_arm!(ipc_down_probe, ControlToSupervisor, [0xda, 0x01, 0]);
outer_arm!(ipc_down_delivery, ControlToSupervisor, [0xe2, 0x01, 0]);
outer_arm!(ipc_up_reply, SupervisorToControl, [0x6a, 0]);
outer_arm!(
    ipc_down_native_compact,
    ControlToSupervisor,
    [0xd2, 0x01, 0]
);
outer_arm!(ipc_up_catalog, SupervisorToControl, [0x62, 0]);
outer_arm!(ipc_down_stop, ControlToSupervisor, [0x3a, 0]);
