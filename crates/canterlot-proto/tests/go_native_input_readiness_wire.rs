use canterlot_proto::{
    worker::ipc::{
        ControlToSupervisor, SupervisorToControl, control_to_supervisor::Msg as IpcDown,
        supervisor_to_control::Msg as IpcUp,
    },
    worker::v1::{ControlDown, ControlUp, control_down::Msg as Down, control_up::Msg as Up},
};
use prost::Message;

macro_rules! outer_arm {
    ($name:ident, $outer:ty, $bytes:expr, $variant:path) => {
        #[test]
        fn $name() {
            let bytes = $bytes;
            let message = <$outer>::decode(bytes.as_slice()).unwrap();
            assert!(matches!(message.msg, Some($variant(_))));
            assert_eq!(message.encode_to_vec(), bytes);
        }
    };
}

outer_arm!(
    control_down_probe,
    ControlDown,
    [0xfa, 0x01, 0],
    Down::GoNativeInputProbe
);
outer_arm!(
    control_down_delivery,
    ControlDown,
    [0x82, 0x02, 0],
    Down::GoNativeInputDelivery
);
outer_arm!(
    control_up_reply,
    ControlUp,
    [0x92, 0x02, 0],
    Up::GoNativeInputReadinessReply
);
outer_arm!(
    control_down_legacy_drain,
    ControlDown,
    [0xf2, 0x01, 0],
    Down::GoLegacyDrain
);
outer_arm!(
    control_up_legacy_suppression_ack,
    ControlUp,
    [0x8a, 0x02, 0],
    Up::GoLegacySuppressionAck
);
outer_arm!(
    ipc_down_probe,
    ControlToSupervisor,
    [0xda, 0x01, 0],
    IpcDown::GoNativeInputProbe
);
outer_arm!(
    ipc_down_delivery,
    ControlToSupervisor,
    [0xe2, 0x01, 0],
    IpcDown::GoNativeInputDelivery
);
outer_arm!(
    ipc_up_reply,
    SupervisorToControl,
    [0x6a, 0],
    IpcUp::GoNativeInputReadinessReply
);
outer_arm!(
    ipc_down_native_compact,
    ControlToSupervisor,
    [0xd2, 0x01, 0],
    IpcDown::GoNativeCompact
);
outer_arm!(
    ipc_up_catalog,
    SupervisorToControl,
    [0x62, 0],
    IpcUp::SessionCatalog
);
outer_arm!(ipc_down_stop, ControlToSupervisor, [0x3a, 0], IpcDown::Stop);
