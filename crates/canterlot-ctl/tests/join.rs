//! `canterlot join` против заглушки `WorkerEnroll` с УЦ из теста. Заглушка запоминает,
//! дошёл ли до неё `Join`: при чужом УЦ или чужом имени код не должен уйти.

mod support;

use std::{
    os::unix::fs::PermissionsExt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use canterlot_ctl::{
    cli::{JoinArgs, Version},
    error::CtlError,
    join::join,
    layout::Layout,
    ops::{self, OpKind, OpRecord},
    release::ReleaseSource,
    render::render_worker_unit,
    runner::{FakeRunner, Output},
    state::{self, WorkerClass},
    tls::{new_ca, pin_of},
};
use support::{MACHINE, TOKEN, enroll_stub, home_of, host, release_dir, release_server};

const VERSION: &str = "1.2.3";

fn args(hub: String, pin: String) -> JoinArgs {
    JoinArgs {
        hub,
        pin,
        code: Some("good-code".into()),
        replace: false,
        version: Some(Version::parse(VERSION).unwrap()),
        from_dir: None,
    }
}

/// Адрес, с которого нельзя скачать ничего: `--from-dir` не должен трогать сеть.
fn offline_source() -> ReleaseSource {
    ReleaseSource {
        api_base: "http://127.0.0.1:9/".parse().unwrap(),
        download_base: "http://127.0.0.1:9/".parse().unwrap(),
        repo: "Fenicu/canterlot".into(),
    }
}

fn connected_runner() -> FakeRunner {
    let runner = FakeRunner::new();
    runner.respond(|cmd| {
        (cmd.args.first().map(String::as_str) == Some("status")).then(|| {
            Output::ok(format!(
                r#"{{"version":"{VERSION}","connected":true,"hub_version":"{VERSION}","executions":[]}}"#
            ))
        })
    });
    runner
}

#[tokio::test]
async fn join_refuses_wrong_pin_before_sending_code() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().into(), Some(home_of(dir.path())));
    let ca = new_ca().unwrap();
    let other = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let runner = connected_runner();
    let src = release_server(&[VERSION]).await;
    let err = join(
        &args(stub.addr.to_string(), pin_of(&other.cert_der)),
        &layout,
        &runner,
        &src,
        &host(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CtlError::PinMismatch { .. }), "{err}");
    assert!(!stub.joined(), "the code reached the hub");
    assert!(!layout.worker_config_dir().join("token").exists());
}

#[tokio::test]
async fn join_refuses_san_mismatch_before_sending_code() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().into(), Some(home_of(dir.path())));
    let ca = new_ca().unwrap();
    // Сертификат называет только имя, а машину подключают по адресу.
    let stub = enroll_stub(&ca, &ca, &["hub.example.internal"], "").await;
    let runner = connected_runner();
    let src = release_server(&[VERSION]).await;
    let err = join(
        &args(stub.addr.to_string(), pin_of(&ca.cert_der)),
        &layout,
        &runner,
        &src,
        &host(),
    )
    .await
    .unwrap_err();
    match &err {
        CtlError::SanMismatch { host } => assert_eq!(host, "127.0.0.1"),
        other => panic!("expected san_mismatch, got {other}"),
    }
    assert!(
        err.to_string().contains("canterlot tls add-name 127.0.0.1"),
        "{err}"
    );
    assert!(!stub.joined(), "the code reached the hub");
    assert!(runner.calls().is_empty(), "{:?}", runner.calls());
}

#[tokio::test]
async fn join_refuses_chain_from_another_ca_before_sending_code() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().into(), Some(home_of(dir.path())));
    let pinned = new_ca().unwrap();
    let signer = new_ca().unwrap();
    // `GetCa` отдаёт закреплённый УЦ, но сертификат сервера подписан другим.
    let stub = enroll_stub(&pinned, &signer, &["127.0.0.1"], "").await;
    let runner = connected_runner();
    let src = release_server(&[VERSION]).await;
    let err = join(
        &args(stub.addr.to_string(), pin_of(&pinned.cert_der)),
        &layout,
        &runner,
        &src,
        &host(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CtlError::TlsUntrusted(_)), "{err}");
    assert!(!stub.joined(), "the code reached the hub");
}

#[tokio::test]
async fn join_writes_identity_and_starts_worker() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home.clone()));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let runner = connected_runner();
    let src = release_server(&[VERSION]).await;
    let report = join(
        &args(stub.addr.to_string(), pin_of(&ca.cert_der)),
        &layout,
        &runner,
        &src,
        &host(),
    )
    .await
    .unwrap();
    assert!(stub.joined());
    assert_eq!(report.machine_id.to_string(), MACHINE);

    let config = layout.worker_config_dir();
    let token = config.join("token");
    assert_eq!(std::fs::read_to_string(&token).unwrap(), TOKEN);
    assert_eq!(
        std::fs::metadata(&token).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(
        std::fs::read_to_string(config.join("ca.pem"))
            .unwrap()
            .starts_with("-----BEGIN CERTIFICATE-----")
    );
    let toml = std::fs::read_to_string(config.join("worker.toml")).unwrap();
    assert!(
        toml.contains(&format!("machine_id = \"{MACHINE}\"")),
        "{toml}"
    );
    assert!(
        toml.contains(&format!("hub_url = \"https://{}\"", stub.addr)),
        "{toml}"
    );
    assert_eq!(
        std::fs::read_to_string(layout.worker_unit()).unwrap(),
        render_worker_unit()
    );
    assert_eq!(
        std::fs::read_link(layout.worker_current()).unwrap(),
        std::path::Path::new("releases").join(VERSION)
    );
    assert_eq!(
        std::fs::read_to_string(home.join(".local/opt/canterlot/current/bin/canterlot-worker"))
            .unwrap(),
        format!("worker {VERSION}")
    );

    let calls: Vec<String> = runner
        .calls()
        .iter()
        .map(|c| format!("{} {}", c.program, c.args.join(" ")))
        .collect();
    for want in [
        "sudo -n loginctl enable-linger worker",
        "systemctl --user daemon-reload",
        "systemctl --user enable --now canterlot-worker",
    ] {
        assert!(calls.iter().any(|c| c == want), "{want} not in {calls:?}");
    }
    assert!(
        calls
            .iter()
            .all(|c| !c.contains(TOKEN) && !c.contains("good-code")),
        "a secret reached a command line: {calls:?}"
    );
    assert!(
        calls.iter().any(|c| c.contains("status --json --config")),
        "{calls:?}"
    );
}

/// Как на настоящем хосте: `sudo -n` без прав требует пароль, а свои `loginctl`
/// пользователь выполняет напрямую — и чтение состояния, и включение через polkit.
fn linger_runner(linger: &'static str, enable_ok: bool) -> FakeRunner {
    let runner = connected_runner();
    runner.respond(move |cmd| {
        if cmd.program == "sudo" {
            return Some(Output::failed(1, "a password is required"));
        }
        if cmd.program == "loginctl" && cmd.args.iter().any(|a| a == "show-user") {
            return Some(Output::ok(format!("Linger={linger}\n")));
        }
        if cmd.program == "loginctl" && cmd.args.iter().any(|a| a == "enable-linger") {
            return Some(if enable_ok {
                Output::ok("")
            } else {
                Output::failed(1, "permission denied")
            });
        }
        None
    });
    runner
}

async fn join_with(linger: &'static str, enable_ok: bool) -> (String, Vec<String>) {
    join_with_runner(&linger_runner(linger, enable_ok)).await
}

async fn join_with_runner(runner: &FakeRunner) -> (String, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().into(), Some(home_of(dir.path())));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let src = release_server(&[VERSION]).await;
    let report = join(
        &args(stub.addr.to_string(), pin_of(&ca.cert_der)),
        &layout,
        runner,
        &src,
        &host(),
    )
    .await
    .unwrap();
    let calls: Vec<String> = runner
        .calls()
        .iter()
        .map(|c| format!("{} {}", c.program, c.args.join(" ")))
        .filter(|c| c.contains("loginctl"))
        .collect();
    (report.to_string(), calls)
}

#[tokio::test]
async fn join_does_not_warn_about_linger_when_it_is_on() {
    let (text, calls) = join_with("yes", true).await;
    assert!(
        !text.contains("the worker stops when you log out"),
        "{text}"
    );
    assert!(
        calls
            .iter()
            .any(|c| c.contains("show-user worker -p Linger")),
        "{calls:?}"
    );
}

#[tokio::test]
async fn join_warns_about_linger_only_when_it_stays_off() {
    let (text, _) = join_with("no", true).await;
    assert!(text.contains("the worker stops when you log out"), "{text}");
    let (text, _) = join_with("no", false).await;
    assert!(text.contains("the worker stops when you log out"), "{text}");
}

#[tokio::test]
async fn join_reads_linger_without_sudo_and_enables_it_for_the_own_user() {
    let runner = connected_runner();
    let on = Arc::new(AtomicBool::new(false));
    let seen = on.clone();
    runner.respond(move |cmd| {
        if cmd.program == "sudo" {
            return Some(Output::failed(1, "a password is required"));
        }
        if cmd.program == "loginctl" && cmd.args.iter().any(|a| a == "show-user") {
            let value = if seen.load(Ordering::SeqCst) {
                "yes"
            } else {
                "no"
            };
            return Some(Output::ok(format!("Linger={value}\n")));
        }
        if cmd.program == "loginctl" && cmd.args.iter().any(|a| a == "enable-linger") {
            seen.store(true, Ordering::SeqCst);
            return Some(Output::ok(""));
        }
        None
    });
    let (text, calls) = join_with_runner(&runner).await;
    assert!(
        !text.contains("the worker stops when you log out"),
        "{text}"
    );
    assert!(
        calls.iter().any(|c| c == "loginctl enable-linger worker"),
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|c| c == "loginctl show-user worker -p Linger"),
        "{calls:?}"
    );
    assert!(!calls.iter().any(|c| c.contains("sudo")), "{calls:?}");
}

