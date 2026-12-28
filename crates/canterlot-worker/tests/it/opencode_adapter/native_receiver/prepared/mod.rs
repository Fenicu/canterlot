use std::ffi::OsString;

use super::*;
use canterlot_proto::worker::v1::GoNativeExecutionBinding;
use canterlot_worker::adapter::opencode::auth_cli::STAMP;
use canterlot_worker::containment::start_ticks;

mod local;
mod mutation_boundary;
mod mutation_matrix;
mod readiness;
mod regressions;
mod spawned;
mod worker_data;
use local::Local;

const TARGET: usize = 0;
const MODEL: &str = "opencode-go/deepseek-v4.1-flash";

fn connections(connected: bool) -> Value {
    let list = if connected {
        vec![json!({"label": "fixture-local-login", "status": {"status": "connected"}})]
    } else {
        Vec::new()
    };
    json!({"data": {"connections": list}})
}

fn native_script(script: Script) -> Script {
    native_script_with_version(script, "2.6.3")
}

fn native_script_with_version(mut script: Script, version: &str) -> Script {
    script.version = format!("opencode v{version}");
    script.set_route(
        "GET",
        "/api/info",
        vec![Reply {
            body: Some(json!({"version": version, "pid": "$PID"})),
            ..Default::default()
        }],
    );
    script.set_route(
        "GET",
        "/api/integration/opencode",
        vec![Reply {
            body: Some(connections(true)),
            ..Default::default()
        }],
    );
    script.set_route(
        "GET",
        "/api/model",
        vec![Reply {
            body: Some(json!({"data": [{
                "id": "deepseek-v4.1-flash", "providerID": "opencode-go",
                "title": "Synthetic Go model", "variants": [{"id": "high"}],
                "capabilities": {"tools": true, "input": ["text"], "output": ["text"]},
                "limit": {"context": 200000, "output": 8192}
            }]})),
            ..Default::default()
        }],
    );
    script
}

fn resume_script_for(id: &str) -> Script {
    let mut script = native_script(session_only());
    script.steps.retain(|step| {
        !step
            .expected_path()
            .is_some_and(|path| path == "/api/session")
    });
    let path = format!("/api/session/{id}");
    script.set_route(
        "GET",
        &path,
        vec![go_session_reply(id, PermissionMode::Bypass)],
    );
    script.set_route("PATCH", &path, vec![reply_204()]);
    script.set_route("POST", &format!("{path}/model"), vec![reply_204()]);
    let message = "msg_native_receiver";
    script.steps.push(Step::Expect {
        method: "POST".into(),
        path: format!("{path}/prompt"),
        reply: live_reply(message),
        bind: [(message.into(), "/id".into())].into_iter().collect(),
    });
    script.steps.push(Step::Emit { events: vec![
        json!({"type": "session.inbox.enqueued", "data": {"inboxID": message, "sessionID": id}}),
        json!({"type": "session.inbox.delivered", "data": {"inboxID": message, "sessionID": id}}),
        json!({"type": "session.execution.started", "data": {"sessionID": id}}),
        finish(id),
    ]});
    script
}

fn seed_root(root: &Path, marker: &str) {
    for subdir in [".local/share/opencode", ".config/opencode"] {
        fs::create_dir_all(root.join(subdir)).unwrap();
    }
    for file in [
        ".local/share/opencode/auth.json",
        ".config/opencode/opencode.json",
    ] {
        fs::write(
            root.join(file),
            json!({"fixture_marker": marker}).to_string(),
        )
        .unwrap();
    }
    fs::write(root.join(STAMP), marker).unwrap();
}

fn fixture() -> (Bench, Local, PathBuf) {
    fixture_with_version("2.6.3")
}

fn fixture_with_version(version: &str) -> (Bench, Local, PathBuf) {
    let script = with_go_session_reply(resumable(ready()).0, PermissionMode::Bypass);
    let bench = Bench::new(native_script_with_version(script, version));
    let log = observe(&bench);
    let dir = bench.fake.dir.path();
    let local = Local::new(dir, "opencode", MODEL);
    seed_root(&local.roots[TARGET], "ready-main");
    seed_root(&local.roots[1 - TARGET], "other-main");
    seed_root(&dir.join("decoy-home"), "ordinary-main");
    let owner = dir.join("owner-config");
    fs::create_dir_all(&owner).unwrap();
    fs::write(
        owner.join("opencode.json"),
        json!({"fixture_marker":"ordinary-main"}).to_string(),
    )
    .unwrap();
    (bench, local, log)
}

