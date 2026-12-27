mod terminal;

use super::*;
use canterlot_proto::{
    go_native_execution::valid_ipc_start,
    go_native_input_readiness::{valid_ipc_delivery, valid_reply},
    limits::IPC_PROTOCOL_VERSION,
    worker::{
        ipc::{self, control_to_supervisor::Msg as Down, supervisor_to_control::Msg as Up},
        v1::{
            self, Command, GoNativeInputReadinessStatus as Status, command::Kind, record_body::Body,
        },
    },
};
use canterlot_worker::{
    config::SupervisorTimers,
    exec::{SupervisorSpecParams, supervisor_spec_toml_with_native_go},
    supervisor::{
        NativeGoSpec,
        ipc::{read_message, write_message},
    },
};
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
use std::{mem::MaybeUninit, os::unix::fs::PermissionsExt, process::Stdio};
use tempfile::TempDir;
use tokio::{
    io::unix::AsyncFd,
    net::{UnixListener, UnixStream},
    time::timeout,
};

async fn send(stream: &mut UnixStream, message: Down) {
    write_message(stream, &ipc::ControlToSupervisor { msg: Some(message) })
        .await
        .unwrap();
}

async fn recv(stream: &mut UnixStream) -> Up {
    timeout(WAIT, read_message::<ipc::SupervisorToControl, _>(stream))
        .await
        .unwrap()
        .unwrap()
        .msg
        .unwrap()
}

async fn journal_batch(stream: &mut UnixStream, batch: ipc::SjBatch, facts: &mut Vec<Body>) {
    let up_to_seq = batch.records.last().unwrap().seq;
    facts.extend(
        batch
            .records
            .into_iter()
            .filter_map(|record| record.body?.body),
    );
    send(stream, Down::SjAck(ipc::SjAck { up_to_seq })).await;
}

async fn reply_with_journal(stream: &mut UnixStream, facts: &mut Vec<Body>) -> Up {
    loop {
        match recv(stream).await {
            Up::SjBatch(batch) => journal_batch(stream, batch, facts).await,
            reply => return reply,
        }
    }
}

async fn probe(
    stream: &mut UnixStream,
    correlation: &v1::GoNativeInputProbe,
    facts: &mut Vec<Body>,
) -> v1::GoNativeInputReadinessReply {
    send(stream, Down::GoNativeInputProbe(correlation.clone())).await;
    let Up::GoNativeInputReadinessReply(reply) = reply_with_journal(stream, facts).await else {
        panic!("missing correlated probe reply");
    };
    assert!(valid_reply(&reply));
    assert_eq!(reply.correlation.as_ref(), Some(correlation));
    reply
}

async fn reject_old_offer(
    stream: &mut UnixStream,
    frame: &ipc::GoNativeInputDelivery,
    facts: &mut Vec<Body>,
) {
    send(stream, Down::GoNativeInputDelivery(frame.clone())).await;
    let reply = reply_with_journal(stream, facts).await;
    let Up::GoNativeInputReadinessReply(stale) = reply else {
        panic!("old offer was admitted during OpenCode recovery: {reply:?}");
    };
    assert_eq!(stale.status, Status::DeliveryStale as i32);
    assert_eq!(stale.correlation, frame.correlation);
    assert_eq!(stale.offer_id, frame.offer_id);
}

#[derive(Clone, Copy)]
enum StreamDamage {
    End,
    Unreadable,
    Oversized,
}

struct RecoveryScript {
    trigger: PathBuf,
    socket: PathBuf,
}

fn damage_stream(bench: &Bench, damage: StreamDamage, running: bool) -> RecoveryScript {
    let (script, session) = resumable(ready());
    let mut script = native_script_with_version(
        with_go_session_reply(script, PermissionMode::Bypass),
        "2.6.7",
    );
    let root = bench.fake.dir.path();
    let trigger = root.join("break-stream");
    let socket = root.join("snapshot.sock");
    script.set_route(
        "GET",
        &format!("/api/session/{session}/inbox"),
        vec![
            Reply {
                body: Some(json!({"data": []})),
                release_socket: Some(socket.clone()),
                ..Default::default()
            },
            Reply {
                body: Some(json!({"data": []})),
                ..Default::default()
            },
        ],
    );
    if running {
        script.set_route(
            "GET",
            "/api/session/active",
            vec![Reply {
                body: Some(json!({"data": {(session): {}}})),
                ..Default::default()
            }],
        );
    }
    let before_prompt = script
        .steps
        .iter()
        .position(|step| {
            step.expected_path()
                .is_some_and(|path| path.ends_with("/prompt"))
        })
        .unwrap();
    let step = match damage {
        StreamDamage::End => Step::DropSse,
        StreamDamage::Unreadable => Step::Frame {
            raw: "data: {\"type\":\"session.tool.succ\n\n".into(),
        },
        StreamDamage::Oversized => Step::Frame {
            raw: format!("data: {}\n\n", "x".repeat(65 * 1024 * 1024)),
        },
    };
    script.steps.splice(
        before_prompt..before_prompt,
        [
            Step::WaitFile {
                path: trigger.clone(),
            },
            step,
        ],
    );
    bench.fake.rewrite(script);
    RecoveryScript { trigger, socket }
}

