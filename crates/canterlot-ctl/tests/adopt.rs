//! `canterlot adopt` на FakeRunner: нативный хост во временном корне, подделанный мир
//! кластеров и стека compose. Ни Docker, ни PostgreSQL, ни systemd не трогаются.
//!
//! Тесты проверяют подготовку (копии секретов и TLS, отдельные ссылки, посев чанков) и
//! окно: порядок ограждения, дампа, восстановления, проверок и точку решения до admit.
//! Повтор после сбоя продолжает записанную фазу и не снимает второй дамп и не
//! восстанавливает дважды.

// Ошибки утилиты несут запись операции, как и в самой библиотеке.
#![allow(clippy::result_large_err)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use async_trait::async_trait;
use canterlot_ctl::{
    adopt::{AdoptReport, adopt},
    cli::{AdoptArgs, AdoptPhase},
    error::CtlError,
    install::Host,
    layout::Layout,
    ops::{self, OpKind, OpResult, Traffic},
    release::ReleaseSource,
    runner::{Cmd, FakeRunner, Output, Runner},
    state::InstallState,
    web,
};
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};

const VERSION: &str = "1.7.0";
const INSTALLATION: &str = "00000000-0000-7000-8000-000000000001";
const GENERATION: &str = "00000000-0000-7000-8000-000000000002";
const OWNER: &str = "00000000-0000-7000-8000-000000000004";
const SYSID: &str = "7300000000000000001";
const COMPOSE_SYSID: &str = "7300000000000000002";
const NATIVE_OID: u32 = 16384;
const COMPOSE_OID: u32 = 30000;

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

fn stdin(cmd: &Cmd) -> String {
    String::from_utf8_lossy(cmd.stdin.as_deref().unwrap_or_default()).into_owned()
}

fn arg_after(cmd: &Cmd, flag: &str) -> Option<String> {
    cmd.args
        .iter()
        .position(|a| a == flag)
        .and_then(|i| cmd.args.get(i + 1).cloned())
}

