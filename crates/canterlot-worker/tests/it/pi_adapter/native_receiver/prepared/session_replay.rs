use super::*;
use crate::{
    process_guard::ProcessGuard,
    support::{Behavior, Observed, ProtocolHub, TEST_DATA_INCARNATION},
};
use canterlot_proto::{
    go_native_execution::{
        CAPABILITY_DATA_INCARNATION_V1, CAPABILITY_GO_NATIVE_EXECUTION_V1 as CAP,
        offers_data_incarnation, valid_command,
    },
    release::ReleaseGates,
    worker::ipc::OwnershipPhase,
    worker::v1::{
        CancelInput, Command, ControlDown, GoNativeStart, HeartbeatAck, Instructions,
        NativeGoCommandOutcome, NativeGoCommandOutcomeKind as Outcome, StartExecution,
        StopExecution, StreamKind, command::Kind, control_down, control_up, data_up,
        record_body::Body,
    },
};
use canterlot_worker::{
    lease::{ClientMessage, ServerMessage, decode, encode, socket_path},
    machine::go_native::acquire_profile_lease,
    session::{SessionState, Worker, WorkerError},
    store::{ReceiptClass, WorkerStore},
};
use rustix::process::{Pid, PidfdFlags, pidfd_open};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Interest, unix::AsyncFd},
    net::UnixStream,
    sync::watch,
    task::JoinHandle,
    time::timeout,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    Authorized,
    Withheld,
    IdenticalResend,
    InvalidResend,
    Heartbeat,
    SameLinkRetry,
    InterruptedSettlement,
}

struct RunningWorker {
    state: watch::Receiver<SessionState>,
    stop: watch::Sender<bool>,
    join: JoinHandle<Result<(), WorkerError>>,
}

impl RunningWorker {
    fn start(hub: &ProtocolHub, runtime: &Path) -> Self {
        Self::start_at_checkpoint(hub, runtime, None)
    }

