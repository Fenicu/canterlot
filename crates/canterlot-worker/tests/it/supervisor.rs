#![forbid(unsafe_code)]

use std::{
    collections::BTreeMap,
    fs,
    future::{Future, poll_fn},
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::Stdio,
    task::Poll,
    time::Duration,
};

use canterlot_journal::{Journal, JournalOptions};
use canterlot_proto::requests::{DecisionPayload, PermissionBehavior};
use canterlot_proto::worker::{
    ipc::{
        Attach, Attached, CompactRequest, ControlToSupervisor, DeliverAck, ShipFrom, SjAck,
        StartCli, StopRequest, SupervisorToControl, control_to_supervisor as down,
        supervisor_to_control as up,
    },
    v1::{
        CancelInput, Command, CompactionState, ContentBlock, DeliverDecision, DeliverInput,
        GoInput, GoStart, Instructions, InterruptState, RecordBody, SettingsOverride,
        StartExecution, TextBlock, TodoStatus, command::Kind, content_block, record_body::Body,
    },
};
use canterlot_worker::supervisor::ipc::{read_message, write_message};
use prost::Message;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixStream, unix::OwnedWriteHalf},
    process::Child,
    sync::mpsc,
    time::{Instant, timeout},
};
use uuid::Uuid;

#[path = "support/process_guard.rs"]
mod process_guard;
use process_guard::ProcessGuard;

/// Предохранитель ожидания, а не срок поведения. Сопровождение пишет журнал из главного потока, и
/// на занятом диске этот поток стоит в D (`rq_qos_wait`) дольше 15 с. Срок остаётся короче
/// stop_grace (60 с): на этом держится проверка срока выключения машины.
const WAIT: Duration = Duration::from_secs(40);

fn sha(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat[stat.rfind(')')? + 2..]
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

fn processes() -> Vec<(u32, u32, String, String)> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(end) = stat.rfind(')') else { continue };
        let fields: Vec<_> = stat[end + 2..].split_whitespace().collect();
        let comm = stat[stat.find('(').unwrap() + 1..end].to_owned();
        let cmdline = fs::read(format!("/proc/{pid}/cmdline"))
            .map(|bytes| String::from_utf8_lossy(&bytes).replace('\0', " "))
            .unwrap_or_default();
        found.push((pid, fields[1].parse().unwrap_or(0), comm, cmdline));
    }
    found
}

fn children_of(parent: u32, needle: &str) -> Vec<u32> {
    processes()
        .into_iter()
        .filter(|(_, ppid, comm, cmdline)| {
            *ppid == parent && (comm.contains(needle) || cmdline.contains(needle))
        })
        .map(|(pid, ..)| pid)
        .collect()
}

fn alive(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat[stat.rfind(')').unwrap() + 2..].starts_with(|c| c != 'Z' && c != 'X')
    })
}

fn read_sj(exec_dir: &Path) -> Vec<(u64, Body)> {
    let (journal, _) = Journal::open(&exec_dir.join("sj"), JournalOptions::default()).unwrap();
    journal
        .read_from(journal.first_seq(), usize::MAX)
        .unwrap()
        .into_iter()
        .map(|record| {
            (
                record.seq,
                RecordBody::decode(record.payload.as_slice())
                    .unwrap()
                    .body
                    .unwrap(),
            )
        })
        .collect()
}

