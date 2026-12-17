//! Установка на FakeRunner: проверяется последовательность команд и файлы во временном
//! корне. Ни Docker, ни systemd, ни сеть не трогаются; релиз раздаёт локальный сервер.
// Ошибки утилиты несут запись операции, как и в самой библиотеке.
#![allow(clippy::result_large_err)]

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::get,
};
use canterlot_ctl::{
    cli::{InstallArgs, TlsMode, UninstallArgs, Version},
    error::CtlError,
    install::{Host, install},
    layout::Layout,
    ops::{self, DbIdentity, OpKind, OpRecord, OpResult},
    release::ReleaseSource,
    render,
    runner::{Cmd, FakeRunner, Output},
    state::InstallState,
    status::status,
    uninstall::uninstall_hub,
};
use flate2::{Compression, write::GzEncoder};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

const VERSION: &str = "1.2.3";
const IDS: [&str; 3] = [
    "00000000-0000-7000-8000-000000000001",
    "00000000-0000-7000-8000-000000000002",
    "00000000-0000-7000-8000-000000000003",
];
const OWNER: &str = "00000000-0000-7000-8000-000000000004";
const MACHINE: &str = "00000000-0000-7000-8000-000000000005";

#[derive(Default)]
struct Assets {
    bodies: Mutex<BTreeMap<String, Vec<u8>>>,
}

async fn serve(State(state): State<Arc<Assets>>, uri: Uri) -> Response {
    let path = uri.path().to_string();
    if path.ends_with("/releases/latest") {
        return Json(json!({ "tag_name": format!("v{VERSION}") })).into_response();
    }
    let name = path.rsplit('/').next().unwrap_or("").to_string();
    match state.bodies.lock().unwrap().get(&name).cloned() {
        Some(bytes) => bytes.into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (name, data) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append_data(&mut header, name, *data).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::new();
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn release_files(version: &str) -> Vec<(String, Vec<u8>)> {
    vec![
        (
            format!("canterlot-hub-{version}-x86_64-linux-gnu.tar.gz"),
            tar_gz(&[("canterlot-hub", b"hub")]),
        ),
        (
            format!("canterlot-worker-{version}-x86_64-linux-gnu.tar.gz"),
            tar_gz(&[("canterlot-worker", b"worker")]),
        ),
        (
            format!("canterlot-web-{version}.tar.gz"),
            tar_gz(&[("200.html", b"<html></html>")]),
        ),
        (
            format!("canterlot-csp-{version}.txt"),
            b"default-src 'self'; connect-src 'self' wss://chat.example.com\n".to_vec(),
        ),
    ]
}

/// Каталог выпуска в форме `--from-dir`: те же архивы и контрольные суммы, что раздаёт сервер.
fn release_dir(dir: &Path, version: &str) {
    let files = release_files(version);
    let mut sums = String::new();
    for (name, body) in &files {
        let _ = writeln!(sums, "{}  {name}", hex(&Sha256::digest(body)));
        std::fs::write(dir.join(name), body).unwrap();
    }
    std::fs::write(dir.join("SHA256SUMS"), sums).unwrap();
    std::fs::write(dir.join("RELEASE"), format!("version={version}\n")).unwrap();
}

async fn release_server() -> (ReleaseSource, tokio::task::JoinHandle<()>) {
    let state = Arc::new(Assets::default());
    let files = release_files(VERSION);
    let mut sums = String::new();
    for (name, body) in &files {
        let _ = writeln!(sums, "{}  {name}", hex(&Sha256::digest(body)));
    }
    {
        let mut bodies = state.bodies.lock().unwrap();
        for (name, body) in files {
            bodies.insert(name, body);
        }
        bodies.insert("SHA256SUMS".into(), sums.into_bytes());
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(get(serve)).with_state(state);
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let source = ReleaseSource {
        api_base: format!("http://{addr}/").parse().unwrap(),
        download_base: format!("http://{addr}/").parse().unwrap(),
        repo: "Fenicu/canterlot".into(),
    };
    (source, task)
}

struct Fixture {
    _dir: tempfile::TempDir,
    layout: Layout,
    home: PathBuf,
    runner: FakeRunner,
    probe_ready: Arc<AtomicBool>,
    identity: Arc<Mutex<String>>,
    status_version: Arc<Mutex<Option<String>>>,
    probe_version: Arc<Mutex<String>>,
}

fn args() -> InstallArgs {
    InstallArgs {
        worker_user: Some("worker".into()),
        tls: Some(TlsMode::SelfSigned),
        origin: Some("https://192.0.2.10".into()),
        grpc_endpoint: Some("192.0.2.10:7443".into()),
        yes: true,
        ..InstallArgs::default()
    }
}

fn host() -> Host {
    Host {
        sudo_user: None,
        hostname: "workstation".into(),
        is_root: true,
        interactive: false,
        self_exe: None,
        retries: 2,
        retry_delay: Duration::ZERO,
    }
}

fn identity_line(installation: &str) -> String {
    format!(
        "7300000000000000001|16384|{installation}|{}|{OWNER}\n",
        IDS[2]
    )
}

fn stdin(cmd: &Cmd) -> String {
    String::from_utf8_lossy(cmd.stdin.as_deref().unwrap_or_default()).into_owned()
}

fn has(cmd: &Cmd, needle: &[&str]) -> bool {
    cmd.args
        .windows(needle.len())
        .any(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
}

fn fixture() -> Fixture {
    fixture_at(VERSION)
}

/// Та же установка, но подделанный хаб называет заданную версию: границы выпуска
/// проверяются на цели, отличной от обычной.
fn fixture_at(version: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let layout = Layout::new(root, Some(home.clone()));
    let runner = FakeRunner::new();
    let probe_ready = Arc::new(AtomicBool::new(true));
    let identity = Arc::new(Mutex::new(identity_line(IDS[1])));
    let status_version = Arc::new(Mutex::new(None));
    let probe_version = Arc::new(Mutex::new(version.to_owned()));
    let manifest = layout.manifest_dir().join("installation.toml");
    let home_text = home.display().to_string();
    let hub_version = version.to_owned();
    let current_link = layout.worker_current();
    {
        let probe_ready = probe_ready.clone();
        let identity = identity.clone();
        let status_version = status_version.clone();
        let probe_version = probe_version.clone();
        let current_link = current_link.clone();
        runner.respond(move |cmd| {
            let input = stdin(cmd);
            if cmd.args.first().map(String::as_str) == Some("status") {
                let reported = status_version.lock().unwrap().clone().unwrap_or_else(|| {
                    std::fs::read_link(&current_link)
                        .ok()
                        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                        .unwrap_or_else(|| hub_version.clone())
                });
                return Some(Output::ok(
                    json!({
                        "version": reported,
                        "connected": true,
                        "hub_version": hub_version.clone(),
                        "executions": [],
                    })
                    .to_string(),
                ));
            }
            match cmd.program.as_str() {
                "getent" => Some(Output::ok(format!(
                    "worker:x:1000:1000::{home_text}:/bin/bash\n"
                ))),
                "id" => Some(Output::ok("1000\n")),
                "df" => Some(Output::ok("Avail\n100000000000\n")),
                "ldd" => Some(Output::ok("ldd (Debian GLIBC 2.41-12) 2.41\n")),
                "sh" => {
                    if cmd.args.iter().any(|a| a.contains("command -v claude")) {
                        Some(Output::ok("/srv/tools/claude\n"))
                    } else {
                        Some(Output::failed(1, ""))
                    }
                }
                "docker" if has(cmd, &["hub-init"]) => {
                    // Настоящий init пишет манифест; подделка делает то же.
                    std::fs::write(
                        &manifest,
                        format!(
                            "installation_id = \"{}\"\nrestore_generation = \"{}\"\nrestore_in_progress = false\n",
                            IDS[1], IDS[2]
                        ),
                    )
                    .unwrap();
                    Some(Output::ok(""))
                }
                "docker" if has(cmd, &["probe"]) => {
                    let probed_version = probe_version.lock().unwrap().clone();
                    if probe_ready.load(Ordering::SeqCst) {
                        Some(Output::ok(format!(
                            "{{\"ready\":true,\"version\":\"{probed_version}\",\"status\":{{}}}}\n"
                        )))
                    } else {
                        Some(Output {
                            status: 1,
                            stdout: format!(
                                "{{\"ready\":false,\"version\":\"{probed_version}\",\"status\":{{}}}}\n"
                            )
                            .into_bytes(),
                            stderr: Vec::new(),
                        })
                    }
                }
                "docker" if has(cmd, &["machine", "add"]) => Some(Output::ok(format!(
                    "machine_id={MACHINE}\ninstallation_id={}\nrestore_generation={}\ntoken=test-token-value\n",
                    IDS[1], IDS[2]
                ))),
                "docker" if has(cmd, &["recovery-link"]) => {
                    Some(Output::ok("https://192.0.2.10/recover#test\n"))
                }
                "docker" if input.contains("pg_control_system") => {
                    Some(Output::ok(identity.lock().unwrap().clone()))
                }
                "docker" if input.contains("pg_tables") => Some(Output::ok("0\n")),
                "docker" if input.contains("availability") => Some(Output::ok("available\n")),
                "docker" if input.contains("from executions") => Some(Output::ok("0\n")),
                _ => None,
            }
        });
    }
    Fixture {
        _dir: dir,
        layout,
        home,
        runner,
        probe_ready,
        identity,
        status_version,
        probe_version,
    }
}

fn position(calls: &[Cmd], what: &str, pred: impl Fn(&Cmd) -> bool) -> usize {
    calls
        .iter()
        .position(pred)
        .unwrap_or_else(|| panic!("missing {what} in {calls:#?}"))
}

#[tokio::test]
async fn install_fresh_runs_expected_commands() {
    let (src, server) = release_server().await;
    let fx = fixture();
    let report = install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap();
    let calls = fx.runner.calls();
    let up_pg = position(&calls, "up postgres", |c| has(c, &["up", "-d", "postgres"]));
    let role = position(&calls, "role", |c| {
        stdin(c).contains("CREATE ROLE canterlot")
    });
    let init = position(&calls, "init", |c| has(c, &["run", "--rm", "hub-init"]));
    let up = position(&calls, "up", |c| {
        c.program == "docker" && c.args.ends_with(&["up".into(), "-d".into()])
    });
    let probe = position(&calls, "probe", |c| has(c, &["probe"]));
    let add = position(&calls, "machine add", |c| {
        has(c, &["machine", "add"]) && has(c, &["--name", "workstation"])
    });
    let enable = position(&calls, "enable", |c| {
        c.program == "systemctl"
            && has(c, &["--user", "enable", "--now", "canterlot-worker"])
            && c.as_user.as_deref() == Some("worker")
    });
    let connected = position(&calls, "connected", |c| stdin(c).contains("availability"));
    assert!(up_pg < role && role < init && init < up && up < probe);
    assert!(probe < add && add < enable && enable < connected);
    // Секреты не уходят в аргументы команд.
    let secret = std::fs::read_to_string(fx.layout.hub_etc().join("proxy.secret")).unwrap();
    let db_url = std::fs::read_to_string(fx.layout.hub_etc().join("db.url")).unwrap();
    let password = db_url
        .strip_prefix("postgres://canterlot:")
        .and_then(|rest| rest.split('@').next())
        .unwrap()
        .to_owned();
    assert_eq!(password.len(), 64);
    for call in &calls {
        for arg in &call.args {
            assert!(!arg.contains(&secret), "proxy secret in {call:?}");
            assert!(!arg.contains(&password), "db password in {call:?}");
            assert!(!arg.contains("test-token-value"), "token in {call:?}");
        }
    }

    let config = fx.home.join(".config/canterlot");
    assert_eq!(
        std::fs::read_to_string(config.join("token")).unwrap(),
        "test-token-value"
    );
    let worker: toml::Table =
        toml::from_str(&std::fs::read_to_string(config.join("worker.toml")).unwrap()).unwrap();
    assert_eq!(worker["machine_id"].as_str(), Some(MACHINE));
    assert_eq!(
        worker["claude_code"]["executable"].as_str(),
        Some("/srv/tools/claude")
    );
    assert!(fx.layout.worker_unit().is_file());
    assert!(
        fx.layout
            .worker_current()
            .join("bin/canterlot-worker")
            .is_file()
    );
    assert!(fx.layout.hub_current().join("bin/canterlot-hub").is_file());
    assert!(fx.layout.web_parent().join("build/200.html").is_file());
    let caddy = std::fs::read_to_string(fx.layout.compose_dir().join("caddy/Caddyfile")).unwrap();
    assert!(caddy.contains("wss://192.0.2.10"));
    assert!(caddy.contains("tls internal"));

    let text = report.to_string();
    assert!(text.contains("https://192.0.2.10"));
    assert!(text.contains("/recover#test"));
    assert!(text.contains("passkeys"), "self-signed caveats: {text}");
    assert_eq!(
        report.add_machine,
        "sudo docker compose -f /etc/canterlot/compose/compose.yaml exec hub \
         /opt/canterlot/hub/current/bin/canterlot-hub machine join-code \
         --config /etc/canterlot/hub/hub.toml --name <machine name>",
        "{text}"
    );
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.result, Some(OpResult::Done));
    assert_eq!(rec.db_identity.unwrap().installation_id.to_string(), IDS[1]);

    let report = status(&fx.layout, &fx.runner).await.unwrap();
    assert_eq!(report.hub_version.as_deref(), Some(VERSION));
    assert_eq!(report.worker_version.as_deref(), Some(VERSION));
    assert!(report.running.is_none());
    assert!(report.to_string().contains(VERSION));
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["hub_version"], VERSION);
    server.abort();
}

/// Адрес, с которого нельзя скачать ничего: `--from-dir` не должен трогать сеть.
fn offline_source() -> ReleaseSource {
    ReleaseSource {
        api_base: "http://127.0.0.1:9/".parse().unwrap(),
        download_base: "http://127.0.0.1:9/".parse().unwrap(),
        repo: "Fenicu/canterlot".into(),
    }
}

#[tokio::test]
async fn install_from_dir_uses_no_network() {
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let fx = fixture();
    let mut args = args();
    args.from_dir = Some(release.path().to_path_buf());
    install(args, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap();
    assert!(fx.layout.hub_current().join("bin/canterlot-hub").is_file());
    assert!(fx.layout.web_parent().join("build/200.html").is_file());
    assert!(
        fx.layout
            .worker_current()
            .join("bin/canterlot-worker")
            .is_file()
    );
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.target.unwrap().as_str(), VERSION);
    assert_eq!(rec.result, Some(OpResult::Done));
    // Каталог выпуска принадлежит пользователю: установка его не удаляет.
    assert!(release.path().join("SHA256SUMS").is_file());
}

/// Установка цели 1.75.0 и новее пишет маркер публичных корней одной службе `hub`;
/// `hub-init` его не получает, иначе одноразовая инициализация искала бы чужие корни.
#[tokio::test]
async fn install_of_a_supported_target_marks_only_the_hub() {
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), "1.76.0");
    let fx = fixture_at("1.76.0");
    install_at(&fx, release.path(), false).await;

    let compose = std::fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    let marker = "      CANTERLOT_INSTALLER_TLS_ROOTS: \"public-v1\"\n";
    assert_eq!(compose.matches(marker).count(), 1, "{compose}");
    let hub = compose.find("  hub:\n").unwrap();
    let init = compose.find("  hub-init:\n").unwrap();
    assert!(compose[hub..init].contains(marker), "{compose}");
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.target.unwrap().as_str(), "1.76.0");
    assert_eq!(rec.result, Some(OpResult::Done));
}

