//! Обновление воркера на FakeRunner. Ответ `canterlot-worker status --json` строится из
//! того, на какой релиз сейчас указывает `current`: так «перезапуск» меняет версию.

mod support;

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use canterlot_ctl::{
    cli::{UpdateArgs, Version},
    error::CtlError,
    layout::Layout,
    ops::{self, OpKind, OpRecord, OpResult},
    release::ReleaseSource,
    runner::{Cmd, FakeRunner, Output, Runner},
    worker_update::update_worker,
};
use serde_json::json;
use support::{home_of, host, release_server};

const OLD: &str = "1.2.3";
const NEW: &str = "1.3.0";
const PRE_FLOOR: &str = "1.75.1";
const FLOOR_RELEASE: &str = "1.76.0";
const LATER_RELEASE: &str = "1.77.0";
const FLOOR_WITNESS: &str = ".bound-reader-floor.toml";
const FLOOR_ROLLBACK: &str = ".bound-reader-rollback.toml";
const FLOOR_GENERATION: &str = "00000000-0000-7000-8000-000000000003";

fn release_distinct_from_build(candidates: &[&'static str]) -> &'static str {
    candidates
        .iter()
        .copied()
        .find(|candidate| *candidate != env!("CARGO_PKG_VERSION"))
        .expect("at least one distinct fixture release")
}

fn external_release() -> &'static str {
    release_distinct_from_build(&["1.99.0", "1.99.1", "1.99.2"])
}

fn pre_floor_release() -> &'static str {
    release_distinct_from_build(&["1.75.0", "1.75.2", "1.75.3"])
}

struct Machine {
    _dir: tempfile::TempDir,
    layout: Layout,
    home: PathBuf,
}

fn write_worker_config(layout: &Layout, data_dir: &Path) {
    let dir = layout.worker_config_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let data_dir = data_dir.display().to_string();
    std::fs::write(
        dir.join("worker.toml"),
        format!(
            "hub_url = \"https://hub.example:8443\"\nca_cert = \"ca.pem\"\ntoken_file = \"missing-token\"\nmachine_id = \"00000000-0000-7000-8000-000000000001\"\ninstallation_id = \"00000000-0000-7000-8000-000000000002\"\nrestore_generation = \"{FLOOR_GENERATION}\"\ndata_dir = {data_dir:?}\n"
        ),
    )
    .unwrap();
}

fn machine_current(releases: &[&str], current: &str) -> Machine {
    let dir = tempfile::tempdir().unwrap();
    let home = home_of(dir.path());
    let layout = Layout::new(dir.path().into(), Some(home.clone()));
    for name in releases {
        let bin = layout.worker_releases().join(name).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("canterlot-worker"), format!("worker {name}")).unwrap();
    }
    write_worker_config(&layout, &layout.worker_data_dir());
    std::os::unix::fs::symlink(Path::new("releases").join(current), layout.worker_current())
        .unwrap();
    Machine {
        _dir: dir,
        layout,
        home,
    }
}

fn machine(releases: &[&str]) -> Machine {
    machine_current(releases, OLD)
}

fn prepare_data_dir(path: &Path) {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .unwrap();
}

fn write_private(path: &Path, bytes: &[u8]) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn write_plain_hub(data_dir: &Path) {
    prepare_data_dir(data_dir);
    write_private(
        &data_dir.join("hub.toml"),
        format!("restore_generation = \"{FLOOR_GENERATION}\"\n").as_bytes(),
    );
}

fn versioned_hub_bytes() -> Vec<u8> {
    format!("restore_generation = {{ version = 2, uuid = \"{FLOOR_GENERATION}\" }}\n").into_bytes()
}

fn write_versioned_floor(data_dir: &Path) {
    prepare_data_dir(data_dir);
    write_private(&data_dir.join("hub.toml"), &versioned_hub_bytes());
    write_private(&data_dir.join(FLOOR_WITNESS), b"version = 2\n");
}

fn custom_data_dir(m: &Machine, name: &str) -> PathBuf {
    m.home.join("custom").join(name)
}

fn marker_bytes(operation: &str) -> Vec<u8> {
    format!("version = 1\noperation = \"{operation}\"\n").into_bytes()
}

fn add_settled_operation(layout: &Layout, kind: OpKind, result: OpResult) -> String {
    let mut rec = OpRecord::new(kind, Some(Version::parse(FLOOR_RELEASE).unwrap()));
    let id = rec.id.0.clone();
    ops::begin(&layout.worker_ops_dir(), rec.clone()).unwrap();
    ops::finish(&layout.worker_ops_dir(), &mut rec, result).unwrap();
    id
}

fn is_status(cmd: &Cmd) -> bool {
    cmd.args.first().map(String::as_str) == Some("status")
}

fn is_restart(cmd: &Cmd) -> bool {
    cmd.program == "systemctl" && cmd.args.iter().any(|a| a == "restart")
}

/// Статус воркера: версия — имя релиза `current`; `attached(version)` решает, подхватила ли
/// эта сборка исполнение `e1`, а `exe` — путь его сопровождения.
fn fake_worker(
    layout: &Layout,
    hub: &str,
    attached: fn(&str) -> bool,
    exe: Option<PathBuf>,
) -> (FakeRunner, Arc<AtomicUsize>) {
    let runner = FakeRunner::new();
    let restarts = Arc::new(AtomicUsize::new(0));
    let current = layout.worker_current();
    let hub = hub.to_owned();
    let counter = restarts.clone();
    runner.respond(move |cmd| {
        if is_restart(cmd) {
            counter.fetch_add(1, Ordering::SeqCst);
            return Some(Output::ok(""));
        }
        if !is_status(cmd) {
            return None;
        }
        let version = std::fs::read_link(&current)
            .ok()?
            .file_name()?
            .to_string_lossy()
            .into_owned();
        Some(Output::ok(
            json!({
                "version": version,
                "connected": true,
                "connected_since": "2026-11-27T00:00:00Z",
                "hub_version": hub,
                "executions": [{
                    "id": "e1",
                    "attached": attached(&version),
                    "supervisor_exe": exe,
                }],
            })
            .to_string(),
        ))
    });
    (runner, restarts)
}

fn update_to(v: &str) -> UpdateArgs {
    UpdateArgs {
        version: Some(Version::parse(v).unwrap()),
        ..UpdateArgs::default()
    }
}

/// Статус воркера по сценарию: шары перебираются по очереди, последний повторяется.
/// Пара — версия воркера и версия хаба; `None` означает «хаб не подключён».
fn fake_status_sequence(
    steps: Vec<(&'static str, Option<&'static str>)>,
) -> (FakeRunner, Arc<AtomicUsize>) {
    let runner = FakeRunner::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    runner.respond(move |cmd| {
        if is_restart(cmd) {
            return Some(Output::ok(""));
        }
        if !is_status(cmd) {
            return None;
        }
        let n = counter.fetch_add(1, Ordering::SeqCst);
        let (version, hub) = steps[n.min(steps.len() - 1)];
        Some(Output::ok(
            json!({
                "version": version,
                "connected": hub.is_some(),
                "hub_version": hub,
                "executions": [],
            })
            .to_string(),
        ))
    });
    (runner, calls)
}

#[tokio::test]
async fn worker_update_refuses_past_hub_version() {
    let m = machine(&[OLD]);
    let (runner, restarts) = fake_worker(&m.layout, OLD, |_| true, None);
    let src = release_server(&[NEW]).await;
    let err = update_worker(&update_to(NEW), &m.layout, &runner, &src, &host())
        .await
        .unwrap_err();
    assert!(matches!(err, CtlError::HubOlderThanTarget { .. }), "{err}");
    assert_eq!(restarts.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(OLD)
    );
    assert!(!m.layout.worker_releases().join(NEW).exists());
}

