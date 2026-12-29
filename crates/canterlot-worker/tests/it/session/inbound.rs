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