/// Повторная установка на оставшийся хост (без `--purge`) принимает ровно свой
/// прежний compose и сохраняет маркер.
#[tokio::test]
async fn a_supported_reinstall_keeps_the_marker() {
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), "1.76.0");
    let fx = fixture_at("1.76.0");
    install_at(&fx, release.path(), true).await;
    install_at(&fx, release.path(), true).await;

    let compose = std::fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    let marker = "      CANTERLOT_INSTALLER_TLS_ROOTS: \"public-v1\"\n";
    assert_eq!(compose.matches(marker).count(), 1, "{compose}");
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.result, Some(OpResult::Done));
    assert_eq!(rec.target.unwrap().as_str(), "1.76.0");
}

/// Оставшийся от прежней установки изменённый compose не перезаписывается: установка
/// отказывает до запуска служб, файл оператора остаётся на месте.
#[tokio::test]
async fn a_reinstall_refuses_an_edited_compose_without_overwriting_it() {
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), "1.76.0");
    let fx = fixture_at("1.76.0");
    install_at(&fx, release.path(), true).await;
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let text = std::fs::read_to_string(&compose).unwrap();
    let edited = format!("{text}# operator edit\n");
    std::fs::write(&compose, &edited).unwrap();
    let before = fx.runner.calls().len();

    let mut args = args();
    args.from_dir = Some(release.path().to_path_buf());
    args.hub_only = true;
    let err = install(args, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("compose_trust_unverified"),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&compose).unwrap(), edited);
    let calls = fx.runner.calls();
    let late = &calls[before..];
    assert!(
        !late
            .iter()
            .any(|cmd| has(cmd, &["hub-init"]) || has(cmd, &["up", "-d"])),
        "{late:#?}"
    );
}

/// Без базы оставшийся файл ограждения — не «чистая» пара: изменённый или чужой файл
/// не перезаписывается повторной установкой.
#[tokio::test]
async fn a_reinstall_refuses_an_edited_fenced_file_when_the_base_is_missing() {
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), "1.76.0");
    let fx = fixture_at("1.76.0");
    install_at(&fx, release.path(), true).await;
    let dir = fx.layout.compose_dir();
    std::fs::remove_file(dir.join("compose.yaml")).unwrap();
    let fenced = dir.join("compose.fenced.yaml");
    let mut text = std::fs::read_to_string(&fenced).unwrap();
    text.push_str("# operator edit\n");
    std::fs::write(&fenced, &text).unwrap();
    let before = fx.runner.calls().len();

    let mut args = args();
    args.from_dir = Some(release.path().to_path_buf());
    args.hub_only = true;
    let err = install(args, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("compose_fenced_unverified"),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&fenced).unwrap(), text);
    assert!(
        !dir.join("compose.yaml").exists(),
        "the base is not recreated"
    );
    let calls = fx.runner.calls();
    let late = &calls[before..];
    assert!(
        !late
            .iter()
            .any(|cmd| has(cmd, &["hub-init"]) || has(cmd, &["up", "-d"])),
        "{late:#?}"
    );
}

/// Точный файл ограждения без базы терять нечего: установка принимает пару и пишет
/// базу заново.
#[tokio::test]
async fn a_reinstall_accepts_an_exact_fenced_leftover_without_base() {
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), "1.76.0");
    let fx = fixture_at("1.76.0");
    install_at(&fx, release.path(), true).await;
    let dir = fx.layout.compose_dir();
    std::fs::remove_file(dir.join("compose.yaml")).unwrap();
    let fenced = std::fs::read_to_string(dir.join("compose.fenced.yaml")).unwrap();

    install_at(&fx, release.path(), true).await;
    assert!(dir.join("compose.yaml").is_file());
    assert_eq!(
        std::fs::read_to_string(dir.join("compose.fenced.yaml")).unwrap(),
        fenced
    );
}

/// Неудавшаяся попытка, которая compose не писала, не скрывает настоящего автора файла:
/// повторная установка новой версии принимает прежний рендер, а не отказывает.
#[tokio::test]
async fn a_failed_attempt_without_a_compose_write_does_not_hide_the_previous_writer() {
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), "1.76.0");
    let fx = fixture_at("1.76.0");
    install_at(&fx, release.path(), true).await;
    let mut failed = OpRecord::new(OpKind::Update, Some(Version::parse("1.77.0").unwrap()));
    failed.previous = Some(Version::parse("1.76.0").unwrap());
    let mut failed = ops::begin(&fx.layout.ops_dir(), failed).unwrap();
    ops::finish(
        &fx.layout.ops_dir(),
        &mut failed,
        OpResult::FailedBeforeChange {
            reason: "synthetic".into(),
        },
    )
    .unwrap();

    let next = tempfile::tempdir().unwrap();
    release_dir(next.path(), "1.77.0");
    let mut args = args();
    args.from_dir = Some(next.path().to_path_buf());
    args.hub_only = true;
    let err = install(args, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap_err();
    assert!(
        !err.to_string().contains("compose_trust_unverified"),
        "the previous writer must be accepted: {err}"
    );
    assert!(err.to_string().contains("not_ready"), "{err}");
    let compose = std::fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    assert!(compose.contains("/releases/1.77.0:"), "{compose}");
}

/// Рендер неудавшейся цели тоже не доказательство: автор файла — предыдущая установка.
#[tokio::test]
async fn an_unrelated_render_from_a_failed_target_is_not_evidence() {
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), "1.76.0");
    let fx = fixture_at("1.76.0");
    install_at(&fx, release.path(), true).await;
    let mut failed = OpRecord::new(OpKind::Update, Some(Version::parse("1.77.0").unwrap()));
    failed.previous = Some(Version::parse("1.76.0").unwrap());
    let mut failed = ops::begin(&fx.layout.ops_dir(), failed).unwrap();
    ops::finish(
        &fx.layout.ops_dir(),
        &mut failed,
        OpResult::FailedBeforeChange {
            reason: "synthetic".into(),
        },
    )
    .unwrap();
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let compose = fx.layout.compose_dir().join("compose.yaml");
    std::fs::write(
        &compose,
        render::render_compose(&state, &Version::parse("1.77.0").unwrap()),
    )
    .unwrap();

    let mut args = args();
    args.from_dir = Some(release.path().to_path_buf());
    args.hub_only = true;
    let err = install(args, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("compose_trust_unverified"),
        "{err}"
    );
}