#[tokio::test]
async fn join_warns_when_neither_plain_nor_sudo_enable_works() {
    let runner = linger_runner("no", false);
    let (text, calls) = join_with_runner(&runner).await;
    assert!(text.contains("the worker stops when you log out"), "{text}");
    for want in [
        "loginctl enable-linger worker",
        "sudo -n loginctl enable-linger worker",
        "loginctl show-user worker -p Linger",
    ] {
        assert!(calls.iter().any(|c| c == want), "{want} not in {calls:?}");
    }
}

#[tokio::test]
async fn join_from_dir_uses_no_network() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home.clone()));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let runner = connected_runner();
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let mut args = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    args.version = None;
    args.from_dir = Some(release.path().to_path_buf());
    let report = join(&args, &layout, &runner, &offline_source(), &host())
        .await
        .unwrap();
    assert!(stub.joined());
    assert_eq!(report.version.as_str(), VERSION);
    assert_eq!(
        std::fs::read_to_string(home.join(".local/opt/canterlot/current/bin/canterlot-worker"))
            .unwrap(),
        format!("worker {VERSION}")
    );
    assert!(release.path().join("SHA256SUMS").is_file());
}

#[tokio::test]
async fn join_from_dir_with_bad_checksum_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().into(), Some(home_of(dir.path())));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let runner = connected_runner();
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let worker = release.path().join(format!(
        "canterlot-worker-{VERSION}-x86_64-linux-gnu.tar.gz"
    ));
    std::fs::write(&worker, b"tampered").unwrap();
    let mut args = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    args.version = None;
    args.from_dir = Some(release.path().to_path_buf());
    match join(&args, &layout, &runner, &offline_source(), &host()).await {
        Err(CtlError::ChecksumMismatch(name)) => {
            assert_eq!(name, worker.file_name().unwrap().to_str().unwrap());
        }
        other => panic!("expected checksum_mismatch, got {other:?}"),
    }
    assert!(!layout.worker_current().exists());
    assert!(
        !stub.joined(),
        "the one-time code was redeemed before bundle validation"
    );
    assert!(!layout.worker_config_dir().join("token").exists());
    assert!(!layout.worker_data_dir().join(FLOOR_ROLLBACK).exists());
}

#[tokio::test]
async fn join_refuses_second_identity_without_replace() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().into(), Some(home_of(dir.path())));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let runner = connected_runner();
    let src = release_server(&[VERSION]).await;
    let join_args = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    join(&join_args, &layout, &runner, &src, &host())
        .await
        .unwrap();
    stub.join_called
        .store(false, std::sync::atomic::Ordering::SeqCst);

    let err = join(&join_args, &layout, &runner, &src, &host())
        .await
        .unwrap_err();
    assert!(matches!(err, CtlError::AlreadyJoined), "{err}");
    assert!(!stub.joined(), "a second code exchange started");
}

#[tokio::test]
async fn join_reports_refused_code_without_echoing_it() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().into(), Some(home_of(dir.path())));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let runner = connected_runner();
    let src = release_server(&[VERSION]).await;
    let mut join_args = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    join_args.code = Some("used-code-value".into());
    let err = join(&join_args, &layout, &runner, &src, &host())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("join_code_invalid"), "{err}");
    assert!(!err.to_string().contains("used-code-value"));
    assert!(!layout.worker_config_dir().join("token").exists());
}

fn retained_worker(layout: &Layout, data_dir: &std::path::Path) {
    let config = layout.worker_config_dir();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("worker.toml"),
        format!(
            "hub_url = \"https://127.0.0.1:7443\"\nmachine_id = \"00000000-0000-7000-8000-000000000005\"\ninstallation_id = \"00000000-0000-7000-8000-000000000001\"\nrestore_generation = \"00000000-0000-7000-8000-000000000002\"\ndata_dir = {:?}\n",
            data_dir.display().to_string()
        ),
    )
    .unwrap();
    std::fs::write(config.join("token"), TOKEN).unwrap();
}

fn private_data_dir(path: &std::path::Path) {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .unwrap();
}

fn write_private(path: &std::path::Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

const FLOOR_GEN: &str = "00000000-0000-7000-8000-000000000003";
const FLOOR_ROLLBACK: &str = ".bound-reader-rollback.toml";
const FLOOR_WITNESS: &str = ".bound-reader-floor.toml";

#[tokio::test]
async fn retained_join_refuses_floor_and_plain_keeps_compatibility() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let data_dir = layout.worker_data_dir();
    private_data_dir(&data_dir);
    write_private(
        &data_dir.join("hub.toml"),
        format!("restore_generation = {{ version = 2, uuid = \"{FLOOR_GEN}\" }}\n").as_bytes(),
    );
    write_private(&data_dir.join(FLOOR_WITNESS), b"version = 2\n");
    retained_worker(&layout, &data_dir);
    let config_before =
        std::fs::read_to_string(layout.worker_config_dir().join("worker.toml")).unwrap();
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let runner = connected_runner();
    let src = release_server(&[VERSION]).await;
    let floor_args = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    let err = join(&floor_args, &layout, &runner, &src, &host())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("worker_reader_floor_requires_floor_aware_target"),
        "{err}"
    );
    assert!(!stub.joined());
    assert!(!layout.worker_current().exists());
    assert!(!layout.worker_unit().exists());
    assert_eq!(
        std::fs::read_to_string(layout.worker_config_dir().join("worker.toml")).unwrap(),
        config_before
    );
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
    let rec = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
    assert!(matches!(
        rec.result,
        Some(canterlot_ctl::ops::OpResult::FailedBeforeChange { .. })
    ));

    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let data_dir = layout.worker_data_dir();
    private_data_dir(&data_dir);
    write_private(
        &data_dir.join("hub.toml"),
        format!("restore_generation = \"{FLOOR_GEN}\"\n").as_bytes(),
    );
    retained_worker(&layout, &data_dir);
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let runner = connected_runner();
    let src = release_server(&[VERSION]).await;
    let plain_args = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    let report = join(&plain_args, &layout, &runner, &src, &host())
        .await
        .unwrap();
    assert_eq!(report.version.as_str(), VERSION);
    assert!(!stub.joined());
    assert_eq!(
        std::fs::read_link(layout.worker_current()).unwrap(),
        std::path::Path::new("releases").join(VERSION)
    );
    assert!(layout.worker_unit().is_file());
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
    assert_eq!(
        std::fs::read_to_string(data_dir.join("hub.toml")).unwrap(),
        format!("restore_generation = \"{FLOOR_GEN}\"\n")
    );
}

#[tokio::test]
async fn join_preserves_interrupted_update_record() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let config = layout.worker_config_dir();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("worker.toml"), "").unwrap();
    std::fs::write(config.join("token"), TOKEN).unwrap();
    std::fs::create_dir_all(layout.worker_unit().parent().unwrap()).unwrap();
    std::fs::write(layout.worker_unit(), "unit").unwrap();
    let rec = ops::begin(
        &layout.worker_ops_dir(),
        OpRecord::new(OpKind::Update, Some(Version::parse("1.76.0").unwrap())),
    )
    .unwrap();
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let runner = connected_runner();
    let src = release_server(&[VERSION]).await;
    let err = join(
        &args(stub.addr.to_string(), pin_of(&ca.cert_der)),
        &layout,
        &runner,
        &src,
        &host(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CtlError::AlreadyJoined), "{err}");
    assert!(!stub.joined());
    let still = ops::unfinished(&layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(still.id, rec.id);
    assert_eq!(still.kind, OpKind::Update);
    assert_eq!(still.result, None);
    assert_eq!(
        state::classify_worker(&layout).unwrap(),
        WorkerClass::Partial(rec.id.clone())
    );

    let mut replace = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    replace.replace = true;
    let err = join(&replace, &layout, &runner, &src, &host())
        .await
        .unwrap_err();
    assert!(matches!(err, CtlError::Unfinished(_)), "{err}");
    assert!(!stub.joined());
    let still = ops::unfinished(&layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(still.id, rec.id);
    assert_eq!(still.result, None);
}

#[tokio::test]
async fn join_parent_sync_failure_keeps_marker_and_does_not_enable_unit() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let runner = connected_runner();
    let src = release_server(&[VERSION]).await;
    canterlot_ctl::fsx::fail_next_symlink_parent_sync();
    let err = join(
        &args(stub.addr.to_string(), pin_of(&ca.cert_der)),
        &layout,
        &runner,
        &src,
        &host(),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("join_current_link_sync_failed"),
        "{err}"
    );
    assert_eq!(
        std::fs::read_link(layout.worker_current()).unwrap(),
        std::path::Path::new("releases").join(VERSION)
    );
    assert!(!layout.worker_unit().exists());
    assert!(!runner.calls().iter().any(|c| {
        c.program == "systemctl" && c.args.iter().any(|a| a == "enable" || a == "restart")
    }));
    let rec = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
    assert!(
        matches!(
            rec.result,
            Some(canterlot_ctl::ops::OpResult::NeedsOwner { .. })
        ),
        "{:?}",
        rec.result
    );
    assert!(!matches!(
        rec.result,
        Some(canterlot_ctl::ops::OpResult::FailedBeforeChange { .. })
    ));
    assert!(layout.worker_data_dir().join(FLOOR_ROLLBACK).is_file());
    assert_eq!(
        std::fs::read_to_string(layout.worker_data_dir().join(FLOOR_ROLLBACK)).unwrap(),
        format!("version = 1\noperation = \"{}\"\n", rec.id)
    );
    dir.close().unwrap();
}

fn marker_bytes(operation: &str) -> Vec<u8> {
    format!("version = 1\noperation = \"{operation}\"\n").into_bytes()
}

fn connected_version_runner(version: &'static str) -> FakeRunner {
    let runner = FakeRunner::new();
    runner.respond(move |cmd| {
        (cmd.args.first().map(String::as_str) == Some("status")).then(|| {
            Output::ok(format!(
                r#"{{"version":"{version}","connected":true,"hub_version":"{version}","executions":[]}}"#
            ))
        })
    });
    runner
}