    fn start_at_checkpoint(
        hub: &ProtocolHub,
        runtime: &Path,
        checkpoint: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Self {
        let store = WorkerStore::open(&hub.config.data_dir).unwrap();
        let worker = Worker::new(hub.config.clone(), store)
            .with_runtime_dir(runtime.to_owned())
            .with_release_gates(ReleaseGates::tests_with_go_native_execution());
        let worker = if let Some(reached) = checkpoint {
            worker.with_native_cli_identity_checkpoint(reached)
        } else {
            worker
        };
        let state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        Self { state, stop, join }
    }

    async fn live(&mut self, hub: &mut ProtocolHub) -> String {
        self.live_negotiated(hub, Some(TEST_DATA_INCARNATION)).await
    }

    async fn live_negotiated(
        &mut self,
        hub: &mut ProtocolHub,
        incarnation: Option<&str>,
    ) -> String {
        timeout(
            WAIT,
            self.state.wait_for(|state| *state == SessionState::Live),
        )
        .await
        .unwrap()
        .unwrap();
        timeout(WAIT, async {
            let mut control = None;
            let mut data = None;
            loop {
                if let Observed::Hello(hello, _) = event(hub).await {
                    if hello.stream_kind == StreamKind::Control as i32 {
                        assert!(
                            offers_data_incarnation(&hello.optional_capabilities),
                            "Control hello must offer native execution with data incarnation"
                        );
                        assert!(
                            hello.data_incarnation.is_none(),
                            "Control hello must not carry the Data incarnation proof"
                        );
                        assert!(control.is_none(), "duplicate Control hello");
                        control = Some(hello);
                    } else if hello.stream_kind == StreamKind::Data as i32 {
                        assert!(
                            offers_data_incarnation(&hello.optional_capabilities),
                            "Data hello must offer native execution with data incarnation"
                        );
                        assert_eq!(
                            hello.data_incarnation.as_deref(),
                            incarnation,
                            "Data hello incarnation proof must match the negotiated connection"
                        );
                        assert!(data.is_none(), "duplicate Data hello");
                        data = Some(hello);
                    } else {
                        panic!("unexpected hello stream kind {}", hello.stream_kind);
                    }
                }
                if let (Some(control), Some(data)) = (&control, &data) {
                    assert_eq!(control.connection_id, data.connection_id);
                    assert_eq!(control.restore_generation, data.restore_generation);
                    return control.connection_id.clone();
                }
            }
        })
        .await
        .expect("negotiated Control and Data hellos")
    }

    async fn shutdown(self) {
        self.stop.send_replace(true);
        timeout(WAIT, self.join).await.unwrap().unwrap().unwrap();
    }
}

async fn event(hub: &mut ProtocolHub) -> Observed {
    hub.events.recv().await.expect("protocol hub event stream")
}

async fn send(hub: &ProtocolHub, command: Command) {
    hub.send(ControlDown {
        msg: Some(control_down::Msg::Command(command)),
    })
    .await;
}

async fn outcome(hub: &mut ProtocolHub, command: &Command) -> NativeGoCommandOutcome {
    outcome_with_heartbeat(hub, command, &mut None).await
}

async fn outcome_with_heartbeat(
    hub: &mut ProtocolHub,
    command: &Command,
    heartbeat: &mut Option<u64>,
) -> NativeGoCommandOutcome {
    timeout(WAIT, async {
        loop {
            let Observed::Control(message) = event(hub).await else {
                continue;
            };
            match message.msg {
                Some(control_up::Msg::NativeGoCommandOutcome(outcome))
                    if outcome.command_id == command.command_id =>
                {
                    assert_eq!(outcome.dispatch_attempt, command.dispatch_attempt);
                    return outcome;
                }
                Some(control_up::Msg::Heartbeat(message)) => *heartbeat = Some(message.seq),
                _ => {}
            }
        }
    })
    .await
    .expect("correlated native admission outcome")
}

async fn wait_fact(hub: &mut ProtocolHub, matches: impl FnMut(Body) -> bool) {
    wait_fact_with_heartbeat(hub, &mut None, matches).await;
}

async fn wait_fact_with_heartbeat(
    hub: &mut ProtocolHub,
    heartbeat: &mut Option<u64>,
    mut matches: impl FnMut(Body) -> bool,
) {
    loop {
        let records = match event(hub).await {
            Observed::Control(message) => match message.msg {
                Some(control_up::Msg::CjRecords(batch)) => batch.records,
                Some(control_up::Msg::Heartbeat(message)) => {
                    *heartbeat = Some(message.seq);
                    continue;
                }
                _ => continue,
            },
            Observed::Data(message) => match message.msg {
                Some(data_up::Msg::SjRecords(batch)) => batch.records,
                _ => continue,
            },
            Observed::Hello(..) => continue,
        };
        let mut matched = false;
        for body in records
            .into_iter()
            .filter_map(|record| record.body.and_then(|body| body.body))
        {
            matched |= matches(body);
        }
        if matched {
            return;
        }
    }
}

async fn routing_fence(hub: &mut ProtocolHub, mut observe: impl FnMut(Body)) -> Option<u64> {
    let target_command_id = Uuid::now_v7().to_string();
    send(
        hub,
        Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: Uuid::now_v7().to_string(),
            execution_generation: 1,
            kind: Some(Kind::CancelInput(CancelInput {
                target_command_id: target_command_id.clone(),
                target_dispatch_attempt: 1,
            })),
        },
    )
    .await;
    let mut heartbeat = None;
    timeout(
        WAIT,
        wait_fact_with_heartbeat(hub, &mut heartbeat, |body| {
            if matches!(&body, Body::CancelWon(fact) if fact.command_id == target_command_id) {
                return true;
            }
            observe(body);
            false
        }),
    )
    .await
    .expect("ordinary command passed the same execution slot");
    heartbeat
}

