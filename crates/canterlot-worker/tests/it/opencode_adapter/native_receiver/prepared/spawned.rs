use std::collections::{BTreeMap, btree_map::Entry};

use canterlot_proto::{
    go_native_execution::{CAPABILITY_DATA_INCARNATION_V1, CAPABILITY_GO_NATIVE_EXECUTION_V1, valid_command},
    go_native_input_readiness::{CAPABILITY_GO_NATIVE_INPUT_READY_V1, valid_reply},
    release::ReleaseGates,
    worker::{
        ipc::OwnershipPhase,
        v1::{
            Command, ContentBlock, ControlDown, DeliverInput, GoNativeInput, GoNativeInputDelivery,
            GoNativeInputProbe, GoNativeInputReadinessReply, GoNativeInputReadinessStatus, GoNativeStart, Hello,
            Instructions, JournalRecords, NativeGoCommandOutcome, NativeGoCommandOutcomeKind, RecordBody, RunEnd,
            StartExecution, StopExecution, TextBlock, command::Kind, content_block, control_down,
            control_up, data_up, record_body::Body,
        },
    },
};
use canterlot_worker::{
    session::{SessionState, Worker},
    store::WorkerStore,
};
use rustix::process::{Pid, PidfdFlags, pidfd_open};
use tokio::{io::unix::AsyncFd, sync::watch, time::timeout};

use crate::{
    process_guard::ProcessGuard,
    support::{Behavior, Observed, ProtocolHub},
};

use super::*;

type Records = BTreeMap<(String, u64), Option<RecordBody>>;

#[derive(Default)]
struct Journals {
    cj: Records,
    sj: Records,
}

impl Journals {
    fn observe(&mut self, event: &Observed) {
        let (batch, journal): (&JournalRecords, &mut Records) = match event {
            Observed::Control(message) => match &message.msg {
                Some(control_up::Msg::CjRecords(batch)) => (batch, &mut self.cj),
                _ => return,
            },
            Observed::Data(message) => match &message.msg {
                Some(data_up::Msg::SjRecords(batch)) => (batch, &mut self.sj),
                _ => return,
            },
            _ => return,
        };
        for record in &batch.records {
            match journal.entry((batch.journal_id.clone(), record.seq)) {
                Entry::Vacant(slot) => {
                    slot.insert(record.body.clone());
                }
                Entry::Occupied(slot) => {
                    assert_eq!(slot.get(), &record.body, "journal replay at {:?}", slot.key());
                }
            }
        }
    }

    fn session_bodies(&self) -> impl Iterator<Item = &Body> {
        self.sj.values().filter_map(|record| record.as_ref()?.body.as_ref())
    }

