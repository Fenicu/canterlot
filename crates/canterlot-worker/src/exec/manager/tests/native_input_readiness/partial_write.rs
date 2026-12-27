use super::*;
use canterlot_proto::worker::v1::TextBlock;
use canterlot_proto::{
    limits::{IPC_MAX_MESSAGE_BYTES, MAX_INPUT_TEXT_BYTES},
    worker::ipc::{GoNativeDeliver, GoNativeInputDelivery as IpcDelivery},
};
use prost::Message as _;
use rustix::net::sockopt::{set_socket_send_buffer_size, socket_send_buffer_size};
use tokio::io::AsyncReadExt;

pub(super) async fn bounded_fixture() -> (Fixture, usize) {
    let mut fixture = Fixture::start().await;
    let Some(Kind::GoNativeInput(operation)) = fixture.input.kind.as_mut() else {
        unreachable!();
    };
    operation.input.as_mut().unwrap().content = vec![ContentBlock {
        block: Some(content_block::Block::Text(TextBlock {
            text: "x".repeat(MAX_INPUT_TEXT_BYTES / 2),
        })),
    }];
    let (worker, peer) = UnixStream::pair().unwrap();
    set_socket_send_buffer_size(&worker, 4096).unwrap();
    let capacity = socket_send_buffer_size(&worker).unwrap();
    fixture.peer = attach_pair(&mut fixture.actor, fixture.journal, worker, peer).await;
    (fixture, capacity)
}

pub(super) fn expected_delivery(offer: &GoNativeInputDelivery) -> down::Msg {
    let command = offer.command.as_ref().unwrap();
    let wrapper = IpcDelivery {
        correlation: offer.correlation.clone(),
        offer_id: offer.offer_id.clone(),
        delivery: Some(GoNativeDeliver {
            binding: crate::go_execution::native_command_binding(command).cloned(),
            deliver: Some(Deliver {
                command: Some(command.clone()),
                files: vec![],
            }),
        }),
    };
    assert!(valid_ipc_delivery(&wrapper));
    down::Msg::GoNativeInputDelivery(wrapper)
}

pub(super) async fn send_and_read(
    fixture: &mut Fixture,
    offer: GoNativeInputDelivery,
) -> down::Msg {
    fixture.control.try_input_delivery(offer, true);
    let native_probe::Ingress::Delivery(delivery) = fixture.ingress().await else {
        panic!("expected matching delivery ingress");
    };
    let (result, frame) = timeout(BOUND, async {
        tokio::join!(
            fixture.actor.on_offered_input(*delivery),
            read_catalog_down(&mut fixture.peer),
        )
    })
    .await
    .expect("complete wrapped frame");
    result.unwrap();
    frame
}

#[tokio::test]
async fn g2_543_live_control_completes_bounded_wrapped_input() {
    let (mut fixture, _) = bounded_fixture().await;
    let offer = fixture.ready().await;
    assert_eq!(fixture.receipt().await, (None, false));
    assert_eq!(
        send_and_read(&mut fixture, offer.clone()).await,
        expected_delivery(&offer)
    );
    let (seq, reserved) = fixture.receipt().await;
    assert!(seq.is_some() && reserved);
    assert_no_replay(&mut fixture, offer).await;
    fixture.close().await;
}

fn assert_socket_empty(peer: &UnixStream) {
    assert_eq!(
        rustix::io::read(peer, &mut [0_u8][..]),
        Err(rustix::io::Errno::AGAIN),
        "unexpected bytes or EOF on current IPC attachment"
    );
}

async fn assert_no_replay(fixture: &mut Fixture, offer: GoNativeInputDelivery) {
    fixture.control.try_input_delivery(offer, true);
    // Следующая проба проходит через ту же очередь. Повтор перед ней
    // обнаружится при чтении очереди или первого кадра.
    fixture.ready().await;
    assert_socket_empty(&fixture.peer);
}

pub(super) async fn reopen(mut fixture: Fixture) -> Fixture {
    let (config, path) = fixture.manager.shared.native_config.get().unwrap().clone();
    let admission = fixture.control.dispatch.as_ref().unwrap().admission;
    drop(fixture.actor);
    drop(fixture.control);
    fixture.manager.shutdown().await;
    fixture.store.close().await.unwrap();

    let root = fixture._root.path();
    let store = WorkerStore::open(&root.join("store")).unwrap();
    assert!(store.native_input_owner_current(&fixture.input, fixture.journal));
    fixture.store = StoreThread::new(store);
    let (relay, _rx) = mpsc::channel(1);
    fixture.manager = ExecutionManager::new_with_runtime_dir(
        ExecutionConfig::default(),
        fixture.store.client(),
        relay,
        Some(root.join("runtime")),
    );
    fixture.manager.set_native_config(config, path);
    fixture.control = fixture
        .manager
        .native_hub_link(Uuid::now_v7(), Some(admission));
    let Some(Kind::GoNativeInput(operation)) = &fixture.input.kind else {
        unreachable!()
    };
    catalog_execution(
        &fixture.manager.shared,
        fixture.input.execution_id.parse().unwrap(),
        operation
            .input
            .as_ref()
            .unwrap()
            .conversation_id
            .parse()
            .unwrap(),
        fixture.input.execution_generation,
    );
    fixture.actor = Fixture::registered_actor(root, &fixture.manager, &fixture.input);
    fixture.peer = relink(&mut fixture.actor, fixture.journal).await;
    fixture
}

