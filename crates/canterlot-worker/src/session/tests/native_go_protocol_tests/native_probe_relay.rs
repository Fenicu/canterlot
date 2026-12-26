use super::*;
use crate::supervisor::ipc::{read_message, write_message};
use canterlot_proto::{
    go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1 as READY,
    worker::{
        ipc::{
            ControlToSupervisor, SupervisorToControl, control_to_supervisor, supervisor_to_control,
        },
        v1::{GoNativeInputProbe, GoNativeInputReadinessReply, GoNativeInputReadinessStatus},
    },
};

#[tokio::test(flavor = "current_thread")]
async fn negotiated_probe_round_trips_through_current_worker_links() {
    let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
        generation: Uuid::parse_str(&id(0x14)).unwrap(),
        capabilities: vec![
            CAP.into(),
            READY.into(),
            CAPABILITY_DATA_INCARNATION_V1.into(),
        ],
        ..Default::default()
    })
    .await;
    let _profile = configure_native(&mut hub.config);
    let data_dir = hub.config.data_dir.clone();
    let (socket, mut peer) = tokio::net::UnixStream::pair().unwrap();
    socket.writable().await.unwrap();
    let start = native_command();
    let probe = GoNativeInputProbe {
        request_id: id(0x77),
        command_id: id(0x78),
        dispatch_attempt: ATTEMPT,
        execution_id: start.execution_id.clone(),
        execution_generation: start.execution_generation,
    };
    let mut worker = Worker::new(hub.config.clone(), store)
        .with_release_gates(ReleaseGates::tests_with_go_native_execution());
    worker.install_test_actor = Some(Box::new(move |manager| {
        crate::exec::install_probe_test_actor(
            manager,
            start,
            socket,
            vec![CAP.into(), READY.into()],
        );
    }));
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_live(&mut state).await;
    let hello = next_hello(&mut hub).await;
    hub.send(ControlDown {
        msg: Some(control_down::Msg::GoNativeInputProbe(probe.clone())),
    })
    .await;
    let received = tokio::time::timeout(
        Duration::from_secs(5),
        read_message::<ControlToSupervisor, _>(&mut peer),
    )
    .await;
    if received.is_err() {
        stop.send_replace(true);
        join.await.unwrap().unwrap();
        panic!("negotiated worker did not forward readiness probe to current actor IPC");
    }
    assert!(hello.optional_capabilities.iter().any(|cap| cap == READY));
    assert_eq!(
        received.unwrap().unwrap().msg,
        Some(control_to_supervisor::Msg::GoNativeInputProbe(
            probe.clone()
        ))
    );
    let reply = GoNativeInputReadinessReply {
        correlation: Some(probe.clone()),
        status: GoNativeInputReadinessStatus::ProbeReady as i32,
        offer_id: id(0x79),
    };
    for frame in [
        GoNativeInputReadinessReply {
            correlation: None,
            ..reply.clone()
        },
        GoNativeInputReadinessReply {
            status: GoNativeInputReadinessStatus::DeliveryBusy as i32,
            ..reply.clone()
        },
        GoNativeInputReadinessReply {
            correlation: Some(GoNativeInputProbe {
                execution_generation: probe.execution_generation + 1,
                ..probe.clone()
            }),
            ..reply.clone()
        },
        reply.clone(),
    ] {
        write_message(
            &mut peer,
            &SupervisorToControl {
                msg: Some(supervisor_to_control::Msg::GoNativeInputReadinessReply(
                    frame,
                )),
            },
        )
        .await
        .unwrap();
    }
    let observed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let support::Observed::Control(message) = hub.event().await
                && let Some(control_up::Msg::GoNativeInputReadinessReply(reply)) = message.msg
            {
                break reply;
            }
        }
    })
    .await
    .expect("negotiated readiness reply");
    assert_eq!(observed, reply);
    stop.send_replace(true);
    join.await.unwrap().unwrap();
    let store = WorkerStore::open(&data_dir).unwrap();
    assert!(
        store
            .inbox_command(&probe.command_id, probe.dispatch_attempt)
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn readiness_probe_requires_both_capabilities_on_accepted_control() {
    for accepted in [CAP, READY] {
        let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
            generation: Uuid::parse_str(&id(0x14)).unwrap(),
            capabilities: vec![accepted.into(), CAPABILITY_DATA_INCARNATION_V1.into()],
            ..Default::default()
        })
        .await;
        let _profile = configure_native(&mut hub.config);
        let (socket, mut peer) = tokio::net::UnixStream::pair().unwrap();
        socket.writable().await.unwrap();
        let start = native_command();
        let probe = GoNativeInputProbe {
            request_id: id(0x77),
            command_id: id(0x78),
            dispatch_attempt: ATTEMPT,
            execution_id: start.execution_id.clone(),
            execution_generation: start.execution_generation,
        };
        let mut worker = Worker::new(hub.config.clone(), store)
            .with_release_gates(ReleaseGates::tests_with_go_native_execution());
        worker.install_test_actor = Some(Box::new(move |manager| {
            crate::exec::install_probe_test_actor(
                manager,
                start,
                socket,
                vec![CAP.into(), READY.into()],
            );
        }));
        let mut state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        wait_live(&mut state).await;
        let hello = next_hello(&mut hub).await;
        assert!(hello.optional_capabilities.iter().any(|cap| cap == READY));
        hub.send(ControlDown {
            msg: Some(control_down::Msg::GoNativeInputProbe(probe)),
        })
        .await;
        let command = native_command();
        let command_id = command.command_id.clone();
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(command)),
        })
        .await;
        assert!(!rejection(&mut hub, &command_id, ATTEMPT).await.0);
        stop.send_replace(true);
        join.await.unwrap().unwrap();
        assert!(
            read_message::<ControlToSupervisor, _>(&mut peer)
                .await
                .is_err()
        );
    }
}
