use super::*;
use crate::{
    config::NativeGoProfileConfig, go_profiles::GoProfiles, machine::go_native::reconcile_profiles,
    supervisor::NativeGoSpec,
};
use canterlot_proto::go_native_execution as native;
use canterlot_proto::worker::{
    ipc::{self, control_to_supervisor::Msg as Down},
    v1::{
        CancelInput, CompactSession, ContentBlock, DeliverInput, GoNativeCompact, GoNativeInput,
        GoNativeInputProbe, GoNativeInputReadinessReply, GoNativeInputReadinessStatus as Status,
        GoNativeStart, GoPricing, SettingsOverride, StartExecution, TextBlock, command::Kind,
    },
};
use std::os::unix::fs::DirBuilderExt;

struct Fixture {
    _dir: tempfile::TempDir,
    supervisor: Supervisor,
    effects: Arc<std::sync::Mutex<StubState>>,
    binding: GoNativeExecutionBinding,
    key_watch: rustix::fd::OwnedFd,
    replies: mpsc::Receiver<SupervisorToControl>,
    conn_id: u64,
}

impl Fixture {
    fn new() -> Self {
        Self::for_harness("pi")
    }

    fn for_harness(harness: &str) -> Self {
        use rustix::fs::inotify::{self, CreateFlags, WatchFlags};

        let (dir, mut supervisor, effects) = test_supervisor();
        let data = dir.path().join("data");
        let home = dir.path().join("prepared-home");
        for path in [&data, &home] {
            std::fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        let exec = data
            .join("executions")
            .join(supervisor.spec.execution_id.to_string());
        std::fs::create_dir_all(&exec).unwrap();
        let profiles = GoProfiles::new(&data);
        let source = profiles
            .create(
                "usage-test",
                &[harness.into()],
                true,
                true,
                b"synthetic-poll-secret",
            )
            .unwrap();
        let lease = profiles.acquire(&source.account).unwrap();
        let key_watch = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
        inotify::add_watch(&key_watch, lease.key_file(), WatchFlags::OPEN).unwrap();
        drop(std::fs::File::open(lease.key_file()).unwrap());
        drop(lease);
        assert!(key_open_count(&key_watch) > 0);
        supervisor.spec.native_go = Some(NativeGoSpec {
            machine_id: Uuid::now_v7(),
            restore_generation: Uuid::now_v7(),
            go_profiles: BTreeMap::from([(
                "prepared-test".into(),
                NativeGoProfileConfig {
                    pi_home: (harness == "pi").then(|| home.clone()),
                    opencode_worker_data: false,
                    opencode_home: (harness == "opencode").then_some(home),
                    revision: Uuid::now_v7().to_string(),
                    usage_source: source.account.clone(),
                },
            )]),
        });
        supervisor.exec_dir = exec;
        supervisor.release = ReleaseGates::tests_with_go_native_execution();
        let config = supervisor.native_config().unwrap();
        let secret_base = supervisor.exec_dir.join("unused-secrets");
        assert_eq!(config.secrets.base_dir.as_ref(), Some(&secret_base));
        assert!(!secret_base.exists());
        let identities = reconcile_profiles(&config);
        let profile = &identities[0];
        assert!(profile.usable);
        let binding = GoNativeExecutionBinding {
            profile_name: profile.profile_name.clone(),
            harness: profile.harness.clone(),
            native_profile_id: profile.native_profile_id.clone(),
            native_revision: profile.revision.clone(),
            usage_source: source.account,
            source_profile_id: source.profile_id,
            source_binding_revision: source.binding_revision,
            account_revision: 1,
            pair_generation: 1,
            approval_request_id: Uuid::now_v7().to_string(),
            restore_generation: config.restore_generation.to_string(),
            target_machine_id: config.machine_id.to_string(),
            model: "opencode-go/fixture-old".into(),
            pricing: GoPricing::Paid as i32,
        };
        let (tx, replies) = mpsc::channel(32);
        supervisor.conns.insert(0, Conn { tx, attached: true });
        supervisor.attached = Some(0);
        Self {
            _dir: dir,
            supervisor,
            effects,
            binding,
            key_watch,
            replies,
            conn_id: 0,
        }
    }

    fn set_running(&mut self) {
        self.supervisor.native_go.selected = true;
        self.supervisor.native_go.config = self.supervisor.native_config();
        self.supervisor.native_go.effective = Some(self.binding.clone());
        self.supervisor.start_attempted = true;
    }

    fn command(&self, kind: Kind) -> Command {
        Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: self.supervisor.spec.execution_id.to_string(),
            execution_generation: self.supervisor.spec.generation,
            kind: Some(kind),
        }
    }