    async fn until<T>(
        &mut self,
        hub: &mut ProtocolHub,
        label: &str,
        mut matched: impl FnMut(Observed, &Self) -> Option<T>,
    ) -> T {
        timeout(WAIT, async {
            loop {
                let event = hub.events.recv().await.expect("protocol hub closed");
                self.observe(&event);
                if let Some(value) = matched(event, self) {
                    return value;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("waiting for {label}; observed CJ {:?}, SJ {:?}", self.cj, self.sj))
    }

    async fn hello(&mut self, hub: &mut ProtocolHub) -> Hello {
        let hello = self
            .until(hub, "control Hello", |event, _| match event {
                Observed::Hello(hello, _) => Some(hello),
                _ => None,
            })
            .await;
        assert!(
            hello.optional_capabilities.iter().any(|value| value == CAPABILITY_GO_NATIVE_EXECUTION_V1)
        );
        hello
    }

    async fn outcome(
        &mut self,
        hub: &mut ProtocolHub,
        command: &Command,
        hello: &Hello,
        kind: NativeGoCommandOutcomeKind,
    ) {
        let outcome = self
            .until(hub, "native command outcome", |event, _| match event {
                Observed::Control(message) => match message.msg {
                    Some(control_up::Msg::NativeGoCommandOutcome(outcome))
                        if outcome.command_id == command.command_id => Some(outcome),
                    _ => None,
                },
                _ => None,
            })
            .await;
        assert_eq!(
            outcome,
            NativeGoCommandOutcome {
                command_id: command.command_id.clone(),
                dispatch_attempt: command.dispatch_attempt,
                restore_generation: hello.restore_generation.clone(),
                connection_id: hello.connection_id.clone(),
                kind: kind as i32,
                reason: if kind == NativeGoCommandOutcomeKind::Rejected {
                    "unsupported_command".into()
                } else {
                    String::new()
                },
            }
        );
    }

    async fn probe(
        &mut self,
        hub: &mut ProtocolHub,
        command: &Command,
        status: GoNativeInputReadinessStatus,
    ) -> GoNativeInputReadinessReply {
        let probe = GoNativeInputProbe {
            request_id: Uuid::now_v7().to_string(),
            command_id: command.command_id.clone(),
            dispatch_attempt: command.dispatch_attempt,
            execution_id: command.execution_id.clone(),
            execution_generation: command.execution_generation,
        };
        hub.send(ControlDown {
            msg: Some(control_down::Msg::GoNativeInputProbe(probe.clone())),
        }).await;
        let reply = self.until(hub, "native readiness reply", |event, _| {
            let Observed::Control(message) = event else { return None };
            match message.msg {
                Some(control_up::Msg::GoNativeInputReadinessReply(reply))
                    if reply.correlation.as_ref() == Some(&probe) => Some(reply),
                _ => None,
            }
        }).await;
        assert!(valid_reply(&reply));
        assert_eq!(reply.status, status as i32);
        reply
    }

    fn idle_phases(&self) -> usize {
        self.session_bodies().filter(|body| matches!(
            body, Body::PhaseChanged(fact) if fact.phase == "awaiting_input"
        )).count()
    }

    async fn wait_idle_after(&mut self, hub: &mut ProtocolHub, previous: usize) {
        if self.idle_phases() <= previous {
            self.until(hub, "adapter awaiting input", |_, journals| {
                (journals.idle_phases() > previous).then_some(())
            }).await;
        }
    }

    async fn sj<T>(
        &mut self,
        hub: &mut ProtocolHub,
        label: &str,
        mut matched: impl FnMut(&Body) -> Option<T>,
    ) -> T {
        if let Some(value) = self.session_bodies().find_map(&mut matched) {
            return value;
        }
        self.until(hub, label, |_, journals| journals.session_bodies().find_map(&mut matched))
            .await
    }
}

async fn send(hub: &ProtocolHub, command: &Command) {
    hub.send(ControlDown {
        msg: Some(control_down::Msg::Command(command.clone())),
    })
    .await;
}

async fn deliver(hub: &ProtocolHub, command: &Command, ready: &GoNativeInputReadinessReply) {
    hub.send(ControlDown {
        msg: Some(control_down::Msg::GoNativeInputDelivery(GoNativeInputDelivery {
            correlation: ready.correlation.clone(),
            offer_id: ready.offer_id.clone(),
            command: Some(command.clone()),
        })),
    }).await;
}

#[tokio::test]
async fn g2_360_spawned_native_opencode_replays_once_and_stops_after_login_drift() {
    // Синтетические ответы --version и /api/info совпадают с пином CLI.
    let (bench, local, log) = fixture_with_version("2.6.7");
    let pin = &local.pins[TARGET];
    let (mut hub, unused_store) = ProtocolHub::start(Behavior {
        generation: local.config.restore_generation,
        capabilities: vec![CAPABILITY_DATA_INCARNATION_V1.into(), CAPABILITY_GO_NATIVE_EXECUTION_V1.into(), CAPABILITY_GO_NATIVE_INPUT_READY_V1.into(), "exec_v1".into(), "pilot_v1".into()],
        ..Default::default()
    })
    .await;
    drop(unused_store);
    hub.config.machine_id = local.config.machine_id;
    hub.config.data_dir = local.config.data_dir.clone();
    hub.config.go_profiles = local.config.go_profiles.clone();
    hub.config.opencode = Some(OpenCodeConfig {
        executable: bench.fake.exe.clone(),
        owner_config: Some(bench.fake.dir.path().join("owner-config")),
        ..Default::default()
    });
    let root = bench.fake.dir.path();
    let guard = ProcessGuard::new(root);
    hub.config.execution.supervisor_exe = Some(PathBuf::from(env!("CARGO_BIN_EXE_canterlot-worker")));
    hub.config.execution.allowed_workdir_roots = vec![bench.spec.workdir.clone()];

    let store = WorkerStore::open(&hub.config.data_dir).unwrap();
    let worker = Worker::new(hub.config.clone(), store)
        .with_runtime_dir(root.join("rt"))
        .with_release_gates(ReleaseGates::tests_with_go_native_execution());
    let mut state = worker.state();
    let (shutdown, shutdown_rx) = watch::channel(false);
    let worker = tokio::spawn(worker.run(shutdown_rx));
    let mut journals = Journals::default();
    let first = journals.hello(&mut hub).await;
    timeout(WAIT, state.wait_for(|state| *state == SessionState::Live))
        .await.unwrap().unwrap();

    let id = Uuid::now_v7().to_string();
    let conversation = Uuid::now_v7().to_string();
    let command = |kind| Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: id.clone(),
        execution_generation: 1,
        kind: Some(kind),
    };
    let start = command(Kind::GoNativeStart(GoNativeStart {
        binding: Some(pin.clone()),
        start: Some(StartExecution {
            conversation_id: conversation.clone(),
            harness: "opencode".into(),
            model: MODEL.into(),
            permission_mode: bench.spec.permission_mode.clone(),
            workdir: bench.spec.workdir.to_str().unwrap().into(),
            instructions: Some(Instructions { mode: "clean".into(), ..Default::default() }),
            ..Default::default()
        }),
    }));
    let input = |text: &str| command(Kind::GoNativeInput(GoNativeInput {
        binding: Some(pin.clone()),
        input: Some(DeliverInput {
            input_id: Uuid::now_v7().to_string(),
            conversation_id: conversation.clone(),
            content: vec![ContentBlock {
                block: Some(content_block::Block::Text(TextBlock { text: text.into() })),
            }],
            ..Default::default()
        }),
    }));
    let prompt = "synthetic native OpenCode prompt";
    let good = input(prompt);
    let drifted = input("must stay out of the fake model");
    let stop = command(Kind::StopExecution(StopExecution { force: true }));
    assert!([&start, &good, &drifted].into_iter().all(valid_command));

    send(&hub, &start).await;
    journals.outcome(&mut hub, &start, &first, NativeGoCommandOutcomeKind::Admitted).await;
    let session = journals.sj(&mut hub, "running native OpenCode", |body| match body {
        Body::ExecutionState(fact) if fact.execution_id == id => {
            assert_ne!(fact.state, "failed", "{fact:?}");
            (fact.state == "running").then(|| fact.native_conversation_id.clone())
        }
        _ => None,
    }).await;
    assert_eq!(session, bench.fake.session());

    // У проб свой временный каталог. Только этот serve принадлежит исполнению.
    let exec_tmp_prefix = format!("data/executions/{id}/opencode-native-tmp-");
    let serving = || {
        observations(&log).into_iter().filter(|row| {
            row["op"] == "serve"
                && row["paths"]["TMPDIR"].as_str().is_some_and(|path| path.starts_with(&exec_tmp_prefix))
        }).collect::<Vec<_>>()
    };
    let launches = serving();
    assert_eq!(launches.len(), 1);
    assert_receiver(&launches[0]);
    let cli_pid = launches[0]["pid"].as_u64().unwrap() as u32;
    assert!(bench.fake.pids().contains(&cli_pid));
    let supervisors = guard.members();
    assert_eq!(supervisors.len(), 1);
    let supervisor_pid = Pid::from_raw(i32::try_from(supervisors[0].0).unwrap()).unwrap();
    // Дескриптор отличает завершение этого процесса от повторного использования PID.
    #[expect(deprecated)]
    let supervisor_exit = AsyncFd::new(pidfd_open(supervisor_pid, PidfdFlags::empty()).unwrap()).unwrap();

    send(&hub, &good).await;
    journals.outcome(&mut hub, &good, &first, NativeGoCommandOutcomeKind::Rejected).await;
    journals.wait_idle_after(&mut hub, 0).await;
    let initial_idle = journals.idle_phases();
    let good_ready = journals.probe(&mut hub, &good, GoNativeInputReadinessStatus::ProbeReady).await;
    deliver(&hub, &good, &good_ready).await;
    journals.sj(&mut hub, "accepted synthetic turn completed", |body| match body {
        Body::RunFinished(fact) if fact.input_command_id == good.command_id => {
            assert_eq!(fact.execution_id, id);
            assert_eq!(fact.end, RunEnd::Completed as i32);
            Some(())
        }
        Body::InputRejected(fact) if fact.command_id == good.command_id => {
            panic!("positive input rejected: {fact:?}")
        }
        _ => None,
    }).await;
    assert!(journals.session_bodies().any(|body| matches!(body, Body::InputAccepted(fact)
        if fact.command_id == good.command_id && fact.dispatch_attempt == good.dispatch_attempt)));
    local.assert_no_key_opens();

    hub.fail(tonic::Status::unavailable("synthetic reconnect")).await;
    let second = journals.hello(&mut hub).await;
    assert_ne!(second.connection_id, first.connection_id);
    timeout(WAIT, state.wait_for(|state| *state == SessionState::Live))
        .await.unwrap().unwrap();
    send(&hub, &start).await;
    journals.outcome(&mut hub, &start, &second, NativeGoCommandOutcomeKind::Duplicate).await;
    deliver(&hub, &good, &good_ready).await;
    journals.probe(&mut hub, &good, GoNativeInputReadinessStatus::ProbeStale).await;
    assert_eq!(guard.members(), supervisors);

    // Модель и ответ о подключении не меняются, но метка входа больше не совпадает.
    journals.wait_idle_after(&mut hub, initial_idle).await;
    let drift_ready = journals.probe(&mut hub, &drifted, GoNativeInputReadinessStatus::ProbeReady).await;
    fs::write(local.roots[TARGET].join(STAMP), "changed synthetic login").unwrap();
    deliver(&hub, &drifted, &drift_ready).await;
    journals.sj(&mut hub, "adapter rejected drift before prompt", |body| match body {
        Body::InputRejected(fact) if fact.command_id == drifted.command_id => {
            assert_eq!(fact.dispatch_attempt, drifted.dispatch_attempt);
            assert_eq!(fact.reason, "native_go_login_changed");
            Some(())
        }
        _ => None,
    }).await;

    send(&hub, &stop).await;
    journals.sj(&mut hub, "session journal closed after Stop", |body| match body {
        Body::JournalClosed(fact) if fact.execution_id == id => {
            assert_eq!(fact.generation, stop.execution_generation);
            assert_eq!(fact.reason, "force_stopped");
            Some(())
        }
        _ => None,
    }).await;
    assert!(journals.session_bodies().any(|body| matches!(body, Body::ExecutionState(fact)
        if fact.execution_id == id && fact.state == "stopped")));
    // Закрытие журнала предшествует подтверждению и выходу сопровождения.
    let _ready = timeout(WAIT, supervisor_exit.readable())
        .await
        .expect("supervisor exited after the hub acknowledged JournalClosed")
        .unwrap();
    shutdown.send_replace(true);
    timeout(WAIT, worker).await.unwrap().unwrap().unwrap();
    while let Ok(event) = hub.events.try_recv() {
        journals.observe(&event);
    }
    let accepted: Vec<_> = journals.session_bodies().filter_map(|body| match body {
        Body::InputAccepted(fact) => Some((fact.command_id.as_str(), fact.dispatch_attempt)),
        _ => None,
    }).collect();
    assert_eq!(accepted, [(good.command_id.as_str(), good.dispatch_attempt)]);
    assert_eq!(journals.session_bodies().filter(|body| matches!(body, Body::RunFinished(_))).count(), 1);
    assert!(bench.fake.pids().is_empty());
    assert!(guard.members().is_empty());
    assert_eq!(serving(), launches);
    local.assert_no_key_opens();

    let requests = bench.fake.requests();
    let creates: Vec<_> = requests.iter().filter(|row| row["method"] == "POST" && path_of(row) == "/api/session").collect();
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0]["body"]["model"], json!({
        "id": "deepseek-v4.1-flash", "providerID": "opencode-go"
    }));
    let prompts: Vec<_> = requests.iter().filter(|row| row["method"] == "POST" && path_of(row).ends_with("/prompt")).collect();
    assert_eq!(prompts.len(), 1);
    assert_eq!(path_of(prompts[0]), format!("/api/session/{session}/prompt"));
    assert_eq!(prompts[0]["authorized"], true);
    assert_eq!(prompts[0]["body"]["text"], prompt);
    let store = WorkerStore::open(&hub.config.data_dir).unwrap();
    assert_eq!(
        store.ownership().get(id.parse().unwrap()).unwrap().phase,
        OwnershipPhase::Released as i32
    );
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn authenticated_hub_renews_native_opencode_input_and_stops_after_reconnect() {
    let pool = canterlot_hub::testkit::db().await;
    authenticated_input(pool, true).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn authenticated_hub_without_negotiation_refuses_native_opencode_input_but_stops() {
    let pool = canterlot_hub::testkit::db().await;
    authenticated_input(pool, false).await;
}

#[cfg(feature = "fault-injection")]
async fn authenticated_input(pool: sqlx::PgPool, negotiated: bool) {
    let (bench, local, log) = fixture_with_version("2.6.7");
    let mut config = (*local.config).clone();
    config.opencode = Some(OpenCodeConfig {
        executable: bench.fake.exe.clone(),
        owner_config: Some(bench.fake.dir.path().join("owner-config")),
        ..Default::default()
    });
    let _other = canterlot_worker::machine::go_native::acquire_profile_lease(
        &config.data_dir,
        &local.pins[1 - TARGET].native_profile_id,
    )
    .unwrap();
    crate::native_input::exercise(
        pool,
        config,
        local.pins[TARGET].clone(),
        &bench.spec,
        negotiated,
        || {
            bench
                .fake
                .requests()
                .iter()
                .filter(|row| row["method"] == "POST" && path_of(row).ends_with("/prompt"))
                .map(|row| {
                    assert_eq!(row["authorized"], true);
                    assert_eq!(
                        path_of(row),
                        format!("/api/session/{}/prompt", bench.fake.session())
                    );
                    row["body"]["text"].as_str().unwrap().to_owned()
                })
                .collect()
        },
    )
    .await;
    let rows = observations(&log);
    let execution: Vec<_> = rows
        .iter()
        .filter(|row| {
            row["op"] == "serve"
                && row["paths"]["TMPDIR"]
                    .as_str()
                    .is_some_and(|path| path.starts_with("data/executions/"))
        })
        .collect();
    assert_eq!(execution.len(), 1);
    assert_receiver(execution[0]);
    assert!(bench.fake.pids().is_empty());
    local.assert_no_key_opens();
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn authenticated_hub_establishes_reserved_native_opencode_start_and_stops() {
    let pool = canterlot_hub::testkit::db().await;
    reserved_start(pool, crate::native_input::StartPath::Replay).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_609_opencode_start_keeps_original_control_and_data() {
    let pool = canterlot_hub::testkit::db().await;
    reserved_start(pool, crate::native_input::StartPath::Original).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_609_opencode_reconciliation_and_catalog_share_first_connection() {
    let pool = canterlot_hub::testkit::db().await;
    reserved_start(pool, crate::native_input::StartPath::Reconcile).await;
}

#[cfg(feature = "fault-injection")]
async fn reserved_start(pool: sqlx::PgPool, path: crate::native_input::StartPath) {
    let (bench, local, log) = fixture_with_version("2.6.7");
    let mut config = (*local.config).clone();
    config.opencode = Some(OpenCodeConfig {
        executable: bench.fake.exe.clone(),
        owner_config: Some(bench.fake.dir.path().join("owner-config")),
        ..Default::default()
    });
    let _other = canterlot_worker::machine::go_native::acquire_profile_lease(
        &config.data_dir,
        &local.pins[1 - TARGET].native_profile_id,
    )
    .unwrap();
    crate::native_input::establish_start(
        path,
        pool,
        config,
        local.pins[TARGET].clone(),
        &bench.spec,
        || {
            bench
                .fake
                .requests()
                .iter()
                .filter(|row| row["method"] == "POST" && path_of(row).ends_with("/prompt"))
                .map(|row| row["body"]["text"].as_str().unwrap().to_owned())
                .collect()
        },
        || {
            observations(&log)
                .iter()
                .filter(|row| {
                    row["op"] == "serve"
                        && row["paths"]["TMPDIR"]
                            .as_str()
                            .is_some_and(|path| path.starts_with("data/executions/"))
                })
                .count()
        },
    )
    .await;
    let rows = observations(&log);
    let execution: Vec<_> = rows
        .iter()
        .filter(|row| {
            row["op"] == "serve"
                && row["paths"]["TMPDIR"]
                    .as_str()
                    .is_some_and(|path| path.starts_with("data/executions/"))
        })
        .collect();
    assert_eq!(execution.len(), 1);
    assert_receiver(execution[0]);
    assert!(
        bench
            .fake
            .requests()
            .iter()
            .all(|row| row["method"] != "POST" || !path_of(row).ends_with("/prompt"))
    );
    assert!(bench.fake.pids().is_empty());
    local.assert_no_key_opens();
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn authenticated_hub_persisted_native_opencode_input_runs_and_settles() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::Settle).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_616_opencode_owner_start_and_paid_input_settle_on_first_connection() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::OriginalSettle).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_622_opencode_http_start_settles_first_paid_input() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::HttpSettle).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_631_opencode_http_start_settles_with_occupied_control_slot() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::HttpSettleWithControlBackpressure,
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_622_opencode_http_start_and_http_input_settle_once() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::HttpInput).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_661_opencode_owner_http_resume_paid_continues_exact_history() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::HttpResume {
            purge: false,
            free: false,
        },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_661_opencode_owner_http_resume_free_continues_exact_history() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::HttpResume {
            purge: false,
            free: true,
        },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_672_opencode_owner_http_resume_paid_after_event_purge() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::HttpResume {
            purge: true,
            free: false,
        },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_672_opencode_owner_http_resume_free_after_event_purge() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::HttpResume {
            purge: true,
            free: true,
        },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_652_opencode_owner_http_manual_compact_paid_settles_once() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::HttpCompact { free: false },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_652_opencode_owner_http_manual_compact_free_settles_once() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::HttpCompact { free: true },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
fn manual_compact_script() -> Script {
    let (script, session) = resumable(ready());
    let mut script = with_go_session_reply(script, PermissionMode::Bypass);
    // В потоке нет идентификатора команды. Итог читается по id из настоящего POST.
    let id = "msg_manual_compact";
    script.steps.push(Step::Expect {
        method: "POST".into(),
        path: format!("/api/session/{session}/compact"),
        reply: Reply {
            body: Some(json!({"data": {"id": id, "type": "compaction"}})),
            ..Default::default()
        },
        bind: [(id.into(), "/id".into())].into_iter().collect(),
    });
    script.steps.push(Step::Emit {
        events: ["session.compaction.started", "session.compaction.ended"]
            .map(|kind| json!({"type": kind, "data": {"sessionID": session, "reason": "manual"}}))
            .into(),
    });
    script.set_route(
        "GET",
        &format!("/api/session/{session}/message/{id}"),
        vec![Reply {
            body: Some(json!({"data": {
                "id": id, "type": "compaction", "reason": "manual", "status": "completed"
            }})),
            ..Default::default()
        }],
    );
    native_script_with_version(script, "2.6.7")
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_622_opencode_http_start_records_prevented_handoff() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::HttpPrevent).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_622_opencode_http_start_replacement_cannot_record_handoff() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::HttpLose).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_609_opencode_prevents_exact_handoff_before_intent() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::Prevent).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_609_opencode_lost_observation_cannot_renew_on_replacement() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::Lose).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn authenticated_hub_http_free_native_opencode_input_runs_without_paid_poll() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(pool, crate::native_input::InputPath::HttpFreeInput).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn explicit_schedule_opencode_reaches_one_process_prompt() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::Schedule { free: false },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_650_opencode_explicit_native_delegate_paid_delivers_once_and_respects_revoke() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::Delegate { free: false },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn g2_650_opencode_explicit_native_delegate_free_delivers_once_and_respects_revoke() {
    let pool = canterlot_hub::testkit::db().await;
    persisted_input(
        pool,
        crate::native_input::InputPath::Delegate { free: true },
    )
    .await;
}

