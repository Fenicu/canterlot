//! Реальные потоки с изолированным собеседником. Повторный Hello не должен
//! маскировать разрыв между входящим кадром и квитанцией следующей команды.
use super::*;
use canterlot_proto::worker::v1::{
    DataDown, HeartbeatAck, Hello, JournalRangeAck, StreamKind, control_down::Msg as Down,
    control_up::Msg as Up, data_down, record_body::Body,
};
use prost::Message;

async fn connected() -> (
    ProtocolHub,
    Hello,
    watch::Sender<bool>,
    watch::Receiver<SessionState>,
    JoinHandle<Result<(), WorkerError>>,
) {
    let (mut hub, store) = ProtocolHub::start(Behavior::default()).await;
    hub.config.timers.heartbeat_ack = Duration::from_secs(2);
    hub.config.timers.range_ack = Duration::from_secs(2);
    let (stop, mut state, join) = start(hub.config.clone(), store);
    wait_state(&mut state, SessionState::Live).await;
    let Observed::Hello(control, _) = hub.event().await else {
        panic!("missing control hello")
    };
    let Observed::Hello(data, _) = hub.event().await else {
        panic!("missing data hello")
    };
    assert_eq!(control.connection_id, data.connection_id);
    (hub, control, stop, state, join)
}

async fn send(hub: &ProtocolHub, msg: Down) {
    hub.send(ControlDown { msg: Some(msg) }).await;
}

async fn command_receipt(hub: &mut ProtocolHub) -> u64 {
    let command = cancel_command();
    let id = command.command_id.clone();
    send(hub, Down::Command(command)).await;
    timeout(Duration::from_secs(5), async {
        loop {
            match hub.event().await {
                Observed::Hello(..) => panic!("unexpected reconnect"),
                Observed::Control(message) => match message.msg {
                    Some(Up::Heartbeat(_) | Up::ReconcileReport(_)) => {}
                    Some(Up::CjRecords(batch)) => {
                        assert_eq!(batch.records.len(), 1);
                        let record = batch.records.into_iter().next().unwrap();
                        let Some(Body::CommandStored(receipt)) =
                            record.body.and_then(|body| body.body)
                        else {
                            panic!("unexpected journal effect")
                        };
                        assert_eq!(receipt.command_id, id);
                        return record.seq;
                    }
                    _ => panic!("unexpected control reply"),
                },
                Observed::Data(_) => panic!("unexpected data effect"),
            }
        }
    })
    .await
    .expect("command receipt on original connection")
}

#[tokio::test]
async fn stale_heartbeat_and_repeated_journal_acks_leave_commands_in_order() {
    let (mut hub, hello, stop, state, join) = connected().await;
    assert_eq!(command_receipt(&mut hub).await, 1);
    send(&hub, Down::HeartbeatAck(HeartbeatAck { seq: 0 })).await;
    for up_to_seq in [1, 1, 0] {
        send(
            &hub,
            Down::CjAck(JournalRangeAck {
                journal_id: hello.cj_journal_id.clone(),
                up_to_seq,
            }),
        )
        .await;
    }
    assert_eq!(command_receipt(&mut hub).await, 2);
    assert_eq!(*state.borrow(), SessionState::Live);
    stop_worker(stop, join).await;
}

#[tokio::test]
async fn missing_or_unknown_body_and_second_hello_break_control_without_receipts() {
    // Поле 100 с пустым вложенным сообщением теряется при разборе oneof.
    let unknown = ControlDown::decode(&[0xa2, 0x06, 0][..]).unwrap();
    assert!(unknown.msg.is_none());
    for frame in [
        ControlDown::default(),
        unknown,
        ControlDown {
            msg: Some(Down::HelloReply(Default::default())),
        },
    ] {
        let (hub, _, stop, mut state, join) = connected().await;
        hub.send(frame).await;
        wait_state(
            &mut state,
            SessionState::Backoff {
                last_error: ErrorKind::Protocol,
            },
        )
        .await;
        stop_worker(stop, join).await;
        let store = WorkerStore::open(&hub.config.data_dir).unwrap();
        assert_eq!(store.cj_cursor().unwrap().last_seq, 0);
    }
}

