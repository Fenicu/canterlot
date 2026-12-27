use super::*;
use canterlot_proto::worker::v1::TextBlock;

async fn text_fixture() -> Fixture {
    let mut fixture = Fixture::start().await;
    let Some(Kind::GoNativeInput(operation)) = fixture.input.kind.as_mut() else {
        unreachable!()
    };
    operation.input.as_mut().unwrap().content = vec![ContentBlock {
        block: Some(content_block::Block::Text(TextBlock {
            text: "Synthetic input".into(),
        })),
    }];
    fixture
}

async fn delayed_delivery(stored: bool, replace: bool) {
    let mut fixture = text_fixture().await;
    let offer = fixture.ready().await;
    fixture.control.try_input_delivery(offer.clone(), true);

    // Актор ещё не достал конверт из очереди. Воспроизводим границу
    // выдачи допуска до и после записи, но до резервирования IPC.
    let dispatch = fixture.control.dispatch.as_ref().unwrap().for_input_offer();
    if stored {
        admit_test_input_offer(&fixture.store, &dispatch, &fixture.input, fixture.journal).await;
    }
    let before = fixture.receipt().await;
    assert_eq!((before.0.is_some(), before.1), (stored, false));
    if replace {
        let prior = fixture.control.dispatch.as_ref().unwrap();
        fixture.control = fixture
            .manager
            .native_hub_link(prior.connection_id, Some(prior.admission));
    }
    let command = fixture.input.clone();
    fixture
        .store
        .call(move |slot| {
            let store = open(slot)?;
            assert!(!store.native_handoff_reserved(&command.command_id, command.dispatch_attempt));
            dispatch.revoke();
            Ok(())
        })
        .await
        .unwrap();

    let native_probe::Ingress::Delivery(delayed) = fixture.ingress().await else {
        panic!("expected queued delivery");
    };
    fixture.actor.on_offered_input(*delayed).await.unwrap();
    let after = fixture.receipt().await;
    let quiet = fixture.no_frame();
    fixture.close().await;
    assert_eq!(
        (after, quiet),
        (before, true),
        "delayed delivery escaped retirement"
    );
}

#[tokio::test]
async fn g2_584_retirement_before_storage_fences_queued_input() {
    delayed_delivery(false, false).await;
}

#[tokio::test]
async fn g2_584_retirement_after_storage_fences_queued_duplicate() {
    delayed_delivery(true, false).await;
}

#[tokio::test]
async fn g2_584_same_hello_replacement_fences_queued_input() {
    delayed_delivery(false, true).await;
    delayed_delivery(true, true).await;
}

#[tokio::test]
async fn g2_584_current_text_offer_writes_once() {
    let mut fixture = text_fixture().await;
    let offer = fixture.ready().await;
    fixture.deliver(offer.clone()).await;
    let down::Msg::GoNativeInputDelivery(frame) = read_catalog_down(&mut fixture.peer).await else {
        panic!("expected wrapped delivery");
    };
    assert!(valid_ipc_delivery(&frame));
    assert_eq!(frame.offer_id, offer.offer_id);
    assert_eq!(frame.correlation, offer.correlation);
    assert_eq!(
        frame.delivery.unwrap().deliver.unwrap().command,
        offer.command
    );
    assert!(fixture.receipt().await.1);
    fixture.control.try_input_delivery(offer, true);
    fixture.ready().await;
    assert!(fixture.no_frame());
    fixture.close().await;
}