#[tokio::test]
async fn prepared_opencode_supervisor_sends_one_readiness_bound_prompt() {
    exercise(None).await;
}

#[tokio::test]
async fn native_opencode_readiness_rejects_old_offer_during_stream_end_recovery() {
    exercise(Some((StreamDamage::End, Projection::Idle, true))).await;
}

#[tokio::test]
async fn native_opencode_readiness_rejects_old_offer_during_unreadable_frame_recovery() {
    exercise(Some((StreamDamage::Unreadable, Projection::Running, true))).await;
}

#[tokio::test]
async fn native_opencode_readiness_rejects_old_offer_during_oversized_frame_recovery() {
    exercise(Some((StreamDamage::Oversized, Projection::Idle, true))).await;
}

#[tokio::test]
async fn native_opencode_readiness_does_not_restore_offer_after_idle_recovery() {
    exercise(Some((StreamDamage::End, Projection::Idle, false))).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Projection {
    Idle,
    Running,
}

const ATTACH_SECRET: &[u8] = b"synthetic-opencode-ipc";

async fn attach(socket: &Path, execution: Uuid) -> UnixStream {
    let mut stream = UnixStream::connect(socket).await.unwrap();
    send(
        &mut stream,
        Down::Attach(ipc::Attach {
            go_native_input_reconcile_v1: None,
            protocol_version: IPC_PROTOCOL_VERSION,
            secret: ATTACH_SECRET.to_vec(),
            execution_id: execution.to_string(),
            generation: 1,
        }),
    )
    .await;
    assert!(matches!(recv(&mut stream).await, Up::Attached(_)));
    stream
}

struct RunningSupervisor {
    child: tokio::process::Child,
    guard: crate::process_guard::ProcessGuard,
    _runtime: TempDir,
    exec: PathBuf,
    socket: PathBuf,
    execution: Uuid,
    conversation: String,
    started: ipc::CliStarted,
}

async fn start_supervisor(
    bench: &Bench,
    local: &Local,
    send_now_v1: bool,
) -> (RunningSupervisor, UnixStream) {
    let binding = &local.pins[TARGET];
    let execution = Uuid::now_v7();
    let conversation = Uuid::now_v7().to_string();
    let data = &local.config.data_dir;
    let exec = data.join("executions").join(execution.to_string());
    fs::create_dir_all(&exec).unwrap();
    fs::set_permissions(&exec, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = exec.join("ipc.sock");
    let opencode = OpenCodeConfig {
        executable: bench.fake.exe.clone(),
        owner_config: Some(bench.fake.dir.path().join("owner-config")),
        ..Default::default()
    };
    let spec = supervisor_spec_toml_with_native_go(
        &SupervisorSpecParams {
            execution_id: execution,
            generation: 1,
            conversation_id: conversation.parse().unwrap(),
            agent_nice: 0,
            timers: &SupervisorTimers::default(),
            data_dir: data,
            runtime_dir: None,
            claude_code: None,
            codex: None,
            pi: None,
            opencode: Some(opencode),
            delegate_mcp_servers: &[],
            usage_only_go_sources: &Default::default(),
        },
        &NativeGoSpec {
            machine_id: local.config.machine_id,
            restore_generation: local.config.restore_generation,
            go_profiles: local.config.go_profiles.clone(),
        },
    )
    .unwrap();
    fs::write(exec.join("spec.toml"), spec).unwrap();
    fs::write(exec.join("secret"), ATTACH_SECRET).unwrap();
    fs::set_permissions(exec.join("secret"), fs::Permissions::from_mode(0o600)).unwrap();
    let inotify = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
    inotify::add_watch(&inotify, &exec, WatchFlags::MOVED_TO | WatchFlags::ATTRIB).unwrap();
    #[expect(deprecated)]
    let watch = AsyncFd::new(inotify).unwrap();
    let runtime = tempfile::Builder::new()
        .prefix("cl-ready-")
        .tempdir_in("/dev/shm")
        .unwrap();
    fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let executable = Path::new(env!("CARGO_BIN_EXE_canterlot-worker"));
    let guard =
        crate::process_guard::ProcessGuard::for_executable(bench.fake.dir.path(), executable);
    let child = tokio::process::Command::new(executable)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", bench.fake.dir.path().join("decoy-home"))
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("CANTERLOT_TEST_SEAMS_GO_NATIVE_EXECUTION", "1")
        .args(["supervise", "--exec-dir"])
        .arg(&exec)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    timeout(WAIT, async {
        while !socket.exists() {
            let mut ready = watch.readable().await.unwrap();
            let mut buffer = [MaybeUninit::uninit(); 1024];
            let mut events = inotify::Reader::new(ready.get_inner(), &mut buffer);
            while events.next().is_ok() {}
            ready.clear_ready();
        }
    })
    .await
    .unwrap();
    let mut stream = attach(&socket, execution).await;
    let instructions = Some(v1::Instructions {
        mode: "clean".into(),
        ..Default::default()
    });
    let start = v1::StartExecution {
        conversation_id: conversation.clone(),
        harness: "opencode".into(),
        model: MODEL.into(),
        workdir: bench.spec.workdir.to_str().unwrap().into(),
        permission_mode: bench.spec.permission_mode.clone(),
        instructions: instructions.clone(),
        capabilities: send_now_v1
            .then(|| "send_now_v1".to_owned())
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let frame = ipc::GoNativeStart {
        binding: Some(binding.clone()),
        start: Some(ipc::StartCli {
            profile: start.harness.clone(),
            model: start.model.clone(),
            workdir: start.workdir.clone(),
            permission_mode: start.permission_mode.clone(),
            instructions,
            send_now_v1,
            ..Default::default()
        }),
        command: Some(Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: execution.to_string(),
            execution_generation: 1,
            kind: Some(Kind::GoNativeStart(v1::GoNativeStart {
                binding: Some(binding.clone()),
                start: Some(start),
            })),
        }),
    };
    assert!(valid_ipc_start(&frame));
    send(&mut stream, Down::GoNativeStart(frame)).await;
    let Up::CliStarted(started) = recv(&mut stream).await else {
        panic!("native OpenCode did not start")
    };

    (
        RunningSupervisor {
            child,
            guard,
            _runtime: runtime,
            exec,
            socket,
            execution,
            conversation,
            started,
        },
        stream,
    )
}

fn input_frame(
    binding: GoNativeExecutionBinding,
    execution: Uuid,
    conversation: &str,
    prompt: &str,
) -> ipc::GoNativeInputDelivery {
    let input = Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: execution.to_string(),
        execution_generation: 1,
        kind: Some(Kind::GoNativeInput(v1::GoNativeInput {
            binding: Some(binding.clone()),
            input: Some(v1::DeliverInput {
                conversation_id: conversation.into(),
                input_id: Uuid::now_v7().to_string(),
                content: vec![v1::ContentBlock {
                    block: Some(v1::content_block::Block::Text(v1::TextBlock {
                        text: prompt.into(),
                    })),
                }],
                ..Default::default()
            }),
        })),
    };
    ipc::GoNativeInputDelivery {
        offer_id: String::new(),
        correlation: Some(v1::GoNativeInputProbe {
            request_id: Uuid::now_v7().to_string(),
            command_id: input.command_id.clone(),
            execution_id: execution.to_string(),
            execution_generation: 1,
            dispatch_attempt: 1,
        }),
        delivery: Some(ipc::GoNativeDeliver {
            binding: Some(binding),
            deliver: Some(ipc::Deliver {
                command: Some(input),
                files: Vec::new(),
            }),
        }),
    }
}

async fn exercise(recovery: Option<(StreamDamage, Projection, bool)>) {
    let (bench, local, log) = fixture_with_version("2.6.7");
    let recovery_script = recovery.map(|(damage, projection, during)| {
        (
            damage_stream(&bench, damage, projection == Projection::Running),
            projection,
            during,
        )
    });
    let (mut supervisor, mut stream) = start_supervisor(&bench, &local, false).await;
    let prompt = "synthetic readiness-bound OpenCode prompt";
    let mut frame = input_frame(
        local.pins[TARGET].clone(),
        supervisor.execution,
        &supervisor.conversation,
        prompt,
    );
    let mut correlation = frame.correlation.clone().unwrap();
    let mut facts = Vec::new();
    let reply = probe(&mut stream, &correlation, &mut facts).await;
    assert_eq!(reply.status, Status::ProbeReady as i32);
    frame.offer_id = reply.offer_id;
    assert!(valid_ipc_delivery(&frame));
    let run_prompt = if let Some((ref recovery, projection, during)) = recovery_script {
        let checkpoint = canterlot_journal::Journal::open_read_only(&supervisor.exec.join("sj"))
            .unwrap()
            .last_seq();
        let listener = UnixListener::bind(&recovery.socket).unwrap();
        fs::write(&recovery.trigger, []).unwrap();
        let (snapshot, _) = timeout(WAIT, listener.accept())
            .await
            .expect("OpenCode snapshot did not start")
            .unwrap();
        if during {
            reject_old_offer(&mut stream, &frame, &mut facts).await;
            let busy = probe(&mut stream, &correlation, &mut facts).await;
            assert_eq!(busy.status, Status::ProbeBusy as i32);
        }

        send(
            &mut stream,
            Down::ShipFrom(ipc::ShipFrom {
                committed_seq: checkpoint,
            }),
        )
        .await;
        drop(snapshot);
        let reconciled = |fact: &Body| match fact {
            Body::PhaseChanged(phase) => {
                projection == Projection::Idle && phase.phase == "awaiting_input"
            }
            Body::AdapterDiagnostic(diagnostic) => {
                projection == Projection::Running
                    && diagnostic.event_type == "autonomous_run_unattributed"
            }
            _ => false,
        };
        while !facts.iter().any(reconciled) {
            let Up::SjBatch(batch) = recv(&mut stream).await else {
                panic!("expected OpenCode reconciliation in SJ");
            };
            journal_batch(&mut stream, batch, &mut facts).await;
        }
        reject_old_offer(&mut stream, &frame, &mut facts).await;
        assert!(
            facts
                .iter()
                .all(|body| !matches!(body, Body::TransmissionStarted(_)))
        );
        assert!(
            bench
                .fake
                .requests()
                .iter()
                .all(|row| !path_of(row).ends_with("/prompt"))
        );
        correlation.request_id = Uuid::now_v7().to_string();
        let next = probe(&mut stream, &correlation, &mut facts).await;
        match projection {
            Projection::Running => {
                assert_eq!(next.status, Status::ProbeBusy as i32);
                false
            }
            Projection::Idle => {
                assert_eq!(next.status, Status::ProbeReady as i32);
                assert_ne!(next.offer_id, frame.offer_id);
                frame.correlation = Some(correlation.clone());
                frame.offer_id = next.offer_id;
                true
            }
        }
    } else {
        true
    };
    if run_prompt {
        for result in ["accepted_for_gate", "duplicate"] {
            send(&mut stream, Down::GoNativeInputDelivery(frame.clone())).await;
            let Up::DeliverAck(ack) = reply_with_journal(&mut stream, &mut facts).await else {
                panic!("missing acknowledgment");
            };
            assert_eq!(ack.command_id, correlation.command_id);
            assert_eq!(ack.result, result);
        }
        if recovery_script.is_none() {
            send(
                &mut stream,
                Down::ShipFrom(ipc::ShipFrom { committed_seq: 0 }),
            )
            .await;
        }
        while !facts.iter().any(|body| {
            matches!(body, Body::RunFinished(fact)
            if fact.input_command_id == correlation.command_id)
        }) {
            let Up::SjBatch(batch) = recv(&mut stream).await else {
                panic!("expected SJ");
            };
            journal_batch(&mut stream, batch, &mut facts).await;
        }
    }
    send(
        &mut stream,
        Down::Stop(ipc::StopRequest {
            force: true,
            ..Default::default()
        }),
    )
    .await;
    assert!(matches!(
        reply_with_journal(&mut stream, &mut facts).await,
        Up::Exited(_)
    ));

    let outcomes: Vec<_> = facts
        .iter()
        .filter_map(|body| match body {
            Body::TransmissionStarted(fact) if fact.command_id == correlation.command_id => {
                Some("intent")
            }
            Body::InputAccepted(fact) if fact.command_id == correlation.command_id => {
                Some("accepted")
            }
            Body::RunFinished(fact) if fact.input_command_id == correlation.command_id => {
                assert_eq!(fact.end, v1::RunEnd::Completed as i32);
                Some("finished")
            }
            _ => None,
        })
        .collect();
    if run_prompt {
        assert_eq!(outcomes, ["intent", "accepted", "finished"]);
    } else {
        assert!(outcomes.is_empty());
    }
    timeout(WAIT, supervisor.child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(supervisor.guard.members().is_empty());
    assert!(!bench.fake.pids().contains(&supervisor.started.pid));
    let requests = bench.fake.requests();
    let prompts: Vec<_> = requests
        .iter()
        .filter(|row| row["method"] == "POST" && path_of(row).ends_with("/prompt"))
        .collect();
    assert_eq!(prompts.len(), usize::from(run_prompt));
    if let Some(effect) = prompts.first() {
        assert_eq!(effect["body"]["text"], prompt);
        assert_eq!(effect["authorized"], true);
    }
    let launches: Vec<_> = observations(&log)
        .into_iter()
        .filter(|row| {
            row["op"] == "serve" && row["pid"].as_u64() == Some(u64::from(supervisor.started.pid))
        })
        .collect();
    assert_eq!(launches.len(), 1);
    assert_receiver(&launches[0]);
    local.assert_no_key_opens();
}
