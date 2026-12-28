use super::*;
use canterlot_proto::{
    go_native_input_readiness::{
        CAPABILITY_GO_NATIVE_INPUT_READY_V1, input_readiness_capability, valid_control_delivery,
        valid_ipc_delivery, valid_probe, valid_reply,
    },
    worker::{
        ipc::{ControlToSupervisor, SupervisorToControl, supervisor_to_control},
        v1::{
            ControlDown, ControlUp, GoNativeInputDelivery, GoNativeInputProbe,
            GoNativeInputReadinessReply, GoNativeInputReadinessStatus as Status, control_down,
            control_up,
        },
    },
};

fn probe() -> GoNativeInputProbe {
    GoNativeInputProbe {
        request_id: id(0xaa),
        command_id: COMMAND.into(),
        dispatch_attempt: ATTEMPT,
        execution_id: EXECUTION.into(),
        execution_generation: GENERATION,
    }
}

fn reply(status: Status, offer_id: String) -> GoNativeInputReadinessReply {
    GoNativeInputReadinessReply {
        go_native_input_reconcile_v1: None,
        correlation: Some(probe()),
        status: status as i32,
        offer_id,
    }
}

fn deliveries(command: Command) -> (GoNativeInputDelivery, ipc::GoNativeInputDelivery) {
    (
        GoNativeInputDelivery {
            correlation: Some(probe()),
            offer_id: id(0xbb),
            command: Some(command.clone()),
        },
        ipc::GoNativeInputDelivery {
            correlation: Some(probe()),
            offer_id: id(0xbb),
            delivery: Some(ipc_deliver(&binding("opencode"), command)),
        },
    )
}

fn round_trip<M: Message + Default + PartialEq>(value: M, validate: fn(&M) -> bool) {
    let bytes = value.encode_to_vec();
    let decoded = M::decode(bytes.as_slice()).unwrap();
    assert!(decoded == value);
    assert!(validate(&decoded));
}

#[test]
fn readiness_wire_positive_controls() {
    round_trip(probe(), valid_probe);
    for status in [
        Status::ProbeReady,
        Status::DeliveryBusy,
        Status::DeliveryStale,
    ] {
        round_trip(reply(status, id(0xbb)), valid_reply);
    }
    for status in [Status::ProbeBusy, Status::ProbeStale] {
        round_trip(reply(status, String::new()), valid_reply);
    }
    let b = binding("opencode");
    let (control, ipc) = deliveries(native_input(&b));
    round_trip(control, valid_control_delivery);
    round_trip(ipc, valid_ipc_delivery);
    assert!(valid_ipc_deliver(&ipc_deliver(&b, native_steer(&b))));
}

#[test]
fn readiness_probe_rejects_bad_identity() {
    let good = probe();
    for bad in [
        GoNativeInputProbe {
            request_id: id(0),
            ..good.clone()
        },
        GoNativeInputProbe {
            request_id: good.request_id.to_uppercase(),
            ..good.clone()
        },
        GoNativeInputProbe {
            request_id: good.command_id.clone(),
            ..good.clone()
        },
        GoNativeInputProbe {
            request_id: good.execution_id.clone(),
            ..good.clone()
        },
        GoNativeInputProbe {
            command_id: good.execution_id.clone(),
            ..good.clone()
        },
        GoNativeInputProbe {
            command_id: id(0),
            ..good.clone()
        },
        GoNativeInputProbe {
            execution_id: String::new(),
            ..good.clone()
        },
        GoNativeInputProbe {
            dispatch_attempt: 0,
            ..good.clone()
        },
        GoNativeInputProbe {
            dispatch_attempt: i32::MAX as u32 + 1,
            ..good.clone()
        },
        GoNativeInputProbe {
            execution_generation: 0,
            ..good.clone()
        },
    ] {
        assert!(!valid_probe(&bad), "{bad:?}");
    }
    assert!(valid_probe(&GoNativeInputProbe {
        dispatch_attempt: i32::MAX as u32,
        execution_generation: u64::MAX,
        ..good
    }));
}

#[test]
fn readiness_reply_rejects_unknown_status_and_wrong_offer_shape() {
    for number in [0, -1, 6, i32::MAX] {
        let mut bad = reply(Status::ProbeBusy, String::new());
        bad.status = number;
        assert!(!valid_reply(&bad));
    }
    for status in [
        Status::ProbeReady,
        Status::DeliveryBusy,
        Status::DeliveryStale,
    ] {
        for bad in [
            String::new(),
            id(0),
            id(0xbb).to_uppercase(),
            probe().request_id,
            COMMAND.into(),
            EXECUTION.into(),
        ] {
            assert!(!valid_reply(&reply(status, bad)));
        }
    }
    for status in [Status::ProbeBusy, Status::ProbeStale] {
        assert!(!valid_reply(&reply(status, id(0xbb))));
    }
    let mut bad = reply(Status::ProbeBusy, String::new());
    bad.correlation = Some(GoNativeInputProbe::default());
    assert!(!valid_reply(&bad));
    bad.correlation = None;
    assert!(!valid_reply(&bad));
}