    fn start_frame(&self) -> ipc::GoNativeStart {
        use canterlot_proto::worker::v1::Instructions;

        let start = StartExecution {
            conversation_id: self.supervisor.spec.conversation_id.to_string(),
            harness: self.binding.harness.clone(),
            model: self.binding.model.clone(),
            workdir: self._dir.path().to_str().unwrap().into(),
            capabilities: vec!["compact_v1".into(), "send_now_v1".into()],
            instructions: Some(Instructions {
                mode: "clean".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        ipc::GoNativeStart {
            binding: Some(self.binding.clone()),
            start: Some(ipc::StartCli {
                profile: start.harness.clone(),
                model: start.model.clone(),
                workdir: start.workdir.clone(),
                instructions: start.instructions.clone(),
                compact_v1: true,
                send_now_v1: true,
                ..Default::default()
            }),
            command: Some(self.command(Kind::GoNativeStart(GoNativeStart {
                binding: Some(self.binding.clone()),
                start: Some(start),
            }))),
        }
    }

    fn load_serialized_spec(&mut self) {
        use crate::exec::{SupervisorSpecParams, supervisor_spec_toml_with_native_go};
        use std::os::unix::fs::PermissionsExt;

        let spec = &self.supervisor.spec;
        let native = spec.native_go.as_ref().unwrap();
        let data_dir = self._dir.path().join("data");
        let text = supervisor_spec_toml_with_native_go(
            &SupervisorSpecParams {
                execution_id: spec.execution_id,
                generation: spec.generation,
                conversation_id: spec.conversation_id,
                agent_nice: 0,
                timers: &spec.timers,
                data_dir: &data_dir,
                runtime_dir: None,
                claude_code: None,
                codex: None,
                pi: Some(Default::default()),
                opencode: Some(Default::default()),
                delegate_mcp_servers: &[],
                usage_only_go_sources: &BTreeSet::new(),
            },
            native,
        )
        .unwrap();
        let exec_dir = &self.supervisor.exec_dir;
        std::fs::write(exec_dir.join("spec.toml"), &text).unwrap();
        let secret = exec_dir.join("secret");
        std::fs::write(&secret, b"synthetic-ipc-secret").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let (parsed, secret) = crate::supervisor::load(exec_dir).unwrap();
        let persisted: crate::supervisor::PersistedSpec = toml::from_str(&text).unwrap();
        assert_eq!(persisted.execution_id, parsed.execution_id);
        assert!(parsed.native_go.is_some());
        self.supervisor.spec = parsed;
        self.supervisor.secret = secret;
        self.supervisor.lifecycle = Lifecycle::Starting;
    }

    fn input(&self, binding: &GoNativeExecutionBinding, switch: bool) -> ipc::GoNativeDeliver {
        ipc::GoNativeDeliver {
            binding: Some(binding.clone()),
            deliver: Some(ipc::Deliver {
                command: Some(self.command(Kind::GoNativeInput(GoNativeInput {
                    binding: Some(binding.clone()),
                    input: Some(DeliverInput {
                        conversation_id: self.supervisor.spec.conversation_id.to_string(),
                        input_id: Uuid::now_v7().to_string(),
                        content: vec![ContentBlock {
                            block: Some(content_block::Block::Text(TextBlock {
                                text: "fixture".into(),
                            })),
                        }],
                        settings: switch.then(|| SettingsOverride {
                            model: binding.model.clone(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                }))),
                files: vec![],
            }),
        }
    }

    fn compact(&self, binding: &GoNativeExecutionBinding) -> ipc::GoNativeCompact {
        let command = self.command(Kind::GoNativeCompact(GoNativeCompact {
            binding: Some(binding.clone()),
            compact: Some(CompactSession {}),
        }));
        ipc::GoNativeCompact {
            binding: Some(binding.clone()),
            compact: Some(ipc::CompactRequest {
                command_id: command.command_id.clone(),
                dispatch_attempt: command.dispatch_attempt,
            }),
            command: Some(command),
        }
    }

    async fn send(&mut self, msg: Down) {
        self.supervisor
            .on_control(Control::Message(
                self.conn_id,
                ControlToSupervisor { msg: Some(msg) },
            ))
            .await
            .unwrap();
    }

    async fn reconnect(&mut self) {
        self.supervisor
            .on_control(Control::Closed(self.conn_id))
            .await
            .unwrap();
        self.attach_next().await;
    }

    async fn attach_next(&mut self) -> Attached {
        self.conn_id += 1;
        let (tx, rx) = mpsc::channel(32);
        self.replies = rx;
        self.supervisor.conns.insert(
            self.conn_id,
            Conn {
                tx,
                attached: false,
            },
        );
        self.send(Down::Attach(ipc::Attach {
            go_native_input_reconcile_v1: None,
            protocol_version: IPC_PROTOCOL_VERSION,
            secret: self.supervisor.secret.clone(),
            execution_id: self.supervisor.spec.execution_id.to_string(),
            generation: self.supervisor.spec.generation,
        }))
        .await;
        let Some(up::Msg::Attached(attached)) = self.replies.try_recv().unwrap().msg else {
            panic!("expected successful attachment");
        };
        attached
    }

    fn ack(&mut self) -> String {
        match self.replies.try_recv().unwrap().msg {
            Some(up::Msg::DeliverAck(ack)) => ack.result,
            other => panic!("expected deliver acknowledgment, got {other:?}"),
        }
    }
}

fn key_open_count(watch: &rustix::fd::OwnedFd) -> usize {
    use rustix::fs::inotify::{ReadFlags, Reader};
    use std::mem::MaybeUninit;
    let mut buffer = [MaybeUninit::<u8>::uninit(); 512];
    let mut reader = Reader::new(watch, &mut buffer);
    let mut count = 0;
    loop {
        match reader.next() {
            Ok(event) if event.events().contains(ReadFlags::OPEN) => count += 1,
            Ok(_) => {}
            Err(rustix::io::Errno::AGAIN) => return count,
            Err(error) => panic!("inotify failed: {error}"),
        }
    }
}

#[tokio::test]
async fn g2_330_native_switch_late_acceptance_and_reconnect() {
    let mut f = readiness_fixture().await;
    let mut switched = f.binding.clone();
    switched.model = "opencode-go/fixture-new".into();
    switched.pricing = GoPricing::Free as i32;
    let mut input = wrap_frame(&f, f.input(&switched, true));
    let correlation = input.correlation.clone().unwrap();
    let id = Uuid::parse_str(&correlation.command_id).unwrap();
    let mut next = wrap_frame(&f, f.input(&switched, false));
    let mut conflict = input.clone();
    conflict
        .delivery
        .as_mut()
        .unwrap()
        .deliver
        .as_mut()
        .unwrap()
        .command
        .as_mut()
        .unwrap()
        .dispatch_attempt += 1;
    conflict.correlation.as_mut().unwrap().dispatch_attempt += 1;

    f.effects.lock().unwrap().transmit_undetermined = true;
    attach_offer(&mut f, &mut input).await;
    f.send(Down::GoNativeInputDelivery(input.clone())).await;
    prepare_input(&mut f).await.unwrap();
    assert_eq!(f.ack(), "accepted_for_gate");
    assert_eq!(f.effects.lock().unwrap().transmit_calls, [id]);
    assert_eq!(f.supervisor.native_go.effective.as_ref(), Some(&f.binding));

    f.reconnect().await;
    assert!(matches!(
        f.replies.try_recv().unwrap().msg,
        Some(up::Msg::CliStarted(_))
    ));
    f.send(Down::GoNativeInputDelivery(conflict)).await;
    assert_eq!(f.ack(), "invalid");
    f.send(Down::GoNativeInputDelivery(input)).await;
    assert_eq!(f.ack(), "duplicate");
    f.send(Down::GoNativeInputDelivery(next.clone())).await;
    assert_eq!(delivery_status(&mut f, &next), Status::DeliveryStale as i32);
    f.supervisor
        .on_adapter_event(run_finished(id, crate::adapter::RunEnd::Completed))
        .await
        .unwrap();
    f.supervisor.ready = true;
    let probe = next.correlation.clone().unwrap();
    assert_eq!(
        probe_reply(&mut f, probe).await.status,
        Status::ProbeBusy as i32
    );
    f.supervisor.try_transmit().await.unwrap();
    assert_eq!(f.effects.lock().unwrap().transmit_calls, [id]);

    f.supervisor
        .on_adapter_event(AdapterEvent::InputAccepted { command_id: id })
        .await
        .unwrap();
    assert_eq!(f.supervisor.native_go.effective.as_ref(), Some(&switched));
    assert!(
        shipped_bodies(&mut f.supervisor)
            .iter()
            .any(|body| matches!(
                body, Body::InputAccepted(fact) if fact.command_id == id.to_string()
            ))
    );
    f.supervisor.sj.disable_ship();
    f.effects.lock().unwrap().transmit_undetermined = false;
    f.supervisor.try_transmit().await.unwrap();
    assert_eq!(f.effects.lock().unwrap().transmit_calls, [id]);
    attach_offer(&mut f, &mut next).await;
    f.send(Down::GoNativeInputDelivery(next)).await;
    prepare_input(&mut f).await.unwrap();
    assert_eq!(f.ack(), "accepted_for_gate");
    assert_eq!(f.effects.lock().unwrap().transmit_calls.len(), 2);
    assert_eq!(key_open_count(&f.key_watch), 0);
}

#[tokio::test]
async fn g2_330_native_compaction_records_terminal_once_across_reconnect() {
    let mut f = Fixture::new();
    f.set_running();
    let native_compact = f.compact(&f.binding);
    let request = native_compact.compact.as_ref().unwrap().clone();
    let mut conflicting = native_compact.clone();
    conflicting.command.as_mut().unwrap().dispatch_attempt = 2;
    conflicting.compact.as_mut().unwrap().dispatch_attempt = 2;

    f.send(Down::Compact(request.clone())).await;
    assert_eq!(f.effects.lock().unwrap().compact_calls, 0);
    f.send(Down::GoNativeCompact(native_compact.clone())).await;
    f.reconnect().await;
    f.send(Down::GoNativeCompact(conflicting)).await;
    f.send(Down::GoNativeCompact(native_compact)).await;
    assert_eq!(f.effects.lock().unwrap().compact_calls, 1);
    f.supervisor
        .begin_stop(StopCause::User { force: false }, false)
        .unwrap();
    f.supervisor.finish_stop().unwrap();
    let states: Vec<_> = shipped_bodies(&mut f.supervisor)
        .into_iter()
        .filter_map(|body| match body {
            Body::CompactionStatus(fact) if fact.command_id == request.command_id => {
                Some(fact.state)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        states,
        [
            CompactionState::SentToAgent as i32,
            CompactionState::Superseded as i32
        ]
    );
    assert_eq!(key_open_count(&f.key_watch), 0);
}

async fn readiness_fixture() -> Fixture {
    start_readiness_fixture(Fixture::new()).await
}

async fn start_readiness_fixture(mut f: Fixture) -> Fixture {
    f.load_serialized_spec();
    f.supervisor.native_test_adapter = Some((
        f.supervisor.adapter.take().unwrap(),
        crate::adapter::Support::Unsupported,
    ));
    f.reconnect().await;
    f.send(Down::GoNativeStart(f.start_frame())).await;
    assert!(matches!(
        f.replies.try_recv().unwrap().msg,
        Some(up::Msg::CliStarted(_))
    ));
    // Заглушка не создаёт процесс. Для проверки пары pid/start_ticks берём
    // процесс этого теста, не помещая его в группу исполнения.
    let started = f.supervisor.started.as_mut().unwrap();
    started.pid = std::process::id();
    started.start_ticks = crate::containment::start_ticks(started.pid).unwrap();
    f
}

fn input_probe(f: &Fixture) -> GoNativeInputProbe {
    GoNativeInputProbe {
        request_id: Uuid::now_v7().to_string(),
        command_id: Uuid::now_v7().to_string(),
        execution_id: f.supervisor.spec.execution_id.to_string(),
        execution_generation: f.supervisor.spec.generation,
        dispatch_attempt: 1,
    }
}

async fn probe_reply(f: &mut Fixture, probe: GoNativeInputProbe) -> GoNativeInputReadinessReply {
    use canterlot_proto::go_native_input_readiness as readiness;

    assert!(readiness::valid_probe(&probe));
    let before = f.supervisor.sj.next_seq();
    let received = f.supervisor.received_table();
    let (adapter_calls, transmissions) = {
        let state = f.effects.lock().unwrap();
        (state.calls.clone(), state.transmit_calls.clone())
    };
    let id = Uuid::parse_str(&probe.command_id).unwrap();
    let known = f.supervisor.native_go.has_frame(id);
    f.send(Down::GoNativeInputProbe(probe.clone())).await;
    f.supervisor.try_transmit().await.unwrap();
    assert_eq!(f.supervisor.sj.next_seq(), before);
    assert_eq!(f.supervisor.received_table(), received);
    let state = f.effects.lock().unwrap();
    assert_eq!(state.transmit_calls, transmissions);
    assert_eq!(state.calls, adapter_calls);
    assert_eq!(f.supervisor.native_go.has_frame(id), known);
    drop(state);
    assert_eq!(key_open_count(&f.key_watch), 0);
    let Some(up::Msg::GoNativeInputReadinessReply(reply)) =
        f.replies.try_recv().ok().and_then(|frame| frame.msg)
    else {
        panic!("missing correlated IPC readiness reply");
    };
    assert!(readiness::valid_reply(&reply));
    assert_eq!(reply.correlation.as_ref(), Some(&probe));
    assert!(f.replies.try_recv().is_err());
    reply
}

#[tokio::test]
async fn native_readiness_replies_ready_without_effects() {
    let mut f = readiness_fixture().await;
    let probe = input_probe(&f);
    let reply = probe_reply(&mut f, probe).await;
    assert_eq!(reply.status, Status::ProbeReady as i32);
}

#[tokio::test]
async fn native_readiness_replies_busy_then_ready_after_idle() {
    let mut f = readiness_fixture().await;
    let turn = Uuid::now_v7();
    f.supervisor.active_turn = Some(turn);
    let probe = input_probe(&f);
    let reply = probe_reply(&mut f, probe).await;
    assert_eq!(reply.status, Status::ProbeBusy as i32);
    assert!(reply.offer_id.is_empty());

    f.supervisor
        .on_adapter_event(run_finished(turn, crate::adapter::RunEnd::Completed))
        .await
        .unwrap();
    // Готовность сама по себе не отправляет ответ и не поднимает старый ввод.
    f.supervisor.ready = true;
    f.supervisor.try_transmit().await.unwrap();
    assert!(f.replies.try_recv().is_err());
    assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
    let probe = input_probe(&f);
    assert_eq!(
        probe_reply(&mut f, probe).await.status,
        Status::ProbeReady as i32
    );
}

#[tokio::test]
async fn native_readiness_offer_is_exact_and_single_use_after_renewal() {
    let mut f = readiness_fixture().await;
    let probe = input_probe(&f);
    let first = probe_reply(&mut f, probe.clone()).await;
    let second = probe_reply(&mut f, probe.clone()).await;
    assert_ne!(first.offer_id, second.offer_id);
    assert!(
        !f.supervisor
            .consume_native_input_offer(f.conn_id, &probe, &first.offer_id)
    );
    let mismatches = [
        GoNativeInputProbe {
            request_id: Uuid::now_v7().to_string(),
            ..probe.clone()
        },
        GoNativeInputProbe {
            command_id: Uuid::now_v7().to_string(),
            ..probe.clone()
        },
        GoNativeInputProbe {
            execution_id: Uuid::now_v7().to_string(),
            ..probe.clone()
        },
        GoNativeInputProbe {
            execution_generation: probe.execution_generation + 1,
            ..probe.clone()
        },
        GoNativeInputProbe {
            dispatch_attempt: probe.dispatch_attempt + 1,
            ..probe.clone()
        },
    ];
    for mismatch in mismatches {
        assert!(
            !f.supervisor
                .consume_native_input_offer(f.conn_id, &mismatch, &second.offer_id)
        );
    }
    assert!(
        !f.supervisor
            .consume_native_input_offer(f.conn_id + 1, &probe, &second.offer_id)
    );
    let before = f.supervisor.sj.next_seq();
    assert!(
        f.supervisor
            .consume_native_input_offer(f.conn_id, &probe, &second.offer_id)
    );
    assert!(
        !f.supervisor
            .consume_native_input_offer(f.conn_id, &probe, &second.offer_id)
    );
    assert_eq!(f.supervisor.sj.next_seq(), before);
    assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
}

#[tokio::test]
async fn native_readiness_discards_malformed_and_replies_stale_to_foreign_scope() {
    let mut f = readiness_fixture().await;
    let probe = input_probe(&f);
    let ready = probe_reply(&mut f, probe.clone()).await;
    let before = f.supervisor.sj.next_seq();
    let nested = f.input(&f.binding, false);
    f.send(Down::GoNativeInputDelivery(ipc::GoNativeInputDelivery {
        correlation: Some(probe.clone()),
        offer_id: ready.offer_id.clone(),
        delivery: Some(nested),
    }))
    .await;
    f.send(Down::GoNativeInputProbe(GoNativeInputProbe::default()))
        .await;
    assert!(f.replies.try_recv().is_err());
    assert_eq!(f.supervisor.sj.next_seq(), before);
    for foreign in [
        GoNativeInputProbe {
            execution_id: Uuid::now_v7().to_string(),
            ..probe.clone()
        },
        GoNativeInputProbe {
            execution_generation: probe.execution_generation + 1,
            ..probe.clone()
        },
    ] {
        let reply = probe_reply(&mut f, foreign).await;
        assert_eq!(reply.status, Status::ProbeStale as i32);
        assert!(reply.offer_id.is_empty());
    }
    assert!(
        f.supervisor
            .consume_native_input_offer(f.conn_id, &probe, &ready.offer_id)
    );
}

#[tokio::test]
async fn native_readiness_retires_offers_on_direct_replacement_and_eof() {
    use canterlot_proto::go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1;

    let mut f = readiness_fixture().await;
    let probe = input_probe(&f);
    let old_id = f.conn_id;
    let initial = probe_reply(&mut f, probe.clone()).await;
    let (_, dummy) = mpsc::channel(1);
    let mut old_rx = std::mem::replace(&mut f.replies, dummy);
    let attached = f.attach_next().await;
    assert!(
        attached
            .ipc_capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_GO_NATIVE_INPUT_READY_V1)
    );
    assert!(matches!(
        f.replies.try_recv().unwrap().msg,
        Some(up::Msg::CliStarted(_))
    ));
    assert!(
        !f.supervisor
            .consume_native_input_offer(f.conn_id, &probe, &initial.offer_id)
    );
    assert!(
        !f.supervisor
            .consume_native_input_offer(old_id, &probe, &initial.offer_id)
    );
    f.supervisor
        .on_control(Control::Message(
            old_id,
            ControlToSupervisor {
                msg: Some(Down::GoNativeInputProbe(probe.clone())),
            },
        ))
        .await
        .unwrap();
    assert!(old_rx.try_recv().is_err());
    assert!(f.replies.try_recv().is_err());

    let current = probe_reply(&mut f, probe.clone()).await;
    assert_ne!(initial.offer_id, current.offer_id);
    f.supervisor
        .on_control(Control::Closed(old_id))
        .await
        .unwrap();
    assert!(
        !f.supervisor
            .consume_native_input_offer(old_id, &probe, &current.offer_id)
    );
    assert!(
        f.supervisor
            .consume_native_input_offer(f.conn_id, &probe, &current.offer_id)
    );
    let last = probe_reply(&mut f, probe.clone()).await;
    f.supervisor
        .on_control(Control::Closed(f.conn_id))
        .await
        .unwrap();
    assert!(
        !f.supervisor
            .consume_native_input_offer(f.conn_id, &probe, &last.offer_id)
    );
}

#[tokio::test]
async fn native_readiness_retires_offer_across_busy_aba_and_control() {
    let mut f = readiness_fixture().await;
    let probe = input_probe(&f);
    let old = probe_reply(&mut f, probe.clone()).await;
    for phase in [Phase::Generating, Phase::AwaitingInput] {
        f.supervisor
            .on_adapter_event(AdapterEvent::Phase {
                phase,
                tool_name: None,
                summary: None,
            })
            .await
            .unwrap();
    }
    assert!(
        !f.supervisor
            .consume_native_input_offer(f.conn_id, &probe, &old.offer_id)
    );

    let renewed = probe_reply(&mut f, probe.clone()).await;
    assert_eq!(renewed.status, Status::ProbeReady as i32);
    f.send(Down::Cancel(CancelInput {
        target_command_id: probe.command_id.clone(),
        target_dispatch_attempt: probe.dispatch_attempt,
    }))
    .await;
    assert!(
        !f.supervisor
            .consume_native_input_offer(f.conn_id, &probe, &renewed.offer_id)
    );
    assert_eq!(
        probe_reply(&mut f, probe).await.status,
        Status::ProbeStale as i32
    );

    let probe = input_probe(&f);
    let before_stop = probe_reply(&mut f, probe.clone()).await;
    assert_eq!(before_stop.status, Status::ProbeReady as i32);
    f.send(Down::Stop(ipc::StopRequest::default())).await;
    assert!(
        !f.supervisor
            .consume_native_input_offer(f.conn_id, &probe, &before_stop.offer_id)
    );
    assert_eq!(
        probe_reply(&mut f, probe).await.status,
        Status::ProbeBusy as i32
    );
}

#[tokio::test]
async fn native_readiness_requires_a_live_cli_and_no_switch() {
    let mut f = readiness_fixture().await;
    let probe = input_probe(&f);
    f.supervisor.native_go.switching = Some((Uuid::now_v7(), 1));
    assert_eq!(
        probe_reply(&mut f, probe.clone()).await.status,
        Status::ProbeBusy as i32
    );
    f.supervisor.native_go.switching = None;
    let ready = probe_reply(&mut f, probe.clone()).await;
    assert_eq!(ready.status, Status::ProbeReady as i32);
    f.supervisor.started.as_mut().unwrap().start_ticks += 1;
    assert!(
        !f.supervisor
            .consume_native_input_offer(f.conn_id, &probe, &ready.offer_id)
    );
    assert_eq!(
        probe_reply(&mut f, probe).await.status,
        Status::ProbeBusy as i32
    );
}

#[tokio::test]
async fn native_readiness_retires_offers_on_compaction_recovery_and_exit() {
    let mut f = readiness_fixture().await;
    let probe = input_probe(&f);
    let initial = probe_reply(&mut f, probe.clone()).await;
    f.supervisor
        .on_adapter_event(AdapterEvent::CompactionStarted { manual: false })
        .await
        .unwrap();
    assert_eq!(
        probe_reply(&mut f, probe.clone()).await.status,
        Status::ProbeBusy as i32
    );
    f.supervisor
        .on_adapter_event(AdapterEvent::CompactionFinished {
            manual: false,
            ok: true,
            pre_tokens: 10,
            post_tokens: 5,
        })
        .await
        .unwrap();
    assert!(
        !f.supervisor
            .consume_native_input_offer(f.conn_id, &probe, &initial.offer_id)
    );

    let next = probe_reply(&mut f, probe.clone()).await;
    assert_eq!(next.status, Status::ProbeReady as i32);
    f.supervisor
        .on_adapter_event(AdapterEvent::SessionStuck)
        .await
        .unwrap();
    assert!(
        !f.supervisor
            .consume_native_input_offer(f.conn_id, &probe, &next.offer_id)
    );
    assert_eq!(
        probe_reply(&mut f, probe.clone()).await.status,
        Status::ProbeBusy as i32
    );
    f.supervisor
        .on_adapter_event(AdapterEvent::Phase {
            phase: Phase::AwaitingInput,
            tool_name: None,
            summary: None,
        })
        .await
        .unwrap();
    let recovered = probe_reply(&mut f, probe.clone()).await;
    assert_eq!(recovered.status, Status::ProbeReady as i32);

    f.supervisor
        .on_adapter_event(AdapterEvent::ProcessExited {
            code: Some(0),
            signal: None,
        })
        .await
        .unwrap();
    assert!(
        !f.supervisor
            .consume_native_input_offer(f.conn_id, &probe, &recovered.offer_id)
    );
    assert_eq!(
        probe_reply(&mut f, probe).await.status,
        Status::ProbeBusy as i32
    );
}

#[tokio::test]
async fn native_readiness_does_not_upgrade_an_old_attachment() {
    let mut f = readiness_fixture().await;
    let release = f.supervisor.release;
    f.supervisor.release = ReleaseGates::tests_without_go_native_execution();
    let old = f.attach_next().await;
    assert!(!old.ipc_capabilities.iter().any(|cap| {
        cap == canterlot_proto::go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1
    }));
    assert!(matches!(
        f.replies.try_recv().unwrap().msg,
        Some(up::Msg::CliStarted(_))
    ));
    f.supervisor.release = release;
    let probe = input_probe(&f);
    f.send(Down::GoNativeInputProbe(probe)).await;
    assert!(f.replies.try_recv().is_err());
}

fn wrap_input(f: &Fixture) -> ipc::GoNativeInputDelivery {
    wrap_frame(f, f.input(&f.binding, false))
}

fn wrap_frame(f: &Fixture, delivery: ipc::GoNativeDeliver) -> ipc::GoNativeInputDelivery {
    let command = delivery.deliver.as_ref().unwrap().command.as_ref().unwrap();
    let mut correlation = input_probe(f);
    correlation.command_id.clone_from(&command.command_id);
    correlation.dispatch_attempt = command.dispatch_attempt;
    ipc::GoNativeInputDelivery {
        correlation: Some(correlation),
        offer_id: Uuid::now_v7().to_string(),
        delivery: Some(delivery),
    }
}

async fn attach_offer(f: &mut Fixture, delivery: &mut ipc::GoNativeInputDelivery) {
    let reply = probe_reply(f, delivery.correlation.clone().unwrap()).await;
    assert_eq!(reply.status, Status::ProbeReady as i32);
    delivery.offer_id = reply.offer_id;
}

async fn prepare_input(f: &mut Fixture) -> Result<(), SupervisorError> {
    let result =
        native_input_readiness::native_input_prepared(&mut f.supervisor.input_readiness).await;
    f.supervisor.on_native_input_prepared(result).await
}

fn delivery_status(f: &mut Fixture, delivery: &ipc::GoNativeInputDelivery) -> i32 {
    let Some(up::Msg::GoNativeInputReadinessReply(reply)) =
        f.replies.try_recv().ok().and_then(|frame| frame.msg)
    else {
        panic!("missing correlated delivery reply");
    };
    assert!(canterlot_proto::go_native_input_readiness::valid_reply(
        &reply
    ));
    assert_eq!(reply.correlation, delivery.correlation);
    assert_eq!(reply.offer_id, delivery.offer_id);
    reply.status
}

#[tokio::test]
async fn native_readiness_delivery_replies_stale_to_superseded_or_cancelled_offer() {
    use canterlot_proto::go_native_input_readiness::{valid_ipc_delivery, valid_reply};

    for cancelled in [false, true] {
        let mut f = readiness_fixture().await;
        let mut wrapper = wrap_input(&f);
        let correlation = wrapper.correlation.clone().unwrap();
        wrapper.offer_id = probe_reply(&mut f, correlation.clone()).await.offer_id;
        if cancelled {
            f.send(Down::Cancel(CancelInput {
                target_command_id: correlation.command_id.clone(),
                target_dispatch_attempt: correlation.dispatch_attempt,
            }))
            .await;
        } else {
            let fresh = probe_reply(&mut f, correlation.clone()).await;
            assert_ne!(wrapper.offer_id, fresh.offer_id);
        }
        let before = f.supervisor.sj.next_seq();
        let received = f.supervisor.received_table();
        assert!(valid_ipc_delivery(&wrapper));
        f.send(Down::GoNativeInputDelivery(wrapper.clone())).await;
        f.supervisor.try_transmit().await.unwrap();
        assert_eq!(f.supervisor.sj.next_seq(), before);
        assert_eq!(f.supervisor.received_table(), received);
        assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
        let Some(up::Msg::GoNativeInputReadinessReply(reply)) =
            f.replies.try_recv().ok().and_then(|frame| frame.msg)
        else {
            panic!("missing stale delivery reply");
        };
        assert!(valid_reply(&reply));
        assert_eq!(reply.status, Status::DeliveryStale as i32);
        assert_eq!(reply.correlation, wrapper.correlation);
        assert_eq!(reply.offer_id, wrapper.offer_id);
    }
}

#[tokio::test]
async fn native_readiness_invalidation_discards_pending_preparation() {
    use std::{future::Future as _, task::Poll};

    for invalidation in [
        "cancel", "withdraw", "stop", "detach", "replace", "renew", "busy", "restart",
    ] {
        let mut f = readiness_fixture().await;
        let mut delivery = wrap_input(&f);
        let correlation = delivery.correlation.clone().unwrap();
        attach_offer(&mut f, &mut delivery).await;
        let (resume, gate) = tokio::sync::oneshot::channel();
        f.supervisor.input_readiness.before_verification = Some(gate);
        let before = f.supervisor.sj.next_seq();
        f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
        {
            let mut verification = std::pin::pin!(native_input_readiness::native_input_prepared(
                &mut f.supervisor.input_readiness
            ));
            std::future::poll_fn(|cx| {
                assert!(verification.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }
        f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
        assert!(f.replies.try_recv().is_err(), "{invalidation}");
        assert_eq!(f.supervisor.sj.next_seq(), before);
        assert!(f.supervisor.received_table().is_empty());

        match invalidation {
            "cancel" => {
                f.send(Down::Cancel(CancelInput {
                    target_command_id: correlation.command_id.clone(),
                    target_dispatch_attempt: correlation.dispatch_attempt,
                }))
                .await
            }
            "withdraw" => {
                f.send(Down::Withdraw(canterlot_proto::worker::v1::WithdrawInput {
                    target_command_id: correlation.command_id.clone(),
                    target_dispatch_attempt: correlation.dispatch_attempt,
                }))
                .await
            }
            "stop" => f.send(Down::Stop(ipc::StopRequest::default())).await,
            "detach" => f
                .supervisor
                .on_control(Control::Closed(f.conn_id))
                .await
                .unwrap(),
            "replace" => {
                let attached = f.attach_next().await;
                assert!(attached.received.is_empty());
                assert!(matches!(
                    f.replies.try_recv().unwrap().msg,
                    Some(up::Msg::CliStarted(_))
                ));
            }
            "renew" => {
                let reply = probe_reply(&mut f, correlation.clone()).await;
                assert_eq!(reply.status, Status::ProbeBusy as i32);
            }
            "busy" => {
                for phase in [Phase::Generating, Phase::AwaitingInput] {
                    f.supervisor
                        .on_adapter_event(AdapterEvent::Phase {
                            phase,
                            tool_name: None,
                            summary: None,
                        })
                        .await
                        .unwrap();
                }
            }
            "restart" => {
                let started = f.supervisor.started.as_ref().unwrap();
                f.supervisor
                    .on_adapter_event(AdapterEvent::CliRestarted {
                        cli_pid: started.pid,
                        cli_start_ticks: started.start_ticks,
                    })
                    .await
                    .unwrap();
                assert!(matches!(
                    f.replies.try_recv().unwrap().msg,
                    Some(up::Msg::CliStarted(_))
                ));
            }
            _ => unreachable!(),
        }

        let before_completion = f.supervisor.sj.next_seq();
        let received = f.supervisor.received_table();
        resume.send(()).unwrap();
        prepare_input(&mut f).await.unwrap();
        f.supervisor.try_transmit().await.unwrap();
        assert_eq!(
            f.supervisor.sj.next_seq(),
            before_completion,
            "{invalidation}"
        );
        assert_eq!(f.supervisor.received_table(), received, "{invalidation}");
        assert!(f.replies.try_recv().is_err(), "{invalidation}");
        assert!(
            f.effects.lock().unwrap().transmit_calls.is_empty(),
            "{invalidation}"
        );
        assert!(f.effects.lock().unwrap().calls.is_empty(), "{invalidation}");

        if invalidation == "replace" {
            f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
            assert_eq!(
                delivery_status(&mut f, &delivery),
                Status::DeliveryStale as i32
            );
            attach_offer(&mut f, &mut delivery).await;
            f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
            prepare_input(&mut f).await.unwrap();
            assert_eq!(f.ack(), "accepted_for_gate");
            let after = f.supervisor.sj.next_seq();
            f.send(Down::GoNativeInputDelivery(delivery)).await;
            assert_eq!(f.ack(), "duplicate");
            assert_eq!(f.supervisor.sj.next_seq(), after);
            assert_eq!(f.effects.lock().unwrap().transmit_calls.len(), 1);
        }
    }
}

#[tokio::test]
async fn native_readiness_discards_preparation_after_adapter_epoch_changes() {
    for still_recovering in [false, true] {
        let mut f = readiness_fixture().await;
        let mut delivery = wrap_input(&f);
        attach_offer(&mut f, &mut delivery).await;
        f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
        let prepared =
            native_input_readiness::native_input_prepared(&mut f.supervisor.input_readiness).await;
        assert!(prepared.result.is_ok());
        {
            // Адаптер может пройти восстановление в одном опросе без события.
            let mut state = f.effects.lock().unwrap();
            state.native_input_epoch += 1;
            state.native_input_recovering = still_recovering;
        }
        let before = f.supervisor.sj.next_seq();
        f.supervisor
            .on_native_input_prepared(prepared)
            .await
            .unwrap();
        assert_eq!(f.supervisor.sj.next_seq(), before);
        assert!(f.supervisor.received_table().is_empty());
        assert!(f.replies.try_recv().is_err());
        assert!(f.effects.lock().unwrap().transmit_calls.is_empty());

        f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
        assert_eq!(
            delivery_status(&mut f, &delivery),
            Status::DeliveryStale as i32
        );
        if still_recovering {
            let probe = delivery.correlation.clone().unwrap();
            assert_eq!(
                probe_reply(&mut f, probe).await.status,
                Status::ProbeBusy as i32
            );
            f.effects.lock().unwrap().native_input_recovering = false;
        }
        attach_offer(&mut f, &mut delivery).await;
        f.send(Down::GoNativeInputDelivery(delivery)).await;
        prepare_input(&mut f).await.unwrap();
        assert_eq!(f.ack(), "accepted_for_gate");
        assert_eq!(f.effects.lock().unwrap().transmit_calls.len(), 1);
    }
}

#[tokio::test]
async fn native_readiness_primary_queued_input_keeps_transmitting_until_its_own_run_finishes() {
    let mut f = readiness_fixture().await;
    f.effects.lock().unwrap().transmit_queued = true;
    let mut delivery = wrap_input(&f);
    attach_offer(&mut f, &mut delivery).await;
    let correlation = delivery.correlation.clone().unwrap();
    let command = Uuid::parse_str(&correlation.command_id).unwrap();
    let key = (command, correlation.dispatch_attempt);
    f.send(Down::GoNativeInputDelivery(delivery)).await;
    prepare_input(&mut f).await.unwrap();
    assert_eq!(f.ack(), "accepted_for_gate");
    assert!(f.supervisor.pending_steers.contains_key(&key));
    f.supervisor
        .on_adapter_event(AdapterEvent::InputAccepted {
            command_id: command,
        })
        .await
        .unwrap();
    assert!(f.supervisor.inputs[&key].accepted);
    assert!(f.supervisor.inputs[&key].state == InputState::Transmitting);
    assert!(!f.supervisor.pending_steers.contains_key(&key));
    assert_eq!(f.supervisor.active_turn, Some(command));
    let probe = input_probe(&f);
    assert_eq!(
        probe_reply(&mut f, probe).await.status,
        Status::ProbeBusy as i32
    );
    f.supervisor
        .on_adapter_event(run_finished(command, crate::adapter::RunEnd::Completed))
        .await
        .unwrap();
    assert!(f.supervisor.inputs[&key].state == InputState::Done);
}

#[tokio::test]
async fn native_readiness_failed_sj_intent_cannot_reach_the_adapter() {
    let mut f = readiness_fixture().await;
    let mut delivery = wrap_input(&f);
    attach_offer(&mut f, &mut delivery).await;
    f.supervisor.fork_workdir_note = true;
    f.send(Down::GoNativeInputDelivery(delivery)).await;
    set_sj_writable(f._dir.path(), false);
    let response = prepare_input(&mut f).await;
    set_sj_writable(f._dir.path(), true);
    assert!(response.is_err_and(|error| error.is_storage_failure()));
    assert!(f.supervisor.fork_workdir_note);
    assert!(f.supervisor.received_table().is_empty());
    assert!(f.supervisor.transmitted.is_empty());
    assert!(f.replies.try_recv().is_err());
    let state = f.effects.lock().unwrap();
    assert!(state.calls.is_empty());
    assert!(state.transmit_calls.is_empty());
}

#[tokio::test]
async fn unsolicited_ipc_readiness_keeps_ordinary_stop_and_attach_fence() {
    let mut f = Fixture::new();
    f.supervisor.release = ReleaseGates::RELEASE;
    f.supervisor.lifecycle = Lifecycle::Starting;
    let probe = input_probe(&f);
    let delivery = ipc::GoNativeInputDelivery {
        correlation: Some(probe.clone()),
        delivery: Some(f.input(&f.binding, false)),
        ..Default::default()
    };
    let before = f.supervisor.sj.next_seq();

    let (tx, mut unattached) = mpsc::channel(1);
    f.supervisor.conns.insert(
        1,
        Conn {
            tx,
            attached: false,
        },
    );
    f.supervisor
        .on_control(Control::Message(
            1,
            ControlToSupervisor {
                msg: Some(Down::GoNativeInputDelivery(delivery.clone())),
            },
        ))
        .await
        .unwrap();
    assert!(unattached.try_recv().is_err());
    assert!(!f.supervisor.conns.contains_key(&1));

    f.send(Down::GoNativeInputProbe(probe)).await;
    f.send(Down::GoNativeInputDelivery(delivery)).await;
    assert_eq!(f.supervisor.attached, Some(f.conn_id));
    assert_eq!(f.supervisor.sj.next_seq(), before);
    assert!(f.supervisor.received_table().is_empty());
    assert!(f.replies.try_recv().is_err());
    assert!(!f.supervisor.start_attempted);

    f.send(Down::Stop(ipc::StopRequest::default())).await;
    assert!(f.supervisor.start_attempted);
    assert!(!matches!(f.supervisor.lifecycle, Lifecycle::Starting));
}

#[tokio::test]
async fn g2_330_native_start_rejects_worktree_and_release_closed() {
    let mut f = Fixture::new();
    f.supervisor.lifecycle = Lifecycle::Starting;
    let frame = f.start_frame();
    assert!(native::valid_ipc_start(&frame));
    let mut worktree = frame.clone();
    worktree.start.as_mut().unwrap().source_workdir = "/srv/example".into();
    let before = f.supervisor.sj.next_seq();
    f.send(Down::GoNativeStart(worktree)).await;
    f.supervisor.release = ReleaseGates::tests_without_go_native_execution();
    f.send(Down::GoNativeStart(frame)).await;
    assert!(!f.supervisor.start_attempted);
    assert_eq!(f.supervisor.sj.next_seq(), before);
    assert_eq!(key_open_count(&f.key_watch), 0);
}

#[tokio::test]
async fn g2_330_native_attachment_accepts_only_the_execution_path() {
    use canterlot_proto::worker::v1::AttachmentRef;

    let mut f = readiness_fixture().await;
    let mut frame = f.input(&f.binding, false);
    let deliver = frame.deliver.as_mut().unwrap();
    let Some(Kind::GoNativeInput(go)) = &mut deliver.command.as_mut().unwrap().kind else {
        unreachable!();
    };
    let attachment_id = Uuid::now_v7();
    let sha256 = checksum("fixture");
    go.input.as_mut().unwrap().content.push(ContentBlock {
        block: Some(content_block::Block::Attachment(AttachmentRef {
            attachment_id: attachment_id.to_string(),
            name: "fixture.txt".into(),
            mime: "text/plain".into(),
            size: 7,
            sha256,
            image: false,
        })),
    });
    let directory = f.supervisor.exec_dir.join("attachments");
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join(crate::attachments::safe_file_name(
        attachment_id,
        "fixture.txt",
    ));
    std::fs::write(&path, "fixture").unwrap();
    deliver.files.push(ipc::LocalFile {
        path: path.to_str().unwrap().into(),
        name: "fixture.txt".into(),
        mime: "text/plain".into(),
        size: 7,
        image: false,
    });
    let mut wrong_path = frame.clone();
    wrong_path.deliver.as_mut().unwrap().files[0].path = "/srv/example/fixture.txt".into();
    let mut wrong_path = wrap_frame(&f, wrong_path);
    attach_offer(&mut f, &mut wrong_path).await;
    f.send(Down::GoNativeInputDelivery(wrong_path.clone()))
        .await;
    prepare_input(&mut f).await.unwrap();
    assert_eq!(
        delivery_status(&mut f, &wrong_path),
        Status::DeliveryStale as i32
    );
    assert!(f.supervisor.received_table().is_empty());

    let mut frame = wrap_frame(&f, frame);
    attach_offer(&mut f, &mut frame).await;
    f.send(Down::GoNativeInputDelivery(frame.clone())).await;
    prepare_input(&mut f).await.unwrap();
    assert_eq!(f.ack(), "accepted_for_gate");

    f.reconnect().await;
    assert!(matches!(
        f.replies.try_recv().unwrap().msg,
        Some(up::Msg::CliStarted(_))
    ));
    f.send(Down::GoNativeInputDelivery(wrong_path)).await;
    assert_eq!(f.ack(), "invalid");
    f.send(Down::GoNativeInputDelivery(frame)).await;
    assert_eq!(f.ack(), "duplicate");
    f.supervisor.try_transmit().await.unwrap();
    assert_eq!(f.effects.lock().unwrap().transmit_calls.len(), 1);
    assert_eq!(key_open_count(&f.key_watch), 0);
}

#[tokio::test]
async fn g2_330_native_start_round_trips_spec_and_replays_only_identical_frame() {
    use crate::adapter::Support;
    for (harness, background_work) in [
        ("pi", Support::Unsupported),
        ("opencode", Support::Supported),
    ] {
        let mut f = Fixture::for_harness(harness);
        f.load_serialized_spec();
        f.supervisor.native_test_adapter =
            Some((f.supervisor.adapter.take().unwrap(), background_work));
        f.reconnect().await;
        let frame = f.start_frame();

        f.send(Down::StartCli(frame.start.clone().unwrap())).await;
        assert_eq!(f.effects.lock().unwrap().start_calls, 0);
        f.send(Down::GoNativeStart(frame.clone())).await;
        let Some(up::Msg::CliStarted(started)) = f.replies.try_recv().unwrap().msg else {
            panic!("expected successful native startup");
        };
        assert_eq!(f.effects.lock().unwrap().start_calls, 1);
        assert!(f.replies.try_recv().is_err());

        f.reconnect().await;
        let mut conflict = frame.clone();
        conflict.command.as_mut().unwrap().dispatch_attempt = 2;
        f.send(Down::GoNativeStart(conflict)).await;
        assert!(f.replies.try_recv().is_err());
        f.send(Down::GoNativeStart(frame)).await;
        assert_eq!(
            f.replies.try_recv().unwrap().msg,
            Some(up::Msg::CliStarted(started))
        );
        assert_eq!(f.effects.lock().unwrap().start_calls, 1);
        assert_eq!(key_open_count(&f.key_watch), 0);
    }
}

#[tokio::test]
async fn g2_330_foreign_native_frame_cannot_poison_running_ordinary_execution() {
    let mut f = Fixture::new();
    f.supervisor.spec.native_go = None;
    f.supervisor.start_attempted = true;
    f.send(Down::GoNativeStart(f.start_frame())).await;
    assert!(!f.supervisor.native_only());
    let ordinary_compact = f.compact(&f.binding).compact.unwrap();
    f.send(Down::Compact(ordinary_compact)).await;
    assert_eq!(f.effects.lock().unwrap().compact_calls, 1);
    assert_eq!(key_open_count(&f.key_watch), 0);
}

#[tokio::test]
async fn g2_330_native_steer_once_across_reconnect_and_conflict() {
    use canterlot_proto::worker::v1::{GoNativeSteer, SteerInput};

    let mut f = Fixture::new();
    f.set_running();
    let turn = Uuid::now_v7();
    f.supervisor.active_turn = Some(turn);
    f.effects.lock().unwrap().steer_accept = true;
    let command = f.command(Kind::GoNativeSteer(GoNativeSteer {
        binding: Some(f.binding.clone()),
        steer: Some(SteerInput {
            conversation_id: f.supervisor.spec.conversation_id.to_string(),
            input_id: Uuid::now_v7().to_string(),
            expected_running_command_id: turn.to_string(),
            content: vec![ContentBlock {
                block: Some(content_block::Block::Text(TextBlock {
                    text: "steer".into(),
                })),
            }],
            ..Default::default()
        }),
    }));
    let id = Uuid::parse_str(&command.command_id).unwrap();
    let frame = ipc::GoNativeDeliver {
        binding: Some(f.binding.clone()),
        deliver: Some(ipc::Deliver {
            command: Some(command),
            files: vec![],
        }),
    };
    f.send(Down::GoNativeDeliver(frame.clone())).await;
    assert_eq!(f.ack(), "steer_accepted");

    f.reconnect().await;
    let mut conflict = frame.clone();
    let Some(Kind::GoNativeSteer(go)) = &mut conflict
        .deliver
        .as_mut()
        .unwrap()
        .command
        .as_mut()
        .unwrap()
        .kind
    else {
        unreachable!();
    };
    go.steer.as_mut().unwrap().content[0].block = Some(content_block::Block::Text(TextBlock {
        text: "different payload".into(),
    }));
    f.send(Down::GoNativeDeliver(conflict)).await;
    assert_eq!(f.ack(), "invalid");
    f.send(Down::GoNativeDeliver(frame)).await;
    assert_eq!(f.ack(), "steer_duplicate");
    assert_eq!(f.effects.lock().unwrap().steer_calls, [id]);
    assert_eq!(key_open_count(&f.key_watch), 0);
}

#[tokio::test]
async fn review_336_native_queued_image_must_match_the_admitted_digest() {
    use canterlot_proto::worker::v1::AttachmentRef;

    for replacement in [false, true] {
        let mut f = readiness_fixture().await;
        let mut frame = f.input(&f.binding, false);
        let deliver = frame.deliver.as_mut().unwrap();
        let Some(Kind::GoNativeInput(go)) = &mut deliver.command.as_mut().unwrap().kind else {
            unreachable!();
        };
        let attachment_id = Uuid::now_v7();
        go.input.as_mut().unwrap().content.push(ContentBlock {
            block: Some(content_block::Block::Attachment(AttachmentRef {
                attachment_id: attachment_id.to_string(),
                name: "fixture.png".into(),
                mime: "image/png".into(),
                size: 7,
                sha256: checksum("fixture"),
                image: true,
            })),
        });
        let directory = f.supervisor.exec_dir.join("attachments");
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join(crate::attachments::safe_file_name(
            attachment_id,
            "fixture.png",
        ));
        std::fs::write(&path, "fixture").unwrap();
        deliver.files.push(ipc::LocalFile {
            path: path.to_str().unwrap().into(),
            name: "fixture.png".into(),
            mime: "image/png".into(),
            size: 7,
            image: true,
        });

        let mut frame = wrap_frame(&f, frame);
        attach_offer(&mut f, &mut frame).await;
        f.send(Down::GoNativeInputDelivery(frame.clone())).await;
        assert!(f.supervisor.received_table().is_empty());
        assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
        if replacement {
            std::fs::write(&path, "changed").unwrap();
        }
        prepare_input(&mut f).await.unwrap();
        if replacement {
            assert_eq!(
                delivery_status(&mut f, &frame),
                Status::DeliveryStale as i32
            );
        } else {
            assert_eq!(f.ack(), "accepted_for_gate");
        }
        assert_eq!(
            f.effects.lock().unwrap().transmit_calls.len(),
            usize::from(!replacement)
        );
        assert_eq!(key_open_count(&f.key_watch), 0);
    }
}

#[tokio::test]
async fn review_336_native_steer_rejects_replaced_or_missing_attachment() {
    use canterlot_proto::worker::v1::{AttachmentRef, GoNativeSteer, SteerInput};

    for condition in ["healthy", "replaced", "missing", "symlink"] {
        let mut f = Fixture::new();
        f.set_running();
        let turn = Uuid::now_v7();
        f.supervisor.active_turn = Some(turn);
        f.effects.lock().unwrap().steer_accept = true;
        let attachment_id = Uuid::now_v7();
        let directory = f.supervisor.exec_dir.join("attachments");
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join(crate::attachments::safe_file_name(
            attachment_id,
            "fixture.txt",
        ));
        match condition {
            "missing" => {}
            "symlink" => {
                let other = f._dir.path().join("other.txt");
                std::fs::write(&other, "fixture").unwrap();
                std::os::unix::fs::symlink(other, &path).unwrap();
            }
            "replaced" => std::fs::write(&path, "changed").unwrap(),
            _ => std::fs::write(&path, "fixture").unwrap(),
        }
        let command = f.command(Kind::GoNativeSteer(GoNativeSteer {
            binding: Some(f.binding.clone()),
            steer: Some(SteerInput {
                conversation_id: f.supervisor.spec.conversation_id.to_string(),
                input_id: Uuid::now_v7().to_string(),
                expected_running_command_id: turn.to_string(),
                content: vec![ContentBlock {
                    block: Some(content_block::Block::Attachment(AttachmentRef {
                        attachment_id: attachment_id.to_string(),
                        name: "fixture.txt".into(),
                        mime: "text/plain".into(),
                        size: 7,
                        sha256: checksum("fixture"),
                        image: false,
                    })),
                }],
                ..Default::default()
            }),
        }));
        let frame = ipc::GoNativeDeliver {
            binding: Some(f.binding.clone()),
            deliver: Some(ipc::Deliver {
                command: Some(command),
                files: vec![ipc::LocalFile {
                    path: path.to_str().unwrap().into(),
                    name: "fixture.txt".into(),
                    mime: "text/plain".into(),
                    size: 7,
                    image: false,
                }],
            }),
        };
        f.send(Down::GoNativeDeliver(frame)).await;
        assert_eq!(
            f.ack(),
            match condition {
                "healthy" => "steer_accepted",
                "replaced" => "steer_rejected",
                _ => "invalid",
            }
        );
        assert_eq!(
            f.effects.lock().unwrap().steer_calls.len(),
            usize::from(condition == "healthy")
        );
        assert_eq!(key_open_count(&f.key_watch), 0);
    }
}

#[cfg(feature = "test-seams")]
#[path = "native_input_recovery.rs"]
mod recovery;

#[cfg(feature = "test-seams")]
#[path = "native_input_ipc.rs"]
mod reconcile_ipc;