async fn install_at(fx: &Fixture, release: &Path, hub_only: bool) {
    let mut args = args();
    args.from_dir = Some(release.to_path_buf());
    args.hub_only = hub_only;
    install(args, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap();
}

#[tokio::test]
async fn install_from_dir_with_bad_checksum_is_refused() {
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let hub = release
        .path()
        .join(format!("canterlot-hub-{VERSION}-x86_64-linux-gnu.tar.gz"));
    std::fs::write(&hub, b"tampered").unwrap();
    let fx = fixture();
    let mut args = args();
    args.from_dir = Some(release.path().to_path_buf());
    match install(args, &fx.layout, &fx.runner, &offline_source(), &host()).await {
        Err(CtlError::ChecksumMismatch(name)) => {
            assert_eq!(name, hub.file_name().unwrap().to_str().unwrap());
        }
        other => panic!("expected checksum_mismatch, got {other:?}"),
    }
    assert!(!fx.layout.hub_current().exists());
}

#[tokio::test]
async fn install_refuses_bad_csp_before_creating_files() {
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let csp = release.path().join(format!("canterlot-csp-{VERSION}.txt"));
    let bad = b"default-src 'self'; connect-src 'self' wss://hub.example.internal\n".to_vec();
    std::fs::write(&csp, &bad).unwrap();
    // Контрольные суммы пересчитаны: отказ должен быть именно из-за CSP.
    let mut sums = String::new();
    for (name, body) in release_files(VERSION) {
        let body = if name.starts_with("canterlot-csp-") {
            bad.clone()
        } else {
            body
        };
        let _ = writeln!(sums, "{}  {name}", hex(&Sha256::digest(&body)));
    }
    std::fs::write(release.path().join("SHA256SUMS"), sums).unwrap();

    let fx = fixture();
    let mut args = args();
    args.from_dir = Some(release.path().to_path_buf());
    let err = install(args, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("csp_invalid"), "{err}");
    for path in [
        fx.layout.root.join("etc/canterlot"),
        fx.layout.root.join("var/lib/canterlot"),
        fx.layout.root.join("opt/canterlot"),
        fx.layout.ctl_link(),
    ] {
        assert!(
            !path.exists(),
            "created before the CSP check: {}",
            path.display()
        );
    }
}

/// Тождество воркера после `uninstall` без `--purge`: конфиг и токен есть,
/// а юнит уже удалён, поэтому `classify_worker` видит чистого воркера.
fn kept_identity(fx: &Fixture, id: &str) {
    let config = fx.home.join(".config/canterlot");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("worker.toml"),
        format!(
            "machine_id = \"{id}\"\nhub_url = \"https://localhost:7443\"\ninstallation_id = \"{}\"\nrestore_generation = \"{}\"\ndata_dir = \"{}\"\n",
            IDS[1],
            IDS[2],
            fx.layout.worker_data_dir().display()
        ),
    )
    .unwrap();
    std::fs::write(config.join("token"), "kept-token").unwrap();
}

fn answer_machine_credentials(fx: &Fixture, active: Arc<AtomicBool>) {
    fx.runner.respond(move |cmd| {
        if stdin(cmd).contains("machine_credentials") {
            return Some(Output::ok(format!(
                "{}\n",
                u8::from(active.load(Ordering::SeqCst))
            )));
        }
        None
    });
}

#[tokio::test]
async fn install_reuses_kept_machine_when_it_is_still_active() {
    let (src, server) = release_server().await;
    let fx = fixture();
    kept_identity(&fx, MACHINE);
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
    install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap();
    let calls = fx.runner.calls();
    assert!(
        !calls.iter().any(|c| has(c, &["machine", "add"])),
        "a second machine was issued: {calls:#?}"
    );
    let config = fx.home.join(".config/canterlot");
    let worker: toml::Table =
        toml::from_str(&std::fs::read_to_string(config.join("worker.toml")).unwrap()).unwrap();
    assert_eq!(worker["machine_id"].as_str(), Some(MACHINE));
    assert_eq!(
        std::fs::read_to_string(config.join("token")).unwrap(),
        "kept-token"
    );
    server.abort();
}

#[tokio::test]
async fn install_registers_a_new_machine_when_the_kept_one_is_revoked() {
    let (src, server) = release_server().await;
    let fx = fixture();
    kept_identity(&fx, MACHINE);
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(false)));
    install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap();
    let calls = fx.runner.calls();
    assert!(calls.iter().any(|c| has(c, &["machine", "add"])));
    assert_eq!(
        std::fs::read_to_string(fx.home.join(".config/canterlot/token")).unwrap(),
        "test-token-value"
    );
    server.abort();
}

/// Плохой архив проходит проверку сумм, но падает при распаковке после создания каталогов.
fn release_dir_with_bad_hub(dir: &Path, version: &str) {
    release_dir(dir, version);
    let mut sums = String::new();
    for (name, body) in release_files(version) {
        let body = if name.starts_with("canterlot-hub-") {
            b"not a gzip".to_vec()
        } else {
            body
        };
        let _ = writeln!(sums, "{}  {name}", hex(&Sha256::digest(&body)));
    }
    std::fs::write(dir.join("SHA256SUMS"), sums).unwrap();
    std::fs::write(
        dir.join(format!("canterlot-hub-{version}-x86_64-linux-gnu.tar.gz")),
        b"not a gzip",
    )
    .unwrap();
}

fn release_dir_with_bad_worker(dir: &Path, version: &str) {
    release_dir(dir, version);
    let mut sums = String::new();
    for (name, body) in release_files(version) {
        let body = if name.starts_with("canterlot-worker-") {
            b"not a gzip".to_vec()
        } else {
            body
        };
        let _ = writeln!(sums, "{}  {name}", hex(&Sha256::digest(&body)));
        if name.starts_with("canterlot-worker-") {
            std::fs::write(dir.join(&name), b"not a gzip").unwrap();
        }
    }
    std::fs::write(dir.join("SHA256SUMS"), sums).unwrap();
}

fn attach_ownership_ledger(fx: &Fixture, data_dir_required: bool) -> Arc<Mutex<Vec<PathBuf>>> {
    let owned = Arc::new(Mutex::new(Vec::new()));
    let ledger = owned.clone();
    let data_dir = fx.layout.worker_data_dir();
    let unit = fx.layout.worker_unit();
    fx.runner.respond(move |cmd| {
        if cmd.program == "chown" {
            if cmd.args.iter().any(|a| a == "-R" || a == "-hR") {
                return Some(Output::failed(
                    1,
                    "recursive chown refused by ownership ledger",
                ));
            }
            if let Some(pos) = cmd.args.iter().position(|a| a == "--")
                && cmd
                    .args
                    .get(1)
                    .is_some_and(|owner| owner.starts_with("worker"))
            {
                let mut list = ledger.lock().unwrap();
                for path in &cmd.args[pos + 1..] {
                    list.push(PathBuf::from(path));
                }
            }
            return Some(Output::ok(""));
        }
        if cmd.program == "systemctl"
            && cmd.as_user.as_deref() == Some("worker")
            && cmd.args.iter().any(|a| a == "enable" || a == "restart")
        {
            let owned = ledger.lock().unwrap();
            let unit_owned = owned.iter().any(|path| path == &unit);
            let data_owned = !data_dir_required || owned.iter().any(|path| path == &data_dir);
            if !unit_owned || !data_owned {
                return Some(Output::failed(1, "worker cannot access its store or unit"));
            }
            return Some(Output::ok(""));
        }
        None
    });
    owned
}

fn active_worker_state(fx: &Fixture, unit_contents: &str) {
    kept_identity(fx, MACHINE);
    let unit = fx.layout.worker_unit();
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    std::fs::write(&unit, unit_contents).unwrap();
    answer_machine_credentials(fx, Arc::new(AtomicBool::new(true)));
}

fn relative_created(fx: &Fixture) -> Vec<PathBuf> {
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let mut paths: Vec<_> = state
        .created_paths
        .iter()
        .map(|p| p.strip_prefix(&fx.layout.root).unwrap().to_path_buf())
        .collect();
    paths.sort();
    paths
}

