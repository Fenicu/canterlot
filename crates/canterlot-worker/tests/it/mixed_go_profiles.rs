#![forbid(unsafe_code)]

//! L2: смешанный сценарий A/B на настоящих Pi 1.10.0 и OpenCode 2.6.3.
//! Только синтетический loopback-макет, без реальных аккаунтов и провайдеров.
//! Запуск: `cargo test --locked -p canterlot-worker --features opencode-live,pi-live
//! --test it mixed_go_profiles:: -- --ignored --test-threads=1`.

use canterlot_proto::worker::{
    ipc::{
        Attach, ControlToSupervisor, Deliver, GoDeliver, GoStart as IpcGoStart, ShipFrom, SjAck,
        StartCli, StopRequest, SupervisorToControl, control_to_supervisor as down,
        supervisor_to_control as up,
    },
    v1::{
        Command, ContentBlock, DeliverInput, GoExecutionBinding, GoInput, GoPricing, GoStart,
        Instructions, RunEnd, StartExecution, TextBlock, command::Kind, content_block,
        record_body::Body,
    },
};
use canterlot_worker::{
    adapter::opencode::process::DataLayout,
    go_profiles::{GoProfileError, GoProfiles, PublicProfile},
    supervisor::ipc::{read_message, write_message},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    os::fd::AsFd as _,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream, UnixStream},
    process::Child,
    sync::{mpsc, watch},
    time::timeout,
};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(150);
const MODEL: &str = "opencode-go/deepseek-v4.1-flash";
const MODEL_ID: &str = "deepseek-v4.1-flash";
const KEY_A: &str = "SYNTHETIC-MIX466-KEY-ALPHA-0001";
const KEY_B: &str = "SYNTHETIC-MIX466-KEY-BETA-0002";
const KEY_B_ROTATED: &str = "SYNTHETIC-MIX466-KEY-BETA-ROTATED-0003";
const KEY_A_ROTATED: &str = "SYNTHETIC-MIX466-KEY-ALPHA-ROTATED-0004";
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const TMPFS_MAGIC: i64 = 0x0102_1994;

const MARKERS: [&str; 12] = [
    "MIX466-A-PI-ONE",
    "MIX466-A-OC-ONE",
    "MIX466-B-PI-ONE",
    "MIX466-A-PI-TWO",
    "MIX466-A-OC-TWO",
    "MIX466-B-PI-TWO",
    "MIX466-A-PI-THREE",
    "MIX466-A-OC-THREE",
    "MIX466-B-PI-THREE",
    "MIX466-B-PI-FOUR",
    "MIX466-B-PI-FIVE",
    "MIX466-B-PI-SIX",
];
const MARKER_COUNT: usize = MARKERS.len();

const A_PI_ONE: usize = 0;
const A_OC_ONE: usize = 1;
const B_PI_ONE: usize = 2;
const A_PI_TWO: usize = 3;
const A_OC_TWO: usize = 4;
const B_PI_TWO: usize = 5;

fn is_tmpfs(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return false;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    rustix::fs::fstatfs(file.as_fd()).is_ok_and(|stat| stat.f_type == TMPFS_MAGIC)
}

fn require_isolated_runner() {
    assert!(
        std::env::var("CANTERLOT_GO_L2_ISOLATED").ok().as_deref() == Some("1"),
        "CANTERLOT_GO_L2_ISOLATED=1 is required for mixed Go L2 tests"
    );
    assert!(
        rustix::process::geteuid().as_raw() != 0,
        "mixed Go L2 tests must run in a non-root sandbox"
    );
    assert!(
        is_tmpfs(Path::new("/dev/shm")),
        "a private tmpfs /dev/shm is required for mixed Go L2 tests"
    );
    for name in ["CANTERLOT_PI_EXECUTABLE", "CANTERLOT_OPENCODE_BIN"] {
        let path =
            PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("{name} is required")));
        assert!(
            path.is_absolute()
                && std::fs::metadata(&path)
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0),
            "{name} must point to an absolute executable file"
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
enum Identity {
    A,
    B,
    B2,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
enum Endpoint {
    Pi,
    OpenCode,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
struct Arrival {
    identity: Identity,
    endpoint: Endpoint,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BarrierStatus {
    Waiting,
    Ok,
    Failed,
}

struct BarrierState {
    expected: BTreeSet<Arrival>,
    seen: BTreeSet<Arrival>,
    status: BarrierStatus,
    tx: watch::Sender<BarrierStatus>,
}

#[derive(Clone)]
struct RequestRecord {
    identity: Identity,
    endpoint: Endpoint,
    model_ok: bool,
    json_valid: bool,
    marker_counts: [usize; MARKER_COUNT],
}

struct MockState {
    requests: Vec<RequestRecord>,
    barrier: BarrierState,
}

struct MixedMock {
    port: u16,
    state: Arc<Mutex<MockState>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MixedMock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MixedMock {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|_| panic!("bind loopback mock"));
        let port = listener
            .local_addr()
            .unwrap_or_else(|_| panic!("mock local address"))
            .port();
        let (tx, _rx) = watch::channel(BarrierStatus::Ok);
        let state = Arc::new(Mutex::new(MockState {
            requests: Vec::new(),
            barrier: BarrierState {
                expected: BTreeSet::new(),
                seen: BTreeSet::new(),
                status: BarrierStatus::Ok,
                tx,
            },
        }));
        let task = {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    let state = Arc::clone(&state);
                    tokio::spawn(serve(socket, state));
                }
            })
        };
        Self { port, state, task }
    }

    fn arm_barrier(&self, expected: &[Arrival]) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|_| panic!("mock state poisoned"));
        let (tx, _rx) = watch::channel(BarrierStatus::Waiting);
        state.barrier = BarrierState {
            expected: expected.iter().copied().collect(),
            seen: BTreeSet::new(),
            status: BarrierStatus::Waiting,
            tx,
        };
    }

    fn barrier_status(&self) -> BarrierStatus {
        self.state
            .lock()
            .unwrap_or_else(|_| panic!("mock state poisoned"))
            .barrier
            .status
    }

    fn requests(&self) -> Vec<RequestRecord> {
        self.state
            .lock()
            .unwrap_or_else(|_| panic!("mock state poisoned"))
            .requests
            .clone()
    }
}