#[tokio::test]
async fn join_replace_checks_compatibility_before_redeeming_code() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let data_dir = layout.worker_data_dir();
    private_data_dir(&data_dir);
    write_private(
        &data_dir.join("hub.toml"),
        format!("restore_generation = {{ version = 2, uuid = \"{FLOOR_GEN}\" }}\n").as_bytes(),
    );
    write_private(&data_dir.join(FLOOR_WITNESS), b"version = 2\n");
    retained_worker(&layout, &data_dir);
    std::fs::create_dir_all(layout.worker_unit().parent().unwrap()).unwrap();
    std::fs::write(layout.worker_unit(), "existing-unit").unwrap();
    let config_before =
        std::fs::read_to_string(layout.worker_config_dir().join("worker.toml")).unwrap();
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let runner = connected_runner();
    let src = release_server(&[VERSION]).await;
    let mut replace = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    replace.replace = true;
    let err = join(&replace, &layout, &runner, &src, &host())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("worker_reader_floor_requires_floor_aware_target"),
        "{err}"
    );
    assert!(
        !stub.joined(),
        "replace consumed the fresh code before floor check"
    );
    assert_eq!(
        std::fs::read_to_string(layout.worker_config_dir().join("worker.toml")).unwrap(),
        config_before
    );
    assert_eq!(
        std::fs::read_to_string(layout.worker_unit()).unwrap(),
        "existing-unit"
    );
    assert!(!layout.worker_current().exists());
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
}

#[tokio::test]
async fn join_transient_failure_retry_needs_no_second_exchange() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home.clone()));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let src = release_server(&[VERSION]).await;
    let mut first_host = host();
    first_host.self_exe = Some(home.join("missing-self-exe"));
    let err = join(
        &args(stub.addr.to_string(), pin_of(&ca.cert_der)),
        &layout,
        &connected_runner(),
        &src,
        &first_host,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CtlError::Io(_)), "{err}");
    assert!(stub.joined());
    assert_eq!(stub.join_requests(), 1);
    assert_eq!(stub.accepted_exchanges(), 1);
    assert!(layout.worker_config_dir().join("token").is_file());
    assert!(!layout.worker_current().exists());
    assert!(!layout.worker_unit().exists());
    let first = ops::unfinished(&layout.worker_ops_dir())
        .unwrap()
        .expect("proven identity failure remains resumable");
    assert_eq!(first.result, None);
    assert_eq!(first.phase, "identity");
    assert_eq!(
        first.details.join_machine_id.map(|id| id.to_string()),
        Some(MACHINE.to_owned())
    );
    assert_eq!(
        first.details.join_installation_id.map(|id| id.to_string()),
        Some(support::INSTALLATION.to_owned())
    );
    let expected_hub = format!("https://{}", stub.addr);
    assert_eq!(
        first.details.join_hub_endpoint.as_deref(),
        Some(expected_hub.as_str())
    );
    assert_eq!(
        std::fs::read(layout.worker_data_dir().join(FLOOR_ROLLBACK)).unwrap(),
        marker_bytes(&first.id.0)
    );

    stub.join_called.store(false, Ordering::SeqCst);
    let report = join(
        &args(stub.addr.to_string(), pin_of(&ca.cert_der)),
        &layout,
        &connected_runner(),
        &src,
        &host(),
    )
    .await
    .unwrap();
    assert_eq!(report.version.as_str(), VERSION);
    assert_eq!(stub.join_requests(), 1);
    assert_eq!(stub.accepted_exchanges(), 1);
    assert!(!stub.joined(), "resume exchanged the code a second time");
    let done = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(done.id, first.id);
    assert_eq!(done.result, Some(canterlot_ctl::ops::OpResult::Done));
    assert_eq!(
        std::fs::read_link(layout.worker_current()).unwrap(),
        std::path::Path::new("releases").join(VERSION)
    );
    assert!(layout.worker_unit().is_file());
    assert!(!layout.worker_data_dir().join(FLOOR_ROLLBACK).exists());
}

#[tokio::test]
async fn join_installs_ctl_under_its_own_version() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home.clone()));
    let exe = home.join("join-ctl-exe");
    std::fs::write(&exe, b"join-ctl-exact-bytes").unwrap();
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let src = release_server(&[VERSION]).await;
    let mut with_exe = host();
    with_exe.self_exe = Some(exe);
    join(
        &args(stub.addr.to_string(), pin_of(&ca.cert_der)),
        &layout,
        &connected_runner(),
        &src,
        &with_exe,
    )
    .await
    .unwrap();
    let own = Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let ctl = layout.worker_ctl(&own);
    assert_eq!(
        std::fs::read_to_string(&ctl).unwrap(),
        "join-ctl-exact-bytes"
    );
    assert_eq!(std::fs::read_link(layout.worker_ctl_link()).unwrap(), ctl);
    if own.as_str() != VERSION {
        assert!(
            !layout
                .worker_ctl(&Version::parse(VERSION).unwrap())
                .exists()
        );
    }
}

#[tokio::test]
async fn join_floor_aware_forward_preserves_unproven_marker_but_clears_settled_one() {
    let floor = "1.76.0";
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let data_dir = layout.worker_data_dir();
    private_data_dir(&data_dir);
    let marker = marker_bytes("00000000-0000-7000-8000-000000000099");
    write_private(&data_dir.join(FLOOR_ROLLBACK), &marker);
    retained_worker(&layout, &data_dir);
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), floor);
    let mut join_args = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    join_args.version = None;
    join_args.from_dir = Some(release.path().to_path_buf());
    let err = join(
        &join_args,
        &layout,
        &connected_version_runner(floor),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("join_marker_unresolved"), "{err}");
    assert!(!stub.joined());
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        marker
    );
    let rec = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
    assert!(matches!(
        rec.result,
        Some(canterlot_ctl::ops::OpResult::NeedsOwner { .. })
    ));

    // A marker whose operation record is settled in worker ops can be cleared after
    // the live worker is verified connected.
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let data_dir = layout.worker_data_dir();
    private_data_dir(&data_dir);
    let mut stale = OpRecord::new(OpKind::Update, Some(Version::parse(floor).unwrap()));
    let stale_id = stale.id.0.clone();
    ops::begin(&layout.worker_ops_dir(), stale.clone()).unwrap();
    ops::finish(
        &layout.worker_ops_dir(),
        &mut stale,
        canterlot_ctl::ops::OpResult::FailedBeforeChange {
            reason: "old settled update".into(),
        },
    )
    .unwrap();
    let stale_marker = marker_bytes(&stale_id);
    write_private(&data_dir.join(FLOOR_ROLLBACK), &stale_marker);
    retained_worker(&layout, &data_dir);
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), floor);
    let mut join_args = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    join_args.version = None;
    join_args.from_dir = Some(release.path().to_path_buf());
    let report = join(
        &join_args,
        &layout,
        &connected_version_runner(floor),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap();
    assert_eq!(report.version.as_str(), floor);
    assert!(!stub.joined());
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
}

#[tokio::test]
async fn join_daemon_reload_failure_resumes_same_operation_without_second_exchange() {
    let floor = "1.76.0";
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), floor);
    let mut join_args = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    join_args.version = None;
    join_args.from_dir = Some(release.path().to_path_buf());

    let failing = connected_version_runner(floor);
    failing.script(
        "systemctl",
        &["--user", "daemon-reload"],
        Output::failed(1, "reload failed"),
    );
    let err = join(&join_args, &layout, &failing, &offline_source(), &host())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("daemon-reload"), "{err}");
    assert_eq!(stub.accepted_exchanges(), 1);
    assert!(layout.worker_config_dir().join("token").is_file());
    assert!(layout.worker_unit().is_file());
    assert_eq!(
        std::fs::read_link(layout.worker_current()).unwrap(),
        std::path::Path::new("releases").join(floor)
    );
    let first = ops::unfinished(&layout.worker_ops_dir())
        .unwrap()
        .expect("resumable join remains unfinished");
    assert_eq!(first.result, None);
    assert_eq!(first.phase, "unit");

    stub.join_called.store(false, Ordering::SeqCst);
    let report = join(
        &join_args,
        &layout,
        &connected_version_runner(floor),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap();
    assert_eq!(report.version.as_str(), floor);
    assert_eq!(stub.accepted_exchanges(), 1);
    assert!(!stub.joined(), "resume exchanged the code again");
    let done = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(done.id, first.id);
    assert_eq!(done.result, Some(canterlot_ctl::ops::OpResult::Done));
    assert!(!layout.worker_data_dir().join(FLOOR_ROLLBACK).exists());
}

#[tokio::test]
async fn join_replace_daemon_reload_failure_resumes_without_second_exchange() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home.clone()));
    let data_dir = layout.worker_data_dir();
    retained_worker(&layout, &data_dir);
    std::fs::create_dir_all(layout.worker_unit().parent().unwrap()).unwrap();
    std::fs::write(layout.worker_unit(), "old-unit").unwrap();
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let mut replace = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    replace.replace = true;
    replace.version = None;
    replace.from_dir = Some(release.path().to_path_buf());

    let failing = connected_runner();
    failing.script(
        "systemctl",
        &["--user", "daemon-reload"],
        Output::failed(1, "reload failed"),
    );
    let err = join(&replace, &layout, &failing, &offline_source(), &host())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("daemon-reload"), "{err}");
    assert_eq!(stub.accepted_exchanges(), 1);
    assert_eq!(
        std::fs::read_to_string(layout.worker_unit()).unwrap(),
        render_worker_unit()
    );
    let marker = data_dir.join(FLOOR_ROLLBACK);
    let first = ops::unfinished(&layout.worker_ops_dir())
        .unwrap()
        .expect("resumable replace remains unfinished");
    assert_eq!(first.result, None);
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap(),
        String::from_utf8(marker_bytes(&first.id.0)).unwrap()
    );

    stub.join_called.store(false, Ordering::SeqCst);
    let healthy = connected_runner();
    let report = join(&replace, &layout, &healthy, &offline_source(), &host())
        .await
        .unwrap();
    assert_eq!(report.version.as_str(), VERSION);
    assert_eq!(stub.accepted_exchanges(), 1);
    assert!(!stub.joined(), "replace resume exchanged the code again");
    let done = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(done.id, first.id);
    assert_eq!(done.result, Some(canterlot_ctl::ops::OpResult::Done));
    assert!(!marker.exists());
    assert!(
        healthy
            .calls()
            .iter()
            .any(|c| { c.program == "systemctl" && c.args.iter().any(|a| a == "restart") }),
        "replace retry must restart the replaced unit"
    );
}

