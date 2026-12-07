//! Поддельный `docker` и общие заготовки для тестов обновления.
//!
//! Настоящий Docker в тестах не вызывается ни разу: `Docker` направляется на скрипт,
//! который записывает argv, cwd и HOME каждого вызова и отдаёт заранее заданный ответ.

#![allow(dead_code)]

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use canterlot_ctl::{
    release::ReleaseSource,
    updater::docker::{CommandOutput, Docker},
};
use serde_json::json;
use sha2::Digest;

/// Ответ поддельного CLI на один вызов.
#[derive(Clone, Debug, Default)]
pub struct FakeOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
    /// Сколько секунд «работает» команда: нужно для проверки таймаута.
    pub delay: f64,
    /// Файлы, которые команда создаёт до ответа: ими helper сообщает о готовности.
    pub writes: Vec<(PathBuf, String)>,
    /// Сколько раз ответ можно выдать; `None` — без предела.
    pub times: Option<u32>,
    /// Файл блокировки, который в этот момент обязан быть занят (`serve` держит flock).
    pub lock_busy: Option<PathBuf>,
    /// `compose config` без базового compose.yaml отвергается, как настоящий Compose.
    pub compose_config_requires_base: bool,
    /// Ждать появления файла: так тест держит `pull` до ответа `/apply`.
    pub wait_for: Option<PathBuf>,
}

impl FakeOutput {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            status: 0,
            stdout: stdout.into(),
            ..Self::default()
        }
    }

    pub fn fail(status: i32, stderr: impl Into<String>) -> Self {
        Self {
            status,
            stderr: stderr.into(),
            ..Self::default()
        }
    }

    pub fn delayed(mut self, seconds: f64) -> Self {
        self.delay = seconds;
        self
    }

    pub fn writing(mut self, path: impl Into<PathBuf>, content: impl Into<String>) -> Self {
        self.writes.push((path.into(), content.into()));
        self
    }

    pub fn times(mut self, times: u32) -> Self {
        self.times = Some(times);
        self
    }

    pub fn lock_busy(mut self, path: impl Into<PathBuf>) -> Self {
        self.lock_busy = Some(path.into());
        self
    }

    pub fn compose_config_requires_base(mut self) -> Self {
        self.compose_config_requires_base = true;
        self
    }

    pub fn wait_for(mut self, path: impl Into<PathBuf>) -> Self {
        self.wait_for = Some(path.into());
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub argv: Vec<String>,
    pub cwd: String,
    pub home: Option<String>,
    pub compose_project: Option<String>,
}

struct Script {
    argv_prefix: Vec<String>,
    contains: Vec<String>,
    output: FakeOutput,
}

struct Shared {
    script: Vec<Script>,
    calls: Vec<Call>,
}

/// Заглушка CLI: каждый ответ выбирается по префиксу argv, первый подходящий.
pub struct FakeDocker {
    dir: tempfile::TempDir,
    program: PathBuf,
    shared: Arc<Mutex<Shared>>,
}

