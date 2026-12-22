//! Приём старых сообщений настоящим воркером. Подменены хаб, источник окон
//! и CLI, но не выбор адреса, кэш, протокол или обработка команд и журналов.
#![cfg(feature = "synthetic-adapter")]

#[path = "it/support/process_guard.rs"]
mod process_guard;
#[allow(dead_code)]
#[path = "it/support/mod.rs"]
mod support;

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use canterlot_proto::worker::v1::{
    control_down::Msg as Down, control_up::Msg as Up, record_body::Body, *,
};
use canterlot_worker::{
    config::OpenCodeConfig,
    machine::limits::LimitsSource,
    session::{ErrorKind, LimitsCache, SessionState, Worker, WorkerError},
};
use support::{Behavior, Observed, ProtocolHub};
use tokio::{sync::watch, task::JoinHandle, time::timeout};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(20);
const GO: &str = "opencode";

fn window(account: &str, used: u32) -> LimitObservation {
    LimitObservation {
        provider: GO.into(),
        account: account.into(),
        window: LimitWindow::Weekly as i32,
        used_permille: used,
        data_confidence: LimitDataConfidence::Exact as i32,
        observed_machine_ms: 1_800_000_000_000,
        resets_at_ms: 1_800_086_400_000,
    }
}

fn snapshot(account: &str, current: Vec<LimitObservation>, reserve: bool) -> Down {
    Down::LimitsSnapshot(LimitsSnapshot {
        provider: GO.into(),
        account: account.into(),
        current,
        weekly_reserve_active: reserve,
    })
}

fn poll(account: &str) -> Down {
    Down::PollLimits(PollLimits {
        provider: GO.into(),
        account: account.into(),
        owner_refresh: true,
    })
}

fn status(account: &str, suppressed: bool) -> Down {
    Down::GoLegacySuppression(GoLegacySuppression {
        account: account.into(),
        suppressed,
    })
}

#[derive(Default)]
struct Source(AtomicUsize);

#[async_trait::async_trait]
impl LimitsSource for Source {
    async fn poll(&self, provider: &str) -> Vec<LimitObservation> {
        assert_eq!(provider, GO);
        self.0.fetch_add(1, Ordering::SeqCst);
        vec![window("", 310)]
    }

    async fn poll_idle(&self, _: &str) -> Vec<LimitObservation> {
        vec![]
    }
}

struct Rig {
    hub: ProtocolHub,
    state: watch::Receiver<SessionState>,
    cache: LimitsCache,
    source: Arc<Source>,
    shutdown: watch::Sender<bool>,
    join: JoinHandle<Result<(), WorkerError>>,
    _guard: process_guard::ProcessGuard,
}