fn has(cmd: &Cmd, needle: &[&str]) -> bool {
    cmd.args
        .windows(needle.len())
        .any(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
}

fn ok(text: impl Into<String>) -> Option<Output> {
    Some(Output::ok(text.into()))
}

fn failed() -> Option<Output> {
    Some(Output::failed(1, "simulated failure"))
}

fn identity_line(
    sysid: &str,
    oid: u32,
    installation: &str,
    generation: &str,
    owner: &str,
) -> String {
    format!("{sysid}|{oid}|{installation}|{generation}|{owner}\n")
}

fn quoted(sql: &str) -> Vec<String> {
    sql.split('"')
        .enumerate()
        .filter(|(i, _)| i % 2 == 1)
        .map(|(_, s)| s.to_owned())
        .collect()
}

fn probe_json(ready: bool, version: &str) -> String {
    format!("{{\"ready\":{ready},\"version\":\"{version}\",\"status\":{{}}}}\n")
}

/// Мир подделанного нативного хоста и стека compose.
struct World {
    layout: Layout,
    native_hub: bool,
    /// Версия хаба, поднятого в compose; `None` — стек не поднят.
    compose_hub: Option<String>,
    /// Базы compose с oid; у неустановленной `canterlot` записи нет.
    dbs: BTreeMap<String, u32>,
    /// Базы, в которые лёг дамп: у них есть строка installation.
    loaded: BTreeSet<String>,
    dump_count: usize,
    restore_count: usize,
    events: Vec<String>,
    fail: BTreeSet<&'static str>,
    /// Тождество, которое вернёт перенесённая база (для проверки отказа).
    compose_owner: String,
}

impl World {
    fn new(layout: Layout) -> Self {
        Self {
            layout,
            native_hub: true,
            compose_hub: None,
            dbs: BTreeMap::new(),
            loaded: BTreeSet::new(),
            dump_count: 0,
            restore_count: 0,
            events: Vec::new(),
            fail: BTreeSet::new(),
            compose_owner: OWNER.into(),
        }
    }

    fn maint(&self) -> bool {
        web::maintenance_flag(&self.layout).exists()
    }

    fn native_identity(&self) -> String {
        identity_line(SYSID, NATIVE_OID, INSTALLATION, GENERATION, OWNER)
    }

    fn compose_identity(&self, db: &str) -> Option<String> {
        let oid = self.dbs.get(db)?;
        if !self.loaded.contains(db) {
            return None;
        }
        Some(identity_line(
            COMPOSE_SYSID,
            *oid,
            INSTALLATION,
            GENERATION,
            &self.compose_owner,
        ))
    }

    fn handle(&mut self, cmd: &Cmd) -> Option<Output> {
        match cmd.program.as_str() {
            "df" => ok("Avail\n999999999999\n"),
            "chown" | "chgrp" | "chmod" => ok(""),
            "stat" => ok("socket|660|980|0\n"),
            "systemctl" => self.systemctl(cmd),
            "runuser" => self.native_psql(cmd),
            "sh" => self.redirect(cmd),
            "docker" => self.docker(cmd),
            // Нативный бинарь --version.
            _ if cmd.args == ["--version"] => ok(format!("canterlot-hub {VERSION}\n")),
            _ => None,
        }
    }

    fn systemctl(&mut self, cmd: &Cmd) -> Option<Output> {
        if has(cmd, &["is-enabled"]) {
            return ok("enabled\n");
        }
        if has(cmd, &["stop", "canterlot-hub"]) {
            self.events
                .push(format!("stop native hub maintenance={}", self.maint()));
            self.native_hub = false;
            return ok("");
        }
        if has(cmd, &["start", "canterlot-hub"]) {
            self.events
                .push(format!("start native hub maintenance={}", self.maint()));
            self.native_hub = true;
            return ok("");
        }
        if has(cmd, &["start", "postgresql"]) {
            self.events.push("start native postgresql".into());
            return ok("");
        }
        if has(cmd, &["disable", "--now", "canterlot-hub"]) {
            if self.fail.remove("disable") {
                self.events.push("disable canterlot-hub failed".into());
                return Some(Output::failed(1, "simulated failure"));
            }
            self.events.push("disable canterlot-hub".into());
            self.native_hub = false;
            return ok("");
        }
        if has(cmd, &["disable", "--now", "postgresql"]) {
            self.events.push("disable postgresql".into());
            return ok("");
        }
        failed()
    }

    fn native_psql(&mut self, cmd: &Cmd) -> Option<Output> {
        let sql = stdin(cmd);
        if sql.contains("pg_database_size") {
            return ok("1024\n");
        }
        if sql.contains("pg_stat_activity") {
            return ok("0\n");
        }
        if sql.contains("_sqlx_migrations") {
            return ok("1 aa 1\n2 bb 1\n");
        }
        if sql.contains("pg_tables") {
            return ok("42\n");
        }
        if sql.contains("from installation") && sql.contains("pg_control_system") {
            if !self.native_hub {
                self.events.push("native identity".into());
            }
            return ok(self.native_identity());
        }
        ok("")
    }

    fn redirect(&mut self, cmd: &Cmd) -> Option<Output> {
        let file = PathBuf::from(cmd.args.get(3)?.clone());
        let program = cmd.args.get(4)?.clone();
        let inner = &cmd.args[5..];
        let joined = inner.join(" ");
        if program == "runuser" {
            if joined.contains("pg_dump") {
                if self.fail.contains("dump") {
                    fs::write(&file, "PGDMP partial").unwrap();
                    self.events.push("dump failed".into());
                    return failed();
                }
                self.dump_count += 1;
                self.events.push("dump".into());
                fs::write(&file, "PGDMP fake").unwrap();
                return ok("");
            }
            assert!(file.is_file(), "native pg_restore reads {file:?}");
            if joined.contains("--list") {
                return ok("; TABLE public _sqlx_migrations postgres\n");
            }
            if joined.contains("/dev/null") {
                return ok("");
            }
            return failed();
        }
        assert!(file.is_file(), "compose pg_restore reads {file:?}");
        if joined.contains("--exit-on-error") {
            let db = inner
                .iter()
                .position(|a| a == "-d")
                .map(|i| inner[i + 1].clone())?;
            if !self.dbs.contains_key(&db) {
                return failed();
            }
            if self.fail.contains("restore") {
                self.events.push("restore failed".into());
                return failed();
            }
            self.restore_count += 1;
            self.loaded.insert(db.clone());
            self.events.push(format!("restore {db}"));
            return ok("");
        }
        failed()
    }

    fn docker(&mut self, cmd: &Cmd) -> Option<Output> {
        let fenced = cmd.args.iter().any(|a| a.ends_with("compose.fenced.yaml"));
        if has(cmd, &["compose", "version"]) {
            return ok("");
        }
        if has(cmd, &["config"]) {
            return ok("");
        }
        if has(cmd, &["up"]) && cmd.args.last().map(String::as_str) == Some("postgres") {
            self.events.push("compose up postgres".into());
            return ok("");
        }
        if has(cmd, &["up"]) && cmd.args.last().map(String::as_str) == Some("hub") {
            let version = self.compose_version();
            self.events.push(format!(
                "compose up hub {version} {} maintenance={}",
                if fenced { "fenced" } else { "public" },
                self.maint()
            ));
            if self.fail.contains("candidate") {
                self.compose_hub = None;
                return ok("");
            }
            self.compose_hub = Some(version);
            return ok("");
        }
        if has(cmd, &["down"]) {
            self.events.push("compose down".into());
            self.compose_hub = None;
            return ok("");
        }
        if has(cmd, &["exec", "-T", "postgres", "pg_isready"]) {
            return ok("");
        }
        if has(cmd, &["exec", "-T", "postgres", "psql"]) {
            let db = arg_after(cmd, "-d").unwrap_or_default();
            return self.compose_sql(&db, &stdin(cmd));
        }
        if has(cmd, &["exec", "-T", "hub"]) && has(cmd, &["probe"]) {
            let version = self.compose_hub.clone().unwrap_or_else(|| VERSION.into());
            if self.fail.contains("candidate") {
                self.events.push(format!("probe not ready {version}"));
                return ok(probe_json(false, &version));
            }
            self.events.push(format!("probe ok {version}"));
            return ok(probe_json(true, &version));
        }
        if has(cmd, &["ps", "--all", "--format", "{{.State}}"]) {
            return ok(if self.fail.contains("candidate") {
                "exited\n"
            } else if self.compose_hub.is_some() {
                "running\n"
            } else {
                ""
            });
        }
        if has(cmd, &["logs"]) {
            return ok("hub log\n");
        }
        failed()
    }

    fn compose_version(&self) -> String {
        let text = fs::read_to_string(self.layout.compose_dir().join("compose.yaml")).unwrap();
        let start = text.find("/opt/canterlot/hub/releases/").unwrap() + 28;
        text[start..].split(':').next().unwrap().to_owned()
    }

    fn compose_sql(&mut self, db: &str, sql: &str) -> Option<Output> {
        let lower = sql.to_lowercase();
        if lower.contains("pg_database_size") {
            return ok("1024\n");
        }
        if lower.contains("from installation") {
            self.events.push(format!("compose identity {db}"));
            return match self.compose_identity(db) {
                Some(line) => ok(line),
                None => failed(),
            };
        }
        if lower.contains("_sqlx_migrations") {
            return ok("1 aa 1\n2 bb 1\n");
        }
        if lower.starts_with("select system_identifier from pg_control_system") {
            return ok(format!("{COMPOSE_SYSID}\n"));
        }
        if lower.contains("pg_tables") {
            return ok("42\n");
        }
        if lower.contains("from pg_database where datname in") {
            let mut out = String::new();
            for (name, oid) in &self.dbs {
                if sql.contains(&format!("'{name}'")) {
                    let _ = writeln!(out, "{name}|{oid}");
                }
            }
            return ok(out);
        }
        if lower.starts_with("drop database if exists") {
            let Some(name) = quoted(sql).into_iter().next() else {
                return failed();
            };
            self.dbs.remove(&name);
            self.loaded.remove(&name);
            self.events.push(format!("drop compose database {name}"));
            return ok("");
        }
        if lower.contains("create database") {
            let name = quoted(sql)
                .into_iter()
                .next()
                .unwrap_or_else(|| "canterlot".into());
            if !self.dbs.contains_key(&name) {
                self.dbs
                    .insert(name.clone(), COMPOSE_OID + self.dbs.len() as u32 + 1);
                self.events.push(format!("create compose database {name}"));
            }
            return ok("");
        }
        if lower.starts_with("begin;") {
            let names = quoted(sql);
            let [from1, to1, from2, to2] = names.as_slice() else {
                return failed();
            };
            let mut dbs = self.dbs.clone();
            for (from, to) in [(from1, to1), (from2, to2)] {
                let Some(oid) = dbs.remove(from) else {
                    return failed();
                };
                if dbs.contains_key(to) {
                    return failed();
                }
                dbs.insert(to.clone(), oid);
            }
            self.dbs = dbs;
            let mut loaded = BTreeSet::new();
            for name in std::mem::take(&mut self.loaded) {
                if &name == from1 {
                    loaded.insert(to1.clone());
                } else if &name == from2 {
                    loaded.insert(to2.clone());
                } else {
                    loaded.insert(name);
                }
            }
            self.loaded = loaded;
            self.events
                .push(format!("swap {from1}->{to1} {from2}->{to2}"));
            return ok("");
        }
        failed()
    }
}

fn world_runner(world: Arc<Mutex<World>>) -> FakeRunner {
    let runner = FakeRunner::new();
    let inner = world.clone();
    runner.respond(move |cmd| inner.lock().unwrap().handle(cmd));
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
    world: Arc<Mutex<World>>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let layout = Layout::new(root.clone(), None);
        assert!(native(&root).is_file());
        let world = Arc::new(Mutex::new(World::new(layout.clone())));
        let runner = world_runner(world.clone());
        Self {
            dir,
            layout,
            runner,
            world,
        }
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }

    fn events(&self) -> Vec<String> {
        self.world().events.clone()
    }

    fn args(&self, phase: AdoptPhase) -> AdoptArgs {
        AdoptArgs {
            phase,
            version: Some(VERSION.parse().unwrap()),
            from_dir: Some(release_dir(self.dir.path())),
            previous_web: Some(previous_web(self.dir.path())),
            grpc_endpoint: None,
        }
    }

    async fn run_err(&self, phase: AdoptPhase) -> CtlError {
        adopt(
            &self.args(phase),
            &self.layout,
            &self.runner,
            &src(),
            &host(),
        )
        .await
        .unwrap_err()
    }

    async fn run(&self, phase: AdoptPhase) -> AdoptReport {
        adopt(
            &self.args(phase),
            &self.layout,
            &self.runner,
            &src(),
            &host(),
        )
        .await
        .unwrap()
    }
}

