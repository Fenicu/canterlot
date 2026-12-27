use super::*;
use crate::supervisor::ipc::{read_message, write_message};
use canterlot_proto::{
    go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1 as READY,
    worker::{
        ipc::{
            ControlToSupervisor, SupervisorToControl, control_to_supervisor, supervisor_to_control,
        },
        v1::{
            ContentBlock, DeliverInput, GoNativeInput, GoNativeInputDelivery, GoNativeInputProbe,
            GoNativeInputReadinessReply, GoNativeInputReadinessStatus, StopExecution, TextBlock,
            content_block,
        },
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
            None,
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
        go_native_input_reconcile_v1: None,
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

#[cfg(feature = "fault-injection")]
#[tokio::test(flavor = "current_thread")]
async fn g2_634_independent_ready_replies_share_original_control_without_loss() {
    use crate::fault_injection::{NativeReadinessStage, SessionProbe};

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
    let [first_start, second_start] = [0x30, 0x50].map(|base| {
        let mut start = native_command();
        start.command_id = id(base);
        start.execution_id = id(base + 1);
        start.execution_generation = u64::from(base);
        let Some(command::Kind::GoNativeStart(operation)) = &mut start.kind else {
            unreachable!();
        };
        operation.start.as_mut().unwrap().conversation_id = id(base + 2);
        start
    });
    let (first_start, first) = prepared_input(&hub.config, first_start, 0x34);
    let (second_start, second) = prepared_input(&hub.config, second_start, 0x54);
    let first_journal = Uuid::now_v7();
    let second_journal = Uuid::now_v7();
    let (first_socket, mut first_peer) = tokio::net::UnixStream::pair().unwrap();
    let (second_socket, mut second_peer) = tokio::net::UnixStream::pair().unwrap();
    first_socket.writable().await.unwrap();
    second_socket.writable().await.unwrap();

    let trace = SessionProbe::default();
    let mut worker = Worker::new(hub.config.clone(), store)
        .with_release_gates(ReleaseGates::tests_with_go_native_execution())
        .with_session_probe(trace.clone());
    let (resume, paused) = tokio::sync::mpsc::channel(1);
    worker.pause_test_readiness = Some(paused);
    let retained_store = worker.store.client();
    let actors = [
        (first_start, first_socket, first_journal),
        (second_start, second_socket, second_journal),
    ];
    let owners = actors
        .each_ref()
        .map(|(start, _, journal)| (start.clone(), *journal));
    worker.install_test_actor = Some(Box::new(move |manager| {
        for (start, socket, journal) in actors {
            crate::exec::install_probe_test_actor(
                manager,
                start,
                socket,
                vec![CAP.into(), READY.into()],
                Some(journal),
            );
        }
    }));
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_live(&mut state).await;
    for (start, journal) in owners {
        seed_attached_owner(retained_store.clone(), start, journal).await;
    }
    let hello = next_hello(&mut hub).await;
    let data = next_data_hello(&mut hub).await;
    assert!(hello.optional_capabilities.iter().any(|cap| cap == READY));
    assert!(!hello.optional_capabilities.iter().any(|cap| cap == AUDIT));
    assert_eq!(hello.connection_id, data.connection_id);
    assert_eq!(
        data.data_incarnation.as_deref(),
        Some(support::TEST_DATA_INCARNATION)
    );

    let first_probe = first.correlation.clone().unwrap();
    let second_probe = second.correlation.clone().unwrap();
    send_probe(&mut hub, first_probe.clone()).await;
    send_probe(&mut hub, second_probe.clone()).await;
    assert_eq!(
        next_ipc(&mut first_peer).await,
        control_to_supervisor::Msg::GoNativeInputProbe(first_probe.clone())
    );
    assert_eq!(
        next_ipc(&mut second_peer).await,
        control_to_supervisor::Msg::GoNativeInputProbe(second_probe.clone())
    );

    // Оба актора получают свои ответы, пока поток Ready ещё не читает очередь.
    // Эхо с чужой корреляцией не должно расходовать ожидаемый ответ актора.
    let mut publications = Vec::new();
    for (peer, own, foreign) in [
        (&mut first_peer, &first, &second),
        (&mut second_peer, &second, &first),
    ] {
        let ready = GoNativeInputReadinessStatus::ProbeReady;
        reply_to_offer(peer, foreign, ready).await;
        reply_to_offer(peer, own, ready).await;
        let request = &own.correlation.as_ref().unwrap().request_id;
        publications.push(
            tokio::time::timeout(Duration::from_secs(5), trace.readiness_publication(request))
                .await
                .expect("matched reply must reach the publication step"),
        );
    }
    let ordinary = Command {
        command_id: id(0x70),
        dispatch_attempt: ATTEMPT,
        execution_id: id(0x71),
        execution_generation: 1,
        kind: Some(command::Kind::StopExecution(StopExecution::default())),
    };
    let ordinary_id = ordinary.command_id.clone();
    hub.send(ControlDown {
        msg: Some(control_down::Msg::Command(ordinary)),
    })
    .await;
    super::super::wait_command_stored(&mut hub, &ordinary_id).await;
    drop(resume);
    let queued = [NativeReadinessStage::ReplyQueued; 2];
    if publications != queued {
        drop(retained_store);
        stop.send_replace(true);
        join.await.unwrap().unwrap();
        assert_eq!(
            publications, queued,
            "matched replies for distinct executions must both queue"
        );
        return;
    }
    for delivery in [&first, &second] {
        assert_eq!(
            next_readiness_reply(&mut hub).await,
            readiness_reply(delivery, GoNativeInputReadinessStatus::ProbeReady),
        );
    }
    for (own, foreign) in [(&first, &second), (&second, &first)] {
        let crossed = GoNativeInputDelivery {
            offer_id: foreign.offer_id.clone(),
            ..own.clone()
        };
        assert!(canterlot_proto::go_native_input_readiness::valid_control_delivery(&crossed));
        send_delivery(&mut hub, crossed).await;
    }
    let renewed = GoNativeInputDelivery {
        correlation: Some(GoNativeInputProbe {
            request_id: id(0x62),
            ..first_probe
        }),
        offer_id: id(0x63),
        ..first.clone()
    };
    ready_offer(&mut hub, &mut first_peer, &renewed).await;
    send_delivery(&mut hub, first).await;
    for (delivery, peer) in [(&renewed, &mut first_peer), (&second, &mut second_peer)] {
        send_delivery(&mut hub, delivery.clone()).await;
        expect_delivery(peer, delivery).await;
    }
    assert_eq!(trace.data_attaches(), 1);
    assert_eq!(*state.borrow(), SessionState::Live);
    drop(retained_store);
    stop.send_replace(true);
    join.await.unwrap().unwrap();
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
                None,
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

#[tokio::test(flavor = "current_thread")]
async fn g2_498_exact_ready_offer_delivers_immutable_input_once() {
    exercise_input_ingress(InputIngress::ExactOffer).await;
}

#[tokio::test(flavor = "current_thread")]
async fn g2_498_wrong_offer_and_stale_generation_have_no_effect() {
    exercise_input_ingress(InputIngress::ForeignOffer).await;
}

#[tokio::test(flavor = "current_thread")]
async fn g2_498_bare_native_input_cannot_acquire_a_receipt_on_control() {
    exercise_input_ingress(InputIngress::Bare).await;
}

#[tokio::test(flavor = "current_thread")]
async fn g2_498_renewal_ignores_old_replies_and_preserves_receipt() {
    exercise_input_ingress(InputIngress::Renewal).await;
}

enum InputIngress {
    ExactOffer,
    ForeignOffer,
    Bare,
    Renewal,
}

fn prepared_input(
    config: &crate::config::WorkerConfig,
    mut start: Command,
    slot: u8,
) -> (Command, GoNativeInputDelivery) {
    let data_dir = &config.data_dir;
    let Some(command::Kind::GoNativeStart(operation)) = &mut start.kind else {
        unreachable!();
    };
    operation.start.as_mut().unwrap().native_conversation_id = "ses_mock".into();
    let binding = operation.binding.as_mut().unwrap();
    binding.target_machine_id = config.machine_id.to_string();
    binding.restore_generation = config.restore_generation.to_string();
    binding.native_profile_id =
        crate::machine::go_native::read_persisted_native_identity(data_dir, "open-launch")
            .unwrap()
            .native_profile_id;
    {
        let source = crate::go_profiles::GoProfiles::new(data_dir)
            .acquire("reader-open")
            .unwrap();
        binding.source_profile_id = source.profile_id().into();
        binding.source_binding_revision = source.binding_revision().into();
    }
    let input = Command {
        command_id: id(slot + 2),
        kind: Some(command::Kind::GoNativeInput(GoNativeInput {
            binding: Some(binding.clone()),
            input: Some(DeliverInput {
                conversation_id: operation.start.as_ref().unwrap().conversation_id.clone(),
                input_id: id(slot),
                content: vec![ContentBlock {
                    block: Some(content_block::Block::Text(TextBlock {
                        text: "Synthetic readiness payload".into(),
                    })),
                }],
                ..Default::default()
            }),
        })),
        ..start.clone()
    };
    let probe = GoNativeInputProbe {
        request_id: id(slot + 1),
        command_id: input.command_id.clone(),
        dispatch_attempt: input.dispatch_attempt,
        execution_id: input.execution_id.clone(),
        execution_generation: input.execution_generation,
    };
    let delivery = GoNativeInputDelivery {
        correlation: Some(probe.clone()),
        offer_id: id(slot + 3),
        command: Some(input),
    };
    (start, delivery)
}

async fn exercise_input_ingress(case: InputIngress) {
    use canterlot_proto::go_native_input_readiness::{valid_control_delivery, valid_ipc_delivery};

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
    let (start, delivery) = prepared_input(&hub.config, native_command(), 0x76);
    let input = delivery.command.clone().unwrap();
    let probe = delivery.correlation.clone().unwrap();
    assert!(valid_control_delivery(&delivery));

    let owned_start = start.clone();
    let start_id = start.command_id.clone();
    let journal = Uuid::now_v7();
    let (owner_setup, retained_store) = tokio::sync::oneshot::channel();
    let (socket, mut peer) = tokio::net::UnixStream::pair().unwrap();
    socket.writable().await.unwrap();
    let mut worker = Worker::new(hub.config.clone(), store)
        .with_release_gates(ReleaseGates::tests_with_go_native_execution());
    worker.install_test_actor = Some(Box::new(move |manager| {
        let store = crate::exec::install_probe_test_actor(
            manager,
            start,
            socket,
            vec![CAP.into(), READY.into()],
            Some(journal),
        );
        assert!(owner_setup.send(store).is_ok());
    }));
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_live(&mut state).await;
    let retained_store = retained_store.await.unwrap();
    seed_attached_owner(retained_store.clone(), owned_start, journal).await;
    let hello = next_hello(&mut hub).await;
    assert!(hello.optional_capabilities.iter().any(|cap| cap == READY));

    if matches!(case, InputIngress::Bare) {
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(input.clone())),
        })
        .await;
        // Следующая команда проходит через ту же упорядоченную очередь Control.
        let barrier = Command {
            command_id: id(0x81),
            execution_id: id(0x82),
            kind: Some(command::Kind::StopExecution(StopExecution::default())),
            ..input.clone()
        };
        let barrier_id = barrier.command_id.clone();
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(barrier)),
        })
        .await;
        super::super::wait_command_stored(&mut hub, &barrier_id).await;
    } else {
        ready_offer(&mut hub, &mut peer, &delivery).await;

        let other_offer = GoNativeInputDelivery {
            offer_id: id(0x7a),
            ..delivery.clone()
        };
        let other_generation = GoNativeInputDelivery {
            correlation: Some(GoNativeInputProbe {
                execution_generation: probe.execution_generation + 1,
                ..probe.clone()
            }),
            command: Some(Command {
                execution_generation: input.execution_generation + 1,
                ..input.clone()
            }),
            ..delivery.clone()
        };
        for foreign in [other_offer, other_generation] {
            assert!(valid_control_delivery(&foreign));
            send_delivery(&mut hub, foreign).await;
        }
    }

    let mut deliveries = Vec::new();
    if matches!(case, InputIngress::ExactOffer | InputIngress::Renewal) {
        send_delivery(&mut hub, delivery.clone()).await;
        // Следующая проба может отозвать предложение, поэтому сначала читаем выдачу.
        deliveries.push(expect_delivery(&mut peer, &delivery).await);
        send_delivery(&mut hub, delivery.clone()).await;
    }
    if matches!(case, InputIngress::Renewal) {
        let first = read_receipt(&retained_store, &input).await;
        assert!(first.is_some());
        // Первый ответ потерян. Новое предложение даёт право только на сверку
        // той же команды с прежней квитанцией, сохраняя признак возможной передачи.
        let renewal = GoNativeInputDelivery {
            correlation: Some(GoNativeInputProbe {
                request_id: id(0x84),
                ..probe.clone()
            }),
            offer_id: id(0x85),
            ..delivery.clone()
        };
        ready_offer(&mut hub, &mut peer, &renewal).await;
        send_delivery(&mut hub, delivery.clone()).await;
        send_delivery(&mut hub, renewal.clone()).await;
        expect_delivery(&mut peer, &renewal).await;
        reply_to_offer(
            &mut peer,
            &delivery,
            GoNativeInputReadinessStatus::DeliveryStale,
        )
        .await;
        reply_to_offer(
            &mut peer,
            &renewal,
            GoNativeInputReadinessStatus::DeliveryBusy,
        )
        .await;
        assert_eq!(
            next_readiness_reply(&mut hub).await,
            readiness_reply(&renewal, GoNativeInputReadinessStatus::DeliveryBusy)
        );
        assert_eq!(read_receipt(&retained_store, &input).await, first);
        let command_id = input.command_id.clone();
        retained_store
            .call(move |slot| {
                crate::exec::open(slot)?.mark_terminal(&command_id, ATTEMPT)?;
                Ok(())
            })
            .await
            .unwrap();
        let historical = GoNativeInputDelivery {
            correlation: Some(GoNativeInputProbe {
                request_id: id(0x86),
                ..probe.clone()
            }),
            offer_id: id(0x87),
            ..delivery.clone()
        };
        ready_offer(&mut hub, &mut peer, &historical).await;
        send_delivery(&mut hub, historical).await;

        // Сначала проходим границу очереди для терминальной квитанции.
        // Затем повторяем проверку после очистки её содержимого и индекса.
        let forgotten = GoNativeInputDelivery {
            correlation: Some(GoNativeInputProbe {
                request_id: id(0x88),
                ..probe.clone()
            }),
            offer_id: id(0x89),
            ..delivery.clone()
        };
        ready_offer(&mut hub, &mut peer, &forgotten).await;
        let execution = input.execution_id.clone();
        let command_id = input.command_id.clone();
        retained_store
            .call(move |slot| {
                let store = crate::exec::open(slot)?;
                assert_eq!(store.forget_receipts(&[execution], &start_id)?, 1);
                assert!(store.inbox_command(&command_id, ATTEMPT)?.is_none());
                Ok(())
            })
            .await
            .unwrap();
        send_delivery(&mut hub, forgotten).await;
    }

    // Следующая проба подтверждает продвижение того же Control и IPC.
    let barrier = GoNativeInputProbe {
        request_id: id(0x7b),
        command_id: id(0x7c),
        ..probe
    };
    send_probe(&mut hub, barrier.clone()).await;
    let mut unwrapped = Vec::new();
    loop {
        match next_ipc(&mut peer).await {
            control_to_supervisor::Msg::GoNativeInputProbe(observed) => {
                assert_eq!(observed, barrier);
                break;
            }
            control_to_supervisor::Msg::GoNativeInputDelivery(frame) => deliveries.push(frame),
            control_to_supervisor::Msg::GoNativeDeliver(frame) => unwrapped.push(frame),
            other => panic!("unexpected IPC frame before barrier: {other:?}"),
        }
    }

    drop(retained_store);
    stop.send_replace(true);
    join.await.unwrap().unwrap();
    let store = WorkerStore::open(&data_dir).unwrap();
    if matches!(case, InputIngress::ExactOffer | InputIngress::Renewal) {
        assert!(unwrapped.is_empty());
        assert_eq!(deliveries.len(), 1, "one wrapped Input before IPC barrier");
        let frame = deliveries.pop().unwrap();
        assert!(valid_ipc_delivery(&frame));
        assert_eq!(frame.correlation, delivery.correlation);
        assert_eq!(frame.offer_id, delivery.offer_id);
        let inner = frame.delivery.unwrap().deliver.unwrap();
        assert_eq!(inner.command, Some(input));
        assert!(inner.files.is_empty());
        if matches!(case, InputIngress::Renewal) {
            assert!(
                store
                    .command_state(&delivery.command.unwrap().command_id)
                    .unwrap()
                    .is_none()
            );
        }
    } else {
        let receipt = store.inbox_command(&input.command_id, ATTEMPT).unwrap();
        let handoff = store.native_handoff_reserved(&input.command_id, ATTEMPT);
        assert_eq!(
            (
                deliveries.len(),
                unwrapped.len(),
                receipt.is_some(),
                handoff
            ),
            (0, 0, false, false),
            "unissued Input reached worker effects (wrapped, unwrapped, receipt, handoff)"
        );
    }
}

