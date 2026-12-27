use super::*;
use native_input_readiness::InputDecision::{self, Intent, Prevented, Unknown};

fn request(
    f: &Fixture,
    delivery: &ipc::GoNativeInputDelivery,
) -> (Control, tokio::sync::oneshot::Receiver<InputDecision>) {
    let (reply, result) = tokio::sync::oneshot::channel();
    (
        Control::ReconcileNativeInput {
            attachment: f.conn_id,
            journal: f.supervisor.sj.journal_id(),
            delivery: Box::new(delivery.clone()),
            reply,
        },
        result,
    )
}

async fn decide(f: &mut Fixture, delivery: &ipc::GoNativeInputDelivery) -> InputDecision {
    let (control, mut result) = request(f, delivery);
    f.supervisor.on_control(control).await.unwrap();
    result.try_recv().unwrap()
}

fn prevented(f: &Fixture, observed: Option<&ipc::GoNativeInputDelivery>) -> InputDecision {
    Prevented {
        journal: f.supervisor.sj.journal_id(),
        through: f.supervisor.sj.last_seq(),
        observed_frame: observed.map(|d| native_go::fingerprint(d.delivery.as_ref().unwrap())),
    }
}

fn intent(f: &Fixture, seq: u64) -> InputDecision {
    Intent {
        journal: f.supervisor.sj.journal_id(),
        seq,
    }
}

async fn offered() -> (Fixture, ipc::GoNativeInputDelivery) {
    let mut f = Fixture::new();
    let s = &mut f.supervisor;
    s.sj = Sj::create(&s.exec_dir).unwrap();
    s.record(Body::JournalOpened(JournalOpened {
        execution_id: s.spec.execution_id.to_string(),
        generation: s.spec.generation,
        supervisor_protocol_version: IPC_PROTOCOL_VERSION,
    }))
    .unwrap();
    let mut f = start_readiness_fixture(f).await;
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
            msg: Some(Down::GoNativeInputDelivery(delivery.clone())),
        },
    ))
    .unwrap();
    observe_empty(&f, through);
    assert_eq!(decide(&mut f, &delivery).await, prevented(&f, None));
    assert_eq!(decide(&mut f, &delivery).await, Unknown);
    f.supervisor
        .on_control(rx.try_recv().unwrap())
        .await
        .unwrap();
    assert_eq!(
        delivery_status(&mut f, &delivery),
        Status::DeliveryStale as i32
    );
    observe_empty(&f, through);
    let mut next = delivery.clone();
    attach_offer(&mut f, &mut next).await;
    assert_ne!(next.offer_id, delivery.offer_id);
    assert_eq!(outcomes(&mut f), (0, 0, 0), "queued after observation");
}

#[tokio::test]
async fn g2_589_prevention_fences_verified_frame() {
    let (mut f, delivery) = offered().await;
    let through = f.supervisor.sj.last_seq();
    f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
    let result =
        native_input_readiness::native_input_prepared(&mut f.supervisor.input_readiness).await;
    assert!(result.result.is_ok());
    observe_empty(&f, through);
    let (tx, mut rx) = mpsc::channel(1);
    let (control, mut reply) = request(&f, &delivery);
    tx.try_send(control).unwrap();
    f.supervisor
        .finish_native_input_preparation(result, &mut rx)
        .await
        .unwrap();
    assert_eq!(reply.try_recv().unwrap(), prevented(&f, Some(&delivery)));
    assert!(f.replies.try_recv().is_err());
    observe_empty(&f, through);
    assert_eq!(outcomes(&mut f), (0, 0, 0), "verified after observation");
}

#[tokio::test]
async fn g2_589_intent_before_first_byte_survives_shipping_failure() {
    let (mut f, delivery) = offered().await;
    f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
    let seq = f.supervisor.sj.next_seq();
    f.supervisor.sj.enable_ship(0);
    f.supervisor.sj.fail_reads = true;
    assert!(
        prepare_input(&mut f)
            .await
            .is_err_and(|e| e.is_storage_failure())
    );
    assert_eq!(decide(&mut f, &delivery).await, intent(&f, seq));
    f.supervisor.sj.fail_reads = false;
    assert!(f.replies.try_recv().is_err());
    assert_eq!(outcomes(&mut f), (1, 0, 0));
}