#[tokio::test]
async fn worker_update_rolls_back_when_execution_not_reattached() {
    let m = machine(&[OLD]);
    // Новая сборка на связи, но исполнение не подхватила до конца срока.
    let (runner, restarts) = fake_worker(&m.layout, NEW, |v| v == OLD, None);
    let src = release_server(&[NEW]).await;
    let result = update_worker(&update_to(NEW), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    match &result {
        OpResult::RolledBack { reason } => assert!(reason.contains("e1"), "{reason}"),
        other => panic!("expected rolled back, got {other:?}"),
    }
    assert_eq!(restarts.load(Ordering::SeqCst), 2);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(OLD)
    );
    let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(rec.result, Some(result));
    assert!(rec.history.iter().any(|(_, phase)| phase == "rollback"));
}

#[tokio::test]
async fn worker_update_keeps_release_dirs_in_use() {
    // 1.0.0 держит живое сопровождение, 1.1.0 никому не нужен, sha-каталог прежних выкладок
    // утилите чужой.
    let m = machine(&["1.0.0", "1.1.0", OLD, "0123abcd"]);
    let supervisor = m
        .layout
        .worker_releases()
        .join("1.0.0/bin/canterlot-worker");
    let (runner, restarts) = fake_worker(&m.layout, NEW, |_| true, Some(supervisor));
    let src = release_server(&[NEW]).await;
    let result = update_worker(&update_to(NEW), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert_eq!(result, OpResult::Done);
    assert_eq!(restarts.load(Ordering::SeqCst), 1);
    let releases = m.layout.worker_releases();
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(NEW)
    );
    assert_eq!(
        std::fs::read_link(m.layout.worker_previous()).unwrap(),
        Path::new("releases").join(OLD)
    );
    assert_eq!(
        std::fs::read_to_string(releases.join(NEW).join("bin/canterlot-worker")).unwrap(),
        format!("worker {NEW}")
    );
    for kept in ["1.0.0", OLD, "0123abcd", NEW] {
        assert!(releases.join(kept).is_dir(), "{kept} was removed");
    }
    assert!(!releases.join("1.1.0").exists(), "unused release kept");
}