async fn acknowledge_retry(hub: &mut ProtocolHub, heartbeat_at_fence: Option<u64>) {
    let seq = if let Some(seq) = heartbeat_at_fence {
        seq
    } else {
        timeout(WAIT, async {
            loop {
                if let Observed::Control(message) = event(hub).await
                    && let Some(control_up::Msg::Heartbeat(heartbeat)) = message.msg
                {
                    return heartbeat.seq;
                }
            }
        })
        .await
        .expect("live link sent a heartbeat")
    };
    hub.send(ControlDown {
        msg: Some(control_down::Msg::HeartbeatAck(HeartbeatAck { seq })),
    })
    .await;
}

async fn execution_registered(hub: &ProtocolHub, runtime: &Path, execution_id: &str) -> bool {
    timeout(WAIT, async {
        let socket = socket_path(Some(runtime), &hub.config.data_dir);
        let stream = UnixStream::connect(socket).await.unwrap();
        let (read, mut write) = stream.into_split();
        write
            .write_all(encode(ClientMessage::WorkerStatus).as_bytes())
            .await
            .unwrap();
        let line = BufReader::new(read)
            .lines()
            .next_line()
            .await
            .unwrap()
            .unwrap();
        let ServerMessage::WorkerStatus(status) = decode(&line).unwrap() else {
            panic!("expected worker status");
        };
        assert!(status.connected);
        status
            .executions
            .iter()
            .any(|execution| execution.id == execution_id)
    })
    .await
    .expect("local status after routing fence")
}

fn native_launches(log: &Path) -> Vec<Value> {
    observations(log)
        .into_iter()
        .filter(|row| row["op"] == "exec" && row["paths"]["HOME"] == "native-secondary")
        .collect()
}

async fn stop_execution(hub: &mut ProtocolHub, start: &Command, guard: &ProcessGuard) {
    let members = guard.members();
    let [(pid, _)] = members.as_slice() else {
        panic!("expected one synthetic supervisor: {members:?}");
    };
    let pid = Pid::from_raw(i32::try_from(*pid).unwrap()).unwrap();
    let pidfd = pidfd_open(pid, PidfdFlags::empty()).unwrap();
    // OwnedFd сохраняет тот же дескриптор до снятия регистрации.
    #[allow(deprecated)]
    let exit = AsyncFd::with_interest(pidfd, Interest::READABLE).unwrap();
    send(
        hub,
        Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: start.execution_id.clone(),
            execution_generation: start.execution_generation,
            kind: Some(Kind::StopExecution(StopExecution { force: true })),
        },
    )
    .await;
    timeout(
        WAIT,
        wait_fact(hub, |body| {
            matches!(body, Body::JournalClosed(closed) if closed.execution_id == start.execution_id)
        }),
    )
    .await
    .expect("ordinary Stop closed the synthetic execution journal");
    let _ready = timeout(WAIT, exit.readable()).await.unwrap().unwrap();
}

fn assert_pending_unowned(store: &WorkerStore, command: &Command) {
    let receipt = store.command_state(&command.command_id).unwrap().unwrap();
    assert_eq!(receipt.attempt, command.dispatch_attempt);
    assert!(!receipt.terminal && !receipt.transmitted);
    assert_eq!(
        store
            .inbox_command(&command.command_id, command.dispatch_attempt)
            .unwrap()
            .as_ref(),
        Some(command)
    );
    assert!(
        store
            .ownership()
            .get(command.execution_id.parse().unwrap())
            .is_none()
    );
}

async fn protocol_hub(bench: &Bench, local: &Local, capabilities: Vec<String>) -> ProtocolHub {
    let (mut hub, unused_store) = ProtocolHub::start(Behavior {
        generation: local.config.restore_generation,
        capabilities,
        heartbeat_ack: false,
        ..Default::default()
    })
    .await;
    drop(unused_store);
    hub.config.machine_id = local.config.machine_id;
    hub.config.data_dir = local.config.data_dir.clone();
    hub.config.go_profiles = local.config.go_profiles.clone();
    hub.config.pi = Some(bench.cfg.clone());
    hub.config.execution.allowed_workdir_roots = vec![bench.spec.workdir.clone()];
    hub.config.timers.heartbeat = WAIT * 10;
    hub.config.timers.heartbeat_ack = WAIT * 10;
    hub.config.timers.backoff_min = WAIT * 10;
    hub.config.timers.backoff_max = WAIT * 10;
    hub
}