impl FakeDocker {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("docker");
        std::fs::write(&program, SHIM).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let shared = Arc::new(Mutex::new(Shared {
            script: Vec::new(),
            calls: Vec::new(),
        }));
        let fake = Self {
            dir,
            program,
            shared,
        };
        fake.write_script();
        fake
    }

    pub fn docker(&self) -> Docker {
        Docker::new(&self.program)
    }

    pub fn on(&self, argv_prefix: &[&str], output: FakeOutput) {
        {
            let mut shared = self.shared.lock().unwrap();
            shared.script.push(Script {
                argv_prefix: argv_prefix.iter().map(|s| (*s).into()).collect(),
                contains: Vec::new(),
                output,
            });
        }
        self.write_script();
    }

    /// Ответ, который выбирается по вхождению подстрок в argv: у compose переменная
    /// середина (`-p`, `-f`), поэтому префикса мало.
    pub fn on_containing(&self, contains: &[&str], output: FakeOutput) {
        {
            let mut shared = self.shared.lock().unwrap();
            shared.script.push(Script {
                argv_prefix: vec!["compose".into()],
                contains: contains.iter().map(|s| (*s).into()).collect(),
                output,
            });
        }
        self.write_script();
    }

    /// Ответ по умолчанию для любого не заскриптованного вызова.
    pub fn any(&self, output: FakeOutput) {
        self.on(&[], output);
    }

    fn write_script(&self) {
        let entries: Vec<_> = {
            let shared = self.shared.lock().unwrap();
            shared
                .script
                .iter()
                .map(|script| {
                    json!({
                        "argv": script.argv_prefix,
                        "contains": script.contains,
                        "status": script.output.status,
                        "stdout": script.output.stdout,
                        "stderr": script.output.stderr,
                        "delay": script.output.delay,
                        "times": script.output.times,
                        "lock_busy": script.output.lock_busy.as_ref().map(|p| p.display().to_string()),
                        "compose_config_requires_base": script.output.compose_config_requires_base,
                        "wait_for": script.output.wait_for.as_ref().map(|p| p.display().to_string()),
                        "writes": script.output.writes.iter().map(|(path, content)| json!({
                            "path": path.display().to_string(),
                            "content": content,
                        })).collect::<Vec<_>>(),
                    })
                })
                .collect()
        };
        std::fs::write(
            self.dir.path().join("script.json"),
            serde_json::to_vec(&entries).unwrap(),
        )
        .unwrap();
    }

    pub fn calls(&self) -> Vec<Call> {
        let path = self.dir.path().join("calls.jsonl");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .map(|value| Call {
                argv: value["argv"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|v| v.as_str().unwrap_or_default().to_owned())
                            .collect()
                    })
                    .unwrap_or_default(),
                cwd: value["cwd"].as_str().unwrap_or_default().to_owned(),
                home: value["home"].as_str().map(str::to_owned),
                compose_project: value["compose_project"].as_str().map(str::to_owned),
            })
            .collect()
    }

    pub fn calls_starting(&self, prefix: &[&str]) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| {
                call.argv
                    .starts_with(&prefix.iter().map(|s| (*s).into()).collect::<Vec<String>>())
            })
            .collect()
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }
}

impl Default for FakeDocker {
    fn default() -> Self {
        Self::new()
    }
}

/// Скрипт читает `script.json` (список ответов) и `calls.jsonl` (журнал) рядом с собой.
const SHIM: &str = r#"#!/usr/bin/env python3
import json, os, sys, time
root = os.path.dirname(os.path.abspath(__file__))
argv = sys.argv[1:]
call = {
    "argv": argv,
    "cwd": os.getcwd(),
    "home": os.environ.get("HOME"),
    "compose_project": os.environ.get("COMPOSE_PROJECT_NAME"),
}
with open(os.path.join(root, "calls.jsonl"), "a") as f:
    f.write(json.dumps(call) + "\n")
try:
    with open(os.path.join(root, "script.json")) as f:
        script = json.load(f)
except FileNotFoundError:
    script = []
try:
    with open(os.path.join(root, "counts.json")) as f:
        counts = json.load(f)
except FileNotFoundError:
    counts = {}
entry = None
for index, candidate in enumerate(script):
    prefix = candidate.get("argv", [])
    if argv[:len(prefix)] != prefix:
        continue
    if any(token not in argv for token in candidate.get("contains", [])):
        continue
    limit = candidate.get("times")
    used = counts.get(str(index), 0)
    if limit is not None and used >= limit:
        continue
    counts[str(index)] = used + 1
    with open(os.path.join(root, "counts.json"), "w") as f:
        json.dump(counts, f)
    entry = candidate
    break
if entry is None:
    sys.stderr.write("fake docker: no scripted response for %s\n" % " ".join(argv))
    sys.exit(127)
if entry.get("compose_config_requires_base"):
    files = [argv[i + 1] for i, arg in enumerate(argv[:-1]) if arg == "-f"]
    bases = [os.path.basename(path) for path in files]
    if "compose.yaml" not in bases:
        sys.stderr.write("service \"hub\" has neither an image nor a build context specified\n")
        sys.exit(1)
if entry.get("lock_busy"):
    import fcntl
    probe = open(entry["lock_busy"], "w")
    try:
        fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        pass
    else:
        sys.stderr.write("expected the state lock to be held\n")
        sys.exit(9)
if entry.get("wait_for"):
    marker = entry["wait_for"]
    for _ in range(600):
        if os.path.exists(marker):
            break
        time.sleep(0.01)
    else:
        sys.stderr.write("fake docker: marker did not appear\n")
        sys.exit(12)
