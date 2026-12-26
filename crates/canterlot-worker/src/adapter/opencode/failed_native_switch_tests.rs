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