#[tokio::test]
async fn worker_update_refuses_missing_supervisor_binary() {
    let m = machine(&[OLD]);
    let gone = m.home.join("gone/canterlot-worker (deleted)");
    let (runner, restarts) = fake_worker(&m.layout, NEW, |_| true, Some(gone));
    let src = release_server(&[NEW]).await;
    let err = update_worker(&update_to(NEW), &m.layout, &runner, &src, &host())
        .await
        .unwrap_err();
    assert!(matches!(err, CtlError::SupervisorBinaryMissing(_)), "{err}");
    assert_eq!(restarts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn worker_update_runs_inside_transient_unit() {
    let m = machine(&[OLD]);
    let target = external_release();
    let (runner, restarts) = fake_worker(&m.layout, target, |_| true, None);
    let ops_dir = m.layout.worker_ops_dir();
    // Юнит — это та же утилита: здесь он только записывает итог, как сделал бы внутренний запуск.
    runner.respond(move |cmd| {
        if cmd.program != "systemd-run" {
            return None;
        }
        let mut rec = ops::begin(&ops_dir, OpRecord::new(OpKind::Update, None)).unwrap();
        ops::finish(&ops_dir, &mut rec, OpResult::Done).unwrap();
        Some(Output::ok(""))
    });
    let src = release_server(&[target]).await;
    let mut outside = host();
    outside.in_unit = false;
    let mut args = update_to(target);
    args.hub_chain = true;
    let result = update_worker(&args, &m.layout, &runner, &src, &outside)
        .await
        .unwrap();
    assert_eq!(result, OpResult::Done);
    assert_eq!(
        restarts.load(Ordering::SeqCst),
        0,
        "restart outside the unit"
    );
    let ctl = m.layout.worker_ctl(&Version::parse(target).unwrap());
    assert_eq!(
        std::fs::read_to_string(&ctl).unwrap(),
        format!("ctl {target}")
    );
    assert_eq!(std::fs::read_link(m.layout.worker_ctl_link()).unwrap(), ctl);
    let call = runner
        .calls()
        .into_iter()
        .find(|c| c.program == "systemd-run")
        .expect("systemd-run");
    let args = call.args.join(" ");
    assert!(
        args.starts_with("--user --unit canterlot-update-"),
        "{args}"
    );
    assert!(args.contains("--wait --collect"), "{args}");
    assert!(args.contains("--setenv=CANTERLOT_CTL_IN_UNIT=1"), "{args}");
    assert!(
        args.ends_with(&format!(
            "{} update --version {target} --hub-chain",
            ctl.display()
        )),
        "{args}"
    );
}

#[tokio::test]
async fn same_version_controller_uses_exact_self_bytes() {
    let own = env!("CARGO_PKG_VERSION");
    let m = machine(&[OLD]);
    let exe = m.home.join("same-version-ctl");
    std::fs::write(&exe, b"same-version-controller-exact-bytes").unwrap();
    let (runner, restarts) = fake_worker(&m.layout, own, |_| true, None);
    let ops_dir = m.layout.worker_ops_dir();
    runner.respond(move |cmd| {
        if cmd.program != "systemd-run" {
            return None;
        }
        let mut rec = ops::begin(&ops_dir, OpRecord::new(OpKind::Update, None)).unwrap();
        ops::finish(&ops_dir, &mut rec, OpResult::Done).unwrap();
        Some(Output::ok(""))
    });
    let offline = ReleaseSource {
        api_base: "http://127.0.0.1:9/".parse().unwrap(),
        download_base: "http://127.0.0.1:9/".parse().unwrap(),
        repo: "Fenicu/canterlot".into(),
    };
    let mut outside = host();
    outside.in_unit = false;
    outside.self_exe = Some(exe);
    let result = update_worker(&update_to(own), &m.layout, &runner, &offline, &outside)
        .await
        .unwrap();
    assert_eq!(result, OpResult::Done);
    assert_eq!(restarts.load(Ordering::SeqCst), 0);
    let ctl = m.layout.worker_ctl(&Version::parse(own).unwrap());
    assert_eq!(
        std::fs::read_to_string(&ctl).unwrap(),
        "same-version-controller-exact-bytes"
    );
    assert_eq!(std::fs::read_link(m.layout.worker_ctl_link()).unwrap(), ctl);
    let call = runner
        .calls()
        .into_iter()
        .find(|c| c.program == "systemd-run")
        .expect("systemd-run");
    assert!(
        call.args
            .join(" ")
            .contains(&format!("{} update --version {own}", ctl.display()))
    );
}

#[tokio::test]
async fn pre_floor_target_keeps_aware_controller_only() {
    let target = pre_floor_release();
    let unknown_current = "0123abcd";
    let m = machine_current(&[unknown_current], unknown_current);
    let aware_exe = m.home.join("aware-canterlot");
    std::fs::write(&aware_exe, b"aware-controller-bytes").unwrap();
    let (runner, restarts) = fake_worker(&m.layout, target, |_| true, None);
    let ops_dir = m.layout.worker_ops_dir();
    runner.respond(move |cmd| {
        if cmd.program != "systemd-run" {
            return None;
        }
        let mut rec = ops::begin(&ops_dir, OpRecord::new(OpKind::Update, None)).unwrap();
        ops::finish(&ops_dir, &mut rec, OpResult::Done).unwrap();
        Some(Output::ok(""))
    });
    // Offline source would fail any attempt to download the old target ctl.
    let offline = ReleaseSource {
        api_base: "http://127.0.0.1:9/".parse().unwrap(),
        download_base: "http://127.0.0.1:9/".parse().unwrap(),
        repo: "Fenicu/canterlot".into(),
    };
    let mut outside = host();
    outside.in_unit = false;
    outside.self_exe = Some(aware_exe);
    let mut args = update_to(target);
    args.force = true;
    args.hub_chain = true;
    update_worker(&args, &m.layout, &runner, &offline, &outside)
        .await
        .unwrap();
    assert_eq!(restarts.load(Ordering::SeqCst), 0);
    let own = Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let aware_ctl = m.layout.worker_ctl(&own);
    assert_eq!(
        std::fs::read_to_string(&aware_ctl).unwrap(),
        "aware-controller-bytes"
    );
    assert_eq!(
        std::fs::read_link(m.layout.worker_ctl_link()).unwrap(),
        aware_ctl
    );
    assert!(
        !m.layout
            .worker_ctl(&Version::parse(target).unwrap())
            .exists()
    );
    let call = runner
        .calls()
        .into_iter()
        .find(|c| c.program == "systemd-run")
        .expect("systemd-run");
    let text = call.args.join(" ");
    assert!(
        text.ends_with(&format!(
            "{} update --version {target} --force --hub-chain",
            aware_ctl.display()
        )),
        "{text}"
    );
}

struct InUnitDispatchRunner {
    inner: FakeRunner,
    layout: Layout,
    args: UpdateArgs,
    src: ReleaseSource,
    inner_host: canterlot_ctl::worker::WorkerHost,
    seen_ctl: Arc<std::sync::Mutex<Option<String>>>,
    reached: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Runner for InUnitDispatchRunner {
    async fn run(&self, cmd: Cmd) -> Result<Output, CtlError> {
        if cmd.program == "systemd-run" {
            self.reached.fetch_add(1, Ordering::SeqCst);
            let ctl = cmd
                .args
                .iter()
                .position(|arg| arg == "--")
                .and_then(|index| cmd.args.get(index + 1))
                .cloned();
            *self.seen_ctl.lock().unwrap() = ctl;
            let inner = update_worker(
                &self.args,
                &self.layout,
                &self.inner,
                &self.src,
                &self.inner_host,
            )
            .await;
            return match inner {
                Ok(result) => Ok(Output::failed(
                    1,
                    format!("unexpected inner result {result:?}"),
                )),
                Err(error) => Ok(Output::failed(1, format!("error: {error}\n"))),
            };
        }
        self.inner.run(cmd).await
    }
}

#[tokio::test]
async fn outer_aware_controller_simulates_real_in_unit_refusal_on_marked_data() {
    let target = pre_floor_release();
    let unknown_current = "0123abcd";
    let m = machine_current(&[unknown_current], unknown_current);
    let data_dir = custom_data_dir(&m, "outer-marked");
    write_versioned_floor(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let hub_before = std::fs::read(data_dir.join("hub.toml")).unwrap();
    let witness_before = std::fs::read(data_dir.join(FLOOR_WITNESS)).unwrap();
    let aware_exe = m.home.join("aware-canterlot");
    std::fs::write(&aware_exe, b"aware-controller-bytes").unwrap();
    let (inner, restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |_| true, None);
    let offline = ReleaseSource {
        api_base: "http://127.0.0.1:9/".parse().unwrap(),
        download_base: "http://127.0.0.1:9/".parse().unwrap(),
        repo: "Fenicu/canterlot".into(),
    };
    let seen_ctl = Arc::new(std::sync::Mutex::new(None));
    let reached = Arc::new(AtomicUsize::new(0));
    let args = update_to(target);
    let dispatch = InUnitDispatchRunner {
        inner,
        layout: m.layout.clone(),
        args: args.clone(),
        src: offline.clone(),
        inner_host: host(),
        seen_ctl: seen_ctl.clone(),
        reached: reached.clone(),
    };
    let mut outside = host();
    outside.in_unit = false;
    outside.self_exe = Some(aware_exe);
    let result = update_worker(&args, &m.layout, &dispatch, &offline, &outside)
        .await
        .unwrap();
    let OpResult::FailedBeforeChange { reason } = &result else {
        panic!("expected in-unit refusal, got {result:?}");
    };
    assert!(
        reason.contains("worker_reader_floor_requires_floor_aware_target"),
        "{reason}"
    );
    assert_eq!(reached.load(Ordering::SeqCst), 1);
    let own = Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let aware_ctl = m.layout.worker_ctl(&own);
    let seen = seen_ctl.lock().unwrap().clone();
    let expected_ctl = aware_ctl.to_string_lossy().into_owned();
    assert_eq!(seen.as_deref(), Some(expected_ctl.as_str()));
    assert_eq!(restarts.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(unknown_current)
    );
    assert_eq!(
        std::fs::read(data_dir.join("hub.toml")).unwrap(),
        hub_before
    );
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_WITNESS)).unwrap(),
        witness_before
    );
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
    let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert!(matches!(
        rec.result,
        Some(OpResult::FailedBeforeChange { .. })
    ));
}

#[tokio::test]
async fn hub_chain_waits_until_worker_sees_the_new_hub_version() {
    let m = machine(&[OLD]);
    // Сразу после перезапуска хаба воркер не подключён, затем видит старую версию,
    // и только потом — новую. Обычный обновлятор отказался бы на первом шаге.
    let (runner, statuses) =
        fake_status_sequence(vec![(OLD, None), (OLD, Some(OLD)), (NEW, Some(NEW))]);
    let src = release_server(&[NEW]).await;
    let mut args = update_to(NEW);
    args.hub_chain = true;
    let result = update_worker(&args, &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert_eq!(result, OpResult::Done, "{result:?}");
    assert!(
        statuses.load(Ordering::SeqCst) >= 3,
        "must poll through the stale statuses"
    );
}

#[tokio::test]
async fn hub_chain_gives_up_with_the_last_check_error() {
    let m = machine(&[OLD]);
    let (runner, statuses) = fake_status_sequence(vec![(OLD, Some(OLD))]);
    let src = release_server(&[NEW]).await;
    let mut chained = host();
    chained.hub_wait_polls = 3;
    let mut args = update_to(NEW);
    args.hub_chain = true;
    let err = update_worker(&args, &m.layout, &runner, &src, &chained)
        .await
        .unwrap_err();
    assert!(matches!(err, CtlError::HubOlderThanTarget { .. }), "{err}");
    assert_eq!(statuses.load(Ordering::SeqCst), 3);
    assert!(!m.layout.worker_releases().join(NEW).exists());
}

#[tokio::test]
async fn worker_only_on_hub_host_points_to_sudo_update() {
    let m = machine(&[OLD]);
    let config = m.layout.install_toml();
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "format = 1\n").unwrap();
    let (runner, _) = fake_status_sequence(vec![(OLD, Some(OLD))]);
    let src = release_server(&[NEW]).await;
    let err = update_worker(&update_to(NEW), &m.layout, &runner, &src, &host())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("sudo canterlot update"), "{err}");
}

