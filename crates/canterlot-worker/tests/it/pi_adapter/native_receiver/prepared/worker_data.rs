use super::*;
use canterlot_worker::{
    adapter::opencode::process::DataLayout, config::OpenCodeConfig,
    machine::go_native::reconcile_profiles,
};
use std::sync::Arc;

#[tokio::test]
async fn shared_home_pi_receiver_and_resume() {
    // HOME заранее известен дочернему процессу. Сам каталог создаёт
    // TempDir, поэтому даже при ошибке стенда нет доступа к чужому HOME.
    if std::env::var_os("CANTERLOT_SYNTHETIC_PI_PARENT").is_none() {
        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", dir.path().join("pi"))
            .env("CANTERLOT_SYNTHETIC_PI_PARENT", dir.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let root = tempfile::Builder::new()
        .prefix("pi")
        .rand_bytes(0)
        .tempdir_in(std::env::var_os("CANTERLOT_SYNTHETIC_PI_PARENT").unwrap())
        .unwrap();
    let bench = Bench::with_root(root, &evidence_path("turn"), &[]);
    let (mut bench, mut local, log) = prepare_fixture(bench, "pi");
    let home = bench._root.path();
    let agent = home.join(".pi/agent");
    seed_agent(&agent, "ready-pi");
    let config = Arc::make_mut(&mut local.config);
    let cfg = OpenCodeConfig::default();
    let layout = DataLayout::for_worker(&cfg, &config.data_dir);
    layout.create().unwrap();
    let db = layout.data_home().join("opencode");
    for path in [db.clone(), agent, home.join(".config/opencode")] {
        fs::create_dir_all(&path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(db.join("opencode.db"), "synthetic").unwrap();
    config.opencode = Some(cfg);
    let main = config
        .go_profiles
        .get_mut(&local.pins[0].profile_name)
        .unwrap();
    main.pi_home = None;
    main.opencode_worker_data = true;
    let pin = &mut local.pins[TARGET];
    config
        .go_profiles
        .get_mut(&pin.profile_name)
        .unwrap()
        .pi_home = Some(home.to_path_buf());
    let profiles = reconcile_profiles(config);
    assert_eq!(profiles.len(), 2);
    assert!(profiles.iter().all(|profile| profile.usable));
    pin.native_profile_id
        .clone_from(&profiles[TARGET].native_profile_id);

    for resume in [false, true] {
        configure(&mut bench, &local, local.pins[TARGET].clone());
        let started = bench.start_ok().await;
        if resume {
            assert_eq!(
                bench.spec.native_conversation_id.as_ref(),
                Some(&started.native_conversation_id)
            );
        }
        if !resume {
            fs::create_dir(bench._root.path().join("projects")).unwrap();
        }
        bench.turn("Say hi").await;
        bench.close().await;
        assert_gone(&started);
        bench.spec.execution_id = Uuid::now_v7();
        bench.spec.native_conversation_id = Some(started.native_conversation_id);
    }
    let rows = observations(&log);
    for op in ["exec", "probe"] {
        let calls = rows
            .iter()
            .filter(|row| row["op"] == op)
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 2);
        for row in calls {
            assert_eq!(row["login"], "ready-pi");
            assert_eq!(row["config"], "ready-pi");
            assert_eq!(row["paths"]["HOME"], row["paths"]["TMPDIR"]);
            let runtime = row["paths"]["HOME"].as_str().unwrap();
            assert!(runtime.starts_with("data/") && !runtime.starts_with("data/opencode/"));
            assert_eq!(
                row["paths"]["XDG_CONFIG_HOME"],
                format!("{runtime}/.config")
            );
            assert_eq!(row["api_key_present"], false);
            assert_eq!(row["inherited"], false);
        }
    }
    local.assert_no_key_opens();
}