#[tokio::test]
async fn g2_589_eligible_delivery_and_replay_prompt_once() {
    let (mut f, delivery) = offered().await;
    f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
    let seq = f.supervisor.sj.next_seq();
    prepare_input(&mut f).await.unwrap();
    assert_eq!(decide(&mut f, &delivery).await, intent(&f, seq));
    assert_eq!(f.ack(), "accepted_for_gate");
    f.send(Down::GoNativeInputDelivery(delivery)).await;
    assert_eq!(f.ack(), "duplicate");
    assert_eq!(outcomes(&mut f), (1, 1, 1));
}

async fn prompt_once(f: &mut Fixture, delivery: &ipc::GoNativeInputDelivery) {
    prepare_input(f).await.unwrap();
    assert_eq!(f.ack(), "accepted_for_gate");
    f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
    assert_eq!(f.ack(), "duplicate");
    assert_eq!(outcomes(f), (1, 1, 1));
    assert_eq!(key_open_count(&f.key_watch), 0);
}

#[tokio::test]
async fn g2_589_retirement_drops_suspended_verification_and_allows_fresh_offer() {
    use std::{future::Future as _, task::Poll};
    let (mut f, old) = offered().await;
    let (resume, gate) = tokio::sync::oneshot::channel();
    f.supervisor.input_readiness.before_verification = Some(gate);
    f.send(Down::GoNativeInputDelivery(old.clone())).await;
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
    f.send(Down::GoNativeInputDelivery(old.clone())).await;
    assert_eq!(decide(&mut f, &old).await, prevented(&f, Some(&old)));
    assert!(resume.send(()).is_err());
    let mut next = old.clone();
    attach_offer(&mut f, &mut next).await;
    assert_ne!(next.offer_id, old.offer_id);
    assert_eq!(decide(&mut f, &old).await, Unknown);
    f.send(Down::GoNativeInputDelivery(old.clone())).await;
    assert_eq!(delivery_status(&mut f, &old), Status::DeliveryStale as i32);
    f.send(Down::GoNativeInputDelivery(next.clone())).await;
    assert_eq!(decide(&mut f, &old).await, Unknown);
    prompt_once(&mut f, &next).await;
    assert_eq!(decide(&mut f, &old).await, Unknown);
}

#[tokio::test]
async fn g2_589_old_completion_cannot_consume_successor_preparation() {
    for failed in [false, true] {
        let (mut f, old) = offered().await;
        if failed {
            let (sender, gate) = tokio::sync::oneshot::channel();
            f.supervisor.input_readiness.before_verification = Some(gate);
            drop(sender);
        }
        f.send(Down::GoNativeInputDelivery(old.clone())).await;
        let result =
            native_input_readiness::native_input_prepared(&mut f.supervisor.input_readiness).await;
        assert_eq!(result.result.is_err(), failed);
        assert_eq!(decide(&mut f, &old).await, prevented(&f, Some(&old)));
        let mut independent = wrap_input(&f);
        attach_offer(&mut f, &mut independent).await;
        let expected = independent.correlation.as_ref().unwrap().command_id.clone();
        f.send(Down::GoNativeInputDelivery(independent.clone()))
            .await;
        f.supervisor.on_native_input_prepared(result).await.unwrap();
        assert!(f.replies.try_recv().is_err());
        assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
        prompt_once(&mut f, &independent).await;
        assert_eq!(
            f.effects.lock().unwrap().transmit_calls[0].to_string(),
            expected
        );
    }
}

fn changed(delivery: &ipc::GoNativeInputDelivery, field: &str) -> ipc::GoNativeInputDelivery {
    let mut other = delivery.clone();
    let probe = other.correlation.as_mut().unwrap();
    let frame = other.delivery.as_mut().unwrap();
    let command = frame.deliver.as_mut().unwrap().command.as_mut().unwrap();
    let Some(Kind::GoNativeInput(operation)) = &mut command.kind else {
        unreachable!()
    };
    let input = operation.input.as_mut().unwrap();
    let id = Uuid::new_v4().to_string();
    match field {
        "offer" => other.offer_id = id,
        "request" => probe.request_id = id,
        "command" => {
            probe.command_id = id.clone();
            command.command_id = id;
        }
        "execution" => {
            probe.execution_id = id.clone();
            command.execution_id = id;
        }
        "generation" => {
            probe.execution_generation += 1;
            command.execution_generation += 1;
        }
        "attempt" => {
            probe.dispatch_attempt += 1;
            command.dispatch_attempt += 1;
        }
        "conversation" => input.conversation_id = id,
        "input" => input.input_id = id,
        "text" => {
            input.content[0].block = Some(content_block::Block::Text(TextBlock {
                text: "other".into(),
            }))
        }
        "settings" => input.settings = Some(SettingsOverride::default()),
        "binding" => {
            frame.binding.as_mut().unwrap().account_revision += 1;
            operation.binding.clone_from(&frame.binding);
        }
        _ => unreachable!(),
    }
    assert!(canterlot_proto::go_native_input_readiness::valid_ipc_delivery(&other));
    other
}

