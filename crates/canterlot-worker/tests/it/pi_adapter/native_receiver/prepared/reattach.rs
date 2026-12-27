mod compact_journal;
mod queued_input;

use super::*;
use crate::process_guard::ProcessGuard;
use canterlot_proto::{
    go_native_execution::valid_ipc_start,
    limits::IPC_PROTOCOL_VERSION,
    worker::{
        ipc::{
            self, CliStarted, ControlToSupervisor, SupervisorToControl,
            control_to_supervisor as down, supervisor_to_control as up,
        },
        v1::{self, Command, GoExecutionBinding, StartExecution, command::Kind, record_body::Body},
    },
};
use canterlot_worker::{
    config::SupervisorTimers,
    exec::{SupervisorSpecParams, supervisor_spec_toml, supervisor_spec_toml_with_native_go},
    supervisor::{
        NativeGoSpec,
        ipc::{read_message, write_message},
    },
};
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
use std::{mem::MaybeUninit, process::Stdio};
use tokio::{
    io::{AsyncReadExt, unix::AsyncFd},
    process,
    time::timeout,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Native,
    FailedNative,
    Ordinary,
    Managed,
}

impl Mode {
    fn native(self) -> bool {
        matches!(self, Self::Native | Self::FailedNative)
    }
}

struct Link(UnixStream);

impl Link {
    async fn send(&mut self, msg: down::Msg) {
        write_message(&mut self.0, &ControlToSupervisor { msg: Some(msg) })
            .await
            .unwrap();
    }

    async fn recv(&mut self) -> up::Msg {
        timeout(WAIT, read_message::<SupervisorToControl, _>(&mut self.0))
            .await
            .expect("IPC reply deadline")
            .unwrap()
            .msg
            .unwrap()
    }

    async fn detach_without_reading_replies(mut self) {
        self.0.shutdown().await.unwrap();
        // EOF означает, что сопровождение обработало все команды перед закрытием.
        timeout(WAIT, self.0.read_to_end(&mut Vec::new()))
            .await
            .unwrap()
            .unwrap();
    }

    async fn begin_shipping(&mut self, journal: &str) -> (Vec<CliStarted>, ipc::SjBatch) {
        self.send(down::Msg::ShipFrom(ipc::ShipFrom { committed_seq: 0 }))
            .await;
        let mut starts = Vec::new();
        loop {
            match self.recv().await {
                up::Msg::CliStarted(started) => starts.push(started),
                up::Msg::SjBatch(batch) => {
                    assert_eq!(batch.journal_id, journal);
                    return (starts, batch);
                }
                other => panic!("unexpected reply before SJ: {other:?}"),
            }
        }
    }

    async fn through_closed(&mut self, mut batch: ipc::SjBatch, execution: Uuid) -> u64 {
        loop {
            if let Some(record) = batch.records.iter().find(|record| {
                matches!(record.body.as_ref().and_then(|body| body.body.as_ref()),
                    Some(Body::JournalClosed(closed))
                        if closed.execution_id == execution.to_string() && closed.generation == 1)
            }) {
                return record.seq;
            }
            let up::Msg::SjBatch(next) = self.recv().await else {
                panic!("expected SJ through JournalClosed");
            };
            assert_eq!(next.journal_id, batch.journal_id);
            batch = next;
        }
    }
}

const SECRET: &[u8] = b"synthetic-attach-secret";

async fn attach(socket: &Path, execution: Uuid) -> (Link, ipc::Attached) {
    let mut link = Link(UnixStream::connect(socket).await.unwrap());
    link.send(down::Msg::Attach(ipc::Attach {
        go_native_input_reconcile_v1: None,
        protocol_version: IPC_PROTOCOL_VERSION,
        secret: SECRET.to_vec(),
        execution_id: execution.to_string(),
        generation: 1,
    }))
    .await;
    let up::Msg::Attached(attached) = link.recv().await else {
        panic!("Attached must be first");
    };
    (link, attached)
}