if entry.get("delay"):
    time.sleep(entry["delay"])
for write in entry.get("writes", []):
    path = write["path"]
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(write["content"])
if entry.get("stdout"):
    sys.stdout.write(entry["stdout"])
if entry.get("stderr"):
    sys.stderr.write(entry["stderr"])
sys.exit(entry.get("status", 0))
"#;

pub fn release_source(base: &str) -> ReleaseSource {
    ReleaseSource {
        api_base: format!("{base}/").parse().unwrap(),
        download_base: format!("{base}/").parse().unwrap(),
        repo: "Fenicu/canterlot".into(),
    }
}

/// Записи `SHA256SUMS` для набора файлов.
pub fn sums(files: &[(&str, &[u8])]) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    for (name, bytes) in files {
        let digest = sha2::Sha256::digest(bytes);
        let mut hex = String::new();
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        let _ = writeln!(text, "{hex}  {name}");
    }
    text
}

pub fn btreemap(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

pub fn command_output(output: FakeOutput) -> CommandOutput {
    CommandOutput {
        status: output.status,
        stdout: output.stdout,
        stderr: output.stderr,
    }
}

use axum::{
    Router,
    extract::State,
    http::{StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::get,
};

#[derive(Default)]
struct ReleaseState {
    bodies: Mutex<BTreeMap<String, Vec<u8>>>,
    failing: Mutex<Option<String>>,
    hits: Mutex<Vec<String>>,
}

/// Локальный сервер выпуска: `/<repo>/releases/download/v<V>/<name>`.
pub struct ReleaseServer {
    pub source: ReleaseSource,
    state: Arc<ReleaseState>,
    task: tokio::task::JoinHandle<()>,
}

impl ReleaseServer {
    pub async fn start(version: &str, files: &[(&str, Vec<u8>)]) -> Self {
        Self::start_inner(version, files, true).await
    }

    /// Выпуск без `SHA256SUMS`: так выглядит запрос к несуществующему выпуску.
    pub async fn start_without_sums(version: &str, files: &[(&str, Vec<u8>)]) -> Self {
        Self::start_inner(version, files, false).await
    }

    async fn start_inner(_version: &str, files: &[(&str, Vec<u8>)], write_sums: bool) -> Self {
        let mut bodies = BTreeMap::new();
        for (name, body) in files {
            bodies.insert((*name).to_owned(), body.clone());
        }
        if write_sums && !bodies.contains_key("SHA256SUMS") {
            let refs: Vec<(&str, &[u8])> = files.iter().map(|(n, b)| (*n, b.as_slice())).collect();
            bodies.insert("SHA256SUMS".into(), sums(&refs).into_bytes());
        }
        let state = Arc::new(ReleaseState {
            bodies: Mutex::new(bodies),
            failing: Mutex::new(None),
            hits: Mutex::new(Vec::new()),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(get(serve_release))
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            source: ReleaseSource {
                api_base: format!("http://{addr}/").parse().unwrap(),
                download_base: format!("http://{addr}/").parse().unwrap(),
                repo: "Fenicu/canterlot".into(),
            },
            state,
            task,
        }
    }

    pub fn fail_on(&self, name: &str) {
        *self.state.failing.lock().unwrap() = Some(name.to_owned());
    }

    pub fn hits(&self) -> Vec<String> {
        self.state.hits.lock().unwrap().clone()
    }

    pub fn stop(&self) {
        self.task.abort();
    }
}

impl Drop for ReleaseServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_release(State(state): State<Arc<ReleaseState>>, uri: Uri) -> Response {
    let path = uri.path().to_owned();
    state.hits.lock().unwrap().push(path.clone());
    let name = path.rsplit('/').next().unwrap_or("").to_owned();
    if state.failing.lock().unwrap().as_deref() == Some(name.as_str()) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    match state.bodies.lock().unwrap().get(&name).cloned() {
        Some(bytes) => bytes.into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Один HTTP/1.1 запрос через сокет; ответ — код и тело.
pub async fn unix_request(path: &Path, method: &str, body: Option<&str>) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::UnixStream::connect(path).await.unwrap();
    let body = body.unwrap_or("");
    let request = format!(
        "{method} {} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        if method == "GET" { "/status" } else { "/apply" },
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let text = String::from_utf8_lossy(&response).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_owned())
        .unwrap_or_default();
    (status, body)
}