#[tokio::test]
async fn invalid_data_frames_reattach_only_data_and_keep_command_delivery() {
    for msg in [
        None,
        Some(data_down::Msg::HelloReply(Default::default())),
        Some(data_down::Msg::SjAck(JournalRangeAck {
            journal_id: "invalid".into(),
            up_to_seq: 1,
        })),
        Some(data_down::Msg::SjAck(JournalRangeAck {
            journal_id: Uuid::now_v7().to_string(),
            up_to_seq: 1,
        })),
    ] {
        let (mut hub, control, stop, mut state, join) = connected().await;
        hub.send_data(DataDown { msg }).await;
        let hello = timeout(Duration::from_secs(5), async {
            loop {
                if let Observed::Hello(hello, _) = hub.event().await {
                    break hello;
                }
            }
        })
        .await
        .expect("data reattach");
        assert_eq!(hello.stream_kind, StreamKind::Data as i32);
        assert_eq!(hello.connection_id, control.connection_id);
        wait_state(&mut state, SessionState::Live).await;
        assert_eq!(command_receipt(&mut hub).await, 1);
        stop_worker(stop, join).await;
    }
}

// У 1.80.0–1.80.2 одна схема. Хаб вправе не согласовать ни одной
// возможности. На каждый вид сообщения открываем независимое соединение.
macro_rules! unnegotiated {
    ($($name:ident => $variant:ident),+ $(,)?) => {$(
        #[tokio::test]
        async fn $name() {
            let (mut hub, _, stop, state, join) = connected().await;
            send(&hub, Down::$variant(Default::default())).await;
            assert_eq!(command_receipt(&mut hub).await, 1);
            assert_eq!(*state.borrow(), SessionState::Live);
            stop_worker(stop, join).await;
        }
    )+};
}

unnegotiated! {
    no_poll => PollLimits,
    no_snapshot => LimitsSnapshot,
    no_workdirs => SuggestWorkdirs,
    no_owner => ReadOwner,
    no_histories => ListClaudeHistories,
    no_probe => ProbePath,
    no_secret => SecretDeliver,
    no_precheck => SchedulePrecheck,
    no_assignments => RunnersAssigned,
    no_token => RunnerToken,
    no_token_refusal => RunnerTokenRefused,
    no_job_acceptance => OwnerJobAccepted,
    no_job_refusal => OwnerJobRefused,
    no_write => WriteOwner,
    no_project => ProjectInstructions,
    no_mcp => RequestMcpServers,
    no_mcp_config => McpConfig,
    no_catalog_setting => OpencodeCatalogSetting,
    no_catalog => RequestOpencodeCatalog,
    no_login => RequestOpencodeLogin,
    no_cancel => CancelOpencodeLogin,
    no_session_catalog => RequestSessionCatalog,
    no_go_poll => GoUsagePoll,
    no_suppression => GoLegacySuppression,
    no_drain => GoLegacyDrain,
    no_native_probe => GoNativeInputProbe,
    no_native_delivery => GoNativeInputDelivery,
    no_native_reconcile => GoNativeInputReconcileRequest,
    no_job_quiet => JobQuietRequest,
}