async fn expect_delivery(
    peer: &mut tokio::net::UnixStream,
    expected: &GoNativeInputDelivery,
) -> canterlot_proto::worker::ipc::GoNativeInputDelivery {
    let control_to_supervisor::Msg::GoNativeInputDelivery(frame) = next_ipc(peer).await else {
        panic!("live offer did not deliver a wrapped Input");
    };
    assert_eq!(frame.correlation, expected.correlation);
    assert_eq!(frame.offer_id, expected.offer_id);
    assert_eq!(
        frame
            .delivery
            .as_ref()
            .and_then(|frame| frame.deliver.as_ref())
            .and_then(|frame| frame.command.as_ref()),
        expected.command.as_ref()
    );
    frame
}

async fn read_receipt(store: &crate::session_store::StoreClient, input: &Command) -> Option<u64> {
    let command = input.clone();
    store
        .call(move |slot| {
            let store = crate::exec::open(slot)?;
            assert!(store.native_handoff_reserved(&command.command_id, command.dispatch_attempt));
            Ok(store.native_pending_inbox_seq(&command.command_id, command.dispatch_attempt))
        })
        .await
        .unwrap()
}

fn readiness_reply(
    delivery: &GoNativeInputDelivery,
    status: GoNativeInputReadinessStatus,
) -> GoNativeInputReadinessReply {
    GoNativeInputReadinessReply {
        go_native_input_reconcile_v1: None,
        correlation: delivery.correlation.clone(),
        status: status as i32,
        offer_id: delivery.offer_id.clone(),
    }
}