fn configure(bench: &mut Bench, local: &Local, pin: GoNativeExecutionBinding) {
    let dir = bench.fake.dir.path();
    let home = dir.join("decoy-home");
    let mut decoys: Vec<(OsString, OsString)> = [
        ("HOME", home.clone()),
        ("XDG_CONFIG_HOME", home.join(".config")),
        ("XDG_DATA_HOME", home.join(".local/share")),
        ("XDG_STATE_HOME", home.join(".local/state")),
        ("XDG_CACHE_HOME", home.join(".cache")),
        ("XDG_RUNTIME_DIR", home.join("runtime")),
        ("TMPDIR", home.join("tmp")),
        ("OPENCODE_CONFIG_DIR", home.join(".config/opencode")),
        (
            "OPENCODE_CONFIG",
            home.join(".config/opencode/opencode.json"),
        ),
    ]
    .into_iter()
    .map(|(key, path)| (key.into(), path.into_os_string()))
    .collect();
    decoys.extend([
        (
            "OPENCODE_CONFIG_CONTENT".into(),
            r#"{"fixture_marker":"ordinary-main"}"#.into(),
        ),
        ("OPENCODE_GO_API_KEY".into(), "fixture-inherited-go".into()),
        (
            "CANTERLOT_TEST_INHERITED".into(),
            "fixture-inherited-config".into(),
        ),
    ]);
    let cfg = OpenCodeConfig {
        executable: bench.fake.exe.clone(),
        owner_config: Some(dir.join("owner-config")),
        ..OpenCodeConfig::default()
    };
    bench.adapter = OpenCodeAdapter::new(cfg, bench.exec_dir.clone(), Duration::from_secs(10))
        .with_relay_executable(PathBuf::from("/opt/relay"))
        .with_native_go_profile_for_test(local.config.clone(), pin, decoys);
    bench.spec.model = MODEL.into();
    bench.spec.effort = String::new();
}

fn assert_gone(started: &Started) {
    assert_ne!(
        start_ticks(started.cli_pid).ok(),
        Some(started.cli_start_ticks)
    );
}

fn assert_receiver(row: &Value) {
    assert_eq!(row["login"], "ready-main");
    for (name, path) in [
        ("HOME", "native-main"),
        ("XDG_CONFIG_HOME", "native-main/.config"),
        ("XDG_DATA_HOME", "native-main/.local/share"),
        ("XDG_STATE_HOME", "native-main/.local/state"),
        ("XDG_CACHE_HOME", "native-main/.cache"),
    ] {
        assert_eq!(row["paths"][name], path);
    }
    assert!(row["paths"]["XDG_RUNTIME_DIR"].is_null());
    assert!(row["paths"]["OPENCODE_CONFIG"].is_null());
    assert!(
        row["paths"]["TMPDIR"]
            .as_str()
            .is_some_and(|path| !path.starts_with("decoy-home/"))
    );
    let markers = row["config_markers"].as_array().unwrap();
    assert!(markers.contains(&json!("ready-main")));
    assert!(markers.iter().all(|value| value == "ready-main"));
    assert_eq!(row["managed_projection"], false);
    assert_eq!(row["api_key_present"], false);
    assert_eq!(row["inherited"], false);
}

fn session_effects(requests: &[Value]) -> usize {
    requests
        .iter()
        .filter(|row| {
            matches!(row["method"].as_str(), Some("POST" | "PATCH"))
                && path_of(row).starts_with("/api/session")
        })
        .count()
}

async fn prompt(bench: &mut Bench, session: &str, text: &str) {
    let mark = bench.fake.requests().len();
    let input = bench.input(text);
    bench.accepted(&input).await;
    assert!(
        bench
            .until_finished(input.command_id)
            .await
            .iter()
            .any(|event| matches!(
                event,
                AdapterEvent::RunFinished {
                    end: RunEnd::Completed,
                    ..
                }
            ))
    );
    let requests = bench.since(mark);
    let request = find_exact(&requests, "POST", &format!("/api/session/{session}/prompt")).unwrap();
    assert_eq!(request["body"]["text"], text);
}