fn start_command(bench: &Bench, local: &Local, execution_id: Uuid) -> Command {
    let start = Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 2,
        execution_id: execution_id.to_string(),
        execution_generation: 1,
        kind: Some(Kind::GoNativeStart(GoNativeStart {
            binding: Some(local.pins[TARGET].clone()),
            start: Some(StartExecution {
                conversation_id: Uuid::now_v7().to_string(),
                harness: "pi".into(),
                model: MODEL.into(),
                effort: bench.spec.effort.clone(),
                permission_mode: bench.spec.permission_mode.clone(),
                workdir: bench.spec.workdir.to_str().unwrap().into(),
                instructions: Some(Instructions {
                    mode: "clean".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        })),
    };
    assert!(valid_command(&start));
    start
}

async fn exercise(case: Case) {
    let (bench, local, log) = fixture();
    // Ввод не объявляется готовым: запуск Pi не должен от него зависеть.
    let mut hub = protocol_hub(
        &bench,
        &local,
        vec![
            CAP.into(),
            CAPABILITY_DATA_INCARNATION_V1.into(),
            "exec_v1".into(),
            "pilot_v1".into(),
        ],
    )
    .await;
    // Отделяем повтор при входе и явный дубликат от повтора по пульсу.
    if matches!(case, Case::Heartbeat | Case::SameLinkRetry) {
        hub.config.timers.heartbeat = std::time::Duration::from_millis(100);
    }
    let executable = PathBuf::from(env!("CARGO_BIN_EXE_canterlot-worker"));
    let guard = ProcessGuard::for_executable(bench._root.path(), &executable);
    hub.config.execution.supervisor_exe = Some(executable);
    let runtime = bench._root.path().join("rt");

    let execution_id = Uuid::now_v7();
    let start = start_command(&bench, &local, execution_id);

    let (checkpoint, reached) = tokio::sync::oneshot::channel();
    let mut worker = RunningWorker::start_at_checkpoint(
        &hub,
        &runtime,
        (case == Case::InterruptedSettlement).then_some(checkpoint),
    );
    let original = worker.live(&mut hub).await;
    let mut busy = (!matches!(case, Case::Authorized | Case::InterruptedSettlement)).then(|| {
        acquire_profile_lease(&hub.config.data_dir, &local.pins[TARGET].native_profile_id)
            .expect("fixture holds an exclusive profile lease before first dispatch")
    });
    send(&hub, start.clone()).await;

    let mut running_at_fence = false;
    let running = |body| match body {
        Body::ExecutionState(fact) if fact.execution_id == start.execution_id => {
            assert_ne!(fact.state, "failed", "{fact:?}");
            fact.state == "running"
        }
        Body::CommandRejected(fact) if fact.command_id == start.command_id => {
            panic!("unexpected native rejection: {fact:?}")
        }
        _ => false,
    };

    if case == Case::InterruptedSettlement {
        timeout(WAIT, reached)
            .await
            .unwrap()
            .expect("CLI identity was persisted");
        worker.shutdown().await;
        let identity = {
            let store = WorkerStore::open(&hub.config.data_dir).unwrap();
            let owner = store.ownership().get(execution_id).unwrap();
            assert_eq!(owner.phase, OwnershipPhase::Attached as i32);
            assert_eq!(
                store
                    .inbox_command(&start.command_id, start.dispatch_attempt)
                    .unwrap()
                    .as_ref(),
                Some(&start)
            );
            assert_ne!(owner.cli_pid, 0);
            assert_eq!(start_ticks(owner.cli_pid).unwrap(), owner.cli_start_ticks);
            (owner.cli_pid, owner.cli_start_ticks)
        };

        // Новый воркер только принимает свидетельство запуска и журнал от
        // прежнего сопровождения. Хаб не выдаёт Start повторно.
        worker = RunningWorker::start(&hub, &runtime);
        assert_ne!(worker.live(&mut hub).await, original);
        timeout(WAIT, wait_fact(&mut hub, running))
            .await
            .expect("running SJ after authenticated Attach");
        worker.shutdown().await;
        let settled = {
            let store = WorkerStore::open(&hub.config.data_dir).unwrap();
            let owner = store.ownership().get(execution_id).unwrap();
            assert_eq!((owner.cli_pid, owner.cli_start_ticks), identity);
            store
                .command_state(&start.command_id)
                .unwrap()
                .unwrap()
                .terminal
        };

        worker = RunningWorker::start(&hub, &runtime);
        worker.live(&mut hub).await;
        stop_execution(&mut hub, &start, &guard).await;
        worker.shutdown().await;
        assert!(guard.members().is_empty());
        let store = WorkerStore::open(&hub.config.data_dir).unwrap();
        assert_eq!(
            store.ownership().get(execution_id).unwrap().phase,
            OwnershipPhase::Released as i32
        );
        assert_eq!(native_launches(&log).len(), 1);
        assert_ne!(start_ticks(identity.0).ok(), Some(identity.1));
        local.assert_no_key_opens();
        assert!(
            settled,
            "reattached CliStarted did not settle the earlier Start"
        );
        return;
    }

    if case == Case::SameLinkRetry {
        let mut heartbeat_at_admission = None;
        let admitted = outcome_with_heartbeat(&mut hub, &start, &mut heartbeat_at_admission).await;
        assert_eq!(admitted.kind, Outcome::Admitted as i32);
        assert_eq!(admitted.connection_id, original);
        let heartbeat = routing_fence(&mut hub, |body| running_at_fence |= running(body)).await;
        drop(busy.take());
        acknowledge_retry(&mut hub, heartbeat.or(heartbeat_at_admission)).await;
    } else if busy.is_some() {
        let admitted = outcome(&mut hub, &start).await;
        assert_eq!(admitted.kind, Outcome::Admitted as i32, "{admitted:?}");
        assert_eq!(admitted.connection_id, original);
        let _ = routing_fence(&mut hub, |body| running_at_fence |= running(body)).await;
        hub.fail(tonic::Status::unavailable("synthetic disconnect"))
            .await;
        timeout(
            WAIT,
            worker
                .state
                .wait_for(|state| matches!(state, SessionState::Backoff { .. })),
        )
        .await
        .unwrap()
        .unwrap();
        worker.shutdown().await;
        {
            let store = WorkerStore::open(&hub.config.data_dir).unwrap();
            assert_pending_unowned(&store, &start);
        }
        assert!(native_launches(&log).is_empty());
        assert!(guard.members().is_empty());

        if case == Case::Withheld {
            drop(busy.take());
        }
        worker = RunningWorker::start(&hub, &runtime);
        let replacement = worker.live(&mut hub).await;
        assert_ne!(replacement, original);
        let heartbeat = routing_fence(&mut hub, |body| running_at_fence |= running(body)).await;
        if case == Case::Heartbeat {
            drop(busy.take());
            acknowledge_retry(&mut hub, heartbeat).await;
            let _ = routing_fence(&mut hub, |body| running_at_fence |= running(body)).await;
        }
        if case == Case::InvalidResend {
            drop(busy.take());
            let mut stale = start.clone();
            stale.dispatch_attempt -= 1;
            send(&hub, stale.clone()).await;
            assert_eq!(outcome(&mut hub, &stale).await.kind, Outcome::Stale as i32);
            let mut conflict = start.clone();
            let Some(Kind::GoNativeStart(operation)) = &mut conflict.kind else {
                unreachable!()
            };
            operation.start.as_mut().unwrap().conversation_id = Uuid::now_v7().to_string();
            send(&hub, conflict.clone()).await;
            assert_eq!(
                outcome(&mut hub, &conflict).await.kind,
                Outcome::Collision as i32
            );
            let _ = routing_fence(&mut hub, |body| running_at_fence |= running(body)).await;
        }
        if case == Case::IdenticalResend {
            drop(busy.take());
            send(&hub, start.clone()).await;
            let duplicate = outcome(&mut hub, &start).await;
            assert_eq!(duplicate.kind, Outcome::Duplicate as i32, "{duplicate:?}");
            assert_eq!(duplicate.connection_id, replacement);
            let _ = routing_fence(&mut hub, |body| running_at_fence |= running(body)).await;
        }
    }

    let expects_launch = matches!(
        case,
        Case::Authorized | Case::IdenticalResend | Case::SameLinkRetry
    );
    let registered = if expects_launch {
        false
    } else {
        // Барьер дождался решения маршрута, но не задачи актора. Снимок
        // показывает регистрацию актора даже до записи принадлежности.
        execution_registered(&hub, &runtime, &start.execution_id).await
    };
    let observed = running_at_fence
        || ((expects_launch || registered)
            && timeout(WAIT, wait_fact(&mut hub, running)).await.is_ok());
    if observed {
        stop_execution(&mut hub, &start, &guard).await;
        send(&hub, start.clone()).await;
        assert_eq!(
            outcome(&mut hub, &start).await.kind,
            Outcome::Duplicate as i32
        );
        let _ = routing_fence(&mut hub, |body| {
            assert!(!running(body), "terminal envelope launched again");
        })
        .await;
    }
    worker.shutdown().await;
    local.assert_no_key_opens();
    let launches = native_launches(&log);
    let store = WorkerStore::open(&hub.config.data_dir).unwrap();
    if observed {
        assert!(
            store
                .command_state(&start.command_id)
                .unwrap()
                .unwrap()
                .terminal
        );
        assert_eq!(
            store.ownership().get(execution_id).unwrap().phase,
            OwnershipPhase::Released as i32
        );
    }
    assert!(guard.members().is_empty());

    match case {
        Case::InterruptedSettlement => unreachable!(),
        Case::Authorized | Case::IdenticalResend | Case::SameLinkRetry => {
            assert!(observed, "explicit pending envelope must start Pi");
            assert_eq!(launches.len(), 1);
            assert_receiver(&launches[0]);
        }
        Case::Withheld | Case::InvalidResend | Case::Heartbeat => {
            assert!(
                !observed,
                "replacement link launched without an exact reissue ({case:?})"
            );
            assert_pending_unowned(&store, &start);
            assert!(launches.is_empty());
        }
    }
}

#[tokio::test]
async fn g2_371_explicit_authorization_starts_pi_and_stop_closes_it() {
    exercise(Case::Authorized).await;
}

#[tokio::test]
async fn g2_371_reconnect_without_reissue_must_not_launch_unissued_start() {
    exercise(Case::Withheld).await;
}

#[tokio::test]
async fn g2_396_identical_reissue_after_withholding_stays_duplicate_and_launches_once() {
    exercise(Case::IdenticalResend).await;
}

#[tokio::test]
async fn g2_396_stale_and_conflicting_reissues_leave_start_pending() {
    exercise(Case::InvalidResend).await;
}

#[tokio::test]
async fn g2_396_heartbeat_without_reissue_leaves_start_pending() {
    exercise(Case::Heartbeat).await;
}

#[tokio::test]
async fn g2_396_busy_start_retries_after_ack_on_issuing_link() {
    exercise(Case::SameLinkRetry).await;
}

#[tokio::test]
async fn g2_425_authenticated_reattach_settles_start_after_cli_identity_write() {
    exercise(Case::InterruptedSettlement).await;
}

#[tokio::test]
async fn g2_371_old_no_incarnation_fixture_rejects_start_without_launch_or_admission() {
    let (bench, local, log) = fixture();
    let mut hub = protocol_hub(
        &bench,
        &local,
        vec![CAP.into(), "exec_v1".into(), "pilot_v1".into()],
    )
    .await;
    let executable = PathBuf::from(env!("CARGO_BIN_EXE_canterlot-worker"));
    let guard = ProcessGuard::for_executable(bench._root.path(), &executable);
    hub.config.execution.supervisor_exe = Some(executable);
    let runtime = bench._root.path().join("rt");
    let execution_id = Uuid::now_v7();
    let start = start_command(&bench, &local, execution_id);

    let mut worker = RunningWorker::start(&hub, &runtime);
    worker.live_negotiated(&mut hub, None).await;
    send(&hub, start.clone()).await;
    let reason = timeout(WAIT, async {
        loop {
            match event(&mut hub).await {
                Observed::Control(message) => match message.msg {
                    Some(control_up::Msg::CjRecords(batch)) => {
                        for body in batch
                            .records
                            .into_iter()
                            .filter_map(|record| record.body.and_then(|body| body.body))
                        {
                            match body {
                                Body::CommandRejected(fact)
                                    if fact.command_id == start.command_id =>
                                {
                                    assert_eq!(fact.dispatch_attempt, start.dispatch_attempt);
                                    return fact.reason;
                                }
                                Body::CommandStored(fact)
                                    if fact.command_id == start.command_id =>
                                {
                                    panic!("old fixture admitted Start into inbox: {fact:?}");
                                }
                                Body::ExecutionState(fact)
                                    if fact.execution_id == start.execution_id =>
                                {
                                    panic!("old fixture changed execution state: {fact:?}");
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(control_up::Msg::NativeGoCommandOutcome(outcome))
                        if outcome.command_id == start.command_id =>
                    {
                        panic!("old fixture emitted a native admission outcome: {outcome:?}");
                    }
                    _ => {}
                },
                Observed::Data(message) => {
                    if let Some(data_up::Msg::SjRecords(batch)) = message.msg {
                        for body in batch
                            .records
                            .into_iter()
                            .filter_map(|record| record.body.and_then(|body| body.body))
                        {
                            if let Body::ExecutionState(fact) = body
                                && fact.execution_id == start.execution_id
                            {
                                panic!("old fixture ran execution state: {fact:?}");
                            }
                        }
                    }
                }
                Observed::Hello(..) => panic!("unexpected reconnect while waiting for rejection"),
            }
        }
    })
    .await
    .expect("old fixture must reject native Start");
    assert_eq!(reason, "capability_missing");

    let _ = routing_fence(&mut hub, |body| {
        assert!(
            !matches!(
                &body,
                Body::ExecutionState(fact)
                    if fact.execution_id == start.execution_id && fact.state == "running"
            ),
            "old fixture launched execution: {body:?}"
        );
    })
    .await;
    worker.shutdown().await;
    assert!(
        guard.members().is_empty(),
        "old fixture spawned a supervisor"
    );
    let rows = observations(&log);
    assert!(
        rows.iter().all(|row| row["op"] != "exec"),
        "old fixture launched a CLI process: {rows:?}"
    );
    local.assert_no_key_opens();
    let store = WorkerStore::open(&hub.config.data_dir).unwrap();
    assert!(
        store.ownership().get(execution_id).is_none(),
        "old fixture must not claim execution ownership"
    );
    assert!(
        store
            .inbox_command(&start.command_id, start.dispatch_attempt)
            .unwrap()
            .is_none(),
        "old fixture must not store Start in the inbox"
    );
    let receipt = store
        .command_state(&start.command_id)
        .unwrap()
        .expect("rejected command receipt");
    assert_eq!(receipt.attempt, start.dispatch_attempt);
    assert_eq!(receipt.class, ReceiptClass::Rejected);
    assert_eq!(receipt.inbox_seq, None);
    assert!(receipt.terminal && !receipt.transmitted);
}
