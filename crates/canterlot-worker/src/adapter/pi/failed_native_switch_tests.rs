use super::*;

const B: &str = "opencode-go/pi-fixture-second";

#[tokio::test]
async fn g2_373_pi_restored_model_accepts_followup_in_same_process() {
    failed_prompt(false).await;
}

#[tokio::test]
async fn g2_373_pi_unproved_restore_closes_without_followup_prompt() {
    failed_prompt(true).await;
}

async fn failed_prompt(restore_lies: bool) {
    let mut flags = vec!["--prompt-refused-once"];
    if restore_lies {
        flags.extend(["--lie-model-call", "3"]);
    }
    let (mut bench, local, _) = prepare_fixture(Bench::new(&evidence_path("turn"), &flags), "pi");
    fs::write(bench._root.path().join("second-probe-model"), b"fixture").unwrap();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;
    assert_eq!(bench.adapter.authorize_go_switch(B), Ok(()));
    let mark = bench.log_frames().len();

    let mut switched = bench.input("Switch to approved synthetic model B");
    switched.settings = Some(SettingsChange {
        model: Some(B.into()),
        ..Default::default()
    });
    let outcome = bench.transmit(&switched).await;
    if restore_lies {
        assert!(matches!(outcome, TransmitOutcome::Rejected(reason)
            if reason == "settings_not_applied"));
    } else {
        assert!(matches!(outcome, TransmitOutcome::Rejected(reason)
            if reason.contains("Cannot submit a prompt while compaction is in progress")));
    }
    let frames = bench.log_frames();
    let failure_frames = &frames[mark..];
    let switched_at = model_position(failure_frames, B);
    let refused_at = prompt_position(failure_frames, &switched.text).unwrap();
    let restored_at = model_position(failure_frames, MODEL);
    assert!(switched_at < refused_at && refused_at < restored_at);
    assert!(
        failure_frames[switched_at + 1..refused_at]
            .iter()
            .any(|frame| frame["type"] == "get_state")
    );
    assert!(
        failure_frames[restored_at + 1..]
            .iter()
            .any(|frame| frame["type"] == "get_state")
    );

    // Без переопределения модели: сопровождение после отказа по-прежнему
    // считает действующей привязку A.
    let followup = bench.input("Followup bound to model A");
    let outcome = bench.transmit(&followup).await;
    let frames = bench.log_frames();
    assert_eq!(start_positions(&frames).len(), 1);
    let expected_prompts = if restore_lies {
        assert!(matches!(outcome, TransmitOutcome::Rejected(reason)
            if reason == "settings_not_applied"));
        loop {
            if let AdapterEvent::Diagnostic {
                kind: "settings_restore_failed",
                required: true,
                ..
            } = bench.event().await
            {
                break;
            }
        }
        loop {
            if matches!(bench.event().await, AdapterEvent::ProcessExited { .. }) {
                break;
            }
        }
        vec![switched.text.as_str()]
    } else {
        assert!(matches!(outcome, TransmitOutcome::Accepted(proof)
            if proof.command_id == followup.command_id && proof.kind == "pi_prompt_started"));
        assert_eq!(
            start_ticks(started.cli_pid).unwrap(),
            started.cli_start_ticks
        );
        let (end, _) = bench.until_finished().await;
        assert_eq!(end, RunEnd::Completed);
        vec![switched.text.as_str(), followup.text.as_str()]
    };
    let prompts: Vec<_> = frames[mark..]
        .iter()
        .filter(|frame| frame["type"] == "prompt")
        .map(|frame| frame["message"].as_str().unwrap())
        .collect();
    assert_eq!(prompts, expected_prompts);
    bench.close().await;
    assert_gone(&started);
    local.assert_no_key_opens();
}

fn model_position(frames: &[Value], model: &str) -> usize {
    let model_id = model.split_once('/').unwrap().1;
    frames
        .iter()
        .position(|frame| frame["type"] == "set_model" && frame["modelId"] == model_id)
        .unwrap()
}
