use super::*;

#[tokio::test]
async fn g2_373_opencode_native_refuses_model_switch_and_keeps_a() {
    const B: &str = "opencode-go/deepseek-v4-pro";
    let (mut bench, local, _) = fixture();
    let mut script = native_script(with_go_session_reply(
        resumable(ready()).0,
        PermissionMode::Bypass,
    ));
    let catalog = &mut script
        .routes
        .iter_mut()
        .find(|route| route.path == "/api/model")
        .unwrap()
        .replies[0]
        .body
        .as_mut()
        .unwrap()["data"];
    let mut second_model = catalog[0].clone();
    second_model["id"] = json!("deepseek-v4-pro");
    catalog.as_array_mut().unwrap().push(second_model);
    bench.fake.rewrite(script);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;
    let mark = bench.fake.requests().len();

    let mut switched = bench.input("Switch to model B");
    switched.settings = Some(SettingsChange {
        model: Some(B.into()),
        ..Default::default()
    });
    assert_eq!(
        bench.adapter.authorize_go_switch(B),
        Err("go_profile_model_disallowed")
    );
    let outcome = bench.transmit(&switched).await;
    assert!(matches!(outcome, TransmitOutcome::Rejected(reason)
        if reason == "go_profile_model_disallowed"));
    assert!(bench.since(mark).is_empty());
    assert_eq!(bench.fake.pids(), vec![started.cli_pid]);

    prompt(
        &mut bench,
        &started.native_conversation_id,
        "Followup bound to model A",
    )
    .await;
    let calls = bench.since(mark);
    let prompts: Vec<_> = calls
        .iter()
        .filter(|request| request["method"] == "POST")
        .collect();
    assert_eq!(prompts.len(), 1);
    assert!(path_of(prompts[0]).ends_with("/prompt"));
    assert_eq!(prompts[0]["body"]["text"], "Followup bound to model A");
    assert_eq!(bench.fake.pids(), vec![started.cli_pid]);
    bench.close(CloseMode::Graceful).await;
    assert_gone(&started);
    local.assert_no_key_opens();
}

#[tokio::test]
async fn g2_373_opencode_restores_native_instructions_after_prompt_refusal() {
    failed_instruction_switch(false).await;
}

#[tokio::test]
async fn g2_373_opencode_failed_native_restore_closes_after_prompt_refusal() {
    failed_instruction_switch(true).await;
}

async fn failed_instruction_switch(fail_restore: bool) {
    let (mut bench, local, _) = fixture();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    assert_eq!(bench.spec.instructions.mode, InstructionMode::Owner);
    let started = bench.start_ok().await;
    let session = &started.native_conversation_id;
    let root = bench.fake.dir.path();
    let mut switched = resume_script_for(session);
    set_prompt_reply(&mut switched, |reply| {
        reply.status = 409;
        reply.body = Some(json!({"_tag": "SyntheticRefusal"}));
    });
    let prompt_step = switched
        .steps
        .iter()
        .position(|step| step.expected_path().is_some_and(|path| path.ends_with("/prompt")))
        .unwrap();
    switched.steps.truncate(prompt_step + 1);
    let mut restored = resume_script_for(session);
    for (script, name) in [(&mut switched, "switched"), (&mut restored, "restored")] {
        script.log = Some(root.join("requests.jsonl"));
        fs::write(root.join(format!("{name}.json")), serde_json::to_vec(script).unwrap())
            .unwrap();
    }

    // Чистый режим наблюдаем по окружению процесса. Перезапуск после отказа
    // должен снова получить режим владельца, даже когда двойник не поднимется.
    let launches = root.join("switch-launches");
    let fake = env!("CARGO_BIN_EXE_fake-opencode");
    let restore_action = if fail_restore { "exit 3" } else { ":" };
    fs::write(
        &bench.fake.exe,
        format!(
            "#!/bin/sh\n\
             if [ \"$OPENCODE_DISABLE_CLAUDE_CODE\" = 1 ]; then\n\
               printf '%s\\n' switched >> '{log}'\n\
               exec '{fake}' --script '{root}/switched.json' \"$@\"\n\
             fi\n\
             printf '%s\\n' restored >> '{log}'\n\
             {restore_action}\n\
             exec '{fake}' --script '{root}/restored.json' \"$@\"\n",
            log = launches.display(),
            root = root.display(),
        ),
    )
    .unwrap();

    let mark = bench.fake.requests().len();
    let mut input = bench.input("Refuse after entering clean mode");
    input.settings = Some(SettingsChange {
        instructions: Some(instructions(InstructionMode::Clean, "")),
        ..Default::default()
    });
    let outcome = bench.transmit(&input).await;
    assert!(matches!(outcome, TransmitOutcome::Rejected(reason) if reason == "SyntheticRefusal"));
    assert_eq!(fs::read_to_string(launches).unwrap(), "switched\nrestored\n");
    assert_gone(&started);

    let terminal = tokio::time::timeout(WAIT, async {
        let mut restarts = Vec::new();
        loop {
            match bench.raw_event().await {
                AdapterEvent::CliRestarted {
                    cli_pid,
                    cli_start_ticks,
                } => {
                    restarts.push((cli_pid, cli_start_ticks));
                    if !fail_restore && restarts.len() == 2 {
                        return restarts;
                    }
                }
                AdapterEvent::ProcessExited { .. } => {
                    assert!(fail_restore, "restoration closed the execution");
                    return restarts;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("restart or exit events");

    let (switched_pid, switched_ticks) = terminal[0];
    assert_ne!(start_ticks(switched_pid).ok(), Some(switched_ticks));
    let followup = "Followup with original instructions";
    let expected_prompts = if fail_restore {
        assert_eq!(terminal.len(), 1);
        let next = bench.input(followup);
        assert!(matches!(bench.transmit(&next).await, TransmitOutcome::Undetermined));
        vec![input.text.as_str()]
    } else {
        assert_ne!(terminal[0], terminal[1]);
        let (pid, ticks) = terminal[1];
        assert_eq!(start_ticks(pid).ok(), Some(ticks));
        prompt(&mut bench, session, followup).await;
        vec![input.text.as_str(), followup]
    };
    let calls = bench.since(mark);
    let prompts: Vec<_> = calls
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/prompt"))
        .map(|request| request["body"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(prompts, expected_prompts);
    let model_pins: Vec<_> = calls
        .iter()
        .filter(|request| request["method"] == "POST" && path_of(request).ends_with("/model"))
        .collect();
    assert_eq!(model_pins.len(), if fail_restore { 2 } else { 4 });
    assert!(model_pins.iter().all(|request| {
        request["body"]["model"]["id"] == "deepseek-v4.1-flash"
            && request["body"]["model"]["providerID"] == "opencode-go"
    }));
    bench.close(CloseMode::Graceful).await;
    for (pid, ticks) in terminal {
        assert_ne!(start_ticks(pid).ok(), Some(ticks));
    }
    local.assert_no_key_opens();
}
