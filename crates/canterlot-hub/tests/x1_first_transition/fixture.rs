use std::{
    env, fs, io,
    net::{Ipv4Addr, SocketAddr, TcpListener},
    os::unix::{fs::MetadataExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};

use canterlot_dbtools::{DumpTools, dump_verified};
use reqwest::{Client, Method, RequestBuilder, Response};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdout, Command},
    time::timeout,
};
use uuid::Uuid;

const PG_URL: &str = "postgres://canterlot@127.0.0.1:55685";
pub const WAIT: Duration = Duration::from_secs(30);
const SESSION_TOKEN: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const ORIGIN: &str = "https://x1.example.com";

pub struct Rig {
    root: tempfile::TempDir,
    evidence: PathBuf,
    binary: PathBuf,
    pg: PgPool,
    system_id: String,
}

impl Rig {
    pub async fn new() -> Self {
        assert_ne!(
            rustix::process::getuid().as_raw(),
            0,
            "X1 requires a nonroot container"
        );
        let interfaces: Vec<_> = fs::read_dir("/sys/class/net")
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(interfaces, ["lo"], "X1 requires a loopback-only namespace");
        let pgdata = fs::canonicalize(env::var_os("X1_PGDATA").expect("X1_PGDATA")).unwrap();
        assert!(pgdata.starts_with("/tmp") && pgdata.join("PG_VERSION").is_file());
        let evidence = PathBuf::from(env::var_os("X1_EVIDENCE").expect("X1_EVIDENCE"));
        fs::create_dir(&evidence).expect("a new evidence directory is required");
        let binary = fs::canonicalize(env::var_os("X1_OLD_HUB").expect("X1_OLD_HUB")).unwrap();
        let pg = connect(&format!("{PG_URL}/postgres")).await;
        let (data_directory, system_id, version, port): (String, String, i32, i32) =
            sqlx::query_as(
                "select current_setting('data_directory'), system_identifier::text,
                        current_setting('server_version_num')::int, inet_server_port()
                   from pg_control_system()",
            )
            .fetch_one(&pg)
            .await
            .unwrap();
        assert_eq!(Path::new(&data_directory), pgdata);
        assert_eq!(version / 10000, 18);
        assert_eq!(port, 55685);
        let names: Vec<String> =
            sqlx::query_scalar("select datname from pg_database order by datname")
                .fetch_all(&pg)
                .await
                .unwrap();
        assert_eq!(names, ["postgres", "template0", "template1"]);
        let rig = Self {
            root: tempfile::tempdir().unwrap(),
            evidence,
            binary,
            pg,
            system_id,
        };
        let product = checked(
            Command::new(&rig.binary)
                .arg("--version")
                .output()
                .await
                .unwrap(),
        );
        assert_eq!(
            String::from_utf8_lossy(&product.stdout).trim(),
            "canterlot-hub 1.78.1"
        );
        rig.record(
            "isolation",
            &json!({
                "interface": "lo", "uid": rustix::process::getuid().as_raw(),
                "product_version": String::from_utf8_lossy(&product.stdout).trim(),
                "postgres_version_num": version, "data_directory": pgdata,
                "system_id": rig.system_id, "port": port, "initial_databases": names,
            }),
        );
        let ca = canterlot_pki::new_ca().unwrap();
        let (cert, key) =
            canterlot_pki::issue_hub_cert(&ca, &[Ipv4Addr::LOCALHOST.to_string()]).unwrap();
        fs::write(rig.root.path().join("tls.crt"), cert).unwrap();
        fs::write(rig.root.path().join("tls.key"), key).unwrap();
        fs::write(rig.root.path().join("gotify-key"), "x1-synthetic-receiver").unwrap();
        rig
    }

    pub fn record(&self, name: &str, value: &Value) {
        let path = self.evidence.join(format!("{name}.json"));
        let mut file = fs::File::create_new(path).unwrap();
        serde_json::to_writer_pretty(&mut file, value).unwrap();
        file.sync_all().unwrap();
        println!("{name} {value}");
    }