fn src() -> ReleaseSource {
    ReleaseSource {
        api_base: "http://127.0.0.1:9/".parse().unwrap(),
        download_base: "http://127.0.0.1:9/".parse().unwrap(),
        repo: "Fenicu/canterlot".into(),
    }
}

fn pos(events: &[String], prefix: &str) -> usize {
    events
        .iter()
        .position(|e| e.starts_with(prefix))
        .unwrap_or_else(|| panic!("missing event {prefix:?} in {events:#?}"))
}

// ---- подготовка ----------------------------------------------------------------------

#[tokio::test]
async fn prepare_copies_secrets_and_tls_unchanged() {
    let fx = Fixture::new();
    let report = fx.run(AdoptPhase::Prepare).await;
    assert_eq!(report.record.kind, OpKind::Adopt);
    assert_eq!(report.record.phase, "fence");
    assert!(report.succeeded());

    let native = fx.layout.root.join("etc/canterlot");
    let hub = fx.layout.hub_etc();
    for (src, dst) in [
        ("proxy.secret", "proxy.secret"),
        ("tls/hub.crt", "tls/hub.crt"),
        ("tls/hub.key", "tls/hub.key"),
        ("tls/ca.crt", "tls/ca.crt"),
    ] {
        assert_eq!(
            fs::read(native.join(src)).unwrap(),
            fs::read(hub.join(dst)).unwrap(),
            "{src} must be byte-identical"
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
async fn unknown_native_setting_is_refused_by_name_and_writes_no_record() {
    let fx = Fixture::new();
    let config = fx.layout.root.join("etc/canterlot/hub.toml");
    let text = fs::read_to_string(&config).unwrap()
        + "\n[telemetry]\nendpoint = \"https://collector.example.com\"\n";
    fs::write(&config, text).unwrap();
    let err = fx.run_err(AdoptPhase::Prepare).await;
    assert!(err.to_string().contains("[telemetry]"), "{err}");
    assert!(ops::unfinished(&fx.layout.ops_dir()).unwrap().is_none());
}

#[tokio::test]
async fn prepare_never_touches_native_links_units_or_database() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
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
    assert_eq!(
        fs::read_link(fx.layout.hub_current()).unwrap(),
        Path::new("releases").join(VERSION)
    );
    assert_eq!(
        fs::read_link(fx.layout.web_parent().join("build")).unwrap(),
        Path::new("releases").join(VERSION)
    );
    for cmd in fx.runner.calls() {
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
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(rec.dump.is_none());
    assert!(rec.details.adopt.source_identity.is_some());
}

#[tokio::test]
async fn prepare_seeds_previous_web_chunks() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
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
async fn prepare_is_idempotent_and_resumes_from_the_record() {
    let fx = Fixture::new();
    let first = fx.run(AdoptPhase::Prepare).await;
    let second = fx.run(AdoptPhase::Prepare).await;
    assert_eq!(
        first.record.id, second.record.id,
        "the same operation is resumed"
    );
    assert_eq!(second.record.phase, "fence");
    assert_eq!(
        fs::read_to_string(fx.layout.hub_etc().join("proxy.secret")).unwrap(),
        "proxy-secret-bytes"
    );
}

// ---- окно ----------------------------------------------------------------------------

#[tokio::test]
async fn switch_moves_the_database_and_stops_before_admit() {
    let fx = Fixture::new();
    let report = fx.run(AdoptPhase::Run).await;
    let rec = &report.record;
    assert!(report.succeeded(), "{report}");
    assert_eq!(rec.phase, "awaiting_admit", "{rec:#?}");
    assert!(rec.result.is_none());
    assert_eq!(rec.dump.as_ref().unwrap().extension().unwrap(), "dump");
    assert!(rec.dump.as_ref().unwrap().is_file());
    assert!(rec.details.adopt.moved_identity.is_some());
    assert_eq!(
        rec.details.adopt.compose_system_identifier.as_deref(),
        Some(COMPOSE_SYSID)
    );

    let ev = fx.events();
    let stop = pos(&ev, "stop native hub");
    let dump = pos(&ev, "dump");
    let up_pg = pos(&ev, "compose up postgres");
    let restore = pos(&ev, "restore");
    let recreate = pos(&ev, "compose up hub");
    let probe = pos(&ev, "probe ok");
    assert!(stop < dump, "{ev:#?}");
    assert!(dump < up_pg, "{ev:#?}");
    assert!(up_pg < restore, "{ev:#?}");
    assert!(restore < recreate, "{ev:#?}");
    assert!(recreate < probe, "{ev:#?}");
    // Нативный хаб остановлен до дампа, публичного compose-хаба ещё нет.
    assert!(!fx.world().native_hub);
    assert!(!ev.iter().any(|e| e.contains("public")), "{ev:#?}");
    // Хаб поднят в ограждении: обслуживание включено к моменту остановки и пробы.
    assert!(ev[pos(&ev, "stop native hub")].contains("maintenance=true"));
    assert!(ev[probe - 1].contains("maintenance=true"), "{ev:#?}");
    // Флаг обслуживания остаётся до admit.
    assert!(web::maintenance_flag(&fx.layout).exists());
    // Дамп и восстановление — по одному разу.
    assert_eq!(fx.world().dump_count, 1);
    assert_eq!(fx.world().restore_count, 1);
    // Нативные юниты целы: включены и база не тронута.
    let native_checks = ev.iter().filter(|e| *e == "native identity").count();
    assert!(native_checks >= 2, "{ev:#?}");
    let back = report.next.join("\n");
    assert!(back.contains("canterlot adopt admit"), "{back}");
    assert!(back.contains("canterlot adopt abort"), "{back}");
    assert!(
        back.contains("reverse_proxy hub.example.internal:8080"),
        "{back}"
    );
}

#[tokio::test]
async fn identity_mismatch_stops_before_the_hub_starts() {
    let fx = Fixture::new();
    fx.world().compose_owner = "00000000-0000-7000-8000-0000000000ff".into();
    let report = fx.run(AdoptPhase::Run).await;
    assert!(!report.succeeded(), "{report}");
    let rec = report.record;
    assert!(
        matches!(rec.result, Some(OpResult::FailedBeforeChange { .. })),
        "{rec:#?}"
    );
    let ev = fx.events();
    assert!(!ev.iter().any(|e| e.contains("probe")), "{ev:#?}");
    // Нативный хаб снова запущен, обслуживание снято.
    assert!(fx.world().native_hub);
    assert!(!web::maintenance_flag(&fx.layout).exists());
}

#[tokio::test]
async fn candidate_failure_returns_to_the_native_install() {
    let fx = Fixture::new();
    fx.world().fail.insert("candidate");
    let report = fx.run(AdoptPhase::Run).await;
    assert!(!report.succeeded(), "{report}");
    let rendered = report.to_string();
    assert!(rendered.contains("fenced hub"), "{rendered}");
    let ev = fx.events();
    assert!(pos(&ev, "compose down") > pos(&ev, "compose up hub"));
    assert!(
        ev.last().unwrap().starts_with("start native hub"),
        "{ev:#?}"
    );
    assert!(fx.world().native_hub);
    assert!(!web::maintenance_flag(&fx.layout).exists());
}

// ---- продолжение после сбоя ----------------------------------------------------------

type CrashPred = Arc<dyn Fn(&World, &Cmd) -> bool + Send + Sync>;

/// Команда, на которой «процесс» умирает до запуска, как SIGKILL.
struct Crash {
    inner: FakeRunner,
    world: Arc<Mutex<World>>,
    pred: CrashPred,
}

#[async_trait]
impl Runner for Crash {
    async fn run(&self, cmd: Cmd) -> Result<Output, CtlError> {
        if (self.pred)(&self.world.lock().unwrap(), &cmd) {
            panic!("simulated crash before {cmd:?}");
        }
        self.inner.run(cmd).await
    }
}

impl Fixture {
    async fn crash(&self, phase: AdoptPhase, pred: CrashPred) -> bool {
        let runner = Crash {
            inner: self.runner.clone(),
            world: self.world.clone(),
            pred,
        };
        let args = self.args(phase);
        let layout = self.layout.clone();
        let src = src();
        let task = tokio::spawn(async move {
            adopt(&args, &layout, &runner, &src, &host())
                .await
                .map(|_| ())
        });
        match task.await {
            Err(err) => err.is_panic(),
            Ok(_) => false,
        }
    }
}

#[tokio::test]
async fn resume_after_a_crash_at_the_dump_dumps_once() {
    let fx = Fixture::new();
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            Arc::new(|_, cmd: &Cmd| cmd.program == "sh" && cmd.args.iter().any(|a| a == "pg_dump")),
        )
        .await;
    assert!(crashed, "the crash must happen at the dump");
    let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.phase, "dump");
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit");
    assert_eq!(fx.world().dump_count, 1, "the dump must not repeat");
    assert_eq!(fx.world().restore_count, 1);
}

#[tokio::test]
async fn resume_after_a_crash_during_the_restore_swaps_once() {
    let fx = Fixture::new();
    // Сбой после завершённого pg_restore в служебную базу, до проверки и обмена имён.
    let crashed = fx
        .crash(
            AdoptPhase::Run,
            Arc::new(|_, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["exec", "-T", "postgres", "psql"])
                    && stdin(cmd).contains("from installation")
            }),
        )
        .await;
    assert!(crashed, "the crash must happen after the restore");
    let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(rec.phase, "restore");
    assert!(!rec.details.adopt.restore_marker.as_ref().unwrap().is_file());
    let report = fx.run(AdoptPhase::Run).await;
    assert_eq!(report.record.phase, "awaiting_admit");
    assert_eq!(fx.world().dump_count, 1);
    assert_eq!(fx.world().restore_count, 1, "the restore must not repeat");
}

