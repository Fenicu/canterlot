use super::*;

const A: &str = "Fixture prompt A";
const B: &str = "Fixture prompt B";
const S: &str = "Fixture steer S";
const T: &str = "Fixture steer T with lost reply";
const AFTER_STEER: &str = "fixture_after_steer_delivery";
const C: &str = "Fixture prompt C";
const AFTER_A: &str = "fixture_after_first_recovery";
const AFTER_B_START: &str = "fixture_after_second_recovery";
const AFTER_DELAYED: &str = "fixture_after_delayed_terminal";
const AFTER_B_TERMINAL: &str = "fixture_after_genuine_terminal";

#[derive(Clone, Copy, PartialEq, Eq)]
enum DelayedTerminal {
    None,
    WhileRunning,
    WhileQueued,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Steers {
    None,
    Accepted,
    WithDelayedProof,
}

struct TerminalBarriers {
    first_cut: PathBuf,
    second_cut: PathBuf,
    delayed: PathBuf,
    genuine: PathBuf,
}

fn marker(name: &str) -> Value {
    // Независимое событие идёт после сверки, но само не начинает и не заканчивает ход.
    json!({"type": name, "data": {}})
}

fn expect_prompt(session: &str, recorded_id: &str) -> Step {
    Step::Expect {
        method: "POST".into(),
        path: format!("/api/session/{session}/prompt"),
        reply: live_reply(recorded_id),
        bind: [(recorded_id.into(), "/id".into())].into_iter().collect(),
    }
}

fn double_recovery_script(
    bench: &Bench,
    delayed: DelayedTerminal,
    steers: Steers,
) -> TerminalBarriers {
    let (script, session) = resumable(session_only());
    let mut script = native_script_with_version(
        with_go_session_reply(script, PermissionMode::Bypass),
        "2.6.7",
    );
    let root = bench.fake.dir.path();
    let barriers = TerminalBarriers {
        first_cut: root.join("first-cut"),
        second_cut: root.join("second-cut"),
        delayed: root.join("release-late-a"),
        genuine: root.join("release-terminal-b"),
    };
    script.steps.extend([
        expect_prompt(&session, "msg_fixture_a"),
        Step::Emit {
            events: vec![
                json!({"type": "session.execution.started", "data": {"sessionID": session}}),
            ],
        },
        Step::WaitFile {
            path: barriers.first_cut.clone(),
        },
        Step::DropSse,
        Step::AwaitSubscription { count: 2 },
        Step::Emit {
            events: vec![marker(AFTER_A)],
        },
        expect_prompt(&session, "msg_fixture_b"),
        // Старт B остался до подписки. Новый поток не повторяет ни его, ни конец A.
        Step::WaitFile {
            path: barriers.second_cut.clone(),
        },
        Step::DropSse,
        Step::AwaitSubscription { count: 3 },
        Step::Emit {
            events: vec![marker(AFTER_B_START)],
        },
    ]);
    if steers != Steers::None {
        script.steps.extend([
            expect_prompt(&session, "msg_fixture_steer"),
            Step::Emit {
                events: vec![
                    json!({"type": "session.inbox.delivered",
                       "data": {"sessionID": session, "inboxID": "msg_fixture_steer"}}),
                    marker(AFTER_STEER),
                ],
            },
        ]);
    }
    if steers == Steers::WithDelayedProof {
        script.steps.push(Step::Expect {
            method: "POST".into(),
            path: format!("/api/session/{session}/prompt"),
            reply: Reply {
                status: 500,
                body: Some(json!({"_tag": "UnknownError"})),
                ..Default::default()
            },
            bind: [("msg_fixture_delayed_steer".into(), "/id".into())]
                .into_iter()
                .collect(),
        });
    }
    if delayed != DelayedTerminal::None {
        script.steps.extend([
            Step::WaitFile {
                path: barriers.delayed.clone(),
            },
            Step::Emit {
                events: vec![finish(&session), marker(AFTER_DELAYED)],
            },
        ]);
    }
    script.steps.extend([
        Step::WaitFile {
            path: barriers.genuine.clone(),
        },
        Step::Emit {
            events: vec![finish(&session), marker(AFTER_B_TERMINAL)],
        },
        expect_prompt(&session, "msg_fixture_c"),
        Step::Emit {
            events: vec![
                json!({"type": "session.execution.started", "data": {"sessionID": session}}),
                json!({"type": "session.inbox.delivered",
                       "data": {"sessionID": session, "inboxID": "msg_fixture_c"}}),
                finish(&session),
            ],
        },
    ]);
    bench.fake.rewrite(script);
    barriers
}

fn projection(bench: &Bench, running: bool, history: &[Value], queued: Option<&str>) {
    let session = bench.fake.session();
    let active = if running {
        json!({"data": {(&session): {}}})
    } else {
        json!({"data": {}})
    };
    bench
        .fake
        .set_override("GET", "/api/session/active", &active);
    bench.fake.write_override(
        "GET",
        &format!("/api/session/{session}/message"),
        &json!({"data": history}),
    );
    let inbox: Vec<_> = queued.iter().map(|id| json!({"id": id})).collect();
    bench.fake.write_override(
        "GET",
        &format!("/api/session/{session}/inbox"),
        &json!({"data": inbox}),
    );
}

async fn wait_for_fact(
    stream: &mut UnixStream,
    facts: &mut Vec<Body>,
    checkpoint: &str,
    matches: impl Fn(&Body) -> bool,
) {
    timeout(WAIT, async {
        while !facts.iter().any(&matches) {
            let frame = read_message::<ipc::SupervisorToControl, _>(stream)
                .await
                .unwrap();
            let Some(Up::SjBatch(batch)) = frame.msg else {
                panic!("unexpected IPC while waiting for {checkpoint}");
            };
            journal_batch(stream, batch, facts).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing SJ checkpoint {checkpoint}: {facts:?}"));
}

async fn read_marker(stream: &mut UnixStream, facts: &mut Vec<Body>, name: &str) {
    wait_for_fact(
        stream,
        facts,
        name,
        |body| matches!(body, Body::AdapterDiagnostic(fact) if fact.event_type == name),
    )
    .await;
}

async fn grant_and_send(
    stream: &mut UnixStream,
    facts: &mut Vec<Body>,
    frame: &mut ipc::GoNativeInputDelivery,
) {
    let correlation = frame.correlation.as_ref().unwrap();
    let reply = probe(stream, correlation, facts).await;
    assert_eq!(reply.status, Status::ProbeReady as i32);
    frame.offer_id = reply.offer_id;
    assert!(valid_ipc_delivery(frame));
    deliver(stream, facts, frame, "accepted_for_gate").await;
}

async fn deliver(
    stream: &mut UnixStream,
    facts: &mut Vec<Body>,
    frame: &ipc::GoNativeInputDelivery,
    expected: &str,
) {
    send(stream, Down::GoNativeInputDelivery(frame.clone())).await;
    expect_ack(stream, facts, frame, expected).await;
}

async fn expect_ack(
    stream: &mut UnixStream,
    facts: &mut Vec<Body>,
    frame: &ipc::GoNativeInputDelivery,
    expected: &str,
) {
    let Up::DeliverAck(ack) = reply_with_journal(stream, facts).await else {
        panic!("missing native delivery acknowledgment");
    };
    let correlation = frame.correlation.as_ref().unwrap();
    assert_eq!(
        (ack.command_id.as_str(), ack.dispatch_attempt),
        (
            correlation.command_id.as_str(),
            correlation.dispatch_attempt
        )
    );
    assert_eq!(ack.result, expected);
}

fn command_id(frame: &ipc::GoNativeInputDelivery) -> &str {
    &frame.correlation.as_ref().unwrap().command_id
}

fn message_id(frame: &ipc::GoNativeInputDelivery) -> String {
    format!(
        "msg_{}",
        Uuid::parse_str(command_id(frame)).unwrap().simple()
    )
}

fn assistant_message(id: &str, input_tokens: u64, output_tokens: u64) -> Value {
    json!({
        "id": id, "type": "assistant", "time": {"completed": 1},
        "model": {"providerID": "opencode-go", "id": "deepseek-v4.1-flash"},
        "tokens": {"input": input_tokens, "output": output_tokens}
    })
}

fn usage(facts: &[Body], command: &str) -> (u64, u64) {
    facts
        .iter()
        .find_map(|body| match body {
            Body::RunFinished(fact) if fact.input_command_id == command => {
                Some(fact.usage.iter().fold((0, 0), |(input, output), row| {
                    (input + row.input_tokens, output + row.output_tokens)
                }))
            }
            _ => None,
        })
        .unwrap()
}

fn finished(facts: &[Body], command: &str) -> usize {
    facts
        .iter()
        .filter(|body| {
            matches!(
                body, Body::RunFinished(fact)
                    if fact.input_command_id == command && fact.end == v1::RunEnd::Completed as i32
            )
        })
        .count()
}

async fn send_steer(
    stream: &mut UnixStream,
    facts: &mut Vec<Body>,
    frame: &ipc::GoNativeInputDelivery,
    parent: &str,
    expected: &str,
) {
    let mut delivery = frame.delivery.clone().unwrap();
    let command = delivery.deliver.as_mut().unwrap().command.as_mut().unwrap();
    let Some(Kind::GoNativeInput(input)) = command.kind.take() else {
        unreachable!();
    };
    let prompt = input.input.unwrap();
    command.kind = Some(Kind::GoNativeSteer(v1::GoNativeSteer {
        binding: input.binding,
        steer: Some(v1::SteerInput {
            conversation_id: prompt.conversation_id,
            input_id: prompt.input_id,
            content: prompt.content,
            expected_running_command_id: parent.into(),
            ..Default::default()
        }),
    }));
    assert!(canterlot_proto::go_native_execution::valid_ipc_deliver(
        &delivery
    ));
    send(stream, Down::GoNativeDeliver(delivery)).await;
    expect_ack(stream, facts, frame, expected).await;
}

async fn exercise_terminal_recovery(delayed: DelayedTerminal, steers: Steers) {
    let steer = steers != Steers::None;
    let (bench, mut local, _) = fixture_with_version("2.6.7");
    if steer {
        local.pins[TARGET].pricing = v1::GoPricing::Free as i32;
    }
    let barriers = double_recovery_script(&bench, delayed, steers);
    let (mut supervisor, mut stream) = start_supervisor(&bench, &local, steer).await;
    let make_input = |prompt| {
        input_frame(
            local.pins[TARGET].clone(),
            supervisor.execution,
            &supervisor.conversation,
            prompt,
        )
    };
    let (mut a, mut b, mut c) = (make_input(A), make_input(B), make_input(C));
    let steer_frame = steer.then(|| make_input(S));
    let delayed_steer = (steers == Steers::WithDelayedProof).then(|| make_input(T));
    let mut facts = Vec::new();
    send(
        &mut stream,
        Down::ShipFrom(ipc::ShipFrom { committed_seq: 0 }),
    )
    .await;

    grant_and_send(&mut stream, &mut facts, &mut a).await;
    let idle_a = json!({"id": "idle_fixture_a", "type": "idle", "outcome": "succeeded"});
    let input_a = json!({"id": message_id(&a), "type": "user"});
    let assistant_a = assistant_message("assistant_fixture_a", 11, 2);
    projection(
        &bench,
        false,
        &[idle_a.clone(), assistant_a.clone(), input_a.clone()],
        None,
    );
    fs::write(&barriers.first_cut, []).unwrap();
    read_marker(&mut stream, &mut facts, AFTER_A).await;
    assert_eq!(subscriptions(&bench), 2);
    assert_eq!(
        finished(&facts, command_id(&a)),
        1,
        "A must finish from its projection"
    );

    let before_b = facts.len();
    grant_and_send(&mut stream, &mut facts, &mut b).await;
    let input_b = json!({"id": message_id(&b), "type": "user"});
    let assistant_b = assistant_message("assistant_fixture_b", 19, 4);
    let mut active_history = vec![idle_a, assistant_a, input_a];
    let b_message = message_id(&b);
    let queued = (delayed == DelayedTerminal::WhileQueued).then_some(b_message.as_str());
    if queued.is_none() {
        active_history.splice(0..0, [assistant_b.clone(), input_b.clone()]);
    }
    projection(&bench, true, &active_history, queued);
    fs::write(&barriers.second_cut, []).unwrap();
    read_marker(&mut stream, &mut facts, AFTER_B_START).await;
    assert_eq!(subscriptions(&bench), 3);
    assert_eq!(finished(&facts, command_id(&b)), 0);
    assert!(
        facts[before_b..].iter().any(|body| matches!(
            body, Body::PhaseChanged(fact) if fact.phase == "generating"
        )),
        "the second snapshot did not observe a running turn"
    );
    assert_eq!(
        probe(&mut stream, c.correlation.as_ref().unwrap(), &mut facts)
            .await
            .status,
        Status::ProbeBusy as i32
    );

    if let Some(frame) = &steer_frame {
        send_steer(
            &mut stream,
            &mut facts,
            frame,
            command_id(&b),
            "steer_accepted",
        )
        .await;
        read_marker(&mut stream, &mut facts, AFTER_STEER).await;
        assert!(facts.iter().any(|body| matches!(
            body, Body::InputAccepted(fact) if fact.command_id == command_id(frame)
        )));
        active_history.splice(
            0..0,
            [
                assistant_message("assistant_fixture_steer", 7, 3),
                json!({"id": message_id(frame), "type": "user"}),
            ],
        );
    }

    if let Some(frame) = &delayed_steer {
        send_steer(
            &mut stream,
            &mut facts,
            frame,
            command_id(&b),
            "steer_unconfirmed",
        )
        .await;
        assert!(facts.iter().all(|body| !matches!(
            body, Body::InputAccepted(fact) if fact.command_id == command_id(frame)
        )));
        active_history.splice(
            0..0,
            [
                assistant_message("assistant_fixture_delayed_steer", 5, 2),
                json!({"id": message_id(frame), "type": "user"}),
            ],
        );
    }

    if delayed != DelayedTerminal::None {
        if queued.is_some() {
            projection(&bench, false, &active_history, queued);
        }
        fs::write(&barriers.delayed, []).unwrap();
        read_marker(&mut stream, &mut facts, AFTER_DELAYED).await;
        assert!(
            facts
                .iter()
                .all(|body| !matches!(body, Body::RunFinished(fact)
                if fact.input_command_id == command_id(&b))),
            "a delayed terminal for A closed B while its projection was still outstanding"
        );
        assert_eq!(
            probe(&mut stream, c.correlation.as_ref().unwrap(), &mut facts)
                .await
                .status,
            Status::ProbeBusy as i32
        );
    }

    if queued.is_some() {
        active_history.splice(0..0, [assistant_b, input_b]);
    }
    active_history.insert(
        0,
        json!({"id": "idle_fixture_b", "type": "idle", "outcome": "succeeded"}),
    );
    projection(&bench, false, &active_history, None);
    fs::write(&barriers.genuine, []).unwrap();
    read_marker(&mut stream, &mut facts, AFTER_B_TERMINAL).await;
    assert_eq!(
        finished(&facts, command_id(&b)),
        1,
        "genuine B terminal was lost after the second recovery (same-turn steer={steer})"
    );

    assert_eq!(usage(&facts, command_id(&a)), (11, 2));
    assert_eq!(
        usage(&facts, command_id(&b)),
        match steers {
            Steers::None => (19, 4),
            Steers::Accepted => (26, 7),
            Steers::WithDelayedProof => (31, 9),
        }
    );

    let checkpoint = canterlot_journal::Journal::open_read_only(&supervisor.exec.join("sj"))
        .unwrap()
        .last_seq();
    stream = attach(&supervisor.socket, supervisor.execution).await;
    assert!(matches!(recv(&mut stream).await, Up::CliStarted(_)));
    send(
        &mut stream,
        Down::ShipFrom(ipc::ShipFrom {
            committed_seq: checkpoint,
        }),
    )
    .await;
    grant_and_send(&mut stream, &mut facts, &mut c).await;
    deliver(&mut stream, &mut facts, &c, "duplicate").await;
    wait_for_fact(&mut stream, &mut facts, "authorized C finished", |body| matches!(
        body, Body::RunFinished(fact)
            if fact.input_command_id == command_id(&c) && fact.end == v1::RunEnd::Completed as i32
    )).await;
    send(
        &mut stream,
        Down::Stop(ipc::StopRequest {
            force: true,
            ..Default::default()
        }),
    )
    .await;
    assert!(matches!(
        reply_with_journal(&mut stream, &mut facts).await,
        Up::Exited(_)
    ));
    timeout(WAIT, supervisor.child.wait())
        .await
        .unwrap()
        .unwrap();

    let mut expected = vec![(A, message_id(&a), "queue"), (B, message_id(&b), "queue")];
    for (text, frame) in [(S, steer_frame.as_ref()), (T, delayed_steer.as_ref())] {
        let Some(frame) = frame else { continue };
        expected.push((text, message_id(frame), "steer"));
        assert!(facts.iter().all(|body| !matches!(
            body, Body::RunFinished(fact) if fact.input_command_id == command_id(frame)
        )));
        assert_eq!(
            facts
                .iter()
                .filter(|body| matches!(
                    body, Body::InputAccepted(fact) if fact.command_id == command_id(frame)
                ))
                .count(),
            1
        );
    }
    expected.push((C, message_id(&c), "queue"));
    let requests = bench.fake.requests();
    let prompts: Vec<_> = requests
        .iter()
        .filter(|row| row["method"] == "POST" && path_of(row).ends_with("/prompt"))
        .map(|row| {
            (
                row["body"]["text"].as_str().unwrap(),
                row["body"]["id"].as_str().unwrap().to_owned(),
                row["body"]["delivery"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(prompts, expected);
    assert_eq!(
        facts
            .iter()
            .filter(|body| matches!(body, Body::TransmissionStarted(_)))
            .count(),
        expected.len()
    );
    for frame in [&a, &b, &c] {
        assert_eq!(finished(&facts, command_id(frame)), 1);
    }
    local.assert_no_key_opens();
}

#[tokio::test]
async fn native_opencode_genuine_terminal_after_two_recoveries_finishes_b() {
    exercise_terminal_recovery(DelayedTerminal::None, Steers::None).await;
}

#[tokio::test]
async fn native_opencode_late_first_terminal_does_not_finish_running_b() {
    exercise_terminal_recovery(DelayedTerminal::WhileRunning, Steers::None).await;
}

#[tokio::test]
async fn native_opencode_late_first_terminal_does_not_finish_queued_b() {
    exercise_terminal_recovery(DelayedTerminal::WhileQueued, Steers::None).await;
}

#[tokio::test]
async fn native_opencode_same_turn_steer_preserves_terminal_after_two_recoveries() {
    exercise_terminal_recovery(DelayedTerminal::None, Steers::Accepted).await;
}

#[tokio::test]
async fn native_opencode_same_turn_steers_include_delayed_proof_in_terminal_usage() {
    exercise_terminal_recovery(DelayedTerminal::None, Steers::WithDelayedProof).await;
}