#[tokio::test]
async fn standalone_update_does_not_wait_for_the_hub() {
    let m = machine(&[OLD]);
    let (runner, statuses) = fake_status_sequence(vec![(OLD, None)]);
    let src = release_server(&[NEW]).await;
    let mut standalone = host();
    standalone.hub_wait_polls = 10;
    let err = update_worker(&update_to(NEW), &m.layout, &runner, &src, &standalone)
        .await
        .unwrap_err();
    assert!(matches!(err, CtlError::HubVersionUnknown), "{err}");
    assert_eq!(statuses.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn worker_update_rolls_back_on_plain_data_and_clears_marker() {
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "plain");
    write_plain_hub(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let (runner, restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |v| v == PRE_FLOOR, None);
    let src = release_server(&[FLOOR_RELEASE]).await;
    let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert!(matches!(result, OpResult::RolledBack { .. }), "{result:?}");
    assert_eq!(restarts.load(Ordering::SeqCst), 2);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(PRE_FLOOR)
    );
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
    assert!(!data_dir.join(FLOOR_WITNESS).exists());
    assert_eq!(
        std::fs::read_to_string(data_dir.join("hub.toml")).unwrap(),
        format!("restore_generation = \"{FLOOR_GENERATION}\"\n")
    );
    let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(rec.result, Some(result));
    assert_eq!(rec.phase, "done");
    assert!(rec.history.iter().any(|(_, phase)| phase == "rollback"));
    let calls = runner.calls();
    assert!(calls.iter().any(is_restart));
    assert!(!calls.iter().any(|c| {
        c.program == "systemctl" && c.args.iter().any(|arg| arg == "stop" || arg == "disable")
    }));
}

#[tokio::test]
async fn worker_update_refuses_pre_floor_rollback_after_floor_exists_before_update() {
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "floor");
    write_versioned_floor(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let hub_before = std::fs::read(data_dir.join("hub.toml")).unwrap();
    let witness_before = std::fs::read(data_dir.join(FLOOR_WITNESS)).unwrap();
    let (runner, restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |v| v == PRE_FLOOR, None);
    let src = release_server(&[FLOOR_RELEASE]).await;
    let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    let OpResult::NeedsOwner { steps } = &result else {
        panic!("expected needs owner, got {result:?}");
    };
    assert!(
        steps.iter().any(|step| step.contains("recover forward")),
        "{steps:?}"
    );
    assert_eq!(restarts.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(FLOOR_RELEASE)
    );
    assert_eq!(
        std::fs::read(data_dir.join("hub.toml")).unwrap(),
        hub_before
    );
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_WITNESS)).unwrap(),
        witness_before
    );
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
    let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(rec.result, Some(result));
    assert_eq!(rec.phase, "done");
    assert!(rec.history.iter().any(|(_, phase)| phase == "rollback"));
    assert!(!matches!(
        rec.result,
        Some(OpResult::FailedBeforeChange { .. })
    ));
    assert!(!runner.calls().iter().any(|c| {
        c.program == "systemctl" && c.args.iter().any(|arg| arg == "stop" || arg == "disable")
    }));
}

#[tokio::test]
async fn worker_update_refuses_rollback_when_worker_promotes_floor_during_verify() {
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "promoted");
    write_plain_hub(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let runner = FakeRunner::new();
    let restarts = Arc::new(AtomicUsize::new(0));
    let counter = restarts.clone();
    let current = m.layout.worker_current();
    let promotion_dir = data_dir.clone();
    let new_status_calls = Arc::new(AtomicUsize::new(0));
    let verify_calls = new_status_calls.clone();
    runner.respond(move |cmd| {
        if is_restart(cmd) {
            counter.fetch_add(1, Ordering::SeqCst);
            return Some(Output::ok(""));
        }
        if !is_status(cmd) {
            return None;
        }
        let version = std::fs::read_link(&current)
            .ok()?
            .file_name()?
            .to_string_lossy()
            .into_owned();
        if version == FLOOR_RELEASE {
            let call = verify_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 4 {
                write_versioned_floor(&promotion_dir);
            }
        }
        let attached = version == PRE_FLOOR;
        Some(Output::ok(
            json!({
                "version": version,
                "connected": true,
                "connected_since": "2026-11-27T00:00:00Z",
                "hub_version": FLOOR_RELEASE,
                "executions": [{
                    "id": "e1",
                    "attached": attached,
                    "supervisor_exe": null,
                }],
            })
            .to_string(),
        ))
    });
    let src = release_server(&[FLOOR_RELEASE]).await;
    let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert!(matches!(result, OpResult::NeedsOwner { .. }), "{result:?}");
    assert_eq!(new_status_calls.load(Ordering::SeqCst), 4);
    assert_eq!(restarts.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(FLOOR_RELEASE)
    );
    assert_eq!(
        std::fs::read(data_dir.join("hub.toml")).unwrap(),
        versioned_hub_bytes()
    );
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_WITNESS)).unwrap(),
        b"version = 2\n"
    );
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
    let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(rec.result, Some(result));
    assert_eq!(rec.phase, "done");
    assert!(rec.history.iter().any(|(_, phase)| phase == "rollback"));
}

#[tokio::test]
async fn worker_update_rolls_back_floor_aware_previous_with_floor_present() {
    let m = machine_current(&[FLOOR_RELEASE, LATER_RELEASE], FLOOR_RELEASE);
    let data_dir = custom_data_dir(&m, "compatible");
    write_versioned_floor(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let hub_before = std::fs::read(data_dir.join("hub.toml")).unwrap();
    let witness_before = std::fs::read(data_dir.join(FLOOR_WITNESS)).unwrap();
    let (runner, restarts) = fake_worker(&m.layout, LATER_RELEASE, |v| v == FLOOR_RELEASE, None);
    let src = release_server(&[LATER_RELEASE]).await;
    let result = update_worker(&update_to(LATER_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert!(matches!(result, OpResult::RolledBack { .. }), "{result:?}");
    assert_eq!(restarts.load(Ordering::SeqCst), 2);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(FLOOR_RELEASE)
    );
    assert_eq!(
        std::fs::read(data_dir.join("hub.toml")).unwrap(),
        hub_before
    );
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_WITNESS)).unwrap(),
        witness_before
    );
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
}

