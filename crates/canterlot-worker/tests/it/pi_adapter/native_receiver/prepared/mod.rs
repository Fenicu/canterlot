use super::*;
use canterlot_proto::worker::v1::GoNativeExecutionBinding;
use canterlot_worker::containment::start_ticks;

mod concurrent;
mod local;
mod regressions;
use local::Local;

const TARGET: usize = 1;
const MODEL: &str = "opencode-go/pi-fixture";

fn fixture() -> (Bench, Local, PathBuf) {
    prepare_fixture(Bench::fixture("turn"), "pi")
}

fn prepare_fixture(bench: Bench, harness: &str) -> (Bench, Local, PathBuf) {
    let log = observe(&bench);
    let package = bench.cfg.package_dir.as_ref().unwrap();
    fs::write(
        package.join("package.json"),
        json!({"name":"@earendil-works/pi-coding-agent","version":"1.10.0"}).to_string(),
    )
    .unwrap();
    let local = Local::new(bench._root.path(), harness, MODEL);
    seed_agent(&local.roots[TARGET].join(".pi/agent"), "ready-pi");
    seed_agent(&local.roots[1 - TARGET].join(".pi/agent"), "other-pi");
    seed_agent(bench.cfg.agent_dir.as_deref().unwrap(), "ordinary-pi");
    seed_agent(&bench.home.join(".pi/agent"), "ordinary-pi");
    (bench, local, log)
}

fn configure(bench: &mut Bench, local: &Local, pin: GoNativeExecutionBinding) {
    bench.adapter = prepared_adapter(bench, local, pin);
    bench.spec.model = MODEL.into();
}

fn prepared_adapter(bench: &Bench, local: &Local, pin: GoNativeExecutionBinding) -> PiAdapter {
    let home = &bench.home;
    let mut decoys: Vec<(OsString, OsString)> = [
        ("HOME", home.clone()),
        ("XDG_CONFIG_HOME", home.join("config")),
        ("XDG_DATA_HOME", home.join("data")),
        ("XDG_STATE_HOME", home.join("state")),
        ("XDG_CACHE_HOME", home.join("cache")),
        ("XDG_RUNTIME_DIR", home.join("runtime")),
        ("TMPDIR", home.join("tmp")),
        ("PI_CODING_AGENT_DIR", home.join(".pi/agent")),
    ]
    .into_iter()
    .map(|(key, path)| (key.into(), path.into_os_string()))
    .collect();
    decoys.extend([
        ("OPENCODE_GO_API_KEY".into(), "fixture-inherited-go".into()),
        (
            "CANTERLOT_TEST_INHERITED".into(),
            "fixture-inherited-config".into(),
        ),
    ]);
    PiAdapter::new(
        bench.cfg.clone(),
        bench.exec.clone(),
        Duration::from_secs(10),
    )
    .with_ready_wait(WAIT)
    .with_data_dir(bench.data.clone())
    .with_native_go_profile_for_test(local.config.clone(), pin, decoys)
}

fn assert_gone(started: &Started) {
    assert_ne!(
        start_ticks(started.cli_pid).ok(),
        Some(started.cli_start_ticks)
    );
}

fn assert_receiver(row: &Value) {
    assert_eq!(row["login"], "ready-pi");
    assert_eq!(row["paths"]["HOME"], "native-secondary");
    for (name, suffix) in [
        ("XDG_CONFIG_HOME", ".config"),
        ("XDG_DATA_HOME", ".local/share"),
        ("XDG_STATE_HOME", ".local/state"),
        ("XDG_CACHE_HOME", ".cache"),
    ] {
        assert_eq!(row["paths"][name], format!("native-secondary/{suffix}"));
    }
    assert!(row["paths"]["XDG_RUNTIME_DIR"].is_null());
    assert!(
        row["paths"]["TMPDIR"]
            .as_str()
            .is_some_and(|path| !path.starts_with("home/"))
    );
    assert!(!row["agent"].as_str().unwrap().starts_with("home/"));
    assert_ne!(row["agent"], "owner");
    assert_eq!(row["config"], "ready-pi");
    assert_eq!(row["api_key_present"], false);
    assert_eq!(row["inherited"], false);
}