fn chat_usage() -> Value {
    json!({
        "prompt_tokens": 32,
        "completion_tokens": 8,
        "total_tokens": 40,
        "prompt_tokens_details": {"cached_tokens": 0},
        "completion_tokens_details": {"reasoning_tokens": 0},
    })
}

fn chat_json(model: &str, text: &str) -> String {
    json!({
        "id": "chatcmpl-mix466",
        "object": "chat.completion",
        "created": 1,
        "model": model,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": text},
            "finish_reason": "stop",
        }],
        "usage": chat_usage(),
    })
    .to_string()
}

fn push_chat_frame(out: &mut String, model: &str, delta: Value, finish: Option<&str>, usage: bool) {
    let mut frame = json!({
        "id": "chatcmpl-mix466",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": model,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    });
    if usage {
        frame["usage"] = chat_usage();
    }
    out.push_str("data: ");
    out.push_str(&frame.to_string());
    out.push_str("\n\n");
}

fn chat_sse(model: &str, text: &str) -> String {
    let mut out = String::new();
    push_chat_frame(&mut out, model, json!({"role": "assistant"}), None, false);
    push_chat_frame(&mut out, model, json!({"content": text}), None, false);
    push_chat_frame(&mut out, model, json!({}), Some("stop"), true);
    out.push_str("data: [DONE]\n\n");
    out
}

async fn serve(socket: TcpStream, state: Arc<Mutex<MockState>>) {
    let (read, mut write) = socket.into_split();
    let mut reader = BufReader::new(read);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
        return;
    }
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_owned();
    let mut length = 0usize;
    let mut too_large = false;
    let mut authorization = String::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).await.unwrap_or(0) == 0 {
            return;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                match value.trim().parse::<usize>() {
                    Ok(parsed) if parsed <= MAX_BODY_BYTES => length = parsed,
                    _ => too_large = true,
                }
            } else if name.eq_ignore_ascii_case("authorization") {
                authorization = value.trim().to_owned();
            }
        }
    }
    if too_large {
        let response =
            "HTTP/1.1 413 Payload Too Large\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        let _ = write.write_all(response.as_bytes()).await;
        let _ = write.shutdown().await;
        return;
    }
    let mut body_bytes = vec![0u8; length];
    if reader.read_exact(&mut body_bytes).await.is_err() {
        return;
    }
    let body_text = String::from_utf8_lossy(&body_bytes).into_owned();
    let parsed = serde_json::from_str::<Value>(&body_text);
    let json_valid = parsed.is_ok();
    let body = parsed.unwrap_or(Value::Null);
    let identity = if authorization == format!("Bearer {KEY_A}") {
        Identity::A
    } else if authorization == format!("Bearer {KEY_B}") {
        Identity::B
    } else if authorization == format!("Bearer {KEY_B_ROTATED}") {
        Identity::B2
    } else {
        Identity::Unknown
    };
    let endpoint = match path.as_str() {
        "/v1/chat/completions" => Endpoint::Pi,
        "/go/v1/chat/completions" => Endpoint::OpenCode,
        _ => Endpoint::Other,
    };
    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    let model_ok = model == MODEL_ID || model == MODEL;
    let streaming = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let mut marker_counts = [0usize; MARKER_COUNT];
    for (index, marker) in MARKERS.iter().enumerate() {
        marker_counts[index] = body_text.matches(marker).count();
    }
    let reply_index = marker_counts.iter().position(|count| *count > 0);
    let barrier_rx = {
        let mut shared = state
            .lock()
            .unwrap_or_else(|_| panic!("mock state poisoned"));
        shared.requests.push(RequestRecord {
            identity,
            endpoint,
            model_ok,
            json_valid,
            marker_counts,
        });
        if shared.barrier.status == BarrierStatus::Waiting {
            let arrival = Arrival { identity, endpoint };
            if shared.barrier.expected.contains(&arrival) && shared.barrier.seen.insert(arrival) {
                if shared.barrier.seen == shared.barrier.expected {
                    shared.barrier.status = BarrierStatus::Ok;
                    shared.barrier.tx.send_replace(BarrierStatus::Ok);
                }
            } else {
                shared.barrier.status = BarrierStatus::Failed;
                shared.barrier.tx.send_replace(BarrierStatus::Failed);
            }
            Some(shared.barrier.tx.subscribe())
        } else {
            None
        }
    };
    if let Some(mut rx) = barrier_rx {
        let released = timeout(WAIT, async {
            loop {
                let status = *rx.borrow_and_update();
                if status != BarrierStatus::Waiting {
                    return status;
                }
                if rx.changed().await.is_err() {
                    return BarrierStatus::Failed;
                }
            }
        })
        .await;
        if released.is_err() {
            let mut shared = state
                .lock()
                .unwrap_or_else(|_| panic!("mock state poisoned"));
            if shared.barrier.status == BarrierStatus::Waiting {
                shared.barrier.status = BarrierStatus::Failed;
                shared.barrier.tx.send_replace(BarrierStatus::Failed);
            }
        }
    }
    if endpoint == Endpoint::Other {
        let response = "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
        let _ = write.write_all(response.as_bytes()).await;
        let _ = write.shutdown().await;
        return;
    }
    let reply = match reply_index {
        Some(index) => format!("MIX466-REPLY-{index}"),
        None => "MIX466-REPLY-GENERIC".to_owned(),
    };
    let response_model = if model.is_empty() { MODEL_ID } else { model };
    if !streaming {
        let payload = chat_json(response_model, &reply);
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
            payload.len()
        );
        let _ = write.write_all(response.as_bytes()).await;
        let _ = write.shutdown().await;
        return;
    }
    let out = chat_sse(response_model, &reply);
    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    let _ = write.write_all(head.as_bytes()).await;
    let _ = write.write_all(out.as_bytes()).await;
    let _ = write.flush().await;
    let _ = write.shutdown().await;
}