#[tokio::test]
async fn worker_update_refuses_rollback_on_ambiguous_metadata() {
    type FloorCase = (&'static str, Option<Vec<u8>>, Option<Vec<u8>>);
    let plain = format!("restore_generation = \"{FLOOR_GENERATION}\"\n").into_bytes();
    let cases: Vec<FloorCase> = vec![
        (
            "malformed hub",
            Some(b"not valid metadata\n".to_vec()),
            None,
        ),
        (
            "unknown version",
            Some(
                format!("restore_generation = {{ version = 3, uuid = \"{FLOOR_GENERATION}\" }}\n")
                    .into_bytes(),
            ),
            Some(b"version = 2\n".to_vec()),
        ),
        ("witness without hub", None, Some(b"version = 2\n".to_vec())),
        (
            "plain plus witness",
            Some(plain),
            Some(b"version = 2\n".to_vec()),
        ),
        (
            "bad witness",
            Some(versioned_hub_bytes()),
            Some(b"version = 3\n".to_vec()),
        ),
        (
            "positional array",
            Some(format!("restore_generation = [2, \"{FLOOR_GENERATION}\"]\n").into_bytes()),
            None,
        ),
    ];
    for (name, hub, witness) in cases {
        let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
        let data_dir = custom_data_dir(&m, "ambiguous");
        prepare_data_dir(&data_dir);
        if let Some(bytes) = &hub {
            write_private(&data_dir.join("hub.toml"), bytes);
        }
        if let Some(bytes) = &witness {
            write_private(&data_dir.join(FLOOR_WITNESS), bytes);
        }
        write_worker_config(&m.layout, &data_dir);
        let (runner, restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |v| v == PRE_FLOOR, None);
        let src = release_server(&[FLOOR_RELEASE]).await;
        let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
            .await
            .unwrap();
        assert!(
            matches!(result, OpResult::NeedsOwner { .. }),
            "{name}: {result:?}"
        );
        assert_eq!(restarts.load(Ordering::SeqCst), 1, "{name}");
        assert_eq!(
            std::fs::read_link(m.layout.worker_current()).unwrap(),
            Path::new("releases").join(FLOOR_RELEASE),
            "{name}"
        );
        assert_eq!(std::fs::read(data_dir.join("hub.toml")).ok(), hub, "{name}");
        assert_eq!(
            std::fs::read(data_dir.join(FLOOR_WITNESS)).ok(),
            witness,
            "{name}"
        );
        assert!(!data_dir.join(FLOOR_ROLLBACK).exists(), "{name}");
        let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
        assert_eq!(rec.result, Some(result), "{name}");
        assert_eq!(rec.phase, "done", "{name}");
        assert!(!matches!(
            rec.result,
            Some(OpResult::FailedBeforeChange { .. })
        ));
    }
}

#[tokio::test]
async fn worker_update_refuses_rollback_to_unknown_previous_version_with_floor() {
    let unknown = "0123abcd";
    let m = machine_current(&[unknown, FLOOR_RELEASE], unknown);
    let data_dir = custom_data_dir(&m, "unknown-prev");
    write_versioned_floor(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let (runner, restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |v| v == "0123abcd", None);
    let src = release_server(&[FLOOR_RELEASE]).await;
    let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert!(matches!(result, OpResult::NeedsOwner { .. }), "{result:?}");
    assert_eq!(restarts.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(FLOOR_RELEASE)
    );
    let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(rec.result, Some(result));
    assert_eq!(rec.previous, None);
}

#[tokio::test]
async fn worker_update_blocks_pre_floor_target_when_worker_has_floor() {
    let current = "0123abcd";
    let target = PRE_FLOOR;
    let m = machine_current(&[current], current);
    let data_dir = custom_data_dir(&m, "blocked-target");
    write_versioned_floor(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let hub_before = std::fs::read(data_dir.join("hub.toml")).unwrap();
    let witness_before = std::fs::read(data_dir.join(FLOOR_WITNESS)).unwrap();
    let (runner, restarts) = fake_worker(&m.layout, target, |_| true, None);
    let src = release_server(&[target]).await;
    let mut args = update_to(target);
    args.force = true;
    let err = update_worker(&args, &m.layout, &runner, &src, &host())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("worker_reader_floor_requires_floor_aware_target"),
        "{err}"
    );
    assert_eq!(restarts.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(current)
    );
    assert!(!m.layout.worker_releases().join(target).exists());
    assert_eq!(
        std::fs::read(data_dir.join("hub.toml")).unwrap(),
        hub_before
    );
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_WITNESS)).unwrap(),
        witness_before
    );
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
    let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert!(matches!(
        rec.result,
        Some(OpResult::FailedBeforeChange { .. })
    ));
}

#[tokio::test]
async fn worker_update_refuses_rollback_when_config_is_unavailable_or_data_dir_differs() {
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "custom-floor");
    write_versioned_floor(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let (runner, restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |v| v == PRE_FLOOR, None);
    let src = release_server(&[FLOOR_RELEASE]).await;
    let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert!(matches!(result, OpResult::NeedsOwner { .. }), "{result:?}");
    assert_eq!(restarts.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(FLOOR_RELEASE)
    );
    assert!(!m.layout.worker_data_dir().exists());
    assert_eq!(
        std::fs::read(data_dir.join("hub.toml")).unwrap(),
        versioned_hub_bytes()
    );

    for (name, config) in [
        ("missing", None),
        ("malformed", Some("hub_url = [\n")),
        (
            "no data_dir",
            Some("hub_url = \"https://hub.example:8443\"\n"),
        ),
        ("relative data_dir", Some("data_dir = \"relative/store\"\n")),
    ] {
        let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
        let path = m.layout.worker_config_dir().join("worker.toml");
        match config {
            Some(text) => std::fs::write(&path, text).unwrap(),
            None => std::fs::remove_file(&path).unwrap(),
        }
        let (runner, restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |v| v == PRE_FLOOR, None);
        let src = release_server(&[FLOOR_RELEASE]).await;
        let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
            .await
            .unwrap();
        assert!(
            matches!(result, OpResult::NeedsOwner { .. }),
            "{name}: {result:?}"
        );
        assert_eq!(restarts.load(Ordering::SeqCst), 1, "{name}");
        assert_eq!(
            std::fs::read_link(m.layout.worker_current()).unwrap(),
            Path::new("releases").join(FLOOR_RELEASE),
            "{name}"
        );
        let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
        assert_eq!(rec.result, Some(result), "{name}");
        assert!(!matches!(
            rec.result,
            Some(OpResult::FailedBeforeChange { .. })
        ));
    }
}

#[tokio::test]
async fn worker_update_does_not_clobber_existing_rollback_marker() {
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "marker");
    write_plain_hub(&data_dir);
    let marker = b"version = 1\nforeign = true\n";
    write_private(&data_dir.join(FLOOR_ROLLBACK), marker);
    write_worker_config(&m.layout, &data_dir);
    let (runner, restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |v| v == PRE_FLOOR, None);
    let src = release_server(&[FLOOR_RELEASE]).await;
    let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert!(matches!(result, OpResult::NeedsOwner { .. }), "{result:?}");
    assert_eq!(restarts.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(FLOOR_RELEASE)
    );
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        marker
    );
}