    pub async fn side(&self, role: &str) -> Side {
        let path = self.root.path().join(role);
        fs::create_dir(&path).unwrap();
        let blobs = path.join("attachments");
        fs::create_dir(&blobs).unwrap();
        let root = fs::metadata(&blobs).unwrap();
        let name = format!("x1_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "create database {name} template template0"
        )))
        .execute(&self.pg)
        .await
        .unwrap();
        let url = format!("{PG_URL}/{name}");
        let db = connect(&url).await;
        let (actual, oid, system_id): (String, i64, String) = sqlx::query_as(
            "select current_database()::text, oid::bigint, system_identifier::text
               from pg_database, pg_control_system() where datname = current_database()",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(actual, name);
        assert_eq!(system_id, self.system_id);
        let tables: i64 =
            sqlx::query_scalar("select count(*) from pg_tables where schemaname = 'public'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(tables, 0, "restore destination must be fresh");
        fs::write(path.join("database-url"), &url).unwrap();
        self.record(
            role,
            &json!({
                "database": name, "oid": oid, "system_id": system_id,
                "root": path, "blob_device": root.dev(), "blob_inode": root.ino(),
            }),
        );
        Side {
            role: role.to_owned(),
            path,
            url,
            db,
            oid,
            root_identity: (root.dev(), root.ino()),
            binary: self.binary.clone(),
            evidence: self.evidence.clone(),
        }
    }

    pub async fn archive(&self, source: &Side, snapshot: &str) -> PathBuf {
        let tools = PgDump {
            source: &source.url,
            snapshot,
        };
        let path = self.root.path().join("source.dump");
        dump_verified(&tools, &path).await.unwrap();
        assert!(!canterlot_dbtools::partial_path(&path).exists());
        let bytes = fs::read(&path).unwrap();
        assert!(bytes.starts_with(b"PGDMP"));
        self.record(
            "archive",
            &json!({
                "format": "pg_dump -Fc", "exported_snapshot": snapshot,
                "verification": ["pg_restore --list", "pg_restore -f /dev/null"],
                "size": bytes.len(), "sha256": sha(&bytes),
            }),
        );
        path
    }

    pub async fn receiver(&self) -> Receiver {
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/x1_first_transition/receiver.py");
        let journal = self.evidence.join("receiver.jsonl");
        let log = fs::File::create_new(self.evidence.join("receiver.stderr")).unwrap();
        let mut child = Command::new("python3")
            .arg("-I")
            .arg(script)
            .arg(&journal)
            .current_dir(self.root.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let port = line(&mut lines)
            .await
            .expect("receiver startup")
            .parse()
            .unwrap();
        Receiver {
            child,
            lines,
            journal,
            port,
        }
    }
}

pub struct Side {
    role: String,
    path: PathBuf,
    url: String,
    pub db: PgPool,
    pub oid: i64,
    pub root_identity: (u64, u64),
    binary: PathBuf,
    evidence: PathBuf,
}

impl Side {
    pub fn manifest(&self) -> PathBuf {
        self.path.join("installation.toml")
    }

    pub fn blob(&self, id: Uuid) -> PathBuf {
        let name = id.to_string();
        self.path
            .join("attachments/blobs")
            .join(&name[name.len() - 2..])
            .join(name)
    }

    pub async fn restore(&self, source: &Side, archive: &Path, ids: &[Uuid]) {
        assert_ne!(self.oid, source.oid);
        assert_ne!(self.root_identity, source.root_identity);
        let restored = Command::new("pg_restore")
            .args([
                "--no-password",
                "--single-transaction",
                "--dbname",
                &self.url,
            ])
            .arg(archive)
            .output()
            .await
            .unwrap();
        let log = self
            .evidence
            .join(format!("{}.pg_restore.stderr", self.role));
        fs::write(log, &restored.stderr).unwrap();
        checked(restored);
        fs::copy(source.manifest(), self.manifest()).unwrap();
        for id in ids {
            let from = source.blob(*id);
            let to = self.blob(*id);
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            assert!(!to.exists());
            fs::copy(&from, &to).unwrap();
            assert_ne!(
                fs::metadata(&from).unwrap().ino(),
                fs::metadata(&to).unwrap().ino()
            );
            assert_eq!(fs::read(from).unwrap(), fs::read(to).unwrap());
        }
    }

    pub fn config(&self, http: SocketAddr, gotify: Option<&str>, gc_grace: &str) -> HubConfig {
        let common = self.path.parent().unwrap();
        let path = self.path.join("hub.toml");
        let mut text = format!(
            r#"database_url_file = "database-url"
grpc_listen = "127.0.0.1:0"
tls_cert = "{}/tls.crt"
tls_key = "{}/tls.key"
manifest = "installation.toml"

[http]
listen = "{http}"
trusted_proxies = ["127.0.0.1/32"]
owner_login = "x1-owner"
allowed_origins = ["{ORIGIN}"]

[attachments]
blob_dir = "attachments"
gc_grace = "{gc_grace}"
gc_interval = "100ms"

[provider_status]
enabled = false

[updates]
check = false

[deployment]
kind = "compose"
started_file = "started"
"#,
            common.display(),
            common.display(),
        );
        if let Some(endpoint) = gotify {
            text.push_str(&format!(
                "\n[notify.gotify]\nurl = \"{endpoint}\"\ntoken_file = \"{}/gotify-key\"\n",
                common.display(),
            ));
        }
        fs::write(&path, text).unwrap();
        HubConfig {
            side: self.role.clone(),
            path,
            listen: http,
            binary: self.binary.clone(),
            evidence: self.evidence.clone(),
        }
    }
}

pub struct HubConfig {
    side: String,
    path: PathBuf,
    listen: SocketAddr,
    binary: PathBuf,
    evidence: PathBuf,
}

impl HubConfig {
    fn command(&self, name: &str) -> Command {
        let mut command = Command::new(&self.binary);
        let profile = self.path.parent().unwrap();
        command
            .args([name, "--config"])
            .arg(&self.path)
            .env_clear()
            .env("HOME", profile)
            .env("TMPDIR", "/tmp")
            .current_dir(profile)
            .kill_on_drop(true);
        command
    }

    pub async fn run(&self, name: &str) -> Output {
        let output = timeout(WAIT, self.command(name).output())
            .await
            .unwrap()
            .unwrap();
        let mut bytes = output.stdout.clone();
        bytes.extend_from_slice(&output.stderr);
        fs::write(
            self.evidence.join(format!("{}-{name}.log", self.side)),
            bytes,
        )
        .unwrap();
        output
    }

    pub fn start(&self) -> Hub {
        let mut child = self
            .command("serve")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let mut incoming = BufReader::new(stderr).lines();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut log = std::io::LineWriter::new(
            fs::File::create_new(self.evidence.join(format!("{}-serve.log", self.side))).unwrap(),
        );
        let writer = tokio::spawn(async move {
            use io::Write as _;
            while let Some(line) = incoming.next_line().await.unwrap() {
                writeln!(log, "{line}").unwrap();
                let _ = tx.send(line);
            }
        });
        Hub {
            child,
            rx,
            writer,
            seen: Vec::new(),
        }
    }

    pub fn api(&self) -> Api {
        Api {
            client: canterlot_hub::tls::client_builder()
                .no_proxy()
                .timeout(WAIT)
                .build()
                .unwrap(),
            base: format!("http://{}", self.listen),
        }
    }
}

pub struct Hub {
    child: Child,
    rx: tokio::sync::mpsc::UnboundedReceiver<String>,
    writer: tokio::task::JoinHandle<()>,
    seen: Vec<String>,
}

impl Hub {
    pub async fn signal(&mut self, kind: &str, field: &str) {
        let matches = |line: &String| line.contains(kind) && line.contains(field);
        if let Some(index) = self.seen.iter().position(matches) {
            self.seen.swap_remove(index);
            return;
        }
        timeout(WAIT, async {
            while let Some(line) = self.rx.recv().await {
                if matches(&line) {
                    return;
                }
                self.seen.push(line);
            }
            panic!("hub exited before {kind} {field}");
        })
        .await
        .unwrap_or_else(|_| panic!("hub did not report {kind} {field}"));
    }

    pub async fn stop(mut self, crash: bool) {
        if crash {
            self.child.start_kill().unwrap();
        } else {
            let pid = self.child.id().unwrap().try_into().unwrap();
            rustix::process::kill_process(
                rustix::process::Pid::from_raw(pid).unwrap(),
                rustix::process::Signal::TERM,
            )
            .unwrap();
        }
        let status = timeout(WAIT, self.child.wait()).await.unwrap().unwrap();
        self.writer.await.unwrap();
        if crash {
            assert_eq!(status.signal(), Some(9));
        } else {
            assert!(status.success(), "hub failed to stop: {status}");
        }
    }
}

pub struct Api {
    client: Client,
    base: String,
}

impl Api {
    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.base))
            .header(
                "Cookie",
                format!("__Host-canterlot_session={SESSION_TOKEN}"),
            )
            .header("Origin", ORIGIN)
            .header("X-Canterlot-Client", "1")
    }

    pub async fn view(&self, path: &str, status: u16) -> Value {
        self.request(Method::GET, path)
            .send()
            .await
            .unwrap()
            .checked(status)
            .await
            .json()
            .await
            .unwrap()
    }
}