#[tokio::test]
async fn prepared_secondary_receives_fresh_and_resumed_prompt_with_idle_catalog_slot() {
    let (mut bench, local, log) = fixture();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let fresh = bench.start_ok().await;
    local.assert_no_key_opens();
    local.assert_catalog_available(TARGET);
    bench.turn("Say hi").await;
    local.assert_no_key_opens();
    bench.close().await;
    assert_gone(&fresh);

    bench.spec.execution_id = Uuid::now_v7();
    bench.spec.native_conversation_id = Some(fresh.native_conversation_id.clone());
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let resumed = bench.start_ok().await;
    assert_eq!(resumed.native_conversation_id, fresh.native_conversation_id);
    local.assert_catalog_available(TARGET);
    bench.turn("Say hi").await;
    local.assert_no_key_opens();
    bench.close().await;
    assert_gone(&resumed);

    let rows = observations(&log);
    let children: Vec<_> = rows.iter().filter(|row| row["op"] == "exec").collect();
    assert_eq!(children.len(), 2);
    for (row, started, resume) in [(children[0], fresh, false), (children[1], resumed, true)] {
        assert_receiver(row);
        assert_eq!(row["pid"], started.cli_pid);
        assert_eq!(row["resume"], resume);
    }
    for row in rows.iter().filter(|row| row["op"] == "probe") {
        assert_receiver(row);
        assert!(
            children
                .iter()
                .all(|launch| launch["agent"] != row["agent"])
        );
        assert!(
            children
                .iter()
                .all(|launch| launch["paths"]["TMPDIR"] != row["paths"]["TMPDIR"])
        );
    }
    let frames = bench.log_frames();
    let starts = start_positions(&frames);
    assert_eq!(starts.len(), 2);
    for slice in [&frames[starts[0]..starts[1]], &frames[starts[1]..]] {
        assert!(prompt_position(slice, "Say hi").is_some());
    }
}

#[tokio::test]
async fn prepared_secondary_rejects_mismatched_label_and_missing_login() {
    let (mut bench, local, log) = fixture();
    configure(&mut bench, &local, local.sibling_source_pin(TARGET));
    assert!(bench.start().await.is_err());
    assert!(observations(&log).is_empty());
    assert!(bench.log_frames().is_empty());
    local.assert_no_key_opens();

    fs::remove_file(local.roots[TARGET].join(".pi/agent/auth.json")).unwrap();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    assert!(bench.start().await.is_err());
    assert!(
        bench.log_frames().is_empty(),
        "execution child started without native login"
    );
    for row in observations(&log).iter().filter(|row| row["op"] == "probe") {
        assert_eq!(row["paths"]["HOME"], "native-secondary");
        assert!(row["login"].is_null());
    }
    local.assert_no_key_opens();
}

#[tokio::test]
async fn prepared_secondary_rejects_stale_effects_but_can_stop() {
    for rotate in [true, false] {
        let (mut bench, local, log) = fixture();
        configure(&mut bench, &local, local.pins[TARGET].clone());
        let started = bench.start_ok().await;
        local.assert_catalog_available(TARGET);
        local.assert_no_key_opens();
        if rotate {
            local.rotate_source(TARGET);
        } else {
            // Новый inode даёт наблюдаемую смену входа без доступа к содержимому.
            let login = local.roots[TARGET].join(".pi/agent/auth.json");
            fs::rename(&login, login.with_extension("old")).unwrap();
            seed_agent(login.parent().unwrap(), "other-pi");
        }
        let mark = bench.log_frames().len();
        let boots = observations(&log)
            .iter()
            .filter(|row| row["op"] == "exec")
            .count();
        let input = bench.input("stale Pi input");
        assert!(matches!(
            bench.transmit(&input).await,
            TransmitOutcome::Rejected(_)
        ));
        bench.close().await;
        assert_gone(&started);
        assert!(prompt_position(&bench.log_frames()[mark..], &input.text).is_none());
        assert_eq!(
            observations(&log)
                .iter()
                .filter(|row| row["op"] == "exec")
                .count(),
            boots
        );
        local.assert_no_key_opens();
    }
}

#[tokio::test]
async fn prepared_secondary_file_cannot_resume_with_another_valid_pin() {
    let (mut bench, local, log) = fixture();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;
    bench.close().await;
    assert_gone(&started);
    let mark = bench.starts().len();
    bench.spec.execution_id = Uuid::now_v7();
    bench.spec.native_conversation_id = Some(started.native_conversation_id);
    configure(&mut bench, &local, local.pins[1 - TARGET].clone());
    assert!(bench.start().await.is_err());
    assert_eq!(bench.starts().len(), mark);
    assert_eq!(
        observations(&log)
            .iter()
            .filter(|row| row["op"] == "exec")
            .count(),
        mark
    );
    local.assert_no_key_opens();
}