#[tokio::test]
async fn unsolicited_login_capability_cannot_enable_unoffered_login() {
    let (mut hub, store) = ProtocolHub::start(Behavior {
        unsolicited_capability: Some("opencode_login_v1".into()),
        ..Default::default()
    })
    .await;
    let (stop, mut state, join) = start(hub.config.clone(), store);
    wait_state(&mut state, SessionState::Live).await;
    let Observed::Hello(hello, _) = hub.event().await else {
        panic!("missing hello")
    };
    assert!(
        !hello
            .optional_capabilities
            .iter()
            .any(|c| c == "opencode_login_v1")
    );
    assert!(matches!(hub.event().await, Observed::Hello(..)));
    send(&hub, Down::RequestOpencodeLogin(Default::default())).await;
    assert_eq!(command_receipt(&mut hub).await, 1);
    stop_worker(stop, join).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn ninth_catalog_request_is_refused_without_displacing_eight_replies_or_blocking_cj() {
    use canterlot_proto::worker::v1::RequestOpenCodeCatalog;
    use canterlot_worker::fault_injection::SessionProbe;

    let (mut hub, store) = ProtocolHub::start(Behavior {
        capabilities: vec!["opencode_catalog_v1".into()],
        ..Default::default()
    })
    .await;
    let probe = SessionProbe::default();
    probe.hold_optional_replies(true);
    hub.config.timers.heartbeat_ack = Duration::from_secs(2);
    let worker = Worker::new(hub.config.clone(), store).with_session_probe(probe.clone());
    let (stop, mut state, join) = start_worker(worker, hub.config.data_dir.join("runtime"));
    wait_state(&mut state, SessionState::Live).await;
    for _ in 0..2 {
        assert!(matches!(hub.event().await, Observed::Hello(..)));
    }
    let ids: Vec<_> = (0..9).map(|_| Uuid::now_v7().to_string()).collect();
    for id in &ids {
        send(
            &hub,
            Down::RequestOpencodeCatalog(RequestOpenCodeCatalog {
                request_id: id.clone(),
                ..Default::default()
            }),
        )
        .await;
    }
    assert_eq!(command_receipt(&mut hub).await, 1);
    probe.hold_optional_replies(false);
    timeout(Duration::from_secs(5), async {
        for (index, id) in ids.iter().enumerate() {
            loop {
                match hub.event().await {
                    Observed::Control(message) => match message.msg {
                        Some(Up::Heartbeat(_)) => continue,
                        Some(Up::OpencodeCatalog(reply)) => {
                            assert_eq!(&reply.request_id, id);
                            assert_eq!(
                                reply.error,
                                if index < 8 {
                                    "not_configured"
                                } else {
                                    "catalog_unavailable"
                                }
                            );
                            assert!(
                                reply.models.is_empty()
                                    && reply.providers.is_empty()
                                    && reply.local.is_none()
                            );
                            break;
                        }
                        _ => panic!("unexpected reply"),
                    },
                    _ => panic!("unexpected stream event"),
                }
            }
        }
    })
    .await
    .expect("all nine catalog replies");
    assert_eq!(command_receipt(&mut hub).await, 2);
    stop_worker(stop, join).await;
}

#[tokio::test]
async fn cumulative_ack_after_reconnect_covers_previous_unacknowledged_window() {
    // Весь журнал ушёл первым соединением. Прежняя запись хаба
    // завершилась уже после нового Hello.
    let (mut hub, store) = ProtocolHub::start(Behavior {
        range_ack: false,
        ..Default::default()
    })
    .await;
    hub.config.timers.range_ack = Duration::from_secs(10);
    hub.config.timers.heartbeat_ack = Duration::from_secs(3);
    let path = hub.config.data_dir.clone();
    let store = seed_backlog(store, &path, 2048, 0);
    let (stop, mut state, join) = start(hub.config.clone(), store);
    let mut previous = None;
    for replay in [false, true] {
        let control = loop {
            if let Observed::Hello(hello, _) = hub.event().await
                && hello.stream_kind == StreamKind::Control as i32
            {
                break hello;
            }
        };
        assert_ne!(previous.as_ref(), Some(&control.connection_id));
        previous = Some(control.connection_id);
        let journal_id = loop {
            if let Observed::Control(message) = hub.event().await
                && let Some(Up::CjRecords(batch)) = message.msg
            {
                assert_eq!(batch.records[0].seq, 1);
                break batch.journal_id;
            }
        };
        assert_eq!(journal_id, control.cj_journal_id);
        if replay {
            send(
                &hub,
                Down::CjAck(JournalRangeAck {
                    journal_id,
                    up_to_seq: 2048,
                }),
            )
            .await;
        } else {
            loop {
                if let Observed::Control(message) = hub.event().await
                    && let Some(Up::CjRecords(batch)) = message.msg
                    && batch.records.last().unwrap().seq == 2048
                {
                    break;
                }
            }
            hub.fail(tonic::Status::unavailable("reconnect")).await;
        }
    }
    live_without_backoff(&mut state).await;
    stop_worker(stop, join).await;
    let cursor = WorkerStore::open(&path).unwrap().cj_cursor().unwrap();
    assert_eq!(
        (cursor.last_seq, cursor.acked_seq_known_to_worker),
        (2048, 2048)
    );
}

#[derive(Clone, Default)]
struct Logs(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    fn capture(&self) -> tracing::subscriber::DefaultGuard {
        let sink = self.clone();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_env_filter("canterlot_worker::session=debug")
                .with_writer(move || sink.clone())
                .finish(),
        )
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

#[tokio::test]
async fn impossible_ack_never_reaches_the_shipping_cursor_or_store() {
    for up_to_seq in [1, u64::MAX] {
        let logs = Logs::default();
        let _capture = logs.capture();
        let (hub, hello, stop, mut state, join) = connected().await;
        send(
            &hub,
            Down::CjAck(JournalRangeAck {
                journal_id: hello.cj_journal_id,
                up_to_seq,
            }),
        )
        .await;
        wait_state(
            &mut state,
            SessionState::Backoff {
                last_error: ErrorKind::Protocol,
            },
        )
        .await;
        stop_worker(stop, join).await;
        let cursor = WorkerStore::open(&hub.config.data_dir)
            .unwrap()
            .cj_cursor()
            .unwrap();
        assert_eq!((cursor.last_seq, cursor.acked_seq_known_to_worker), (0, 0));
        let log = logs.text();
        assert!(log.contains("Protocol"));
        assert!(
            !log.contains("journal acknowledged"),
            "impossible ACK applied to shipping state"
        );
    }
}

#[derive(Default)]
struct HeldPoll {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl canterlot_worker::machine::limits::LimitsSource for HeldPoll {
    async fn poll(&self, provider: &str) -> Vec<canterlot_proto::worker::v1::LimitObservation> {
        assert_eq!(provider, "opencode");
        self.started.notify_one();
        self.release.notified().await;
        Vec::new()
    }

    async fn poll_idle(&self, _: &str) -> Vec<canterlot_proto::worker::v1::LimitObservation> {
        Vec::new()
    }
}

#[tokio::test]
async fn drain_ack_requires_current_scope_and_completed_poll() {
    use canterlot_proto::worker::v1::{GoLegacyDrain, GoLegacySuppression, PollLimits};
    use canterlot_worker::config::OpenCodeConfig;
    let (mut hub, store) = ProtocolHub::start(Behavior {
        capabilities: [
            "pilot_v1",
            "go_usage_poll_v1",
            "go_legacy_suppression_v1",
            "go_legacy_suppression_ack_v1",
        ]
        .map(String::from)
        .to_vec(),
        ..Default::default()
    })
    .await;
    let root = hub.config.data_dir.clone();
    hub.config.opencode = Some(OpenCodeConfig {
        executable: "/bin/false".into(),
        data_root: Some(root.join("synthetic-data")),
        owner_config: Some(root.join("synthetic-config")),
        account: "owner".into(),
        ..Default::default()
    });
    hub.config.timers.heartbeat_ack = Duration::from_secs(3);
    hub.config.timers.range_ack = Duration::from_secs(3);
    let source = std::sync::Arc::new(HeldPoll::default());
    let worker = Worker::new(hub.config.clone(), store).with_limits_source(source.clone());
    let (stop, mut state, join) = start_worker(worker, root.join("runtime"));
    wait_state(&mut state, SessionState::Live).await;
    let Observed::Hello(control, _) = hub.event().await else {
        panic!("missing hello")
    };
    assert!(matches!(hub.event().await, Observed::Hello(..)));
    send(
        &hub,
        Down::GoLegacySuppression(GoLegacySuppression {
            account: "owner".into(),
            suppressed: false,
        }),
    )
    .await;
    let valid = GoLegacyDrain {
        account: "owner".into(),
        connection_id: control.connection_id,
        request_id: Uuid::now_v7().to_string(),
        ..Default::default()
    };
    for invalid in [
        GoLegacyDrain {
            connection_id: Uuid::now_v7().to_string(),
            ..valid.clone()
        },
        GoLegacyDrain {
            account: "other".into(),
            ..valid.clone()
        },
        GoLegacyDrain {
            request_id: String::new(),
            ..valid.clone()
        },
        GoLegacyDrain {
            machine_shutdown: true,
            ..valid.clone()
        },
    ] {
        send(&hub, Down::GoLegacyDrain(invalid)).await;
    }
    send(
        &hub,
        Down::PollLimits(PollLimits {
            provider: "opencode".into(),
            account: "owner".into(),
            owner_refresh: false,
        }),
    )
    .await;
    timeout(Duration::from_secs(5), source.started.notified())
        .await
        .expect("unrelated drain must not suppress polling");
    for _ in 0..2 {
        send(&hub, Down::GoLegacyDrain(valid.clone())).await;
    }
    let command = cancel_command();
    let id = command.command_id.clone();
    send(&hub, Down::Command(command)).await;
    timeout(Duration::from_secs(5), async {
        let mut released = false;
        loop {
            let Observed::Control(message) = hub.event().await else { panic!("unexpected reconnect") };
            match message.msg {
                Some(Up::GoLegacySuppressionAck(ack)) => {
                    assert!(released, "premature drain ack");
                    assert_eq!(ack.request, Some(valid));
                    assert!(ack.worker_fence.is_empty());
                    break;
                }
                Some(Up::CjRecords(batch)) => {
                    assert!(matches!(batch.records[0].body.as_ref().and_then(|b| b.body.as_ref()), Some(Body::CommandStored(receipt)) if receipt.command_id == id));
                    released = true;
                    source.release.notify_one();
                }
                _ => {}
            }
        }
    }).await.expect("ACK after quiescence");
    stop_worker(stop, join).await;
}

#[tokio::test]
async fn control_and_data_failures_link_only_valid_correlation_and_local_sites() {
    let logs = Logs::default();
    let _capture = logs.capture();
    let (mut hub, hello, stop, mut state, join) = connected().await;
    let id = Uuid::now_v7().to_string();
    let mut status = tonic::Status::internal("private-driver-detail");
    status
        .metadata_mut()
        .insert("x-correlation-id", id.parse().unwrap());
    status
        .metadata_mut()
        .insert("x-error-site", "private-remote-site".parse().unwrap());
    hub.fail_data(status).await;
    timeout(Duration::from_secs(5), async {
        loop {
            if let Observed::Hello(retry, _) = hub.event().await {
                assert_eq!(retry.connection_id, hello.connection_id);
                assert_eq!(retry.stream_kind, StreamKind::Data as i32);
                break;
            }
        }
    })
    .await
    .expect("data reattach");
    wait_state(&mut state, SessionState::Live).await;
    let mut status = tonic::Status::internal("private-frame-detail");
    status
        .metadata_mut()
        .insert("x-correlation-id", "private-invalid-id".parse().unwrap());
    hub.fail(status).await;
    wait_backoff(&mut state).await;
    stop_worker(stop, join).await;
    let log = logs.text();
    assert!(!log.contains("private-"));
    assert!(
        log.lines()
            .any(|line| line.contains("data_receive") && line.contains(&id))
    );
    assert!(
        log.lines()
            .any(|line| line.contains("control_receive") && line.contains("Internal"))
    );
    assert!(log.contains(&hello.connection_id));
}

#[tokio::test]
async fn handshake_status_does_not_expose_unknown_message_in_log_or_error() {
    let logs = Logs::default();
    let _capture = logs.capture();
    let (hub, store) = ProtocolHub::start(Behavior {
        status: Some((tonic::Code::Unauthenticated, "private-handshake-detail")),
        ..Default::default()
    })
    .await;
    let (_stop, _, join) = start(hub.config.clone(), store);
    let error = timeout(Duration::from_secs(5), join)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Hub(tonic::Code::Unauthenticated));
    assert!(!format!("{error} {error:?}").contains("private-"));
    let log = logs.text();
    assert!(!log.contains("private-"));
    assert!(log.contains("control_open") || log.contains("control_hello_receive"));
}

#[tokio::test]
async fn protocol_diagnostics_identify_foreign_journal_without_logging_input() {
    let logs = Logs::default();
    let _capture = logs.capture();
    let (hub, hello, stop, mut state, join) = connected().await;
    send(
        &hub,
        Down::CjAck(JournalRangeAck {
            journal_id: "private-journal".into(),
            up_to_seq: 1,
        }),
    )
    .await;
    wait_backoff(&mut state).await;
    stop_worker(stop, join).await;
    let log = logs.text();
    assert!(!log.contains("private-"));
    assert!(
        log.lines()
            .any(|line| line.contains("cj_ack_journal") && line.contains(&hello.connection_id))
    );
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn login_overflow_refuses_start_and_keeps_cancellations_correlated() {
    use canterlot_proto::worker::v1::{CancelOpenCodeLogin, RequestOpenCodeLogin};
    use canterlot_worker::{config::OpenCodeConfig, fault_injection::SessionProbe};
    use std::os::unix::fs::PermissionsExt;
    let (mut hub, store) = ProtocolHub::start(Behavior {
        capabilities: vec!["opencode_login_v1".into()],
        ..Default::default()
    })
    .await;
    let root = hub.config.data_dir.clone();
    let exe = root.join("version-only");
    fs::write(&exe, "#!/bin/sh\nprintf '%s\\n' 'opencode v2.4.6'\n").unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    canterlot_worker::adapter::opencode::version::check(&exe, &[])
        .await
        .unwrap();
    hub.config.opencode = Some(OpenCodeConfig {
        executable: exe,
        data_root: Some(root.join("synthetic-data")),
        owner_config: Some(root.join("synthetic-config")),
        account: "owner".into(),
        ..Default::default()
    });
    let probe = SessionProbe::default();
    probe.hold_optional_replies(true);
    let worker = Worker::new(hub.config.clone(), store).with_session_probe(probe.clone());
    let (stop, mut state, join) = start_worker(worker, root.join("runtime"));
    wait_state(&mut state, SessionState::Live).await;
    let Observed::Hello(hello, _) = hub.event().await else {
        panic!("missing hello")
    };
    assert!(
        hello
            .optional_capabilities
            .iter()
            .any(|c| c == "opencode_login_v1")
    );
    assert!(matches!(hub.event().await, Observed::Hello(..)));
    let ids: Vec<_> = (0..10).map(|_| Uuid::now_v7().to_string()).collect();
    for (index, id) in ids.iter().enumerate() {
        let request_id = id.clone();
        let frame = if index == 8 {
            Down::RequestOpencodeLogin(RequestOpenCodeLogin { request_id })
        } else {
            Down::CancelOpencodeLogin(CancelOpenCodeLogin { request_id })
        };
        send(&hub, frame).await;
    }
    assert_eq!(command_receipt(&mut hub).await, 1);
    probe.hold_optional_replies(false);
    timeout(Duration::from_secs(3), async {
        for (index, id) in ids.iter().enumerate() {
            loop {
                let Observed::Control(message) = hub.event().await else {
                    panic!("unexpected reconnect")
                };
                match message.msg {
                    Some(Up::Heartbeat(_)) => continue,
                    Some(Up::OpencodeLogin(reply)) => {
                        assert_eq!(&reply.request_id, id);
                        if index == 8 {
                            assert_eq!(reply.state, "failed");
                            assert_eq!(reply.reason, "not_ready");
                        } else {
                            assert_eq!(reply.state, "cancelled");
                        }
                        assert!(reply.url.is_empty() && reply.user_code.is_empty());
                        break;
                    }
                    _ => panic!("unexpected reply"),
                }
            }
        }
    })
    .await
    .expect("missing correlated login result");
    assert_eq!(command_receipt(&mut hub).await, 2);
    stop_worker(stop, join).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn mcp_overflow_preserves_completed_reply_and_correlates_busy() {
    use canterlot_proto::worker::v1::McpConfigRequest;
    use canterlot_worker::fault_injection::SessionProbe;
    let (mut hub, store) = ProtocolHub::start(Behavior {
        capabilities: vec!["mcp_config_v1".into()],
        ..Default::default()
    })
    .await;
    let probe = SessionProbe::default();
    probe.hold_optional_replies(true);
    let worker = Worker::new(hub.config.clone(), store).with_session_probe(probe.clone());
    let (stop, mut state, join) = start_worker(worker, hub.config.data_dir.join("runtime"));
    wait_state(&mut state, SessionState::Live).await;
    for _ in 0..2 {
        assert!(matches!(hub.event().await, Observed::Hello(..)));
    }
    let ids: Vec<_> = (0..11).map(|_| Uuid::now_v7().to_string()).collect();
    for id in &ids {
        // Пустое имя отвергается до доступа к файлам.
        send(
            &hub,
            Down::McpConfig(McpConfigRequest {
                request_id: id.clone(),
                ..Default::default()
            }),
        )
        .await;
    }
    assert_eq!(command_receipt(&mut hub).await, 1);
    probe.hold_optional_replies(false);
    let mut seen = std::collections::HashSet::new();
    timeout(Duration::from_secs(5), async {
        while seen.len() < ids.len() {
            let Observed::Control(message) = hub.event().await else {
                panic!("unexpected reconnect")
            };
            if let Some(Up::McpConfigResult(reply)) = message.msg {
                let index = ids.iter().position(|id| *id == reply.request_id).unwrap();
                assert!(seen.insert(index));
                assert_eq!(
                    reply.code,
                    if index < 9 {
                        "invalid_arguments"
                    } else {
                        "busy"
                    }
                );
            }
        }
    })
    .await
    .expect("MCP reply lost");
    stop_worker(stop, join).await;
}

#[tokio::test]
async fn zero_sj_ack_cannot_register_a_foreign_journal_or_the_cj() {
    for use_cj in [false, true] {
        let (mut hub, control, stop, mut state, join) = connected().await;
        let journal_id = if use_cj {
            control.cj_journal_id
        } else {
            Uuid::now_v7().to_string()
        };
        hub.send_data(DataDown {
            msg: Some(data_down::Msg::SjAck(JournalRangeAck {
                journal_id,
                up_to_seq: 0,
            })),
        })
        .await;
        let hello = timeout(Duration::from_secs(5), async {
            loop {
                if let Observed::Hello(hello, _) = hub.event().await {
                    break hello;
                }
            }
        })
        .await
        .expect("foreign zero ACK must reset data");
        assert_eq!(hello.stream_kind, StreamKind::Data as i32);
        assert_eq!(hello.connection_id, control.connection_id);
        wait_state(&mut state, SessionState::Live).await;
        assert_eq!(command_receipt(&mut hub).await, 1);
        stop_worker(stop, join).await;
    }
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn full_file_queues_refuse_only_the_excess_requests_and_keep_control_live() {
    use canterlot_proto::worker::v1::{
        ProbePath, ProjectInstructionsRequest, WriteOwnerInstructions, path_probe,
    };
    use canterlot_worker::{fault_injection::SessionProbe, machine::probe::MAX_CONCURRENT_PROBES};
    let (mut hub, store) = ProtocolHub::start(Behavior {
        capabilities: vec!["instructions_write_v1".into(), "path_probe_v1".into()],
        ..Default::default()
    })
    .await;
    let probe = SessionProbe::default();
    probe.hold_file_operations(true);
    let worker = Worker::new(hub.config.clone(), store).with_session_probe(probe.clone());
    let (stop, mut state, join) = start_worker(worker, hub.config.data_dir.join("runtime"));
    wait_state(&mut state, SessionState::Live).await;
    for _ in 0..2 {
        assert!(matches!(hub.event().await, Observed::Hello(..)));
    }
    // Неизвестный вид, пустая операция и пустой путь исключают доступ к файлам.
    let mut pending = std::collections::HashSet::new();
    let mut refused = std::collections::HashSet::new();
    for (kind, count) in [
        ("owner", 8),
        ("project", 8),
        ("probe", MAX_CONCURRENT_PROBES),
    ] {
        for i in 0..=count {
            let request_id = Uuid::now_v7().to_string();
            let set = if i == count {
                &mut refused
            } else {
                &mut pending
            };
            assert!(set.insert((kind, request_id.clone())));
            let request = match kind {
                "owner" => Down::WriteOwner(WriteOwnerInstructions {
                    request_id,
                    kind: "unknown".into(),
                    ..Default::default()
                }),
                "project" => Down::ProjectInstructions(ProjectInstructionsRequest {
                    request_id,
                    ..Default::default()
                }),
                _ => Down::ProbePath(ProbePath {
                    request_id,
                    ..Default::default()
                }),
            };
            send(&hub, request).await;
        }
    }
    for (busy, waiting) in [(true, refused), (false, pending)] {
        if !busy {
            probe.hold_file_operations(false);
        }
        let mut waiting = waiting;
        timeout(Duration::from_secs(5), async {
            while !waiting.is_empty() {
                let Observed::Control(message) = hub.event().await else {
                    panic!("unexpected reconnect")
                };
                let (kind, id) = match message.msg {
                    Some(Up::Heartbeat(_)) => continue,
                    Some(Up::OwnerWrite(reply)) => {
                        assert!(!reply.ok && reply.path.is_empty());
                        assert_eq!(reply.code, if busy { "busy" } else { "invalid" });
                        ("owner", reply.request_id)
                    }
                    Some(Up::ProjectInstructions(reply)) => {
                        assert!(reply.files.is_empty() && reply.root.is_empty());
                        assert_eq!(reply.code, if busy { "busy" } else { "invalid" });
                        ("project", reply.request_id)
                    }
                    Some(Up::PathProbe(reply)) => {
                        match reply.outcome {
                            Some(path_probe::Outcome::Error(error)) if busy => {
                                assert_eq!(error.reason, "busy")
                            }
                            Some(path_probe::Outcome::NotAllowed(_)) if !busy => {}
                            _ => panic!("unexpected probe result"),
                        }
                        ("probe", reply.request_id)
                    }
                    _ => panic!("unexpected control reply"),
                };
                assert!(waiting.remove(&(kind, id)));
            }
        })
        .await
        .expect("missing correlated file reply");
        assert_eq!(command_receipt(&mut hub).await, if busy { 1 } else { 2 });
    }
    stop_worker(stop, join).await;
}
