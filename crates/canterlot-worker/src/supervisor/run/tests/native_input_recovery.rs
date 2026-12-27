use super::*;

async fn offered() -> (Fixture, ipc::GoNativeInputDelivery) {
    let mut f = readiness_fixture().await;
    let mut delivery = wrap_input(&f);
    attach_offer(&mut f, &mut delivery).await;
    f.supervisor.sj.flush().unwrap();
    (f, delivery)
}

fn outcomes(f: &mut Fixture) -> (usize, usize, usize) {
    let records = shipped_bodies(&mut f.supervisor);
    let intents = records
        .iter()
        .filter(|body| matches!(body, Body::TransmissionStarted(_)))
        .count();
    let accepted = records
        .iter()
        .filter(|body| matches!(body, Body::InputAccepted(_)))
        .count();
    (
        intents,
        f.effects.lock().unwrap().transmit_calls.len(),
        accepted,
    )
}

// Кандидат на доказательство до отзыва предложения. Оба наблюдения
// правдивы даже при полном кадре в очереди или законченной проверке.
fn observe_empty(f: &Fixture, through: u64) {
    assert!(f.supervisor.received_table().is_empty());
    assert_eq!(f.supervisor.sj.last_seq(), through);
    assert_eq!(f.supervisor.sj.next_seq(), through + 1);
    assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
}

#[tokio::test]
async fn g2_589_prevention_fences_complete_queued_frame() {
    let (mut f, delivery) = offered().await;
    let through = f.supervisor.sj.last_seq();
    let (tx, mut rx) = mpsc::channel(1);
    tx.try_send(Control::Message(
        f.conn_id,
        ControlToSupervisor {
            msg: Some(Down::GoNativeInputDelivery(delivery)),
        },
    ))
    .unwrap();
    observe_empty(&f, through);
    f.supervisor
        .on_control(rx.try_recv().unwrap())
        .await
        .unwrap();
    prepare_input(&mut f).await.unwrap();
    assert_eq!(outcomes(&mut f), (0, 0, 0), "queued after observation");
}

#[tokio::test]
async fn g2_589_prevention_fences_verified_frame() {
    let (mut f, delivery) = offered().await;
    let through = f.supervisor.sj.last_seq();
    f.send(Down::GoNativeInputDelivery(delivery)).await;
    let result =
        native_input_readiness::native_input_prepared(&mut f.supervisor.input_readiness).await;
    assert!(result.is_ok());
    observe_empty(&f, through);
    f.supervisor.on_native_input_prepared(result).await.unwrap();
    assert_eq!(outcomes(&mut f), (0, 0, 0), "verified after observation");
}

#[tokio::test]
async fn g2_589_intent_before_first_byte_survives_shipping_failure() {
    let (mut f, delivery) = offered().await;
    f.send(Down::GoNativeInputDelivery(delivery)).await;
    f.supervisor.sj.enable_ship(0);
    f.supervisor.sj.fail_reads = true;
    assert!(
        prepare_input(&mut f)
            .await
            .is_err_and(|e| e.is_storage_failure())
    );
    f.supervisor.sj.fail_reads = false;
    assert!(f.replies.try_recv().is_err());
    assert_eq!(outcomes(&mut f), (1, 0, 0));
}

#[tokio::test]
async fn g2_589_eligible_delivery_and_replay_prompt_once() {
    let (mut f, delivery) = offered().await;
    f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
    prepare_input(&mut f).await.unwrap();
    assert_eq!(f.ack(), "accepted_for_gate");
    f.send(Down::GoNativeInputDelivery(delivery)).await;
    assert_eq!(f.ack(), "duplicate");
    assert_eq!(outcomes(&mut f), (1, 1, 1));
}