fn script(steps: &str) -> String {
    format!(r#"{{"synthetic":[{steps}]}}"#)
}

struct Harness {
    _guard: ProcessGuard,
    exec_dir: PathBuf,
    _root: TempDir,
    secret: Vec<u8>,
    execution_id: Uuid,
    conversation_id: Uuid,
    child: Child,
    conn: Option<Conn>,
    pid: u32,
    records: BTreeMap<u64, Body>,
    others: Vec<SupervisorToControl>,
    auto_ack: bool,
    stdin_log: PathBuf,
}

struct Conn {
    write: OwnedWriteHalf,
    rx: mpsc::UnboundedReceiver<SupervisorToControl>,
}

impl Conn {
    async fn detach(mut self) {
        self.write.shutdown().await.unwrap();
        // The supervisor queues Closed after the frames and closes its writer on Closed.
        timeout(WAIT, async { while self.rx.recv().await.is_some() {} })
            .await
            .expect("supervisor did not drain the control connection");
    }
}

async fn connect(exec_dir: &Path) -> Conn {
    let socket = exec_dir.join("ipc.sock");
    timeout(WAIT, async {
        while !socket.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("ipc socket never appeared");
    let stream = UnixStream::connect(&socket).await.unwrap();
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

impl Harness {
    async fn start(extra_env: &[(&str, &str)]) -> Harness {
        Self::start_with(extra_env, "1s", "").await
    }

    async fn start_with(extra_env: &[(&str, &str)], stop_grace: &str, extra_spec: &str) -> Harness {
        Self::start_layout(extra_env, stop_grace, extra_spec, false).await
    }

    async fn start_named_layout(
        extra_env: &[(&str, &str)],
        stop_grace: &str,
        extra_spec: &str,
    ) -> Harness {
        Self::start_layout(extra_env, stop_grace, extra_spec, true).await
    }

    async fn start_layout(
        extra_env: &[(&str, &str)],
        stop_grace: &str,
        extra_spec: &str,
        named_layout: bool,
    ) -> Harness {
        let root = TempDir::new().unwrap();
        let exec_dir = if named_layout {
            root.path().join("data/executions/exec")
        } else {
            root.path().join("exec")
        };
        if named_layout {
            fs::create_dir_all(&exec_dir).unwrap();
            for dir in [
                root.path().join("data"),
                root.path().join("data/executions"),
                exec_dir.clone(),
            ] {
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            }
        } else {
            fs::create_dir(&exec_dir).unwrap();
            fs::set_permissions(&exec_dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let secret: Vec<u8> = (0..32).map(|_| rand_byte()).collect();
        fs::write(exec_dir.join("secret"), &secret).unwrap();
        fs::set_permissions(exec_dir.join("secret"), fs::Permissions::from_mode(0o600)).unwrap();
        let execution_id = Uuid::now_v7();
        let conversation_id = Uuid::now_v7();
        fs::write(
            exec_dir.join("spec.toml"),
            format!(
                "execution_id = \"{execution_id}\"\ngeneration = 1\nconversation_id = \"{conversation_id}\"\nprotocol_version = 1\n[timers]\nattach_wait = \"30s\"\nready_deadline = \"10s\"\ntransmit_deadline = \"2s\"\nstop_grace = \"{stop_grace}\"\nstop_retry = \"200ms\"\n{extra_spec}"
            ),
        )
        .unwrap();
        let stdin_log = root.path().join("cli-stdin.log");
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_canterlot-worker"));
        command
            .args(["supervise", "--exec-dir"])
            .arg(&exec_dir)
            .env("CANTERLOT_SYNTHETIC_STDIN_LOG", &stdin_log)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let child = command.spawn().unwrap();
        Harness {
            _guard: ProcessGuard::new(root.path()),
            exec_dir,
            _root: root,
            secret,
            execution_id,
            conversation_id,
            child,
            conn: None,
            pid: 0,
            records: BTreeMap::new(),
            others: Vec::new(),
            auto_ack: true,
            stdin_log,
        }
    }

    fn attach_message(
        &self,
        secret: &[u8],
        version: u32,
        generation: u64,
        execution: Uuid,
    ) -> ControlToSupervisor {
        ControlToSupervisor {
            msg: Some(down::Msg::Attach(Attach {
                go_native_input_reconcile_v1: None,
                protocol_version: version,
                secret: secret.to_vec(),
                execution_id: execution.to_string(),
                generation,
            })),
        }
    }

    async fn attach(&mut self) -> Attached {
        let mut conn = connect(&self.exec_dir).await;
        let message = self.attach_message(&self.secret.clone(), 1, 1, self.execution_id);
        write_message(&mut conn.write, &message).await.unwrap();
        let reply = timeout(WAIT, conn.rx.recv())
            .await
            .unwrap()
            .expect("no Attached");
        let Some(up::Msg::Attached(attached)) = reply.msg else {
            panic!("expected Attached");
        };
        self.pid = attached.pid;
        self.conn = Some(conn);
        attached
    }

    async fn attach_and_ship(&mut self, committed: u64) -> Attached {
        let attached = self.attach().await;
        self.send(down::Msg::ShipFrom(ShipFrom {
            committed_seq: committed,
        }))
        .await;
        attached
    }

    async fn send(&mut self, message: down::Msg) {
        let conn = self.conn.as_mut().expect("not attached");
        write_message(&mut conn.write, &ControlToSupervisor { msg: Some(message) })
            .await
            .unwrap();
    }

    async fn start_cli(&mut self, profile: &str) -> up::Msg {
        let workdir = self._root.path().to_string_lossy().into_owned();
        self.send(down::Msg::StartCli(StartCli {
            profile: profile.into(),
            workdir,
            native_conversation_id: String::new(),
            instructions: Some(Instructions {
                mode: "clean".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await;
        self.next_message(|message| matches!(message, up::Msg::CliStarted(_)))
            .await
    }

    fn command(&self, id: Uuid, attempt: u32, text: &str, generation: u64) -> Command {
        Command {
            command_id: id.to_string(),
            dispatch_attempt: attempt,
            execution_id: self.execution_id.to_string(),
            execution_generation: generation,
            kind: Some(Kind::DeliverInput(DeliverInput {
                input_id: Uuid::now_v7().to_string(),
                conversation_id: self.conversation_id.to_string(),
                content: vec![ContentBlock {
                    block: Some(content_block::Block::Text(TextBlock { text: text.into() })),
                }],
                ..Default::default()
            })),
        }
    }

    async fn deliver(&mut self, id: Uuid, attempt: u32, text: &str) -> DeliverAck {
        let command = self.command(id, attempt, text, 1);
        self.deliver_command(command).await
    }

    async fn deliver_command(&mut self, command: Command) -> DeliverAck {
        self.send(down::Msg::Deliver(canterlot_proto::worker::ipc::Deliver {
            command: Some(command),
            ..Default::default()
        }))
        .await;
        match self
            .next_message(|message| matches!(message, up::Msg::DeliverAck(_)))
            .await
        {
            up::Msg::DeliverAck(ack) => ack,
            _ => unreachable!(),
        }
    }

    async fn absorb(&mut self, message: SupervisorToControl) {
        match message.msg {
            Some(up::Msg::SjBatch(batch)) => {
                let last = batch.records.last().map(|record| record.seq);
                for record in batch.records {
                    self.records
                        .insert(record.seq, record.body.unwrap().body.unwrap());
                }
                if let (true, Some(last)) = (self.auto_ack, last) {
                    self.send(down::Msg::SjAck(SjAck { up_to_seq: last })).await;
                }
            }
            other => self.others.push(SupervisorToControl { msg: other }),
        }
    }

    async fn pump(&mut self, within: Duration) -> bool {
        let received = {
            let conn = self.conn.as_mut().expect("not attached");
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
                    .position(|m| m.msg.as_ref().is_some_and(&wanted))
                {
                    return self.others.remove(index).msg.unwrap();
                }
                assert!(self.pump(WAIT).await, "connection closed while waiting");
            }
        })
        .await
        .expect("timed out waiting for a supervisor message")
    }

    async fn wait_records(&mut self, what: &str, wanted: impl Fn(&[Body]) -> bool) -> Vec<Body> {
        let outcome = timeout(WAIT, async {
            loop {
                let bodies: Vec<_> = self.records.values().cloned().collect();
                if wanted(&bodies) {
                    return bodies;
                }
                if !self.pump(WAIT).await {
                    return Vec::new();
                }
            }
        })
        .await;
        match outcome {
            Ok(bodies) if !bodies.is_empty() => bodies,
            _ => panic!(
                "timed out or connection closed waiting for: {what}; records so far: {:?}",
                self.records.values().map(kind).collect::<Vec<_>>()
            ),
        }
    }

    async fn wait_exit(&mut self) -> std::process::ExitStatus {
        loop {
            if self.conn.is_some() {
                self.pump(Duration::from_millis(20)).await;
            } else {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
        }
    }

    /// Дождаться намеренного SIGABRT, не читая кадры и не отвечая на них: после abort
    /// сокет уже закрыт, и попутный SjAck из pump получил бы BrokenPipe.
    async fn wait_aborted_exit(&mut self) {
        let status = timeout(WAIT, self.child.wait())
            .await
            .expect("the supervisor did not abort in time")
            .expect("failed to wait for the supervisor");
        assert_eq!(
            status.signal(),
            Some(6),
            "the supervisor must abort itself: {status:?}"
        );
    }

    async fn shutdown(mut self) {
        if self.conn.is_some() {
            self.send(down::Msg::Stop(StopRequest {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                force: true,
                ..Default::default()
            }))
            .await;
            let _ = timeout(WAIT, self.wait_exit()).await;
        }
    }
}

fn rand_byte() -> u8 {
    rand::random()
}

fn kind(body: &Body) -> &'static str {
    match body {
        Body::JournalOpened(_) => "journal_opened",
        Body::ExecutionState(_) => "execution_state",
        Body::PhaseChanged(_) => "phase_changed",
        Body::TransmissionStarted(_) => "transmission_started",
        Body::InputAccepted(_) => "input_accepted",
        Body::AcceptanceUnconfirmed(_) => "acceptance_unconfirmed",
        Body::InputRejected(_) => "input_rejected",
        Body::CancelWon(_) => "cancel_won",
        Body::CancelLost(_) => "cancel_lost",
        Body::InputWithdrawn(_) => "input_withdrawn",
        Body::WithdrawRefused(_) => "withdraw_refused",
        Body::InterruptStatus(_) => "interrupt_status",
        Body::BlockStarted(_) => "block_started",
        Body::BlockDelta(_) => "block_delta",
        Body::BlockFinal(_) => "block_final",
        Body::BlockIncomplete(_) => "block_incomplete",
        Body::RunFinished(_) => "run_finished",
        Body::AdapterDiagnostic(_) => "adapter_diagnostic",
        Body::DispatchDeferred(_) => "dispatch_deferred",
        Body::BackgroundWorkChanged(_) => "background_work_changed",
        Body::JournalClosed(_) => "journal_closed",
        _ => "other",
    }
}

fn state(body: &Body, wanted: &str) -> bool {
    matches!(body, Body::ExecutionState(fact) if fact.state == wanted)
}

fn index(bodies: &[Body], wanted: impl Fn(&Body) -> bool) -> Option<usize> {
    bodies.iter().position(wanted)
}

fn run_finished(bodies: &[Body], id: Uuid) -> bool {
    bodies
        .iter()
        .any(|b| matches!(b, Body::RunFinished(f) if f.input_command_id == id.to_string()))
}

fn transmissions(bodies: &[Body], id: Uuid) -> usize {
    bodies
        .iter()
        .filter(|b| matches!(b, Body::TransmissionStarted(f) if f.command_id == id.to_string()))
        .count()
}

#[tokio::test]
async fn attach_requires_the_secret_and_same_uid() {
    let mut harness = Harness::start(&[]).await;
    let bad: Vec<ControlToSupervisor> = vec![
        harness.attach_message(&[7; 32], 1, 1, harness.execution_id),
        harness.attach_message(&harness.secret.clone(), 2, 1, harness.execution_id),
        harness.attach_message(&harness.secret.clone(), 1, 2, harness.execution_id),
        harness.attach_message(&harness.secret.clone(), 1, 1, Uuid::now_v7()),
    ];
    for message in bad {
        let mut conn = connect(&harness.exec_dir).await;
        write_message(&mut conn.write, &message).await.unwrap();
        let reply = timeout(WAIT, conn.rx.recv()).await.unwrap();
        assert!(
            reply.is_none(),
            "a rejected attach must only close the connection"
        );
    }
    let attached = harness.attach().await;
    assert_eq!(attached.pid, harness.child.id().unwrap());
    assert_eq!(attached.protocol_version, 1);
    assert!(attached.start_ticks > 0 && Some(attached.start_ticks) == ticks(attached.pid));
    assert!(Uuid::parse_str(&attached.sj_journal_id).is_ok());
    assert_eq!(
        attached.last_sj_seq, 2,
        "rejected attaches must not touch the SJ"
    );
    assert_eq!(attached.acked_sj_seq, 0);
    assert!(attached.received.is_empty());
    let mode = fs::metadata(harness.exec_dir.join("ipc.sock"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o077, 0, "socket must be private");
    // Без ShipFrom сопровождение не отдаёт журнал, а остановка ждёт его подтверждения:
    // уборка высиживала бы весь срок ожидания выхода.
    harness
        .send(down::Msg::ShipFrom(ShipFrom { committed_seq: 0 }))
        .await;
    harness.shutdown().await;
}

#[cfg(feature = "test-seams")]
#[tokio::test]
async fn native_readiness_wire_probe_requires_attach_and_does_not_write_sj() {
    use canterlot_proto::{
        go_native_input_readiness::{CAPABILITY_GO_NATIVE_INPUT_READY_V1, valid_reply},
        limits::IPC_CAP_GO_NATIVE_EXECUTION_V1,
        worker::v1::{GoNativeInputProbe, GoNativeInputReadinessStatus},
    };

    let mut harness = Harness::start(&[("CANTERLOT_TEST_SEAMS_GO_NATIVE_EXECUTION", "1")]).await;
    let probe = GoNativeInputProbe {
        request_id: Uuid::now_v7().to_string(),
        command_id: Uuid::now_v7().to_string(),
        execution_id: harness.execution_id.to_string(),
        execution_generation: 1,
        dispatch_attempt: 1,
    };
    let mut unauthenticated = connect(&harness.exec_dir).await;
    write_message(
        &mut unauthenticated.write,
        &ControlToSupervisor {
            msg: Some(down::Msg::GoNativeInputProbe(probe.clone())),
        },
    )
    .await
    .unwrap();
    assert!(
        timeout(WAIT, unauthenticated.rx.recv())
            .await
            .unwrap()
            .is_none()
    );

    let attached = harness.attach().await;
    for capability in [
        IPC_CAP_GO_NATIVE_EXECUTION_V1,
        CAPABILITY_GO_NATIVE_INPUT_READY_V1,
    ] {
        assert!(
            attached
                .ipc_capabilities
                .iter()
                .any(|value| value == capability)
        );
    }
    harness
        .send(down::Msg::GoNativeInputProbe(probe.clone()))
        .await;
    let conn = harness.conn.as_mut().unwrap();
    let message = timeout(WAIT, conn.rx.recv()).await.unwrap().unwrap();
    let Some(up::Msg::GoNativeInputReadinessReply(reply)) = message.msg else {
        panic!("expected correlated IPC readiness reply");
    };
    assert!(valid_reply(&reply));
    assert_eq!(reply.status, GoNativeInputReadinessStatus::ProbeBusy as i32);
    assert_eq!(reply.correlation, Some(probe));
    assert!(reply.offer_id.is_empty());

    let after_probe = harness.attach_and_ship(0).await;
    assert_eq!(after_probe.last_sj_seq, attached.last_sj_seq);
    assert!(after_probe.received.is_empty());
    assert!(!harness.stdin_log.exists());
    harness.shutdown().await;
}

/// Файл `ipc.sock` появляется только после `listen`: между `bind` и `listen` он уже
/// виден, а `connect` получает `ECONNREFUSED`. Проверка держит сопровождение перед
/// публикацией и убеждается, что боевого имени ещё нет, а после публикации оно принимает.
#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn socket_is_published_only_after_it_accepts() {
    let mut harness = Harness::start(&[("CANTERLOT_FAULT_HOLD_AT", "before_socket_publish")]).await;
    let socket = harness.exec_dir.join("ipc.sock");
    let staged = harness.exec_dir.join("ipc.tmp");
    timeout(WAIT, async {
        let mut tick = tokio::time::interval(Duration::from_millis(5));
        loop {
            tick.tick().await;
            if staged.exists() {
                break;
            }
        }
    })
    .await
    .expect("the supervisor never staged the socket");
    assert!(
        !socket.exists(),
        "ipc.sock must not be visible before the listener accepts connections"
    );
    fs::write(harness.exec_dir.join("fault_release"), b"release").unwrap();
    let attached = harness.attach().await;
    assert_eq!(attached.pid, harness.child.id().unwrap());
    assert!(socket.exists());
    harness
        .send(down::Msg::ShipFrom(ShipFrom { committed_seq: 0 }))
        .await;
    harness.shutdown().await;
}

#[tokio::test]
async fn ipc_server_rejects_other_uid_and_open_directories() {
    use canterlot_worker::supervisor::ipc::IpcServer;
    let root = TempDir::new().unwrap();
    let open = root.path().join("open");
    fs::create_dir(&open).unwrap();
    fs::set_permissions(&open, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(IpcServer::bind(&open, vec![1; 32]).await.is_err());
    let private = root.path().join("private");
    fs::create_dir(&private).unwrap();
    fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
    let own = rustix::process::getuid().as_raw();
    let server = IpcServer::bind_for_uid(&private, vec![1; 32], own.wrapping_add(1))
        .await
        .unwrap();
    let socket = private.join("ipc.sock");
    let accepting = tokio::spawn(async move { server.accept().await.map(|_| ()) });
    let mut stranger = UnixStream::connect(&socket).await.unwrap();
    let mut byte = [0u8; 1];
    let closed = timeout(
        Duration::from_secs(2),
        tokio::io::AsyncReadExt::read(&mut stranger, &mut byte),
    )
    .await
    .unwrap();
    assert!(
        matches!(closed, Ok(0) | Err(_)),
        "a foreign uid must be disconnected"
    );
    assert!(
        timeout(Duration::from_millis(300), accepting)
            .await
            .is_err(),
        "accept must keep waiting"
    );
}

#[tokio::test]
async fn start_sequence_is_journal_opened_starting_running_ready() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    let up::Msg::CliStarted(started) = harness.start_cli("synthetic").await else {
        unreachable!()
    };
    assert!(started.pid > 0 && Some(started.start_ticks) == ticks(started.pid));
    assert!(started.native_conversation_id.starts_with("synthetic-"));
    let bodies = harness
        .wait_records("four lifecycle records", |b| b.len() >= 4)
        .await;
    let Body::JournalOpened(opened) = &bodies[0] else {
        panic!("seq 1 must be journal_opened")
    };
    assert_eq!(opened.execution_id, harness.execution_id.to_string());
    assert_eq!(
        (opened.generation, opened.supervisor_protocol_version),
        (1, 1)
    );
    assert!(
        matches!(&bodies[1], Body::ExecutionState(f) if f.state == "starting" && f.generation == 1 && f.execution_id == harness.execution_id.to_string())
    );
    assert!(
        matches!(&bodies[2], Body::ExecutionState(f) if f.state == "running" && f.native_conversation_id == started.native_conversation_id)
    );
    assert!(
        matches!(&bodies[3], Body::PhaseChanged(f) if f.phase == "awaiting_input" && f.execution_id == harness.execution_id.to_string())
    );
    harness.shutdown().await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn intent_is_durable_before_first_byte_and_never_repeated() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let id = Uuid::now_v7();
    assert_eq!(
        harness.deliver(id, 1, "once").await.result,
        "accepted_for_gate"
    );
    assert_eq!(harness.deliver(id, 1, "once").await.result, "duplicate");
    harness
        .wait_records("run finished", |b| run_finished(b, id))
        .await;
    assert_eq!(harness.deliver(id, 2, "once").await.result, "duplicate");
    let bodies = harness
        .wait_records("settled", |b| run_finished(b, id))
        .await;
    assert_eq!(transmissions(&bodies, id), 1);
    harness.shutdown().await;

    let mut harness = Harness::start(&[("CANTERLOT_FAULT_ABORT_AT", "before_first_byte")]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let id = Uuid::now_v7();
    let command = harness.command(id, 1, "never delivered", 1);
    harness
        .send(down::Msg::Deliver(canterlot_proto::worker::ipc::Deliver {
            command: Some(command),
            ..Default::default()
        }))
        .await;
    harness.wait_aborted_exit().await;
    let bodies: Vec<_> = read_sj(&harness.exec_dir)
        .into_iter()
        .map(|(_, b)| b)
        .collect();
    assert_eq!(
        transmissions(&bodies, id),
        1,
        "the intent record must be durable"
    );
    assert!(!bodies.iter().any(|b| matches!(b, Body::InputAccepted(_))));
    assert_eq!(
        bodies
            .iter()
            .filter(|b| matches!(b, Body::TransmissionStarted(_)))
            .count(),
        1
    );
    let log = fs::read(&harness.stdin_log).unwrap_or_default();
    assert!(
        !log.windows(b"never delivered".len())
            .any(|w| w == b"never delivered")
            && log.is_empty(),
        "the CLI must not have received a single input byte"
    );
}

#[tokio::test]
async fn transmission_started_ships_before_the_cli_proves_acceptance() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let id = Uuid::now_v7();
    harness
        .deliver(id, 1, &script(r#"{"delay_ms":1500},{"delta":"a"}"#))
        .await;
    // CLI молчит 1,5 с до accepted: хаб обязан узнать о начале передачи, не дожидаясь доказательства.
    let wait = Duration::from_millis(800);
    let started = Instant::now();
    while started.elapsed() < wait {
        harness.pump(Duration::from_millis(20)).await;
        if harness
            .records
            .values()
            .any(|b| matches!(b, Body::TransmissionStarted(f) if f.command_id == id.to_string()))
        {
            break;
        }
    }
    let bodies: Vec<_> = harness.records.values().cloned().collect();
    assert!(
        bodies
            .iter()
            .any(|b| matches!(b, Body::TransmissionStarted(f) if f.command_id == id.to_string())),
        "TransmissionStarted must be shipped while the CLI is still silent"
    );
    assert!(!bodies.iter().any(|b| matches!(b, Body::InputAccepted(_))));
    harness
        .wait_records("run finished", |b| run_finished(b, id))
        .await;
    harness.shutdown().await;
}

#[tokio::test]
async fn second_input_waits_for_awaiting_input_after_first_turn() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let (first, second) = (Uuid::now_v7(), Uuid::now_v7());
    harness
        .deliver(first, 1, &script(r#"{"delay_ms":300},{"delta":"a"}"#))
        .await;
    harness.deliver(second, 1, "second").await;
    let bodies = harness
        .wait_records("second accepted", |b| {
            b.iter()
                .any(|x| matches!(x, Body::InputAccepted(f) if f.command_id == second.to_string()))
        })
        .await;
    let first_done = index(
        &bodies,
        |b| matches!(b, Body::RunFinished(f) if f.input_command_id == first.to_string()),
    )
    .unwrap();
    let ready = bodies
        .iter()
        .enumerate()
        .skip(first_done)
        .find(|(_, b)| matches!(b, Body::PhaseChanged(f) if f.phase == "awaiting_input"))
        .map(|(i, _)| i)
        .unwrap();
    let second_started = index(
        &bodies,
        |b| matches!(b, Body::TransmissionStarted(f) if f.command_id == second.to_string()),
    )
    .unwrap();
    let first_started = index(
        &bodies,
        |b| matches!(b, Body::TransmissionStarted(f) if f.command_id == first.to_string()),
    )
    .unwrap();
    assert!(
        first_started < first_done && first_done < ready && ready < second_started,
        "Q-2: second transmission only after readiness following the first turn"
    );
    harness.shutdown().await;
}

/// Супервизор с Pi на двойнике `fake-pi`, проигрывающем запись этапа 0, и
/// запущенный CLI. Каталог двойника живёт, пока жив возвращённый `TempDir`.
async fn start_pi(evidence: &str, permission_mode: &str) -> (Harness, TempDir) {
    start_pi_with_flags(evidence, permission_mode, "").await
}

/// То же, но двойник получает дополнительные флаги: так тест держит ответ
/// `prompt` за сроком передачи, не подменяя журнал вручную.
async fn start_pi_with_flags(
    evidence: &str,
    permission_mode: &str,
    flags: &str,
) -> (Harness, TempDir) {
    start_pi_with_account(evidence, permission_mode, flags, None, false).await
}

async fn start_pi_with_account(
    evidence: &str,
    permission_mode: &str,
    flags: &str,
    account: Option<&str>,
    pilot_v1: bool,
) -> (Harness, TempDir) {
    let script = canterlot_worker::adapter::pi::events::evidence_path(evidence);
    start_pi_with_script(&script, permission_mode, flags, account, pilot_v1, false).await
}

async fn start_pi_with_script(
    script: &Path,
    permission_mode: &str,
    flags: &str,
    account: Option<&str>,
    pilot_v1: bool,
    compact_v1: bool,
) -> (Harness, TempDir) {
    let pi = TempDir::new().unwrap();
    let owner = pi.path().join("owner");
    let package = pi.path().join("pi-package");
    fs::create_dir_all(&owner).unwrap();
    fs::create_dir_all(&package).unwrap();
    fs::write(
        package.join("package.json"),
        r#"{"name":"@earendil-works/pi-coding-agent","version":"1.7.0"}"#,
    )
    .unwrap();
    let fake = env!("CARGO_BIN_EXE_fake-pi");
    let node = pi.path().join("node");
    fs::write(
        &node,
        format!(
            "#!/bin/sh\nexec '{fake}' --script '{}' {flags} \"$@\"\n",
            script.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&node, fs::Permissions::from_mode(0o755)).unwrap();
    let account = account
        .map(|account| format!("account = \"{account}\"\n"))
        .unwrap_or_default();
    let extra = format!(
        "[pi]\nexecutable = \"{fake}\"\nagent_dir = \"{}\"\npackage_dir = \"{}\"\nnode = \"{}\"\n{account}",
        owner.display(),
        package.display(),
        node.display()
    );
    let mut harness = Harness::start_with(&[], "1s", &extra).await;
    harness.attach_and_ship(0).await;
    let workdir = harness._root.path().to_string_lossy().into_owned();
    harness
        .send(down::Msg::StartCli(StartCli {
            profile: "synthetic-pi".into(),
            workdir,
            model: "mock/m".into(),
            effort: "low".into(),
            permission_mode: permission_mode.into(),
            pilot_v1,
            compact_v1,
            instructions: Some(Instructions {
                mode: "clean".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await;
    harness
        .next_message(|message| matches!(message, up::Msg::CliStarted(_)))
        .await;
    (harness, pi)
}

/// Именованный профиль Pi в настоящем сопровождении: запуск идёт только по
/// закреплённой версии реестра, обычный конверт отклоняется, повтор не дублирует ход.
async fn start_named_pi() -> (Harness, TempDir, TempDir) {
    start_named_pi_logged("", None).await
}

async fn start_named_pi_logged(flags: &str, log: Option<&Path>) -> (Harness, TempDir, TempDir) {
    let pi = TempDir::new().unwrap();
    let owner = pi.path().join("owner");
    let package = pi.path().join("pi-package");
    fs::create_dir_all(&owner).unwrap();
    fs::create_dir_all(&package).unwrap();
    fs::set_permissions(&owner, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&package, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        package.join("package.json"),
        r#"{"name":"@earendil-works/pi-coding-agent","version":"1.10.0"}"#,
    )
    .unwrap();
    let script = canterlot_worker::adapter::pi::events::evidence_path("turn");
    let fake = env!("CARGO_BIN_EXE_fake-pi");
    let node = pi.path().join("node");
    let log_arg = log
        .map(|path| format!(" --log '{}'", path.display()))
        .unwrap_or_default();
    fs::write(
        &node,
        format!(
            "#!/bin/sh\nexec '{}' --script '{}' {flags}{log_arg} \"$@\"\n",
            fake,
            script.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&node, fs::Permissions::from_mode(0o755)).unwrap();
    let runtime = tempfile::Builder::new()
        .prefix("cl-named-rt-")
        .tempdir_in("/dev/shm")
        .unwrap();
    fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let runtime_text = runtime.path().to_string_lossy().into_owned();
    let extra_spec = format!(
        "[pi]\nexecutable = \"{fake}\"\nagent_dir = \"{}\"\npackage_dir = \"{}\"\nnode = \"{}\"\n",
        owner.display(),
        package.display(),
        node.display()
    );
    let harness = Harness::start_named_layout(
        &[
            ("CANTERLOT_TEST_SEAMS_GO_EXECUTION", "1"),
            ("XDG_RUNTIME_DIR", &runtime_text),
        ],
        "1s",
        &extra_spec,
    )
    .await;
    (harness, pi, runtime)
}

fn named_go_binding(
    profile: &canterlot_worker::go_profiles::PublicProfile,
) -> canterlot_proto::worker::v1::GoExecutionBinding {
    canterlot_proto::worker::v1::GoExecutionBinding {
        account: profile.account.clone(),
        profile_id: profile.profile_id.clone(),
        binding_revision: profile.binding_revision.clone(),
        harness: "pi".into(),
        model: "opencode-go/deepseek-v4.1-flash".into(),
        pricing: canterlot_proto::worker::v1::GoPricing::Paid as i32,
    }
}

async fn create_named_profile(harness: &Harness) -> canterlot_worker::go_profiles::PublicProfile {
    let data = harness._root.path().join("data");
    canterlot_worker::go_profiles::GoProfiles::new(data)
        .create(
            "go-primary",
            &["pi".to_owned()],
            true,
            true,
            b"synthetic-named-pi-key-446",
        )
        .expect("create named registry profile")
}

fn named_pi_start_commands(
    harness: &Harness,
    binding: &canterlot_proto::worker::v1::GoExecutionBinding,
) -> (
    canterlot_proto::worker::v1::Command,
    canterlot_proto::worker::ipc::GoStart,
) {
    let workdir = harness._root.path().to_string_lossy().into_owned();
    let instructions = Some(Instructions {
        mode: "clean".into(),
        ..Default::default()
    });
    let start = StartExecution {
        conversation_id: harness.conversation_id.to_string(),
        harness: binding.harness.clone(),
        workdir: workdir.clone(),
        model: binding.model.clone(),
        effort: "low".into(),
        permission_mode: "owner".into(),
        instructions: instructions.clone(),
        ..Default::default()
    };
    let command = Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: harness.execution_id.to_string(),
        execution_generation: 1,
        kind: Some(Kind::GoStart(GoStart {
            binding: Some(binding.clone()),
            start: Some(start),
        })),
    };
    let ipc = canterlot_proto::worker::ipc::GoStart {
        binding: Some(binding.clone()),
        start: Some(StartCli {
            profile: binding.harness.clone(),
            workdir,
            native_conversation_id: String::new(),
            model: binding.model.clone(),
            effort: "low".into(),
            permission_mode: "owner".into(),
            instructions,
            ..Default::default()
        }),
        command: Some(command.clone()),
    };
    (command, ipc)
}

#[tokio::test]
async fn named_pi_ipc_executes_sealed_binding_and_rejects_plain_envelope() {
    let (mut harness, _pi, _runtime) = start_named_pi().await;
    let attached = harness.attach_and_ship(0).await;
    assert!(
        attached
            .ipc_capabilities
            .iter()
            .any(|cap| cap == canterlot_proto::limits::IPC_CAP_GO_EXECUTION_V1)
    );
    let profile = create_named_profile(&harness).await;
    let binding = named_go_binding(&profile);
    let (_start_command, ipc_start) = named_pi_start_commands(&harness, &binding);
    harness.send(down::Msg::GoStart(ipc_start)).await;
    harness
        .next_message(|message| matches!(message, up::Msg::CliStarted(_)))
        .await;

    // Обычный конверт на именованном исполнении не становится вводом.
    let plain = harness.command(Uuid::now_v7(), 1, "plain must fail", 1);
    let plain_id = plain.command_id.clone();
    let ack = harness.deliver_command(plain).await;
    assert_eq!(ack.result, "invalid");
    assert!(harness.records.values().all(|body| !matches!(
        body,
        Body::TransmissionStarted(fact) if fact.command_id == plain_id
    )));

    let input_id = Uuid::now_v7();
    let input = Command {
        command_id: input_id.to_string(),
        dispatch_attempt: 1,
        execution_id: harness.execution_id.to_string(),
        execution_generation: 1,
        kind: Some(Kind::GoInput(GoInput {
            binding: Some(binding.clone()),
            input: Some(DeliverInput {
                input_id: Uuid::now_v7().to_string(),
                conversation_id: harness.conversation_id.to_string(),
                content: vec![ContentBlock {
                    block: Some(content_block::Block::Text(TextBlock {
                        text: "Say hi".into(),
                    })),
                }],
                ..Default::default()
            }),
        })),
    };
    let deliver = canterlot_proto::worker::ipc::GoDeliver {
        binding: Some(binding.clone()),
        deliver: Some(canterlot_proto::worker::ipc::Deliver {
            command: Some(input.clone()),
            files: Vec::new(),
        }),
    };
    harness.send(down::Msg::GoDeliver(deliver.clone())).await;
    let ack = match harness
        .next_message(|message| matches!(message, up::Msg::DeliverAck(_)))
        .await
    {
        up::Msg::DeliverAck(ack) => ack,
        _ => unreachable!(),
    };
    assert_eq!(ack.result, "accepted_for_gate");
    let bodies = harness
        .wait_records("named turn finished", |b| run_finished(b, input_id))
        .await;
    assert_eq!(transmissions(&bodies, input_id), 1);
    assert!(
        bodies.iter().any(|body| matches!(
            body,
            Body::InputAccepted(fact) if fact.command_id == input_id.to_string()
        )),
        "{bodies:?}"
    );
    assert!(
        bodies.iter().all(|body| !matches!(
            body,
            Body::TransmissionStarted(fact) if fact.command_id == plain_id
        )),
        "plain envelope never reached the adapter"
    );
    harness.send(down::Msg::GoDeliver(deliver)).await;
    let duplicate = match harness
        .next_message(|message| matches!(message, up::Msg::DeliverAck(_)))
        .await
    {
        up::Msg::DeliverAck(ack) => ack,
        _ => unreachable!(),
    };
    assert_eq!(duplicate.result, "duplicate");
    assert_eq!(transmissions(&bodies, input_id), 1);
    harness.shutdown().await;
}

fn named_pi_input_command(
    harness: &Harness,
    binding: &canterlot_proto::worker::v1::GoExecutionBinding,
    settings_model: Option<&str>,
    text: &str,
) -> Command {
    Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: harness.execution_id.to_string(),
        execution_generation: 1,
        kind: Some(Kind::GoInput(GoInput {
            binding: Some(binding.clone()),
            input: Some(DeliverInput {
                input_id: Uuid::now_v7().to_string(),
                conversation_id: harness.conversation_id.to_string(),
                content: vec![ContentBlock {
                    block: Some(content_block::Block::Text(TextBlock { text: text.into() })),
                }],
                settings: settings_model.map(|model| SettingsOverride {
                    model: model.into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        })),
    }
}

async fn named_pi_deliver(
    harness: &mut Harness,
    binding: &canterlot_proto::worker::v1::GoExecutionBinding,
    command: Command,
) {
    harness
        .send(down::Msg::GoDeliver(
            canterlot_proto::worker::ipc::GoDeliver {
                binding: Some(binding.clone()),
                deliver: Some(canterlot_proto::worker::ipc::Deliver {
                    command: Some(command),
                    files: Vec::new(),
                }),
            },
        ))
        .await;
}

#[tokio::test]
async fn named_pi_switch_between_paid_and_free_continues_without_double_send() {
    use canterlot_proto::worker::v1::GoPricing;
    let log_dir = TempDir::new().unwrap();
    let log = log_dir.path().join("rpc.log");
    let (mut harness, _pi, _runtime) = start_named_pi_logged("", Some(&log)).await;
    harness.attach_and_ship(0).await;
    let profile = create_named_profile(&harness).await;
    let paid = named_go_binding(&profile);
    let mut free = paid.clone();
    free.model = "opencode-go/subq-savant-1.4-free".into();
    free.pricing = GoPricing::Free as i32;
    let (_start_command, ipc_start) = named_pi_start_commands(&harness, &paid);
    harness.send(down::Msg::GoStart(ipc_start)).await;
    harness
        .next_message(|message| matches!(message, up::Msg::CliStarted(_)))
        .await;

    let switch_free =
        named_pi_input_command(&harness, &free, Some(&free.model), "switch-paid-free");
    let first = Uuid::parse_str(&switch_free.command_id).unwrap();
    named_pi_deliver(&mut harness, &free, switch_free).await;
    harness
        .wait_records("free switch accepted", |bodies| {
            bodies.iter().any(|body| {
                matches!(
                    body,
                    Body::InputAccepted(fact) if fact.command_id == first.to_string()
                )
            }) && run_finished(bodies, first)
        })
        .await;

    let next_free = named_pi_input_command(&harness, &free, None, "follow-free");
    let second = Uuid::parse_str(&next_free.command_id).unwrap();
    named_pi_deliver(&mut harness, &free, next_free).await;
    harness
        .wait_records("input on free effective model", |bodies| {
            bodies.iter().any(|body| {
                matches!(
                    body,
                    Body::InputAccepted(fact) if fact.command_id == second.to_string()
                )
            }) && run_finished(bodies, second)
        })
        .await;

    let switch_paid =
        named_pi_input_command(&harness, &paid, Some(&paid.model), "switch-free-paid");
    let third = Uuid::parse_str(&switch_paid.command_id).unwrap();
    named_pi_deliver(&mut harness, &paid, switch_paid).await;
    harness
        .wait_records("paid switch accepted", |bodies| {
            bodies.iter().any(|body| {
                matches!(
                    body,
                    Body::InputAccepted(fact) if fact.command_id == third.to_string()
                )
            }) && run_finished(bodies, third)
        })
        .await;

    let next_paid = named_pi_input_command(&harness, &paid, None, "follow-paid");
    let fourth = Uuid::parse_str(&next_paid.command_id).unwrap();
    named_pi_deliver(&mut harness, &paid, next_paid).await;
    let bodies = harness
        .wait_records("input on paid effective model", |bodies| {
            bodies.iter().any(|body| {
                matches!(
                    body,
                    Body::InputAccepted(fact) if fact.command_id == fourth.to_string()
                )
            }) && bodies
                .iter()
                .filter(|body| {
                    matches!(
                        body,
                        Body::InputAccepted(fact) if fact.command_id == fourth.to_string()
                    )
                })
                .count()
                == 1
        })
        .await;
    for id in [first, second, third, fourth] {
        assert_eq!(transmissions(&bodies, id), 1, "no double send for {id}");
        assert_eq!(
            bodies
                .iter()
                .filter(|body| matches!(
                    body,
                    Body::InputAccepted(fact) if fact.command_id == id.to_string()
                ))
                .count(),
            1,
            "one acceptance for {id}"
        );
    }
    let frames: Vec<serde_json::Value> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let models: Vec<String> = frames
        .iter()
        .filter(|frame| frame.get("type").and_then(serde_json::Value::as_str) == Some("set_model"))
        .filter_map(|frame| frame.get("modelId").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
        .collect();
    assert!(
        models.contains(&"subq-savant-1.4-free".to_owned()),
        "{models:?}"
    );
    assert!(
        models.contains(&"deepseek-v4.1-flash".to_owned()),
        "{models:?}"
    );
    let prompts = frames
        .iter()
        .filter(|frame| frame.get("type").and_then(serde_json::Value::as_str) == Some("prompt"))
        .count();
    assert_eq!(prompts, 4, "each named input is transmitted once");
    harness.shutdown().await;
}

#[tokio::test]
async fn named_pi_start_with_stale_revision_fails_before_cli_start() {
    let (mut harness, _pi, _runtime) = start_named_pi().await;
    harness.attach_and_ship(0).await;
    let profile = create_named_profile(&harness).await;
    let mut binding = named_go_binding(&profile);
    binding.binding_revision = Uuid::now_v7().to_string();
    let (_command, ipc_start) = named_pi_start_commands(&harness, &binding);
    harness.send(down::Msg::GoStart(ipc_start)).await;
    let bodies = harness
        .wait_records("stale named start refused", |b| {
            b.iter().any(
                |body| matches!(body, Body::AdapterDiagnostic(fact)
                    if fact.kind == "start_failed" && fact.event_type == "go_profile_revision_stale"),
            )
        })
        .await;
    assert!(
        bodies
            .iter()
            .all(|body| !matches!(body, Body::ExecutionState(fact) if fact.state == "running")),
        "stale binding never reaches a running CLI: {bodies:?}"
    );
    assert!(
        harness
            .others
            .iter()
            .all(|message| !matches!(message.msg, Some(up::Msg::CliStarted(_)))),
        "no positive start acknowledgement for stale binding"
    );
    harness.shutdown().await;
}

#[cfg(feature = "pi-live")]
#[tokio::test]
#[ignore = "L2: настоящий Pi 1.10.0 и loopback-заглушка в изолированном namespace"]
async fn supervisor_pi_real_switch_paid_free_roundtrip_and_reconnect() {
    use canterlot_proto::worker::v1::GoPricing;
    use canterlot_worker::go_profiles::GoProfiles;
    use std::os::unix::fs::PermissionsExt as _;
    let pi = std::env::var("CANTERLOT_PI_EXECUTABLE")
        .expect("CANTERLOT_PI_EXECUTABLE is required for Pi L2");
    assert_eq!(
        std::env::var("CANTERLOT_GO_L2_ISOLATED").ok().as_deref(),
        Some("1")
    );
    assert_ne!(rustix::process::geteuid().as_raw(), 0);
    let stub = crate::opencode_stub::Stub::start(vec![
        crate::opencode_stub::Reply::text("PI-L2-ONE"),
        crate::opencode_stub::Reply::text("PI-L2-TWO"),
        crate::opencode_stub::Reply::text("PI-L2-THREE"),
        crate::opencode_stub::Reply::text("PI-L2-FOUR"),
    ])
    .await;
    let iso = TempDir::new().unwrap();
    let owner = iso.path().join("owner");
    let home = iso.path().join("home");
    for dir in [
        &owner,
        &home,
        &home.join("config"),
        &home.join("data"),
        &home.join("state"),
        &home.join("cache"),
        &home.join("tmp"),
    ] {
        fs::create_dir_all(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let runtime = PathBuf::from("/dev/shm").join(format!("cl-pi-l2-{}", Uuid::now_v7()));
    fs::create_dir(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    let loopback = format!("http://127.0.0.1:{}", stub.port);
    let home_s = home.to_string_lossy().into_owned();
    let config_s = home.join("config").to_string_lossy().into_owned();
    let data_s = home.join("data").to_string_lossy().into_owned();
    let state_s = home.join("state").to_string_lossy().into_owned();
    let cache_s = home.join("cache").to_string_lossy().into_owned();
    let tmp_s = home.join("tmp").to_string_lossy().into_owned();
    let runtime_s = runtime.to_string_lossy().into_owned();
    let owner_s = owner.to_string_lossy().into_owned();
    let extra_spec = format!("[pi]\nexecutable = \"{pi}\"\nagent_dir = \"{owner_s}\"\n");
    let env: Vec<(&str, &str)> = vec![
        ("CANTERLOT_TEST_SEAMS_GO_EXECUTION", "1"),
        ("CANTERLOT_GO_L2_ISOLATED", "1"),
        ("CANTERLOT_PI_GO_LOOPBACK", &loopback),
        ("HOME", &home_s),
        ("XDG_CONFIG_HOME", &config_s),
        ("XDG_DATA_HOME", &data_s),
        ("XDG_STATE_HOME", &state_s),
        ("XDG_CACHE_HOME", &cache_s),
        ("TMPDIR", &tmp_s),
        ("XDG_RUNTIME_DIR", &runtime_s),
    ];
    let mut harness = Harness::start_named_layout(&env, "1s", &extra_spec).await;
    harness.attach_and_ship(0).await;
    let data = harness._root.path().join("data");
    let profile = GoProfiles::new(&data)
        .create(
            "go-primary",
            &["pi".to_owned()],
            true,
            true,
            b"synthetic-pi-supervisor-l2-key-0001",
        )
        .expect("create profile");
    let paid = canterlot_proto::worker::v1::GoExecutionBinding {
        account: profile.account.clone(),
        profile_id: profile.profile_id.clone(),
        binding_revision: profile.binding_revision.clone(),
        harness: "pi".into(),
        model: "opencode-go/deepseek-v4.1-flash".into(),
        pricing: GoPricing::Paid as i32,
    };
    let mut free = paid.clone();
    free.model = "opencode-go/subq-savant-1.4-free".into();
    free.pricing = GoPricing::Free as i32;
    let (_start, ipc) = named_pi_start_commands(&harness, &paid);
    harness.send(down::Msg::GoStart(ipc)).await;
    harness
        .next_message(|message| matches!(message, up::Msg::CliStarted(_)))
        .await;

    let switch_free = named_pi_input_command(&harness, &free, Some(&free.model), "L2-FREE-SWITCH");
    let first = Uuid::parse_str(&switch_free.command_id).unwrap();
    named_pi_deliver(&mut harness, &free, switch_free).await;
    harness
        .wait_records("pi free switch", |b| {
            b.iter().any(
                |body| matches!(body, Body::InputAccepted(f) if f.command_id == first.to_string()),
            ) && run_finished(b, first)
        })
        .await;
    let next_free = named_pi_input_command(&harness, &free, None, "L2-FREE-NEXT");
    let second = Uuid::parse_str(&next_free.command_id).unwrap();
    named_pi_deliver(&mut harness, &free, next_free).await;
    harness
        .wait_records("pi free next", |b| {
            b.iter().any(
                |body| matches!(body, Body::InputAccepted(f) if f.command_id == second.to_string()),
            ) && run_finished(b, second)
        })
        .await;

    // Разрыв управляющего соединения не теряет действующую границу и не повторяет ввод.
    let conn = harness.conn.take().expect("attached");
    conn.detach().await;
    let mut conn = connect(&harness.exec_dir).await;
    write_message(
        &mut conn.write,
        &harness.attach_message(&harness.secret.clone(), 1, 1, harness.execution_id),
    )
    .await
    .unwrap();
    let _ = conn.rx.recv().await.expect("reattached");
    harness.conn = Some(conn);
    harness
        .send(down::Msg::ShipFrom(ShipFrom { committed_seq: 0 }))
        .await;

    let switch_paid = named_pi_input_command(&harness, &paid, Some(&paid.model), "L2-PAID-SWITCH");
    let third = Uuid::parse_str(&switch_paid.command_id).unwrap();
    named_pi_deliver(&mut harness, &paid, switch_paid).await;
    harness
        .wait_records("pi paid switch", |b| {
            b.iter().any(
                |body| matches!(body, Body::InputAccepted(f) if f.command_id == third.to_string()),
            ) && run_finished(b, third)
        })
        .await;
    let next_paid = named_pi_input_command(&harness, &paid, None, "L2-PAID-NEXT");
    let fourth = Uuid::parse_str(&next_paid.command_id).unwrap();
    named_pi_deliver(&mut harness, &paid, next_paid).await;
    let bodies = harness
        .wait_records("pi paid next", |b| {
            b.iter().any(
                |body| matches!(body, Body::InputAccepted(f) if f.command_id == fourth.to_string()),
            ) && run_finished(b, fourth)
        })
        .await;
    for id in [first, second, third, fourth] {
        assert_eq!(transmissions(&bodies, id), 1, "one send for {id}");
    }
    let requests = stub.requests();
    let models: Vec<String> = requests
        .iter()
        .filter_map(|request| request.get("model").and_then(|model| model.as_str()))
        .map(str::to_owned)
        .collect();
    assert!(models.len() >= 4, "four transmitted model requests");
    assert!(
        models[..models.len() / 2]
            .iter()
            .all(|m| m.ends_with("subq-savant-1.4-free")),
        "first half must use free model"
    );
    assert!(
        models[models.len() / 2..]
            .iter()
            .all(|m| m.ends_with("deepseek-v4.1-flash")),
        "second half must use paid model"
    );
    for text in [
        "L2-FREE-SWITCH",
        "L2-FREE-NEXT",
        "L2-PAID-SWITCH",
        "L2-PAID-NEXT",
    ] {
        assert!(
            requests
                .iter()
                .any(|request| serde_json::to_string(request).unwrap().contains(text)),
            "named input reaches the provider: {text}"
        );
        assert!(
            requests.iter().all(|request| serde_json::to_string(request)
                .unwrap()
                .matches(text)
                .count()
                <= 1),
            "named input reaches each provider request at most once: {text}"
        );
    }
    harness.shutdown().await;
}

async fn start_pi_compaction(script: &str, flags: &str) -> (Harness, TempDir, TempDir) {
    let script_dir = TempDir::new().unwrap();
    let path = script_dir.path().join("compact-script.jsonl");
    fs::write(&path, script).unwrap();
    let (harness, pi_dir) = start_pi_with_script(&path, "owner", flags, None, false, true).await;
    (harness, pi_dir, script_dir)
}

async fn wait_for_path(harness: &mut Harness, path: &Path) {
    let mut attempts = 0;
    while !path.exists() {
        harness.pump(Duration::from_millis(5)).await;
        attempts += 1;
        assert!(attempts < 20_000, "{} never appeared", path.display());
    }
}

async fn release_compact_gate(hold: &TempDir) {
    UnixStream::connect(hold.path().join("compact-release.sock"))
        .await
        .expect("compact gate socket");
}

fn synthetic_compaction_result(tokens: u64) -> serde_json::Value {
    serde_json::json!({
        "summary": "synthetic summary",
        "firstKeptEntryId": "entry-synthetic",
        "tokensBefore": tokens,
        "estimatedTokensAfter": 10,
    })
}

fn compact_script_ok() -> String {
    format!(
        "> {{\"id\":\"c0\",\"type\":\"compact\"}}\n{}\n{}\n{}\n",
        serde_json::json!({"type": "compaction_start", "reason": "manual"}),
        serde_json::json!({
            "type": "compaction_end",
            "reason": "manual",
            "result": synthetic_compaction_result(9000),
            "aborted": false,
            "willRetry": false,
        }),
        serde_json::json!({
            "type": "response",
            "command": "compact",
            "success": true,
            "data": synthetic_compaction_result(9000),
        }),
    )
}

#[tokio::test]
async fn pi_context_before_input_is_execution_scoped_and_capability_gated() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("stats.jsonl");
    fs::write(
        &path,
        r#"> {"type":"get_session_stats"}
{"type":"response","command":"get_session_stats","success":true,"data":{"contextUsage":{"tokens":300000,"contextWindow":272000}}}
{"type":"extension_error"}
"#,
    )
    .unwrap();
    for enabled in [true, false] {
        let (mut harness, _pi) =
            start_pi_with_script(&path, "owner", "", None, false, enabled).await;
        let bodies = harness
            .wait_records("after startup stats", |b| {
                b.iter().any(|body| matches!(body, Body::AdapterDiagnostic(d) if d.event_type == "extension_error"))
            })
            .await;
        let samples: Vec<_> = bodies
            .iter()
            .filter_map(|body| match body {
                Body::ContextProgress(f) => Some(f),
                _ => None,
            })
            .collect();
        assert_eq!(samples.len(), usize::from(enabled));
        if enabled {
            let sample = samples[0];
            assert_eq!(sample.execution_id, harness.execution_id.to_string());
            assert_eq!(sample.generation, 1);
            assert_eq!(
                (sample.context_tokens, sample.context_window_tokens),
                (300_000, 272_000)
            );
        }
        assert!(
            !bodies
                .iter()
                .any(|body| matches!(body, Body::RunFinished(_) | Body::TransmissionStarted(_)))
        );
        harness.shutdown().await;
    }
}

/// Медленное ручное сжатие Pi через настоящий супервизор: старт виден до
/// отпускания барьера, ввод держится, отмена и повтор команды обслуживаются,
/// а терминальный статус и запуск ввода идут в причинном порядке.
#[tokio::test]
async fn pi_compact_slow_holds_input_and_completes_in_order() {
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let flags = format!("--compact-gate '{gate}'");
    let (mut harness, _pi, _script) = start_pi_compaction(&compact_script_ok(), &flags).await;
    harness
        .wait_records("pi ready", |b| {
            b.iter().any(
                |body| matches!(body, Body::PhaseChanged(fact) if fact.phase == "awaiting_input"),
            )
        })
        .await;

    let compact = Uuid::now_v7();
    harness
        .send(down::Msg::Compact(CompactRequest {
            command_id: compact.to_string(),
            dispatch_attempt: 1,
        }))
        .await;
    let bodies = harness
        .wait_records("compaction accepted and started", |b| {
            b.iter().any(|body| {
                matches!(
                    body,
                    Body::CompactionStatus(fact)
                        if fact.command_id == compact.to_string()
                )
            }) && b
                .iter()
                .any(|body| matches!(body, Body::CompactionEvent(fact) if fact.started))
        })
        .await;
    let statuses: Vec<_> = bodies
        .iter()
        .filter_map(|body| match body {
            Body::CompactionStatus(fact) if fact.command_id == compact.to_string() => Some(fact),
            _ => None,
        })
        .collect();
    assert_eq!(statuses.len(), 1, "{statuses:?}");
    assert_eq!(statuses[0].state, CompactionState::SentToAgent as i32);
    assert!(
        !bodies.iter().any(|body| matches!(
            body,
            Body::CompactionEvent(fact) if !fact.started
        )),
        "the end must still be behind the barrier"
    );
    wait_for_path(&mut harness, &hold.path().join("compact-hold")).await;

    // Повтор той же команды и отмена ожидающего ввода не должны ждать сжатие.
    harness
        .send(down::Msg::Compact(CompactRequest {
            command_id: compact.to_string(),
            dispatch_attempt: 1,
        }))
        .await;
    let held = Uuid::now_v7();
    assert_eq!(
        harness
            .deliver(held, 1, "held while compacting")
            .await
            .result,
        "accepted_for_gate"
    );
    harness
        .send(down::Msg::Cancel(CancelInput {
            target_command_id: held.to_string(),
            target_dispatch_attempt: 1,
        }))
        .await;
    let bodies = harness
        .wait_records("cancel while compact held", |b| {
            b.iter().any(|body| {
                matches!(
                    body,
                    Body::CancelWon(fact) if fact.command_id == held.to_string()
                )
            })
        })
        .await;
    assert!(
        !bodies.iter().any(|body| matches!(
            body,
            Body::CompactionStatus(fact)
                if fact.command_id == compact.to_string()
                    && fact.state != CompactionState::SentToAgent as i32
        )),
        "no terminal status while the barrier holds"
    );
    assert!(!bodies.iter().any(|body| matches!(
        body,
        Body::TransmissionStarted(fact) if fact.command_id == held.to_string()
    )));

    let allowed = Uuid::now_v7();
    assert_eq!(
        harness.deliver(allowed, 1, "after compaction").await.result,
        "accepted_for_gate"
    );
    release_compact_gate(&hold).await;
    let bodies = harness
        .wait_records("compaction completed and next input ran", |b| {
            b.iter().any(|body| {
                matches!(
                    body,
                    Body::CompactionStatus(fact)
                        if fact.command_id == compact.to_string()
                            && fact.state == CompactionState::Completed as i32
                )
            }) && b.iter().any(|body| {
                matches!(
                    body,
                    Body::RunFinished(fact) if fact.input_command_id == allowed.to_string()
                )
            })
        })
        .await;

    let sent = index(&bodies, |body| {
        matches!(
            body,
            Body::CompactionStatus(fact)
                if fact.command_id == compact.to_string()
                    && fact.state == CompactionState::SentToAgent as i32
        )
    })
    .expect("SentToAgent");
    let started = index(
        &bodies,
        |body| matches!(body, Body::CompactionEvent(fact) if fact.started),
    )
    .expect("started episode");
    let finished = index(
        &bodies,
        |body| matches!(body, Body::CompactionEvent(fact) if !fact.started),
    )
    .expect("finished episode");
    let completed = index(&bodies, |body| {
        matches!(
            body,
            Body::CompactionStatus(fact)
                if fact.command_id == compact.to_string()
                    && fact.state == CompactionState::Completed as i32
        )
    })
    .expect("Completed");
    let transmitted = index(&bodies, |body| {
        matches!(
            body,
            Body::TransmissionStarted(fact) if fact.command_id == allowed.to_string()
        )
    })
    .expect("next input transmitted");
    assert!(
        sent < started && started < finished && finished < completed && completed < transmitted,
        "order: sent={sent} started={started} finished={finished} completed={completed} transmitted={transmitted}"
    );

    let episode_start = bodies
        .iter()
        .find_map(|body| match body {
            Body::CompactionEvent(fact) if fact.started => Some(fact),
            _ => None,
        })
        .unwrap();
    let episode_finish = bodies
        .iter()
        .find_map(|body| match body {
            Body::CompactionEvent(fact) if !fact.started => Some(fact),
            _ => None,
        })
        .unwrap();
    assert_eq!(episode_start.id, episode_finish.id);
    assert!(episode_start.manual && episode_finish.manual);
    assert!(episode_finish.ok);
    assert_eq!(episode_finish.pre_tokens, 9000);

    let statuses: Vec<_> = bodies
        .iter()
        .filter_map(|body| match body {
            Body::CompactionStatus(fact) if fact.command_id == compact.to_string() => Some(fact),
            _ => None,
        })
        .collect();
    assert_eq!(statuses.len(), 2, "one intent and one terminal status");
    assert_eq!(statuses[0].state, CompactionState::SentToAgent as i32);
    assert_eq!(statuses[1].state, CompactionState::Completed as i32);
    assert!(
        !bodies.iter().any(|body| matches!(
            body,
            Body::TransmissionStarted(fact) if fact.command_id == held.to_string()
        )),
        "cancelled input never reaches the agent"
    );
    let debug = format!("{bodies:?}");
    assert!(!debug.contains("synthetic summary"), "{debug}");
    harness.shutdown().await;
}

/// Отрицательный ответ до старта: команда получает один терминальный отказ,
/// эпизода в ленте нет, удержание снято и ожидающий ввод уходит после отказа.
#[tokio::test]
async fn pi_compact_negative_prestart_releases_input_and_fails_once() {
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let flags = format!("--compact-refused --compact-gate '{gate}'");
    let (mut harness, _pi, _script) = start_pi_compaction("", &flags).await;
    harness
        .wait_records("pi ready", |b| {
            b.iter().any(
                |body| matches!(body, Body::PhaseChanged(fact) if fact.phase == "awaiting_input"),
            )
        })
        .await;
    let compact = Uuid::now_v7();
    harness
        .send(down::Msg::Compact(CompactRequest {
            command_id: compact.to_string(),
            dispatch_attempt: 1,
        }))
        .await;
    let bodies = harness
        .wait_records("negative compaction accepted", |b| {
            b.iter().any(|body| {
                matches!(
                    body,
                    Body::CompactionStatus(fact)
                        if fact.command_id == compact.to_string()
                )
            })
        })
        .await;
    let statuses: Vec<_> = bodies
        .iter()
        .filter_map(|body| match body {
            Body::CompactionStatus(fact) if fact.command_id == compact.to_string() => Some(fact),
            _ => None,
        })
        .collect();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].state, CompactionState::SentToAgent as i32);
    wait_for_path(&mut harness, &hold.path().join("compact-hold")).await;
    let input = Uuid::now_v7();
    assert_eq!(
        harness
            .deliver(input, 1, "after refused compaction")
            .await
            .result,
        "accepted_for_gate"
    );
    release_compact_gate(&hold).await;
    let bodies = harness
        .wait_records("failed compaction and released input", |b| {
            b.iter().any(|body| {
                matches!(
                    body,
                    Body::CompactionStatus(fact)
                        if fact.command_id == compact.to_string()
                            && fact.state == CompactionState::Failed as i32
                )
            }) && b.iter().any(|body| {
                matches!(
                    body,
                    Body::RunFinished(fact) if fact.input_command_id == input.to_string()
                )
            })
        })
        .await;
    assert!(
        !bodies
            .iter()
            .any(|body| matches!(body, Body::CompactionEvent(_))),
        "a negative pre-start RPC has no timeline episode"
    );
    let failed = index(&bodies, |body| {
        matches!(
            body,
            Body::CompactionStatus(fact)
                if fact.command_id == compact.to_string()
                    && fact.state == CompactionState::Failed as i32
        )
    })
    .unwrap();
    let transmitted = index(&bodies, |body| {
        matches!(
            body,
            Body::TransmissionStarted(fact) if fact.command_id == input.to_string()
        )
    })
    .unwrap();
    assert!(failed < transmitted, "input waits for the terminal status");
    let statuses: Vec<_> = bodies
        .iter()
        .filter_map(|body| match body {
            Body::CompactionStatus(fact) if fact.command_id == compact.to_string() => Some(fact),
            _ => None,
        })
        .collect();
    assert_eq!(statuses.len(), 2);
    assert!(
        statuses
            .iter()
            .all(|fact| fact.state != CompactionState::Completed as i32
                && fact.state != CompactionState::Superseded as i32)
    );
    assert!(!format!("{bodies:?}").contains("Nothing to compact"));
    harness.shutdown().await;
}

/// Остановка во время удерживаемого сжатия отвечает и даёт один `Superseded`,
/// не дожидаясь конца генерации суммы.
#[tokio::test]
async fn pi_compact_stop_supersedes_while_barrier_held() {
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let flags = format!("--compact-gate '{gate}'");
    let (mut harness, _pi, _script) = start_pi_compaction(&compact_script_ok(), &flags).await;
    harness
        .wait_records("pi ready", |b| {
            b.iter().any(
                |body| matches!(body, Body::PhaseChanged(fact) if fact.phase == "awaiting_input"),
            )
        })
        .await;
    let compact = Uuid::now_v7();
    harness
        .send(down::Msg::Compact(CompactRequest {
            command_id: compact.to_string(),
            dispatch_attempt: 1,
        }))
        .await;
    let bodies = harness
        .wait_records("compaction accepted and started", |b| {
            b.iter().any(|body| {
                matches!(
                    body,
                    Body::CompactionStatus(fact)
                        if fact.command_id == compact.to_string()
                )
            }) && b
                .iter()
                .any(|body| matches!(body, Body::CompactionEvent(fact) if fact.started))
        })
        .await;
    let statuses: Vec<_> = bodies
        .iter()
        .filter_map(|body| match body {
            Body::CompactionStatus(fact) if fact.command_id == compact.to_string() => Some(fact),
            _ => None,
        })
        .collect();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].state, CompactionState::SentToAgent as i32);
    wait_for_path(&mut harness, &hold.path().join("compact-hold")).await;
    harness
        .send(down::Msg::Stop(StopRequest {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            force: true,
            ..Default::default()
        }))
        .await;
    let bodies = harness
        .wait_records("stopped with superseded compaction", |b| {
            b.iter().any(|body| matches!(
                body,
                Body::CompactionStatus(fact)
                    if fact.command_id == compact.to_string()
            )) && b.iter().any(|body| {
                matches!(body, Body::ExecutionState(fact) if fact.state == "stopped" || fact.state == "failed")
            })
        })
        .await;
    let statuses: Vec<_> = bodies
        .iter()
        .filter_map(|body| match body {
            Body::CompactionStatus(fact) if fact.command_id == compact.to_string() => Some(fact),
            _ => None,
        })
        .collect();
    assert_eq!(statuses.len(), 2, "{statuses:?}");
    assert_eq!(statuses[0].state, CompactionState::SentToAgent as i32);
    assert_eq!(statuses[1].state, CompactionState::Superseded as i32);
    assert!(statuses.iter().all(|fact| {
        fact.state != CompactionState::Completed as i32
            && fact.state != CompactionState::Failed as i32
    }));
    let _ = harness.wait_exit().await;
}

/// Старт ручного сжатия и точный положительный ответ без `compaction_end`:
/// фаза возвращается из обслуживания контекста, эпизод закрывается один раз
/// отказом, удержание снимается, второй строки истории нет.
#[tokio::test]
async fn pi_compact_started_without_end_clears_phase_and_closes_one_episode() {
    let script = format!(
        "> {{\"id\":\"c0\",\"type\":\"compact\"}}\n{}\n{}\n",
        serde_json::json!({"type": "compaction_start", "reason": "manual"}),
        serde_json::json!({
            "type": "response",
            "command": "compact",
            "success": true,
            "data": synthetic_compaction_result(120),
        }),
    );
    let (mut harness, _pi, _script) = start_pi_compaction(&script, "").await;
    harness
        .wait_records("pi ready", |b| {
            b.iter().any(
                |body| matches!(body, Body::PhaseChanged(fact) if fact.phase == "awaiting_input"),
            )
        })
        .await;
    let compact = Uuid::now_v7();
    harness
        .send(down::Msg::Compact(CompactRequest {
            command_id: compact.to_string(),
            dispatch_attempt: 1,
        }))
        .await;
    let bodies = harness
        .wait_records("terminal without end", |b| {
            b.iter().any(|body| {
                matches!(
                    body,
                    Body::CompactionStatus(fact)
                        if fact.command_id == compact.to_string()
                            && fact.state == CompactionState::Failed as i32
                )
            }) && b
                .iter()
                .any(|body| matches!(body, Body::CompactionEvent(fact) if !fact.started))
        })
        .await;
    let last_phase = bodies
        .iter()
        .rev()
        .find_map(|body| match body {
            Body::PhaseChanged(fact) => Some(fact.phase.as_str()),
            _ => None,
        })
        .expect("phase");
    assert_eq!(last_phase, "generating", "{bodies:?}");
    let starts: Vec<_> = bodies
        .iter()
        .filter_map(|body| match body {
            Body::CompactionEvent(fact) if fact.started => Some(fact),
            _ => None,
        })
        .collect();
    let finishes: Vec<_> = bodies
        .iter()
        .filter_map(|body| match body {
            Body::CompactionEvent(fact) if !fact.started => Some(fact),
            _ => None,
        })
        .collect();
    assert_eq!(starts.len(), 1, "{bodies:?}");
    assert_eq!(finishes.len(), 1, "{bodies:?}");
    assert_eq!(starts[0].id, finishes[0].id);
    assert!(finishes[0].manual && !finishes[0].ok);
    let statuses: Vec<_> = bodies
        .iter()
        .filter_map(|body| match body {
            Body::CompactionStatus(fact) if fact.command_id == compact.to_string() => Some(fact),
            _ => None,
        })
        .collect();
    assert_eq!(statuses.len(), 2);
    assert_eq!(statuses[0].state, CompactionState::SentToAgent as i32);
    assert_eq!(statuses[1].state, CompactionState::Failed as i32);
    let input = Uuid::now_v7();
    assert_eq!(
        harness
            .deliver(input, 1, "after broken compact")
            .await
            .result,
        "accepted_for_gate"
    );
    harness
        .wait_records("input released after failed compact", |b| {
            b.iter().any(|body| {
                matches!(
                    body,
                    Body::RunFinished(fact) if fact.input_command_id == input.to_string()
                )
            })
        })
        .await;
    harness.shutdown().await;
}

/// Настоящий супервизор Pi с настроенной меткой: текстовый упор в лимит
/// выходит в журнал фактом `LimitReached` с меткой Pi, а не `owner`.
#[tokio::test]
async fn pi_limit_fact_carries_the_configured_pi_account() {
    let (mut harness, _pi) =
        start_pi_with_account("provider_limit", "owner", "", Some("b-pi"), true).await;
    let id = Uuid::now_v7();
    harness.deliver(id, 1, "Say hi").await;
    let bodies = harness
        .wait_records("limit reached", |b| {
            b.iter().any(|body| matches!(body, Body::LimitReached(_)))
        })
        .await;
    let reached = bodies
        .iter()
        .find_map(|body| match body {
            Body::LimitReached(fact) => Some(fact),
            _ => None,
        })
        .expect("LimitReached");
    assert_eq!(reached.provider, "pi");
    assert_eq!(reached.account, "b-pi");
    assert_eq!(reached.input_command_id, id.to_string());
    assert_eq!(reached.model, "");
    harness.shutdown().await;
}

/// Pi на двойнике `fake-pi` через настоящий супервизор: после конца первого
/// хода адаптер должен сообщить о готовности, иначе второй ввод остаётся на
/// машине и не уходит в CLI.
#[tokio::test]
async fn pi_second_input_is_transmitted_after_the_first_turn() {
    let (mut harness, _pi) = start_pi("turn", "owner").await;
    let (first, second) = (Uuid::now_v7(), Uuid::now_v7());
    harness.deliver(first, 1, "Say hi").await;
    harness.deliver(second, 1, "Again").await;
    let bodies = harness
        .wait_records("second run finished", |b| run_finished(b, second))
        .await;
    let accepted = |id: Uuid| {
        index(
            &bodies,
            |b| matches!(b, Body::InputAccepted(f) if f.command_id == id.to_string()),
        )
    };
    let finished = |id: Uuid| {
        index(
            &bodies,
            |b| matches!(b, Body::RunFinished(f) if f.input_command_id == id.to_string()),
        )
    };
    let first_done = finished(first).expect("first run finished");
    let second_accepted = accepted(second).expect("second input accepted");
    assert!(accepted(first).is_some_and(|i| i < first_done));
    assert!(first_done < second_accepted);
    assert!(second_accepted < finished(second).unwrap());
    assert_eq!(transmissions(&bodies, second), 1);
    harness.shutdown().await;
}

/// Прямой `prompt` Pi на настоящем супервизоре: ответ за сроком передачи даёт
/// одно неподтверждение с точной попыткой, а позднее настоящее доказательство
/// записывает приём ровно один раз. Передача одна, второй ход не открывается.
#[tokio::test]
async fn pi_late_prompt_proof_is_recorded_once_by_the_supervisor() {
    let hold = TempDir::new().unwrap();
    let gate = hold.path().to_string_lossy().into_owned();
    let (mut harness, _pi) =
        start_pi_with_flags("turn", "owner", &format!("--prompt-gate {gate}")).await;
    let id = Uuid::now_v7();
    let command_id = id.to_string();
    harness.deliver(id, 1, "Say hi").await;
    let bodies = harness
        .wait_records("one unconfirmed direct prompt", |b| {
            b.iter().any(
                |body| matches!(body, Body::AcceptanceUnconfirmed(fact) if fact.command_id == command_id),
            )
        })
        .await;
    let unconfirmed: Vec<_> = bodies
        .iter()
        .filter_map(|body| match body {
            Body::AcceptanceUnconfirmed(fact) if fact.command_id == command_id => Some(fact),
            _ => None,
        })
        .collect();
    assert_eq!(unconfirmed.len(), 1, "{bodies:?}");
    assert_eq!(unconfirmed[0].dispatch_attempt, 1);
    assert_eq!(unconfirmed[0].reason, "undetermined");
    assert!(
        bodies.iter().all(
            |body| !matches!(body, Body::InputAccepted(fact) if fact.command_id == command_id)
        ),
        "no acceptance is synthesized before the proof: {bodies:?}"
    );
    assert!(
        hold.path().join("prompt-requested").exists(),
        "the fake holds the prompt response"
    );
    UnixStream::connect(hold.path().join("prompt-release.sock"))
        .await
        .expect("prompt gate socket");
    let bodies = harness
        .wait_records("late proof and the end of the turn", |b| {
            run_finished(b, id)
                && b.iter().any(
                    |body| matches!(body, Body::InputAccepted(fact) if fact.command_id == command_id),
                )
        })
        .await;
    let accepted: Vec<_> = bodies
        .iter()
        .filter_map(|body| match body {
            Body::InputAccepted(fact) if fact.command_id == command_id => Some(fact),
            _ => None,
        })
        .collect();
    assert_eq!(accepted.len(), 1, "{bodies:?}");
    assert_eq!(accepted[0].dispatch_attempt, 1);
    assert_eq!(transmissions(&bodies, id), 1, "one prompt only");
    harness.shutdown().await;
}

/// Смена инструкций перезапускает Pi внутри того же исполнения. Карточка нового
/// процесса обязана открыться: сопровождение помнит id запросов прежнего и
/// повтор молча пропускает, а Pi ждал бы ответа вечно.
#[tokio::test]
async fn pi_card_after_an_instruction_restart_is_opened_and_answered() {
    let (mut harness, _pi) = start_pi("gate_ask_allow", "ask").await;
    let opened = |bodies: &[Body]| -> Vec<String> {
        bodies
            .iter()
            .filter_map(|body| match body {
                Body::RequestOpened(request) => Some(request.request_id.clone()),
                _ => None,
            })
            .collect()
    };
    let restart = SettingsOverride {
        instructions: Some(Instructions {
            mode: "preset".into(),
            text: "CANARY_B".into(),
            preset_id: Uuid::nil().to_string(),
            revision: 1,
            title: "Пресет".into(),
        }),
        ..Default::default()
    };
    for (turn, settings) in [None, Some(restart)].into_iter().enumerate() {
        let id = Uuid::now_v7();
        let mut command = harness.command(id, 1, "Run the gated tool", 1);
        if let Some(Kind::DeliverInput(input)) = command.kind.as_mut() {
            input.settings = settings;
        }
        harness.deliver_command(command).await;
        let bodies = harness
            .wait_records("a card of this turn", |b| opened(b).len() > turn)
            .await;
        let request_id = opened(&bodies)[turn].clone();
        harness
            .send(down::Msg::DeliverDecision(DeliverDecision {
                request_id: request_id.clone(),
                decision_id: Uuid::now_v7().to_string(),
                generation: 1,
                kind: "permission".into(),
                decision_payload_json: serde_json::to_vec(&DecisionPayload::Permission {
                    behavior: PermissionBehavior::Allow,
                    message: None,
                })
                .unwrap(),
            }))
            .await;
        harness
            .wait_records("decision applied and the turn finished", |b| {
                b.iter()
                    .any(|x| matches!(x, Body::DecisionApplied(f) if f.request_id == request_id))
                    && run_finished(b, id)
            })
            .await;
    }
    let ids = opened(&harness.records.values().cloned().collect::<Vec<_>>());
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert_ne!(ids[0], ids[1]);
    harness.shutdown().await;
}

#[tokio::test]
async fn cancel_before_transmission_wins_and_after_loses() {
    use canterlot_proto::worker::v1::CancelInput;
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let (first, second) = (Uuid::now_v7(), Uuid::now_v7());
    // Первый ход держится дольше любого ожидания теста: отмена второго обязана
    // застать его в очереди, даже если обработка управления отстаёт под
    // нагрузкой на целый ход. Фиксированные 800 мс здесь падали: управление
    // успевало дойти лишь после конца хода и отмены уже проигрывали.
    harness
        .deliver(first, 1, &script(r#"{"delta":"a"},{"delay_ms":60000}"#))
        .await;
    // Сигнал, что первый ход занял слот: второй встанет за ним в очередь.
    harness
        .wait_records("first transmitting", |b| transmissions(b, first) > 0)
        .await;
    harness.deliver(second, 1, "queued").await;
    harness
        .send(down::Msg::Cancel(CancelInput {
            target_command_id: second.to_string(),
            target_dispatch_attempt: 1,
        }))
        .await;
    harness.wait_records("cancel_won", |b| b.iter().any(|x| matches!(x, Body::CancelWon(f) if f.command_id == second.to_string() && f.dispatch_attempt == 1))).await;
    harness
        .send(down::Msg::Cancel(CancelInput {
            target_command_id: first.to_string(),
            target_dispatch_attempt: 1,
        }))
        .await;
    harness
        .wait_records("cancel_lost", |b| {
            b.iter()
                .any(|x| matches!(x, Body::CancelLost(f) if f.command_id == first.to_string()))
        })
        .await;
    let ack = harness.deliver(second, 2, "later attempt").await;
    assert_eq!(
        ack.result, "duplicate",
        "a cancelled input stays cancelled for later attempts"
    );
    let bodies: Vec<_> = harness.records.values().cloned().collect();
    // Первый ход всё ещё идёт (конца хода в записях нет), поэтому слот никому
    // не отдавался: отсутствие передачи второго выводится из записей, а не
    // из паузы.
    assert!(
        !run_finished(&bodies, first),
        "the first turn still holds the slot"
    );
    assert_eq!(
        transmissions(&bodies, second),
        0,
        "a cancelled input is never transmitted, later attempts included"
    );
    assert!(
        !bodies
            .iter()
            .any(|b| matches!(b, Body::CancelWon(f) if f.command_id == first.to_string()))
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn withdraw_after_transmission_is_refused_too_late() {
    use canterlot_proto::worker::v1::WithdrawInput;
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let (first, second) = (Uuid::now_v7(), Uuid::now_v7());
    // Первый ход держится дольше любого ожидания теста: отзыв второго обязан
    // застать его в очереди, даже если обработка управления отстаёт под
    // нагрузкой на целый ход.
    harness
        .deliver(first, 1, &script(r#"{"delta":"a"},{"delay_ms":60000}"#))
        .await;
    // Сигнал, что первый ход занял слот: второй встанет за ним в очередь.
    harness
        .wait_records("first transmitting", |b| transmissions(b, first) > 0)
        .await;
    harness.deliver(second, 1, "queued").await;
    harness
        .send(down::Msg::Withdraw(WithdrawInput {
            target_command_id: first.to_string(),
            target_dispatch_attempt: 1,
        }))
        .await;
    harness.wait_records("too_late", |b| b.iter().any(|x| matches!(x, Body::WithdrawRefused(f) if f.command_id == first.to_string() && f.reason == "too_late"))).await;
    harness
        .send(down::Msg::Withdraw(WithdrawInput {
            target_command_id: second.to_string(),
            target_dispatch_attempt: 1,
        }))
        .await;
    harness.wait_records("withdrawn", |b| b.iter().any(|x| matches!(x, Body::InputWithdrawn(f) if f.command_id == second.to_string() && f.dispatch_attempt == 1))).await;
    let bodies: Vec<_> = harness.records.values().cloned().collect();
    // Первый ход всё ещё идёт (конца хода в записях нет), поэтому слот никому
    // не отдавался: отсутствие передачи второго выводится из записей, а не
    // из ожидания конца хода.
    assert!(
        !run_finished(&bodies, first),
        "the first turn still holds the slot"
    );
    assert_eq!(transmissions(&bodies, second), 0);
    assert!(
        !bodies
            .iter()
            .any(|b| matches!(b, Body::InputWithdrawn(f) if f.command_id == first.to_string()))
    );
    harness.shutdown().await;
}

fn interrupt_states(bodies: &[Body], id: Uuid) -> Vec<i32> {
    bodies
        .iter()
        .filter_map(|b| match b {
            Body::InterruptStatus(f) if f.command_id == id.to_string() => Some(f.state),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn interrupt_not_applicable_without_a_turn() {
    use canterlot_proto::worker::ipc::InterruptRequest;
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let id = Uuid::now_v7();
    for _ in 0..2 {
        harness
            .send(down::Msg::Interrupt(InterruptRequest {
                command_id: id.to_string(),
                dispatch_attempt: 1,
                ..Default::default()
            }))
            .await;
    }
    harness
        .wait_records("not_applicable", |b| !interrupt_states(b, id).is_empty())
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    harness.pump(Duration::from_millis(100)).await;
    let bodies: Vec<_> = harness.records.values().cloned().collect();
    assert_eq!(
        interrupt_states(&bodies, id),
        vec![InterruptState::NotApplicable as i32],
        "idempotent and never sent to the agent"
    );
    harness.shutdown().await;
}

// Ход, начатый агентом без ввода: очередь его ждёт, а прерывание до него доходит.
#[tokio::test]
async fn interrupt_during_adopted_wake_turn_is_sent_to_agent() {
    use canterlot_proto::worker::ipc::InterruptRequest;
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let (first, interrupt, next) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    harness
        .deliver(first, 1, &script(r#"{"delta":"done"},{"wake_turn":true}"#))
        .await;
    harness
        .wait_records("wake turn", |b| {
            let finished = index(b, |x| matches!(x, Body::RunFinished(_)));
            let phase = b
                .iter()
                .rposition(|x| matches!(x, Body::PhaseChanged(p) if p.phase == "generating"));
            matches!((finished, phase), (Some(finished), Some(phase)) if finished < phase)
        })
        .await;
    harness.deliver(next, 1, "after the wake turn").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    harness.pump(Duration::from_millis(100)).await;
    assert!(
        !harness
            .records
            .values()
            .any(|b| matches!(b, Body::TransmissionStarted(f) if f.command_id == next.to_string())),
        "the next input waits for the adopted turn"
    );
    harness
        .send(down::Msg::Interrupt(InterruptRequest {
            command_id: interrupt.to_string(),
            dispatch_attempt: 1,
            ..Default::default()
        }))
        .await;
    let bodies = harness
        .wait_records("next turn after the interrupt", |b| run_finished(b, next))
        .await;
    assert_eq!(
        interrupt_states(&bodies, interrupt),
        vec![
            InterruptState::SentToAgent as i32,
            InterruptState::Acknowledged as i32,
            InterruptState::Completed as i32
        ]
    );
    let finished: Vec<(String, bool)> = bodies
        .iter()
        .filter_map(|b| match b {
            Body::RunFinished(f) => Some((f.input_command_id.clone(), f.adopted)),
            _ => None,
        })
        .collect();
    assert_eq!(
        finished,
        vec![
            (first.to_string(), false),
            (first.to_string(), true),
            (next.to_string(), false)
        ]
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn interrupt_keeps_or_exits_process_by_profile() {
    use canterlot_proto::worker::ipc::InterruptRequest;
    let long = script(r#"{"delta":"partial"},{"delay_ms":60000}"#);
    let mut keeps = Harness::start(&[]).await;
    keeps.attach_and_ship(0).await;
    keeps.start_cli("synthetic").await;
    let (first, interrupt, next) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    keeps.deliver(first, 1, &long).await;
    keeps
        .wait_records("block started", |b| {
            b.iter().any(|x| matches!(x, Body::BlockDelta(_)))
        })
        .await;
    keeps
        .send(down::Msg::Interrupt(InterruptRequest {
            command_id: interrupt.to_string(),
            dispatch_attempt: 1,
            ..Default::default()
        }))
        .await;
    let bodies = keeps
        .wait_records("interrupt completed", |b| {
            interrupt_states(b, interrupt).contains(&(InterruptState::Completed as i32))
        })
        .await;
    assert_eq!(
        interrupt_states(&bodies, interrupt),
        vec![
            InterruptState::SentToAgent as i32,
            InterruptState::Acknowledged as i32,
            InterruptState::Completed as i32
        ]
    );
    let finished = index(&bodies, |b| matches!(b, Body::RunFinished(_))).unwrap();
    let incomplete = index(&bodies, |b| matches!(b, Body::BlockIncomplete(_)))
        .expect("the interrupted block must be closed incomplete");
    assert!(incomplete < finished);
    assert!(
        !bodies.iter().any(|b| state(b, "stopping")),
        "the process profile keeps the execution running"
    );
    keeps.deliver(next, 1, "after interrupt").await;
    keeps
        .wait_records("next turn", |b| run_finished(b, next))
        .await;
    keeps.shutdown().await;

    let mut exits = Harness::start(&[]).await;
    exits.attach_and_ship(0).await;
    exits.start_cli("synthetic-exit-on-interrupt").await;
    let (first, interrupt) = (Uuid::now_v7(), Uuid::now_v7());
    exits.deliver(first, 1, &long).await;
    exits
        .wait_records("delta", |b| {
            b.iter().any(|x| matches!(x, Body::BlockDelta(_)))
        })
        .await;
    exits
        .send(down::Msg::Interrupt(InterruptRequest {
            command_id: interrupt.to_string(),
            dispatch_attempt: 1,
            ..Default::default()
        }))
        .await;
    let bodies = exits
        .wait_records("closed", |b| {
            b.iter().any(|x| matches!(x, Body::JournalClosed(_)))
        })
        .await;
    assert!(interrupt_states(&bodies, interrupt).ends_with(&[InterruptState::Completed as i32]));
    let stopping = index(&bodies, |b| state(b, "stopping")).unwrap();
    let stopped = index(&bodies, |b| matches!(b, Body::ExecutionState(f) if f.state == "stopped" && f.outcome == "user_stop")).expect("stopped(user_stop)");
    assert!(stopping < stopped);
    assert!(matches!(bodies.last(), Some(Body::JournalClosed(_))));
    assert!(exits.wait_exit().await.success());
}

#[tokio::test]
async fn stop_waits_for_group_empty_including_escaped_children() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let id = Uuid::now_v7();
    harness
        .deliver(
            id,
            1,
            &script(r#"{"detach_child":true},{"delta":"working"},{"hang":true}"#),
        )
        .await;
    harness
        .wait_records("delta", |b| {
            b.iter().any(|x| matches!(x, Body::BlockDelta(_)))
        })
        .await;
    let supervisor = harness.pid;
    let escaped = children_of(supervisor, "sleep");
    assert_eq!(
        escaped.len(),
        1,
        "the escaped tool process must be adopted by the supervisor"
    );
    harness
        .send(down::Msg::Stop(StopRequest {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            force: false,
            ..Default::default()
        }))
        .await;
    let bodies = harness
        .wait_records("closed", |b| {
            b.iter().any(|x| matches!(x, Body::JournalClosed(_)))
        })
        .await;
    let stopping = index(&bodies, |b| state(b, "stopping")).unwrap();
    let stopped = index(&bodies, |b| matches!(b, Body::ExecutionState(f) if f.state == "stopped" && f.outcome == "user_stop")).expect("stopped(user_stop)");
    assert!(stopping < stopped);
    assert!(
        escaped.iter().all(|pid| !alive(*pid)),
        "terminal state only after the escaped child is gone"
    );
    assert!(
        bodies.iter().any(|b| matches!(b, Body::BlockIncomplete(_))),
        "open blocks end incomplete"
    );
    assert!(matches!(bodies.last(), Some(Body::JournalClosed(_))));
    assert!(harness.wait_exit().await.success());
}

/// Запись в журнал исполнения отказывает, чтение работает. Сначала закрывается каталог:
/// после этого компактация не создаст новый сегмент, доступный для записи.
fn set_sj_writable(exec_dir: &Path, writable: bool) {
    let sj = exec_dir.join("sj");
    let (dir_mode, file_mode) = if writable {
        (0o700, 0o600)
    } else {
        (0o500, 0o400)
    };
    if !writable {
        fs::set_permissions(&sj, fs::Permissions::from_mode(dir_mode)).unwrap();
    }
    for entry in fs::read_dir(&sj).unwrap().flatten() {
        if entry.file_name().to_string_lossy().starts_with("seg-") {
            fs::set_permissions(entry.path(), fs::Permissions::from_mode(file_mode)).unwrap();
        }
    }
    if writable {
        fs::set_permissions(&sj, fs::Permissions::from_mode(dir_mode)).unwrap();
    }
}

fn durable_states(exec_dir: &Path) -> Vec<String> {
    let journal = Journal::open_read_only(&exec_dir.join("sj")).unwrap();
    journal
        .read_from(journal.first_seq(), usize::MAX)
        .unwrap()
        .into_iter()
        .filter_map(
            |record| match RecordBody::decode(record.payload.as_slice()).unwrap().body {
                Some(Body::ExecutionState(fact)) => Some(fact.state),
                _ => None,
            },
        )
        .collect()
}

/// Журнал исполнения перестал писаться (как при заполненном диске: чтение работает,
/// запись нет). Сопровождение не умирает и не убивает CLI за 200 мс: оно штатно
/// закрывает CLI, а итог `failed(storage_failure)` дописывает, когда запись вернулась.
#[tokio::test]
async fn journal_write_failure_stops_the_cli_and_ends_as_storage_failure() {
    use canterlot_proto::worker::ipc::InterruptRequest;
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    harness
        .deliver(
            Uuid::now_v7(),
            1,
            &script(r#"{"delta":"working"},{"hang":true}"#),
        )
        .await;
    harness
        .wait_records("delta", |b| {
            b.iter().any(|x| matches!(x, Body::BlockDelta(_)))
        })
        .await;
    let supervisor = harness.pid;
    let cli = children_of(supervisor, "synthetic-cli");
    assert_eq!(cli.len(), 1);

    set_sj_writable(&harness.exec_dir, false);
    // Любая следующая запись в журнал; здесь её вызывает прерывание хода.
    harness
        .send(down::Msg::Interrupt(InterruptRequest {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            ..Default::default()
        }))
        .await;
    // Управляющие сообщения обрабатываются по порядку: ответ на следующее значит, что
    // прерывание уже упёрлось в отказ записи, а сопровождение живо и отвечает.
    harness.deliver(Uuid::now_v7(), 1, "late input").await;
    assert!(
        alive(supervisor),
        "the supervisor must outlive the storage failure to report it"
    );
    let durable = durable_states(&harness.exec_dir);
    assert!(
        durable
            .iter()
            .all(|state| state == "starting" || state == "running"),
        "nothing can be written while the journal fails: {durable:?}"
    );

    set_sj_writable(&harness.exec_dir, true);
    let bodies = harness
        .wait_records("closed", |b| {
            b.iter().any(|x| matches!(x, Body::JournalClosed(_)))
        })
        .await;
    let stopping = index(&bodies, |b| state(b, "stopping")).expect("stopping");
    let failed = index(
        &bodies,
        |b| matches!(b, Body::ExecutionState(f) if f.state == "failed" && f.outcome == "storage_failure"),
    )
    .expect("failed(storage_failure)");
    assert!(stopping < failed);
    assert!(
        matches!(bodies.last(), Some(Body::JournalClosed(closed)) if closed.reason == "storage_failure")
    );
    assert!(
        bodies.iter().any(|b| matches!(b, Body::BlockIncomplete(_))),
        "open blocks end incomplete"
    );
    assert!(
        !alive(cli[0]),
        "the terminal state is written only after the CLI is gone"
    );
    assert!(harness.wait_exit().await.success());
}

#[tokio::test]
async fn force_stop_preempts_a_soft_close_in_progress() {
    const STUBBORN: &str = r#"#!/usr/bin/python3
import signal, sys, time
if '--version' in sys.argv:
    print('2.1.311'); sys.exit(0)
signal.signal(signal.SIGTERM, signal.SIG_IGN)
while True:
    time.sleep(0.2)
"#;
    let tools = TempDir::new().unwrap();
    let exe = tools.path().join("fake-cli");
    crate::fake_exec::write_executable(&exe, STUBBORN, 0o700);
    let spec = format!(
        "[claude_code]\nexecutable = \"{}\"\nallow_paid_model_poll = false\n",
        exe.display()
    );
    let mut harness = Harness::start_with(&[], "60s", &spec).await;
    harness.attach_and_ship(0).await;
    let workdir = harness._root.path().to_string_lossy().into_owned();
    harness
        .send(down::Msg::StartCli(StartCli {
            profile: "claude_code".into(),
            workdir,
            model: "haiku".into(),
            effort: "low".into(),
            permission_mode: "ask".into(),
            instructions: Some(Instructions {
                mode: "owner".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await;
    harness
        .next_message(|message| matches!(message, up::Msg::CliStarted(_)))
        .await;
    harness
        .send(down::Msg::Stop(StopRequest {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            force: false,
            ..Default::default()
        }))
        .await;
    // Мягкая остановка ждёт CLI, а цикл супервизора продолжает обслуживать поток и команды.
    harness
        .wait_records("stopping", |b| b.iter().any(|x| state(x, "stopping")))
        .await;
    harness
        .send(down::Msg::Stop(StopRequest {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 2,
            force: true,
            ..Default::default()
        }))
        .await;
    let bodies = harness
        .wait_records("closed", |b| {
            b.iter().any(|x| matches!(x, Body::JournalClosed(_)))
        })
        .await;
    assert!(
        bodies.iter().any(
            |b| matches!(b, Body::ExecutionState(f) if f.state == "stopped" && f.outcome == "force_stopped")
        ),
        "{bodies:?}"
    );
    assert!(harness.wait_exit().await.success());
}

/// Остановка перед выключением машины: тот же путь `stopping`, что у остановки владельцем,
/// но итог `machine_shutdown`, по которому хаб будит сессию следующим вводом.
#[tokio::test]
async fn machine_shutdown_stop_ends_as_machine_shutdown() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    harness
        .deliver(
            Uuid::now_v7(),
            1,
            &script(r#"{"delta":"partial"},{"hang":true}"#),
        )
        .await;
    harness
        .wait_records("delta", |b| {
            b.iter().any(|x| matches!(x, Body::BlockDelta(_)))
        })
        .await;
    harness
        .send(down::Msg::Stop(StopRequest {
            machine_shutdown: true,
            deadline_ms: 3_000,
            ..Default::default()
        }))
        .await;
    let bodies = harness
        .wait_records("closed", |b| {
            b.iter().any(|x| matches!(x, Body::JournalClosed(_)))
        })
        .await;
    let stopping = index(&bodies, |b| state(b, "stopping")).unwrap();
    let stopped = index(&bodies, |b| {
        matches!(b, Body::ExecutionState(f) if f.state == "stopped" && f.outcome == "machine_shutdown")
    })
    .unwrap_or_else(|| panic!("stopped(machine_shutdown): {bodies:?}"));
    assert!(stopping < stopped);
    assert!(
        matches!(bodies.last(), Some(Body::JournalClosed(closed)) if closed.reason == "machine_shutdown")
    );
    assert!(harness.wait_exit().await.success());
}

/// Срок остановки перед выключением — жёсткий: CLI, который не выходит по EOF и
/// игнорирует SIGTERM, добивается до срока, а не после `stop_grace` в минуту.
#[tokio::test]
async fn machine_shutdown_stop_kills_a_stubborn_cli_by_the_deadline() {
    const STUBBORN: &str = r#"#!/usr/bin/python3
import signal, sys, time
if '--version' in sys.argv:
    print('2.1.311'); sys.exit(0)
signal.signal(signal.SIGTERM, signal.SIG_IGN)
while True:
    time.sleep(0.2)
"#;
    let tools = TempDir::new().unwrap();
    let exe = tools.path().join("fake-cli");
    crate::fake_exec::write_executable(&exe, STUBBORN, 0o700);
    let spec = format!(
        "[claude_code]\nexecutable = \"{}\"\nallow_paid_model_poll = false\n",
        exe.display()
    );
    let mut harness = Harness::start_with(&[], "60s", &spec).await;
    harness.attach_and_ship(0).await;
    let workdir = harness._root.path().to_string_lossy().into_owned();
    harness
        .send(down::Msg::StartCli(StartCli {
            profile: "claude_code".into(),
            workdir,
            model: "haiku".into(),
            effort: "low".into(),
            permission_mode: "ask".into(),
            instructions: Some(Instructions {
                mode: "owner".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await;
    harness
        .next_message(|message| matches!(message, up::Msg::CliStarted(_)))
        .await;
    harness
        .send(down::Msg::Stop(StopRequest {
            machine_shutdown: true,
            deadline_ms: 2_000,
            ..Default::default()
        }))
        .await;
    // WAIT (40 с) короче stop_grace (60 с): итог успевает только по сроку выключения.
    let bodies = harness
        .wait_records("closed", |b| {
            b.iter().any(|x| matches!(x, Body::JournalClosed(_)))
        })
        .await;
    assert!(
        bodies.iter().any(
            |b| matches!(b, Body::ExecutionState(f) if f.state == "stopped" && f.outcome == "machine_shutdown")
        ),
        "{bodies:?}"
    );
    assert!(harness.wait_exit().await.success());
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn survivors_keep_execution_stopping_not_terminal() {
    let mut harness = Harness::start(&[("CANTERLOT_FAULT_TERMINATE_SURVIVORS", "2")]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    harness
        .send(down::Msg::Stop(StopRequest {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            force: true,
            ..Default::default()
        }))
        .await;
    let bodies = harness
        .wait_records("survivors diagnostic", |b| {
            b.iter().any(
                |x| matches!(x, Body::AdapterDiagnostic(f) if f.kind == "containment_survivors"),
            )
        })
        .await;
    assert!(index(&bodies, |b| state(b, "stopping")).is_some());
    assert!(
        !bodies.iter().any(
            |b| matches!(b, Body::ExecutionState(f) if f.state == "stopped" || f.state == "failed")
        ),
        "E-3"
    );
    assert!(harness.child.try_wait().unwrap().is_none());
    let bodies = harness
        .wait_records("terminal after the survivors are gone", |b| {
            b.iter().any(|x| matches!(x, Body::JournalClosed(_)))
        })
        .await;
    assert!(index(&bodies, |b| state(b, "stopped")).is_some());
    assert!(harness.wait_exit().await.success());
}

#[tokio::test]
async fn process_exit_by_itself_closes_open_blocks_and_group() {
    for (code, state_name, outcome) in [(0, "stopped", "normal_exit"), (3, "failed", "crashed")] {
        let mut harness = Harness::start(&[]).await;
        harness.attach_and_ship(0).await;
        harness.start_cli("synthetic").await;
        let id = Uuid::now_v7();
        harness
            .deliver(
                id,
                1,
                &script(&format!(
                    r#"{{"delta":"partial"}},{{"detach_child":true}},{{"exit":{code}}}"#
                )),
            )
            .await;
        let supervisor = harness.pid;
        let bodies = harness
            .wait_records("closed", |b| {
                b.iter().any(|x| matches!(x, Body::JournalClosed(_)))
            })
            .await;
        let incomplete = index(&bodies, |b| matches!(b, Body::BlockIncomplete(_)))
            .expect("open block must end incomplete");
        let stopping = index(&bodies, |b| state(b, "stopping")).unwrap();
        let terminal = index(&bodies, |b| matches!(b, Body::ExecutionState(f) if f.state == state_name && f.outcome == outcome)).expect("terminal state");
        assert!(incomplete < terminal && stopping < terminal);
        assert!(!bodies.iter().any(|b| matches!(b, Body::RunFinished(_))));
        assert!(
            children_of(supervisor, "sleep").is_empty(),
            "the escaped child must be terminated"
        );
        assert!(harness.wait_exit().await.success());
    }
}

#[tokio::test]
async fn unknown_required_event_fails_with_protocol_incompatible() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let optional = Uuid::now_v7();
    harness
        .deliver(
            optional,
            1,
            &script(
                r#"{"unknown":{"event_type":"future_optional","required":false}},{"delta":"fine"}"#,
            ),
        )
        .await;
    let bodies = harness
        .wait_records("optional is only diagnosed", |b| run_finished(b, optional))
        .await;
    assert!(bodies.iter().any(|b| matches!(b, Body::AdapterDiagnostic(f) if f.kind == "unknown_optional_event" && f.event_type == "unknown_reason")));
    assert!(!bodies.iter().any(|b| state(b, "stopping")));
    harness
        .deliver(
            Uuid::now_v7(),
            1,
            &script(r#"{"unknown":{"event_type":"future_required","required":true}}"#),
        )
        .await;
    let bodies = harness
        .wait_records("closed", |b| {
            b.iter().any(|x| matches!(x, Body::JournalClosed(_)))
        })
        .await;
    assert!(bodies.iter().any(|b| matches!(b, Body::AdapterDiagnostic(f) if f.kind == "unknown_required_event" && f.event_type == "unknown_reason")));
    assert!(bodies.iter().any(|b| matches!(b, Body::ExecutionState(f) if f.state == "failed" && f.outcome == "protocol_incompatible")));
    assert!(harness.wait_exit().await.success());
}

#[tokio::test]
async fn oversized_answer_final_is_checksum_only() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let big = "a".repeat(16_384);
    let steps = vec![format!(r#"{{"delta":"{big}"}}"#); 5].join(",");
    let id = Uuid::now_v7();
    harness.deliver(id, 1, &script(&steps)).await;
    harness
        .wait_records("run finished", |b| run_finished(b, id))
        .await;
    let bodies: Vec<_> = harness.records.values().cloned().collect();
    let accumulated = "a".repeat(16_384 * 5);
    let Some(Body::BlockFinal(fin)) = bodies.iter().find(|b| matches!(b, Body::BlockFinal(_)))
    else {
        panic!("no final")
    };
    assert!(fin.text_omitted && fin.text.is_empty());
    assert_eq!(fin.checksum, sha(&accumulated));
    let mut rev = None;
    let mut total = 0;
    for body in &bodies {
        match body {
            Body::BlockStarted(f) if f.kind == "text" => rev = Some(f.rev),
            Body::BlockDelta(f) => {
                assert!(f.append.len() <= 16_384);
                assert_eq!(Some(f.base_rev), rev);
                assert_eq!(f.rev, f.base_rev + 1);
                rev = Some(f.rev);
                total += f.append.len();
            }
            _ => {}
        }
    }
    assert_eq!(total, accumulated.len());
    assert_eq!(fin.rev, rev.unwrap() + 1);
    let small = Uuid::now_v7();
    harness.deliver(small, 1, "short answer").await;
    harness
        .wait_records("small finished", |b| run_finished(b, small))
        .await;
    let bodies: Vec<_> = harness.records.values().cloned().collect();
    let finals: Vec<_> = bodies
        .iter()
        .filter_map(|b| match b {
            Body::BlockFinal(f) => Some(f),
            _ => None,
        })
        .collect();
    let last = finals.last().unwrap();
    assert!(
        !last.text_omitted && last.text == "short answer" && last.checksum == sha("short answer")
    );
    harness.shutdown().await;
}

/// Что хаб соберёт по блоку из журнала: дельты подряд от ревизии старта и сам финал.
struct Shipped {
    deltas: String,
    biggest_delta: usize,
    contiguous: bool,
    fin: canterlot_proto::worker::v1::BlockFinal,
}

fn shipped(bodies: &[Body], block: &str) -> Shipped {
    let mut rev = None;
    let mut deltas = String::new();
    let mut biggest_delta = 0;
    let mut contiguous = true;
    let mut fin = None;
    for body in bodies {
        match body {
            Body::BlockStarted(f) if f.block_id == block => rev = Some(f.rev),
            Body::BlockDelta(f) if f.block_id == block => {
                contiguous &= Some(f.base_rev) == rev && f.rev == f.base_rev + 1;
                rev = Some(f.rev);
                biggest_delta = biggest_delta.max(f.append.len());
                deltas.push_str(&f.append);
            }
            Body::BlockFinal(f) if f.block_id == block => {
                contiguous &= Some(f.rev) == rev.map(|rev| rev + 1);
                fin = Some(f.clone());
            }
            _ => {}
        }
    }
    Shipped {
        deltas,
        biggest_delta,
        contiguous,
        fin: fin.expect("block without a final"),
    }
}

fn result_blocks(bodies: &[Body]) -> Vec<String> {
    bodies
        .iter()
        .filter_map(|b| match b {
            Body::BlockStarted(f) if f.kind == "tool_result" => Some(f.block_id.clone()),
            _ => None,
        })
        .collect()
}

async fn run_whole_result(harness: &mut Harness, spec: &str) -> (Vec<Body>, String) {
    let id = Uuid::now_v7();
    harness
        .deliver(id, 1, &script(&format!(r#"{{"whole_result":{spec}}}"#)))
        .await;
    let bodies = harness
        .wait_records("run finished", |b| run_finished(b, id))
        .await;
    let block = result_blocks(&bodies).pop().expect("result block");
    (bodies, block)
}

#[tokio::test]
async fn result_delivered_as_one_record_reaches_the_hub_through_deltas() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    // Порог финала 65 536 байт: на нём и вокруг него текст идёт по-разному.
    let mut problems = Vec::new();
    for (unit, times) in [
        ("a", 65_535),
        ("a", 65_536),
        ("a", 65_537),
        ("я", 32_768),
        ("я", 32_769),
        ("я", 100_000),
        ("😀", 50_001),
    ] {
        let text = unit.repeat(times);
        let (bodies, block) = run_whole_result(
            &mut harness,
            &format!(r#"{{"repeat":"{unit}","times":{times}}}"#),
        )
        .await;
        let sent = shipped(&bodies, &block);
        let label = format!("{times} x {unit} ({} bytes)", text.len());
        let omitted = text.len() > 65_536;
        if sent.fin.checksum != sha(&text) || sent.fin.text_omitted != omitted {
            problems.push(format!("{label}: final {:?}", sent.fin.text_omitted));
        } else if omitted && (sent.deltas != text || !sent.fin.text.is_empty()) {
            problems.push(format!(
                "{label}: final carries no text and deltas hold {} of {} bytes",
                sent.deltas.len(),
                text.len()
            ));
        } else if !omitted && (!sent.deltas.is_empty() || sent.fin.text != text) {
            problems.push(format!("{label}: inline final changed"));
        }
        if sent.biggest_delta > 16_384 || !sent.contiguous {
            problems.push(format!(
                "{label}: biggest delta {}, contiguous {}",
                sent.biggest_delta, sent.contiguous
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    harness.shutdown().await;
}

#[tokio::test]
async fn late_tail_continues_the_streamed_prefix_and_never_replaces_it() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;

    let text = "я".repeat(100_000);
    let prefix = "я".repeat(35_000);
    let (bodies, block) = run_whole_result(
        &mut harness,
        &format!(r#"{{"repeat":"я","times":100000,"streamed":"{prefix}"}}"#),
    )
    .await;
    let sent = shipped(&bodies, &block);
    assert_eq!(
        sent.deltas.len(),
        text.len(),
        "the tail follows the streamed prefix without repeating it"
    );
    assert!(sent.deltas == text && sent.contiguous && sent.biggest_delta <= 16_384);
    assert!(sent.fin.text_omitted && sent.fin.checksum == sha(&text));

    // Начало, которого нет в финале, дописывать нечем: хаб увидит расхождение сумм.
    let other = "ж".repeat(50_000);
    let (bodies, block) = run_whole_result(
        &mut harness,
        &format!(r#"{{"repeat":"я","times":100000,"streamed":"{other}"}}"#),
    )
    .await;
    let sent = shipped(&bodies, &block);
    assert_eq!(sent.deltas, other, "nothing is added to a diverging stream");
    assert!(sent.fin.text_omitted && sent.fin.checksum == sha(&text));
    harness.shutdown().await;
}

#[tokio::test]
async fn detach_waits_for_supervisor_to_drain_sj_acks() {
    let root = TempDir::new().unwrap();
    let listener = tokio::net::UnixListener::bind(root.path().join("ipc.sock")).unwrap();
    let mut conn = connect(root.path()).await;
    let (mut peer, _) = listener.accept().await.unwrap();
    for seq in [5, 1_000_000] {
        write_message(
            &mut conn.write,
            &ControlToSupervisor {
                msg: Some(down::Msg::SjAck(SjAck { up_to_seq: seq })),
            },
        )
        .await
        .unwrap();
    }

    let detached = conn.detach();
    tokio::pin!(detached);
    assert!(
        poll_fn(|cx| Poll::Ready(detached.as_mut().poll(cx).is_pending())).await,
        "detach returned before the supervisor read the queued acks"
    );
    for seq in [5, 1_000_000] {
        let message = read_message::<ControlToSupervisor, _>(&mut peer)
            .await
            .unwrap();
        assert_eq!(
            message.msg,
            Some(down::Msg::SjAck(SjAck { up_to_seq: seq }))
        );
    }
    assert_eq!(
        timeout(WAIT, peer.read(&mut [0]))
            .await
            .expect("client write EOF")
            .unwrap(),
        0,
        "write side is closed"
    );
    assert!(
        poll_fn(|cx| Poll::Ready(detached.as_mut().poll(cx).is_pending())).await,
        "detach must also wait for the supervisor to finish handling the acks"
    );
    drop(peer);
    timeout(WAIT, detached).await.expect("supervisor EOF");
}

#[tokio::test]
async fn sj_ships_from_committed_and_compacts_only_on_ack() {
    let mut harness = Harness::start(&[]).await;
    harness.auto_ack = false;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let id = Uuid::now_v7();
    harness.deliver(id, 1, "ship me").await;
    while harness.pump(Duration::from_millis(700)).await {}
    assert_eq!(*harness.records.keys().next().unwrap(), 1);
    assert!(
        harness
            .records
            .keys()
            .zip(1..)
            .all(|(seq, expected)| *seq == expected),
        "contiguous from seq 1"
    );
    drop(harness.conn.take());

    let attached = harness.attach().await;
    let last = attached.last_sj_seq;
    assert!(last >= 8, "the whole turn must be in the journal");
    assert_eq!(attached.acked_sj_seq, 0, "no ack, no compaction");
    harness.records.clear();
    harness
        .send(down::Msg::ShipFrom(ShipFrom { committed_seq: 2 }))
        .await;
    harness
        .wait_records("replay from committed + 1", |b| {
            b.len() >= (last as usize - 2)
        })
        .await;
    assert_eq!(*harness.records.keys().next().unwrap(), 3);
    harness.send(down::Msg::SjAck(SjAck { up_to_seq: 5 })).await;
    harness
        .send(down::Msg::SjAck(SjAck {
            up_to_seq: 1_000_000,
        }))
        .await;
    harness.conn.take().unwrap().detach().await;
    let attached = harness.attach().await;
    assert_eq!(
        attached.acked_sj_seq, 5,
        "the ack is applied, an ack beyond the journal end is ignored"
    );

    harness.records.clear();
    harness.auto_ack = true;
    harness
        .send(down::Msg::ShipFrom(ShipFrom { committed_seq: 5 }))
        .await;
    harness
        .send(down::Msg::Stop(StopRequest {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            force: false,
            ..Default::default()
        }))
        .await;
    let bodies = harness
        .wait_records("closed", |b| {
            b.iter().any(|x| matches!(x, Body::JournalClosed(_)))
        })
        .await;
    assert!(matches!(bodies.last(), Some(Body::JournalClosed(_))));
    let closed = *harness.records.keys().last().unwrap();
    harness
        .send(down::Msg::SjAck(SjAck { up_to_seq: closed }))
        .await;
    let exec_dir = harness.exec_dir.clone();
    assert!(harness.wait_exit().await.success());
    let (journal, _) = Journal::open(&exec_dir.join("sj"), JournalOptions::default()).unwrap();
    assert_eq!(journal.acked_seq(), closed);
    assert_eq!(
        journal.first_seq(),
        closed + 1,
        "everything acknowledged is compacted away"
    );
}

#[tokio::test]
async fn control_detach_does_not_stop_the_execution() {
    let mut harness = Harness::start(&[]).await;
    harness.auto_ack = false;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let id = Uuid::now_v7();
    harness
        .deliver(
            id,
            1,
            &script(
                r#"{"delta":"a"},{"delay_ms":300},{"delta":"b"},{"delay_ms":300},{"delta":"c"}"#,
            ),
        )
        .await;
    harness
        .wait_records("accepted", |b| {
            b.iter().any(|x| matches!(x, Body::InputAccepted(_)))
        })
        .await;
    drop(harness.conn.take());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        harness.child.try_wait().unwrap().is_none(),
        "the supervisor outlives the control connection"
    );
    harness.records.clear();
    harness.auto_ack = true;
    let attached = harness.attach_and_ship(0).await;
    assert!(
        attached.last_sj_seq >= 8,
        "the answer completed without a control connection"
    );
    let bodies = harness
        .wait_records("replay of everything", |b| run_finished(b, id))
        .await;
    assert_eq!(*harness.records.keys().next().unwrap(), 1);
    assert!(
        harness
            .records
            .keys()
            .zip(1..)
            .all(|(seq, expected)| *seq == expected),
        "no gap in the replay"
    );
    assert!(matches!(&bodies[0], Body::JournalOpened(_)));
    let Some(Body::BlockFinal(fin)) = bodies.iter().find(|b| matches!(b, Body::BlockFinal(_)))
    else {
        panic!("no final")
    };
    assert_eq!(fin.text, "abc");
    assert!(!bodies.iter().any(|b| state(b, "stopping")));
    harness.shutdown().await;
}

#[tokio::test]
async fn no_second_cli_is_ever_started() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    let up::Msg::CliStarted(first) = harness.start_cli("synthetic").await else {
        unreachable!()
    };
    let up::Msg::CliStarted(second) = harness.start_cli("synthetic").await else {
        unreachable!()
    };
    assert_eq!(
        (first.pid, first.start_ticks),
        (second.pid, second.start_ticks)
    );
    assert_eq!(children_of(harness.pid, "synthetic-cli").len(), 1);
    let id = Uuid::now_v7();
    harness
        .deliver(id, 1, &script(r#"{"delta":"x"},{"exit":0}"#))
        .await;
    harness
        .wait_records("closed", |b| {
            b.iter().any(|x| matches!(x, Body::JournalClosed(_)))
        })
        .await;
    assert!(harness.wait_exit().await.success());
    assert!(children_of(harness.pid, "synthetic-cli").is_empty());
}

#[tokio::test]
async fn wave2_n1_draining_answers_without_extending_closed_journal() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let transmitted = Uuid::now_v7();
    harness
        .deliver(transmitted, 1, &script(r#"{"delta":"x"},{"hang":true}"#))
        .await;
    harness
        .wait_records("transmitted", |b| {
            b.iter().any(|b| matches!(b, Body::TransmissionStarted(_)))
        })
        .await;
    harness.auto_ack = false;
    harness
        .send(down::Msg::Stop(StopRequest {
            force: true,
            ..Default::default()
        }))
        .await;
    timeout(WAIT, async {
        while !harness
            .records
            .values()
            .any(|b| matches!(b, Body::JournalClosed(_)))
        {
            let committed_seq = harness.records.last_key_value().map_or(0, |(seq, _)| *seq);
            harness
                .send(down::Msg::ShipFrom(ShipFrom { committed_seq }))
                .await;
            harness.pump(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();

    let closed = *harness.records.last_key_value().unwrap().0;
    for _ in 0..50 {
        let target = Uuid::now_v7();
        let ack = harness.deliver(target, 1, "late").await;
        assert_eq!(
            (ack.command_id, ack.dispatch_attempt, ack.result.as_str()),
            (target.to_string(), 1, "execution_closed")
        );
        assert_eq!(
            harness.deliver(transmitted, 1, "duplicate").await.result,
            "duplicate"
        );
        for (target, cancel, expected) in [
            (target, true, "cancel_won"),
            (Uuid::now_v7(), false, "input_withdrawn"),
            (transmitted, true, "not_applicable"),
            (transmitted, false, "not_applicable"),
        ] {
            let message = if cancel {
                down::Msg::Cancel(canterlot_proto::worker::v1::CancelInput {
                    target_command_id: target.to_string(),
                    target_dispatch_attempt: 1,
                })
            } else {
                down::Msg::Withdraw(canterlot_proto::worker::v1::WithdrawInput {
                    target_command_id: target.to_string(),
                    target_dispatch_attempt: 1,
                })
            };
            harness.send(message).await;
            let up::Msg::DeliverAck(ack) = harness
                .next_message(|m| matches!(m, up::Msg::DeliverAck(_)))
                .await
            else {
                unreachable!()
            };
            assert_eq!(
                (ack.command_id, ack.dispatch_attempt, ack.result.as_str()),
                (target.to_string(), 1, expected)
            );
        }
    }
    harness
        .send(down::Msg::ShipFrom(ShipFrom {
            committed_seq: closed - 1,
        }))
        .await;
    while harness.pump(Duration::from_millis(100)).await {}
    assert_eq!(*harness.records.last_key_value().unwrap().0, closed);
    harness
        .send(down::Msg::SjAck(SjAck { up_to_seq: closed }))
        .await;
    assert!(timeout(WAIT, harness.wait_exit()).await.unwrap().success());
}

#[tokio::test]
async fn wave_w_closed_is_last_record_and_detached_drain_waits_for_ack() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    harness.auto_ack = false;
    harness
        .send(down::Msg::Stop(StopRequest {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            force: true,
            ..Default::default()
        }))
        .await;
    harness
        .wait_records("closed", |b| {
            b.iter().any(|b| matches!(b, Body::JournalClosed(_)))
        })
        .await;
    let closed = *harness.records.last_key_value().unwrap().0;
    for target in [Uuid::now_v7(), Uuid::now_v7()] {
        harness
            .send(down::Msg::Cancel(
                canterlot_proto::worker::v1::CancelInput {
                    target_command_id: target.to_string(),
                    target_dispatch_attempt: 1,
                },
            ))
            .await;
        harness
            .send(down::Msg::Withdraw(
                canterlot_proto::worker::v1::WithdrawInput {
                    target_command_id: target.to_string(),
                    target_dispatch_attempt: 1,
                },
            ))
            .await;
    }
    harness
        .send(down::Msg::Interrupt(
            canterlot_proto::worker::ipc::InterruptRequest {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                ..Default::default()
            },
        ))
        .await;
    harness
        .send(down::Msg::ShipFrom(ShipFrom {
            committed_seq: closed,
        }))
        .await;
    while harness.pump(Duration::from_millis(100)).await {}
    assert_eq!(
        harness.records.last_key_value().unwrap().0,
        &closed,
        "records appended after journal_closed"
    );
    harness.conn = None;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(harness.child.try_wait().unwrap().is_none());
    harness.auto_ack = true;
    harness.attach_and_ship(closed - 1).await;
    assert!(timeout(WAIT, harness.wait_exit()).await.unwrap().success());
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn wave_w_containment_errors_report_survivors_before_retry() {
    let mut harness = Harness::start(&[("CANTERLOT_FAULT_TERMINATE_ERRORS", "2")]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    harness
        .send(down::Msg::Stop(StopRequest {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            force: true,
            ..Default::default()
        }))
        .await;
    let bodies = harness
        .wait_records("containment error diagnostic", |b| {
            b.iter().any(
                |b| matches!(b, Body::AdapterDiagnostic(f) if f.kind == "containment_survivors"),
            )
        })
        .await;
    assert!(
        !bodies
            .iter()
            .any(|b| state(b, "stopped") || state(b, "failed"))
    );
    assert!(harness.child.try_wait().unwrap().is_none());
    harness
        .wait_records("closed after retry", |b| {
            b.iter().any(|b| matches!(b, Body::JournalClosed(_)))
        })
        .await;
    assert!(timeout(WAIT, harness.wait_exit()).await.unwrap().success());
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn wave_w_group_commit_keeps_stopped_crash_boundary_durable() {
    let mut harness =
        Harness::start(&[("CANTERLOT_FAULT_ABORT_AT", "after_stopped_before_closed")]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    harness
        .send(down::Msg::Stop(StopRequest {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            force: true,
            ..Default::default()
        }))
        .await;
    harness.wait_aborted_exit().await;
    let bodies = read_sj(&harness.exec_dir);
    assert!(matches!(bodies.last(), Some((_, Body::ExecutionState(f))) if f.state == "stopped"));
    assert!(
        !bodies
            .iter()
            .any(|(_, b)| matches!(b, Body::JournalClosed(_)))
    );
}

async fn pilot_supervisor_case(case: &str) {
    let mut h = Harness::start(&[]).await;
    h.attach_and_ship(0).await;
    h.send(down::Msg::StartCli(StartCli {
        profile: "synthetic".into(),
        workdir: h._root.path().to_string_lossy().into_owned(),
        model: "synthetic-large".into(),
        pilot_v1: case != "limit_facts_are_dropped_and_counted_without_pilot_v1",
        instructions: Some(Instructions {
            mode: "clean".into(),
            ..Default::default()
        }),
        ..Default::default()
    }))
    .await;
    h.next_message(|m| matches!(m, up::Msg::CliStarted(_)))
        .await;
    let id = Uuid::now_v7();
    let steps = match case {
        "context_exhausted_fails_the_execution_with_its_outcome" => r#"{"context_exhausted":true}"#,
        "deliver_files_reach_the_adapter_as_local_files" => r#"{"read_attachment":0}"#,
        "phase_detail_and_block_fields_reach_sj" => {
            r#"{"tool":{"name":"Read","summary":"private summary"}}"#
        }
        "run_finished_carries_usage_context_and_duration" => {
            r#"{"delta":"answer"},{"delay_ms":30},{"usage":{"model":"synthetic-small","agent":"Explore","input":120,"output":40}}"#
        }
        "unsupported_setting_is_rejected_before_any_byte_reaches_the_cli_sj" => {
            r#"{"delta":"must not run"}"#
        }
        _ => {
            r#"{"delta":"before"},{"limit_observed":{"window":"weekly","used_permille":960,"resets_in_ms":1000}},{"delta":"after"},{"limit_reached":{"window":"five_hour","resets_in_ms":5000}}"#
        }
    };
    let mut command = h.command(id, 1, &script(steps), 1);
    let mut files = vec![];
    if case == "deliver_files_reach_the_adapter_as_local_files" {
        let path = h.exec_dir.join("file");
        fs::write(&path, b"attachment").unwrap();
        files.push(canterlot_proto::worker::ipc::LocalFile {
            path: path.to_string_lossy().into_owned(),
            name: "file".into(),
            mime: "text/plain".into(),
            size: 10,
            image: false,
        });
    }
    if case == "unsupported_setting_is_rejected_before_any_byte_reaches_the_cli_sj" {
        let Some(Kind::DeliverInput(input)) = &mut command.kind else {
            panic!()
        };
        input.settings = Some(canterlot_proto::worker::v1::SettingsOverride {
            model: "invalid".into(),
            ..Default::default()
        });
    }
    h.send(down::Msg::Deliver(canterlot_proto::worker::ipc::Deliver {
        command: Some(command),
        files,
    }))
    .await;
    let bodies = h
        .wait_records("pilot result", |b| {
            if case == "context_exhausted_fails_the_execution_with_its_outcome" {
                b.iter().any(|r| state(r, "failed"))
            } else if case == "unsupported_setting_is_rejected_before_any_byte_reaches_the_cli_sj" {
                b.iter().any(|r| matches!(r, Body::InputRejected(_)))
            } else {
                run_finished(b, id)
            }
        })
        .await;
    match case {
        "phase_detail_and_block_fields_reach_sj" => {
            assert!(bodies.iter().any(|b| matches!(b,
                Body::PhaseChanged(f) if f.tool_name == "Read" && f.summary == "private summary")));
            assert!(bodies.iter().any(|b| matches!(b,
                Body::BlockStarted(f) if f.agent == "main"
                    && f.model == "synthetic-large"
                    && f.tool_name == "Read"
                    && f.summary == "private summary")));
            assert!(bodies.iter().any(|b| matches!(b,
                Body::BlockFinal(f) if f.summary == "private summary")));
        }
        "run_finished_carries_usage_context_and_duration" => {
            let f = bodies
                .iter()
                .find_map(|b| {
                    if let Body::RunFinished(f) = b {
                        Some(f)
                    } else {
                        None
                    }
                })
                .unwrap();
            assert_eq!(f.usage.len(), 1);
            assert_eq!(f.usage[0].input_tokens, 120);
            assert_eq!(f.usage[0].agent, "Explore");
            assert_eq!(f.context_tokens, 160);
            assert_eq!(f.context_window_tokens, 200000);
            assert!(f.duration_ms >= 30);
            assert!(f.machine_time_ms > 1_700_000_000_000);
        }
        "limit_observed_is_journaled_in_order_with_blocks" => {
            let before = index(
                &bodies,
                |b| matches!(b, Body::BlockDelta(f) if f.append == "before"),
            );
            let observed = index(
                &bodies,
                |b| matches!(b, Body::LimitObserved(f) if f.used_permille == 960 && f.provider == "claude"),
            );
            let after = index(
                &bodies,
                |b| matches!(b, Body::BlockDelta(f) if f.append == "after"),
            );
            let (before, observed, after) = (before.unwrap(), observed.unwrap(), after.unwrap());
            assert!(before < observed && observed < after);
            let reached = index(&bodies, |b| matches!(b, Body::LimitReached(_))).unwrap();
            let finished = index(&bodies, |b| matches!(b, Body::RunFinished(_))).unwrap();
            assert!(reached < finished);
            let Body::LimitReached(f) = &bodies[reached] else {
                panic!()
            };
            assert_eq!(f.input_command_id, id.to_string());
            assert_eq!(f.provider, "claude");
            assert!(f.resets_at_ms > 0);
        }
        "context_exhausted_fails_the_execution_with_its_outcome" => {
            assert!(bodies.iter().any(|b| matches!(b,
                Body::ExecutionState(f) if f.state == "failed" && f.outcome == "context_exhausted")));
        }
        "deliver_files_reach_the_adapter_as_local_files" => {
            let hash = format!("sha256:{}", sha("attachment"));
            assert!(
                bodies
                    .iter()
                    .any(|b| matches!(b, Body::BlockDelta(f) if f.append == hash))
            );
        }
        "limit_facts_are_dropped_and_counted_without_pilot_v1" => {
            assert!(
                !bodies
                    .iter()
                    .any(|b| matches!(b, Body::LimitObserved(_) | Body::LimitReached(_)))
            );
            let dropped = bodies
                .iter()
                .filter(|b| matches!(b,
                    Body::AdapterDiagnostic(f) if f.kind == "capability_missing" && f.event_type == "limit_fact_dropped"))
                .count();
            assert_eq!(dropped, 2);
        }
        "unsupported_setting_is_rejected_before_any_byte_reaches_the_cli_sj" => {
            assert_eq!(transmissions(&bodies, id), 0);
            assert!(bodies.iter().any(|b| matches!(b,
                Body::InputRejected(f) if f.reason == "settings_unavailable")));
            assert!(!h.stdin_log.exists() || fs::read_to_string(&h.stdin_log).unwrap().is_empty());
        }
        _ => unreachable!(),
    }
    h.shutdown().await;
}
macro_rules! pilot_supervisor_tests {
    ($($name:ident),* $(,)?) => {$(
        #[tokio::test]
        async fn $name() {
            pilot_supervisor_case(stringify!($name)).await;
        }
    )*};
}
pilot_supervisor_tests!(
    phase_detail_and_block_fields_reach_sj,
    run_finished_carries_usage_context_and_duration,
    limit_observed_is_journaled_in_order_with_blocks,
    context_exhausted_fails_the_execution_with_its_outcome,
    deliver_files_reach_the_adapter_as_local_files,
    limit_facts_are_dropped_and_counted_without_pilot_v1,
    unsupported_setting_is_rejected_before_any_byte_reaches_the_cli_sj
);

/// PNG с заголовком IHDR: сопровождению важны сигнатура и размеры.
fn png(width: u32, height: u32, tail: usize) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    bytes.extend(width.to_be_bytes());
    bytes.extend(height.to_be_bytes());
    bytes.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
    bytes.extend((0..tail).map(|i| (i % 251) as u8));
    bytes
}

impl Harness {
    async fn start_cli_todo(&mut self, todo_v1: bool) {
        let workdir = self._root.path().to_string_lossy().into_owned();
        self.send(down::Msg::StartCli(StartCli {
            profile: "synthetic".into(),
            workdir,
            pilot_v1: true,
            todo_v1,
            instructions: Some(Instructions {
                mode: "clean".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await;
        self.next_message(|message| matches!(message, up::Msg::CliStarted(_)))
            .await;
    }

    async fn start_cli_suggestions(&mut self, prompt_suggestions: bool, isolate_mcp: bool) {
        let workdir = self._root.path().to_string_lossy().into_owned();
        self.send(down::Msg::StartCli(StartCli {
            profile: "synthetic".into(),
            workdir,
            pilot_v1: true,
            prompt_suggestions,
            isolate_mcp,
            instructions: Some(Instructions {
                mode: "clean".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await;
        self.next_message(|message| matches!(message, up::Msg::CliStarted(_)))
            .await;
    }

    async fn start_cli_background(&mut self, background_v1: bool) {
        let workdir = self._root.path().to_string_lossy().into_owned();
        self.send(down::Msg::StartCli(StartCli {
            profile: "synthetic".into(),
            workdir,
            pilot_v1: true,
            background_v1,
            instructions: Some(Instructions {
                mode: "clean".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await;
        self.next_message(|message| matches!(message, up::Msg::CliStarted(_)))
            .await;
    }

    async fn start_cli_session_tools(&mut self, session_tools_v1: bool) {
        let workdir = self._root.path().to_string_lossy().into_owned();
        self.send(down::Msg::StartCli(StartCli {
            profile: "synthetic".into(),
            workdir,
            pilot_v1: true,
            session_tools_v1,
            instructions: Some(Instructions {
                mode: "clean".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await;
        self.next_message(|message| matches!(message, up::Msg::CliStarted(_)))
            .await;
    }

    async fn start_cli_pilot(&mut self, pilot_v1: bool) {
        let workdir = self._root.path().to_string_lossy().into_owned();
        self.send(down::Msg::StartCli(StartCli {
            profile: "synthetic".into(),
            workdir,
            pilot_v1,
            instructions: Some(Instructions {
                mode: "clean".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await;
        self.next_message(|message| matches!(message, up::Msg::CliStarted(_)))
            .await;
    }

    async fn media_upload(&mut self) -> canterlot_proto::worker::ipc::MediaUpload {
        match self
            .next_message(|message| matches!(message, up::Msg::MediaUpload(_)))
            .await
        {
            up::Msg::MediaUpload(request) => request,
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
async fn media_reference_is_written_only_after_media_stored_and_resent_after_reattach() {
    use canterlot_proto::worker::ipc::MediaResult;
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli_pilot(true).await;
    let image = png(12, 7, 300_000);
    let path = harness._root.path().join("screen.png");
    fs::write(&path, &image).unwrap();
    let id = Uuid::now_v7();
    let ack = harness
        .deliver(
            id,
            1,
            &script(r#"{"view_image":"screen.png"},{"delta":"готово"}"#),
        )
        .await;
    assert_eq!(ack.result, "accepted_for_gate");
    let request = harness.media_upload().await;
    let bodies = harness
        .wait_records("tool call block and the answer", |b| run_finished(b, id))
        .await;
    let call = bodies
        .iter()
        .find_map(|b| match b {
            Body::BlockStarted(f) if f.kind == "tool_call" => Some(f.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        (call.tool_name.as_str(), call.summary.as_str()),
        ("Read", "screen.png")
    );
    assert!(
        bodies.iter().any(
            |b| matches!(b, Body::BlockFinal(f) if f.text == format!("{} bytes", image.len()))
        )
    );
    assert_eq!(request.block_id, call.block_id);
    assert_eq!(request.mime, "image/png");
    assert_eq!(request.size, image.len() as u64);
    assert_eq!(request.sha256, sha256_hex(&image));
    let copy = harness.exec_dir.join("media").join(&request.media_id);
    assert_eq!(fs::read(&copy).unwrap(), image);
    assert_eq!(
        fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // Правка исходного файла после события не меняет загружаемую копию.
    fs::write(&path, b"changed").unwrap();
    // Без MediaStored ссылки нет, даже когда ход закончился.
    while harness.pump(Duration::from_millis(300)).await {}
    assert!(
        !harness
            .records
            .values()
            .any(|b| matches!(b, Body::BlockMedia(_)))
    );

    // Новая управляющая служба получает незавершённый запрос заново.
    harness.conn = None;
    harness
        .attach_and_ship(harness.records.keys().last().copied().unwrap_or(0))
        .await;
    let again = harness.media_upload().await;
    assert_eq!(again, request);
    harness
        .send(down::Msg::MediaResult(MediaResult {
            media_id: request.media_id.clone(),
            stored: true,
            reason: String::new(),
        }))
        .await;
    let bodies = harness
        .wait_records("block media reference", |b| {
            b.iter().any(|b| matches!(b, Body::BlockMedia(_)))
        })
        .await;
    let reference: Vec<_> = bodies
        .iter()
        .filter_map(|b| match b {
            Body::BlockMedia(f) => Some(f.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        reference,
        [canterlot_proto::worker::v1::BlockMedia {
            block_id: call.block_id.clone(),
            media_id: request.media_id.clone(),
            mime: "image/png".into(),
            size: image.len() as u64,
            sha256: sha256_hex(&image),
            width: 12,
            height: 7,
        }]
    );
    assert!(!copy.exists());
    // Повторный ответ для той же картинки второй ссылки не даёт.
    harness
        .send(down::Msg::MediaResult(MediaResult {
            media_id: request.media_id.clone(),
            stored: true,
            reason: String::new(),
        }))
        .await;
    while harness.pump(Duration::from_millis(300)).await {}
    assert_eq!(
        harness
            .records
            .values()
            .filter(|b| matches!(b, Body::BlockMedia(_)))
            .count(),
        1
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn media_is_dropped_without_pilot_v1_and_failed_upload_writes_no_reference() {
    use canterlot_proto::worker::ipc::MediaResult;
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli_pilot(false).await;
    fs::write(harness._root.path().join("a.png"), png(1, 1, 10)).unwrap();
    let id = Uuid::now_v7();
    harness
        .deliver(id, 1, &script(r#"{"view_image":"a.png"}"#))
        .await;
    let bodies = harness.wait_records("turn", |b| run_finished(b, id)).await;
    assert!(bodies.iter().any(|b| matches!(b, Body::AdapterDiagnostic(f) if f.kind == "capability_missing" && f.event_type == "media_dropped")));
    while harness.pump(Duration::from_millis(300)).await {}
    assert!(
        !harness
            .others
            .iter()
            .any(|m| matches!(m.msg, Some(up::Msg::MediaUpload(_))))
    );
    assert!(!harness.exec_dir.join("media").exists());
    harness.shutdown().await;

    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli_pilot(true).await;
    fs::write(harness._root.path().join("b.png"), png(2, 2, 10)).unwrap();
    fs::write(
        harness._root.path().join("c.gif"),
        b"GIF89a\x03\x00\x04\x00\x00\x00\x00",
    )
    .unwrap();
    let id = Uuid::now_v7();
    harness
        .deliver(
            id,
            1,
            &script(r#"{"view_image":"b.png"},{"view_image":"c.gif"}"#),
        )
        .await;
    let first = harness.media_upload().await;
    harness
        .send(down::Msg::MediaResult(MediaResult {
            media_id: first.media_id.clone(),
            stored: false,
            reason: "conflict".into(),
        }))
        .await;
    // Следующая картинка уходит только после ответа о предыдущей.
    let second = harness.media_upload().await;
    assert_ne!(second.media_id, first.media_id);
    assert_eq!(second.mime, "image/gif");
    assert!(
        !harness
            .exec_dir
            .join("media")
            .join(&first.media_id)
            .exists()
    );
    harness
        .send(down::Msg::MediaResult(MediaResult {
            media_id: second.media_id.clone(),
            stored: true,
            reason: String::new(),
        }))
        .await;
    let bodies = harness
        .wait_records("gif reference", |b| {
            b.iter().any(|b| matches!(b, Body::BlockMedia(_)))
        })
        .await;
    let references: Vec<_> = bodies
        .iter()
        .filter_map(|b| match b {
            Body::BlockMedia(f) => Some((f.media_id.clone(), f.width, f.height)),
            _ => None,
        })
        .collect();
    assert_eq!(references, [(second.media_id.clone(), 3, 4)]);
    harness.shutdown().await;
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn todos(bodies: &[Body]) -> Vec<&canterlot_proto::worker::v1::TodoUpdated> {
    bodies
        .iter()
        .filter_map(|body| match body {
            Body::TodoUpdated(fact) => Some(fact),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn todo_list_reaches_sj_whole_with_a_growing_revision_per_lane() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli_todo(true).await;
    let id = Uuid::now_v7();
    let steps = script(
        r#"{"todo":[{"text":"план","status":"in_progress"},{"text":"тесты","status":"pending"}]},
           {"subagent":{"name":"Explore","model":"synthetic-small","task":"t","steps":[
             {"todo":[{"text":"читать","status":"completed"}]}]}},
           {"todo":[{"text":"план","status":"completed"},{"text":"тесты","status":"in_progress"}]}"#,
    );
    harness.deliver(id, 1, &steps).await;
    let bodies = harness.wait_records("turn", |b| run_finished(b, id)).await;
    let facts = todos(&bodies);
    assert_eq!(facts.len(), 3, "{facts:?}");
    let revisions: Vec<u64> = facts.iter().map(|fact| fact.revision).collect();
    assert!(
        revisions.is_sorted() && revisions[0] < revisions[2],
        "{revisions:?}"
    );
    assert_eq!(facts[0].generation, 1);
    assert_eq!(facts[0].execution_id, harness.execution_id.to_string());
    assert_eq!(facts[0].lane_block_id, "");
    assert_eq!(facts[2].lane_block_id, "");
    assert_eq!(facts[2].items.len(), 2);
    assert_eq!(facts[2].items[1].text, "тесты");
    assert_eq!(facts[2].items[1].status, TodoStatus::InProgress as i32);
    let call = bodies
        .iter()
        .find_map(|body| match body {
            Body::BlockStarted(fact) if fact.tool_name == "Agent" => Some(fact.block_id.clone()),
            _ => None,
        })
        .expect("subagent call block");
    assert_eq!(facts[1].lane_block_id, call);
    harness.shutdown().await;
}

#[tokio::test]
async fn oversized_todo_list_is_cut_with_a_marker_and_the_stream_goes_on() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli_todo(true).await;
    let id = Uuid::now_v7();
    let steps =
        script(r#"{"large_todo":{"repeat":"щ","times":3000,"count":1000}},{"delta":"дальше"}"#);
    harness.deliver(id, 1, &steps).await;
    let bodies = harness.wait_records("turn", |b| run_finished(b, id)).await;
    let facts = todos(&bodies);
    assert_eq!(facts.len(), 1, "{bodies:?}");
    assert!(facts[0].omitted > 0);
    assert_eq!(facts[0].items.len() + facts[0].omitted as usize, 1000);
    assert!(
        !bodies
            .iter()
            .any(|b| matches!(b, Body::AdapterDiagnostic(f) if f.event_type == "record_too_large"))
    );
    assert!(
        bodies
            .iter()
            .any(|b| matches!(b, Body::BlockFinal(f) if f.text == "дальше"))
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn cancelled_todo_item_reaches_sj_with_its_status() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli_todo(true).await;
    let id = Uuid::now_v7();
    let steps = script(r#"{"todo":[{"text":"снято","status":"cancelled"}]}"#);
    harness.deliver(id, 1, &steps).await;
    let bodies = harness.wait_records("turn", |b| run_finished(b, id)).await;
    assert_eq!(
        todos(&bodies)[0].items[0].status,
        TodoStatus::Cancelled as i32
    );
    harness.shutdown().await;
}

// Ход идёт: остановить CLI нельзя. Срок приходит снова, когда он закончится.
#[tokio::test]
async fn deferred_restart_runs_only_between_turns() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let (first, second) = (Uuid::now_v7(), Uuid::now_v7());
    let applied = |bodies: &[Body]| {
        bodies
            .iter()
            .filter(
                |b| matches!(b, Body::AdapterDiagnostic(f) if f.event_type == "deferred_restart_applied"),
            )
            .count()
    };
    harness
        .deliver(first, 1, &script(r#"{"restart_due":true}"#))
        .await;
    let bodies = harness
        .wait_records("turn", |b| run_finished(b, first))
        .await;
    assert_eq!(applied(&bodies), 0, "a turn is running");
    harness
        .deliver(
            second,
            1,
            &script(r#"{"restart_due":true,"after_turn":true}"#),
        )
        .await;
    let bodies = harness
        .wait_records("applied", |b| applied(b) > 0 && run_finished(b, second))
        .await;
    assert_eq!(applied(&bodies), 1);
    harness.shutdown().await;
}

// После отложенного перезапуска новый CLI уже ждёт ввод: следующий ход должен начаться.
#[tokio::test]
async fn deferred_restart_leaves_the_session_ready_for_input() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli("synthetic").await;
    let (first, second, third) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let applied = |bodies: &[Body]| {
        bodies
            .iter()
            .filter(
                |b| matches!(b, Body::AdapterDiagnostic(f) if f.event_type == "deferred_restart_applied"),
            )
            .count()
    };
    harness
        .deliver(first, 1, &script(r#"{"restart_due":true,"restart":true}"#))
        .await;
    harness
        .wait_records("turn", |b| run_finished(b, first))
        .await;
    harness
        .deliver(
            second,
            1,
            &script(r#"{"restart_due":true,"restart":true,"after_turn":true}"#),
        )
        .await;
    harness
        .wait_records("applied", |b| applied(b) > 0 && run_finished(b, second))
        .await;
    harness
        .deliver(third, 1, &script(r#"{"delta":"после перезапуска"}"#))
        .await;
    let bodies = harness
        .wait_records("input after restart", |b| run_finished(b, third))
        .await;
    assert!(
        bodies
            .iter()
            .any(|b| matches!(b, Body::InputAccepted(f) if f.command_id == third.to_string()))
    );
    harness.shutdown().await;
}

fn git_in(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_string()
}

fn run_git_facts(bodies: &[Body], id: Uuid) -> Option<canterlot_proto::worker::v1::GitFacts> {
    bodies.iter().find_map(|b| match b {
        Body::RunFinished(f) if f.input_command_id == id.to_string() => Some(f.git.clone()),
        _ => None,
    })?
}

#[tokio::test]
async fn run_finished_carries_git_facts_with_the_capability() {
    let mut harness = Harness::start(&[]).await;
    let root = harness._root.path().to_path_buf();
    git_in(&root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("base.txt"), "base").unwrap();
    git_in(&root, &["add", "base.txt"]);
    git_in(&root, &["commit", "-q", "-m", "base"]);
    let base = git_in(&root, &["rev-parse", "HEAD"]);
    harness.attach_and_ship(0).await;
    harness.start_cli_session_tools(true).await;

    let first = Uuid::now_v7();
    harness.deliver(first, 1, "first").await;
    let bodies = harness
        .wait_records("first", |b| run_finished(b, first))
        .await;
    let facts = run_git_facts(&bodies, first).expect("git facts");
    assert!(facts.available);
    assert_eq!(facts.head_before, base);
    assert_eq!(facts.head_after, base);
    assert!(facts.commits.is_empty());

    std::fs::write(root.join("work.txt"), "work").unwrap();
    git_in(&root, &["add", "work.txt"]);
    git_in(&root, &["commit", "-q", "-m", "work between turns"]);
    let head = git_in(&root, &["rev-parse", "HEAD"]);
    let second = Uuid::now_v7();
    harness.deliver(second, 1, "second").await;
    let bodies = harness
        .wait_records("second", |b| run_finished(b, second))
        .await;
    let facts = run_git_facts(&bodies, second).expect("git facts");
    assert_eq!(facts.head_before, base);
    assert_eq!(facts.head_after, head);
    assert_eq!(facts.commits.len(), 1);
    assert_eq!(facts.commits[0].subject, "work between turns");
    assert_eq!(facts.files.len(), 1);
    assert_eq!(facts.files[0].path, "work.txt");
    harness.shutdown().await;
}

/// Ветки из `DeliverInput.merge_branches` проверяются на конец именно этого хода.
#[tokio::test]
async fn run_finished_carries_the_merge_probe_of_its_input() {
    let mut harness = Harness::start(&[]).await;
    let root = harness._root.path().to_path_buf();
    git_in(&root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("base.txt"), "base").unwrap();
    git_in(&root, &["add", "base.txt"]);
    git_in(&root, &["commit", "-q", "-m", "base"]);
    git_in(&root, &["switch", "-q", "-c", "canterlot/00000001"]);
    std::fs::write(root.join("work.txt"), "work").unwrap();
    git_in(&root, &["add", "work.txt"]);
    git_in(&root, &["commit", "-q", "-m", "delegate work"]);
    let tip = git_in(&root, &["rev-parse", "HEAD"]);
    git_in(&root, &["switch", "-q", "main"]);
    git_in(&root, &["merge", "-q", "--ff-only", "canterlot/00000001"]);
    harness.attach_and_ship(0).await;
    harness.start_cli_session_tools(true).await;

    let probed = Uuid::now_v7();
    let mut command = harness.command(probed, 1, "probe", 1);
    let Some(Kind::DeliverInput(input)) = command.kind.as_mut() else {
        unreachable!()
    };
    input.merge_branches = vec!["canterlot/00000001".into()];
    harness.deliver_command(command).await;
    let bodies = harness
        .wait_records("probed", |b| run_finished(b, probed))
        .await;
    let facts = run_git_facts(&bodies, probed).expect("git facts");
    assert_eq!(facts.merges.len(), 1);
    assert_eq!(facts.merges[0].branch, "canterlot/00000001");
    assert_eq!(facts.merges[0].tip, tip);
    assert_eq!(facts.merges[0].unmerged, 0);
    assert!(!facts.merges[0].missing);

    let plain = Uuid::now_v7();
    harness.deliver(plain, 1, "plain").await;
    let bodies = harness
        .wait_records("plain", |b| run_finished(b, plain))
        .await;
    let facts = run_git_facts(&bodies, plain).expect("git facts");
    assert!(facts.merges.is_empty(), "the next turn asked for nothing");
    harness.shutdown().await;
}

#[tokio::test]
async fn run_finished_has_no_git_facts_without_the_capability() {
    let mut harness = Harness::start(&[]).await;
    let root = harness._root.path().to_path_buf();
    git_in(&root, &["init", "-q", "-b", "main"]);
    harness.attach_and_ship(0).await;
    harness.start_cli_session_tools(false).await;
    let id = Uuid::now_v7();
    harness.deliver(id, 1, "turn").await;
    let bodies = harness.wait_records("turn", |b| run_finished(b, id)).await;
    assert!(run_git_facts(&bodies, id).is_none());
    harness.shutdown().await;
}

/// Факты git конечного состояния: их несёт только конец исполнения с открытым ходом.
fn terminal_git(bodies: &[Body]) -> Option<canterlot_proto::worker::v1::GitFacts> {
    bodies.iter().find_map(|b| match b {
        Body::ExecutionState(f) if f.state == "stopped" || f.state == "failed" => {
            Some(f.interrupted_git.clone())
        }
        _ => None,
    })?
}

fn journal_closed(bodies: &[Body]) -> bool {
    bodies.iter().any(|b| matches!(b, Body::JournalClosed(_)))
}

// CLI умер посреди хода после коммита и с грязным файлом: RunFinished не будет, а факты git
// хода приходят с конечным состоянием, после выхода всей группы процессов.
#[tokio::test]
async fn cli_death_mid_turn_reports_git_facts_with_the_terminal_state() {
    let mut harness = Harness::start(&[]).await;
    let root = harness._root.path().to_path_buf();
    git_in(&root, &["init", "-q", "-b", "main"]);
    // Шаг git_commit делает `add -A`: каталог исполнения и журналы стенда в копию не идут.
    std::fs::write(root.join(".gitignore"), "*\n!*.txt\n!.gitignore\n").unwrap();
    std::fs::write(root.join("base.txt"), "base").unwrap();
    git_in(&root, &["add", ".gitignore", "base.txt"]);
    git_in(&root, &["commit", "-q", "-m", "base"]);
    let base = git_in(&root, &["rev-parse", "HEAD"]);
    harness.attach_and_ship(0).await;
    harness.start_cli_session_tools(true).await;
    let id = Uuid::now_v7();
    harness
        .deliver(
            id,
            1,
            &script(
                r#"{"delta":"partial"},
                {"git_commit":{"path":"work.txt","content":"work","subject":"work before the crash"}},
                {"write_file":{"path":"dirty.txt","content":"dirty"}},
                {"exit":3}"#,
            ),
        )
        .await;
    let bodies = harness.wait_records("closed", journal_closed).await;
    assert!(!run_finished(&bodies, id), "the dead CLI ended no turn");
    let stopping = index(&bodies, |b| state(b, "stopping")).unwrap();
    let terminal = index(
        &bodies,
        |b| matches!(b, Body::ExecutionState(f) if f.state == "failed" && f.outcome == "crashed"),
    )
    .expect("terminal state");
    assert!(stopping < terminal);
    let facts = terminal_git(&bodies).expect("git facts of the interrupted turn");
    assert!(facts.available);
    assert_eq!(facts.head_before, base);
    assert_eq!(facts.head_after, git_in(&root, &["rev-parse", "HEAD"]));
    assert_eq!(facts.commits.len(), 1);
    assert_eq!(facts.commits[0].subject, "work before the crash");
    assert_eq!(facts.files.len(), 1);
    assert_eq!(facts.files[0].path, "work.txt");
    assert!(facts.dirty, "dirty.txt is uncommitted");
    assert!(harness.wait_exit().await.success());
}

// Зависший git не держит конец исполнения: сбор ограничен тем же сроком, что у конца хода,
// а фактов нет вовсе (хаб оставляет строку «unknown»).
#[tokio::test]
async fn hung_git_does_not_hold_the_terminal_state_of_a_dead_cli() {
    let bin = TempDir::new().unwrap();
    let fake = bin.path().join("git");
    std::fs::write(&fake, "#!/bin/sh\nexec sleep 600\n").unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut harness = Harness::start(&[("PATH", &path)]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli_session_tools(true).await;
    let id = Uuid::now_v7();
    harness
        .deliver(id, 1, &script(r#"{"delta":"partial"},{"exit":3}"#))
        .await;
    let bodies = harness.wait_records("closed", journal_closed).await;
    assert!(
        bodies.iter().any(
            |b| matches!(b, Body::ExecutionState(f) if f.state == "failed" && f.outcome == "crashed")
        ),
        "the failure is reported"
    );
    assert!(terminal_git(&bodies).is_none());
    assert!(harness.wait_exit().await.success());
}

// Ход кончился как обычно: факты идут с RunFinished, а конечное состояние их не несёт.
#[tokio::test]
async fn a_finished_turn_leaves_the_terminal_state_without_git_facts() {
    let mut harness = Harness::start(&[]).await;
    let root = harness._root.path().to_path_buf();
    git_in(&root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("base.txt"), "base").unwrap();
    git_in(&root, &["add", "base.txt"]);
    git_in(&root, &["commit", "-q", "-m", "base"]);
    harness.attach_and_ship(0).await;
    harness.start_cli_session_tools(true).await;
    let id = Uuid::now_v7();
    harness.deliver(id, 1, "turn").await;
    let bodies = harness.wait_records("turn", |b| run_finished(b, id)).await;
    assert!(run_git_facts(&bodies, id).is_some_and(|facts| facts.available));
    harness
        .send(down::Msg::Stop(StopRequest {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            force: false,
            ..Default::default()
        }))
        .await;
    let bodies = harness.wait_records("closed", journal_closed).await;
    assert!(bodies.iter().any(|b| state(b, "stopped")));
    assert!(terminal_git(&bodies).is_none());
    assert!(harness.wait_exit().await.success());
}

#[tokio::test]
async fn background_work_reaches_the_journal_with_its_capability() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli_background(true).await;
    let id = Uuid::now_v7();
    let steps = script(
        r#"{"background":{"tasks":[{"task_id":"a1","kind":"agent","state":"running","description":"sub"}],"wake_turn":true}}"#,
    );
    harness.deliver(id, 1, &steps).await;
    let bodies = harness.wait_records("turn", |b| run_finished(b, id)).await;
    let fact = bodies
        .iter()
        .find_map(|b| match b {
            Body::BackgroundWorkChanged(fact) => Some(fact),
            _ => None,
        })
        .expect("background record");
    assert_eq!(fact.tasks.len(), 1);
    assert_eq!(fact.tasks[0].task_id, "a1");
    assert_eq!(fact.tasks[0].description, "sub");
    assert!(fact.wake_turn);
    harness.shutdown().await;
}

#[tokio::test]
async fn background_work_is_dropped_once_with_a_diagnostic_without_capability() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli_background(false).await;
    let id = Uuid::now_v7();
    let steps =
        script(r#"{"background":{"tasks":[]}},{"background":{"tasks":[],"wake_turn":true}}"#);
    harness.deliver(id, 1, &steps).await;
    let bodies = harness.wait_records("turn", |b| run_finished(b, id)).await;
    assert!(
        !bodies
            .iter()
            .any(|b| matches!(b, Body::BackgroundWorkChanged(_)))
    );
    let drops = bodies
        .iter()
        .filter(|b| {
            matches!(b, Body::AdapterDiagnostic(f)
                if f.kind == "capability_missing" && f.event_type == "background_dropped")
        })
        .count();
    assert_eq!(drops, 1);
    harness.shutdown().await;
}

#[tokio::test]
async fn todo_is_dropped_once_with_a_diagnostic_without_todo_v1() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli_todo(false).await;
    let id = Uuid::now_v7();
    let steps = script(
        r#"{"todo":[{"text":"а","status":"pending"}]},{"todo":[{"text":"б","status":"pending"}]}"#,
    );
    harness.deliver(id, 1, &steps).await;
    let bodies = harness.wait_records("turn", |b| run_finished(b, id)).await;
    assert!(todos(&bodies).is_empty());
    let drops = bodies
        .iter()
        .filter(|b| {
            matches!(b, Body::AdapterDiagnostic(f)
                if f.kind == "capability_missing" && f.event_type == "todo_dropped")
        })
        .count();
    assert_eq!(drops, 1);
    harness.shutdown().await;
}

fn suggestions(bodies: &[Body]) -> Vec<&canterlot_proto::worker::v1::PromptSuggested> {
    bodies
        .iter()
        .filter_map(|body| match body {
            Body::PromptSuggested(fact) => Some(fact),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn prompt_suggestion_is_recorded_trimmed_when_the_hub_enabled_it() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli_suggestions(true, false).await;
    let id = Uuid::now_v7();
    // Как у Claude Code: кадр подсказки идёт после конца хода.
    harness
        .deliver(
            id,
            1,
            &script(r#"{"after_turn":[{"suggestion":"  add tests  "}]}"#),
        )
        .await;
    let bodies = harness
        .wait_records("suggestion", |b| !suggestions(b).is_empty())
        .await;
    assert!(run_finished(&bodies, id));
    let found = suggestions(&bodies);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].text, "add tests");
    assert!(found[0].generation > 0);
    assert_eq!(
        found[0].input_command_id,
        id.to_string(),
        "tied to its turn"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn late_suggestion_of_the_previous_turn_is_not_recorded_after_the_next_input() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness.start_cli_suggestions(true, false).await;
    let release_late = harness._root.path().join("late");
    let release_next = harness._root.path().join("next");
    let first = Uuid::now_v7();
    harness
        .deliver(
            first,
            1,
            &script(&format!(
                r#"{{"after_turn":[{{"wait_file":"{}"}},{{"suggestion":"stale"}},{{"unknown":{{"event_type":"oversized_frame"}}}}]}}"#,
                release_late.display()
            )),
        )
        .await;
    harness
        .wait_records("first turn", |b| run_finished(b, first))
        .await;
    let second = Uuid::now_v7();
    harness
        .deliver(
            second,
            1,
            &script(&format!(r#"{{"wait_file":"{}"}}"#, release_next.display())),
        )
        .await;
    harness
        .wait_records("second transmitted", |b| transmissions(b, second) > 0)
        .await;
    // Подсказка первого хода приходит, когда второй ввод уже передан CLI.
    std::fs::write(&release_late, "").unwrap();
    let bodies = harness
        .wait_records("late marker", |b| {
            b.iter().any(
                |body| matches!(body, Body::AdapterDiagnostic(d) if d.event_type == "oversized_frame"),
            )
        })
        .await;
    assert!(suggestions(&bodies).is_empty(), "stale suggestion recorded");
    std::fs::write(&release_next, "").unwrap();
    harness
        .wait_records("second turn", |b| run_finished(b, second))
        .await;
    harness.shutdown().await;
}

#[tokio::test]
async fn prompt_suggestion_is_dropped_silently_without_the_hub_or_for_a_delegate() {
    for (enabled, isolate) in [(false, false), (true, true)] {
        let mut harness = Harness::start(&[]).await;
        harness.attach_and_ship(0).await;
        harness.start_cli_suggestions(enabled, isolate).await;
        let id = Uuid::now_v7();
        harness
            .deliver(
                id,
                1,
                &script(
                    r#"{"after_turn":[{"suggestion":"add tests"},{"unknown":{"event_type":"codex_warning"}}]}"#,
                ),
            )
            .await;
        let bodies = harness
            .wait_records("after turn", |b| {
                b.iter().any(|body| {
                    matches!(body, Body::AdapterDiagnostic(d) if d.event_type == "codex_warning")
                })
            })
            .await;
        assert!(suggestions(&bodies).is_empty(), "{enabled} {isolate}");
        harness.shutdown().await;
    }
}

// Сообщение новой управляющей службы, которого эта сборка не знает: связь остаётся.
#[tokio::test]
async fn unknown_control_message_keeps_the_link_and_capabilities_are_advertised() {
    use canterlot_proto::worker::ipc::InterruptRequest;
    use tokio::io::AsyncWriteExt;
    let mut harness = Harness::start(&[]).await;
    let attached = harness.attach_and_ship(0).await;
    for capability in [
        canterlot_proto::limits::IPC_CAP_IGNORE_UNKNOWN,
        canterlot_proto::limits::IPC_CAP_COMPACT,
        canterlot_proto::limits::IPC_CAP_STEER,
    ] {
        assert!(
            attached.ipc_capabilities.iter().any(|c| c == capability),
            "{:?}",
            attached.ipc_capabilities
        );
    }
    harness.start_cli("synthetic").await;
    // Поле 99 с пустым значением: для этой сборки `msg` пуст.
    let conn = harness.conn.as_mut().unwrap();
    conn.write
        .write_all(&[0, 0, 0, 3, 0x9a, 0x06, 0x00])
        .await
        .unwrap();
    let id = Uuid::now_v7();
    harness
        .send(down::Msg::Interrupt(InterruptRequest {
            command_id: id.to_string(),
            dispatch_attempt: 1,
            ..Default::default()
        }))
        .await;
    harness
        .wait_records("the link still carries commands", |b| {
            !interrupt_states(b, id).is_empty()
        })
        .await;
    harness.shutdown().await;
}

/// Отказ запуска без адаптера доходит до хаба диагностикой, а не только строкой в лог.
#[tokio::test]
async fn an_unknown_profile_start_is_a_diagnostic_in_the_journal() {
    let mut harness = Harness::start(&[]).await;
    harness.attach_and_ship(0).await;
    harness
        .send(down::Msg::StartCli(StartCli {
            profile: "missing".into(),
            workdir: harness._root.path().to_string_lossy().into_owned(),
            instructions: Some(Instructions {
                mode: "clean".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await;
    let bodies = harness
        .wait_records("start failure diagnostic and closed", |bodies| {
            let diagnostic = bodies.iter().any(|body| {
                matches!(body, Body::AdapterDiagnostic(fact)
                    if fact.kind == "start_failed" && fact.event_type == "unknown_profile")
            });
            let failed = bodies.iter().any(
                |body| matches!(body, Body::ExecutionState(fact) if fact.outcome == "start_failed"),
            );
            let closed = bodies
                .iter()
                .any(|body| matches!(body, Body::JournalClosed(_)));
            diagnostic && failed && closed
        })
        .await;
    assert!(
        index(&bodies, |b| state(b, "stopping")).is_some(),
        "the failed start still goes through stopping: {:?}",
        bodies.iter().map(kind).collect::<Vec<_>>()
    );
    assert!(
        bodies.iter().any(
            |body| matches!(body, Body::ExecutionState(fact) if fact.outcome == "start_failed")
        ),
        "the execution must still fail: {:?}",
        bodies.iter().map(kind).collect::<Vec<_>>()
    );
    assert!(harness.wait_exit().await.success());
}

/// Двойник Codex в своём каталоге: сценарий рукопожатия с форком и один ход.
fn codex_branch_fake(child: &str, turn: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    let exe = dir.path().join("fake-codex");
    crate::fake_exec::write_executable(&exe, crate::codex_e2e::REPLAY, 0o700);
    let mut evidence = crate::codex_e2e::branch_supervisor_evidence(child, turn);
    for line in &mut evidence {
        *line = format!("{line}\n");
    }
    fs::write(dir.path().join("evidence.jsonl"), evidence.concat()).unwrap();
    fs::write(dir.path().join("version"), "codex-cli 0.172.0").unwrap();
    std::os::unix::fs::symlink(
        crate::codex_e2e::repo_fixtures(),
        dir.path().join("fixtures"),
    )
    .unwrap();
    dir
}

async fn codex_branch_harness(fake: &TempDir, env: &[(&str, &str)]) -> Harness {
    let spec = format!(
        "[codex]\nexecutable = \"{}\"\n",
        fake.path().join("fake-codex").display()
    );
    Harness::start_with(env, "60s", &spec).await
}

async fn start_codex_branch(harness: &mut Harness) {
    harness
        .send(down::Msg::StartCli(StartCli {
            profile: "codex".into(),
            workdir: harness._root.path().to_string_lossy().into_owned(),
            model: "gpt-6-luna".into(),
            effort: "low".into(),
            permission_mode: "bypass".into(),
            instructions: Some(Instructions {
                mode: "owner".into(),
                ..Default::default()
            }),
            fork_recipe: Some(canterlot_proto::worker::v1::ForkRecipe {
                harness: "codex".into(),
                native_session_id: BRANCH_SOURCE.into(),
                cut: BRANCH_CUT.into(),
            }),
            fork_at_v1: true,
            ..Default::default()
        }))
        .await;
}

fn codex_stdin_entries(dir: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(dir.join("stdin.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Убийство (а) Codex: форк ещё не записан, ни одного `thread/fork` не ушло.
#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn a_codex_branch_killed_before_the_fork_is_written_sends_nothing() {
    let fake = codex_branch_fake("thread-child", "turn-of-N");
    let mut harness = codex_branch_harness(
        &fake,
        &[("CANTERLOT_FAULT_ABORT_AT", "before_adapter_start")],
    )
    .await;
    harness.attach_and_ship(0).await;
    start_codex_branch(&mut harness).await;
    harness.wait_aborted_exit().await;
    let entries = codex_stdin_entries(fake.path());
    assert!(
        entries.iter().all(|entry| entry["method"] != "thread/fork"),
        "{entries:?}"
    );
    let bodies = journal_bodies(&harness.exec_dir);
    assert!(
        !bodies
            .iter()
            .any(|body| matches!(body, Body::TransmissionStarted(_))),
        "{bodies:?}"
    );
}

/// Убийство (б) Codex: форк записан, но `turn/start` первого ввода не ушёл.
#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn a_codex_branch_killed_after_the_fork_before_delivery_sends_no_prompt() {
    let fake = codex_branch_fake("thread-child", "turn-of-N");
    let mut harness =
        codex_branch_harness(&fake, &[("CANTERLOT_FAULT_ABORT_AT", "before_first_byte")]).await;
    harness.attach_and_ship(0).await;
    start_codex_branch(&mut harness).await;
    harness
        .next_message(|message| matches!(message, up::Msg::CliStarted(_)))
        .await;
    let id = Uuid::now_v7();
    let command = harness.command(id, 1, "the prompt", 1);
    harness
        .send(down::Msg::Deliver(canterlot_proto::worker::ipc::Deliver {
            command: Some(command),
            ..Default::default()
        }))
        .await;
    harness.wait_aborted_exit().await;
    let entries = codex_stdin_entries(fake.path());
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["method"] == "thread/fork")
            .count(),
        1
    );
    assert!(
        entries.iter().all(|entry| entry["method"] != "turn/start"),
        "no prompt may reach the child: {entries:?}"
    );
    let bodies = journal_bodies(&harness.exec_dir);
    assert_eq!(transmissions(&bodies, id), 1, "the intent is durable");
    assert!(
        !bodies
            .iter()
            .any(|body| matches!(body, Body::InputAccepted(_))),
        "{bodies:?}"
    );
}

/// Убийство (в) Codex, решающее: ребёнок принял ввод, а квитанция не дошла.
#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn a_codex_branch_killed_after_acceptance_delivers_the_prompt_once() {
    let fake = codex_branch_fake("thread-child", "turn-of-N");
    let mut harness = codex_branch_harness(
        &fake,
        &[("CANTERLOT_FAULT_ABORT_AT", "after_accepted_before_record")],
    )
    .await;
    harness.attach_and_ship(0).await;
    start_codex_branch(&mut harness).await;
    harness
        .next_message(|message| matches!(message, up::Msg::CliStarted(_)))
        .await;
    let id = Uuid::now_v7();
    let command = harness.command(id, 1, "the prompt", 1);
    harness
        .send(down::Msg::Deliver(canterlot_proto::worker::ipc::Deliver {
            command: Some(command),
            ..Default::default()
        }))
        .await;
    harness.wait_aborted_exit().await;
    let entries = codex_stdin_entries(fake.path());
    let prompts = entries
        .iter()
        .filter(|entry| entry["method"] == "turn/start")
        .count();
    assert_eq!(prompts, 1, "the prompt reaches the child once: {entries:?}");
    let bodies = journal_bodies(&harness.exec_dir);
    assert_eq!(transmissions(&bodies, id), 1, "the intent is durable");
    assert!(
        !bodies
            .iter()
            .any(|body| matches!(body, Body::InputAccepted(_))),
        "the receipt was not written before the kill: {bodies:?}"
    );
}

// --- «Ветка отсюда»: граница одноразовости на убийствах ---------------------------

const BRANCH_SOURCE: &str = "018f0a10-0000-7000-8000-0000000000aa";
const BRANCH_CUT: &str = "018f0a10-0000-7000-8000-0000000000bb";

/// Двойник Claude Code в своём каталоге: каталог держит кадры хода и `args.json`.
fn branch_fake(turns: &[&str]) -> TempDir {
    let dir = TempDir::new().unwrap();
    let exe = dir.path().join("fake-claude");
    crate::fake_exec::write_executable(&exe, include_str!("support/fake_claude.py"), 0o700);
    for (index, turn) in turns.iter().enumerate() {
        fs::write(dir.path().join(format!("turn{}.json", index + 1)), turn).unwrap();
    }
    fs::write(dir.path().join("version"), "2.1.332").unwrap();
    dir
}

/// Каталог истории Claude Code с записью источника и точкой разреза.
fn branch_claude_config(fake: &Path) -> PathBuf {
    let project = fake.join("claude-config").join("projects").join(
        canterlot_worker::machine::claude_history::project_slug("/srv/source"),
    );
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join(format!("{BRANCH_SOURCE}.jsonl")),
        format!("{{\"type\":\"user\",\"uuid\":\"{BRANCH_CUT}\"}}\n"),
    )
    .unwrap();
    fake.join("claude-config")
}

async fn branch_harness(fake: &TempDir, env: &[(&str, &str)]) -> Harness {
    let spec = format!(
        "[claude_code]\nexecutable = \"{}\"\nallow_paid_model_poll = false\n",
        fake.path().join("fake-claude").display()
    );
    let config = branch_claude_config(fake.path());
    let config = config.to_str().unwrap().to_owned();
    let mut all = env.to_vec();
    all.push(("CLAUDE_CONFIG_DIR", config.as_str()));
    Harness::start_with(&all, "60s", &spec).await
}

async fn start_branch(harness: &mut Harness) {
    harness
        .send(down::Msg::StartCli(StartCli {
            profile: "claude_code".into(),
            workdir: harness._root.path().to_string_lossy().into_owned(),
            model: "haiku".into(),
            effort: "low".into(),
            permission_mode: "bypass".into(),
            instructions: Some(Instructions {
                mode: "owner".into(),
                ..Default::default()
            }),
            fork_recipe: Some(canterlot_proto::worker::v1::ForkRecipe {
                harness: "claude_code".into(),
                native_session_id: BRANCH_SOURCE.into(),
                cut: BRANCH_CUT.into(),
            }),
            fork_at_v1: true,
            ..Default::default()
        }))
        .await;
}

/// Приёмник журнала сопровождения после убийства ветки.
fn journal_bodies(exec_dir: &Path) -> Vec<Body> {
    read_sj(exec_dir)
        .into_iter()
        .map(|(_, body)| body)
        .collect()
}

/// Убийство (а): форк ещё не записан. Источник не тронут, ввода нет, журнал без передачи.
#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn a_branch_killed_before_the_fork_is_written_sends_nothing() {
    let fake = branch_fake(&[]);
    let mut harness = branch_harness(
        &fake,
        &[("CANTERLOT_FAULT_ABORT_AT", "before_adapter_start")],
    )
    .await;
    harness.attach_and_ship(0).await;
    start_branch(&mut harness).await;
    harness.wait_aborted_exit().await;
    assert!(
        !fake.path().join("args.json").exists(),
        "no CLI may be launched before the fork"
    );
    let bodies = journal_bodies(&harness.exec_dir);
    assert!(
        !bodies
            .iter()
            .any(|body| matches!(body, Body::TransmissionStarted(_))),
        "{bodies:?}"
    );
}

/// Убийство (б): форк записан (CLI запущен копией), но первый ввод ещё не ушёл в CLI.
#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn a_branch_killed_after_the_fork_before_delivery_sends_no_prompt() {
    let fake = branch_fake(&[]);
    let mut harness =
        branch_harness(&fake, &[("CANTERLOT_FAULT_ABORT_AT", "before_first_byte")]).await;
    harness.attach_and_ship(0).await;
    start_branch(&mut harness).await;
    harness
        .next_message(|message| matches!(message, up::Msg::CliStarted(_)))
        .await;
    let id = Uuid::now_v7();
    let command = harness.command(id, 1, "the prompt", 1);
    harness
        .send(down::Msg::Deliver(canterlot_proto::worker::ipc::Deliver {
            command: Some(command),
            ..Default::default()
        }))
        .await;
    harness.wait_aborted_exit().await;
    let stdin = fs::read_to_string(fake.path().join("stdin.log")).unwrap_or_default();
    assert!(stdin.is_empty(), "no prompt may reach the child: {stdin}");
    let bodies = journal_bodies(&harness.exec_dir);
    assert_eq!(transmissions(&bodies, id), 1, "the intent is durable");
    assert!(
        !bodies
            .iter()
            .any(|body| matches!(body, Body::InputAccepted(_))),
        "{bodies:?}"
    );
}

/// Убийство (в), решающее: ребёнок принял ввод, а квитанция не дошла ни до журнала, ни до
/// хаба. Промпт уходит один раз, намерение остаётся без приёма — хаб назовёт доставку
/// неопределённой и не повторит ввод.
#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn a_branch_killed_after_acceptance_delivers_the_prompt_once() {
    let fake = branch_fake(&[
        r#"[{"type":"command_lifecycle","command_uuid":"@input","state":"started"}]"#,
    ]);
    let mut harness = branch_harness(
        &fake,
        &[("CANTERLOT_FAULT_ABORT_AT", "after_accepted_before_record")],
    )
    .await;
    harness.attach_and_ship(0).await;
    start_branch(&mut harness).await;
    harness
        .next_message(|message| matches!(message, up::Msg::CliStarted(_)))
        .await;
    let id = Uuid::now_v7();
    let command = harness.command(id, 1, "the prompt", 1);
    harness
        .send(down::Msg::Deliver(canterlot_proto::worker::ipc::Deliver {
            command: Some(command),
            ..Default::default()
        }))
        .await;
    harness.wait_aborted_exit().await;
    let stdin = fs::read_to_string(fake.path().join("stdin.log")).unwrap_or_default();
    assert_eq!(
        stdin.lines().count(),
        1,
        "the prompt reaches the child exactly once: {stdin}"
    );
    let bodies = journal_bodies(&harness.exec_dir);
    assert_eq!(transmissions(&bodies, id), 1, "the intent is durable");
    assert!(
        !bodies
            .iter()
            .any(|body| matches!(body, Body::InputAccepted(_))),
        "the receipt was not written before the kill: {bodies:?}"
    );
}

/// Смена инструкций в первом вводе ветки: перезапуск готовится до намерения передачи,
/// пока рецепт цел, и снова форкает источник. `--resume` ребёнка до первого хода CLI
/// отверг бы: записи у него ещё нет (проба q4b).
#[tokio::test]
async fn the_first_branch_instruction_change_restarts_as_the_same_fork() {
    let fake = branch_fake(&[
        r#"[{"type":"command_lifecycle","command_uuid":"@input","state":"started"},{"type":"result","subtype":"success","is_error":false,"user_message_uuids":["@input"]}]"#,
    ]);
    std::fs::write(fake.path().join("resume-guard"), "1").unwrap();
    let mut harness = branch_harness(&fake, &[]).await;
    harness.attach_and_ship(0).await;
    start_branch(&mut harness).await;
    let up::Msg::CliStarted(started) = harness
        .next_message(|message| matches!(message, up::Msg::CliStarted(_)))
        .await
    else {
        unreachable!()
    };
    let id = Uuid::now_v7();
    let mut command = harness.command(id, 1, "the prompt", 1);
    if let Some(Kind::DeliverInput(input)) = command.kind.as_mut() {
        input.settings = Some(SettingsOverride {
            instructions: Some(Instructions {
                mode: "preset".into(),
                text: "BRANCH-PRESET".into(),
                preset_id: Uuid::nil().to_string(),
                revision: 1,
                title: "Пресет".into(),
            }),
            ..Default::default()
        });
    }
    harness.deliver_command(command).await;
    harness
        .wait_records("first branch input accepted", |bodies| {
            bodies.iter().any(
                |body| matches!(body, Body::InputAccepted(fact) if fact.command_id == id.to_string()),
            )
        })
        .await;
    assert!(
        !fake.path().join("resume-guard-refused").exists(),
        "the restart resumed a child without a transcript"
    );
    let args: Vec<String> =
        serde_json::from_str(&fs::read_to_string(fake.path().join("args.json")).unwrap()).unwrap();
    let resume = args
        .iter()
        .position(|arg| arg == "--resume")
        .expect("--resume");
    assert!(
        args[resume + 1].ends_with(&format!("{BRANCH_SOURCE}.jsonl")),
        "the parent is forked again: {}",
        args[resume + 1]
    );
    assert!(args.iter().any(|arg| arg == "--fork-session"));
    let session = args
        .iter()
        .position(|arg| arg == "--session-id")
        .expect("--session-id");
    assert_eq!(args[session + 1], started.native_conversation_id);
    harness.shutdown().await;
}
