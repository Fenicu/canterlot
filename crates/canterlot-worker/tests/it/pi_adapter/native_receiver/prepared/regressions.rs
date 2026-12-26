use super::*;
use std::os::unix::fs::{FileTypeExt, MetadataExt};

#[tokio::test]
async fn distinct_execution_ids_keep_live_private_files_and_socket() {
    let (mut bench, local, log) = fixture();
    let pin = local.pins[TARGET].clone();
    configure(&mut bench, &local, pin.clone());
    bench.spec.execution_id = Uuid::from_u128(0x0000_0000_0000_7001_8000_0000_0000_0001);
    let a = bench.start_ok().await;
    let first = observations(&log)
        .into_iter()
        .find(|row| row["op"] == "exec")
        .unwrap();
    let path = |value: &Value| bench._root.path().join(value.as_str().unwrap());
    let agent = path(&first["agent"]);
    let tmp = path(&first["paths"]["TMPDIR"]);
    let socket = agent.parent().unwrap().join("mcp.sock");
    let original = fs::symlink_metadata(&socket).unwrap();
    assert!(original.file_type().is_socket());
    let sentinels = [agent.join("fixture-sentinel"), tmp.join("fixture-sentinel")];
    for sentinel in &sentinels {
        fs::write(sentinel, b"live A").unwrap();
    }

    let mut second = prepared_adapter(&bench, &local, pin);
    let mut spec = bench.spec.clone();
    spec.execution_id = Uuid::from_u128(bench.spec.execution_id.as_u128() ^ (1 << 64));
    let group = TreeContainment::new().unwrap();
    let b = tokio::time::timeout(WAIT, second.start(&spec, &group))
        .await
        .expect("second start must finish");
    let a_alive = start_ticks(a.cli_pid).ok() == Some(a.cli_start_ticks);
    let socket_unchanged = || {
        fs::symlink_metadata(&socket).is_ok_and(|meta| {
            meta.file_type().is_socket()
                && (meta.dev(), meta.ino()) == (original.dev(), original.ino())
        }) && std::os::unix::net::UnixStream::connect(&socket).is_ok()
    };
    let intact = || {
        (
            sentinels
                .each_ref()
                .map(|path| fs::read(path).is_ok_and(|data| data == b"live A")),
            socket_unchanged(),
        )
    };
    let while_b = intact();
    if b.is_ok() {
        tokio::time::timeout(WAIT, second.close(CloseMode::Graceful, &group))
            .await
            .expect("second close must finish")
            .expect("second close");
    }
    let after_b = intact();
    bench.close().await;
    assert_gone(&a);

    assert!(a_alive, "second start stopped execution A");
    assert_eq!(while_b, ([true, true], true), "second start disturbed A");
    assert_eq!(after_b, ([true, true], true), "second close disturbed A");
    local.assert_no_key_opens();
}

#[tokio::test]
async fn pi_rejects_valid_opencode_binding_before_launch() {
    let (mut bench, local, log) = prepare_fixture(Bench::fixture("turn"), "opencode");
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let result = bench.start().await;
    if result.is_ok() {
        bench.close().await;
    }
    assert!(result.is_err(), "Pi accepted an OpenCode execution binding");
    assert!(
        observations(&log).is_empty(),
        "wrong harness reached a Pi probe or execution"
    );
    assert!(bench.log_frames().is_empty());
    local.assert_no_key_opens();
}