#[test]
fn readiness_delivery_rejects_cross_kind_and_empty_body() {
    let b = binding("opencode");
    let mut absent_body = native_input(&b);
    let Some(command::Kind::GoNativeInput(value)) = &mut absent_body.kind else {
        unreachable!()
    };
    let mut empty_body = value.clone();
    empty_body.input.as_mut().unwrap().content.clear();
    value.input = None;
    for command in [
        native_start(&b),
        native_steer(&b),
        native_compact(&b),
        native_command(command::Kind::DeliverInput(input(&b))),
        native_command(command::Kind::GoNativeInput(empty_body)),
        absent_body,
        Command::default(),
    ] {
        let (control, ipc) = deliveries(command);
        assert!(!valid_control_delivery(&control));
        assert!(!valid_ipc_delivery(&ipc));
    }
}

#[test]
fn readiness_delivery_requires_exact_correlation_and_independent_offer() {
    let good = probe();
    let (control, ipc) = deliveries(native_input(&binding("opencode")));
    for bad in [
        None,
        Some(GoNativeInputProbe {
            command_id: id(0xcc),
            ..good.clone()
        }),
        Some(GoNativeInputProbe {
            execution_id: id(0xcc),
            ..good.clone()
        }),
        Some(GoNativeInputProbe {
            dispatch_attempt: ATTEMPT + 1,
            ..good.clone()
        }),
        Some(GoNativeInputProbe {
            execution_generation: GENERATION + 1,
            ..good.clone()
        }),
    ] {
        let control = GoNativeInputDelivery {
            correlation: bad.clone(),
            ..control.clone()
        };
        let ipc = ipc::GoNativeInputDelivery {
            correlation: bad,
            ..ipc.clone()
        };
        assert!(!valid_control_delivery(&control));
        assert!(!valid_ipc_delivery(&ipc));
    }
    for offer_id in [
        String::new(),
        id(0),
        id(0xbb).to_uppercase(),
        good.request_id,
        good.command_id,
        good.execution_id,
    ] {
        let control = GoNativeInputDelivery {
            offer_id: offer_id.clone(),
            ..control.clone()
        };
        let ipc = ipc::GoNativeInputDelivery {
            offer_id,
            ..ipc.clone()
        };
        assert!(!valid_control_delivery(&control));
        assert!(!valid_ipc_delivery(&ipc));
    }
}

#[test]
fn readiness_delivery_preserves_inner_binding_file_and_size_validation() {
    let b = binding("opencode");
    let mut with_attachment = native_input(&b);
    let Some(command::Kind::GoNativeInput(operation)) = &mut with_attachment.kind else {
        unreachable!()
    };
    let reference = attachment();
    operation
        .input
        .as_mut()
        .unwrap()
        .content
        .push(ContentBlock {
            block: Some(content_block::Block::Attachment(reference.clone())),
        });
    let (control, mut ipc) = deliveries(with_attachment);
    assert!(valid_control_delivery(&control));
    assert!(!valid_ipc_delivery(&ipc));
    let delivery = ipc.delivery.as_mut().unwrap();
    delivery
        .deliver
        .as_mut()
        .unwrap()
        .files
        .push(ipc::LocalFile {
            path: "/tmp/mock.txt".into(),
            name: reference.name,
            mime: reference.mime,
            size: reference.size,
            image: reference.image,
        });
    assert!(valid_ipc_delivery(&ipc));
    let mut wrong_file = ipc.clone();
    wrong_file
        .delivery
        .as_mut()
        .unwrap()
        .deliver
        .as_mut()
        .unwrap()
        .files[0]
        .size += 1;
    assert!(!valid_ipc_delivery(&wrong_file));
    ipc.delivery.as_mut().unwrap().binding = Some(binding("pi"));
    assert!(!valid_ipc_delivery(&ipc));

    let mut bad_enum = b.clone();
    bad_enum.pricing = i32::MAX;
    let (control, ipc) = deliveries(native_input(&bad_enum));
    assert!(!valid_control_delivery(&control));
    assert!(!valid_ipc_delivery(&ipc));

    for size in [
        MAX_INPUT_TEXT_BYTES,
        MAX_INPUT_TEXT_BYTES + 1,
        MAX_MESSAGE_BYTES,
    ] {
        let mut prompt = input(&b);
        prompt.content[0].block = Some(content_block::Block::Text(TextBlock {
            text: "x".repeat(size),
        }));
        let (control, ipc) = deliveries(native_command(command::Kind::GoNativeInput(
            GoNativeInput {
                binding: Some(b.clone()),
                input: Some(prompt),
            },
        )));
        assert_eq!(
            valid_control_delivery(&control),
            size == MAX_INPUT_TEXT_BYTES
        );
        assert_eq!(valid_ipc_delivery(&ipc), size == MAX_INPUT_TEXT_BYTES);
    }
}