impl Rig {
    async fn start(account: &str) -> Self {
        let (mut hub, store) = ProtocolHub::start(Behavior {
            capabilities: [
                "exec_v1",
                "pilot_v1",
                "run_outcome_v1",
                "go_usage_poll_v1",
                "go_legacy_suppression_v1",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            ..Default::default()
        })
        .await;
        let data = hub.config.data_dir.clone();
        let guard = process_guard::ProcessGuard::new(&data);
        hub.config.execution.allowed_workdir_roots = vec![data.clone()];
        hub.config.execution.supervisor_exe = Some(env!("CARGO_BIN_EXE_canterlot-worker").into());
        hub.config.timers.handshake = Duration::from_secs(5);
        hub.config.timers.heartbeat_ack = Duration::from_secs(5);
        hub.config.timers.range_ack = Duration::from_secs(5);
        hub.config.opencode = Some(OpenCodeConfig {
            executable: "/bin/false".into(),
            owner_config: Some(data.join("synthetic-config")),
            data_root: Some(data.join("synthetic-data")),
            account: account.into(),
            ..Default::default()
        });
        let source = Arc::new(Source::default());
        let worker = Worker::new(hub.config.clone(), store)
            .with_runtime_dir(data.join("runtime"))
            .with_limits_source(source.clone());
        let state = worker.state();
        let cache = worker.limits_cache();
        let (shutdown, rx) = watch::channel(false);
        let join = tokio::spawn(worker.run(rx));
        Self {
            hub,
            state,
            cache,
            source,
            shutdown,
            join,
            _guard: guard,
        }
    }

    async fn send(&self, msg: Down) {
        self.hub.send(ControlDown { msg: Some(msg) }).await;
    }

    async fn control(&mut self, account: &str) -> String {
        timeout(WAIT, async {
            while *self.state.borrow_and_update() != SessionState::Live {
                self.state.changed().await.unwrap();
            }
            let mut connection = None;
            let mut announced = false;
            let mut reported = false;
            while connection.is_none() || !announced || !reported {
                match self.hub.events.recv().await.unwrap() {
                    Observed::Hello(h, _) if h.stream_kind == StreamKind::Control as i32 => {
                        assert!(connection.replace(h.connection_id).is_none());
                    }
                    Observed::Control(m) => match m.msg {
                        Some(Up::GoLegacyAccount(a)) => {
                            assert_eq!(a.account, account);
                            announced = true;
                        }
                        Some(Up::MachineReport(_)) => reported = true,
                        _ => {}
                    },
                    _ => {}
                }
            }
            let before = self.source.0.load(Ordering::SeqCst);
            self.send(status(account, false)).await;
            self.send(snapshot(account, vec![window(account, 960)], true))
                .await;
            self.send(poll(account)).await;
            loop {
                if let Observed::Control(m) = self.live_event().await
                    && let Some(Up::LimitsReport(report)) = m.msg
                {
                    assert_eq!(report.observations, [window(account, 310)]);
                    break;
                }
            }
            assert_eq!(self.source.0.load(Ordering::SeqCst), before + 1);
            let cached = self.cache.get(GO).expect("healthy legacy cache");
            assert_eq!(cached.observations, [window(account, 960)]);
            assert!(cached.weekly_reserve_active);
            let connection = connection.unwrap();
            eprintln!("worker connection={connection} legacy={account} report+poll+cache OK");
            connection
        })
        .await
        .expect("healthy control required before injection")
    }

    async fn live_event(&mut self) -> Observed {
        loop {
            tokio::select! {
                biased;
                changed = self.state.changed() => {
                    changed.unwrap();
                    assert_eq!(*self.state.borrow_and_update(),SessionState::Live,"ordinary command lost its connection");
                }
                event = self.hub.events.recv() => {
                    let event = event.expect("control stream ended");
                    if let Observed::Hello(h,_) = &event {
                        assert_ne!(h.stream_kind,StreamKind::Control as i32,"unplanned replacement {}",h.connection_id);
                    }
                    return event;
                }
            }
        }
    }

    async fn ordinary_turn(&mut self) {
        timeout(WAIT, async {
            let execution = Uuid::now_v7().to_string();
            let conversation = Uuid::now_v7().to_string();
            let command = |kind| Command {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 1,
                execution_id: execution.clone(),
                execution_generation: 1,
                kind: Some(kind),
            };
            let start = command(command::Kind::StartExecution(StartExecution {
                conversation_id: conversation.clone(),
                harness: "synthetic".into(),
                workdir: self.hub.config.data_dir.to_string_lossy().into_owned(),
                instructions: Some(Instructions {
                    mode: "clean".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }));
            let input = command(command::Kind::DeliverInput(DeliverInput {
                input_id: Uuid::now_v7().to_string(),
                conversation_id: conversation,
                content: vec![ContentBlock {
                    block: Some(content_block::Block::Text(TextBlock {
                        text: "answer".into(),
                    })),
                }],
                ..Default::default()
            }));
            let stop = command(command::Kind::StopExecution(StopExecution::default()));
            let ids = [
                start.command_id.clone(),
                input.command_id.clone(),
                stop.command_id.clone(),
            ];
            self.send(Down::Command(start)).await;
            let mut input = Some(input);
            let mut stop = Some(stop);
            let mut stored = [false; 3];
            let (mut accepted, mut finished, mut stopped, mut closed) = (0, 0, 0, 0);
            let mut beats = 0;
            while !stored.iter().all(|s| *s) || closed == 0 || beats == 0 {
                let batch = match self.live_event().await {
                    Observed::Control(m) => match m.msg {
                        Some(Up::CjRecords(batch)) => batch,
                        Some(Up::Heartbeat(_)) => {
                            beats += 1;
                            continue;
                        }
                        _ => continue,
                    },
                    Observed::Data(m) => match m.msg {
                        Some(data_up::Msg::SjRecords(batch)) => batch,
                        _ => continue,
                    },
                    _ => continue,
                };
                for record in batch.records {
                    match record.body.unwrap().body.unwrap() {
                        Body::CommandStored(f) => {
                            if let Some(i) = ids.iter().position(|id| *id == f.command_id) {
                                stored[i] = true;
                            }
                        }
                        Body::ExecutionState(f) if f.execution_id == execution => {
                            if f.state == "running"
                                && let Some(cmd) = input.take()
                            {
                                self.send(Down::Command(cmd)).await;
                            }
                            if f.state == "stopped" {
                                stopped += 1;
                            }
                        }
                        Body::InputAccepted(f) if f.command_id == ids[1] => accepted += 1,
                        Body::RunFinished(f) if f.input_command_id == ids[1] => {
                            assert_eq!(f.execution_id, execution);
                            assert_eq!(f.end, RunEnd::Completed as i32);
                            finished += 1;
                            if let Some(cmd) = stop.take() {
                                self.send(Down::Command(cmd)).await;
                            }
                        }
                        Body::JournalClosed(f) if f.execution_id == execution => closed += 1,
                        _ => {}
                    }
                }
            }
            assert_eq!((accepted, finished, stopped, closed), (1, 1, 1, 1));
            eprintln!(
                "execution={execution} CJ stored={ids:?} SJ accepted+finished+stopped+closed once"
            );
        })
        .await
        .expect("ordinary input and stop must finish on the same connection");
    }

    async fn finish(self) {
        self.shutdown.send(true).unwrap();
        timeout(WAIT, self.join).await.unwrap().unwrap().unwrap();
    }
}

async fn unrelated(account: &str, msg: Down) {
    let mut rig = Rig::start(account).await;
    rig.control(account).await;
    let before = rig.cache.get(GO).unwrap();
    rig.send(msg).await;
    rig.ordinary_turn().await;
    let after = rig.cache.get(GO).expect("owner entry retained");
    assert_eq!(before.observations, after.observations);
    assert_eq!(before.weekly_reserve_active, after.weekly_reserve_active);
    assert_eq!(before.received_at, after.received_at);
    assert_eq!(rig.source.0.load(Ordering::SeqCst), 1);
    rig.finish().await;
}

#[tokio::test]
async fn foreign_publication_does_not_break_input_or_stop() {
    unrelated("owner", snapshot("beta", vec![window("beta", 210)], false)).await;
}

#[tokio::test]
async fn foreign_empty_snapshot_does_not_clear_the_cache_or_disconnect() {
    unrelated("owner", snapshot("beta", vec![], false)).await;
}

#[tokio::test]
async fn inner_account_mismatch_cannot_replace_the_owner_snapshot() {
    unrelated("owner", snapshot("owner", vec![window("beta", 210)], false)).await;
}

#[tokio::test]
async fn empty_address_is_not_a_wildcard_for_a_different_login() {
    unrelated("delta", snapshot("", vec![], false)).await;
}

#[tokio::test]
async fn foreign_poll_does_not_reach_the_source_or_disconnect() {
    unrelated("owner", poll("beta")).await;
}

#[tokio::test]
async fn suppression_invalidates_cache_and_late_false_cannot_reopen_it() {
    let mut rig = Rig::start("owner").await;
    rig.control("owner").await;
    rig.send(status("owner", true)).await;
    rig.send(status("owner", false)).await;
    rig.send(snapshot("owner", vec![window("owner", 320)], false))
        .await;
    rig.send(poll("owner")).await;
    rig.ordinary_turn().await;
    assert_eq!(rig.source.0.load(Ordering::SeqCst), 1);
    assert!(
        rig.cache.get(GO).is_none(),
        "suppressed account still cached"
    );
    rig.finish().await;
}

#[tokio::test]
async fn foreign_journal_ack_remains_protocol_error_and_reconnect_restores_commands() {
    let mut rig = Rig::start("owner").await;
    let first = rig.control("owner").await;
    rig.ordinary_turn().await;
    rig.send(Down::CjAck(JournalRangeAck {
        journal_id: Uuid::now_v7().to_string(),
        up_to_seq: 1,
    }))
    .await;
    timeout(WAIT, async {
        loop {
            rig.state.changed().await.unwrap();
            if let SessionState::Backoff { last_error } = *rig.state.borrow_and_update() {
                assert_eq!(last_error, ErrorKind::Protocol);
                break;
            }
        }
    })
    .await
    .expect("foreign CJ ack must fail the protocol");
    let next = rig.control("owner").await;
    assert_ne!(first, next);
    rig.ordinary_turn().await;
    rig.finish().await;
}