#[tokio::test]
async fn prepared_main_receives_fresh_and_resumed_prompt_with_idle_catalog_slot() {
    let (mut bench, local, log) = fixture();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let fresh = bench.start_ok().await;
    local.assert_catalog_available(TARGET);
    local.assert_no_key_opens();
    prompt(
        &mut bench,
        &fresh.native_conversation_id,
        "fresh native main",
    )
    .await;
    local.assert_no_key_opens();
    bench.close(CloseMode::Graceful).await;
    assert_gone(&fresh);

    let mark = bench.fake.requests().len();
    bench
        .fake
        .rewrite(resume_script_for(&fresh.native_conversation_id));
    bench.spec.execution_id = Uuid::now_v7();
    bench.spec.native_conversation_id = Some(fresh.native_conversation_id.clone());
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let resumed = bench.start_ok().await;
    assert_eq!(resumed.native_conversation_id, fresh.native_conversation_id);
    local.assert_catalog_available(TARGET);
    prompt(
        &mut bench,
        &resumed.native_conversation_id,
        "resumed native main",
    )
    .await;
    assert!(find_exact(&bench.since(mark), "POST", "/api/session").is_none());
    local.assert_no_key_opens();
    bench.close(CloseMode::Graceful).await;
    assert_gone(&resumed);

    let rows = observations(&log);
    let serves: Vec<_> = rows.iter().filter(|row| row["op"] == "serve").collect();
    for row in &serves {
        assert_receiver(row);
    }
    for started in [&fresh, &resumed] {
        assert_eq!(
            serves
                .iter()
                .filter(|row| row["pid"] == started.cli_pid)
                .count(),
            1
        );
    }
    for probe in serves
        .iter()
        .filter(|row| row["pid"] != fresh.cli_pid && row["pid"] != resumed.cli_pid)
    {
        for launch in serves
            .iter()
            .filter(|row| row["pid"] == fresh.cli_pid || row["pid"] == resumed.cli_pid)
        {
            assert_ne!(probe["paths"]["TMPDIR"], launch["paths"]["TMPDIR"]);
        }
    }
}

#[tokio::test]
async fn prepared_main_rejects_mismatched_label_and_empty_connections_with_available_model() {
    let (mut bench, local, log) = fixture();
    configure(&mut bench, &local, local.sibling_source_pin(TARGET));
    assert!(bench.start().await.is_err());
    assert!(observations(&log).is_empty());
    assert!(bench.fake.requests().is_empty());
    local.assert_no_key_opens();

    fs::remove_file(local.roots[TARGET].join(".local/share/opencode/auth.json")).unwrap();
    bench
        .fake
        .set_override("GET", "/api/integration/opencode", &connections(false));
    configure(&mut bench, &local, local.pins[TARGET].clone());
    assert!(bench.start().await.is_err());
    assert_eq!(session_effects(&bench.fake.requests()), 0);
    for row in observations(&log).iter().filter(|row| row["op"] == "serve") {
        assert_eq!(row["paths"]["HOME"], "native-main");
        assert!(row["login"].is_null());
        assert_eq!(row["managed_projection"], false);
    }
    local.assert_no_key_opens();
}

#[tokio::test]
async fn prepared_main_checks_source_and_native_login_stamp_before_effect_but_can_stop() {
    for rotate in [true, false] {
        let (mut bench, local, _) = fixture();
        configure(&mut bench, &local, local.pins[TARGET].clone());
        let started = bench.start_ok().await;
        local.assert_catalog_available(TARGET);
        local.assert_no_key_opens();

        // Метка обычного пути не принадлежит подготовленному профилю.
        let ordinary_data = bench.fake.dir.path().join("data/opencode");
        fs::create_dir_all(&ordinary_data).unwrap();
        fs::write(ordinary_data.join(STAMP), "changed ordinary login").unwrap();
        prompt(
            &mut bench,
            &started.native_conversation_id,
            "after ordinary stamp",
        )
        .await;

        if rotate {
            local.rotate_source(TARGET);
        } else {
            // HTTP-соединение и список моделей остаются прежними.
            fs::write(local.roots[TARGET].join(STAMP), "changed native login").unwrap();
        }
        let mark = bench.fake.requests().len();
        let input = bench.input("stale OpenCode input");
        assert!(matches!(
            bench.transmit(&input).await,
            TransmitOutcome::Rejected(_)
        ));
        assert_eq!(session_effects(&bench.since(mark)), 0);
        bench.close(CloseMode::Graceful).await;
        assert_gone(&started);
        local.assert_no_key_opens();
    }
}

#[tokio::test]
async fn prepared_main_session_cannot_resume_with_another_valid_pin() {
    let (mut bench, local, _) = fixture();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;
    bench.close(CloseMode::Graceful).await;
    assert_gone(&started);
    let mark = bench.fake.requests().len();
    bench
        .fake
        .rewrite(resume_script_for(&started.native_conversation_id));
    bench.spec.execution_id = Uuid::now_v7();
    bench.spec.native_conversation_id = Some(started.native_conversation_id);
    configure(&mut bench, &local, local.pins[1 - TARGET].clone());
    assert!(bench.start().await.is_err());
    assert_eq!(session_effects(&bench.since(mark)), 0);
    local.assert_no_key_opens();
}

#[path = "../../../../../src/adapter/opencode/failed_native_switch_tests.rs"]
mod failed_native_switch_tests;