#[tokio::test]
async fn join_resumes_interrupted_fetch_operation_with_same_marker_and_no_new_record() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let pin = pin_of(&ca.cert_der);
    let version = Version::parse(VERSION).unwrap();
    let data_dir = layout.worker_data_dir();
    private_data_dir(&data_dir);
    let mut rec = OpRecord::new(OpKind::Install, Some(version.clone()));
    rec.details.join_context = Some(format!("{}|{}", stub.addr, pin.trim().to_ascii_lowercase()));
    rec.details.join_replace = Some(false);
    rec.details.join_resume = Some(false);
    rec.details.join_gate_dirs = vec![data_dir.clone()];
    let rec = ops::begin(&layout.worker_ops_dir(), rec).unwrap();
    write_private(&data_dir.join(FLOOR_ROLLBACK), &marker_bytes(&rec.id.0));
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let mut join_args = args(stub.addr.to_string(), pin);
    join_args.version = Some(version);
    join_args.from_dir = Some(release.path().to_path_buf());

    let report = join(
        &join_args,
        &layout,
        &connected_runner(),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap();
    assert_eq!(report.version.as_str(), VERSION);
    assert_eq!(stub.accepted_exchanges(), 1);
    let done = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(done.id, rec.id, "interrupted join was not resumed");
    assert_eq!(done.result, Some(canterlot_ctl::ops::OpResult::Done));
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
    assert_eq!(
        std::fs::read_link(layout.worker_current()).unwrap(),
        std::path::Path::new("releases").join(VERSION)
    );
}

#[tokio::test]
async fn join_resumes_after_identity_without_exchange_or_second_record() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home.clone()));
    let data_dir = layout.worker_data_dir();
    retained_worker(&layout, &data_dir);
    std::fs::create_dir_all(layout.worker_unit().parent().unwrap()).unwrap();
    std::fs::write(layout.worker_unit(), "old-unit").unwrap();
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let mut replace = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    replace.replace = true;
    replace.version = None;
    replace.from_dir = Some(release.path().to_path_buf());
    let mut first_host = host();
    first_host.self_exe = Some(home.join("missing-self-exe"));
    let err = join(
        &replace,
        &layout,
        &connected_runner(),
        &offline_source(),
        &first_host,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CtlError::Io(_)), "{err}");
    assert_eq!(stub.join_requests(), 1);
    assert_eq!(stub.accepted_exchanges(), 1);
    let first = ops::unfinished(&layout.worker_ops_dir())
        .unwrap()
        .expect("proven identity failure remains resumable");
    assert_eq!(first.result, None);
    assert_eq!(first.phase, "identity");
    assert_eq!(
        first.details.join_machine_id.map(|id| id.to_string()),
        Some(MACHINE.to_owned())
    );
    let token_before = std::fs::read(layout.worker_config_dir().join("token")).unwrap();
    let config_before =
        std::fs::read_to_string(layout.worker_config_dir().join("worker.toml")).unwrap();
    let ca_before = std::fs::read(layout.worker_config_dir().join("ca.pem")).unwrap();
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        marker_bytes(&first.id.0)
    );

    stub.join_called.store(false, Ordering::SeqCst);
    let healthy = connected_runner();
    let report = join(&replace, &layout, &healthy, &offline_source(), &host())
        .await
        .unwrap();
    assert_eq!(report.version.as_str(), VERSION);
    assert_eq!(stub.join_requests(), 1);
    assert_eq!(stub.accepted_exchanges(), 1);
    assert!(!stub.joined());
    let done = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(done.id, first.id);
    assert_eq!(done.result, Some(canterlot_ctl::ops::OpResult::Done));
    assert_eq!(
        std::fs::read(layout.worker_config_dir().join("token")).unwrap(),
        token_before
    );
    assert_eq!(
        std::fs::read_to_string(layout.worker_config_dir().join("worker.toml")).unwrap(),
        config_before
    );
    assert_eq!(
        std::fs::read(layout.worker_config_dir().join("ca.pem")).unwrap(),
        ca_before
    );
    assert_eq!(
        std::fs::read_to_string(layout.worker_unit()).unwrap(),
        render_worker_unit()
    );
    assert_eq!(
        std::fs::read_link(layout.worker_current()).unwrap(),
        std::path::Path::new("releases").join(VERSION)
    );
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
    assert!(
        healthy
            .calls()
            .iter()
            .any(|c| { c.program == "systemctl" && c.args.iter().any(|a| a == "restart") })
    );
}

#[tokio::test]
async fn join_finalization_succeeds_while_short_ops_lock_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let src = release_server(&[VERSION]).await;
    let _short = ops::lock(&layout.worker_ops_dir()).unwrap();
    let report = join(
        &args(stub.addr.to_string(), pin_of(&ca.cert_der)),
        &layout,
        &connected_runner(),
        &src,
        &host(),
    )
    .await
    .unwrap();
    assert_eq!(report.version.as_str(), VERSION);
    let done = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(done.result, Some(canterlot_ctl::ops::OpResult::Done));
    assert!(!layout.worker_data_dir().join(FLOOR_ROLLBACK).exists());
}

#[tokio::test]
async fn join_while_another_join_guard_is_held_does_not_supersede_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let src = release_server(&[VERSION]).await;
    let ops_dir = layout.worker_ops_dir();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let guard_thread = std::thread::spawn(move || {
        let _guard = ops::lock_operation(&ops_dir).expect("operation guard");
        locked_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    locked_rx.recv().unwrap();
    let err = join(
        &args(stub.addr.to_string(), pin_of(&ca.cert_der)),
        &layout,
        &connected_runner(),
        &src,
        &host(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, CtlError::Busy(_) | CtlError::Unfinished(_)),
        "{err:?}"
    );
    assert_eq!(stub.accepted_exchanges(), 0);
    assert!(!layout.worker_config_dir().join("token").exists());
    assert!(ops::unfinished(&layout.worker_ops_dir()).unwrap().is_none());
    release_tx.send(()).unwrap();
    guard_thread.join().unwrap();
    join(
        &args(stub.addr.to_string(), pin_of(&ca.cert_der)),
        &layout,
        &connected_runner(),
        &src,
        &host(),
    )
    .await
    .unwrap();
    assert_eq!(stub.accepted_exchanges(), 1);
}

#[tokio::test]
async fn join_uncertain_exchange_after_redemption_blocks_replay_even_with_replace() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let mut join_args = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    join_args.version = None;
    join_args.from_dir = Some(release.path().to_path_buf());
    let config = layout.worker_config_dir();
    std::fs::create_dir_all(config.join("token")).unwrap();

    let err = join(
        &join_args,
        &layout,
        &connected_runner(),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("join_exchange_uncertain"), "{err}");
    assert_eq!(stub.join_requests(), 1);
    assert_eq!(stub.accepted_exchanges(), 1);
    let first = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
    match &first.result {
        Some(canterlot_ctl::ops::OpResult::NeedsOwner { steps }) => {
            let text = steps.join("\n");
            assert!(text.contains("join_exchange_uncertain"), "{text}");
            assert!(text.contains("fresh code"), "{text}");
            assert!(text.contains("join --replace"), "{text}");
        }
        other => panic!("expected NeedsOwner, got {other:?}"),
    }
    let data_dir = layout.worker_data_dir();
    let marker = marker_bytes(&first.id.0);
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        marker
    );
    let record_text =
        std::fs::read_to_string(layout.worker_ops_dir().join(format!("{}.json", first.id)))
            .unwrap();
    assert!(!record_text.contains("good-code"), "{record_text}");
    assert!(!record_text.contains(TOKEN), "{record_text}");
    assert!(!layout.worker_current().exists());
    assert!(!layout.worker_unit().exists());

    stub.join_called.store(false, Ordering::SeqCst);
    let replay = join(
        &join_args,
        &layout,
        &connected_runner(),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap_err();
    assert!(
        replay.to_string().contains("join_exchange_uncertain"),
        "{replay}"
    );
    assert_eq!(stub.join_requests(), 1);
    assert_eq!(stub.accepted_exchanges(), 1);
    assert!(!stub.joined());
    assert_eq!(
        ops::latest(&layout.worker_ops_dir()).unwrap().unwrap().id,
        first.id
    );
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        marker
    );

    let mut replace = join_args.clone();
    replace.replace = true;
    let replay_replace = join(
        &replace,
        &layout,
        &connected_runner(),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap_err();
    assert!(
        replay_replace
            .to_string()
            .contains("join_exchange_uncertain"),
        "{replay_replace}"
    );
    assert_eq!(stub.join_requests(), 1);
    assert_eq!(stub.accepted_exchanges(), 1);
    assert!(!stub.joined());
    assert_eq!(
        ops::latest(&layout.worker_ops_dir()).unwrap().unwrap().id,
        first.id
    );
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        marker
    );
    assert!(config.join("token").is_dir());
}

#[tokio::test]
async fn join_unfinished_uncertain_exchange_record_does_not_send_request() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let pin = pin_of(&ca.cert_der);
    let version = Version::parse(VERSION).unwrap();
    let data_dir = layout.worker_data_dir();
    private_data_dir(&data_dir);
    let mut rec = OpRecord::new(OpKind::Install, Some(version.clone()));
    rec.details.join_context = Some(format!("{}|{}", stub.addr, pin.trim().to_ascii_lowercase()));
    rec.details.join_replace = Some(false);
    rec.details.join_resume = Some(false);
    rec.details.join_exchange_uncertain = true;
    rec.details.join_gate_dirs = vec![data_dir.clone()];
    let rec = ops::begin(&layout.worker_ops_dir(), rec).unwrap();
    let mut advanced = rec.clone();
    ops::advance(&layout.worker_ops_dir(), &mut advanced, "exchange").unwrap();
    let marker = marker_bytes(&rec.id.0);
    write_private(&data_dir.join(FLOOR_ROLLBACK), &marker);
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let mut join_args = args(stub.addr.to_string(), pin);
    join_args.version = Some(version);
    join_args.from_dir = Some(release.path().to_path_buf());

    let err = join(
        &join_args,
        &layout,
        &connected_runner(),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("join_exchange_uncertain"), "{err}");
    assert_eq!(stub.join_requests(), 0);
    assert_eq!(stub.accepted_exchanges(), 0);
    let finished = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(finished.id, rec.id);
    assert!(matches!(
        finished.result,
        Some(canterlot_ctl::ops::OpResult::NeedsOwner { .. })
    ));
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        marker
    );
    assert!(!layout.worker_current().exists());
}