#[tokio::test]
async fn failed_install_keeps_created_paths_for_a_retry() {
    let bad = tempfile::tempdir().unwrap();
    release_dir_with_bad_hub(bad.path(), VERSION);
    let good = tempfile::tempdir().unwrap();
    release_dir(good.path(), VERSION);
    let fx = fixture();
    let mut bad_args = args();
    bad_args.from_dir = Some(bad.path().to_path_buf());
    install(bad_args, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap_err();
    // Как на ВМ: прерванная попытка уже создала каталоги и УЦ и оставила запись операции.
    assert!(fx.layout.root.join("etc/canterlot").is_dir());
    assert!(fx.layout.root.join("var/lib/canterlot").is_dir());
    assert!(fx.layout.ca_dir().join("ca.crt").is_file());
    assert!(fx.layout.ca_dir().join("ca.key").is_file());
    let unfinished = ops::unfinished(&fx.layout.ops_dir())
        .unwrap()
        .expect("failed attempt must leave an unfinished install record");
    assert_eq!(unfinished.kind, OpKind::Install);
    assert!(unfinished.result.is_none());

    let mut retry_args = args();
    retry_args.from_dir = Some(good.path().to_path_buf());
    install(
        retry_args,
        &fx.layout,
        &fx.runner,
        &offline_source(),
        &host(),
    )
    .await
    .unwrap();
    let done = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(
        done.id, unfinished.id,
        "the rerun must resume the failed attempt's record"
    );
    assert_eq!(done.result, Some(OpResult::Done));
    let created = relative_created(&fx);
    for want in [
        "etc/canterlot",
        "usr/local/bin/canterlot",
        "var/lib/canterlot",
        "opt/canterlot",
    ] {
        assert!(
            created
                .iter()
                .any(|p| p == Path::new(want) || p.starts_with(want)),
            "{want} missing from {created:#?}"
        );
    }

    let clean = fixture();
    let mut clean_args = args();
    clean_args.from_dir = Some(good.path().to_path_buf());
    install(
        clean_args,
        &clean.layout,
        &clean.runner,
        &offline_source(),
        &host(),
    )
    .await
    .unwrap();
    assert_eq!(created, relative_created(&clean), "different created_paths");
}

#[tokio::test]
async fn purge_cleans_a_fresh_install_completely() {
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let fx = fixture();
    let mut args = args();
    args.from_dir = Some(release.path().to_path_buf());
    install(args, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap();
    let purge = UninstallArgs {
        purge: true,
        ..UninstallArgs::default()
    };
    let report = uninstall_hub(&purge, &fx.layout, &fx.runner, &host(), &mut |_| {
        Ok("workstation".to_owned())
    })
    .await
    .unwrap();
    assert!(report.succeeded(), "{report}");
    let text = report.to_string();
    assert!(
        !text.contains("`canterlot uninstall --purge` deletes it"),
        "{text}"
    );
    for path in [
        fx.layout.root.join("etc/canterlot"),
        fx.layout.root.join("var/lib/canterlot"),
        fx.layout.root.join("opt/canterlot"),
        fx.layout.ctl_link(),
    ] {
        assert!(!path.exists(), "still present: {}", path.display());
    }
}

fn retained(fx: &Fixture) {
    std::fs::create_dir_all(fx.layout.pg_data()).unwrap();
    std::fs::create_dir_all(fx.layout.manifest_dir()).unwrap();
    std::fs::write(
        fx.layout.manifest_dir().join("installation.toml"),
        format!(
            "installation_id = \"{}\"\nrestore_generation = \"{}\"\nrestore_in_progress = false\n",
            IDS[1], IDS[2]
        ),
    )
    .unwrap();
    let mut rec = OpRecord::new(OpKind::Install, None);
    rec.db_identity = Some(DbIdentity {
        system_identifier: "7300000000000000001".into(),
        database_oid: 16384,
        installation_id: IDS[1].parse().unwrap(),
        restore_generation: IDS[2].parse().unwrap(),
        owner_id: OWNER.parse().unwrap(),
    });
    let dir = fx.layout.ops_dir();
    let mut rec = ops::begin(&dir, rec).unwrap();
    ops::finish(&dir, &mut rec, OpResult::Done).unwrap();
}

#[tokio::test]
async fn install_never_inits_retained_db() {
    let (src, server) = release_server().await;
    let fx = fixture();
    retained(&fx);
    let args = InstallArgs {
        hub_only: true,
        ..args()
    };
    install(args.clone(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap();
    let calls = fx.runner.calls();
    assert!(!calls.iter().any(|c| has(c, &["hub-init"])), "{calls:#?}");
    assert!(!calls.iter().any(|c| stdin(c).contains("pg_tables")));
    assert!(calls.iter().any(|c| stdin(c).contains("pg_control_system")));
    assert!(!calls.iter().any(|c| has(c, &["machine", "add"])));

    // Другая база под тем же каталогом: установка останавливается до запуска хаба.
    let fx = fixture();
    retained(&fx);
    *fx.identity.lock().unwrap() = identity_line(&Uuid::nil().to_string());
    match install(args, &fx.layout, &fx.runner, &src, &host()).await {
        Err(CtlError::IdentityMismatch(fields)) => {
            assert!(fields.contains("installation_id"), "{fields}");
            assert!(!fields.contains(IDS[1]), "values leaked: {fields}");
        }
        other => panic!("expected identity_mismatch, got {other:?}"),
    }
    let calls = fx.runner.calls();
    assert!(!calls.iter().any(|c| has(c, &["hub-init"])));
    assert!(
        !calls
            .iter()
            .any(|c| c.args.ends_with(&["up".into(), "-d".into()]))
    );
    server.abort();
}

#[tokio::test]
async fn install_refuses_native_layout_with_adopt_hint() {
    let fx = fixture();
    let root = &fx.layout.root;
    std::fs::create_dir_all(root.join("etc/canterlot")).unwrap();
    std::fs::write(root.join("etc/canterlot/hub.toml"), b"").unwrap();
    std::fs::create_dir_all(root.join("opt/canterlot/current/bin")).unwrap();
    std::fs::write(root.join("opt/canterlot/current/bin/canterlot-hub"), b"").unwrap();
    let src = ReleaseSource::default();
    let err = install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap_err();
    assert!(matches!(err, CtlError::NativeInstallFound), "{err:?}");
    assert!(err.to_string().contains("canterlot adopt"), "{err}");
    assert!(fx.runner.calls().is_empty());
    assert!(!fx.layout.install_toml().exists());
}

fn secrets(layout: &Layout) -> Vec<(PathBuf, Vec<u8>)> {
    [
        layout.hub_etc().join("db.url"),
        layout.hub_etc().join("proxy.secret"),
        layout.hub_etc().join("tls/hub.key"),
        layout.hub_etc().join("tls/hub.crt"),
        layout.ca_dir().join("ca.key"),
        layout.ca_dir().join("ca.crt"),
        layout.compose_dir().join("postgres.secret"),
    ]
    .into_iter()
    .map(|path| {
        let body = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        (path, body)
    })
    .collect()
}

#[tokio::test]
async fn install_resumes_partial_without_new_secrets() {
    let (src, server) = release_server().await;
    let fx = fixture();
    fx.probe_ready.store(false, Ordering::SeqCst);
    let err = install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap_err();
    assert!(matches!(err, CtlError::NotReady(_)), "{err:?}");
    let before = secrets(&fx.layout);
    let unfinished = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(unfinished.kind, OpKind::Install);

    fx.probe_ready.store(true, Ordering::SeqCst);
    install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap();
    assert_eq!(secrets(&fx.layout), before);
    let calls = fx.runner.calls();
    assert_eq!(calls.iter().filter(|c| has(c, &["hub-init"])).count(), 1);
    let done = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(done.id, unfinished.id, "resume continues the same record");
    assert_eq!(done.result, Some(OpResult::Done));
    server.abort();
}

#[tokio::test]
async fn install_requires_worker_user_as_plain_root() {
    let fx = fixture();
    let args = InstallArgs {
        worker_user: None,
        ..args()
    };
    let err = install(
        args,
        &fx.layout,
        &fx.runner,
        &ReleaseSource::default(),
        &host(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CtlError::WorkerUserRequired), "{err:?}");
    assert!(err.to_string().contains("--worker-user"));
    assert!(fx.runner.calls().is_empty());
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn secrets_have_expected_modes() {
    let (src, server) = release_server().await;
    let fx = fixture();
    install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap();
    let l = &fx.layout;
    for (path, want) in [
        (l.hub_etc().join("db.url"), 0o640),
        (l.hub_etc().join("proxy.secret"), 0o640),
        (l.hub_etc().join("tls/hub.key"), 0o640),
        (l.hub_etc().join("hub.toml"), 0o640),
        (l.ca_dir().join("ca.key"), 0o600),
        (l.ca_dir(), 0o700),
        (l.compose_dir().join("postgres.secret"), 0o600),
        (l.install_toml(), 0o600),
        (l.backups(), 0o700),
        (l.ops_dir(), 0o700),
        (fx.home.join(".config/canterlot/token"), 0o600),
        (fx.home.join(".config/canterlot"), 0o700),
    ] {
        assert_eq!(mode(&path), want, "{}", path.display());
    }
    // Владелец секретов хаба — root:<gid хаба>; chown идёт через Runner.
    let chowned = fx.runner.calls().into_iter().any(|c| {
        c.program == "chown"
            && c.args.iter().any(|a| a == "0:980")
            && c.args.iter().any(|a| a.ends_with("proxy.secret"))
    });
    assert!(chowned);
    let db_url = std::fs::read_to_string(l.hub_etc().join("db.url")).unwrap();
    assert!(db_url.starts_with("postgres://canterlot:"));
    assert!(db_url.contains("@postgres:5432/canterlot"));
    server.abort();
}

fn private_worker_data_dir(home: &Path) -> PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    let layout = Layout::new(PathBuf::from("/"), Some(home.to_path_buf()));
    let dir = layout.worker_data_dir();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    dir
}

fn write_private_file(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

const INSTALL_WITNESS: &str = ".bound-reader-floor.toml";
const INSTALL_ROLLBACK: &str = ".bound-reader-rollback.toml";

#[tokio::test]
async fn install_refuses_pre_floor_host_switch_on_retained_floor() {
    let (src, server) = release_server().await;
    let fx = fixture();
    kept_identity(&fx, MACHINE);
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
    let data_dir = private_worker_data_dir(&fx.home);
    write_private_file(
        &data_dir.join("hub.toml"),
        format!(
            "restore_generation = {{ version = 2, uuid = \"{}\" }}\n",
            IDS[2]
        )
        .as_bytes(),
    );
    write_private_file(&data_dir.join(INSTALL_WITNESS), b"version = 2\n");
    let config_before =
        std::fs::read_to_string(fx.home.join(".config/canterlot/worker.toml")).unwrap();
    let token_before = std::fs::read_to_string(fx.home.join(".config/canterlot/token")).unwrap();
    let err = install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("worker_reader_floor_requires_floor_aware_target"),
        "{err}"
    );
    assert!(!fx.layout.worker_current().exists());
    assert!(!fx.layout.worker_unit().exists());
    assert_eq!(
        std::fs::read_to_string(fx.home.join(".config/canterlot/worker.toml")).unwrap(),
        config_before
    );
    assert_eq!(
        std::fs::read_to_string(fx.home.join(".config/canterlot/token")).unwrap(),
        token_before
    );
    assert!(!data_dir.join(INSTALL_ROLLBACK).exists());
    let calls = fx.runner.calls();
    assert!(!calls.iter().any(|c| {
        c.as_user.as_deref() == Some("worker")
            && c.program == "systemctl"
            && c.args.iter().any(|a| a == "enable" || a == "restart")
    }));
    server.abort();
}

#[tokio::test]
async fn install_retained_plain_worker_leg_succeeds() {
    let (src, server) = release_server().await;
    let fx = fixture();
    kept_identity(&fx, MACHINE);
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
    let data_dir = private_worker_data_dir(&fx.home);
    write_private_file(
        &data_dir.join("hub.toml"),
        format!("restore_generation = \"{}\"\n", IDS[2]).as_bytes(),
    );
    install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_link(fx.layout.worker_current()).unwrap(),
        Path::new("releases").join(VERSION)
    );
    assert!(fx.layout.worker_unit().is_file());
    assert!(!data_dir.join(INSTALL_ROLLBACK).exists());
    assert_eq!(
        std::fs::read_to_string(data_dir.join("hub.toml")).unwrap(),
        format!("restore_generation = \"{}\"\n", IDS[2])
    );
    server.abort();
}

#[tokio::test]
async fn install_post_rename_sync_failure_keeps_marker_without_enabling_worker() {
    let (src, server) = release_server().await;
    let fx = fixture();
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
    canterlot_ctl::fsx::fail_next_symlink_parent_sync();
    let err = install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("install_current_link_sync_failed"),
        "{err}"
    );
    assert_eq!(
        std::fs::read_link(fx.layout.worker_current()).unwrap(),
        Path::new("releases").join(VERSION)
    );
    assert!(!fx.layout.worker_unit().exists());
    assert!(!fx.runner.calls().iter().any(|c| {
        c.as_user.as_deref() == Some("worker")
            && c.program == "systemctl"
            && c.args.iter().any(|a| a == "enable" || a == "restart")
    }));
    let unfinished = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(unfinished.kind, OpKind::Install);
    assert_eq!(unfinished.result, None);
    let marker = fx.layout.worker_data_dir().join(INSTALL_ROLLBACK);
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap(),
        format!("version = 1\noperation = \"{}\"\n", unfinished.id)
    );
    server.abort();
}

#[tokio::test]
async fn install_refuses_retained_data_dir_outside_worker_home_as_root() {
    let (src, server) = release_server().await;
    let fx = fixture();
    let outside = tempfile::tempdir().unwrap();
    let outside_data = outside.path().join("custom-worker-data");
    let config = fx.home.join(".config/canterlot");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("worker.toml"),
        format!(
            "machine_id = \"{MACHINE}\"\nhub_url = \"https://localhost:7443\"\ninstallation_id = \"{}\"\nrestore_generation = \"{}\"\ndata_dir = {:?}\n",
            IDS[1],
            IDS[2],
            outside_data.display().to_string()
        ),
    )
    .unwrap();
    std::fs::write(config.join("token"), "kept-token").unwrap();
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
    let err = install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("outside the worker home")
            || err
                .to_string()
                .contains("unsafe path components under the worker home"),
        "{err}"
    );
    assert!(!outside_data.exists());
    assert!(!fx.layout.worker_current().exists());
    assert!(!fx.layout.worker_unit().exists());
    assert_eq!(
        std::fs::read_to_string(config.join("token")).unwrap(),
        "kept-token"
    );
    server.abort();
}