// ---- admit и abort --------------------------------------------------------------------

#[tokio::test]
async fn admit_publishes_grpc_and_disables_native_units() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    assert!(fx.world().compose_hub.is_some());
    let report = fx.run(AdoptPhase::Admit).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(report.record.result, Some(OpResult::Done));
    assert_eq!(report.record.traffic, Traffic::Admitted);
    let ev = fx.events();
    let public = pos(&ev, "compose up hub 1.7.0 public");
    let disable_hub = pos(&ev, "disable canterlot-hub");
    let disable_pg = pos(&ev, "disable postgresql");
    assert!(public < disable_hub && disable_hub < disable_pg, "{ev:#?}");
    // Обслуживание снято, публичный хаб проверен.
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert!(ev.iter().filter(|e| e.starts_with("probe ok")).count() >= 2);
    assert!(!fx.world().native_hub);
}

#[tokio::test]
async fn admit_that_cannot_disable_is_forward_only_and_retries() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.world().fail.insert("disable");
    let err = fx.run_err(AdoptPhase::Admit).await;
    assert!(err.to_string().contains("admitted"), "{err}");
    // Трафик уже допущен: откат после admit запрещён.
    let err = fx.run_err(AdoptPhase::Abort).await;
    assert!(matches!(err, CtlError::ForwardOnly), "{err}");
    // Повтор доводит выключение нативных юнитов.
    let report = fx.run(AdoptPhase::Admit).await;
    assert!(report.succeeded(), "{report}");
    assert_eq!(report.record.result, Some(OpResult::Done));
    assert!(!fx.world().native_hub);
}