#[tokio::test]
async fn force_and_hub_chain_do_not_bypass_floor_rollback_refusal() {
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "forced");
    write_versioned_floor(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let (runner, restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |v| v == PRE_FLOOR, None);
    let src = release_server(&[FLOOR_RELEASE]).await;
    let mut args = update_to(FLOOR_RELEASE);
    args.force = true;
    args.hub_chain = true;
    let result = update_worker(&args, &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert!(matches!(result, OpResult::NeedsOwner { .. }), "{result:?}");
    assert_eq!(restarts.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(FLOOR_RELEASE)
    );
}

struct PauseOnSecondRestart {
    inner: FakeRunner,
    restarts: Arc<AtomicUsize>,
    reached: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

#[async_trait::async_trait]
impl Runner for PauseOnSecondRestart {
    async fn run(&self, cmd: Cmd) -> Result<Output, CtlError> {
        if is_restart(&cmd) {
            let call = self.restarts.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 2 {
                if let Some(sender) = self.reached.lock().unwrap().take() {
                    let _ = sender.send(());
                }
                std::future::pending::<()>().await;
            }
        }
        self.inner.run(cmd).await
    }
}

#[tokio::test]
async fn cancelled_update_after_link_switch_keeps_rollback_intent() {
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "cancelled");
    write_plain_hub(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let (inner, inner_restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |v| v == PRE_FLOOR, None);
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let runner = PauseOnSecondRestart {
        inner,
        restarts: Arc::new(AtomicUsize::new(0)),
        reached: std::sync::Mutex::new(Some(sender)),
    };
    let src = release_server(&[FLOOR_RELEASE]).await;
    let args = update_to(FLOOR_RELEASE);
    let update_host = host();
    {
        let update = update_worker(&args, &m.layout, &runner, &src, &update_host);
        tokio::pin!(update);
        tokio::select! {
            reached = receiver => assert!(reached.is_ok()),
            result = &mut update => panic!("update finished before the cancelled restart: {result:?}"),
        }
    }
    assert_eq!(runner.restarts.load(Ordering::SeqCst), 2);
    assert_eq!(inner_restarts.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(PRE_FLOOR)
    );
    let rec = ops::unfinished(&m.layout.worker_ops_dir())
        .unwrap()
        .expect("cancelled operation remains unfinished");
    assert_eq!(
        std::fs::read_to_string(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        format!("version = 1\noperation = \"{}\"\n", rec.id)
    );
    assert_eq!(
        std::fs::read_to_string(data_dir.join("hub.toml")).unwrap(),
        format!("restore_generation = \"{FLOOR_GENERATION}\"\n")
    );
    assert!(!data_dir.join(FLOOR_WITNESS).exists());
    assert_eq!(rec.phase, "rollback");
    assert_eq!(rec.result, None);
    assert!(rec.history.iter().any(|(_, phase)| phase == "rollback"));

    // An interrupted operation blocks a new update until the operator preserves
    // the unfinished record and moves it out of the active ops directory.
    let blocked = update_worker(
        &update_to(FLOOR_RELEASE),
        &m.layout,
        &runner,
        &src,
        &update_host,
    )
    .await;
    assert!(
        matches!(blocked, Err(CtlError::Unfinished(_))),
        "{blocked:?}"
    );
    assert_eq!(
        ops::unfinished(&m.layout.worker_ops_dir())
            .unwrap()
            .unwrap()
            .id,
        rec.id
    );
    let evidence = m.home.join("ops-evidence");
    std::fs::create_dir_all(&evidence).unwrap();
    std::fs::rename(
        m.layout.worker_ops_dir().join(format!("{}.json", rec.id)),
        evidence.join(format!("{}.json", rec.id)),
    )
    .unwrap();
    let (healthy, _) = fake_worker(&m.layout, FLOOR_RELEASE, |_| true, None);
    let recovered = update_worker(
        &update_to(FLOOR_RELEASE),
        &m.layout,
        &healthy,
        &src,
        &update_host,
    )
    .await
    .unwrap();
    assert!(
        matches!(recovered, OpResult::NeedsOwner { .. }),
        "{recovered:?}"
    );
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(FLOOR_RELEASE)
    );
    assert_eq!(
        std::fs::read_to_string(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        format!("version = 1\noperation = \"{}\"\n", rec.id)
    );
    assert!(!data_dir.join(FLOOR_WITNESS).exists());
    let latest = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(latest.result, Some(recovered));
}

fn status_json_with_hub(version: &str, hub: &str, connected: bool, attached: bool) -> String {
    json!({
        "version": version,
        "connected": connected,
        "connected_since": "2026-11-27T00:00:00Z",
        "hub_version": hub,
        "executions": [{
            "id": "e1",
            "attached": attached,
            "supervisor_exe": null,
        }],
    })
    .to_string()
}

fn status_json(version: &str, connected: bool, attached: bool) -> String {
    status_json_with_hub(version, FLOOR_RELEASE, connected, attached)
}

#[tokio::test]
async fn worker_update_post_rename_sync_failure_does_not_restart_or_report_failed_before_change() {
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "forward-sync");
    write_plain_hub(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let (runner, restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |_| true, None);
    let src = release_server(&[FLOOR_RELEASE]).await;
    canterlot_ctl::fsx::fail_next_symlink_parent_sync();
    let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    let OpResult::NeedsOwner { steps } = &result else {
        panic!("expected needs owner, got {result:?}");
    };
    assert_eq!(restarts.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(FLOOR_RELEASE)
    );
    assert!(
        steps.iter().any(|step| step.contains("NOT restarted")),
        "{steps:?}"
    );
    assert!(
        steps.iter().any(|step| step.contains("not synced")),
        "{steps:?}"
    );
    assert!(
        !steps.iter().any(|step| step.contains("remains current")),
        "{steps:?}"
    );
    assert_eq!(
        std::fs::read_to_string(data_dir.join("hub.toml")).unwrap(),
        format!("restore_generation = \"{FLOOR_GENERATION}\"\n")
    );
    let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(rec.result, Some(result));
    assert!(!matches!(
        rec.result,
        Some(OpResult::FailedBeforeChange { .. })
    ));
}

#[tokio::test]
async fn worker_update_rollback_parent_sync_failure_keeps_intent_and_does_not_start_old() {
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "rollback-sync");
    write_plain_hub(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let runner = FakeRunner::new();
    let restarts = Arc::new(AtomicUsize::new(0));
    let counter = restarts.clone();
    let current = m.layout.worker_current();
    runner.respond(move |cmd| {
        if is_restart(cmd) {
            counter.fetch_add(1, Ordering::SeqCst);
            return Some(Output::ok(""));
        }
        if !is_status(cmd) {
            return None;
        }
        let version = std::fs::read_link(&current)
            .ok()?
            .file_name()?
            .to_string_lossy()
            .into_owned();
        if version == FLOOR_RELEASE {
            canterlot_ctl::fsx::fail_next_symlink_parent_sync();
        }
        Some(Output::ok(status_json(
            &version,
            true,
            version == PRE_FLOOR,
        )))
    });
    let src = release_server(&[FLOOR_RELEASE]).await;
    let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    let OpResult::NeedsOwner { steps } = &result else {
        panic!("expected needs owner, got {result:?}");
    };
    assert_eq!(restarts.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(PRE_FLOOR)
    );
    assert!(
        steps.iter().any(|step| step.contains("sync failed")),
        "{steps:?}"
    );
    assert!(
        steps.iter().any(|step| step.contains("NOT started")),
        "{steps:?}"
    );
    let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(
        std::fs::read_to_string(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        format!("version = 1\noperation = \"{}\"\n", rec.id)
    );
    assert_eq!(rec.result, Some(result));
    assert!(!matches!(
        rec.result,
        Some(OpResult::FailedBeforeChange { .. })
    ));
}

#[tokio::test]
async fn worker_update_failed_second_restart_reports_true_link_and_marker() {
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "second-restart-fail");
    write_plain_hub(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let runner = FakeRunner::new();
    let restarts = Arc::new(AtomicUsize::new(0));
    let counter = restarts.clone();
    let current = m.layout.worker_current();
    runner.respond(move |cmd| {
        if is_restart(cmd) {
            let call = counter.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 2 {
                return Some(Output::failed(1, "restart failed"));
            }
            return Some(Output::ok(""));
        }
        if !is_status(cmd) {
            return None;
        }
        let version = std::fs::read_link(&current)
            .ok()?
            .file_name()?
            .to_string_lossy()
            .into_owned();
        Some(Output::ok(status_json(
            &version,
            true,
            version == PRE_FLOOR,
        )))
    });
    let src = release_server(&[FLOOR_RELEASE]).await;
    let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    let OpResult::NeedsOwner { steps } = &result else {
        panic!("expected needs owner, got {result:?}");
    };
    assert_eq!(restarts.load(Ordering::SeqCst), 2);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(PRE_FLOOR)
    );
    assert!(
        steps.iter().any(|step| step.contains("now points to")),
        "{steps:?}"
    );
    assert!(
        steps.iter().any(|step| step.contains("NOT confirmed")),
        "{steps:?}"
    );
    assert!(
        !steps.iter().any(|step| step.contains("remains current")),
        "{steps:?}"
    );
    let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(
        std::fs::read_to_string(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        format!("version = 1\noperation = \"{}\"\n", rec.id)
    );
    assert_eq!(rec.result, Some(result));
    assert!(!matches!(
        rec.result,
        Some(OpResult::FailedBeforeChange { .. })
    ));
}

#[tokio::test]
async fn worker_update_rollback_rejects_wrong_reported_version_but_keeps_marker() {
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "wrong-version");
    write_plain_hub(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let runner = FakeRunner::new();
    let restarts = Arc::new(AtomicUsize::new(0));
    let counter = restarts.clone();
    runner.respond(move |cmd| {
        if is_restart(cmd) {
            counter.fetch_add(1, Ordering::SeqCst);
            return Some(Output::ok(""));
        }
        if !is_status(cmd) {
            return None;
        }
        let running = counter.load(Ordering::SeqCst);
        let body = if running == 0 {
            status_json(PRE_FLOOR, true, true)
        } else if running == 1 {
            status_json(FLOOR_RELEASE, true, false)
        } else {
            status_json(FLOOR_RELEASE, true, true)
        };
        Some(Output::ok(body))
    });
    let src = release_server(&[FLOOR_RELEASE]).await;
    let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    let OpResult::NeedsOwner { steps } = &result else {
        panic!("expected needs owner, got {result:?}");
    };
    assert_eq!(restarts.load(Ordering::SeqCst), 2);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(PRE_FLOOR)
    );
    assert!(
        steps.iter().any(|step| step.contains("not proven running")),
        "{steps:?}"
    );
    assert!(
        steps.iter().any(|step| step.contains(FLOOR_RELEASE)),
        "{steps:?}"
    );
    let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(
        std::fs::read_to_string(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        format!("version = 1\noperation = \"{}\"\n", rec.id)
    );
    assert_eq!(rec.result, Some(result));
}

#[tokio::test]
async fn worker_update_compatible_rollback_does_not_verify_disappeared_execution_as_success() {
    let m = machine_current(&[FLOOR_RELEASE, LATER_RELEASE], FLOOR_RELEASE);
    let data_dir = custom_data_dir(&m, "disappeared");
    write_versioned_floor(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let runner = FakeRunner::new();
    let restarts = Arc::new(AtomicUsize::new(0));
    let counter = restarts.clone();
    let marker_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = marker_seen.clone();
    let dir = data_dir.clone();
    runner.respond(move |cmd| {
        if is_restart(cmd) {
            counter.fetch_add(1, Ordering::SeqCst);
            return Some(Output::ok(""));
        }
        if !is_status(cmd) {
            return None;
        }
        let running = counter.load(Ordering::SeqCst);
        if running >= 2 && dir.join(FLOOR_ROLLBACK).exists() {
            seen.store(true, Ordering::SeqCst);
        }
        let body = if running == 0 {
            status_json_with_hub(FLOOR_RELEASE, LATER_RELEASE, true, true)
        } else {
            // e1 finished naturally during staging, so no successful status contains it.
            json!({
                "version": if running == 1 { LATER_RELEASE } else { FLOOR_RELEASE },
                "connected": true,
                "connected_since": "2026-11-27T00:00:00Z",
                "hub_version": LATER_RELEASE,
                "executions": [],
            })
            .to_string()
        };
        Some(Output::ok(body))
    });
    let src = release_server(&[LATER_RELEASE]).await;
    let result = update_worker(&update_to(LATER_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    let OpResult::NeedsOwner { steps } = &result else {
        panic!("expected needs owner, got {result:?}");
    };
    assert_eq!(restarts.load(Ordering::SeqCst), 2);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(FLOOR_RELEASE)
    );
    assert!(!marker_seen.load(Ordering::SeqCst));
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
    assert!(
        steps
            .iter()
            .any(|step| step.contains("preserved execution set was NOT verified")),
        "{steps:?}"
    );
    let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(rec.result, Some(result));
}

#[tokio::test]
async fn worker_update_compatible_rollback_writes_no_intent_before_first_poll() {
    let m = machine_current(&[FLOOR_RELEASE, LATER_RELEASE], FLOOR_RELEASE);
    let data_dir = custom_data_dir(&m, "compatible-no-intent");
    write_versioned_floor(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let runner = FakeRunner::new();
    let restarts = Arc::new(AtomicUsize::new(0));
    let counter = restarts.clone();
    let marker_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = marker_seen.clone();
    let dir = data_dir.clone();
    let current = m.layout.worker_current();
    runner.respond(move |cmd| {
        if is_restart(cmd) {
            counter.fetch_add(1, Ordering::SeqCst);
            return Some(Output::ok(""));
        }
        if !is_status(cmd) {
            return None;
        }
        if counter.load(Ordering::SeqCst) >= 2 && dir.join(FLOOR_ROLLBACK).exists() {
            seen.store(true, Ordering::SeqCst);
        }
        let version = std::fs::read_link(&current)
            .ok()?
            .file_name()?
            .to_string_lossy()
            .into_owned();
        Some(Output::ok(status_json_with_hub(
            &version,
            LATER_RELEASE,
            true,
            version == FLOOR_RELEASE,
        )))
    });
    let src = release_server(&[LATER_RELEASE]).await;
    let result = update_worker(&update_to(LATER_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert!(matches!(result, OpResult::RolledBack { .. }), "{result:?}");
    assert!(!marker_seen.load(Ordering::SeqCst));
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
}

#[tokio::test]
async fn worker_update_forward_clears_only_settled_stale_intent_but_not_unresolved() {
    // Truly stale marker: matching operation record is settled in the worker ops log.
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "forward-intent");
    write_plain_hub(&data_dir);
    let stale_id = add_settled_operation(
        &m.layout,
        OpKind::Update,
        OpResult::FailedBeforeChange {
            reason: "prior attempt left a marker".into(),
        },
    );
    let stale = marker_bytes(&stale_id);
    write_private(&data_dir.join(FLOOR_ROLLBACK), &stale);
    write_worker_config(&m.layout, &data_dir);
    let (runner, restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |_| true, None);
    let src = release_server(&[FLOOR_RELEASE]).await;
    let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert_eq!(result, OpResult::Done);
    assert_eq!(restarts.load(Ordering::SeqCst), 1);
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(FLOOR_RELEASE)
    );

    // Recognized UUID without settled operation evidence is preserved and not reported Done.
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "forward-related-uuid");
    write_plain_hub(&data_dir);
    let unrelated = marker_bytes("00000000-0000-7000-8000-000000000044");
    write_private(&data_dir.join(FLOOR_ROLLBACK), &unrelated);
    write_worker_config(&m.layout, &data_dir);
    let (runner, _) = fake_worker(&m.layout, FLOOR_RELEASE, |_| true, None);
    let src = release_server(&[FLOOR_RELEASE]).await;
    let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert!(matches!(result, OpResult::NeedsOwner { .. }), "{result:?}");
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(FLOOR_RELEASE)
    );
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        unrelated
    );
    let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(rec.result, Some(result));

    // Foreign marker shape is preserved too.
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "forward-foreign-intent");
    write_plain_hub(&data_dir);
    let foreign = b"version = 1\nforeign = true\n";
    write_private(&data_dir.join(FLOOR_ROLLBACK), foreign);
    write_worker_config(&m.layout, &data_dir);
    let (runner, _) = fake_worker(&m.layout, FLOOR_RELEASE, |_| true, None);
    let src = release_server(&[FLOOR_RELEASE]).await;
    let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert!(matches!(result, OpResult::NeedsOwner { .. }), "{result:?}");
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        foreign
    );

    // In-flight valid UUID: unfinished operation record blocks and marker is preserved.
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "forward-inflight-uuid");
    write_plain_hub(&data_dir);
    let inflight = OpRecord::new(OpKind::Update, Some(Version::parse(FLOOR_RELEASE).unwrap()));
    let inflight_id = inflight.id.0.clone();
    ops::begin(&m.layout.worker_ops_dir(), inflight).unwrap();
    let inflight_marker = marker_bytes(&inflight_id);
    write_private(&data_dir.join(FLOOR_ROLLBACK), &inflight_marker);
    write_worker_config(&m.layout, &data_dir);
    let (runner, restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |_| true, None);
    let src = release_server(&[FLOOR_RELEASE]).await;
    let blocked = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host()).await;
    assert!(
        matches!(blocked, Err(CtlError::Unfinished(_))),
        "{blocked:?}"
    );
    assert_eq!(restarts.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(PRE_FLOOR)
    );
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        inflight_marker
    );
}

