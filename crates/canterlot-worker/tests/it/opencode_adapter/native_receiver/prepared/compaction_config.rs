use super::*;

const VERSION: &str = "2.6.7";
const USER_CONFIG: &str = r#"{"fixture_marker":"ready-main","compaction":{"auto":true}}"#;

fn native_boot_config(bench: &Bench) -> Value {
    let boot = bench
        .fake
        .entries()
        .into_iter()
        .rfind(|entry| entry["boot"] == true)
        .expect("serve boot");
    assert_eq!(boot["env"]["OPENCODE_DISABLE_PROJECT_CONFIG"], "1");
    let config = last_boot_config(bench);
    assert!(has_instruction(&config, "dil-guidance.md"));
    assert!(
        config["plugins"]
            .as_array()
            .is_some_and(|plugins| !plugins.is_empty())
    );
    assert_eq!(
        config["mcp"]["servers"]["canterlot"]["command"][1],
        "mcp-relay"
    );
    config
}

#[tokio::test]
async fn native_compaction_config_on_fresh_launch_without_preset() {
    let (mut bench, local, _) = fixture_with_version(VERSION);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let profile = local.roots[TARGET].join(".config/opencode/opencode.json");
    let project = bench.spec.workdir.join("opencode.json");
    fs::write(&profile, USER_CONFIG).unwrap();
    fs::write(&project, USER_CONFIG).unwrap();
    bench.spec.instructions = instructions(InstructionMode::Clean, "");

    bench.start_ok().await;
    let config = native_boot_config(&bench);
    let requests = bench.fake.requests();
    let create = find_exact(&requests, "POST", "/api/session").unwrap();
    bench.close(CloseMode::Graceful).await;

    assert_eq!(create["body"]["title"], "canterlot");
    assert_eq!(fs::read_to_string(profile).unwrap(), USER_CONFIG);
    assert_eq!(fs::read_to_string(project).unwrap(), USER_CONFIG);
    assert!(!has_instruction(
        &config,
        "opencode-native-instructions/AGENTS.md"
    ));
    assert_eq!(config["compaction"]["auto"], false, "fresh native serve");
}

#[tokio::test]
async fn native_compaction_config_on_resume_with_preset() {
    let (mut bench, local, _) = fixture_with_version(VERSION);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let fresh = bench.start_ok().await;
    bench.close(CloseMode::Graceful).await;
    assert_gone(&fresh);

    let mark = bench.fake.requests().len();
    let boots_before_resume = boots(&bench);
    let mut script = resume_script_for(&fresh.native_conversation_id);
    script.version = format!("opencode v{VERSION}");
    script.set_route(
        "GET",
        "/api/info",
        vec![Reply {
            body: Some(json!({"version": VERSION, "pid": "$PID"})),
            ..Default::default()
        }],
    );
    bench.fake.rewrite(script);
    bench.spec.execution_id = Uuid::now_v7();
    bench.spec.native_conversation_id = Some(fresh.native_conversation_id.clone());
    bench.spec.instructions = preset("Synthetic preset instructions", 1);
    configure(&mut bench, &local, local.pins[TARGET].clone());

    let resumed = bench.start_ok().await;
    let config = native_boot_config(&bench);
    bench.close(CloseMode::Graceful).await;

    assert_eq!(resumed.native_conversation_id, fresh.native_conversation_id);
    assert!(boots(&bench) > boots_before_resume);
    assert!(find_exact(&bench.since(mark), "POST", "/api/session").is_none());
    let path = bench
        .exec_dir
        .join("opencode-native-instructions/AGENTS.md");
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        bench.spec.instructions.text
    );
    assert!(has_instruction(
        &config,
        "opencode-native-instructions/AGENTS.md"
    ));
    assert_eq!(config["compaction"]["auto"], false, "resumed native serve");
}

#[tokio::test]
async fn nonnative_compaction_config_has_no_auto_override() {
    let managed_script = with_go_session_reply(resumable(ready()).0, PermissionMode::Bypass);
    for mut bench in [
        Bench::new(ready()),
        use_go_profile(Bench::new(managed_script), "bypass"),
    ] {
        bench.start_ok().await;
        let config = last_boot_config(&bench);
        bench.close(CloseMode::Graceful).await;
        assert!(config.get("compaction").is_none());
    }
}