pub(super) async fn revoke_during_write(
    fixture: &mut Fixture,
    capacity: usize,
    offer: &GoNativeInputDelivery,
) {
    let message = ControlToSupervisor {
        msg: Some(expected_delivery(offer)),
    };
    let payload = message.encode_to_vec();
    let mut expected = u32::try_from(payload.len()).unwrap().to_be_bytes().to_vec();
    expected.extend_from_slice(&payload);
    assert!(capacity < payload.len() && expected.len() <= IPC_MAX_MESSAGE_BYTES);
    assert_eq!(fixture.receipt().await, (None, false));

    fixture.control.try_input_delivery(offer.clone(), true);
    let native_probe::Ingress::Delivery(delivery) = fixture.ingress().await else {
        panic!("expected matching delivery ingress");
    };
    let prior = fixture.control.dispatch.as_ref().unwrap().clone();
    let mut prefix = [0; 16];
    let replacement = {
        let send = fixture.actor.on_offered_input(*delivery);
        tokio::pin!(send);
        // Писатель опрашивается первым, а чтение 16 байт не может освободить
        // место для целого сообщения. До отзыва остальную очередь не читаем.
        timeout(BOUND, async {
            tokio::select! {
                biased;
                result = &mut send => panic!("write ended before prefix barrier: {result:?}"),
                result = fixture.peer.read_exact(&mut prefix) => result.unwrap(),
            }
        })
        .await
        .expect("partial write prefix");
        assert_eq!(prefix, expected[..prefix.len()]);
        let receipt = fixture
            .store
            .client()
            .call({
                let command = fixture.input.clone();
                move |slot| {
                    Ok(open(slot)?
                        .native_handoff_reserved(&command.command_id, command.dispatch_attempt))
                }
            })
            .await
            .unwrap();
        assert!(
            receipt,
            "handoff reservation must precede the observed bytes"
        );
        let replacement = fixture
            .manager
            .native_hub_link(prior.connection_id, Some(prior.admission));
        assert!(!prior.is_live());
        assert!(!prior.same_link(replacement.dispatch.as_ref().unwrap()));
        timeout(BOUND, send)
            .await
            .expect("revoked write must return")
            .unwrap();
        replacement
    };

    assert!(fixture.actor.link.is_none());
    assert!(fixture.actor.native_probe.is_none());
    let probe = fixture.correlation();
    assert!(
        !fixture
            .actor
            .send(down::Msg::GoNativeInputProbe(probe))
            .await
    );
    fixture.control = replacement;
    let mut bytes = prefix.to_vec();
    timeout(BOUND, fixture.peer.read_to_end(&mut bytes))
        .await
        .expect("retired IPC must reach EOF")
        .unwrap();
    assert!(
        bytes.len() < expected.len(),
        "revoked write completed the frame"
    );
    assert_eq!(
        bytes,
        expected[..bytes.len()],
        "retired stream contains a non-prefix"
    );
}

#[tokio::test]
async fn g2_543_control_replacement_retires_partial_input_and_requires_fresh_offer() {
    let (mut fixture, capacity) = bounded_fixture().await;
    let offer = fixture.ready().await;
    revoke_during_write(&mut fixture, capacity, &offer).await;
    let reserved = fixture.receipt().await;
    assert!(reserved.0.is_some() && reserved.1);
    fixture.peer = relink(&mut fixture.actor, fixture.journal).await;
    fixture.control.try_input_delivery(offer.clone(), true);
    assert_socket_empty(&fixture.peer);
    assert_eq!(fixture.receipt().await, reserved);

    fixture.ready().await;
    let mut fixture = timeout(BOUND, reopen(fixture)).await.expect("store reopen");
    assert_eq!(fixture.receipt().await, reserved);
    let replay = fixture.actor.read_replay().await.unwrap();
    assert!(replay.contains(&fixture.input));
    assert!(
        fixture
            .manager
            .shared
            .execution_replay_message(fixture.input.clone())
            .is_none()
    );
    fixture.control.try_input_delivery(offer.clone(), true);
    let fresh = fixture.ready().await;
    assert_ne!(fresh.offer_id, offer.offer_id);
    fixture.control.try_input_delivery(offer, true);
    assert_socket_empty(&fixture.peer);
    assert_eq!(
        send_and_read(&mut fixture, fresh.clone()).await,
        expected_delivery(&fresh)
    );
    assert_eq!(fixture.receipt().await, reserved);

    assert_no_replay(&mut fixture, fresh).await;
    fixture.close().await;
}