#[tokio::test]
async fn abort_before_admit_restores_the_native_units() {
    let fx = Fixture::new();
    let before = fx.run(AdoptPhase::Run).await;
    let report = fx.run(AdoptPhase::Abort).await;
    assert!(report.succeeded(), "{report}");
    assert!(matches!(
        report.record.result,
        Some(OpResult::Aborted { .. })
    ));
    assert_eq!(report.record.traffic, Traffic::Admitted);
    assert_eq!(
        report.record.db_identity,
        before.record.details.adopt.source_identity
    );
    let ev = fx.events();
    let down = pos(&ev, "compose down");
    let start = pos(&ev, "start native hub");
    assert!(down < start, "{ev:#?}");
    assert!(fx.world().native_hub);
    assert!(!web::maintenance_flag(&fx.layout).exists());
}

#[tokio::test]
async fn abort_after_admit_refuses_as_forward_only() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Run).await;
    fx.run(AdoptPhase::Admit).await;
    let err = fx.run_err(AdoptPhase::Abort).await;
    assert!(matches!(err, CtlError::ForwardOnly), "{err}");
    // Повторный перенос после admit запрещён: установка уже в compose.
    let err = fx.run_err(AdoptPhase::Run).await;
    assert!(matches!(err, CtlError::AlreadyAdopted), "{err}");
}