#[tokio::test]
async fn rotated_source_rejects_pending_question_but_can_stop() {
    let script = format!(
        "> {}\n{}\n{}\n{}\n> {}\n{}\n",
        json!({"type": "prompt", "message": "Ask"}),
        json!({"type": "response", "command": "prompt", "success": true,
               "data": {"disposition": "started"}}),
        json!({"type": "agent_start"}),
        json!({"type": "extension_ui_request", "id": "fixture-question", "method": "confirm",
               "title": "Continue?", "message": "Continue the fixture"}),
        json!({"type": "extension_ui_response", "id": "fixture-question"}),
        json!({"type": "agent_settled", "aborted": false}),
    );
    let (mut bench, local, _) = prepare_fixture(Bench::scripted(&script, &[]), "pi");
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;
    assert!(matches!(
        bench.transmit(&bench.input("Ask")).await,
        TransmitOutcome::Accepted(_)
    ));
    let (request, _, _) = bench.until_question().await;
    local.rotate_source(TARGET);
    let outcome = decide(
        &mut bench,
        &request,
        question(vec![("confirm", single("Да"))]),
    )
    .await;
    bench.close().await;
    assert_gone(&started);
    assert!(
        dialogs(&bench)
            .iter()
            .all(|frame| frame["id"] != "fixture-question" || frame["confirmed"] != true),
        "Pi received the continuation after rotation"
    );
    assert!(matches!(outcome, DecisionOutcome::NotApplied(_)));
    local.assert_no_key_opens();
}

#[tokio::test]
async fn rotated_source_rejects_pending_allow_but_accepts_deny() {
    for granting in [false, true] {
        let runtime = "runtime-test";
        let dialog = "fixture-dialog";
        let ui = format!("ui-{dialog}");
        let script = format!(
            "> {}\n{}\n> {}\n{}\n{}\n",
            json!({"type": "prompt", "message": "Run the fixture"}),
            prompt_step(runtime, 1, dialog, true, false),
            json!({"type": "extension_ui_response", "id": ui}),
            json!({"type": "extension_ui_request", "id": "fixture-ack", "method": "notify",
                   "message": json!({"marker": "canterlot.decision",
                       "nonce": "0123456789abcdef0123456789abcdef", "generation": 1,
                       "runtime": runtime, "dialogId": dialog, "toolCallId": "call_1",
                       "allowed": granting}).to_string()}),
            json!({"type": "agent_settled", "aborted": false}),
        );
        let (mut bench, local, _) = prepare_fixture(Bench::scripted(&script, &[]), "pi");
        configure(&mut bench, &local, local.pins[TARGET].clone());
        bench.spec.permission_mode = "ask".into();
        let started = bench.start_ok().await;
        assert!(matches!(
            bench.transmit(&bench.input("Run the fixture")).await,
            TransmitOutcome::Accepted(_)
        ));
        let (request, _, _) = bench.until_request().await;
        local.rotate_source(TARGET);
        let outcome = decide(
            &mut bench,
            &request,
            if granting { allow() } else { deny() },
        )
        .await;
        bench.close().await;
        assert_gone(&started);
        let written = dialogs(&bench);
        if granting {
            assert!(
                written
                    .iter()
                    .all(|frame| frame["id"] != ui || frame["confirmed"] != true),
                "Pi received Allow after rotation"
            );
            assert!(matches!(outcome, DecisionOutcome::NotApplied(_)));
        } else {
            assert!(
                written
                    .iter()
                    .any(|frame| frame["id"] == ui && frame["confirmed"] == false),
                "Pi did not receive Deny after rotation"
            );
            assert!(
                matches!(outcome, DecisionOutcome::Applied(_)),
                "{outcome:?}"
            );
        }
        local.assert_no_key_opens();
    }
}