#[test]
fn release_supports_readiness_on_negotiated_links() {
    let both = [
        CAPABILITY_GO_NATIVE_EXECUTION_V1.into(),
        CAPABILITY_GO_NATIVE_INPUT_READY_V1.into(),
    ];
    assert!(input_readiness_capability(
        ReleaseGates::RELEASE,
        true,
        true,
        &both,
        &both
    ));
    assert!(!IPC_CAPABILITIES.contains(&CAPABILITY_GO_NATIVE_INPUT_READY_V1));
}

#[cfg(feature = "test-seams")]
#[test]
fn readiness_requires_both_capabilities_on_each_current_channel() {
    let gate = ReleaseGates::tests_with_go_native_execution();
    let both = [
        CAPABILITY_GO_NATIVE_EXECUTION_V1.into(),
        CAPABILITY_GO_NATIVE_INPUT_READY_V1.into(),
    ];
    assert!(!input_readiness_capability(
        ReleaseGates::tests_without_go_native_execution(),
        true,
        true,
        &both,
        &both
    ));
    assert!(input_readiness_capability(gate, true, true, &both, &both));
    assert!(!input_readiness_capability(gate, false, true, &both, &both));
    assert!(!input_readiness_capability(gate, true, false, &both, &both));
    for incomplete in [&both[..0], &both[..1], &both[1..]] {
        assert!(!input_readiness_capability(
            gate, true, true, incomplete, &both
        ));
        assert!(!input_readiness_capability(
            gate, true, true, &both, incomplete
        ));
    }
}

#[test]
fn readiness_renewal_preserves_inner_wire_bytes_and_redacts_correlation() {
    let command = native_input(&binding("opencode"));
    let original = command.encode_to_vec();
    let (mut control, mut ipc) = deliveries(command);
    let mut previous_bytes = Vec::new();
    for (request, offer) in [(0xaa, 0xbb), (0xcc, 0xdd)] {
        let correlation = GoNativeInputProbe {
            request_id: id(request),
            ..probe()
        };
        control.correlation = Some(correlation.clone());
        control.offer_id = id(offer);
        ipc.correlation = Some(correlation.clone());
        ipc.offer_id = id(offer);
        let control_bytes = control.encode_to_vec();
        assert_ne!(control_bytes, previous_bytes);
        previous_bytes = control_bytes.clone();
        let decoded = GoNativeInputDelivery::decode(control_bytes.as_slice()).unwrap();
        assert!(valid_control_delivery(&decoded));
        assert_eq!(decoded.command.unwrap().encode_to_vec(), original);
        let decoded = ipc::GoNativeInputDelivery::decode(ipc.encode_to_vec().as_slice()).unwrap();
        assert!(valid_ipc_delivery(&decoded));
        assert_eq!(
            decoded
                .delivery
                .unwrap()
                .deliver
                .unwrap()
                .command
                .unwrap()
                .encode_to_vec(),
            original
        );

        let reply = GoNativeInputReadinessReply {
            go_native_input_reconcile_v1: None,
            correlation: Some(correlation.clone()),
            status: Status::ProbeReady as i32,
            offer_id: id(offer),
        };
        let control_probe = ControlDown {
            msg: Some(control_down::Msg::GoNativeInputProbe(correlation.clone())),
        };
        let ipc_probe = ControlToSupervisor {
            msg: Some(control_to_supervisor::Msg::GoNativeInputProbe(correlation)),
        };
        let control_reply = ControlUp {
            msg: Some(control_up::Msg::GoNativeInputReadinessReply(reply.clone())),
        };
        let ipc_reply = SupervisorToControl {
            msg: Some(supervisor_to_control::Msg::GoNativeInputReadinessReply(
                reply,
            )),
        };
        let control_frame = ControlDown {
            msg: Some(control_down::Msg::GoNativeInputDelivery(control.clone())),
        };
        let ipc_frame = ControlToSupervisor {
            msg: Some(control_to_supervisor::Msg::GoNativeInputDelivery(
                ipc.clone(),
            )),
        };
        let debug = format!(
            "{control_probe:?} {ipc_probe:?} {control_reply:?} {ipc_reply:?} {control_frame:?} {ipc_frame:?}"
        );
        assert!(debug.contains("GoNativeInputDelivery"));
        for hidden in [
            id(request).as_str(),
            id(offer).as_str(),
            COMMAND,
            EXECUTION,
            "Synthetic input",
        ] {
            assert!(!debug.contains(hidden));
        }
    }
}