struct TestEnv {
    _root: TempDir,
    _runtime: TempDir,
    data: PathBuf,
    work: PathBuf,
    owner: PathBuf,
    home: PathBuf,
    config: PathBuf,
    data_home: PathBuf,
    state: PathBuf,
    cache: PathBuf,
    tmp: PathBuf,
    pi_executable: PathBuf,
    opencode_wrapper: PathBuf,
    loopback_root: String,
}

impl TestEnv {
    fn new(loopback_root: &str) -> Self {
        require_isolated_runner();
        let root = TempDir::new().unwrap_or_else(|_| panic!("temporary test root"));
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
            .unwrap_or_else(|_| panic!("private test root"));
        let base = root.path();
        let data = base.join("data");
        let work = base.join("work");
        let owner = base.join("owner");
        let home = base.join("home");
        let config = base.join("config");
        let data_home = base.join("data-home");
        let state = base.join("state");
        let cache = base.join("cache");
        let tmp = base.join("tmp");
        for dir in [
            &data, &work, &owner, &home, &config, &data_home, &state, &cache, &tmp,
        ] {
            std::fs::create_dir_all(dir).unwrap_or_else(|_| panic!("create fixture dir"));
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .unwrap_or_else(|_| panic!("private fixture dir"));
        }
        let executions = data.join("executions");
        std::fs::create_dir(&executions).unwrap_or_else(|_| panic!("create executions dir"));
        std::fs::set_permissions(&executions, std::fs::Permissions::from_mode(0o700))
            .unwrap_or_else(|_| panic!("private executions dir"));
        let runtime = tempfile::Builder::new()
            .prefix("cl-mix466-rt-")
            .tempdir_in("/dev/shm")
            .unwrap_or_else(|_| panic!("runtime tmpfs dir"));
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700))
            .unwrap_or_else(|_| panic!("private runtime dir"));
        assert!(is_tmpfs(runtime.path()), "runtime directory must be tmpfs");
        let pi_executable = PathBuf::from(
            std::env::var_os("CANTERLOT_PI_EXECUTABLE")
                .unwrap_or_else(|| panic!("pinned Pi executable required")),
        );
        let opencode_executable = PathBuf::from(
            std::env::var_os("CANTERLOT_OPENCODE_BIN")
                .unwrap_or_else(|| panic!("pinned OpenCode executable required")),
        );
        let opencode_wrapper = base.join("opencode-wrapper");
        std::fs::write(
            &opencode_wrapper,
            format!(
                "#!/bin/sh\nexport OPENCODE_DISABLE_MODELS_FETCH=1\nexec '{}' \"$@\"\n",
                opencode_executable.display()
            ),
        )
        .unwrap_or_else(|_| panic!("write OpenCode wrapper"));
        std::fs::set_permissions(&opencode_wrapper, std::fs::Permissions::from_mode(0o700))
            .unwrap_or_else(|_| panic!("private OpenCode wrapper"));
        Self {
            _root: root,
            _runtime: runtime,
            data,
            work,
            owner,
            home,
            config,
            data_home,
            state,
            cache,
            tmp,
            pi_executable,
            opencode_wrapper,
            loopback_root: loopback_root.to_owned(),
        }
    }

    fn profiles(&self) -> GoProfiles {
        GoProfiles::new(self.data.clone())
    }

    fn spawn_sup(&self, label: &str, binding: &GoExecutionBinding, conversation_id: Uuid) -> Sup {
        let execution_id = Uuid::now_v7();
        let exec_dir = self
            .data
            .join("executions")
            .join(format!("{label}-{}", execution_id.simple()));
        std::fs::create_dir(&exec_dir).unwrap_or_else(|_| panic!("create execution dir"));
        std::fs::set_permissions(&exec_dir, std::fs::Permissions::from_mode(0o700))
            .unwrap_or_else(|_| panic!("private execution dir"));
        let secret: Vec<u8> = Uuid::now_v7()
            .as_bytes()
            .iter()
            .chain(Uuid::now_v7().as_bytes())
            .copied()
            .collect();
        std::fs::write(exec_dir.join("secret"), &secret)
            .unwrap_or_else(|_| panic!("write IPC secret"));
        std::fs::set_permissions(
            exec_dir.join("secret"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap_or_else(|_| panic!("private IPC secret"));
        let pi = self.pi_executable.display();
        let owner = self.owner.display();
        let opencode = self.opencode_wrapper.display();
        let spec = format!(
            "execution_id = \"{execution_id}\"\ngeneration = 1\nconversation_id = \"{conversation_id}\"\nprotocol_version = 1\n[timers]\nattach_wait = \"30s\"\nready_deadline = \"45s\"\ntransmit_deadline = \"30s\"\nstop_grace = \"10s\"\nstop_retry = \"200ms\"\n[pi]\nexecutable = \"{pi}\"\nagent_dir = \"{owner}\"\n[opencode]\nexecutable = \"{opencode}\"\n"
        );
        std::fs::write(exec_dir.join("spec.toml"), spec)
            .unwrap_or_else(|_| panic!("write supervisor spec"));
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_canterlot-worker"));
        command
            .args(["supervise", "--exec-dir"])
            .arg(&exec_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .env("CANTERLOT_TEST_SEAMS_GO_EXECUTION", "1")
            .env("CANTERLOT_GO_L2_ISOLATED", "1")
            .env("CANTERLOT_PI_GO_LOOPBACK", &self.loopback_root)
            .env(
                "CANTERLOT_OPENCODE_GO_LOOPBACK",
                format!("{}/go/v1", self.loopback_root),
            )
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_DATA_HOME", &self.data_home)
            .env("XDG_STATE_HOME", &self.state)
            .env("XDG_CACHE_HOME", &self.cache)
            .env("TMPDIR", &self.tmp)
            .env("XDG_RUNTIME_DIR", self._runtime.path())
            .env("LANG", "C.UTF-8");
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        let child = command
            .spawn()
            .unwrap_or_else(|_| panic!("spawn supervisor"));
        Sup {
            exec_dir,
            secret,
            execution_id,
            conversation_id,
            generation: 1,
            workdir: self.work.to_string_lossy().into_owned(),
            binding: binding.clone(),
            child,
            conn: None,
            records: BTreeMap::new(),
            others: Vec::new(),
        }
    }
}

struct Conn {
    write: tokio::net::unix::OwnedWriteHalf,
    rx: mpsc::UnboundedReceiver<SupervisorToControl>,
}

impl Conn {
    async fn detach(mut self) {
        let _ = self.write.shutdown().await;
        let _ = timeout(WAIT, async { while self.rx.recv().await.is_some() {} }).await;
    }
}

struct Sup {
    exec_dir: PathBuf,
    secret: Vec<u8>,
    execution_id: Uuid,
    conversation_id: Uuid,
    generation: u64,
    workdir: String,
    binding: GoExecutionBinding,
    child: Child,
    conn: Option<Conn>,
    records: BTreeMap<u64, Body>,
    others: Vec<SupervisorToControl>,
}

async fn absorb_into(
    conn: &mut Option<Conn>,
    records: &mut BTreeMap<u64, Body>,
    others: &mut Vec<SupervisorToControl>,
    message: SupervisorToControl,
) {
    match message.msg {
        Some(up::Msg::SjBatch(batch)) => {
            let last = batch.records.last().map(|record| record.seq);
            for record in batch.records {
                let Some(body) = record.body.and_then(|body| body.body) else {
                    panic!("journal record body missing");
                };
                records.insert(record.seq, body);
            }
            if let Some(last) = last
                && let Some(conn) = conn.as_mut()
            {
                let ack = ControlToSupervisor {
                    msg: Some(down::Msg::SjAck(SjAck { up_to_seq: last })),
                };
                let _ = write_message(&mut conn.write, &ack).await;
            }
        }
        other => others.push(SupervisorToControl { msg: other }),
    }
}

impl Sup {
    async fn connect(&mut self) -> Conn {
        let socket = self.exec_dir.join("ipc.sock");
        let child = &mut self.child;
        if timeout(WAIT, async {
            loop {
                if socket.exists() {
                    break;
                }
                if child
                    .try_wait()
                    .unwrap_or_else(|_| panic!("supervisor wait"))
                    .is_some()
                {
                    panic!("supervisor exited before IPC socket");
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_err()
        {
            panic!("IPC socket deadline");
        }
        let stream = UnixStream::connect(&socket)
            .await
            .unwrap_or_else(|_| panic!("connect IPC socket"));
        let (mut read, write) = stream.into_split();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok(message) = read_message::<SupervisorToControl, _>(&mut read).await {
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        Conn { write, rx }
    }

    async fn attach(&mut self) -> canterlot_proto::worker::ipc::Attached {
        let mut conn = self.connect().await;
        write_message(
            &mut conn.write,
            &ControlToSupervisor {
                msg: Some(down::Msg::Attach(Attach {
                    go_native_input_reconcile_v1: None,
                    protocol_version: 1,
                    secret: self.secret.clone(),
                    execution_id: self.execution_id.to_string(),
                    generation: self.generation,
                })),
            },
        )
        .await
        .unwrap_or_else(|_| panic!("attach write"));
        let reply = timeout(WAIT, conn.rx.recv())
            .await
            .unwrap_or_else(|_| panic!("attach deadline"))
            .unwrap_or_else(|| panic!("attach closed"));
        let Some(up::Msg::Attached(attached)) = reply.msg else {
            panic!("expected Attached");
        };
        self.conn = Some(conn);
        self.send(down::Msg::ShipFrom(ShipFrom { committed_seq: 0 }))
            .await;
        attached
    }

    async fn send(&mut self, message: down::Msg) {
        let conn = self
            .conn
            .as_mut()
            .unwrap_or_else(|| panic!("attached connection missing"));
        write_message(&mut conn.write, &ControlToSupervisor { msg: Some(message) })
            .await
            .unwrap_or_else(|_| panic!("IPC write"));
    }

    async fn absorb(&mut self, message: SupervisorToControl) {
        let Self {
            conn,
            records,
            others,
            ..
        } = self;
        absorb_into(conn, records, others, message).await;
    }

    async fn pump(&mut self, within: Duration) -> bool {
        let received = {
            let conn = self
                .conn
                .as_mut()
                .unwrap_or_else(|| panic!("attached connection missing"));
            timeout(within, conn.rx.recv()).await
        };
        match received {
            Ok(Some(message)) => {
                self.absorb(message).await;
                true
            }
            _ => false,
        }
    }

    async fn next_message(&mut self, wanted: impl Fn(&up::Msg) -> bool) -> up::Msg {
        timeout(WAIT, async {
            loop {
                if let Some(index) = self
                    .others
                    .iter()
                    .position(|message| message.msg.as_ref().is_some_and(&wanted))
                {
                    return self
                        .others
                        .remove(index)
                        .msg
                        .unwrap_or_else(|| panic!("supervisor message body missing"));
                }
                assert!(self.pump(WAIT).await, "IPC connection closed");
            }
        })
        .await
        .unwrap_or_else(|_| panic!("supervisor message deadline"))
    }

    async fn wait_records(&mut self, what: &str, wanted: impl Fn(&[Body]) -> bool) -> Vec<Body> {
        timeout(WAIT, async {
            loop {
                let bodies: Vec<Body> = self.records.values().cloned().collect();
                if wanted(&bodies) {
                    return bodies;
                }
                if !self.pump(WAIT).await {
                    panic!("IPC connection closed waiting for {what}");
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    fn start_message(
        &self,
        effort: &str,
        permission_mode: &str,
        native: Option<&str>,
    ) -> IpcGoStart {
        let native = native.unwrap_or("").to_owned();
        let instructions = Some(Instructions {
            mode: "clean".into(),
            ..Default::default()
        });
        let start = StartExecution {
            conversation_id: self.conversation_id.to_string(),
            harness: self.binding.harness.clone(),
            workdir: self.workdir.clone(),
            native_conversation_id: native.clone(),
            model: self.binding.model.clone(),
            effort: effort.to_owned(),
            permission_mode: permission_mode.to_owned(),
            instructions: instructions.clone(),
            ..Default::default()
        };
        let command_id = Uuid::now_v7();
        let command = Command {
            command_id: command_id.to_string(),
            dispatch_attempt: 1,
            execution_id: self.execution_id.to_string(),
            execution_generation: self.generation,
            kind: Some(Kind::GoStart(GoStart {
                binding: Some(self.binding.clone()),
                start: Some(start),
            })),
        };
        IpcGoStart {
            binding: Some(self.binding.clone()),
            start: Some(StartCli {
                profile: self.binding.harness.clone(),
                workdir: self.workdir.clone(),
                native_conversation_id: native,
                model: self.binding.model.clone(),
                effort: effort.to_owned(),
                permission_mode: permission_mode.to_owned(),
                instructions,
                ..Default::default()
            }),
            command: Some(command),
        }
    }

    async fn start_ok(
        &mut self,
        effort: &str,
        permission_mode: &str,
        native: Option<&str>,
    ) -> String {
        let message = self.start_message(effort, permission_mode, native);
        self.send(down::Msg::GoStart(message)).await;
        let reply = self
            .next_message(|message| matches!(message, up::Msg::CliStarted(_)))
            .await;
        let up::Msg::CliStarted(started) = reply else {
            unreachable!();
        };
        assert!(
            started.pid > 0 && started.start_ticks > 0,
            "CLI start identity must be positive"
        );
        assert!(
            !started.native_conversation_id.is_empty(),
            "CLI start must report a native session"
        );
        started.native_conversation_id
    }

    async fn start_expect_stale(&mut self, effort: &str, permission_mode: &str) {
        let message = self.start_message(effort, permission_mode, None);
        self.send(down::Msg::GoStart(message)).await;
        self.wait_records("stale revision diagnostic", |bodies| {
            bodies.iter().any(|body| {
                matches!(body, Body::AdapterDiagnostic(fact)
                    if fact.kind == "start_failed"
                        && fact.event_type == "go_profile_revision_stale")
            })
        })
        .await;
        assert!(
            self.others
                .iter()
                .all(|message| !matches!(message.msg, Some(up::Msg::CliStarted(_)))),
            "stale revision must not confirm CLI start"
        );
    }

    fn go_deliver(&self, text: &str, command_id: Uuid) -> GoDeliver {
        let command = Command {
            command_id: command_id.to_string(),
            dispatch_attempt: 1,
            execution_id: self.execution_id.to_string(),
            execution_generation: self.generation,
            kind: Some(Kind::GoInput(GoInput {
                binding: Some(self.binding.clone()),
                input: Some(DeliverInput {
                    input_id: Uuid::now_v7().to_string(),
                    conversation_id: self.conversation_id.to_string(),
                    content: vec![ContentBlock {
                        block: Some(content_block::Block::Text(TextBlock { text: text.into() })),
                    }],
                    ..Default::default()
                }),
            })),
        };
        GoDeliver {
            binding: Some(self.binding.clone()),
            deliver: Some(Deliver {
                command: Some(command),
                files: Vec::new(),
            }),
        }
    }

    async fn wait_ack(&mut self, command_id: Uuid) -> String {
        let id = command_id.to_string();
        match self
            .next_message(
                |message| matches!(message, up::Msg::DeliverAck(ack) if ack.command_id == id),
            )
            .await
        {
            up::Msg::DeliverAck(ack) => ack.result,
            _ => unreachable!(),
        }
    }

    async fn wait_finished(&mut self, command_id: Uuid, label: &str) {
        let id = command_id.to_string();
        self.wait_records(label, |bodies| {
            bodies.iter().any(|body| {
                matches!(body, Body::RunFinished(fact)
                    if fact.input_command_id == id
                        && fact.end == RunEnd::Completed as i32)
            }) && bodies
                .iter()
                .any(|body| matches!(body, Body::InputAccepted(fact) if fact.command_id == id))
        })
        .await;
    }

    async fn deliver_turn(&mut self, message: GoDeliver, command_id: Uuid, label: &str) {
        self.send(down::Msg::GoDeliver(message)).await;
        let result = self.wait_ack(command_id).await;
        assert!(
            result == "accepted_for_gate",
            "{label} delivery must be accepted"
        );
        self.wait_finished(command_id, label).await;
    }

    async fn deliver_duplicate(&mut self, message: GoDeliver, command_id: Uuid, label: &str) {
        self.send(down::Msg::GoDeliver(message)).await;
        let result = self.wait_ack(command_id).await;
        assert!(
            result == "duplicate",
            "{label} replayed command must not transmit again"
        );
    }

    async fn reconnect(&mut self) {
        let conn = self
            .conn
            .take()
            .unwrap_or_else(|| panic!("attached connection missing"));
        conn.detach().await;
        let attached = self.attach().await;
        assert!(attached.pid > 0, "reattached supervisor identity");
    }

    fn transmissions(&self, command_id: Uuid) -> usize {
        let id = command_id.to_string();
        self.records
            .values()
            .filter(|body| matches!(body, Body::TransmissionStarted(fact) if fact.command_id == id))
            .count()
    }

    async fn turn(&mut self, marker_index: usize) -> (Uuid, GoDeliver) {
        let command_id = Uuid::now_v7();
        let message = self.go_deliver(MARKERS[marker_index], command_id);
        self.deliver_turn(message.clone(), command_id, "turn").await;
        assert!(
            self.transmissions(command_id) == 1,
            "each accepted turn must transmit exactly once"
        );
        (command_id, message)
    }

    async fn stop(self) {
        let Self {
            mut child,
            mut conn,
            mut records,
            mut others,
            ..
        } = self;
        if let Some(conn) = conn.as_mut() {
            let stop = ControlToSupervisor {
                msg: Some(down::Msg::Stop(StopRequest {
                    command_id: Uuid::now_v7().to_string(),
                    dispatch_attempt: 1,
                    force: false,
                    ..Default::default()
                })),
            };
            let _ = write_message(&mut conn.write, &stop).await;
        }
        let exited = timeout(WAIT, async {
            loop {
                if child
                    .try_wait()
                    .unwrap_or_else(|_| panic!("supervisor wait"))
                    .is_some()
                {
                    return;
                }
                let Some(conn_ref) = conn.as_mut() else {
                    let _ = child.wait().await;
                    return;
                };
                let received = tokio::select! {
                    _ = child.wait() => return,
                    message = conn_ref.rx.recv() => message,
                };
                match received {
                    Some(message) => {
                        absorb_into(&mut conn, &mut records, &mut others, message).await;
                    }
                    None => {
                        let _ = child.wait().await;
                        return;
                    }
                }
            }
        })
        .await;
        assert!(exited.is_ok(), "supervisor stop deadline");
    }
}

fn marker_counts(indices: &[usize]) -> [usize; MARKER_COUNT] {
    let mut counts = [0usize; MARKER_COUNT];
    for &index in indices {
        counts[index] += 1;
    }
    counts
}

fn assert_phase(
    records: &[RequestRecord],
    start: usize,
    expected: &[(Identity, Endpoint, &[usize])],
) {
    let Some(actual) = records.get(start..) else {
        panic!("phase request range missing");
    };
    assert!(actual.len() == expected.len(), "phase request count");
    for (identity, endpoint, markers) in expected {
        let matching: Vec<&RequestRecord> = actual
            .iter()
            .filter(|record| record.identity == *identity && record.endpoint == *endpoint)
            .collect();
        assert!(
            matching.len() == 1,
            "phase request identity and endpoint count"
        );
        let record = matching[0];
        assert!(record.json_valid, "phase request JSON validity");
        assert!(record.model_ok, "phase request model must be supported");
        assert!(
            record.marker_counts == marker_counts(markers),
            "phase request history marker counts must contain only own once"
        );
    }
}

impl TestEnv {
    fn opencode_database_path(&self, profile: &PublicProfile) -> PathBuf {
        let lease = self
            .profiles()
            .acquire_pinned(
                &profile.account,
                &profile.profile_id,
                &profile.binding_revision,
            )
            .unwrap_or_else(|_| panic!("acquire profile root"));
        let root = lease.profile_root().to_path_buf();
        drop(lease);
        DataLayout::for_profile(root)
            .data_home()
            .join("opencode")
            .join("opencode.db")
    }
}

fn go_binding(profile: &PublicProfile, harness: &str) -> GoExecutionBinding {
    GoExecutionBinding {
        account: profile.account.clone(),
        profile_id: profile.profile_id.clone(),
        binding_revision: profile.binding_revision.clone(),
        harness: harness.to_owned(),
        model: MODEL.to_owned(),
        pricing: GoPricing::Paid as i32,
    }
}

#[tokio::test]
#[ignore = "L2: настоящие Pi 1.10.0 и OpenCode 2.6.3 на общем loopback-макете"]
async fn mixed_a_b_concurrent_turns_reconnect_restart_and_history_isolation() {
    let mock = MixedMock::start().await;
    let loopback = format!("http://127.0.0.1:{}", mock.port);
    let env = TestEnv::new(&loopback);
    let profiles = env.profiles();
    let a = profiles
        .create(
            "alpha",
            &["pi".to_owned(), "opencode".to_owned()],
            true,
            true,
            KEY_A.as_bytes(),
        )
        .unwrap_or_else(|_| panic!("create mixed A profile"));
    let b = profiles
        .create("beta", &["pi".to_owned()], true, true, KEY_B.as_bytes())
        .unwrap_or_else(|_| panic!("create pi-only B profile"));
    assert!(
        b.harnesses.len() == 1
            && b.harnesses
                .first()
                .is_some_and(|harness| harness.as_str() == "pi"),
        "B must stay Pi-only"
    );

    let a_pi_binding = go_binding(&a, "pi");
    let a_oc_binding = go_binding(&a, "opencode");
    let b_pi_binding = go_binding(&b, "pi");
    let a_pi_chat = Uuid::now_v7();
    let a_oc_chat = Uuid::now_v7();
    let b_pi_chat = Uuid::now_v7();

    let mut sup_a_pi = env.spawn_sup("a-pi-one", &a_pi_binding, a_pi_chat);
    let mut sup_a_oc = env.spawn_sup("a-oc-one", &a_oc_binding, a_oc_chat);
    let mut sup_b_pi = env.spawn_sup("b-pi-one", &b_pi_binding, b_pi_chat);
    sup_a_pi.attach().await;
    sup_a_oc.attach().await;
    sup_b_pi.attach().await;

    let (native_a_pi, native_a_oc, native_b_pi) = tokio::join!(
        sup_a_pi.start_ok("low", "owner", None),
        sup_a_oc.start_ok("", "bypass", None),
        sup_b_pi.start_ok("low", "owner", None),
    );
    assert!(
        native_a_oc.starts_with("ses_"),
        "OpenCode native session shape"
    );
    assert!(
        native_a_pi != native_b_pi,
        "Pi histories must stay separate"
    );
    assert!(
        native_a_pi != native_a_oc,
        "Pi and OpenCode histories differ"
    );
    assert!(
        mock.requests().is_empty(),
        "cold starts must not infer on the provider loopback"
    );

    mock.arm_barrier(&[
        Arrival {
            identity: Identity::A,
            endpoint: Endpoint::Pi,
        },
        Arrival {
            identity: Identity::A,
            endpoint: Endpoint::OpenCode,
        },
        Arrival {
            identity: Identity::B,
            endpoint: Endpoint::Pi,
        },
    ]);
    let (turn_a_pi, turn_a_oc, turn_b_pi) = tokio::join!(
        sup_a_pi.turn(A_PI_ONE),
        sup_a_oc.turn(A_OC_ONE),
        sup_b_pi.turn(B_PI_ONE),
    );
    assert!(
        matches!(mock.barrier_status(), BarrierStatus::Ok),
        "all three actual adapters must overlap at the loopback barrier"
    );
    let records = mock.requests();
    assert!(
        records.len() == 3,
        "one provider request per concurrent chat"
    );
    assert_phase(
        &records,
        0,
        &[
            (Identity::A, Endpoint::Pi, &[A_PI_ONE]),
            (Identity::A, Endpoint::OpenCode, &[A_OC_ONE]),
            (Identity::B, Endpoint::Pi, &[B_PI_ONE]),
        ],
    );

    sup_a_pi.reconnect().await;
    sup_a_oc.reconnect().await;
    sup_b_pi.reconnect().await;
    tokio::join!(
        sup_a_pi.deliver_duplicate(turn_a_pi.1.clone(), turn_a_pi.0, "a-pi reconnect"),
        sup_a_oc.deliver_duplicate(turn_a_oc.1.clone(), turn_a_oc.0, "a-oc reconnect"),
        sup_b_pi.deliver_duplicate(turn_b_pi.1.clone(), turn_b_pi.0, "b-pi reconnect"),
    );
    assert!(
        mock.requests().len() == 3,
        "reconnect and duplicate delivery must not reach the provider again"
    );
    for (sup, turn) in [
        (&sup_a_pi, &turn_a_pi),
        (&sup_a_oc, &turn_a_oc),
        (&sup_b_pi, &turn_b_pi),
    ] {
        assert!(
            sup.transmissions(turn.0) == 1,
            "replayed command must keep one transmission"
        );
    }

    tokio::join!(sup_a_pi.stop(), sup_a_oc.stop(), sup_b_pi.stop());

    let mut sup_a_pi = env.spawn_sup("a-pi-two", &a_pi_binding, a_pi_chat);
    let mut sup_a_oc = env.spawn_sup("a-oc-two", &a_oc_binding, a_oc_chat);
    let mut sup_b_pi = env.spawn_sup("b-pi-two", &b_pi_binding, b_pi_chat);
    sup_a_pi.attach().await;
    sup_a_oc.attach().await;
    sup_b_pi.attach().await;
    let (resume_a_pi, resume_a_oc, resume_b_pi) = tokio::join!(
        sup_a_pi.start_ok("low", "owner", Some(&native_a_pi)),
        sup_a_oc.start_ok("", "bypass", Some(&native_a_oc)),
        sup_b_pi.start_ok("low", "owner", Some(&native_b_pi)),
    );
    assert!(
        resume_a_pi == native_a_pi,
        "A Pi must resume its own history"
    );
    assert!(
        resume_a_oc == native_a_oc,
        "A OpenCode must resume its own history"
    );
    assert!(
        resume_b_pi == native_b_pi,
        "B Pi must resume its own history"
    );
    assert!(
        mock.requests().len() == 3,
        "warm restarts must not infer on the provider loopback"
    );

    mock.arm_barrier(&[
        Arrival {
            identity: Identity::A,
            endpoint: Endpoint::Pi,
        },
        Arrival {
            identity: Identity::A,
            endpoint: Endpoint::OpenCode,
        },
        Arrival {
            identity: Identity::B,
            endpoint: Endpoint::Pi,
        },
    ]);
    tokio::join!(
        sup_a_pi.turn(A_PI_TWO),
        sup_a_oc.turn(A_OC_TWO),
        sup_b_pi.turn(B_PI_TWO),
    );
    assert!(
        matches!(mock.barrier_status(), BarrierStatus::Ok),
        "resumed chats must overlap again at the loopback barrier"
    );
    let records = mock.requests();
    assert!(records.len() == 6, "one provider request per resumed chat");
    assert_phase(
        &records,
        3,
        &[
            (Identity::A, Endpoint::Pi, &[A_PI_ONE, A_PI_TWO]),
            (Identity::A, Endpoint::OpenCode, &[A_OC_ONE, A_OC_TWO]),
            (Identity::B, Endpoint::Pi, &[B_PI_ONE, B_PI_TWO]),
        ],
    );

    tokio::join!(sup_a_pi.stop(), sup_a_oc.stop(), sup_b_pi.stop());
    assert!(
        env.opencode_database_path(&a).is_file(),
        "A must own its OpenCode database"
    );
    assert!(
        !env.opencode_database_path(&b).exists(),
        "Pi-only B must never create an OpenCode database"
    );
}

#[tokio::test]
#[ignore = "L2: настоящие Pi 1.10.0 и OpenCode 2.6.3 на общем loopback-макете"]
async fn mixed_a_b_rotation_isolated_stale_revision_and_live_other_survives() {
    let mock = MixedMock::start().await;
    let loopback = format!("http://127.0.0.1:{}", mock.port);
    let env = TestEnv::new(&loopback);
    let profiles = env.profiles();
    let a = profiles
        .create(
            "alpha",
            &["pi".to_owned(), "opencode".to_owned()],
            true,
            true,
            KEY_A.as_bytes(),
        )
        .unwrap_or_else(|_| panic!("create mixed A profile"));
    let b = profiles
        .create("beta", &["pi".to_owned()], true, true, KEY_B.as_bytes())
        .unwrap_or_else(|_| panic!("create pi-only B profile"));

    let a_pi_binding = go_binding(&a, "pi");
    let a_oc_binding = go_binding(&a, "opencode");
    let b_pi_binding = go_binding(&b, "pi");
    let a_pi_chat = Uuid::now_v7();
    let a_oc_chat = Uuid::now_v7();
    let b_pi_chat = Uuid::now_v7();

    let mut sup_a_pi = env.spawn_sup("a-pi-rot-one", &a_pi_binding, a_pi_chat);
    let mut sup_a_oc = env.spawn_sup("a-oc-rot-one", &a_oc_binding, a_oc_chat);
    let mut sup_b_pi = env.spawn_sup("b-pi-rot-one", &b_pi_binding, b_pi_chat);
    sup_a_pi.attach().await;
    sup_a_oc.attach().await;
    sup_b_pi.attach().await;
    let (_native_a_pi, _native_a_oc, native_b_pi) = tokio::join!(
        sup_a_pi.start_ok("low", "owner", None),
        sup_a_oc.start_ok("", "bypass", None),
        sup_b_pi.start_ok("low", "owner", None),
    );

    mock.arm_barrier(&[
        Arrival {
            identity: Identity::A,
            endpoint: Endpoint::Pi,
        },
        Arrival {
            identity: Identity::A,
            endpoint: Endpoint::OpenCode,
        },
        Arrival {
            identity: Identity::B,
            endpoint: Endpoint::Pi,
        },
    ]);
    tokio::join!(
        sup_a_pi.turn(A_PI_ONE),
        sup_a_oc.turn(A_OC_ONE),
        sup_b_pi.turn(B_PI_ONE),
    );
    assert!(
        matches!(mock.barrier_status(), BarrierStatus::Ok),
        "initial mixed chats must overlap at the loopback barrier"
    );
    assert!(mock.requests().len() == 3, "initial provider requests");

    sup_b_pi.stop().await;
    let busy = profiles.rotate(
        &a.account,
        &a.binding_revision,
        true,
        true,
        true,
        KEY_A_ROTATED.as_bytes(),
    );
    assert!(
        matches!(busy, Err(GoProfileError::RotationBusy)),
        "live A chats must block A rotation"
    );
    let b_rotated = profiles
        .rotate(
            &b.account,
            &b.binding_revision,
            true,
            true,
            true,
            KEY_B_ROTATED.as_bytes(),
        )
        .unwrap_or_else(|_| panic!("closed B profile must rotate while A stays live"));
    assert!(
        b_rotated.binding_revision != b.binding_revision,
        "rotation must issue a new revision"
    );
    let b_rotated_binding = go_binding(&b_rotated, "pi");

    let mut stale_b = env.spawn_sup("b-pi-rot-stale", &b_pi_binding, b_pi_chat);
    stale_b.attach().await;
    stale_b.start_expect_stale("low", "owner").await;
    assert!(
        mock.requests().len() == 3,
        "stale revision must be rejected before any provider request"
    );
    stale_b.stop().await;

    let mut sup_b_rotated = env.spawn_sup("b-pi-rot-two", &b_rotated_binding, b_pi_chat);
    sup_b_rotated.attach().await;
    let resumed_b = sup_b_rotated
        .start_ok("low", "owner", Some(&native_b_pi))
        .await;
    assert!(
        resumed_b == native_b_pi,
        "rotated B must resume the same profile history"
    );
    assert!(
        mock.requests().len() == 3,
        "rotated B restart must not infer on the provider loopback"
    );

    mock.arm_barrier(&[
        Arrival {
            identity: Identity::A,
            endpoint: Endpoint::Pi,
        },
        Arrival {
            identity: Identity::A,
            endpoint: Endpoint::OpenCode,
        },
        Arrival {
            identity: Identity::B2,
            endpoint: Endpoint::Pi,
        },
    ]);
    tokio::join!(
        sup_a_pi.turn(A_PI_TWO),
        sup_a_oc.turn(A_OC_TWO),
        sup_b_rotated.turn(B_PI_TWO),
    );
    assert!(
        matches!(mock.barrier_status(), BarrierStatus::Ok),
        "live A and rotated B must overlap with their own loopback keys"
    );
    let records = mock.requests();
    assert!(
        records.len() == 6,
        "one provider request per post-rotation chat"
    );
    assert_phase(
        &records,
        3,
        &[
            (Identity::A, Endpoint::Pi, &[A_PI_ONE, A_PI_TWO]),
            (Identity::A, Endpoint::OpenCode, &[A_OC_ONE, A_OC_TWO]),
            (Identity::B2, Endpoint::Pi, &[B_PI_ONE, B_PI_TWO]),
        ],
    );
    tokio::join!(sup_a_pi.stop(), sup_a_oc.stop(), sup_b_rotated.stop());
}