fn install_settings_barrier(bench: &Bench, socket: &Path) {
    let root = bench._root.path();
    let inner = root.join("node-inner");
    let replay = root.join("node-replay");
    fs::rename(&replay, &inner).unwrap();
    let helper = root.join("settings-barrier.py");
    fs::write(&helper, include_str!("settings_barrier.py")).unwrap();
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
    fs::set_permissions(&replay, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
}

fn log_frames_at(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn settings_input(bench: &Bench, text: &str) -> Transmission {
    let mut input = bench.input(text);
    input.settings = Some(SettingsChange {
        effort: Some("high".into()),
        ..SettingsChange::default()
    });
    input
}

async fn hold_settings_reply(
    listener: tokio::net::UnixListener,
    log: &Path,
    mark: usize,
    text: &str,
    change_source: impl FnOnce(),
) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut line = String::new();
    {
        let mut reader = BufReader::new(&mut stream);
        reader.read_line(&mut line).await.unwrap();
    }
    let receipt: Value = serde_json::from_str(&line).unwrap();
    let rpc_id = receipt["rpc_id"]
        .as_str()
        .expect("settings barrier receipt must name the held RPC id")
        .to_owned();
    assert_eq!(receipt["command"], "get_state");
    let frames = log_frames_at(log);
    assert!(
        prompt_position(frames.get(mark..).unwrap_or(&[]), text).is_none(),
        "prompt reached the child before the held settings reply was released"
    );
    change_source();
    stream
        .write_all(format!("{rpc_id}\n").as_bytes())
        .await
        .unwrap();
    stream.flush().await.unwrap();
}

#[tokio::test]
async fn settings_reply_race_revalidates_source_before_prompt() {
    let (mut bench, local, _) = fixture();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let socket = bench._root.path().join("settings-barrier.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    install_settings_barrier(&bench, &socket);
    let started = bench.start_ok().await;
    let mark = bench.log_frames().len();
    let input = settings_input(&bench, "Settings race prompt");
    let text = input.text.clone();
    let log = bench.log.clone();
    let (outcome, ()) = tokio::join!(
        bench.adapter.transmit(&input, &bench.group),
        hold_settings_reply(listener, &log, mark, &text, || local.rotate_source(TARGET))
    );
    assert!(
        matches!(outcome, TransmitOutcome::Rejected(_)),
        "{outcome:?}"
    );
    bench.close().await;
    assert_gone(&started);
    assert!(prompt_position(&bench.log_frames()[mark..], &input.text).is_none());
    local.assert_no_key_opens();
}

#[tokio::test]
async fn settings_reply_race_revalidates_login_before_prompt() {
    let (mut bench, local, _) = fixture();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let socket = bench._root.path().join("settings-barrier-auth.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    install_settings_barrier(&bench, &socket);
    let started = bench.start_ok().await;
    let mark = bench.log_frames().len();
    let input = settings_input(&bench, "Settings auth race prompt");
    let text = input.text.clone();
    let log = bench.log.clone();
    let login = local.roots[TARGET].join(".pi/agent/auth.json");
    let (outcome, ()) = tokio::join!(
        bench.adapter.transmit(&input, &bench.group),
        hold_settings_reply(listener, &log, mark, &text, || {
            fs::rename(&login, login.with_extension("old")).unwrap();
            seed_agent(login.parent().unwrap(), "other-pi");
        })
    );
    assert!(
        matches!(outcome, TransmitOutcome::Rejected(_)),
        "{outcome:?}"
    );
    bench.close().await;
    assert_gone(&started);
    assert!(prompt_position(&bench.log_frames()[mark..], &input.text).is_none());
    local.assert_no_key_opens();
}

#[tokio::test]
async fn settings_reply_control_accepts_and_sends_one_prompt() {
    let (mut bench, local, _) = fixture();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let socket = bench._root.path().join("settings-barrier-control.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    install_settings_barrier(&bench, &socket);
    let started = bench.start_ok().await;
    let mark = bench.log_frames().len();
    let input = settings_input(&bench, "Settings control prompt");
    let text = input.text.clone();
    let log = bench.log.clone();
    let (outcome, ()) = tokio::join!(
        bench.adapter.transmit(&input, &bench.group),
        hold_settings_reply(listener, &log, mark, &text, || {})
    );
    assert!(
        matches!(outcome, TransmitOutcome::Accepted(_)),
        "{outcome:?}"
    );
    let frames = bench.log_frames();
    let prompts = frames[mark..]
        .iter()
        .filter(|frame| {
            frame.get("type").and_then(Value::as_str) == Some("prompt")
                && frame.get("message").and_then(Value::as_str) == Some(text.as_str())
        })
        .count();
    assert_eq!(prompts, 1, "unrotated control must send one prompt");
    let (end, _) = bench.until_finished().await;
    assert_eq!(end, RunEnd::Completed);
    bench.close().await;
    assert_gone(&started);
    local.assert_no_key_opens();
}

#[tokio::test]
async fn review_336_pi_verified_switch_cannot_leak_into_the_next_prompt() {
    const SECOND: &str = "opencode-go/pi-fixture-second";
    for fault in ["healthy", "rotate", "busy"] {
        let (mut bench, local, _) = fixture();
        configure(&mut bench, &local, local.pins[TARGET].clone());
        fs::write(bench._root.path().join("second-probe-model"), b"fixture").unwrap();
        let socket = bench._root.path().join("review-336-settings.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        install_settings_barrier(&bench, &socket);
        let started = bench.start_ok().await;
        let mark = bench.log_frames().len();
        let mut switch = settings_input(&bench, "Switch prompt");
        switch.settings.as_mut().unwrap().model = Some(SECOND.into());
        let log = bench.log.clone();
        let mut held = None;
        let (outcome, ()) = tokio::join!(
            bench.adapter.transmit(&switch, &bench.group),
            hold_settings_reply(listener, &log, mark, &switch.text, || match fault {
                "rotate" => local.rotate_source(TARGET),
                "busy" => {
                    let pin = &local.pins[TARGET];
                    held = Some(
                        canterlot_worker::machine::go_native::acquire_profile_lease(
                            &local.config.data_dir,
                            &pin.native_profile_id,
                        )
                        .expect("no execution lease while awaiting the CLI reply"),
                    );
                }
                _ => {}
            })
        );
        let frames = bench.log_frames();
        assert!(
            frames[mark..].iter().any(
                |frame| frame["type"] == "set_model" && frame["modelId"] == "pi-fixture-second"
            )
        );
        drop(held);
        if fault == "healthy" {
            assert!(
                matches!(outcome, TransmitOutcome::Accepted(_)),
                "{outcome:?}"
            );
            let (end, _) = bench.until_finished().await;
            assert_eq!(end, RunEnd::Completed);
            assert!(prompt_position(&bench.log_frames()[mark..], &switch.text).is_some());
        } else {
            assert!(
                matches!(outcome, TransmitOutcome::Rejected(_)),
                "{outcome:?}"
            );
            let next = bench.input("No model override");
            let result = bench.transmit(&next).await;
            assert!(matches!(
                result,
                TransmitOutcome::Rejected(_) | TransmitOutcome::Undetermined
            ));
            let frames = bench.log_frames();
            assert!(prompt_position(&frames[mark..], &switch.text).is_none());
            assert!(
                prompt_position(&frames[mark..], &next.text).is_none(),
                "a denied switch left the changed model available to the next input"
            );
        }
        bench.close().await;
        assert_gone(&started);
        local.assert_no_key_opens();
    }
}

#[tokio::test]
async fn review_336_pi_busy_without_switch_does_not_close_the_process() {
    let (mut bench, local, _) = fixture();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;
    let mark = bench.log_frames().len();
    let pin = &local.pins[TARGET];
    let held = canterlot_worker::machine::go_native::acquire_profile_lease(
        &local.config.data_dir,
        &pin.native_profile_id,
    )
    .unwrap();
    let blocked = bench.input("Busy prompt");
    assert!(matches!(
        bench.transmit(&blocked).await,
        TransmitOutcome::Rejected(_)
    ));
    drop(held);
    bench.turn("Retry after contention").await;
    bench.close().await;
    assert_gone(&started);
    let frames = bench.log_frames();
    assert!(prompt_position(&frames[mark..], &blocked.text).is_none());
    assert!(prompt_position(&frames[mark..], "Retry after contention").is_some());
    local.assert_no_key_opens();
}

#[tokio::test]
async fn review_338_native_instruction_restart_never_falls_back_to_rejected_model() {
    const FREE: &str = "opencode-go/pi-fixture-second";
    for fail_restart in [false, true] {
        let root = TempDir::new().unwrap();
        let marker = root.path().join("fail-next-start");
        let (mut bench, local, _) = prepare_fixture(
            Bench::with_root(
                root,
                &evidence_path("turn"),
                &["--fail-once", marker.to_str().unwrap()],
            ),
            "pi",
        );
        configure(&mut bench, &local, local.pins[TARGET].clone());
        fs::write(bench._root.path().join("second-probe-model"), b"fixture").unwrap();
        let started = bench.start_ok().await;
        let mut first = bench.input("Initial switch to free");
        first.settings = Some(SettingsChange {
            model: Some(FREE.into()),
            effort: Some("high".into()),
            ..Default::default()
        });
        assert!(matches!(
            bench.transmit(&first).await,
            TransmitOutcome::Accepted(_)
        ));
        bench.until_finished().await;
        bench.expect_awaiting_input().await;

        let mark = bench.log_frames().len();
        if fail_restart {
            fs::write(&marker, b"").unwrap();
        }
        let mut changed = bench.input("Instructions and paid model");
        changed.settings = Some(SettingsChange {
            model: Some(MODEL.into()),
            effort: Some("low".into()),
            instructions: Some(preset("REVIEW_338_PRESET")),
            ..Default::default()
        });
        let result = bench.transmit(&changed).await;
        if fail_restart {
            assert!(
                matches!(result, TransmitOutcome::Rejected(ref reason)
                if reason == "instructions_change_failed"),
                "{result:?}"
            );
            assert!(
                !marker.exists(),
                "the failed replacement must consume the one-shot marker"
            );
            let follow_up = bench.input("Follow-up with no override");
            let outcome = bench.transmit(&follow_up).await;
            let frames = bench.log_frames();
            assert!(prompt_position(&frames[mark..], &changed.text).is_none());
            if matches!(outcome, TransmitOutcome::Accepted(_)) {
                let sent = prompt_position(&frames, &follow_up.text).expect("accepted follow-up");
                let last_model = frames[mark..sent]
                    .iter()
                    .rfind(|frame| frame["type"] == "set_model")
                    .unwrap();
                assert_eq!(
                    last_model["modelId"], "pi-fixture-second",
                    "fallback prompt must use the previously effective model"
                );
                let last_effort = frames[mark..sent]
                    .iter()
                    .rfind(|frame| frame["type"] == "set_thinking_level")
                    .unwrap();
                assert_eq!(last_effort["level"], "high");
                bench.until_finished().await;
            } else {
                assert!(prompt_position(&frames, &follow_up.text).is_none());
            }
        } else {
            assert!(matches!(result, TransmitOutcome::Accepted(_)), "{result:?}");
            let frames = bench.log_frames();
            let starts = start_positions(&frames);
            assert_eq!(starts.len(), 2);
            let args = frames[starts[1]]["fake_pi_start"]["args"]
                .as_array()
                .unwrap();
            assert_eq!(
                arg_value(args, "--session").as_deref(),
                Some(started.native_conversation_id.as_str())
            );
            assert!(arg_value(args, "--append-system-prompt").is_some());
            assert!(prompt_position(&frames[mark..], &changed.text).is_some());
            bench.until_finished().await;
        }
        bench.close().await;
        assert_gone(&started);
        local.assert_no_key_opens();
    }
}

async fn instruction_replacement_case(case: &str) {
    const FREE: &str = "opencode-go/pi-fixture-second";
    let (mut bench, local, _) = fixture();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let root = bench._root.path();
    fs::write(root.join("second-probe-model"), b"fixture").unwrap();
    let replay = root.join("node-replay");
    let inner = root.join("node-without-restart-fault");
    fs::rename(&replay, &inner).unwrap();
    let flags = match case {
        "model refusal" => "--mutate-refuse-model-call 2",
        "prompt refusal" => "--prompt-refused-once",
        _ => "",
    };
    fs::write(&replay, format!(
            "#!/bin/sh\nfor arg do\n  if [ \"$arg\" = --session ]; then exec '{}' {flags} \"$@\"; fi\ndone\nexec '{}' \"$@\"\n",
            inner.display(),
            inner.display(),
        )).unwrap();
    fs::set_permissions(&replay, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();

    let started = bench.start_ok().await;
    let mut initial = bench.input("Initial free model");
    initial.settings = Some(SettingsChange {
        model: Some(FREE.into()),
        effort: Some("high".into()),
        ..Default::default()
    });
    assert!(matches!(
        bench.transmit(&initial).await,
        TransmitOutcome::Accepted(_)
    ));
    bench.until_finished().await;
    bench.expect_awaiting_input().await;

    let mut change = bench.input("New instructions prompt");
    change.settings = Some(SettingsChange {
        model: (case != "prompt refusal").then(|| MODEL.into()),
        instructions: Some(preset("REVIEW_340_INSTRUCTIONS")),
        ..Default::default()
    });
    let result = bench.transmit(&change).await;
    let frames = bench.log_frames();
    let starts = start_positions(&frames);
    assert_eq!(starts.len(), 2, "{case} must start the replacement process");
    let args = frames[starts[1]]["fake_pi_start"]["args"]
        .as_array()
        .unwrap();
    assert_eq!(
        arg_value(args, "--session").as_deref(),
        Some(started.native_conversation_id.as_str())
    );
    assert!(arg_value(args, "--append-system-prompt").is_some());
    if case == "healthy" {
        assert!(matches!(result, TransmitOutcome::Accepted(_)), "{result:?}");
        bench.until_finished().await;
    } else {
        assert!(
            matches!(result, TransmitOutcome::Rejected(_)),
            "{case}: {result:?}"
        );
        assert_eq!(
            prompt_position(&frames[starts[1]..], &change.text).is_some(),
            case == "prompt refusal"
        );
        let later = bench.input("Next input without overrides");
        let outcome = bench.transmit(&later).await;
        assert!(
            matches!(
                outcome,
                TransmitOutcome::Rejected(_) | TransmitOutcome::Undetermined
            ),
            "{case} allowed a later prompt in the process with rejected instructions"
        );
        assert!(prompt_position(&bench.log_frames(), &later.text).is_none());
    }
    bench.close().await;
    assert_gone(&started);
    local.assert_no_key_opens();
}

#[tokio::test]
async fn review_340_healthy_input_keeps_the_replacement() {
    instruction_replacement_case("healthy").await;
}

#[tokio::test]
async fn review_340_refused_model_cannot_leave_new_instructions_active() {
    instruction_replacement_case("model refusal").await;
}

#[tokio::test]
async fn review_340_refused_prompt_cannot_leave_new_instructions_active() {
    instruction_replacement_case("prompt refusal").await;
}

#[tokio::test]
async fn review_340_refusal_with_unchanged_instructions_keeps_the_process() {
    let (mut bench, local, _) = prepare_fixture(
        Bench::new(&evidence_path("turn"), &["--prompt-refused-once"]),
        "pi",
    );
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;
    let mut same = bench.input("Refused input with current instructions");
    same.settings = Some(SettingsChange {
        instructions: Some(bench.spec.instructions.clone()),
        ..Default::default()
    });
    assert!(matches!(
        bench.transmit(&same).await,
        TransmitOutcome::Rejected(_)
    ));
    bench.turn("Retry with current instructions").await;
    assert_eq!(start_positions(&bench.log_frames()).len(), 1);
    bench.close().await;
    assert_gone(&started);
    local.assert_no_key_opens();
}
