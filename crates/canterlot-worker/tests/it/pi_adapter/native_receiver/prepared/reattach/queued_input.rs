use super::*;
use canterlot_proto::go_native_input_readiness::{valid_ipc_delivery, valid_reply};
use tokio::{io::AsyncWriteExt, net::UnixListener};
use v1::GoNativeInputReadinessStatus as Status;

const FIRST: &str = "First fixture prompt";
const SECOND: &str = "Second fixture prompt";

fn fixture() -> (Bench, Local, UnixListener) {
    let mut script = String::new();
    for message in [FIRST, SECOND] {
        use std::fmt::Write as _;
        writeln!(
            script,
            "> {}\n{}\n{}\n{}",
            json!({"type": "prompt", "message": message}),
            json!({"type": "response", "command": "prompt", "success": true,
                   "data": {"disposition": "started"}}),
            json!({"type": "agent_start"}),
            json!({"type": "agent_settled", "aborted": false}),
        )
        .unwrap();
    }
    let (bench, local, _) = prepare_fixture(Bench::scripted(&script, &[]), "pi");
    let root = bench._root.path();
    let socket = root.join("turn.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let replay = root.join("node-replay");
    let inner = root.join("node-inner");
    fs::rename(&replay, &inner).unwrap();
    let helper = root.join("turn-barrier.py");
    fs::write(&helper, include_str!("turn_barrier.py")).unwrap();
    fs::write(
        &replay,
        format!(
            "#!/bin/sh\nexec /usr/bin/python3 '{}' '{}' '{}' \"$@\"\n",
            helper.display(),
            inner.display(),
            socket.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&replay, fs::Permissions::from_mode(0o700)).unwrap();
    (bench, local, listener)
}

fn delivery(
    binding: &GoNativeExecutionBinding,
    execution: Uuid,
    conversation: Uuid,
    text: &str,
) -> ipc::GoNativeInputDelivery {
    let command_id = Uuid::now_v7().to_string();
    let frame = ipc::GoNativeDeliver {
        binding: Some(binding.clone()),
        deliver: Some(ipc::Deliver {
            command: Some(Command {
                command_id: command_id.clone(),
                dispatch_attempt: 1,
                execution_id: execution.to_string(),
                execution_generation: 1,
                kind: Some(Kind::GoNativeInput(v1::GoNativeInput {
                    binding: Some(binding.clone()),
                    input: Some(v1::DeliverInput {
                        conversation_id: conversation.to_string(),
                        input_id: Uuid::now_v7().to_string(),
                        content: vec![v1::ContentBlock {
                            block: Some(v1::content_block::Block::Text(v1::TextBlock {
                                text: text.into(),
                            })),
                        }],
                        ..Default::default()
                    }),
                })),
            }),
            files: Vec::new(),
        }),
    };
    ipc::GoNativeInputDelivery {
        correlation: Some(v1::GoNativeInputProbe {
            request_id: Uuid::now_v7().to_string(),
            command_id,
            execution_id: execution.to_string(),
            execution_generation: 1,
            dispatch_attempt: 1,
        }),
        offer_id: Uuid::now_v7().to_string(),
        delivery: Some(frame),
    }
}

async fn reply(
    link: &mut Link,
    delivery: &ipc::GoNativeInputDelivery,
) -> v1::GoNativeInputReadinessReply {
    loop {
        match link.recv().await {
            up::Msg::GoNativeInputReadinessReply(reply) => {
                assert!(valid_reply(&reply));
                assert_eq!(reply.correlation, delivery.correlation);
                return reply;
            }
            up::Msg::SjBatch(_) | up::Msg::CliStarted(_) => {}
            other => panic!("unexpected frame while waiting for readiness: {other:?}"),
        }
    }
}

async fn grant(link: &mut Link, delivery: &mut ipc::GoNativeInputDelivery) {
    link.send(down::Msg::GoNativeInputProbe(
        delivery.correlation.clone().unwrap(),
    ))
    .await;
    let ready = reply(link, delivery).await;
    assert_eq!(ready.status, Status::ProbeReady as i32);
    delivery.offer_id = ready.offer_id;
}

async fn send_wrapped(link: &mut Link, delivery: &ipc::GoNativeInputDelivery) {
    assert!(valid_ipc_delivery(delivery));
    link.send(down::Msg::GoNativeInputDelivery(delivery.clone()))
        .await;
}

async fn ack(link: &mut Link, delivery: &ipc::GoNativeInputDelivery, expected: &str) {
    let probe = delivery.correlation.as_ref().unwrap();
    loop {
        let msg = timeout(WAIT, read_message::<SupervisorToControl, _>(&mut link.0))
            .await
            .expect("missing readiness-bound delivery acknowledgment")
            .unwrap()
            .msg
            .unwrap();
        match msg {
            up::Msg::DeliverAck(ack) => {
                assert_eq!(ack.command_id, probe.command_id);
                assert_eq!(ack.dispatch_attempt, probe.dispatch_attempt);
                assert_eq!(ack.result, expected);
                return;
            }
            up::Msg::SjBatch(_) | up::Msg::CliStarted(_) => {}
            other => panic!("unexpected frame while waiting for DeliverAck: {other:?}"),
        }
    }
}

async fn idle_after(link: &mut Link, first_id: &str) {
    let mut finished = false;
    loop {
        let up::Msg::SjBatch(batch) = link.recv().await else {
            continue;
        };
        for entry in &batch.records {
            match entry.body.as_ref().and_then(|record| record.body.as_ref()) {
                Some(Body::RunFinished(fact)) if fact.input_command_id == first_id => {
                    finished = true;
                }
                Some(Body::PhaseChanged(fact)) if finished && fact.phase == "awaiting_input" => {
                    return;
                }
                _ => {}
            }
        }
        let up_to_seq = batch.records.last().unwrap().seq;
        link.send(down::Msg::SjAck(ipc::SjAck { up_to_seq })).await;
    }
}

fn submissions(bench: &Bench) -> Vec<String> {
    bench
        .log_frames()
        .into_iter()
        .filter(|frame| frame["type"] == "prompt")
        .map(|frame| frame["message"].as_str().unwrap().to_owned())
        .collect()
}

async fn readiness_after_first_turn(disconnect: bool) {
    let (bench, local, listener) = fixture();
    let mut supervisor = spawn_supervisor(&bench, &local, Mode::Native, None).await;
    let execution = supervisor.execution;
    let conversation = supervisor.conversation;
    let (mut link, attached) = attach(&supervisor.socket, execution).await;
    let journal = &attached.sj_journal_id;
    link.send(start_message(
        Mode::Native,
        &bench,
        &local,
        execution,
        conversation,
        false,
    ))
    .await;
    assert!(matches!(link.recv().await, up::Msg::CliStarted(_)));
    let binding = &local.pins[TARGET];
    let mut first = delivery(binding, execution, conversation, FIRST);
    grant(&mut link, &mut first).await;
    send_wrapped(&mut link, &first).await;
    ack(&mut link, &first, "accepted_for_gate").await;

    let (mut turn, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    assert_eq!(timeout(WAIT, turn.read_u8()).await.unwrap().unwrap(), b'1');
    let mut second = delivery(binding, execution, conversation, SECOND);
    send_wrapped(&mut link, &second).await;
    let rejected = reply(&mut link, &second).await;
    assert!([Status::DeliveryBusy as i32, Status::DeliveryStale as i32].contains(&rejected.status));
    assert_eq!(rejected.offer_id, second.offer_id);
    link.send(down::Msg::GoNativeDeliver(second.delivery.clone().unwrap()))
        .await;
    ack(&mut link, &second, "invalid").await;
    assert_eq!(submissions(&bench), [FIRST]);
    if disconnect {
        link.detach_without_reading_replies().await;
        turn.write_all(b"+").await.unwrap();
        (link, _) = attach(&supervisor.socket, execution).await;
    } else {
        turn.write_all(b"+").await.unwrap();
    }
    link.send(down::Msg::ShipFrom(ipc::ShipFrom { committed_seq: 0 }))
        .await;
    idle_after(&mut link, &first.correlation.as_ref().unwrap().command_id).await;
    assert_eq!(submissions(&bench), [FIRST]);
    grant(&mut link, &mut second).await;
    send_wrapped(&mut link, &second).await;
    ack(&mut link, &second, "accepted_for_gate").await;
    assert_eq!(timeout(WAIT, turn.read_u8()).await.unwrap().unwrap(), b'2');
    send_wrapped(&mut link, &second).await;
    ack(&mut link, &second, "duplicate").await;
    assert_eq!(submissions(&bench), [FIRST, SECOND]);

    // Открываем новое окно отгрузки для Stop после наблюдения двух ходов.
    link.detach_without_reading_replies().await;
    let (mut closing, _) = attach(&supervisor.socket, execution).await;
    let (_, batch) = closing.begin_shipping(journal).await;
    closing
        .send(down::Msg::Stop(ipc::StopRequest {
            force: true,
            ..Default::default()
        }))
        .await;
    let closed = closing.through_closed(batch, execution).await;
    closing
        .send(down::Msg::SjAck(ipc::SjAck { up_to_seq: closed }))
        .await;
    timeout(WAIT, supervisor.child.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(submissions(&bench), [FIRST, SECOND]);
}

#[tokio::test]
async fn g2_391_native_readiness_with_live_supervisor_ipc() {
    readiness_after_first_turn(false).await;
}

#[tokio::test]
async fn g2_391_native_readiness_after_supervisor_ipc_loss() {
    readiness_after_first_turn(true).await;
}