#[tokio::test]
async fn join_mutated_identity_after_daemon_reload_failure_is_rejected_without_exchange() {
    for mutation in ["machine_id", "installation_id", "hub_url"] {
        let dir = tempfile::tempdir().unwrap();
        let home = home_of(dir.path());
        let layout = Layout::new(dir.path().into(), Some(home));
        let ca = new_ca().unwrap();
        let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
        let release = tempfile::tempdir().unwrap();
        release_dir(release.path(), VERSION);
        let mut join_args = args(stub.addr.to_string(), pin_of(&ca.cert_der));
        join_args.version = None;
        join_args.from_dir = Some(release.path().to_path_buf());
        let failing = connected_runner();
        failing.script(
            "systemctl",
            &["--user", "daemon-reload"],
            Output::failed(1, "reload failed"),
        );
        let err = join(&join_args, &layout, &failing, &offline_source(), &host())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("daemon-reload"), "{err}");
        assert_eq!(stub.join_requests(), 1, "{mutation}");
        assert_eq!(stub.accepted_exchanges(), 1, "{mutation}");
        let first = ops::unfinished(&layout.worker_ops_dir())
            .unwrap()
            .expect("daemon reload failure remains resumable");
        assert_eq!(first.phase, "unit");
        let marker = marker_bytes(&first.id.0);
        let data_dir = layout.worker_data_dir();
        assert_eq!(
            std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
            marker
        );
        let config_path = layout.worker_config_dir().join("worker.toml");
        let text = std::fs::read_to_string(&config_path).unwrap();
        let mut table: toml::Table = toml::from_str(&text).unwrap();
        let value = match mutation {
            "machine_id" => "00000000-0000-7000-8000-000000000099",
            "installation_id" => "00000000-0000-7000-8000-000000000098",
            "hub_url" => "https://127.0.0.1:9",
            _ => unreachable!(),
        };
        table.insert(mutation.to_owned(), toml::Value::String(value.to_owned()));
        std::fs::write(&config_path, toml::to_string(&table).unwrap()).unwrap();
        let mutated_config = std::fs::read_to_string(&config_path).unwrap();

        stub.join_called.store(false, Ordering::SeqCst);
        let err = join(
            &join_args,
            &layout,
            &connected_runner(),
            &offline_source(),
            &host(),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("join_identity_mismatch"),
            "{mutation}: {err}"
        );
        assert_eq!(stub.join_requests(), 1, "{mutation}");
        assert_eq!(stub.accepted_exchanges(), 1, "{mutation}");
        assert!(!stub.joined(), "{mutation}");
        let after = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
        assert_eq!(after.id, first.id, "{mutation}");
        assert!(
            matches!(
                after.result,
                Some(canterlot_ctl::ops::OpResult::NeedsOwner { .. })
            ),
            "{mutation}: {:?}",
            after.result
        );
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            mutated_config,
            "{mutation}"
        );
        assert_eq!(
            std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
            marker,
            "{mutation}"
        );
        assert_eq!(
            std::fs::read_link(layout.worker_current()).unwrap(),
            std::path::Path::new("releases").join(VERSION),
            "{mutation}"
        );
    }
}

#[tokio::test]
async fn join_reopened_gate_failure_preserves_preexisting_owned_barrier() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home.clone()));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let pin = pin_of(&ca.cert_der);
    let version = Version::parse(VERSION).unwrap();
    let custom = home.join("custom-data");
    private_data_dir(&custom);
    let default = layout.worker_data_dir();
    private_data_dir(&default);
    let config = layout.worker_config_dir();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("worker.toml"),
        format!(
            "hub_url = \"https://127.0.0.1:7443\"\nmachine_id = \"{}\"\ninstallation_id = \"{}\"\nrestore_generation = \"{FLOOR_GEN}\"\ndata_dir = {:?}\n",
            MACHINE,
            support::INSTALLATION,
            custom.display().to_string()
        ),
    )
    .unwrap();
    write_private(
        &default.join("hub.toml"),
        format!("restore_generation = {{ version = 2, uuid = \"{FLOOR_GEN}\" }}\n").as_bytes(),
    );
    write_private(&default.join(FLOOR_WITNESS), b"version = 2\n");
    let mut rec = OpRecord::new(OpKind::Install, Some(version.clone()));
    rec.details.join_context = Some(format!("{}|{}", stub.addr, pin.trim().to_ascii_lowercase()));
    rec.details.join_replace = Some(true);
    rec.details.join_resume = Some(false);
    rec.details.join_gate_dirs = vec![custom.clone(), default.clone()];
    let rec = ops::begin(&layout.worker_ops_dir(), rec).unwrap();
    let mut advanced = rec.clone();
    ops::advance(&layout.worker_ops_dir(), &mut advanced, "release").unwrap();
    let marker = marker_bytes(&rec.id.0);
    write_private(&custom.join(FLOOR_ROLLBACK), &marker);
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let mut join_args = args(stub.addr.to_string(), pin);
    join_args.version = Some(version);
    join_args.from_dir = Some(release.path().to_path_buf());
    join_args.replace = true;

    let err = join(
        &join_args,
        &layout,
        &connected_runner(),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("join_barrier_preserved"), "{err}");
    assert_eq!(stub.join_requests(), 0);
    assert_eq!(std::fs::read(custom.join(FLOOR_ROLLBACK)).unwrap(), marker);
    assert!(!default.join(FLOOR_ROLLBACK).exists());
    let after = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(after.id, rec.id);
    assert!(matches!(
        after.result,
        Some(canterlot_ctl::ops::OpResult::NeedsOwner { .. })
    ));
}

#[tokio::test]
async fn join_resumed_after_switch_preserves_barrier_on_ctl_failure() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home.clone()));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let mut join_args = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    join_args.version = None;
    join_args.from_dir = Some(release.path().to_path_buf());
    let failing = connected_runner();
    failing.script(
        "systemctl",
        &["--user", "daemon-reload"],
        Output::failed(1, "reload failed"),
    );
    join(&join_args, &layout, &failing, &offline_source(), &host())
        .await
        .unwrap_err();
    let first = ops::unfinished(&layout.worker_ops_dir())
        .unwrap()
        .expect("daemon reload failure remains resumable");
    let marker = marker_bytes(&first.id.0);
    let data_dir = layout.worker_data_dir();
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        marker
    );

    stub.join_called.store(false, Ordering::SeqCst);
    let mut ctl_host = host();
    ctl_host.self_exe = Some(home.join("missing-self-exe"));
    let err = join(
        &join_args,
        &layout,
        &connected_runner(),
        &offline_source(),
        &ctl_host,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CtlError::Io(_)), "{err}");
    assert_eq!(stub.join_requests(), 1);
    assert_eq!(stub.accepted_exchanges(), 1);
    assert!(!stub.joined());
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        marker
    );
    let still = ops::unfinished(&layout.worker_ops_dir())
        .unwrap()
        .expect("resumed operation remains unfinished");
    assert_eq!(still.id, first.id);
    assert_eq!(still.result, None);
}

fn write_partial_retained_identity(layout: &Layout, data_dir: &std::path::Path) {
    let config = layout.worker_config_dir();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("worker.toml"),
        format!(
            "hub_url = \"https://127.0.0.1:1\"\nmachine_id = \"00000000-0000-7000-8000-000000000077\"\ninstallation_id = \"{}\"\nrestore_generation = \"{FLOOR_GEN}\"\ndata_dir = {:?}\n",
            support::INSTALLATION,
            data_dir.display().to_string()
        ),
    )
    .unwrap();
    std::fs::write(config.join("token"), "old-token").unwrap();
}

#[tokio::test]
async fn join_local_input_failure_is_retryable_without_exchange_uncertainty() {
    for missing in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let home = home_of(dir.path());
        let layout = Layout::new(dir.path().into(), Some(home));
        let ca = new_ca().unwrap();
        let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
        let release = tempfile::tempdir().unwrap();
        release_dir(release.path(), VERSION);
        let mut join_args = args(stub.addr.to_string(), pin_of(&ca.cert_der));
        join_args.version = None;
        join_args.from_dir = Some(release.path().to_path_buf());
        join_args.code = if missing { None } else { Some(String::new()) };

        let err = join(
            &join_args,
            &layout,
            &connected_runner(),
            &offline_source(),
            &host(),
        )
        .await
        .unwrap_err();
        if missing {
            assert!(matches!(err, CtlError::MissingAnswer("--code")), "{err:?}");
        } else {
            assert!(matches!(err, CtlError::BadAnswer(_)), "{err:?}");
        }
        assert_eq!(stub.join_requests(), 0);
        assert_eq!(stub.accepted_exchanges(), 0);
        assert!(!stub.joined());
        let record = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
        assert!(
            matches!(
                record.result,
                Some(canterlot_ctl::ops::OpResult::FailedBeforeChange { .. })
            ),
            "{:?}",
            record.result
        );
        assert!(!record.details.join_exchange_uncertain);
        assert!(!record.history.iter().any(|(_, phase)| phase == "exchange"));
        assert!(!layout.worker_data_dir().join(FLOOR_ROLLBACK).exists());
        assert!(!layout.worker_current().exists());
        assert!(!layout.worker_unit().exists());

        join_args.code = Some("good-code".into());
        let report = join(
            &join_args,
            &layout,
            &connected_runner(),
            &offline_source(),
            &host(),
        )
        .await
        .unwrap();
        assert_eq!(report.version.as_str(), VERSION);
        assert_eq!(stub.join_requests(), 1);
        assert_eq!(stub.accepted_exchanges(), 1);
        let done = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
        assert_ne!(done.id, record.id);
        assert_eq!(done.result, Some(canterlot_ctl::ops::OpResult::Done));
        assert!(!layout.worker_data_dir().join(FLOOR_ROLLBACK).exists());
        assert_eq!(
            std::fs::read_link(layout.worker_current()).unwrap(),
            std::path::Path::new("releases").join(VERSION)
        );
    }
}