fn install_marker_bytes(operation: &str) -> Vec<u8> {
    format!("version = 1\noperation = \"{operation}\"\n").into_bytes()
}

#[tokio::test]
async fn install_floor_aware_forward_preserves_unproven_marker_and_refuses_success() {
    let floor = "1.76.0";
    let fx = fixture_at(floor);
    kept_identity(&fx, MACHINE);
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
    let data_dir = private_worker_data_dir(&fx.home);
    let marker = install_marker_bytes("00000000-0000-7000-8000-000000000098");
    write_private_file(&data_dir.join(INSTALL_ROLLBACK), &marker);
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), floor);
    let mut args = args();
    args.from_dir = Some(release.path().to_path_buf());
    let err = install(args, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("install_marker_unresolved"),
        "{err}"
    );
    assert_eq!(
        std::fs::read(data_dir.join(INSTALL_ROLLBACK)).unwrap(),
        marker
    );
    assert_eq!(
        std::fs::read_to_string(fx.home.join(".config/canterlot/token")).unwrap(),
        "kept-token"
    );
    assert_eq!(
        std::fs::read_link(fx.layout.worker_current()).unwrap(),
        Path::new("releases").join(floor)
    );
    let unfinished = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(unfinished.result, None);
}

#[tokio::test]
async fn install_floor_aware_forward_clears_settled_stale_marker() {
    let floor = "1.76.0";
    let fx = fixture_at(floor);
    kept_identity(&fx, MACHINE);
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
    let data_dir = private_worker_data_dir(&fx.home);
    let wl = Layout::new(fx.layout.root.clone(), Some(fx.home.clone()));
    let mut stale = OpRecord::new(OpKind::Update, Some(Version::parse(floor).unwrap()));
    let stale_id = stale.id.0.clone();
    ops::begin(&wl.worker_ops_dir(), stale.clone()).unwrap();
    ops::finish(
        &wl.worker_ops_dir(),
        &mut stale,
        OpResult::FailedBeforeChange {
            reason: "old settled update".into(),
        },
    )
    .unwrap();
    write_private_file(
        &data_dir.join(INSTALL_ROLLBACK),
        &install_marker_bytes(&stale_id),
    );
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), floor);
    let mut args = args();
    args.from_dir = Some(release.path().to_path_buf());
    install(args, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap();
    assert!(!data_dir.join(INSTALL_ROLLBACK).exists());
    assert_eq!(
        std::fs::read_link(fx.layout.worker_current()).unwrap(),
        Path::new("releases").join(floor)
    );
    let done = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(done.result, Some(OpResult::Done));
}

#[tokio::test]
async fn install_post_rename_sync_failure_retry_restores_created_store_ownership() {
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), VERSION);
    let fx = fixture();
    let owned = attach_ownership_ledger(&fx, true);
    canterlot_ctl::fsx::fail_next_symlink_parent_sync();
    let mut first = args();
    first.from_dir = Some(release.path().to_path_buf());
    let err = install(first, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("install_current_link_sync_failed"),
        "{err}"
    );
    let unfinished = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(unfinished.result, None);
    let data_dir = fx.layout.worker_data_dir();
    assert!(data_dir.is_dir());
    assert!(
        !owned.lock().unwrap().iter().any(|path| path == &data_dir),
        "ownership restored before the injected failure point"
    );
    assert!(!fx.runner.calls().iter().any(|c| {
        c.program == "systemctl"
            && c.as_user.as_deref() == Some("worker")
            && c.args.iter().any(|a| a == "enable" || a == "restart")
    }));
    assert_eq!(
        std::fs::read_to_string(data_dir.join(INSTALL_ROLLBACK)).unwrap(),
        format!("version = 1\noperation = \"{}\"\n", unfinished.id)
    );

    let mut retry = args();
    retry.from_dir = Some(release.path().to_path_buf());
    install(retry, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap();
    let done = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(done.id, unfinished.id);
    assert_eq!(done.result, Some(OpResult::Done));
    let owned = owned.lock().unwrap().clone();
    assert!(owned.iter().any(|path| path == &data_dir), "{owned:#?}");
    assert!(
        owned
            .iter()
            .any(|path| path == &fx.home.join(".local/state")),
        "{owned:#?}"
    );
    assert!(
        owned.iter().any(|path| path == &fx.layout.worker_unit()),
        "{owned:#?}"
    );
    assert!(!data_dir.join(INSTALL_ROLLBACK).exists());
    assert!(
        fx.layout
            .worker_current()
            .join("bin/canterlot-worker")
            .is_file()
    );
}