#[tokio::test]
async fn g2_589_wrong_scope_or_frame_never_revokes_the_current_offer() {
    let (mut f, delivery) = offered().await;
    for preparing in [false, true] {
        if preparing {
            f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
        }
        for field in [
            "offer",
            "request",
            "command",
            "execution",
            "generation",
            "attempt",
            "conversation",
            "settings",
            "binding",
            "input",
            "text",
        ] {
            if !preparing && matches!(field, "input" | "text") {
                // До разбора кадра тело в предложении отсутствует.
                continue;
            }
            assert_eq!(
                decide(&mut f, &changed(&delivery, field)).await,
                Unknown,
                "{field}"
            );
        }
        let id = f.conn_id;
        let journal = f.supervisor.sj.journal_id();
        for (attachment, sj) in [(id + 1, journal), (id, Uuid::nil()), (id, Uuid::new_v4())] {
            assert_eq!(
                f.supervisor
                    .reconcile_native_input(attachment, sj, &delivery),
                Unknown
            );
        }
    }
    prompt_once(&mut f, &delivery).await;
    assert_eq!(decide(&mut f, &changed(&delivery, "text")).await, Unknown);
}

#[tokio::test]
async fn g2_589_conflicting_delivery_cannot_prove_prevention() {
    let (mut f, delivery) = offered().await;
    f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
    let other = changed(&delivery, "text");
    f.send(Down::GoNativeInputDelivery(other.clone())).await;
    assert_eq!(f.ack(), "invalid");
    assert_eq!(decide(&mut f, &other).await, Unknown);
    assert_eq!(decide(&mut f, &delivery).await, Unknown);
    prompt_once(&mut f, &delivery).await;
}

#[tokio::test]
async fn g2_589_replaced_attachment_epoch_or_offer_is_not_prevention() {
    for replacement in ["attach", "reconnect", "adapter", "probe"] {
        let (mut f, old) = offered().await;
        let (request, mut result) = request(&f, &old);
        match replacement {
            "attach" | "reconnect" => {
                if replacement == "attach" {
                    assert!(f.attach_next().await.received.is_empty());
                } else {
                    f.reconnect().await;
                }
                assert!(matches!(
                    f.replies.try_recv().unwrap().msg,
                    Some(up::Msg::CliStarted(_))
                ));
            }
            "adapter" => {
                f.effects.lock().unwrap().native_input_epoch += 1;
                assert_eq!(decide(&mut f, &old).await, Unknown);
            }
            "probe" => {}
            _ => unreachable!(),
        }
        let mut fresh = old.clone();
        attach_offer(&mut f, &mut fresh).await;
        f.supervisor.on_control(request).await.unwrap();
        assert_eq!(result.try_recv().unwrap(), Unknown);
        assert_eq!(decide(&mut f, &old).await, Unknown);
        f.send(Down::GoNativeInputDelivery(old.clone())).await;
        assert_eq!(delivery_status(&mut f, &old), Status::DeliveryStale as i32);
        f.send(Down::GoNativeInputDelivery(fresh.clone())).await;
        prompt_once(&mut f, &fresh).await;
    }
}

fn cancel(probe: &GoNativeInputProbe) -> Down {
    Down::Cancel(CancelInput {
        target_command_id: probe.command_id.clone(),
        target_dispatch_attempt: probe.dispatch_attempt,
    })
}