#[tokio::test]
async fn join_resumed_pre_exchange_input_failure_preserves_owned_barrier() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let pin = pin_of(&ca.cert_der);
    let version = Version::parse(VERSION).unwrap();
    let data_dir = layout.worker_data_dir();
    private_data_dir(&data_dir);
    let mut rec = OpRecord::new(OpKind::Install, Some(version.clone()));
    rec.details.join_context = Some(format!("{}|{}", stub.addr, pin.trim().to_ascii_lowercase()));
    rec.details.join_replace = Some(false);
    rec.details.join_resume = Some(false);
    rec.details.join_gate_dirs = vec![data_dir.clone()];
    let rec = ops::begin(&layout.worker_ops_dir(), rec).unwrap();
    let mut advanced = rec.clone();
    ops::advance(&layout.worker_ops_dir(), &mut advanced, "release").unwrap();
    let marker = marker_bytes(&rec.id.0);
    write_private(&data_dir.join(FLOOR_ROLLBACK), &marker);
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let mut join_args = args(stub.addr.to_string(), pin);
    join_args.version = Some(version);
    join_args.from_dir = Some(release.path().to_path_buf());
    join_args.code = Some(String::new());

    let err = join(
        &join_args,
        &layout,
        &connected_runner(),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CtlError::BadAnswer(_)), "{err:?}");
    assert_eq!(stub.join_requests(), 0);
    assert_eq!(stub.accepted_exchanges(), 0);
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        marker
    );
    let resumed = ops::unfinished(&layout.worker_ops_dir())
        .unwrap()
        .expect("pre-exchange local input failure keeps the operation resumable");
    assert_eq!(resumed.id, rec.id);
    assert_eq!(resumed.result, None);
    assert!(!resumed.details.join_exchange_uncertain);
    assert!(!resumed.history.iter().any(|(_, phase)| phase == "exchange"));
    assert!(!layout.worker_current().exists());
    assert!(!layout.worker_unit().exists());

    join_args.code = Some("good-code".into());
    let report = join(
        &join_args,
        &layout,
        &connected_runner(),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap();
    assert_eq!(report.version.as_str(), VERSION);
    assert_eq!(stub.join_requests(), 1);
    assert_eq!(stub.accepted_exchanges(), 1);
    let done = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(done.id, rec.id);
    assert_eq!(done.result, Some(canterlot_ctl::ops::OpResult::Done));
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
}