#[tokio::test]
async fn install_extract_failure_before_chown_retry_restores_created_store_ownership() {
    let bad = tempfile::tempdir().unwrap();
    release_dir_with_bad_worker(bad.path(), VERSION);
    let good = tempfile::tempdir().unwrap();
    release_dir(good.path(), VERSION);
    let fx = fixture();
    let owned = attach_ownership_ledger(&fx, true);
    let mut first = args();
    first.from_dir = Some(bad.path().to_path_buf());
    let err = install(first, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(
        !text.contains("install_current_link_sync_failed"),
        "expected extraction failure, got {text}"
    );
    assert!(!fx.layout.worker_current().exists());
    let unfinished = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    let data_dir = fx.layout.worker_data_dir();
    assert!(data_dir.is_dir());
    assert_eq!(
        std::fs::read_to_string(data_dir.join(INSTALL_ROLLBACK)).unwrap(),
        format!("version = 1\noperation = \"{}\"\n", unfinished.id)
    );
    assert!(
        !owned.lock().unwrap().iter().any(|path| path == &data_dir),
        "ownership restored before the injected extraction failure"
    );
    assert!(!fx.runner.calls().iter().any(|c| {
        c.program == "systemctl"
            && c.as_user.as_deref() == Some("worker")
            && c.args.iter().any(|a| a == "enable" || a == "restart")
    }));

    let mut retry = args();
    retry.from_dir = Some(good.path().to_path_buf());
    install(retry, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap();
    let done = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(done.id, unfinished.id);
    assert_eq!(done.result, Some(OpResult::Done));
    let owned = owned.lock().unwrap().clone();
    assert!(owned.iter().any(|path| path == &data_dir), "{owned:#?}");
    assert!(!data_dir.join(INSTALL_ROLLBACK).exists());
}

#[tokio::test]
async fn install_retained_plain_worker_chown_is_exact_not_recursive() {
    let (src, server) = release_server().await;
    let fx = fixture();
    kept_identity(&fx, MACHINE);
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
    let data_dir = private_worker_data_dir(&fx.home);
    write_private_file(
        &data_dir.join("hub.toml"),
        format!("restore_generation = \"{}\"\n", IDS[2]).as_bytes(),
    );
    install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap();
    let hub_file = data_dir.join("hub.toml");
    for call in fx.runner.calls() {
        if call.program == "chown" {
            assert!(
                !call.args.iter().any(|a| a == "-R" || a == "-hR"),
                "recursive chown: {call:?}"
            );
            assert!(
                !call.args.iter().any(|arg| Path::new(arg) == hub_file),
                "retained data was chowned: {call:?}"
            );
            assert!(
                !call.args.iter().any(|arg| Path::new(arg) == data_dir),
                "retained data directory was chowned: {call:?}"
            );
        }
    }
    server.abort();
}

#[tokio::test]
async fn install_rejects_live_worker_version_mismatch_and_preserves_marker() {
    let (src, server) = release_server().await;
    let fx = fixture();
    active_worker_state(&fx, &render::render_worker_unit());
    *fx.status_version.lock().unwrap() = Some("1.75.1".into());
    let unit_before = std::fs::read(fx.layout.worker_unit()).unwrap();
    let err = install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not_ready"), "{err}");
    let calls = fx.runner.calls();
    assert!(calls.iter().any(|c| stdin(c).contains("availability")));
    let status_call = calls
        .iter()
        .find(|c| c.args.first().map(String::as_str) == Some("status"))
        .expect("local worker status was queried");
    assert_eq!(status_call.as_user.as_deref(), Some("worker"));
    assert!(
        calls.iter().any(|c| {
            c.program == "systemctl"
                && c.as_user.as_deref() == Some("worker")
                && c.args.iter().any(|a| a == "enable" || a == "restart")
        }),
        "{calls:#?}"
    );
    let unfinished = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    let marker = fx.layout.worker_data_dir().join(INSTALL_ROLLBACK);
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap(),
        format!("version = 1\noperation = \"{}\"\n", unfinished.id)
    );
    assert_eq!(
        std::fs::read_link(fx.layout.worker_current()).unwrap(),
        Path::new("releases").join(VERSION)
    );
    assert_eq!(
        std::fs::read(fx.layout.worker_unit()).unwrap(),
        unit_before,
        "the unit already existed and is rewritten with the same content"
    );
    let done = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(done.result, None, "mismatch must not be reported Done");

    // Matching live version on retry verifies both SQL and local connected
    // version before removing the marker and reporting Done.
    *fx.status_version.lock().unwrap() = None;
    install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap();
    let done = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(done.id, unfinished.id);
    assert_eq!(done.result, Some(OpResult::Done));
    assert!(!marker.exists());
    server.abort();
}

#[tokio::test]
async fn install_refuses_unfinished_worker_operation_before_switching() {
    let (src, server) = release_server().await;
    let fx = fixture();
    active_worker_state(&fx, "old-unit");
    let wl = Layout::new(fx.layout.root.clone(), Some(fx.home.clone()));
    let stalled = OpRecord::new(OpKind::Update, Some(Version::parse("1.75.1").unwrap()));
    let stalled = ops::begin(&wl.worker_ops_dir(), stalled).unwrap();
    let err = install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap_err();
    assert!(matches!(err, CtlError::Unfinished(_)), "{err:?}");
    assert!(!fx.layout.worker_current().exists());
    assert_eq!(
        std::fs::read(fx.layout.worker_unit()).unwrap(),
        b"old-unit".to_vec()
    );
    assert!(!fx.runner.calls().iter().any(|c| {
        c.program == "systemctl"
            && c.as_user.as_deref() == Some("worker")
            && c.args.iter().any(|a| a == "enable" || a == "restart")
    }));
    let still = ops::unfinished(&wl.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(still.id, stalled.id);
    assert_eq!(still.result, None);
    assert!(!wl.worker_data_dir().join(INSTALL_ROLLBACK).exists());
    server.abort();
}

#[tokio::test]
async fn install_refuses_pre_floor_retained_floor_early_and_continues_forward() {
    let (src, server) = release_server().await;
    let fx = fixture();
    kept_identity(&fx, MACHINE);
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
    let data_dir = private_worker_data_dir(&fx.home);
    write_private_file(
        &data_dir.join("hub.toml"),
        format!(
            "restore_generation = {{ version = 2, uuid = \"{}\" }}\n",
            IDS[2]
        )
        .as_bytes(),
    );
    write_private_file(&data_dir.join(INSTALL_WITNESS), b"version = 2\n");
    let hub_before = std::fs::read(data_dir.join("hub.toml")).unwrap();
    let witness_before = std::fs::read(data_dir.join(INSTALL_WITNESS)).unwrap();
    let config_before =
        std::fs::read_to_string(fx.home.join(".config/canterlot/worker.toml")).unwrap();
    let token_before = std::fs::read_to_string(fx.home.join(".config/canterlot/token")).unwrap();

    let err = install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("worker_reader_floor_requires_floor_aware_target"),
        "{err}"
    );
    let refused = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(refused.target.as_ref().map(Version::as_str), Some(VERSION));
    assert!(matches!(
        refused.result,
        Some(OpResult::FailedBeforeChange { .. })
    ));
    assert!(ops::unfinished(&fx.layout.ops_dir()).unwrap().is_none());
    assert!(!fx.layout.install_toml().exists());
    assert!(!fx.layout.compose_dir().join("compose.yaml").exists());
    assert!(!fx.layout.hub_current().exists());
    let refused_bytes =
        std::fs::read(fx.layout.ops_dir().join(format!("{}.json", refused.id))).unwrap();
    let calls = fx.runner.calls();
    assert!(!calls.iter().any(|c| {
        has(c, &["hub-init"])
            || has(c, &["up", "-d"])
            || (c.program == "systemctl"
                && c.as_user.as_deref() == Some("worker")
                && c.args.iter().any(|a| a == "enable" || a == "restart"))
    }));

    let release = tempfile::tempdir().unwrap();
    let floor = "1.76.0";
    release_dir(release.path(), floor);
    *fx.probe_version.lock().unwrap() = floor.to_owned();
    let mut forward = args();
    forward.from_dir = Some(release.path().to_path_buf());
    install(forward, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap();
    let done = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_ne!(done.id, refused.id);
    assert_eq!(done.target.as_ref().map(Version::as_str), Some(floor));
    assert_eq!(done.result, Some(OpResult::Done));
    assert_eq!(
        std::fs::read(fx.layout.ops_dir().join(format!("{}.json", refused.id))).unwrap(),
        refused_bytes,
        "the refused system record was moved or rewritten"
    );
    assert_eq!(
        std::fs::read_link(fx.layout.worker_current()).unwrap(),
        Path::new("releases").join(floor)
    );
    assert_eq!(
        std::fs::read(data_dir.join("hub.toml")).unwrap(),
        hub_before
    );
    assert_eq!(
        std::fs::read(data_dir.join(INSTALL_WITNESS)).unwrap(),
        witness_before
    );
    assert_eq!(
        std::fs::read_to_string(fx.home.join(".config/canterlot/worker.toml")).unwrap(),
        config_before
    );
    assert_eq!(
        std::fs::read_to_string(fx.home.join(".config/canterlot/token")).unwrap(),
        token_before
    );
    assert!(!data_dir.join(INSTALL_ROLLBACK).exists());
    server.abort();
}

#[tokio::test]
async fn install_blocks_while_real_worker_operation_guard_is_held() {
    let (src, server) = release_server().await;
    let fx = fixture();
    active_worker_state(&fx, "old-unit");
    let wl = Layout::new(fx.layout.root.clone(), Some(fx.home.clone()));
    let ops_dir = wl.worker_ops_dir();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = ops::lock_operation(&ops_dir).expect("worker operation guard");
        locked_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    locked_rx.recv().unwrap();
    let err = install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap_err();
    assert!(
        matches!(err, CtlError::Busy(_) | CtlError::Unfinished(_)),
        "{err:?}"
    );
    assert!(!fx.layout.worker_current().exists());
    assert_eq!(
        std::fs::read(fx.layout.worker_unit()).unwrap(),
        b"old-unit".to_vec()
    );
    assert!(!fx.runner.calls().iter().any(|c| {
        c.program == "systemctl"
            && c.as_user.as_deref() == Some("worker")
            && c.args.iter().any(|a| a == "enable" || a == "restart")
    }));
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    server.abort();
}

#[tokio::test]
async fn install_late_floor_refusal_records_needs_owner_with_worker_record_location() {
    let (src, server) = release_server().await;
    let fx = fixture();
    kept_identity(&fx, MACHINE);
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
    let data_dir = private_worker_data_dir(&fx.home);
    write_private_file(
        &data_dir.join("hub.toml"),
        format!("restore_generation = \"{}\"\n", IDS[2]).as_bytes(),
    );
    let hub_bytes = format!(
        "restore_generation = {{ version = 2, uuid = \"{}\" }}\n",
        IDS[2]
    )
    .into_bytes();
    let witness = b"version = 2\n".to_vec();
    let path = data_dir.clone();
    let hub_bytes_hook = hub_bytes.clone();
    let witness_hook = witness.clone();
    canterlot_ctl::worker_floor::set_before_data_dir_lock_hook(move || {
        write_private_file(&path.join("hub.toml"), &hub_bytes_hook);
        write_private_file(&path.join(INSTALL_WITNESS), &witness_hook);
    });
    let config_before =
        std::fs::read_to_string(fx.home.join(".config/canterlot/worker.toml")).unwrap();
    let token_before = std::fs::read_to_string(fx.home.join(".config/canterlot/token")).unwrap();
    let err = install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("worker_reader_floor_requires_floor_aware_target"),
        "{err}"
    );
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    match &rec.result {
        Some(OpResult::NeedsOwner { steps }) => {
            let text = steps.join("\n");
            assert!(text.contains("worker_reader_floor"), "{text}");
            assert!(
                text.contains(&fx.layout.worker_data_dir().display().to_string())
                    || text.contains("canterlot-ctl/ops"),
                "worker record location missing: {text}"
            );
            assert!(
                text.contains("canterlot install --version 1.76.0"),
                "{text}"
            );
            assert!(!text.contains("left unchanged"), "{text}");
        }
        other => panic!("expected NeedsOwner, got {other:?}"),
    }
    assert!(ops::unfinished(&fx.layout.ops_dir()).unwrap().is_none());
    assert!(!fx.layout.worker_current().exists());
    assert!(!fx.layout.worker_unit().exists());
    assert!(!data_dir.join(INSTALL_ROLLBACK).exists());
    assert_eq!(std::fs::read(data_dir.join("hub.toml")).unwrap(), hub_bytes);
    assert_eq!(
        std::fs::read(data_dir.join(INSTALL_WITNESS)).unwrap(),
        witness
    );
    let refused_id = rec.id.clone();
    let refused_bytes =
        std::fs::read(fx.layout.ops_dir().join(format!("{}.json", refused_id))).unwrap();

    let release = tempfile::tempdir().unwrap();
    let floor = "1.76.0";
    release_dir(release.path(), floor);
    *fx.probe_version.lock().unwrap() = floor.to_owned();
    let mut forward = args();
    forward.from_dir = Some(release.path().to_path_buf());
    install(forward, &fx.layout, &fx.runner, &offline_source(), &host())
        .await
        .unwrap();
    let done = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_ne!(done.id, refused_id);
    assert_eq!(done.target.as_ref().map(Version::as_str), Some(floor));
    assert_eq!(done.result, Some(OpResult::Done));
    assert_eq!(
        std::fs::read(fx.layout.ops_dir().join(format!("{}.json", refused_id))).unwrap(),
        refused_bytes,
        "the refusal record changed during the forward install"
    );
    assert_eq!(
        std::fs::read_link(fx.layout.worker_current()).unwrap(),
        Path::new("releases").join(floor)
    );
    assert_eq!(std::fs::read(data_dir.join("hub.toml")).unwrap(), hub_bytes);
    assert_eq!(
        std::fs::read(data_dir.join(INSTALL_WITNESS)).unwrap(),
        witness
    );
    assert_eq!(
        std::fs::read_to_string(fx.home.join(".config/canterlot/worker.toml")).unwrap(),
        config_before
    );
    assert_eq!(
        std::fs::read_to_string(fx.home.join(".config/canterlot/token")).unwrap(),
        token_before
    );
    assert!(!data_dir.join(INSTALL_ROLLBACK).exists());
    server.abort();
}

#[tokio::test]
async fn install_retry_after_mutating_partial_and_promoted_floor_uses_late_recovery() {
    let (src, server) = release_server().await;
    let fx = fixture();
    active_worker_state(&fx, "old-unit");
    let wl = Layout::new(fx.layout.root.clone(), Some(fx.home.clone()));
    let stalled = OpRecord::new(OpKind::Update, Some(Version::parse("1.75.1").unwrap()));
    let stalled = ops::begin(&wl.worker_ops_dir(), stalled).unwrap();
    let err = install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap_err();
    assert!(matches!(err, CtlError::Unfinished(_)), "{err:?}");
    let partial = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(partial.kind, OpKind::Install);
    assert!(partial.history.iter().any(|(_, phase)| phase == "stack"));
    assert!(partial.history.iter().any(|(_, phase)| phase == "worker"));
    assert!(!fx.layout.worker_current().exists());
    assert_eq!(
        std::fs::read(fx.layout.worker_unit()).unwrap(),
        b"old-unit".to_vec()
    );
    assert!(!fx.layout.worker_data_dir().join(INSTALL_ROLLBACK).exists());

    let data_dir = private_worker_data_dir(&fx.home);
    write_private_file(
        &data_dir.join("hub.toml"),
        format!(
            "restore_generation = {{ version = 2, uuid = \"{}\" }}\n",
            IDS[2]
        )
        .as_bytes(),
    );
    write_private_file(&data_dir.join(INSTALL_WITNESS), b"version = 2\n");
    let err = install(args(), &fx.layout, &fx.runner, &src, &host())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("worker_reader_floor_requires_floor_aware_target"),
        "{err}"
    );
    let after = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(after.id, partial.id);
    match &after.result {
        Some(OpResult::NeedsOwner { steps }) => {
            let text = steps.join("\n");
            assert!(!text.contains("left unchanged"), "{text}");
            assert!(text.contains("stack"), "{text}");
            assert!(text.contains("worker"), "{text}");
            assert!(
                text.contains("canterlot install --version 1.76.0"),
                "{text}"
            );
        }
        other => panic!("expected NeedsOwner, got {other:?}"),
    }
    assert!(ops::unfinished(&fx.layout.ops_dir()).unwrap().is_none());
    assert!(!fx.layout.worker_current().exists());
    assert_eq!(
        std::fs::read(fx.layout.worker_unit()).unwrap(),
        b"old-unit".to_vec()
    );
    assert!(!data_dir.join(INSTALL_ROLLBACK).exists());
    let still = ops::unfinished(&wl.worker_ops_dir()).unwrap().unwrap();
    assert_eq!(still.id, stalled.id);
    assert_eq!(still.result, None);
    server.abort();
}