pub async fn read_attachment(api: &Api, id: Uuid, bytes: &[u8]) {
    let response = api
        .request(Method::GET, &format!("/api/v1/attachments/{id}/content"))
        .send()
        .await
        .unwrap()
        .checked(200)
        .await;
    assert_eq!(
        response.headers()["etag"].to_str().unwrap(),
        format!("\"{}\"", sha(bytes))
    );
    assert_eq!(response.bytes().await.unwrap().as_ref(), bytes);
}

pub fn seed_session_hash() -> Vec<u8> {
    Sha256::digest(format!("session\0{SESSION_TOKEN}")).to_vec()
}

pub trait CheckHttp {
    async fn checked(self, status: u16) -> Response;
}

impl CheckHttp for Response {
    async fn checked(self, status: u16) -> Response {
        if self.status().as_u16() != status {
            let actual = self.status();
            let url = self.url().clone();
            let body = self.text().await.unwrap();
            panic!("expected HTTP {status}, got {actual} for {url}: {body}");
        }
        self
    }
}

pub struct Receiver {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
    journal: PathBuf,
    port: u16,
}

impl Receiver {
    pub fn endpoint(&self, label: &str) -> String {
        format!("http://127.0.0.1:{}/{label}", self.port)
    }

    pub async fn received(&mut self) -> Value {
        serde_json::from_str(&line(&mut self.lines).await.expect("missing receipt")).unwrap()
    }