#[tokio::test]
async fn join_outstanding_uncertain_exchange_is_found_behind_unrelated_record() {
    let unrelated_records = [
        (
            OpKind::Update,
            canterlot_ctl::ops::OpResult::Done,
            Some(Version::parse("1.76.0").unwrap()),
        ),
        (
            OpKind::Uninstall,
            canterlot_ctl::ops::OpResult::FailedBeforeChange {
                reason: "unrelated failure".into(),
            },
            None,
        ),
    ];
    for (kind, result, target) in unrelated_records {
        let dir = tempfile::tempdir().unwrap();
        let home = home_of(dir.path());
        let layout = Layout::new(dir.path().into(), Some(home));
        let ca = new_ca().unwrap();
        let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
        let pin = pin_of(&ca.cert_der);
        let version = Version::parse(VERSION).unwrap();
        let data_dir = layout.worker_data_dir();
        private_data_dir(&data_dir);
        let mut old = OpRecord::new(OpKind::Install, Some(version));
        old.details.join_context =
            Some(format!("{}|{}", stub.addr, pin.trim().to_ascii_lowercase()));
        old.details.join_replace = Some(false);
        old.details.join_resume = Some(false);
        old.details.join_exchange_uncertain = true;
        old.details.join_gate_dirs = vec![data_dir.clone()];
        let old = ops::begin(&layout.worker_ops_dir(), old).unwrap();
        let mut old_done = old.clone();
        ops::advance(&layout.worker_ops_dir(), &mut old_done, "exchange").unwrap();
        ops::finish(
            &layout.worker_ops_dir(),
            &mut old_done,
            canterlot_ctl::ops::OpResult::NeedsOwner {
                steps: vec!["old uncertain exchange".into()],
            },
        )
        .unwrap();
        let marker = marker_bytes(&old_done.id.0);
        write_private(&data_dir.join(FLOOR_ROLLBACK), &marker);
        let old_path = layout
            .worker_ops_dir()
            .join(format!("{}.json", old_done.id));
        let old_bytes = std::fs::read(&old_path).unwrap();

        let mut unrelated =
            ops::begin(&layout.worker_ops_dir(), OpRecord::new(kind, target)).unwrap();
        ops::finish(&layout.worker_ops_dir(), &mut unrelated, result).unwrap();
        let unrelated_id = unrelated.id.clone();

        let floor = "1.76.0";
        let release = tempfile::tempdir().unwrap();
        release_dir(release.path(), floor);
        let mut join_args = args(stub.addr.to_string(), pin_of(&ca.cert_der));
        join_args.replace = true;
        join_args.version = None;
        join_args.from_dir = Some(release.path().to_path_buf());
        let err = join(
            &join_args,
            &layout,
            &connected_runner(),
            &offline_source(),
            &host(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("join_exchange_uncertain"), "{err}");
        assert_eq!(stub.join_requests(), 0);
        assert_eq!(stub.accepted_exchanges(), 0);
        assert_eq!(std::fs::read(&old_path).unwrap(), old_bytes);
        assert_eq!(
            std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
            marker
        );
        let latest = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
        assert_eq!(latest.id, unrelated_id);
        assert!(!layout.worker_current().exists());
    }
}

#[tokio::test]
async fn join_definitive_refusal_and_completed_exchange_are_not_unresolved() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let mut join_args = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    join_args.version = None;
    join_args.from_dir = Some(release.path().to_path_buf());
    join_args.code = Some("used-code-value".into());

    let err = join(
        &join_args,
        &layout,
        &connected_runner(),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("join_code_invalid"), "{err}");
    assert_eq!(stub.join_requests(), 1);
    assert_eq!(stub.accepted_exchanges(), 0);
    let refused = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
    assert!(matches!(
        refused.result,
        Some(canterlot_ctl::ops::OpResult::FailedBeforeChange { .. })
    ));
    assert!(!refused.details.join_exchange_uncertain);

    join_args.code = Some("good-code".into());
    let report = join(
        &join_args,
        &layout,
        &connected_runner(),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap();
    assert_eq!(report.version.as_str(), VERSION);
    assert_eq!(stub.join_requests(), 2);
    assert_eq!(stub.accepted_exchanges(), 1);
    let done = ops::latest(&layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(done.result, Some(canterlot_ctl::ops::OpResult::Done));
    let replay = join(
        &join_args,
        &layout,
        &connected_runner(),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap_err();
    assert!(matches!(replay, CtlError::AlreadyJoined), "{replay:?}");
    assert_eq!(stub.join_requests(), 2);
}

#[tokio::test]
async fn join_explicit_replace_replaces_retained_identity_without_unit() {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let data_dir = layout.worker_data_dir();
    write_partial_retained_identity(&layout, &data_dir);
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let mut replace = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    replace.replace = true;
    replace.version = None;
    replace.from_dir = Some(release.path().to_path_buf());
    let report = join(
        &replace,
        &layout,
        &connected_runner(),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap();
    assert_eq!(report.version.as_str(), VERSION);
    assert_eq!(stub.join_requests(), 1);
    assert_eq!(stub.accepted_exchanges(), 1);
    assert_eq!(
        std::fs::read_to_string(layout.worker_config_dir().join("token")).unwrap(),
        TOKEN
    );
    let config: toml::Table = toml::from_str(
        &std::fs::read_to_string(layout.worker_config_dir().join("worker.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["machine_id"].as_str(), Some(MACHINE));
    let expected_hub = format!("https://{}", stub.addr);
    assert_eq!(config["hub_url"].as_str(), Some(expected_hub.as_str()));
    assert_eq!(
        std::fs::read_link(layout.worker_current()).unwrap(),
        std::path::Path::new("releases").join(VERSION)
    );
    assert!(layout.worker_unit().is_file());
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());

    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let data_dir = layout.worker_data_dir();
    write_partial_retained_identity(&layout, &data_dir);
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let mut keep = args(stub.addr.to_string(), pin_of(&ca.cert_der));
    keep.version = None;
    keep.from_dir = Some(release.path().to_path_buf());
    let config_before =
        std::fs::read_to_string(layout.worker_config_dir().join("worker.toml")).unwrap();
    let report = join(
        &keep,
        &layout,
        &connected_runner(),
        &offline_source(),
        &host(),
    )
    .await
    .unwrap();
    assert_eq!(report.version.as_str(), VERSION);
    assert_eq!(stub.join_requests(), 0);
    assert_eq!(stub.accepted_exchanges(), 0);
    assert_eq!(
        std::fs::read_to_string(layout.worker_config_dir().join("token")).unwrap(),
        "old-token"
    );
    assert_eq!(
        std::fs::read_to_string(layout.worker_config_dir().join("worker.toml")).unwrap(),
        config_before
    );
    assert_eq!(
        std::fs::read_link(layout.worker_current()).unwrap(),
        std::path::Path::new("releases").join(VERSION)
    );
    assert!(layout.worker_unit().is_file());
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
}

const JOIN_PRE_V3_TARGET: &str = "1.77.1";

fn join_v3_release() -> &'static str {
    ["1.78.0", "1.78.1", "1.78.2", "1.78.3"]
        .into_iter()
        .find(|candidate| *candidate != env!("CARGO_PKG_VERSION"))
        .expect("distinct v3 release")
}

fn join_v3_hub_bytes() -> Vec<u8> {
    format!("restore_generation = {{ version = 3, uuid = \"{FLOOR_GEN}\" }}\n").into_bytes()
}

type JoinV3FloorVariant = (&'static str, Vec<u8>, Option<Vec<u8>>);
type JoinFloorCase = (&'static str, Option<Vec<u8>>, Option<Vec<u8>>);

fn join_v3_floor_variants() -> Vec<JoinV3FloorVariant> {
    vec![
        ("primary alone", join_v3_hub_bytes(), None),
        (
            "with v3 witness",
            join_v3_hub_bytes(),
            Some(b"version = 3\n".to_vec()),
        ),
        (
            "interrupted v2 witness",
            join_v3_hub_bytes(),
            Some(b"version = 2\n".to_vec()),
        ),
    ]
}

fn join_write_floor(dir: &std::path::Path, hub: Option<&[u8]>, witness: Option<&[u8]>) {
    if let Some(bytes) = hub {
        write_private(&dir.join("hub.toml"), bytes);
    }
    if let Some(bytes) = witness {
        write_private(&dir.join(FLOOR_WITNESS), bytes);
    }
}

fn read_join_worker_config(layout: &Layout, what: &str) -> String {
    match std::fs::read_to_string(layout.worker_config_dir().join("worker.toml")) {
        Ok(text) => text,
        Err(_) => panic!("{what}: worker configuration unavailable"),
    }
}

fn read_join_worker_token(layout: &Layout, what: &str) -> String {
    match std::fs::read_to_string(layout.worker_config_dir().join("token")) {
        Ok(text) => text,
        Err(_) => panic!("{what}: worker token unavailable"),
    }
}

fn join_dir_args(hub: String, pin: String, dir: &std::path::Path) -> JoinArgs {
    let mut a = args(hub, pin);
    a.version = None;
    a.from_dir = Some(dir.to_path_buf());
    a
}

fn expect_join_ok(
    outcome: Result<canterlot_ctl::join::JoinReport, CtlError>,
    what: &str,
) -> canterlot_ctl::join::JoinReport {
    match outcome {
        Ok(report) => report,
        Err(_) => panic!("{what}: join unexpectedly failed"),
    }
}

fn expect_join_err(
    outcome: Result<canterlot_ctl::join::JoinReport, CtlError>,
    what: &str,
) -> CtlError {
    match outcome {
        Ok(_) => panic!("{what}: join unexpectedly succeeded"),
        Err(err) => err,
    }
}

fn assert_join_current_link(layout: &Layout, expected: &str, what: &str) {
    let expected = std::path::Path::new("releases").join(expected);
    assert!(
        std::fs::read_link(layout.worker_current()).is_ok_and(|got| got == expected),
        "{what}: worker current link changed"
    );
}

fn assert_join_floor_unchanged(
    data_dir: &std::path::Path,
    hub: &Option<Vec<u8>>,
    witness: &Option<Vec<u8>>,
    what: &str,
) {
    assert!(
        std::fs::read(data_dir.join("hub.toml")).ok() == *hub,
        "{what}: hub metadata changed"
    );
    assert!(
        std::fs::read(data_dir.join(FLOOR_WITNESS)).ok() == *witness,
        "{what}: floor witness changed"
    );
}

fn assert_join_worker_files_unchanged(
    layout: &Layout,
    config_before: &str,
    token_before: &str,
    what: &str,
) {
    let config = std::fs::read_to_string(layout.worker_config_dir().join("worker.toml")).ok();
    assert!(
        config.as_deref() == Some(config_before),
        "{what}: worker configuration changed"
    );
    let token = std::fs::read_to_string(layout.worker_config_dir().join("token")).ok();
    assert!(
        token.as_deref() == Some(token_before),
        "{what}: worker token changed"
    );
}

fn assert_no_join_service_changes(runner: &FakeRunner, what: &str) {
    assert!(
        !runner.calls().iter().any(|c| {
            c.program == "systemctl" && c.args.iter().any(|a| a == "enable" || a == "restart")
        }),
        "{what}: unexpected worker service change"
    );
}

#[tokio::test]
async fn join_v2_floor_allows_pre_v3_target() {
    let target = JOIN_PRE_V3_TARGET;
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let data_dir = layout.worker_data_dir();
    private_data_dir(&data_dir);
    write_private(
        &data_dir.join("hub.toml"),
        format!("restore_generation = {{ version = 2, uuid = \"{FLOOR_GEN}\" }}\n").as_bytes(),
    );
    write_private(&data_dir.join(FLOOR_WITNESS), b"version = 2\n");
    retained_worker(&layout, &data_dir);
    let hub_before = std::fs::read(data_dir.join("hub.toml")).ok();
    let witness_before = std::fs::read(data_dir.join(FLOOR_WITNESS)).ok();
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), target);
    let report = expect_join_ok(
        join(
            &join_dir_args(stub.addr.to_string(), pin_of(&ca.cert_der), release.path()),
            &layout,
            &connected_version_runner(target),
            &offline_source(),
            &host(),
        )
        .await,
        "v2 pre-v3 join",
    );
    assert!(
        report.version.as_str() == target,
        "v2 pre-v3 join: unexpected version"
    );
    assert!(!stub.joined(), "v2 pre-v3 join: unexpected code exchange");
    assert_join_current_link(&layout, target, "v2 pre-v3 join");
    assert!(
        layout.worker_unit().is_file(),
        "v2 pre-v3 join: unit missing"
    );
    assert_join_floor_unchanged(&data_dir, &hub_before, &witness_before, "v2 pre-v3 join");
    assert!(
        !data_dir.join(FLOOR_ROLLBACK).exists(),
        "v2 pre-v3 join: rollback marker left"
    );
}

#[tokio::test]
async fn join_v3_floor_allows_v3_target_and_preserves_primary_and_witness() {
    let target = join_v3_release();
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), target);
    for (name, hub, witness) in join_v3_floor_variants() {
        let dir = tempfile::tempdir().unwrap();
        let home = home_of(dir.path());
        let layout = Layout::new(dir.path().into(), Some(home));
        let data_dir = layout.worker_data_dir();
        private_data_dir(&data_dir);
        join_write_floor(&data_dir, Some(&hub), witness.as_deref());
        let hub_before = std::fs::read(data_dir.join("hub.toml")).ok();
        let witness_before = std::fs::read(data_dir.join(FLOOR_WITNESS)).ok();
        retained_worker(&layout, &data_dir);
        let report = expect_join_ok(
            join(
                &join_dir_args(stub.addr.to_string(), pin_of(&ca.cert_der), release.path()),
                &layout,
                &connected_version_runner(target),
                &offline_source(),
                &host(),
            )
            .await,
            name,
        );
        assert!(
            report.version.as_str() == target,
            "{name}: unexpected version"
        );
        assert!(!stub.joined(), "{name}: unexpected code exchange");
        assert_join_current_link(&layout, target, name);
        assert!(layout.worker_unit().is_file(), "{name}: unit missing");
        assert_join_floor_unchanged(&data_dir, &hub_before, &witness_before, name);
        assert!(
            !data_dir.join(FLOOR_ROLLBACK).exists(),
            "{name}: rollback marker left"
        );
    }
}

#[tokio::test]
async fn join_refuses_pre_v3_target_on_v3_floor_variants() {
    let target = JOIN_PRE_V3_TARGET;
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), target);
    for (name, hub, witness) in join_v3_floor_variants() {
        let dir = tempfile::tempdir().unwrap();
        let home = home_of(dir.path());
        let layout = Layout::new(dir.path().into(), Some(home));
        let data_dir = layout.worker_data_dir();
        private_data_dir(&data_dir);
        join_write_floor(&data_dir, Some(&hub), witness.as_deref());
        let hub_before = std::fs::read(data_dir.join("hub.toml")).ok();
        let witness_before = std::fs::read(data_dir.join(FLOOR_WITNESS)).ok();
        retained_worker(&layout, &data_dir);
        let config_before = read_join_worker_config(&layout, name);
        let token_before = read_join_worker_token(&layout, name);
        let runner = connected_version_runner(target);
        let err = expect_join_err(
            join(
                &join_dir_args(stub.addr.to_string(), pin_of(&ca.cert_der), release.path()),
                &layout,
                &runner,
                &offline_source(),
                &host(),
            )
            .await,
            name,
        );
        let text = err.to_string();
        assert!(
            text.to_lowercase().contains("floor") && text.contains("1.78"),
            "{name}: expected floor reason requiring 1.78"
        );
        assert!(!stub.joined(), "{name}: unexpected code exchange");
        assert!(
            !layout.worker_current().exists(),
            "{name}: current link created"
        );
        assert!(
            !layout.worker_unit().exists(),
            "{name}: worker unit created"
        );
        assert_join_floor_unchanged(&data_dir, &hub_before, &witness_before, name);
        assert!(
            !data_dir.join(FLOOR_ROLLBACK).exists(),
            "{name}: rollback marker written"
        );
        assert_join_worker_files_unchanged(&layout, &config_before, &token_before, name);
        assert_no_join_service_changes(&runner, name);
        let rec = match ops::latest(&layout.worker_ops_dir()) {
            Ok(Some(rec)) => rec,
            _ => panic!("{name}: operation record missing"),
        };
        assert!(
            matches!(
                rec.result,
                Some(canterlot_ctl::ops::OpResult::FailedBeforeChange { .. })
            ),
            "{name}: expected failed before change"
        );
    }
}

#[tokio::test]
async fn join_refuses_ambiguous_floor_metadata_for_v3_target() {
    let target = join_v3_release();
    let v2_hub =
        format!("restore_generation = {{ version = 2, uuid = \"{FLOOR_GEN}\" }}\n").into_bytes();
    let plain_hub = format!("restore_generation = \"{FLOOR_GEN}\"\n").into_bytes();
    let v3_hub = join_v3_hub_bytes();
    let cases: Vec<JoinFloorCase> = vec![
        (
            "v2 primary with v3 witness",
            Some(v2_hub),
            Some(b"version = 3\n".to_vec()),
        ),
        (
            "plain primary with v3 witness",
            Some(plain_hub),
            Some(b"version = 3\n".to_vec()),
        ),
        (
            "missing primary with v3 witness",
            None,
            Some(b"version = 3\n".to_vec()),
        ),
        (
            "unknown primary version",
            Some(
                format!("restore_generation = {{ version = 4, uuid = \"{FLOOR_GEN}\" }}\n")
                    .into_bytes(),
            ),
            Some(b"version = 3\n".to_vec()),
        ),
        (
            "unknown witness version",
            Some(v3_hub),
            Some(b"version = 4\n".to_vec()),
        ),
        (
            "malformed hub",
            Some(b"not valid metadata\n".to_vec()),
            None,
        ),
    ];
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), target);
    for (name, hub, witness) in cases {
        let dir = tempfile::tempdir().unwrap();
        let home = home_of(dir.path());
        let layout = Layout::new(dir.path().into(), Some(home));
        let data_dir = layout.worker_data_dir();
        private_data_dir(&data_dir);
        join_write_floor(&data_dir, hub.as_deref(), witness.as_deref());
        let hub_before = std::fs::read(data_dir.join("hub.toml")).ok();
        let witness_before = std::fs::read(data_dir.join(FLOOR_WITNESS)).ok();
        retained_worker(&layout, &data_dir);
        let config_before = read_join_worker_config(&layout, name);
        let token_before = read_join_worker_token(&layout, name);
        let runner = connected_version_runner(target);
        let err = expect_join_err(
            join(
                &join_dir_args(stub.addr.to_string(), pin_of(&ca.cert_der), release.path()),
                &layout,
                &runner,
                &offline_source(),
                &host(),
            )
            .await,
            name,
        );
        let text = err.to_string();
        assert!(
            text.to_lowercase().contains("floor"),
            "{name}: expected floor-specific refusal reason"
        );
        assert!(!stub.joined(), "{name}: unexpected code exchange");
        assert!(
            !layout.worker_current().exists(),
            "{name}: current link created"
        );
        assert!(
            !layout.worker_unit().exists(),
            "{name}: worker unit created"
        );
        assert_join_floor_unchanged(&data_dir, &hub_before, &witness_before, name);
        assert!(
            !data_dir.join(FLOOR_ROLLBACK).exists(),
            "{name}: rollback marker written"
        );
        assert_join_worker_files_unchanged(&layout, &config_before, &token_before, name);
        assert_no_join_service_changes(&runner, name);
    }
}

