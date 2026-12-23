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
        let runtime = "fixture-runtime";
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