#[tokio::test]
async fn worker_update_same_version_retry_needs_healthy_worker_and_clears_known_marker() {
    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "same-version");
    write_versioned_floor(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let (runner, restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |v| v == PRE_FLOOR, None);
    let src = release_server(&[FLOOR_RELEASE]).await;
    let first = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert!(matches!(first, OpResult::NeedsOwner { .. }), "{first:?}");
    assert_eq!(restarts.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(FLOOR_RELEASE)
    );

    // Same-version retry cannot report Done from link equality while e1 is detached.
    let second = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert!(matches!(second, OpResult::NeedsOwner { .. }), "{second:?}");
    let second_rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(second_rec.result, Some(second));

    let stale_id = add_settled_operation(
        &m.layout,
        OpKind::Update,
        OpResult::RolledBack {
            reason: "prior compatible return".into(),
        },
    );
    let stale = marker_bytes(&stale_id);
    write_private(&data_dir.join(FLOOR_ROLLBACK), &stale);
    let (healthy, healthy_restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |_| true, None);
    let third = update_worker(
        &update_to(FLOOR_RELEASE),
        &m.layout,
        &healthy,
        &src,
        &host(),
    )
    .await
    .unwrap();
    assert_eq!(third, OpResult::Done);
    assert_eq!(healthy_restarts.load(Ordering::SeqCst), 0);
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());

    let foreign = b"version = 1\nforeign = true\n";
    write_private(&data_dir.join(FLOOR_ROLLBACK), foreign);
    let fourth = update_worker(
        &update_to(FLOOR_RELEASE),
        &m.layout,
        &healthy,
        &src,
        &host(),
    )
    .await
    .unwrap();
    assert!(matches!(fourth, OpResult::NeedsOwner { .. }), "{fourth:?}");
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        foreign
    );
}