#[cfg(feature = "fault-injection")]
fn persisted_input(
    pool: sqlx::PgPool,
    path: crate::native_input::InputPath,
) -> impl Future<Output = ()> {
    // В отладочной сборке лишний кадр опроса стенда переполняет стек
    // при проверке передачи команды.
    Box::pin(input_on_layout(pool, path, false))
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn worker_data_http_resume_and_follow_up() {
    if !worker_data::in_synthetic_home() { return; }
    let pool = canterlot_hub::testkit::db().await;
    input_on_layout(pool, crate::native_input::InputPath::HttpResume { purge: false, free: false }, true).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn worker_data_http_restart_with_live_supervisor() {
    if !worker_data::in_synthetic_home() { return; }
    let pool = canterlot_hub::testkit::db().await;
    input_on_layout(pool, crate::native_input::InputPath::HttpRecovery, true).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn worker_data_http_manual_compact() {
    if !worker_data::in_synthetic_home() { return; }
    let pool = canterlot_hub::testkit::db().await;
    input_on_layout(pool, crate::native_input::InputPath::HttpCompact { free: false }, true).await;
}

#[cfg(feature = "fault-injection")]
async fn input_on_layout(pool: sqlx::PgPool, path: crate::native_input::InputPath, worker_data: bool) {
    let (bench, local, log) = if worker_data {
        worker_data::worker_fixture_with_version("2.6.7", true)
    } else {
        fixture_with_version("2.6.7")
    };
    if matches!(path, crate::native_input::InputPath::HttpCompact { .. }) {
        bench.fake.rewrite(manual_compact_script());
    }
    let mut config = (*local.config).clone();
    config.opencode.get_or_insert_with(|| OpenCodeConfig {
        executable: bench.fake.exe.clone(),
        owner_config: Some(bench.fake.dir.path().join("owner-config")),
        ..Default::default()
    });
    let _other = canterlot_worker::machine::go_native::acquire_profile_lease(
        &config.data_dir,
        &local.pins[1 - TARGET].native_profile_id,
    )
    .unwrap();
    let compact = crate::native_input::exercise_native_input(
        path,
        pool,
        config,
        local.pins[TARGET].clone(),
        &bench.spec,
        || {
            bench
                .fake
                .requests()
                .iter()
                .filter(|row| row["method"] == "POST" && path_of(row).ends_with("/prompt"))
                .map(|row| row["body"]["text"].as_str().unwrap().to_owned())
                .collect()
        },
        (
            || {
                observations(&log)
                    .iter()
                    .filter(|row| {
                        row["op"] == "serve"
                            && row["paths"]["TMPDIR"]
                                .as_str()
                                .is_some_and(|path| path.starts_with("data/executions/"))
                    })
                    .count()
            },
            |id| {
                assert_eq!(id, bench.fake.session());
                bench
                    .fake
                    .rewrite(native_script_with_version(resume_script_for(id), "2.6.7"));
            },
        ),
    )
    .await;
    let rows = observations(&log);
    let execution: Vec<_> = rows
        .iter()
        .filter(|row| {
            row["op"] == "serve"
                && row["paths"]["TMPDIR"]
                    .as_str()
                    .is_some_and(|path| path.starts_with("data/executions/"))
        })
        .collect();
    let resumed = matches!(path, crate::native_input::InputPath::HttpResume { .. } | crate::native_input::InputPath::HttpRecovery);
    assert_eq!(execution.len(), if resumed { 2 } else { 1 });
    for child in &execution {
        if worker_data {
            assert_eq!(child["login"], "ready-main");
            assert_eq!(child["paths"]["XDG_DATA_HOME"], "custom-root/data");
            assert_eq!(child["api_key_present"], false);
            assert_eq!(child["managed_projection"], false);
        } else {
            assert_receiver(child);
        }
    }
    if resumed {
        assert_ne!(execution[0]["pid"], execution[1]["pid"]);
    }
    let requests = bench.fake.requests();
    if let Some(command) = compact {
        let sent: Vec<_> = requests
            .iter()
            .filter(|row| row["method"] == "POST" && path_of(row).ends_with("/compact"))
            .collect();
        assert_eq!(sent.len(), 1);
        let session = bench.fake.session();
        let id = format!("msg_{}", command.simple());
        assert_eq!(path_of(sent[0]), format!("/api/session/{session}/compact"));
        assert_eq!(sent[0]["authorized"], true);
        assert_eq!(sent[0]["body"], json!({"id": id, "delivery": "queue"}));
        let lookup = format!("/api/session/{session}/message/{id}");
        assert!(requests.iter().any(|row| row["method"] == "GET"
            && path_of(row) == lookup
            && row["authorized"] == true));
    }
    let creates: Vec<_> = requests
        .iter()
        .filter(|row| row["method"] == "POST" && path_of(row) == "/api/session")
        .collect();
    assert_eq!(creates.len(), 1);
    assert_eq!(
        creates[0]["body"]["model"],
        json!({"id": "deepseek-v4.1-flash", "providerID": "opencode-go"})
    );
    let prompts: Vec<_> = requests
        .iter()
        .filter(|row| row["method"] == "POST" && path_of(row).ends_with("/prompt"))
        .collect();
    if path.observes() {
        assert!(prompts.is_empty());
        assert!(bench.fake.pids().is_empty());
        local.assert_no_key_opens();
        return;
    }
    assert_eq!(prompts.len(), if resumed { 2 } else { 1 });
    assert_eq!(
        path_of(prompts[0]),
        format!("/api/session/{}/prompt", bench.fake.session())
    );
    assert_eq!(prompts[0]["authorized"], true);
    if resumed {
        assert_eq!(path_of(prompts[1]), path_of(prompts[0]));
        assert_eq!(prompts[1]["authorized"], true);
    }
    if matches!(path, crate::native_input::InputPath::Delegate { .. }) {
        let text = prompts[0]["body"]["text"].as_str().unwrap();
        assert_eq!(
            text.split_once("\n\n").unwrap().1,
            crate::native_input::NATIVE_INPUT_PROMPT
        );
    } else {
        assert_eq!(
            prompts[0]["body"]["text"],
            crate::native_input::NATIVE_INPUT_PROMPT
        );
    }
    assert!(bench.fake.pids().is_empty());
    local.assert_no_key_opens();
}
