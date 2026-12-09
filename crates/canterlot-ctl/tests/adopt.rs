//! `canterlot adopt prepare` на FakeRunner: нативный хост в временном корне, никаких
//! Docker, PostgreSQL и systemd. Проверяются копии секретов и TLS, отдельные ссылки
//! релизов, посев чанков PWA и то, что нативные юниты и ссылка `current` не тронуты.

// Ошибки утилиты несут запись операции, как и в самой библиотеке.
#![allow(clippy::result_large_err)]

use std::{
    fmt::Write as _,
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    time::Duration,
};

use canterlot_ctl::{
    adopt::{AdoptReport, adopt},
    cli::{AdoptArgs, AdoptPhase},
    install::Host,
    layout::Layout,
    ops::{self, OpKind},
    release::ReleaseSource,
    runner::{Cmd, FakeRunner, Output},
    state::InstallState,
};
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};

const VERSION: &str = "1.7.0";
const INSTALLATION: &str = "00000000-0000-7000-8000-000000000001";
const GENERATION: &str = "00000000-0000-7000-8000-000000000002";
const OWNER: &str = "00000000-0000-7000-8000-000000000004";
const SYSID: &str = "7300000000000000001";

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

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn identity_line(installation: &str, generation: &str) -> String {
    format!("{SYSID}|16384|{installation}|{generation}|{OWNER}\n")
}

fn stdin(cmd: &Cmd) -> String {
    String::from_utf8_lossy(cmd.stdin.as_deref().unwrap_or_default()).into_owned()
}

fn runner(identity: String) -> FakeRunner {
    let runner = FakeRunner::new();
    runner.respond(move |cmd| match cmd.program.as_str() {
        "docker" if cmd.args == ["compose", "version"] => Some(Output::ok("")),
        "df" => Some(Output::ok("Avail\n999999999999\n")),
        "systemctl" => Some(Output::ok("enabled\n")),
        "stat" => Some(Output::ok("socket|660|980|0\n")),
        "chown" | "chgrp" | "chmod" => Some(Output::ok("")),
        "runuser" => {
            let sql = stdin(cmd);
            if sql.contains("pg_database_size") {
                Some(Output::ok("1024\n"))
            } else if sql.contains("pg_control_system") {
                Some(Output::ok(identity.clone()))
            } else {
                Some(Output::ok(""))
            }
        }
        _ => None,
    });
    runner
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
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn release_dir(root: &Path) -> PathBuf {
    let dir = root.join("dist");
    fs::create_dir_all(&dir).unwrap();
    let files: Vec<(String, Vec<u8>)> = vec![
        (
            format!("canterlot-hub-{VERSION}-x86_64-linux-gnu.tar.gz"),
            tar_gz(&[("canterlot-hub", b"hub")]),
        ),
        (
            format!("canterlot-web-{VERSION}.tar.gz"),
            tar_gz(&[("200.html", b"new"), ("_app/immutable/new.js", b"new js")]),
        ),
        (
            format!("canterlot-csp-{VERSION}.txt"),
            b"default-src 'self'; connect-src 'self' wss://chat.example.com\n".to_vec(),
        ),
    ];
    let mut sums = String::new();
    for (name, body) in &files {
        let _ = writeln!(sums, "{}  {name}", hex(&Sha256::digest(body)));
        fs::write(dir.join(name), body).unwrap();
    }
    fs::write(dir.join("SHA256SUMS"), sums).unwrap();
    fs::write(dir.join("RELEASE"), format!("version={VERSION}\n")).unwrap();
    dir
}

/// Нативная установка: конфигурация, секреты, TLS, манифест и данные.
fn native(root: &Path) -> PathBuf {
    let dir = root.join("etc/canterlot");
    let socket = root.join("run/canterlot-speech/speech.sock");
    let hub_toml = format!(
        r#"database_url_file = "db.url"
grpc_listen = "192.0.2.10:7443"
tls_cert = "tls/hub.crt"
tls_key = "tls/hub.key"
tls_ca = "tls/ca.crt"
manifest = "manifest/installation.toml"

[http]
listen = "192.0.2.10:8080"
trusted_proxies = ["192.0.2.20/32"]
owner_login = "owner"
allowed_origins = ["https://chat.example.com"]
proxy_secret_file = "proxy.secret"

[auth]
rp_id = "chat.example.com"

[auth.geoip]
path = "geoip/dbip-city-lite.mmdb"

[attachments]
blob_dir = "attachments"

[notify.gotify]
url = "https://gotify.example.com"
token_file = "gotify.token"

[dictation]
enabled = true
socket = "{}"

[enroll]
grpc_endpoint = "hub.example.internal:7443"

[limits]
weekly_reserve_pct = 95
"#,
        socket.display()
    );
    write(&dir.join("hub.toml"), &hub_toml);
    write(
        &dir.join("db.url"),
        "postgres://canterlot:s3cr%40t@127.0.0.1:5432/canterlot\n",
    );
    write(&dir.join("proxy.secret"), "proxy-secret-bytes");
    let ca = canterlot_ctl::tls::new_ca().unwrap();
    canterlot_ctl::tls::save_ca(&Layout::new(root.to_path_buf(), None), &ca).unwrap();
    let (cert, key) = canterlot_ctl::tls::issue_hub_cert(
        &ca,
        &canterlot_ctl::tls::hub_names(&["hub.example.internal".into()]),
    )
    .unwrap();
    write(&dir.join("tls/hub.crt"), &cert);
    write(&dir.join("tls/hub.key"), &key);
    write(&dir.join("tls/ca.crt"), &ca.cert_pem);
    write(
        &dir.join("manifest/installation.toml"),
        format!(
            "installation_id = \"{INSTALLATION}\"\nrestore_generation = \"{GENERATION}\"\nrestore_in_progress = false\n"
        ),
    );
    fs::create_dir_all(dir.join("attachments")).unwrap();
    write(&dir.join("attachments/file.bin"), b"attachment");
    write(&dir.join("geoip/dbip-city-lite.mmdb"), b"geo");
    write(&dir.join("gotify.token"), b"token");
    fs::create_dir_all(socket.parent().unwrap()).unwrap();

    // Нативная ссылка current и её бинарь: их перенос трогать не должен.
    let native_release = root.join("opt/canterlot/releases/0123456789ab");
    write(&native_release.join("bin/canterlot-hub"), b"native");
    fs::create_dir_all(root.join("opt/canterlot")).unwrap();
    symlink("releases/0123456789ab", root.join("opt/canterlot/current")).unwrap();
    dir.join("hub.toml")
}

/// Прежние сборки PWA с веб-хоста: неизменяемый чанк, который ещё грузит открытая вкладка.
fn previous_web(root: &Path) -> PathBuf {
    let dir = root.join("previous-web/1.6.0");
    write(&dir.join("_app/immutable/old.js"), b"old js");
    dir
}

struct Fixture {
    dir: tempfile::TempDir,
    layout: Layout,
    runner: FakeRunner,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let layout = Layout::new(root.clone(), None);
        let config = native(&root);
        assert!(config.is_file());
        // Корень должен содержать все нативные пути, которые читает конфигурация.
        let runner = runner(identity_line(INSTALLATION, GENERATION));
        Self {
            dir,
            layout,
            runner,
        }
    }

    fn args(&self) -> AdoptArgs {
        AdoptArgs {
            phase: AdoptPhase::Prepare,
            version: Some(VERSION.parse().unwrap()),
            from_dir: Some(release_dir(self.dir.path())),
            previous_web: Some(previous_web(self.dir.path())),
            grpc_endpoint: None,
        }
    }

    async fn prepare(&self) -> AdoptReport {
        adopt(&self.args(), &self.layout, &self.runner, &src(), &host())
            .await
            .unwrap()
    }

    fn calls(&self) -> Vec<Cmd> {
        self.runner.calls()
    }
}