#[tokio::test]
async fn g2_589_manual_controls_keep_priority_and_tombstones() {
    for action in ["cancel", "withdraw", "stop", "cancel_after"] {
        let (mut f, delivery) = offered().await;
        let probe = delivery.correlation.as_ref().unwrap();
        f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
        let result =
            native_input_readiness::native_input_prepared(&mut f.supervisor.input_readiness).await;
        assert!(result.result.is_ok());
        let message = match action {
            "withdraw" => Down::Withdraw(canterlot_proto::worker::v1::WithdrawInput {
                target_command_id: probe.command_id.clone(),
                target_dispatch_attempt: probe.dispatch_attempt,
            }),
            "stop" => Down::Stop(ipc::StopRequest::default()),
            _ => cancel(probe),
        };
        let (tx, mut rx) = mpsc::channel(2);
        let (recovery, mut reply) = request(&f, &delivery);
        let expected = prevented(&f, Some(&delivery));
        let manual = Control::Message(f.conn_id, ControlToSupervisor { msg: Some(message) });
        let after = action == "cancel_after";
        let controls = if after {
            [recovery, manual]
        } else {
            [manual, recovery]
        };
        for control in controls {
            tx.try_send(control).unwrap();
        }
        f.supervisor
            .finish_native_input_preparation(result, &mut rx)
            .await
            .unwrap();
        assert_eq!(
            reply.try_recv().unwrap(),
            if after { expected } else { Unknown }
        );
        assert_eq!(decide(&mut f, &delivery).await, Unknown);
        if action != "stop" {
            assert_eq!(
                probe_reply(&mut f, probe.clone()).await.status,
                Status::ProbeStale as i32
            );
        }
        let bodies = shipped_bodies(&mut f.supervisor);
        assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
        assert!(
            !bodies
                .iter()
                .any(|b| matches!(b, Body::TransmissionStarted(_) | Body::InputAccepted(_)))
        );
        if action != "stop" {
            assert_eq!(
                bodies
                    .iter()
                    .filter(|b| match b {
                        Body::CancelWon(c) =>
                            action != "withdraw" && c.command_id == probe.command_id,
                        Body::InputWithdrawn(w) =>
                            action == "withdraw" && w.command_id == probe.command_id,
                        _ => false,
                    })
                    .count(),
                1
            );
        }
    }
}

#[tokio::test]
async fn g2_589_intent_without_acceptance_survives_cancel_and_replay() {
    let (mut f, delivery) = offered().await;
    f.effects.lock().unwrap().transmit_queued = true;
    f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
    let seq = f.supervisor.sj.next_seq();
    prepare_input(&mut f).await.unwrap();
    assert_eq!(f.ack(), "accepted_for_gate");
    let probe = delivery.correlation.as_ref().unwrap();
    f.send(cancel(probe)).await;
    assert_eq!(decide(&mut f, &delivery).await, intent(&f, seq));
    f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
    assert_eq!(f.ack(), "duplicate");
    assert_eq!(
        probe_reply(&mut f, probe.clone()).await.status,
        Status::ProbeStale as i32
    );
    let records = shipped_bodies(&mut f.supervisor);
    assert!(
        records
            .iter()
            .any(|b| matches!(b, Body::CancelLost(c) if c.command_id == probe.command_id))
    );
    assert!(
        !records
            .iter()
            .any(|b| matches!(b, Body::InputAccepted(_) | Body::CancelWon(_)))
    );
    assert_eq!(f.effects.lock().unwrap().transmit_calls.len(), 1);
}

#[tokio::test]
async fn g2_589_ambiguous_failed_intent_never_proves_prevention() {
    let (mut f, delivery) = offered().await;
    f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
    set_sj_writable(&f.supervisor.exec_dir, false);
    let result = prepare_input(&mut f).await;
    set_sj_writable(&f.supervisor.exec_dir, true);
    assert!(result.is_err_and(|e| e.is_storage_failure()));
    assert_eq!(decide(&mut f, &delivery).await, Unknown);
    // Намерение осталось в очереди записи и может лечь на диск позже.
    f.supervisor.sj.flush().unwrap();
    assert_eq!(decide(&mut f, &delivery).await, Unknown);
    assert_eq!(outcomes(&mut f), (1, 0, 0));
}