#[tokio::test]
async fn join_refuses_pre_v3_target_when_v3_appears_before_switch() {
    let target = JOIN_PRE_V3_TARGET;
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let data_dir = layout.worker_data_dir();
    private_data_dir(&data_dir);
    write_private(
        &data_dir.join("hub.toml"),
        format!("restore_generation = {{ version = 2, uuid = \"{FLOOR_GEN}\" }}\n").as_bytes(),
    );
    write_private(&data_dir.join(FLOOR_WITNESS), b"version = 2\n");
    retained_worker(&layout, &data_dir);
    let config_before = read_join_worker_config(&layout, "join v3 race");
    let token_before = read_join_worker_token(&layout, "join v3 race");
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), target);
    let promote_dir = data_dir.clone();
    canterlot_ctl::worker_floor::set_before_data_dir_lock_hook(move || {
        write_private(&promote_dir.join("hub.toml"), &join_v3_hub_bytes());
        write_private(&promote_dir.join(FLOOR_WITNESS), b"version = 3\n");
    });
    let runner = connected_version_runner(target);
    let err = expect_join_err(
        join(
            &join_dir_args(stub.addr.to_string(), pin_of(&ca.cert_der), release.path()),
            &layout,
            &runner,
            &offline_source(),
            &host(),
        )
        .await,
        "join v3 race",
    );
    let text = err.to_string();
    assert!(
        text.to_lowercase().contains("floor") || text.contains("1.78"),
        "join v3 race: expected floor refusal reason"
    );
    assert!(!stub.joined(), "join v3 race: unexpected code exchange");
    assert!(
        !layout.worker_current().exists(),
        "join v3 race: current link created"
    );
    assert!(
        !layout.worker_unit().exists(),
        "join v3 race: worker unit created"
    );
    assert!(
        std::fs::read(data_dir.join("hub.toml")).ok() == Some(join_v3_hub_bytes()),
        "join v3 race: hub metadata changed"
    );
    assert!(
        std::fs::read(data_dir.join(FLOOR_WITNESS)).ok() == Some(b"version = 3\n".to_vec()),
        "join v3 race: floor witness changed"
    );
    assert!(
        !data_dir.join(FLOOR_ROLLBACK).exists(),
        "join v3 race: rollback marker written"
    );
    assert_join_worker_files_unchanged(&layout, &config_before, &token_before, "join v3 race");
    assert_no_join_service_changes(&runner, "join v3 race");
}

#[tokio::test]
async fn join_v3_target_resumed_identity_checks_only_effective_custom_dir() {
    let target = join_v3_release();
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let custom = layout.home.as_ref().unwrap().join("custom-join");
    private_data_dir(&custom);
    let default = layout.worker_data_dir();
    private_data_dir(&default);
    let (bad_hub, bad_witness) = (
        format!("restore_generation = {{ version = 2, uuid = \"{FLOOR_GEN}\" }}\n").into_bytes(),
        b"version = 3\n".to_vec(),
    );
    write_private(&default.join("hub.toml"), &bad_hub);
    write_private(&default.join(FLOOR_WITNESS), &bad_witness);
    let safe_hub = format!("restore_generation = \"{FLOOR_GEN}\"\n").into_bytes();
    write_private(&custom.join("hub.toml"), &safe_hub);
    retained_worker(&layout, &custom);
    let custom_hub_before = std::fs::read(custom.join("hub.toml")).ok();
    let default_hub_before = std::fs::read(default.join("hub.toml")).ok();
    let default_witness_before = std::fs::read(default.join(FLOOR_WITNESS)).ok();
    let config_before =
        std::fs::read_to_string(layout.worker_config_dir().join("worker.toml")).unwrap();
    let token_before = std::fs::read_to_string(layout.worker_config_dir().join("token")).unwrap();
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), target);
    let report = expect_join_ok(
        join(
            &join_dir_args(stub.addr.to_string(), pin_of(&ca.cert_der), release.path()),
            &layout,
            &connected_version_runner(target),
            &offline_source(),
            &host(),
        )
        .await,
        "join resumed effective custom floor",
    );
    assert!(
        report.version.as_str() == target,
        "join resumed effective custom floor: unexpected version"
    );
    assert!(
        !stub.joined(),
        "join resumed effective custom floor: unexpected exchange"
    );
    assert_join_current_link(&layout, target, "join resumed effective custom floor");
    assert!(
        layout.worker_unit().is_file(),
        "join resumed effective custom floor: unit missing"
    );
    assert!(
        std::fs::read(custom.join("hub.toml")).ok() == custom_hub_before,
        "join resumed effective custom floor: effective metadata changed"
    );
    assert!(
        std::fs::read(default.join("hub.toml")).ok() == default_hub_before,
        "join resumed effective custom floor: unused default hub changed"
    );
    assert!(
        std::fs::read(default.join(FLOOR_WITNESS)).ok() == default_witness_before,
        "join resumed effective custom floor: unused default witness changed"
    );
    assert_join_worker_files_unchanged(
        &layout,
        &config_before,
        &token_before,
        "join resumed effective custom floor",
    );
}

#[tokio::test]
async fn join_v3_target_replace_checks_default_dir_despite_safe_custom() {
    let target = join_v3_release();
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home));
    let custom = layout.home.as_ref().unwrap().join("custom-join-replace");
    private_data_dir(&custom);
    let default = layout.worker_data_dir();
    private_data_dir(&default);
    let (bad_hub, bad_witness) = (
        format!("restore_generation = {{ version = 2, uuid = \"{FLOOR_GEN}\" }}\n").into_bytes(),
        b"version = 3\n".to_vec(),
    );
    write_private(&default.join("hub.toml"), &bad_hub);
    write_private(&default.join(FLOOR_WITNESS), &bad_witness);
    let safe_hub = format!("restore_generation = \"{FLOOR_GEN}\"\n").into_bytes();
    write_private(&custom.join("hub.toml"), &safe_hub);
    retained_worker(&layout, &custom);
    std::fs::create_dir_all(layout.worker_unit().parent().unwrap()).unwrap();
    std::fs::write(layout.worker_unit(), "existing-unit").unwrap();
    let custom_hub_before = std::fs::read(custom.join("hub.toml")).ok();
    let default_hub_before = std::fs::read(default.join("hub.toml")).ok();
    let default_witness_before = std::fs::read(default.join(FLOOR_WITNESS)).ok();
    let config_before =
        std::fs::read_to_string(layout.worker_config_dir().join("worker.toml")).unwrap();
    let token_before = std::fs::read_to_string(layout.worker_config_dir().join("token")).unwrap();
    let ca = new_ca().unwrap();
    let stub = enroll_stub(&ca, &ca, &["127.0.0.1"], "").await;
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), target);
    let mut join_args = join_dir_args(stub.addr.to_string(), pin_of(&ca.cert_der), release.path());
    join_args.replace = true;
    let runner = connected_version_runner(target);
    let err = expect_join_err(
        join(&join_args, &layout, &runner, &offline_source(), &host()).await,
        "join replace default floor",
    );
    let text = err.to_string();
    assert!(
        text.to_lowercase().contains("floor"),
        "join replace default floor: expected floor-specific failure"
    );
    assert!(
        !stub.joined(),
        "join replace default floor: unexpected exchange"
    );
    assert!(
        !layout.worker_current().exists(),
        "join replace default floor: current link created"
    );
    assert!(
        std::fs::read_to_string(layout.worker_unit()).unwrap() == "existing-unit",
        "join replace default floor: unit changed"
    );
    assert!(
        std::fs::read(custom.join("hub.toml")).ok() == custom_hub_before,
        "join replace default floor: custom metadata changed"
    );
    assert!(
        std::fs::read(default.join("hub.toml")).ok() == default_hub_before,
        "join replace default floor: default hub changed"
    );
    assert!(
        std::fs::read(default.join(FLOOR_WITNESS)).ok() == default_witness_before,
        "join replace default floor: default witness changed"
    );
    assert_join_worker_files_unchanged(
        &layout,
        &config_before,
        &token_before,
        "join replace default floor",
    );
    assert_no_join_service_changes(&runner, "join replace default floor");
}