async fn reply_to_offer(
    peer: &mut tokio::net::UnixStream,
    delivery: &GoNativeInputDelivery,
    status: GoNativeInputReadinessStatus,
) {
    write_message(
        peer,
        &SupervisorToControl {
            msg: Some(supervisor_to_control::Msg::GoNativeInputReadinessReply(
                readiness_reply(delivery, status),
            )),
        },
    )
    .await
    .unwrap();
}

pub(super) async fn next_readiness_reply(
    hub: &mut support::ProtocolHub,
) -> GoNativeInputReadinessReply {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let support::Observed::Control(message) = hub.event().await
                && let Some(control_up::Msg::GoNativeInputReadinessReply(reply)) = message.msg
            {
                return reply;
            }
        }
    })
    .await
    .expect("exact IPC readiness reply must reach Control")
}

async fn ready_offer(
    hub: &mut support::ProtocolHub,
    peer: &mut tokio::net::UnixStream,
    delivery: &GoNativeInputDelivery,
) {
    let probe = delivery.correlation.clone().unwrap();
    send_probe(hub, probe.clone()).await;
    assert_eq!(
        next_ipc(peer).await,
        control_to_supervisor::Msg::GoNativeInputProbe(probe)
    );
    let status = GoNativeInputReadinessStatus::ProbeReady;
    reply_to_offer(peer, delivery, status).await;
    assert_eq!(
        next_readiness_reply(hub).await,
        readiness_reply(delivery, status)
    );
}