async fn socket_published(watch: AsyncFd<std::os::fd::OwnedFd>, socket: &Path) {
    while !socket.exists() {
        let mut ready = watch.readable().await.unwrap();
        let mut buffer = [MaybeUninit::uninit(); 1024];
        let mut events = inotify::Reader::new(ready.get_inner(), &mut buffer);
        while events.next().is_ok() {}
        ready.clear_ready();
    }
}

fn start_message(
    mode: Mode,
    bench: &Bench,
    local: &Local,
    execution: Uuid,
    conversation: Uuid,
    compact_v1: bool,
) -> down::Msg {
    let pin = &local.pins[TARGET];
    let model = match mode {
        Mode::Managed => "opencode-go/deepseek-v4.1-flash",
        Mode::Ordinary => bench.spec.model.as_str(),
        _ => MODEL,
    };
    let start = StartExecution {
        conversation_id: conversation.to_string(),
        harness: "pi".into(),
        model: model.into(),
        effort: bench.spec.effort.clone(),
        permission_mode: bench.spec.permission_mode.clone(),
        workdir: bench.spec.workdir.to_str().unwrap().into(),
        capabilities: if compact_v1 {
            vec!["compact_v1".into()]
        } else {
            Vec::new()
        },
        instructions: Some(v1::Instructions {
            mode: "clean".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let cli = ipc::StartCli {
        profile: start.harness.clone(),
        workdir: start.workdir.clone(),
        model: start.model.clone(),
        effort: start.effort.clone(),
        permission_mode: start.permission_mode.clone(),
        instructions: start.instructions.clone(),
        compact_v1,
        ..Default::default()
    };
    let command = |kind| Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: execution.to_string(),
        execution_generation: 1,
        kind: Some(kind),
    };
    if mode.native() {
        let binding = Some(pin.clone());
        let frame = ipc::GoNativeStart {
            command: Some(command(Kind::GoNativeStart(v1::GoNativeStart {
                binding: binding.clone(),
                start: Some(start),
            }))),
            binding,
            start: Some(cli),
        };
        assert!(valid_ipc_start(&frame));
        down::Msg::GoNativeStart(frame)
    } else if mode == Mode::Managed {
        let binding = Some(GoExecutionBinding {
            account: pin.usage_source.clone(),
            profile_id: pin.source_profile_id.clone(),
            binding_revision: pin.source_binding_revision.clone(),
            harness: pin.harness.clone(),
            model: model.into(),
            pricing: pin.pricing,
        });
        down::Msg::GoStart(ipc::GoStart {
            command: Some(command(Kind::GoStart(v1::GoStart {
                binding: binding.clone(),
                start: Some(start),
            }))),
            binding,
            start: Some(cli),
        })
    } else {
        down::Msg::StartCli(cli)
    }
}

struct Supervisor {
    child: process::Child,
    _guard: ProcessGuard,
    _runtime: TempDir,
    dir: PathBuf,
    socket: PathBuf,
    execution: Uuid,
    conversation: Uuid,
}

async fn spawn_supervisor(
    bench: &Bench,
    local: &Local,
    mode: Mode,
    compact_write_gate: Option<&Path>,
) -> Supervisor {
    let execution = Uuid::now_v7();
    let conversation = Uuid::now_v7();
    let dir = bench.data.join("executions").join(execution.to_string());
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.join("ipc.sock");
    let params = SupervisorSpecParams {
        execution_id: execution,
        conversation_id: conversation,
        generation: 1,
        timers: &SupervisorTimers::default(),
        agent_nice: 0,
        data_dir: &bench.data,
        runtime_dir: None,
        pi: Some(bench.cfg.clone()),
        claude_code: None,
        codex: None,
        opencode: None,
        delegate_mcp_servers: &[],
        usage_only_go_sources: &Default::default(),
    };
    let spec = if mode.native() {
        supervisor_spec_toml_with_native_go(
            &params,
            &NativeGoSpec {
                machine_id: local.config.machine_id,
                restore_generation: local.config.restore_generation,
                go_profiles: local.config.go_profiles.clone(),
            },
        )
    } else {
        supervisor_spec_toml(&params)
    }
    .unwrap();
    fs::write(dir.join("spec.toml"), spec).unwrap();
    fs::write(dir.join("secret"), SECRET).unwrap();
    fs::set_permissions(dir.join("secret"), fs::Permissions::from_mode(0o600)).unwrap();
    let watch = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
    inotify::add_watch(&watch, &dir, WatchFlags::MOVED_TO | WatchFlags::ATTRIB).unwrap();
    // Дескриптор остаётся во владении AsyncFd, а register требует unsafe.
    #[expect(deprecated)]
    let watch = AsyncFd::new(watch).unwrap();
    let runtime = tempfile::Builder::new()
        .prefix("cl-reattach-")
        .tempdir_in("/dev/shm")
        .unwrap();
    fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let executable = Path::new(env!("CARGO_BIN_EXE_canterlot-worker"));
    let guard = ProcessGuard::for_executable(bench._root.path(), executable);
    let mut command = process::Command::new(executable);
    command.env_clear();
    if let Some(path) = compact_write_gate {
        command.env("CANTERLOT_TEST_SEAMS_PI_COMPACT_WRITE", path);
    }
    let child = command
        .args(["supervise", "--exec-dir"])
        .arg(&dir)
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &bench.home)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("TMPDIR", bench._root.path())
        .env(
            if mode == Mode::Managed {
                "CANTERLOT_TEST_SEAMS_GO_EXECUTION"
            } else {
                "CANTERLOT_TEST_SEAMS_GO_NATIVE_EXECUTION"
            },
            "1",
        )
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    timeout(WAIT, socket_published(watch, &socket))
        .await
        .expect("socket publication");

    Supervisor {
        child,
        _guard: guard,
        _runtime: runtime,
        dir,
        socket,
        execution,
        conversation,
    }
}

async fn reattach_case(mode: Mode) {
    let (bench, local, log) = fixture();
    let mut supervisor = spawn_supervisor(&bench, &local, mode, None).await;
    let Supervisor {
        child,
        socket,
        execution,
        conversation,
        ..
    } = &mut supervisor;
    let (execution, conversation) = (*execution, *conversation);
    let (mut link, first) = attach(socket, execution).await;
    assert_eq!(Some(first.pid), child.id());
    assert_eq!(first.start_ticks, start_ticks(first.pid).unwrap());
    // Отмена неизвестного ввода даёт запись SJ и барьер на том же IPC.
    link.send(down::Msg::Cancel(v1::CancelInput {
        target_command_id: Uuid::now_v7().to_string(),
        target_dispatch_attempt: 1,
    }))
    .await;
    let journal = &first.sj_journal_id;
    assert!(link.begin_shipping(journal).await.0.is_empty());
    assert!(observations(&log).is_empty());
    link.detach_without_reading_replies().await;
    let (mut link, unstarted) = attach(socket, execution).await;
    assert_eq!(
        (unstarted.pid, unstarted.start_ticks),
        (first.pid, first.start_ticks)
    );
    assert!(link.begin_shipping(journal).await.0.is_empty());

    if mode == Mode::FailedNative {
        local.rotate_source(TARGET);
    }
    link.send(start_message(
        mode,
        &bench,
        &local,
        execution,
        conversation,
        false,
    ))
    .await;
    let original_reply = if mode.native() {
        None
    } else {
        let up::Msg::CliStarted(started) = link.recv().await else {
            panic!("ordinary and managed Start must still reply with CliStarted");
        };
        Some(started)
    };
    link.detach_without_reading_replies().await;

    let launches = || {
        observations(&log)
            .into_iter()
            .filter(|row| row["op"] == "exec")
            .collect::<Vec<_>>()
    };
    let launched = launches();
    let expected = if mode == Mode::FailedNative {
        assert!(launched.is_empty());
        None
    } else {
        assert_eq!(
            launched.len(),
            1,
            "the first Start must launch before reattachment"
        );
        let pid = launched[0]["pid"].as_u64().unwrap().try_into().unwrap();
        Some((pid, start_ticks(pid).unwrap()))
    };
    if let Some(started) = original_reply {
        assert_eq!(Some((started.pid, started.start_ticks)), expected);
    }
    let mut observations = Vec::new();
    let mut active = None;
    let mut running_id = None;
    for _ in 0..2 {
        let (mut link, attached) = attach(socket, execution).await;
        assert_eq!(
            (attached.pid, attached.start_ticks),
            (first.pid, first.start_ticks)
        );
        assert_eq!(&attached.sj_journal_id, journal);
        let (starts, batch) = link.begin_shipping(journal).await;
        if expected.is_some() {
            running_id = batch.records.iter().find_map(|record| {
                match record.body.as_ref()?.body.as_ref()? {
                    Body::ExecutionState(state) if state.state == "running" => {
                        Some(state.native_conversation_id.clone())
                    }
                    _ => None,
                }
            });
            assert!(
                running_id.is_some(),
                "the running state must replay in the SJ"
            );
        }
        observations.push(starts);
        active = Some((link, batch));
    }
    let (mut link, batch) = active.unwrap();
    if expected.is_some() {
        link.send(down::Msg::Stop(ipc::StopRequest {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            force: true,
            ..Default::default()
        }))
        .await;
    }
    let closed = link.through_closed(batch, execution).await;
    let (mut draining, _) = attach(socket, execution).await;
    let (draining_starts, batch) = draining.begin_shipping(journal).await;
    assert_eq!(draining.through_closed(batch, execution).await, closed);
    draining
        .send(down::Msg::SjAck(ipc::SjAck { up_to_seq: closed }))
        .await;
    let up::Msg::Exited(exited) = draining.recv().await else {
        panic!("closed SJ acknowledgment must let the supervisor exit");
    };
    if expected.is_some() {
        assert_eq!(exited.reason, "force_stopped");
    }
    timeout(WAIT, child.wait()).await.unwrap().unwrap();
    assert!(
        draining_starts.is_empty(),
        "a closed execution cannot report launch evidence"
    );
    assert_eq!(
        launches(),
        launched,
        "reattach and Stop must not launch another CLI"
    );
    if let Some((pid, ticks)) = expected {
        assert_ne!(
            start_ticks(pid).ok(),
            Some(ticks),
            "Stop must reap the original CLI"
        );
    }
    if mode == Mode::Native {
        let (pid, ticks) = expected.unwrap();
        assert_eq!(
            observations[0].len(),
            1,
            "launch evidence missing before SJ barrier"
        );
        let first = &observations[0][0];
        assert_eq!((first.pid, first.start_ticks), (pid, ticks));
        assert!(!first.native_conversation_id.is_empty());
        assert_eq!(Some(&first.native_conversation_id), running_id.as_ref());
        assert_eq!(observations[1].as_slice(), std::slice::from_ref(first));
        local.assert_no_key_opens();
    } else {
        assert!(observations.iter().all(Vec::is_empty));
    }
}

#[tokio::test]
async fn g2_392_reattach_reports_live_native_start_without_resending() {
    reattach_case(Mode::Native).await;
}

#[tokio::test]
async fn g2_392_reattach_refuses_launch_evidence_after_native_start_failure() {
    reattach_case(Mode::FailedNative).await;
}

#[tokio::test]
async fn g2_392_reattach_preserves_ordinary_and_managed_start_order() {
    reattach_case(Mode::Ordinary).await;
    reattach_case(Mode::Managed).await;
}