#[tokio::test]
async fn resume_after_a_crash_at_any_phase_does_not_repeat_the_move() {
    // Фаза, на которой «умирает» процесс, и признак команды этой фазы.
    type CrashFn = Arc<dyn Fn(&World, &Cmd) -> bool + Send + Sync>;
    let cases: [(&str, CrashFn); 4] = [
        (
            "postgres",
            Arc::new(|_, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["up"])
                    && cmd.args.last().map(String::as_str) == Some("postgres")
            }),
        ),
        (
            "identity",
            Arc::new(|_, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["exec", "-T", "postgres", "psql"])
                    && arg_after(cmd, "-d").as_deref() == Some("canterlot")
                    && stdin(cmd).contains("from installation")
            }),
        ),
        (
            "probe",
            Arc::new(|_, cmd: &Cmd| {
                cmd.program == "docker"
                    && has(cmd, &["up"])
                    && cmd.args.last().map(String::as_str) == Some("hub")
                    && cmd.args.iter().any(|a| a.ends_with("compose.fenced.yaml"))
            }),
        ),
        (
            "switchback",
            Arc::new(|world: &World, cmd: &Cmd| {
                cmd.program == "systemctl"
                    && has(cmd, &["is-enabled"])
                    && world.events.iter().any(|e| e.starts_with("probe ok"))
            }),
        ),
    ];
    for (phase, pred) in cases {
        let fx = Fixture::new();
        let crashed = fx.crash(AdoptPhase::Run, pred).await;
        assert!(crashed, "{phase}: the crash must happen");
        let rec = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
        assert_eq!(rec.phase, phase);
        let report = fx.run(AdoptPhase::Run).await;
        assert_eq!(report.record.phase, "awaiting_admit", "{phase}: {report}");
        assert_eq!(fx.world().dump_count, 1, "{phase}: dump must not repeat");
        assert_eq!(
            fx.world().restore_count,
            1,
            "{phase}: restore must not repeat"
        );
    }
}

#[tokio::test]
async fn purge_never_removes_paths_adopted_from_the_native_install() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let (removed, manual) = canterlot_ctl::uninstall::purge(&fx.layout, &state);
    let opt = fx.layout.root.join("opt/canterlot");
    assert!(!removed.iter().any(|p| p.starts_with(&opt)), "{removed:?}");
    assert!(
        manual
            .iter()
            .any(|item| item.path.starts_with(&opt) && item.reason.contains("adopted")),
        "{manual:?}"
    );
    // Нативное дерево и данные целы.
    assert!(
        opt.join("releases/0123456789ab/bin/canterlot-hub")
            .is_file()
    );
    assert!(
        fx.layout
            .root
            .join("etc/canterlot/attachments/file.bin")
            .is_file()
    );
}

#[tokio::test]
async fn status_reports_the_pending_operation() {
    let fx = Fixture::new();
    fx.run(AdoptPhase::Prepare).await;
    let report = fx.run(AdoptPhase::Status).await;
    assert_eq!(report.record.kind, OpKind::Adopt);
    assert_eq!(report.record.phase, "fence");
    assert!(report.next.is_empty());
}