    pub async fn abandon_reply(&mut self) {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"x")
            .await
            .unwrap();
    }

    pub fn journal(&self) -> Vec<Value> {
        fs::read_to_string(&self.journal)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    pub async fn stop(mut self) {
        self.child.kill().await.unwrap();
    }
}

async fn line<R: tokio::io::AsyncBufRead + Unpin>(lines: &mut Lines<R>) -> Option<String> {
    timeout(WAIT, lines.next_line()).await.unwrap().unwrap()
}

async fn connect(url: &str) -> PgPool {
    PgPoolOptions::new()
        .max_connections(4)
        .acquire_timeout(WAIT)
        .connect(url)
        .await
        .unwrap()
}

pub fn checked(output: Output) -> Output {
    assert!(
        output.status.success(),
        "command failed {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

pub fn reserve_http() -> TcpListener {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()
}

pub fn http_addr() -> SocketAddr {
    reserve_http().local_addr().unwrap()
}

pub fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct PgDump<'a> {
    source: &'a str,
    snapshot: &'a str,
}

async fn pg_result(command: &mut Command) -> io::Result<Vec<u8>> {
    let result = command.kill_on_drop(true).output().await?;
    if result.status.success() {
        Ok(result.stdout)
    } else {
        Err(io::Error::other(
            String::from_utf8_lossy(&result.stderr).into_owned(),
        ))
    }
}

#[async_trait::async_trait]
impl DumpTools for PgDump<'_> {
    type Error = io::Error;

    async fn dump(&self, archive: &Path) -> io::Result<()> {
        pg_result(
            Command::new("pg_dump")
                .args([
                    "--no-password",
                    "-Fc",
                    "--dbname",
                    self.source,
                    "--snapshot",
                    self.snapshot,
                    "-f",
                ])
                .arg(archive),
        )
        .await?;
        Ok(())
    }

    async fn list(&self, archive: &Path) -> io::Result<Vec<u8>> {
        pg_result(Command::new("pg_restore").arg("--list").arg(archive)).await
    }

    async fn read(&self, archive: &Path) -> io::Result<()> {
        pg_result(
            Command::new("pg_restore")
                .args(["-f", "/dev/null"])
                .arg(archive),
        )
        .await?;
        Ok(())
    }

    fn without_migrations(&self) -> io::Error {
        io::Error::other("missing hub migrations in PostgreSQL dump")
    }
}