#[tokio::test]
async fn worker_update_same_version_requires_durable_link_before_clearing_settled_marker() {
    let m = machine_current(&[FLOOR_RELEASE], FLOOR_RELEASE);
    let data_dir = custom_data_dir(&m, "same-version-sync");
    write_versioned_floor(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let stale_id = add_settled_operation(
        &m.layout,
        OpKind::Update,
        OpResult::FailedBeforeChange {
            reason: "old settled update".into(),
        },
    );
    let marker = marker_bytes(&stale_id);
    write_private(&data_dir.join(FLOOR_ROLLBACK), &marker);
    let (healthy, _) = fake_worker(&m.layout, FLOOR_RELEASE, |_| true, None);
    let src = release_server(&[FLOOR_RELEASE]).await;
    canterlot_ctl::fsx::fail_next_symlink_parent_sync();
    let first = update_worker(
        &update_to(FLOOR_RELEASE),
        &m.layout,
        &healthy,
        &src,
        &host(),
    )
    .await
    .unwrap();
    assert!(matches!(first, OpResult::NeedsOwner { .. }), "{first:?}");
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        marker
    );
    let second = update_worker(
        &update_to(FLOOR_RELEASE),
        &m.layout,
        &healthy,
        &src,
        &host(),
    )
    .await
    .unwrap();
    assert_eq!(second, OpResult::Done);
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
}

#[tokio::test]
async fn worker_update_same_version_preserves_changed_or_unproven_marker() {
    // Marker changes to another valid UUID while same-version recovery awaits status.
    let m = machine_current(&[FLOOR_RELEASE], FLOOR_RELEASE);
    let data_dir = custom_data_dir(&m, "same-version-changed");
    write_versioned_floor(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let marker_a = marker_bytes("00000000-0000-7000-8000-000000000045");
    let marker_b = marker_bytes("00000000-0000-7000-8000-000000000046");
    write_private(&data_dir.join(FLOOR_ROLLBACK), &marker_a);
    let runner = FakeRunner::new();
    let marker_path = data_dir.join(FLOOR_ROLLBACK);
    let replacement = marker_b.clone();
    runner.respond(move |cmd| {
        if !is_status(cmd) {
            return None;
        }
        std::fs::write(&marker_path, &replacement).unwrap();
        Some(Output::ok(status_json(FLOOR_RELEASE, true, true)))
    });
    let src = release_server(&[FLOOR_RELEASE]).await;
    let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    assert!(matches!(result, OpResult::NeedsOwner { .. }), "{result:?}");
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        marker_b
    );
    let rec = ops::latest(&m.layout.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(rec.result, Some(result));

    // A recognized UUID without settled operation record is preserved too.
    let m = machine_current(&[FLOOR_RELEASE], FLOOR_RELEASE);
    let data_dir = custom_data_dir(&m, "same-version-unproven");
    write_versioned_floor(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let unproven = marker_bytes("00000000-0000-7000-8000-000000000047");
    write_private(&data_dir.join(FLOOR_ROLLBACK), &unproven);
    let (healthy, _) = fake_worker(&m.layout, FLOOR_RELEASE, |_| true, None);
    let src = release_server(&[FLOOR_RELEASE]).await;
    let result = update_worker(
        &update_to(FLOOR_RELEASE),
        &m.layout,
        &healthy,
        &src,
        &host(),
    )
    .await
    .unwrap();
    assert!(matches!(result, OpResult::NeedsOwner { .. }), "{result:?}");
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_ROLLBACK)).unwrap(),
        unproven
    );
}

#[tokio::test]
async fn worker_update_rollback_lock_contention_sees_late_floor_after_lock() {
    use rustix::fs::{FlockOperation, flock};

    let m = machine_current(&[PRE_FLOOR, FLOOR_RELEASE], PRE_FLOOR);
    let data_dir = custom_data_dir(&m, "contended");
    write_plain_hub(&data_dir);
    write_worker_config(&m.layout, &data_dir);
    let dir_for_helper = data_dir.clone();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (attempted_tx, attempted_rx) = std::sync::mpsc::channel();
    let helper = std::thread::spawn(move || {
        let lock = std::fs::File::open(&dir_for_helper).unwrap();
        flock(&lock, FlockOperation::LockExclusive).unwrap();
        locked_tx.send(()).unwrap();
        attempted_rx.recv().unwrap();
        // The installer-side check has reached the real lock acquisition while the
        // writer holds the directory lock; publish the floor before releasing it.
        write_private(&dir_for_helper.join("hub.toml"), &versioned_hub_bytes());
        write_private(&dir_for_helper.join(FLOOR_WITNESS), b"version = 2\n");
        drop(lock);
    });
    locked_rx.recv().unwrap();
    let (runner, restarts) = fake_worker(&m.layout, FLOOR_RELEASE, |v| v == PRE_FLOOR, None);
    let src = release_server(&[FLOOR_RELEASE]).await;
    canterlot_ctl::worker_floor::set_before_data_dir_lock_hook(move || {
        let _ = attempted_tx.send(());
    });
    let result = update_worker(&update_to(FLOOR_RELEASE), &m.layout, &runner, &src, &host())
        .await
        .unwrap();
    helper.join().unwrap();
    assert!(matches!(result, OpResult::NeedsOwner { .. }), "{result:?}");
    assert_eq!(restarts.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_link(m.layout.worker_current()).unwrap(),
        Path::new("releases").join(FLOOR_RELEASE)
    );
    assert_eq!(
        std::fs::read(data_dir.join("hub.toml")).unwrap(),
        versioned_hub_bytes()
    );
    assert_eq!(
        std::fs::read(data_dir.join(FLOOR_WITNESS)).unwrap(),
        b"version = 2\n"
    );
    assert!(!data_dir.join(FLOOR_ROLLBACK).exists());
}