fn src() -> ReleaseSource {
    ReleaseSource {
        api_base: "http://127.0.0.1:9/".parse().unwrap(),
        download_base: "http://127.0.0.1:9/".parse().unwrap(),
        repo: "Fenicu/canterlot".into(),
    }
}

fn has(cmd: &Cmd, needle: &[&str]) -> bool {
    cmd.args
        .windows(needle.len())
        .any(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
}

#[tokio::test]
async fn prepare_copies_secrets_and_tls_unchanged() {
    let fx = Fixture::new();
    let report = fx.prepare().await;
    assert_eq!(report.record.kind, OpKind::Adopt);
    assert_eq!(report.record.phase, "fence", "{:?}", report.record.phase);
    assert!(report.succeeded());

    let native = fx.layout.root.join("etc/canterlot");
    let hub = fx.layout.hub_etc();
    for (name, src, dst) in [
        ("proxy.secret", "proxy.secret", "proxy.secret"),
        ("hub.crt", "tls/hub.crt", "tls/hub.crt"),
        ("hub.key", "tls/hub.key", "tls/hub.key"),
        ("ca.crt", "tls/ca.crt", "tls/ca.crt"),
    ] {
        assert_eq!(
            fs::read(native.join(src)).unwrap(),
            fs::read(hub.join(dst)).unwrap(),
            "{name} must be byte-identical"
        );
    }
    // УЦ остаётся тем же: отпечаток доверия воркеров не меняется.
    assert_eq!(
        fs::read(native.join("tls/ca.crt")).unwrap(),
        fs::read(fx.layout.ca_dir().join("ca.crt")).unwrap()
    );

    // db.url — та же база и пароль, но адрес службы compose.
    let db = fs::read_to_string(hub.join("db.url")).unwrap();
    assert!(
        db.starts_with("postgres://canterlot:s3cr%40t@postgres:5432/canterlot"),
        "{db}"
    );
    assert!(!db.contains("127.0.0.1"), "{db}");

    // Манифест переносится байт-в-байт: installation_id и restore_generation те же.
    assert_eq!(
        fs::read(native.join("manifest/installation.toml")).unwrap(),
        fs::read(fx.layout.manifest_dir().join("installation.toml")).unwrap()
    );

    // Состояние: внешний TLS, прежняя точка gRPC, принятые пути записаны.
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    assert_eq!(state.origin.as_deref(), Some("https://chat.example.com"));
    assert_eq!(
        state.grpc_endpoint.as_deref(),
        Some("hub.example.internal:7443")
    );
    assert_eq!(state.front_ip, Some("192.0.2.20".parse().unwrap()));
    assert!(
        state
            .adopted_paths
            .contains(&fx.layout.root.join("opt/canterlot"))
    );
    assert!(state.adopted_paths.contains(&native.join("attachments")));
    assert_eq!(
        state.manifest_dir.as_deref(),
        Some(fx.layout.manifest_dir().as_path())
    );
    // Нативный каталог данных остаётся смонтированным по своему пути.
    let compose = fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    assert!(
        compose.contains(&format!(
            "      - {}:{}\n",
            native.join("attachments").display(),
            native.join("attachments").display()
        )),
        "{compose}"
    );
    assert!(compose.contains("      - \"8080:80\"\n"), "{compose}");
}

#[tokio::test]
async fn prepare_never_touches_native_links_units_or_database() {
    let fx = Fixture::new();
    fx.prepare().await;
    // Нативная ссылка та же.
    assert_eq!(
        fs::read_link(fx.layout.root.join("opt/canterlot/current")).unwrap(),
        Path::new("releases/0123456789ab")
    );
    assert!(
        fx.layout
            .root
            .join("opt/canterlot/releases/0123456789ab/bin/canterlot-hub")
            .is_file()
    );
    // Установщик держит свои ссылки отдельно.
    assert_eq!(
        fs::read_link(fx.layout.hub_current()).unwrap(),
        Path::new("releases").join(VERSION)
    );
    assert_eq!(
        fs::read_link(fx.layout.web_parent().join("build")).unwrap(),
        Path::new("releases").join(VERSION)
    );
    for cmd in fx.calls() {
        if cmd.program == "systemctl" {
            assert!(
                has(&cmd, &["is-enabled"]),
                "prepare must not start or stop units: {cmd:?}"
            );
        }
        if cmd.program == "docker" {
            assert_eq!(
                cmd.args,
                ["compose", "version"],
                "prepare must not run the stack: {cmd:?}"
            );
        }
        assert_ne!(
            cmd.program, "sh",
            "prepare must not dump or restore: {cmd:?}"
        );
    }
    // Дамп не снимался и не записывался.
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(rec.dump.is_none());
    assert!(rec.details.adopt.source_identity.is_some());
}

#[tokio::test]
async fn prepare_seeds_previous_web_chunks() {
    let fx = Fixture::new();
    fx.prepare().await;
    let web = fx.layout.web_release(&VERSION.parse().unwrap());
    assert_eq!(fs::read_to_string(web.join("200.html")).unwrap(), "new");
    assert_eq!(
        fs::read_to_string(web.join("_app/immutable/new.js")).unwrap(),
        "new js"
    );
    assert_eq!(
        fs::read_to_string(web.join("_app/immutable/old.js")).unwrap(),
        "old js"
    );
}

#[tokio::test]
async fn identity_mismatch_refuses_before_any_hub_starts() {
    let fx = Fixture::new();
    // Манифест и база разошлись: перенос обязан отказать до окна.
    let other = "00000000-0000-7000-8000-0000000000ff";
    let runner = runner(identity_line(other, GENERATION));
    let err = adopt(&fx.args(), &fx.layout, &runner, &src(), &host())
        .await
        .unwrap_err();
    assert!(
        matches!(err, canterlot_ctl::error::CtlError::IdentityMismatch(_)),
        "{err}"
    );
    for cmd in runner.calls() {
        if cmd.program == "docker" {
            assert_eq!(
                cmd.args,
                ["compose", "version"],
                "no stack may start: {cmd:?}"
            );
        }
    }
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.phase, "done");
    assert!(matches!(
        rec.result,
        Some(canterlot_ctl::ops::OpResult::FailedBeforeChange { .. })
    ));
    // Нативный хаб не останавливался.
    assert!(
        !runner
            .calls()
            .iter()
            .any(|c| c.program == "systemctl" && has(c, &["stop"]))
    );
}

#[tokio::test]
async fn prepare_is_idempotent_and_resumes_from_the_record() {
    let fx = Fixture::new();
    let first = fx.prepare().await;
    let second = fx.prepare().await;
    assert_eq!(
        first.record.id, second.record.id,
        "the same operation is resumed"
    );
    assert_eq!(second.record.phase, "fence");
    // Второй запуск не перезаписал принятых секретов другими байтами.
    assert_eq!(
        fs::read_to_string(fx.layout.hub_etc().join("proxy.secret")).unwrap(),
        "proxy-secret-bytes"
    );
}

#[tokio::test]
async fn status_reports_the_pending_operation() {
    let fx = Fixture::new();
    fx.prepare().await;
    let mut args = fx.args();
    args.phase = AdoptPhase::Status;
    let report = adopt(&args, &fx.layout, &fx.runner, &src(), &host())
        .await
        .unwrap();
    assert_eq!(report.record.kind, OpKind::Adopt);
    assert_eq!(report.record.phase, "fence");
    assert!(report.next.is_empty());
}