const INSTALL_PRE_V3_TARGET: &str = "1.77.1";

fn install_v3_release() -> &'static str {
    ["1.78.0", "1.78.1", "1.78.2", "1.78.3"]
        .into_iter()
        .find(|candidate| *candidate != env!("CARGO_PKG_VERSION"))
        .expect("distinct v3 release")
}

fn install_v3_hub_bytes() -> Vec<u8> {
    format!(
        "restore_generation = {{ version = 3, uuid = \"{}\" }}\n",
        IDS[2]
    )
    .into_bytes()
}

type InstallV3FloorVariant = (&'static str, Vec<u8>, Option<Vec<u8>>);
type InstallFloorCase = (&'static str, Option<Vec<u8>>, Option<Vec<u8>>);

fn install_v3_floor_variants() -> Vec<InstallV3FloorVariant> {
    vec![
        ("primary alone", install_v3_hub_bytes(), None),
        (
            "with v3 witness",
            install_v3_hub_bytes(),
            Some(b"version = 3\n".to_vec()),
        ),
        (
            "interrupted v2 witness",
            install_v3_hub_bytes(),
            Some(b"version = 2\n".to_vec()),
        ),
    ]
}

fn write_install_floor_files(data_dir: &Path, hub: Option<&[u8]>, witness: Option<&[u8]>) {
    if let Some(bytes) = hub {
        write_private_file(&data_dir.join("hub.toml"), bytes);
    }
    if let Some(bytes) = witness {
        write_private_file(&data_dir.join(INSTALL_WITNESS), bytes);
    }
}

fn read_install_worker_config(fx: &Fixture, what: &str) -> String {
    match std::fs::read_to_string(fx.home.join(".config/canterlot/worker.toml")) {
        Ok(text) => text,
        Err(_) => panic!("{what}: worker configuration unavailable"),
    }
}

fn read_install_worker_token(fx: &Fixture, what: &str) -> String {
    match std::fs::read_to_string(fx.home.join(".config/canterlot/token")) {
        Ok(text) => text,
        Err(_) => panic!("{what}: worker token unavailable"),
    }
}

fn expect_install_ok(outcome: Result<canterlot_ctl::install::InstallReport, CtlError>, what: &str) {
    match outcome {
        Ok(_) => {}
        Err(_) => panic!("{what}: install unexpectedly failed"),
    }
}

fn expect_install_err(
    outcome: Result<canterlot_ctl::install::InstallReport, CtlError>,
    what: &str,
) -> CtlError {
    match outcome {
        Ok(_) => panic!("{what}: install unexpectedly succeeded"),
        Err(err) => err,
    }
}

fn assert_install_current_link(fx: &Fixture, expected: &str, what: &str) {
    let expected = Path::new("releases").join(expected);
    assert!(
        std::fs::read_link(fx.layout.worker_current()).is_ok_and(|got| got == expected),
        "{what}: worker current link changed"
    );
}

fn assert_install_floor_unchanged(
    data_dir: &Path,
    hub: &Option<Vec<u8>>,
    witness: &Option<Vec<u8>>,
    what: &str,
) {
    assert!(
        std::fs::read(data_dir.join("hub.toml")).ok() == *hub,
        "{what}: hub metadata changed"
    );
    assert!(
        std::fs::read(data_dir.join(INSTALL_WITNESS)).ok() == *witness,
        "{what}: floor witness changed"
    );
}

fn assert_install_worker_files_unchanged(
    fx: &Fixture,
    config_before: &str,
    token_before: &str,
    what: &str,
) {
    let config = std::fs::read_to_string(fx.home.join(".config/canterlot/worker.toml")).ok();
    assert!(
        config.as_deref() == Some(config_before),
        "{what}: worker configuration changed"
    );
    let token = std::fs::read_to_string(fx.home.join(".config/canterlot/token")).ok();
    assert!(
        token.as_deref() == Some(token_before),
        "{what}: worker token changed"
    );
}

fn assert_no_worker_service_changes(fx: &Fixture, what: &str) {
    let calls = fx.runner.calls();
    assert!(
        !calls.iter().any(|c| {
            c.as_user.as_deref() == Some("worker")
                && c.program == "systemctl"
                && c.args.iter().any(|a| a == "enable" || a == "restart")
        }),
        "{what}: unexpected worker service change"
    );
}

#[tokio::test]
async fn install_v2_floor_allows_pre_v3_target() {
    let target = INSTALL_PRE_V3_TARGET;
    let fx = fixture_at(target);
    kept_identity(&fx, MACHINE);
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
    let data_dir = private_worker_data_dir(&fx.home);
    write_private_file(
        &data_dir.join("hub.toml"),
        format!(
            "restore_generation = {{ version = 2, uuid = \"{}\" }}\n",
            IDS[2]
        )
        .as_bytes(),
    );
    write_private_file(&data_dir.join(INSTALL_WITNESS), b"version = 2\n");
    let hub_before = std::fs::read(data_dir.join("hub.toml")).ok();
    let witness_before = std::fs::read(data_dir.join(INSTALL_WITNESS)).ok();
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), target);
    let mut a = args();
    a.from_dir = Some(release.path().to_path_buf());
    expect_install_ok(
        install(a, &fx.layout, &fx.runner, &offline_source(), &host()).await,
        "v2 pre-v3 install",
    );
    assert_install_current_link(&fx, target, "v2 pre-v3 install");
    assert!(
        fx.layout.worker_unit().is_file(),
        "v2 pre-v3 install: unit missing"
    );
    assert_install_floor_unchanged(&data_dir, &hub_before, &witness_before, "v2 pre-v3 install");
    assert!(
        !data_dir.join(INSTALL_ROLLBACK).exists(),
        "v2 pre-v3 install: rollback marker left"
    );
}

#[tokio::test]
async fn install_v3_floor_allows_v3_target_and_preserves_primary_and_witness() {
    let target = install_v3_release();
    for (name, hub, witness) in install_v3_floor_variants() {
        let fx = fixture_at(target);
        kept_identity(&fx, MACHINE);
        answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
        let data_dir = private_worker_data_dir(&fx.home);
        write_install_floor_files(&data_dir, Some(&hub), witness.as_deref());
        let hub_before = std::fs::read(data_dir.join("hub.toml")).ok();
        let witness_before = std::fs::read(data_dir.join(INSTALL_WITNESS)).ok();
        let config_before = read_install_worker_config(&fx, name);
        let token_before = read_install_worker_token(&fx, name);
        let release = tempfile::tempdir().unwrap();
        release_dir(release.path(), target);
        let mut a = args();
        a.from_dir = Some(release.path().to_path_buf());
        expect_install_ok(
            install(a, &fx.layout, &fx.runner, &offline_source(), &host()).await,
            name,
        );
        assert_install_current_link(&fx, target, name);
        assert!(fx.layout.worker_unit().is_file(), "{name}: unit missing");
        assert_install_floor_unchanged(&data_dir, &hub_before, &witness_before, name);
        assert!(
            !data_dir.join(INSTALL_ROLLBACK).exists(),
            "{name}: rollback marker left"
        );
        assert_install_worker_files_unchanged(&fx, &config_before, &token_before, name);
    }
}

#[tokio::test]
async fn install_refuses_pre_v3_target_on_v3_floor_variants() {
    let target = INSTALL_PRE_V3_TARGET;
    for (name, hub, witness) in install_v3_floor_variants() {
        let fx = fixture_at(target);
        kept_identity(&fx, MACHINE);
        answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
        let data_dir = private_worker_data_dir(&fx.home);
        write_install_floor_files(&data_dir, Some(&hub), witness.as_deref());
        let hub_before = std::fs::read(data_dir.join("hub.toml")).ok();
        let witness_before = std::fs::read(data_dir.join(INSTALL_WITNESS)).ok();
        let config_before = read_install_worker_config(&fx, name);
        let token_before = read_install_worker_token(&fx, name);
        let release = tempfile::tempdir().unwrap();
        release_dir(release.path(), target);
        let mut a = args();
        a.from_dir = Some(release.path().to_path_buf());
        let err = expect_install_err(
            install(a, &fx.layout, &fx.runner, &offline_source(), &host()).await,
            name,
        );
        let text = err.to_string();
        assert!(
            text.to_lowercase().contains("floor") && text.contains("1.78"),
            "{name}: expected floor reason requiring 1.78"
        );
        assert!(
            !fx.layout.worker_current().exists(),
            "{name}: current link created"
        );
        assert!(
            !fx.layout.worker_unit().exists(),
            "{name}: worker unit created"
        );
        assert_install_floor_unchanged(&data_dir, &hub_before, &witness_before, name);
        assert!(
            !data_dir.join(INSTALL_ROLLBACK).exists(),
            "{name}: rollback marker written"
        );
        assert_install_worker_files_unchanged(&fx, &config_before, &token_before, name);
        assert_no_worker_service_changes(&fx, name);
        let rec = match ops::latest(&fx.layout.ops_dir()) {
            Ok(Some(rec)) => rec,
            _ => panic!("{name}: operation record missing"),
        };
        assert!(
            matches!(rec.result, Some(OpResult::FailedBeforeChange { .. })),
            "{name}: expected failed before change"
        );
    }
}