#[tokio::test]
async fn g2_589_missing_changed_or_reopened_journal_never_proves_prevention() {
    for fault in [
        "missing",
        "replacement",
        "reopen",
        "loss",
        "pending",
        "closed",
        "intent",
        "truncated_tail",
    ] {
        let (mut f, delivery) = offered().await;
        let s = &mut f.supervisor;
        let journal = s.sj.journal_id();
        let path = s.exec_dir.join("sj");
        match fault {
            "missing" | "replacement" => {
                std::fs::rename(&path, s.exec_dir.join("moved")).unwrap();
                if fault == "replacement" {
                    let replacement = Sj::create(&s.exec_dir).unwrap();
                    assert_ne!(replacement.journal_id(), journal);
                }
            }
            "reopen" => {
                let scratch = tempfile::tempdir().unwrap();
                s.sj = Sj::create(scratch.path()).unwrap();
                s.sj = Sj::create(&s.exec_dir).unwrap();
                assert_eq!(s.sj.journal_id(), journal);
            }
            "loss" => std::fs::write(path.join("truncated"), b"1").unwrap(),
            "pending" => {
                s.record(Body::PhaseChanged(Default::default())).unwrap();
            }
            "closed" => {
                s.record(Body::JournalClosed(Default::default())).unwrap();
                s.sj.flush().unwrap();
            }
            "intent" => {
                let probe = delivery.correlation.as_ref().unwrap();
                s.journal_input_intent((
                    Uuid::parse_str(&probe.command_id).unwrap(),
                    probe.dispatch_attempt,
                ))
                .unwrap();
            }
            "truncated_tail" => {
                use std::io::Write;
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(sj_segment(&s.exec_dir))
                    .unwrap()
                    .write_all(&[1, 2, 3])
                    .unwrap();
            }
            _ => unreachable!(),
        }
        assert_eq!(decide(&mut f, &delivery).await, Unknown, "{fault}");
        assert!(f.effects.lock().unwrap().transmit_calls.is_empty());
    }
}

#[tokio::test]
async fn g2_589_lost_reply_cannot_reconstitute_the_fence() {
    let (mut f, delivery) = offered().await;
    let (control, reply) = request(&f, &delivery);
    drop(reply);
    f.supervisor.on_control(control).await.unwrap();
    assert_eq!(decide(&mut f, &delivery).await, Unknown);
    f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
    assert_eq!(
        delivery_status(&mut f, &delivery),
        Status::DeliveryStale as i32
    );
    assert_eq!(outcomes(&mut f), (0, 0, 0));
}

#[tokio::test]
async fn g2_589_adapter_priority_invalidates_verification_before_control() {
    let (mut f, delivery) = offered().await;
    f.send(Down::GoNativeInputDelivery(delivery.clone())).await;
    let result =
        native_input_readiness::native_input_prepared(&mut f.supervisor.input_readiness).await;
    assert!(result.result.is_ok());
    for phase in [Phase::Generating, Phase::AwaitingInput] {
        f.effects
            .lock()
            .unwrap()
            .ready_events
            .push_back(AdapterEvent::Phase {
                phase,
                tool_name: None,
                summary: None,
            });
    }
    let (tx, mut rx) = mpsc::channel(1);
    let (request, mut reply) = request(&f, &delivery);
    tx.try_send(request).unwrap();
    f.supervisor
        .finish_native_input_preparation(result, &mut rx)
        .await
        .unwrap();
    assert_eq!(reply.try_recv().unwrap(), Unknown);
    let mut fresh = delivery.clone();
    attach_offer(&mut f, &mut fresh).await;
    assert_ne!(fresh.offer_id, delivery.offer_id);
    assert_eq!(outcomes(&mut f), (0, 0, 0));
}

#[tokio::test]
async fn g2_589_cut_covers_durable_progress_without_changing_the_journal() {
    let (mut f, delivery) = offered().await;
    let previous = f.supervisor.sj.last_seq();
    f.supervisor
        .record(Body::PhaseChanged(Default::default()))
        .unwrap();
    f.supervisor.sj.flush().unwrap();
    let journal = f.supervisor.sj.journal_id();
    let through = previous + 1;
    assert_eq!(
        decide(&mut f, &delivery).await,
        Prevented {
            journal,
            through,
            observed_frame: None
        }
    );
    observe_empty(&f, through);
    assert_eq!(f.supervisor.sj.acked_seq(), 0);
    assert_eq!(f.supervisor.native_go.effective.as_ref(), Some(&f.binding));
    assert_eq!(outcomes(&mut f), (0, 0, 0));
}
