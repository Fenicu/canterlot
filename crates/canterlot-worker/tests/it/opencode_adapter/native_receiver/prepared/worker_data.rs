use super::*;
use canterlot_worker::{
    adapter::opencode::{process, version},
    machine::go_native::reconcile_profiles,
};
use std::sync::Arc;

// Родитель выделяет отдельную конфигурацию XDG до загрузки профилей и
// запуска двойников. Менять окружение многопоточного процесса нельзя.
pub(super) fn in_synthetic_home() -> bool {
    if std::env::var_os("CANTERLOT_SYNTHETIC_HOME").is_some() {
        return true;
    }
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join(".config/opencode");
    fs::create_dir_all(&config).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            std::thread::current().name().unwrap(),
            "--nocapture",
        ])
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| name == "DATABASE_URL"))
        .env("HOME", dir.path())
        .env("PATH", "/usr/bin:/bin")
        .env("CANTERLOT_SYNTHETIC_HOME", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

fn worker_fixture() -> (Bench, Local, PathBuf) {
    let (bench, local, log) = worker_fixture_with_version("2.6.3", false);
    // В прямых тестах адаптера нет наблюдателя. Воспроизводим его запись
    // для синтетического подключения. HTTP-стенд проходит настоящую пробу.
    let path = local
        .config
        .data_dir
        .join(canterlot_worker::machine::go_native::STORE_FILE);
    let mut store: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let witness =
        canterlot_worker::adapter::opencode::auth::connection_witness(&connections(true)).unwrap();
    store["profiles"][&local.pins[TARGET].profile_name]["connection"] = json!(witness);
    fs::write(path, store.to_string()).unwrap();
    (bench, local, log)
}

pub(super) fn worker_fixture_with_version(
    version: &str,
    overridden: bool,
) -> (Bench, Local, PathBuf) {
    let (bench, mut local, log) = fixture_with_version(version);
    let config = Arc::make_mut(&mut local.config);
    let cfg = OpenCodeConfig {
        executable: bench.fake.exe.clone(),
        data_root: overridden.then(|| bench.fake.dir.path().join("custom-root")),
        ..Default::default()
    };
    let layout = DataLayout::for_worker(&cfg, &config.data_dir);
    layout.create().unwrap();
    let db_dir = layout.data_home().join("opencode");
    fs::create_dir(&db_dir).unwrap();
    fs::write(
        db_dir.join("auth.json"),
        r#"{"fixture_marker":"ready-main"}"#,
    )
    .unwrap();
    fs::write(db_dir.join("opencode.db"), "synthetic").unwrap();
    config.opencode = Some(cfg);
    let pin = &mut local.pins[TARGET];
    let section = config.go_profiles.get_mut(&pin.profile_name).unwrap();
    section.opencode_home = None;
    section.opencode_worker_data = true;
    let profiles = reconcile_profiles(config);
    assert!(profiles.iter().all(|profile| profile.usable));
    pin.native_profile_id
        .clone_from(&profiles[TARGET].native_profile_id);
    local.roots[TARGET] = layout.root().to_path_buf();
    (bench, local, log)
}

#[tokio::test]
async fn worker_data_receiver_control() {
    if !in_synthetic_home() {
        return;
    }
    let (mut bench, local, log) = worker_fixture();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let fresh = bench.start_ok().await;
    prompt(&mut bench, &fresh.native_conversation_id, "worker layout").await;
    bench.close(CloseMode::Graceful).await;
    assert_gone(&fresh);
    let rows = observations(&log);
    assert!(rows.iter().any(|row| row["op"] == "serve"));
    for row in rows {
        assert_eq!(row["login"], "ready-main");
        assert_eq!(row["paths"]["XDG_DATA_HOME"], "data/opencode/data");
        assert_eq!(row["paths"]["XDG_CACHE_HOME"], "data/opencode/cache");
        assert_eq!(row["paths"]["XDG_STATE_HOME"], "data/opencode/state");
        assert_eq!(row["api_key_present"], false);
        assert_eq!(row["managed_projection"], false);
        assert_eq!(row["inherited"], false);
    }
    local.assert_no_key_opens();
}

#[tokio::test]
async fn worker_data_excludes_ordinary_version_until_exit() {
    if !in_synthetic_home() {
        return;
    }
    let (mut bench, local, log) = worker_fixture();
    let cfg = local.config.opencode.as_ref().unwrap();
    let layout = DataLayout::for_worker(cfg, &local.config.data_dir);
    let env = process::base_env(std::iter::empty(), &layout, &layout.tmp());
    let check = || version::check_within(&cfg.executable, &env, WAIT);
    assert!(check().await.is_ok());
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;
    let calls = observations(&log).len();
    let busy = check().await;
    use canterlot_worker::adapter::opencode::{catalog_probe, discover, login};
    assert!(discover(cfg, &local.config.data_dir).await.is_err());
    assert!(
        catalog_probe(cfg, &local.config.data_dir, "2.6.3")
            .await
            .is_none()
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_cancel, cancel) = tokio::sync::watch::channel(false);
    login::run(cfg.clone(), local.config.data_dir.clone(), tx, cancel).await;
    assert_eq!(rx.recv().await.unwrap().reason, "server_error");
    assert_eq!(observations(&log).len(), calls);
    bench.close(CloseMode::Graceful).await;
    assert_gone(&started);
    assert!(check().await.is_ok());
    assert!(busy.is_err(), "ordinary CLI entered a live native database");
    local.assert_no_key_opens();
}

#[tokio::test]
async fn two_ordinary_processes_block_worker_data_until_both_exit() {
    if !in_synthetic_home() {
        return;
    }
    let (mut bench, local, log) = worker_fixture();
    let cfg = local.config.opencode.as_ref().unwrap();
    let layout = DataLayout::for_worker(cfg, &local.config.data_dir);
    let env = process::base_env(std::iter::empty(), &layout, &layout.tmp());
    let script = bench.fake.dir.path().join("ordinary");
    fs::write(
        &script,
        "#!/bin/sh\necho '{\"url\":\"http://127.0.0.1:1234\"}'\nread line || exit 0\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let cwd = layout.tmp();
    let spawn = || process::ServerProcess::spawn_probe(&script, &cwd, &env);
    let mut first = spawn().await.unwrap();
    let mut second = spawn().await.unwrap();
    first.ready_url(WAIT).await.unwrap();
    second.ready_url(WAIT).await.unwrap();
    for proc in [&mut first, &mut second] {
        configure(&mut bench, &local, local.pins[TARGET].clone());
        assert_eq!(bench.fail_reason().await, "opencode_database_busy");
        assert!(observations(&log).is_empty());
        proc.close_stdin();
        assert!(proc.wait().await.unwrap().success());
    }
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;
    bench.close(CloseMode::Graceful).await;
    assert_gone(&started);
    local.assert_no_key_opens();
}

#[tokio::test]
async fn changed_connection_after_restart_needs_revision() {
    if !in_synthetic_home() {
        return;
    }
    let (mut bench, local, _) = worker_fixture();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let fresh = bench.start_ok().await;
    bench.close(CloseMode::Graceful).await;
    assert_gone(&fresh);
    let mark = bench.fake.requests().len();
    let mut script = resume_script_for(&fresh.native_conversation_id);
    script.set_route("GET","/api/integration/opencode",vec![Reply {
        body:Some(json!({"data":{"connections":[{"label":"other-login","status":{"status":"connected"}}]}})),
        ..Default::default()
    }]);
    bench.fake.rewrite(script);
    bench.spec.execution_id = Uuid::now_v7();
    bench.spec.native_conversation_id = Some(fresh.native_conversation_id);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let result = bench.start().await;
    if result.is_ok() {
        bench.close(CloseMode::Graceful).await;
    }
    assert!(
        result.is_err(),
        "changed connection was accepted on exact resume"
    );
    assert_eq!(session_effects(&bench.since(mark)), 0);
    local.assert_no_key_opens();
}

#[tokio::test]
async fn cancelled_probe_still_blocks_reconstructed_worker_until_exit() {
    use rustix::process::{Pid, PidfdFlags, pidfd_open};
    use tokio::{
        io::{AsyncWriteExt as _, unix::AsyncFd},
        net::UnixListener,
        time::timeout,
    };
    if !in_synthetic_home() {
        return;
    }
    let (mut bench, local, log) = worker_fixture();
    let cfg = local.config.opencode.as_ref().unwrap();
    let layout = DataLayout::for_worker(cfg, &local.config.data_dir);
    let env = process::base_env(std::iter::empty(), &layout, &layout.tmp());
    let script = bench.fake.dir.path().join("probe");
    let socket = bench.fake.dir.path().join("probe.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::write(
        &script,
        format!(
            r#"#!/usr/bin/python3
import signal, socket
signal.signal(signal.SIGTERM,signal.SIG_IGN)
with socket.socket(socket.AF_UNIX) as s:
    s.connect('{}')
    print('{{"url":"http://127.0.0.1:1234"}}',flush=True)
    s.recv(1)
"#,
            socket.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let mut probe = process::ServerProcess::spawn_probe(&script, &layout.tmp(), &env)
        .await
        .unwrap();
    probe.ready_url(WAIT).await.unwrap();
    let (mut stream, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    let pid = Pid::from_raw(i32::try_from(probe.pid).unwrap()).unwrap();
    #[expect(deprecated)]
    let exit = AsyncFd::new(pidfd_open(pid, PidfdFlags::empty()).unwrap()).unwrap();
    drop(probe);
    let profiles = reconcile_profiles(&local.config);
    assert_eq!(
        profiles[TARGET].native_profile_id,
        local.pins[TARGET].native_profile_id
    );
    configure(&mut bench, &local, local.pins[TARGET].clone());
    assert_eq!(bench.fail_reason().await, "opencode_database_busy");
    assert!(observations(&log).is_empty());
    stream.write_all(b"+").await.unwrap();
    let _ready = timeout(WAIT, exit.readable()).await.unwrap().unwrap();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;
    bench.close(CloseMode::Graceful).await;
    assert_gone(&started);
    local.assert_no_key_opens();
}