#[tokio::test]
async fn install_refuses_ambiguous_floor_metadata_for_v3_target() {
    let target = install_v3_release();
    let v2_hub = format!(
        "restore_generation = {{ version = 2, uuid = \"{}\" }}\n",
        IDS[2]
    )
    .into_bytes();
    let plain_hub = format!("restore_generation = \"{}\"\n", IDS[2]).into_bytes();
    let v3_hub = install_v3_hub_bytes();
    let cases: Vec<InstallFloorCase> = vec![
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
                format!(
                    "restore_generation = {{ version = 4, uuid = \"{}\" }}\n",
                    IDS[2]
                )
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
    for (name, hub, witness) in cases {
        let fx = fixture_at(target);
        kept_identity(&fx, MACHINE);
        answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
        let data_dir = private_worker_data_dir(&fx.home);
        write_install_floor_files(&data_dir, hub.as_deref(), witness.as_deref());
        let hub_before = std::fs::read(data_dir.join("hub.toml")).ok();
        let witness_before = std::fs::read(data_dir.join(INSTALL_WITNESS)).ok();
        let config_before = read_install_worker_config(&fx, name);
        let token_before = read_install_worker_token(&fx, name);
        let release = tempfile::tempdir().unwrap();
        release_dir(release.path(), target);
        let mut a = args();
        a.from_dir = Some(release.path().to_path_buf());
        let err = expect_install_err(
            install(a, &fx.layout, &fx.runner, &offline_source(), &host()).await,
            name,
        );
        let text = err.to_string();
        assert!(
            text.to_lowercase().contains("floor"),
            "{name}: expected floor-specific refusal reason"
        );
        assert!(
            !fx.layout.worker_current().exists(),
            "{name}: current link created"
        );
        assert!(
            !fx.layout.worker_unit().exists(),
            "{name}: worker unit created"
        );
        assert_install_floor_unchanged(&data_dir, &hub_before, &witness_before, name);
        assert!(
            !data_dir.join(INSTALL_ROLLBACK).exists(),
            "{name}: rollback marker written"
        );
        assert_install_worker_files_unchanged(&fx, &config_before, &token_before, name);
        assert_no_worker_service_changes(&fx, name);
    }
}

#[tokio::test]
async fn install_refuses_pre_v3_target_when_v3_appears_before_worker_switch() {
    let target = INSTALL_PRE_V3_TARGET;
    let fx = fixture_at(target);
    kept_identity(&fx, MACHINE);
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
    let data_dir = private_worker_data_dir(&fx.home);
    write_private_file(
        &data_dir.join("hub.toml"),
        format!(
            "restore_generation = {{ version = 2, uuid = \"{}\" }}\n",
            IDS[2]
        )
        .as_bytes(),
    );
    write_private_file(&data_dir.join(INSTALL_WITNESS), b"version = 2\n");
    let promote_dir = data_dir.clone();
    fx.runner.respond(move |cmd| {
        if cmd.program == "docker"
            && has(cmd, &["compose"])
            && cmd.args.last().map(String::as_str) == Some("postgres")
        {
            write_private_file(&promote_dir.join("hub.toml"), &install_v3_hub_bytes());
            write_private_file(&promote_dir.join(INSTALL_WITNESS), b"version = 3\n");
            return Some(Output::ok(""));
        }
        None
    });
    let config_before = read_install_worker_config(&fx, "install v3 race");
    let token_before = read_install_worker_token(&fx, "install v3 race");
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), target);
    let mut a = args();
    a.from_dir = Some(release.path().to_path_buf());
    let err = expect_install_err(
        install(a, &fx.layout, &fx.runner, &offline_source(), &host()).await,
        "install v3 race",
    );
    let text = err.to_string();
    assert!(
        text.to_lowercase().contains("floor") || text.contains("1.78"),
        "install v3 race: expected floor refusal reason"
    );
    assert!(
        !fx.layout.worker_current().exists(),
        "install v3 race: current link created"
    );
    assert!(
        !fx.layout.worker_unit().exists(),
        "install v3 race: worker unit created"
    );
    assert!(
        std::fs::read(data_dir.join("hub.toml")).ok() == Some(install_v3_hub_bytes()),
        "install v3 race: hub metadata changed"
    );
    assert!(
        std::fs::read(data_dir.join(INSTALL_WITNESS)).ok() == Some(b"version = 3\n".to_vec()),
        "install v3 race: floor witness changed"
    );
    assert!(
        !data_dir.join(INSTALL_ROLLBACK).exists(),
        "install v3 race: rollback marker written"
    );
    assert_install_worker_files_unchanged(&fx, &config_before, &token_before, "install v3 race");
    assert_no_worker_service_changes(&fx, "install v3 race");
    let rec = match ops::latest(&fx.layout.ops_dir()) {
        Ok(Some(rec)) => rec,
        _ => panic!("install v3 race: operation record missing"),
    };
    assert!(
        matches!(rec.result, Some(OpResult::NeedsOwner { .. })),
        "install v3 race: expected needs owner"
    );
}

fn private_install_dir(path: &Path) {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .unwrap();
}

fn kept_identity_at(fx: &Fixture, id: &str, data_dir: &Path) {
    let config = fx.home.join(".config/canterlot");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("worker.toml"),
        format!(
            "machine_id = \"{id}\"\nhub_url = \"https://localhost:7443\"\ninstallation_id = \"{}\"\nrestore_generation = \"{}\"\ndata_dir = \"{}\"\n",
            IDS[1],
            IDS[2],
            data_dir.display()
        ),
    )
    .unwrap();
    std::fs::write(config.join("token"), "kept-token").unwrap();
}

fn ambiguous_v3_witness_bytes() -> (Vec<u8>, Vec<u8>) {
    (
        format!(
            "restore_generation = {{ version = 2, uuid = \"{}\" }}\n",
            IDS[2]
        )
        .into_bytes(),
        b"version = 3\n".to_vec(),
    )
}

#[tokio::test]
async fn install_v3_target_checks_default_dir_with_inactive_retained_identity() {
    let target = install_v3_release();
    let fx = fixture_at(target);
    let custom = fx.home.join("custom-retained");
    private_install_dir(&custom);
    let default = private_worker_data_dir(&fx.home);
    kept_identity_at(&fx, MACHINE, &custom);
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(false)));
    let (bad_hub, bad_witness) = ambiguous_v3_witness_bytes();
    write_install_floor_files(&default, Some(&bad_hub), Some(&bad_witness));
    let safe_hub = format!("restore_generation = \"{}\"\n", IDS[2]).into_bytes();
    write_private_file(&custom.join("hub.toml"), &safe_hub);
    let custom_hub_before = std::fs::read(custom.join("hub.toml")).ok();
    let custom_witness_before = std::fs::read(custom.join(INSTALL_WITNESS)).ok();
    let default_hub_before = std::fs::read(default.join("hub.toml")).ok();
    let default_witness_before = std::fs::read(default.join(INSTALL_WITNESS)).ok();
    let config_before =
        std::fs::read_to_string(fx.home.join(".config/canterlot/worker.toml")).unwrap();
    let token_before = std::fs::read_to_string(fx.home.join(".config/canterlot/token")).unwrap();
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), target);
    let mut a = args();
    a.from_dir = Some(release.path().to_path_buf());
    let err = expect_install_err(
        install(a, &fx.layout, &fx.runner, &offline_source(), &host()).await,
        "inactive identity default floor",
    );
    let text = err.to_string();
    assert!(
        text.to_lowercase().contains("floor"),
        "inactive identity default floor: expected floor-specific failure"
    );
    assert!(
        !fx.layout.worker_current().exists(),
        "inactive identity default floor: worker current created"
    );
    assert!(
        !fx.layout.worker_unit().exists(),
        "inactive identity default floor: worker unit created"
    );
    assert_install_floor_unchanged(
        &custom,
        &custom_hub_before,
        &custom_witness_before,
        "inactive identity default floor custom",
    );
    assert_install_floor_unchanged(
        &default,
        &default_hub_before,
        &default_witness_before,
        "inactive identity default floor default",
    );
    assert_install_worker_files_unchanged(
        &fx,
        &config_before,
        &token_before,
        "inactive identity default floor",
    );
    assert_no_worker_service_changes(&fx, "inactive identity default floor");
}

#[tokio::test]
async fn install_v3_target_checks_retained_custom_dir_when_inactive() {
    let target = install_v3_release();
    let fx = fixture_at(target);
    let custom = fx.home.join("custom-retained-bad");
    private_install_dir(&custom);
    let default = private_worker_data_dir(&fx.home);
    kept_identity_at(&fx, MACHINE, &custom);
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(false)));
    let (bad_hub, bad_witness) = ambiguous_v3_witness_bytes();
    write_install_floor_files(&custom, Some(&bad_hub), Some(&bad_witness));
    let safe_hub = format!("restore_generation = \"{}\"\n", IDS[2]).into_bytes();
    write_private_file(&default.join("hub.toml"), &safe_hub);
    let custom_hub_before = std::fs::read(custom.join("hub.toml")).ok();
    let custom_witness_before = std::fs::read(custom.join(INSTALL_WITNESS)).ok();
    let default_hub_before = std::fs::read(default.join("hub.toml")).ok();
    let config_before =
        std::fs::read_to_string(fx.home.join(".config/canterlot/worker.toml")).unwrap();
    let token_before = std::fs::read_to_string(fx.home.join(".config/canterlot/token")).unwrap();
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), target);
    let mut a = args();
    a.from_dir = Some(release.path().to_path_buf());
    let err = expect_install_err(
        install(a, &fx.layout, &fx.runner, &offline_source(), &host()).await,
        "inactive identity custom floor",
    );
    let text = err.to_string();
    assert!(
        text.to_lowercase().contains("floor"),
        "inactive identity custom floor: expected floor-specific failure"
    );
    assert!(
        !fx.layout.worker_current().exists(),
        "inactive identity custom floor: worker current created"
    );
    assert!(
        !fx.layout.worker_unit().exists(),
        "inactive identity custom floor: worker unit created"
    );
    assert_install_floor_unchanged(
        &custom,
        &custom_hub_before,
        &custom_witness_before,
        "inactive identity custom floor custom",
    );
    assert!(
        std::fs::read(default.join("hub.toml")).ok() == default_hub_before,
        "inactive identity custom floor: default hub metadata changed"
    );
    assert_install_worker_files_unchanged(
        &fx,
        &config_before,
        &token_before,
        "inactive identity custom floor",
    );
    assert_no_worker_service_changes(&fx, "inactive identity custom floor");
}

#[tokio::test]
async fn install_v3_target_with_active_retained_identity_checks_only_effective_custom_dir() {
    let target = install_v3_release();
    let fx = fixture_at(target);
    let custom = fx.home.join("custom-active");
    private_install_dir(&custom);
    let default = private_worker_data_dir(&fx.home);
    kept_identity_at(&fx, MACHINE, &custom);
    answer_machine_credentials(&fx, Arc::new(AtomicBool::new(true)));
    let (bad_hub, bad_witness) = ambiguous_v3_witness_bytes();
    write_install_floor_files(&default, Some(&bad_hub), Some(&bad_witness));
    let safe_hub = format!("restore_generation = \"{}\"\n", IDS[2]).into_bytes();
    write_private_file(&custom.join("hub.toml"), &safe_hub);
    let custom_hub_before = std::fs::read(custom.join("hub.toml")).ok();
    let default_hub_before = std::fs::read(default.join("hub.toml")).ok();
    let default_witness_before = std::fs::read(default.join(INSTALL_WITNESS)).ok();
    let config_before =
        std::fs::read_to_string(fx.home.join(".config/canterlot/worker.toml")).unwrap();
    let token_before = std::fs::read_to_string(fx.home.join(".config/canterlot/token")).unwrap();
    let release = tempfile::tempdir().unwrap();
    release_dir(release.path(), target);
    let mut a = args();
    a.from_dir = Some(release.path().to_path_buf());
    expect_install_ok(
        install(a, &fx.layout, &fx.runner, &offline_source(), &host()).await,
        "active identity effective custom floor",
    );
    assert_install_current_link(&fx, target, "active identity effective custom floor");
    assert!(
        fx.layout.worker_unit().is_file(),
        "active identity effective custom floor: unit missing"
    );
    assert!(
        std::fs::read(custom.join("hub.toml")).ok() == custom_hub_before,
        "active identity effective custom floor: effective hub metadata changed"
    );
    assert!(
        std::fs::read(default.join("hub.toml")).ok() == default_hub_before,
        "active identity effective custom floor: unused default hub metadata changed"
    );
    assert!(
        std::fs::read(default.join(INSTALL_WITNESS)).ok() == default_witness_before,
        "active identity effective custom floor: unused default witness changed"
    );
    assert_install_worker_files_unchanged(
        &fx,
        &config_before,
        &token_before,
        "active identity effective custom floor",
    );
}