async fn send_probe(hub: &mut support::ProtocolHub, probe: GoNativeInputProbe) {
    hub.send(ControlDown {
        msg: Some(control_down::Msg::GoNativeInputProbe(probe)),
    })
    .await;
}

async fn send_delivery(hub: &mut support::ProtocolHub, delivery: GoNativeInputDelivery) {
    hub.send(ControlDown {
        msg: Some(control_down::Msg::GoNativeInputDelivery(delivery)),
    })
    .await;
}

async fn next_ipc(peer: &mut tokio::net::UnixStream) -> control_to_supervisor::Msg {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = read_message::<ControlToSupervisor, _>(peer)
                .await
                .unwrap()
                .msg
                .unwrap();
            // Закреплённый журнал может запросить повтор при подключении Control.
            if !matches!(frame, control_to_supervisor::Msg::ShipFrom(_)) {
                break frame;
            }
        }
    })
    .await
    .expect("IPC progress barrier")
}

pub(super) async fn seed_attached_owner(
    store: crate::session_store::StoreClient,
    start: Command,
    journal: Uuid,
) {
    use crate::store::{Accept, NativeGoLocalOptInAuthorized};
    use canterlot_proto::worker::ipc::{Ownership, OwnershipPhase};

    store
        .call(move |slot| {
            let store = crate::exec::open(slot)?;
            let admission = store
                .activate_native_go_local_opt_in(NativeGoLocalOptInAuthorized::for_test())?
                .admission()
                .unwrap();
            assert!(matches!(
                store.accept_native_command_authorized(&start, admission, true)?,
                Accept::Stored { .. }
            ));
            let Some(command::Kind::GoNativeStart(operation)) = &start.kind else {
                unreachable!();
            };
            assert!(store.reserve_native_start_preparation(&start, admission)?);
            let mut owner = Ownership {
                exec_dir: store
                    .data_dir()
                    .join("executions")
                    .join(&start.execution_id)
                    .to_str()
                    .unwrap()
                    .to_owned(),
                execution_id: start.execution_id.clone(),
                generation: start.execution_generation,
                conversation_id: operation.start.as_ref().unwrap().conversation_id.clone(),
                phase: OwnershipPhase::Spawning as i32,
                go_native_binding: operation.binding.clone(),
                ..Default::default()
            };
            store.append_native_ownership_authorized(owner.clone(), admission)?;
            owner.phase = OwnershipPhase::Attached as i32;
            owner.sj_journal_id = journal.to_string();
            store.update_ownership(owner)?;
            assert!(store.reserve_native_handoff(&start, admission)?.is_some());
            store.mark_terminal(&start.command_id, start.dispatch_attempt)?;
            Ok(())
        })
        .await
        .unwrap();
}
