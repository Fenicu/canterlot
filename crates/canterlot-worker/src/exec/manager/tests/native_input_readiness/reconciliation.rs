mod continuity;
mod transport;

use super::*;
use crate::store::{NativeInputIssuance, NativeInputObservation};
use crate::{exec::NativeInputWitness, store::NativeInputObservation::*};
use canterlot_proto::worker::v1::TextBlock;
use prost::Message as _;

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

    let witness = fixture.witness();
    if stored {
        fixture.store_pending().await;
    }
    let before = fixture.receipt().await;
    assert_eq!((before.0.is_some(), before.1), (stored, false));
    if replace {
        let prior = fixture.control.dispatch.as_ref().unwrap();
        fixture.control = fixture
            .manager
            .native_hub_link(prior.connection_id, Some(prior.admission));
    }
    let cursor = fixture.cursor().await;
    assert_eq!(
        fixture
            .manager
            .reconcile_native_input(witness.clone(), offer.clone())
            .await,
        if replace {
            Unknown
        } else {
            PreIpc {
                cj: cursor.clone(),
                sj: fixture.journal,
                inbox_seq: before.0,
                issuance: fixture.issuance(&offer),
            }
        }
    );
    assert_eq!(
        fixture
            .manager
            .reconcile_native_input(witness, offer.clone())
            .await,
        Unknown
    );
    fixture.control.try_input_delivery(offer, true);
    let native_probe::Ingress::Delivery(delayed) = fixture.ingress().await else {
        panic!("expected queued delivery");
    };
    fixture.actor.on_offered_input(*delayed).await.unwrap();
    let after = fixture.receipt().await;
    let quiet = fixture.no_frame();
    assert_eq!(fixture.cursor().await, cursor);
    if stored {
        assert!(
            fixture
                .actor
                .read_replay()
                .await
                .unwrap()
                .contains(&fixture.input)
        );
        assert!(
            fixture
                .manager
                .shared
                .execution_replay_message(fixture.input.clone())
                .is_none()
        );
    }
    fixture.ready().await;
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

impl Fixture {
    fn issuance(&self, offer: &GoNativeInputDelivery) -> Box<NativeInputIssuance> {
        let down::Msg::GoNativeInputDelivery(frame) = partial_write::expected_delivery(offer)
        else {
            unreachable!()
        };
        let delivery = frame.delivery.unwrap();
        Box::new(NativeInputIssuance {
            probe: offer.correlation.clone().unwrap(),
            offer_id: offer.offer_id.clone(),
            attachment_epoch: self.actor.attachment_epoch,
            command_digest: Sha256::digest(offer.command.as_ref().unwrap().encode_to_vec())
                .to_vec(),
            binding_digest: Sha256::digest(delivery.binding.as_ref().unwrap().encode_to_vec())
                .to_vec(),
            delivery_digest: Sha256::digest(delivery.encode_to_vec()).to_vec(),
        })
    }

    async fn candidate(&self, offer: &GoNativeInputDelivery) -> NativeInputObservation {
        let (seq, reserved) = self.receipt().await;
        assert!(reserved);
        RequiresSupervisor {
            cj: self.cursor().await,
            sj: self.journal,
            inbox_seq: seq.unwrap(),
            issuance: self.issuance(offer),
        }
    }

    fn witness(&self) -> NativeInputWitness {
        self.manager
            .native_input_witness(self.actor.id)
            .expect("observed delivery")
    }

    async fn store_pending(&self) {
        let sibling = self.control.dispatch.as_ref().unwrap().for_input_offer();
        admit_test_input_offer(&self.store, &sibling, &self.input, self.journal).await;
        sibling.revoke();
    }

    async fn cursor(&self) -> canterlot_proto::worker::v1::JournalCursor {
        self.store
            .call(|slot| Ok(open(slot)?.cj_cursor()?))
            .await
            .unwrap()
    }

    async fn queued_input(
        &mut self,
        wrapper: &GoNativeInputDelivery,
    ) -> native_probe::OfferedInput {
        self.control.try_input_delivery(wrapper.clone(), true);
        let native_probe::Ingress::Delivery(delivery) = self.ingress().await else {
            panic!("expected matching delivery");
        };
        *delivery
    }
}

#[derive(Clone, Copy)]
enum Cut {
    BeforeAdmission,
    BeforeReservation,
    AfterReservation,
}

async fn paused_input(cut: Cut, replace: bool) {
    let mut f = text_fixture().await;
    let offer = f.ready().await;
    let delayed = f.queued_input(&offer).await;
    let witness = f.witness();
    // Ещё одна копия уже в очереди до первого обращения к хранилищу.
    f.control.try_input_delivery(offer.clone(), true);
    let (reached, entered) = oneshot::channel();
    let (resume, wait) = oneshot::channel();
    let shared = &f.manager.shared;
    let barrier = match cut {
        Cut::BeforeAdmission => &shared.native_receipt_barrier,
        Cut::BeforeReservation => &shared.native_preparation_barrier,
        Cut::AfterReservation => &shared.native_handoff_barrier,
    };
    *barrier.lock().unwrap() = Some((reached, wait));
    let (result, observed) = timeout(BOUND, async {
        tokio::join!(f.actor.on_offered_input(delayed), async {
            entered.await.unwrap();
            if replace {
                let prior = f.control.dispatch.as_ref().unwrap();
                f.control = f
                    .manager
                    .native_hub_link(prior.connection_id, Some(prior.admission));
            }
            let observation = f
                .manager
                .reconcile_native_input(witness, offer.clone())
                .await;
            resume.send(()).unwrap();
            observation
        })
    })
    .await
    .expect("paused delivery");
    result.unwrap();
    let native_probe::Ingress::Delivery(copy) = f.ingress().await else {
        panic!("queued copy")
    };
    f.actor.on_offered_input(*copy).await.unwrap();
    let (seq, handed) = f.receipt().await;
    assert_eq!(seq.is_some(), !matches!(cut, Cut::BeforeAdmission));
    assert_eq!(handed, matches!(cut, Cut::AfterReservation));
    assert_eq!(
        observed,
        if replace {
            Unknown
        } else if handed {
            f.candidate(&offer).await
        } else {
            PreIpc {
                cj: f.cursor().await,
                sj: f.journal,
                inbox_seq: seq,
                issuance: f.issuance(&offer),
            }
        }
    );
    assert!(f.no_frame());
    f.close().await;
}

#[tokio::test]
async fn g2_584_store_order_fences_suspended_admission_and_reservation() {
    for replace in [false, true] {
        paused_input(Cut::BeforeAdmission, replace).await;
        paused_input(Cut::BeforeReservation, replace).await;
        paused_input(Cut::AfterReservation, replace).await;
    }
}

#[tokio::test]
async fn g2_584_sibling_revocation_and_old_ack_cannot_retire_successor() {
    for replace in [false, true] {
        let mut f = text_fixture().await;
        let old = f.ready().await;
        assert!(f.manager.native_input_witness(f.actor.id).is_none());
        let stale = f.queued_input(&old).await;
        let first = f.witness();
        if replace {
            let prior = f.control.dispatch.as_ref().unwrap();
            f.control = f
                .manager
                .native_hub_link(prior.connection_id, Some(prior.admission));
        }
        let fresh = f.ready().await;
        let current = f.queued_input(&fresh).await;
        f.store_pending().await;
        let second = f.witness();
        let mut wrong_id = fresh.clone();
        wrong_id.offer_id = Uuid::now_v7().to_string();
        let mut wrong_request = fresh.clone();
        wrong_request.correlation.as_mut().unwrap().request_id = Uuid::now_v7().to_string();
        let mut wrong_text = fresh.clone();
        change_text(&mut wrong_text);
        for (witness, wrapper) in [
            (first.clone(), old.clone()),
            (first, fresh.clone()),
            (second.clone(), wrong_id),
            (second.clone(), wrong_request),
            (second, wrong_text),
        ] {
            assert_eq!(
                f.manager.reconcile_native_input(witness, wrapper).await,
                Unknown
            );
        }
        f.actor.on_offered_input(stale).await.unwrap();
        assert!(f.no_frame());
        f.actor.on_offered_input(current).await.unwrap();
        let down::Msg::GoNativeInputDelivery(frame) = read_catalog_down(&mut f.peer).await else {
            panic!("successor delivery")
        };
        assert_eq!(frame.offer_id, fresh.offer_id);
        assert!(f.no_frame());
        assert_eq!(
            f.manager
                .reconcile_native_input(f.witness(), fresh.clone())
                .await,
            f.candidate(&fresh).await
        );
        f.close().await;
    }
}

fn change_text(wrapper: &mut GoNativeInputDelivery) {
    let Some(Kind::GoNativeInput(operation)) = wrapper.command.as_mut().unwrap().kind.as_mut()
    else {
        unreachable!()
    };
    operation.input.as_mut().unwrap().content[0].block =
        Some(content_block::Block::Text(TextBlock {
            text: "Other input".into(),
        }));
}

#[tokio::test]
async fn g2_584_conflicting_alias_cannot_choose_a_body_or_prove_prevention() {
    let mut f = text_fixture().await;
    let offer = f.ready().await;
    let delayed = f.queued_input(&offer).await;
    let witness = f.witness();
    let mut alias = offer.clone();
    change_text(&mut alias);
    f.control.try_input_delivery(alias, true);
    assert_eq!(
        f.manager.reconcile_native_input(witness, offer).await,
        Unknown
    );
    f.actor.on_offered_input(delayed).await.unwrap();
    assert_eq!(f.receipt().await, (None, false));
    assert!(f.no_frame());
    f.close().await;
}

#[tokio::test]
async fn g2_584_pending_manual_controls_keep_their_receipts_and_priority() {
    use canterlot_proto::worker::v1::StopExecution;
    for kind in ["cancel", "withdraw", "stop"] {
        let mut f = text_fixture().await;
        let offer = f.ready().await;
        let delayed = f.queued_input(&offer).await;
        f.store_pending().await;
        let mut control = input_control_test_commands(f.actor.id, kind == "cancel").1;
        match &mut control.kind {
            _ if kind == "stop" => {
                control.kind = Some(Kind::StopExecution(StopExecution { force: false }))
            }
            Some(Kind::CancelInput(request)) => {
                request.target_command_id.clone_from(&f.input.command_id)
            }
            Some(Kind::WithdrawInput(request)) => {
                request.target_command_id.clone_from(&f.input.command_id)
            }
            _ => unreachable!(),
        }
        let pending = control.clone();
        f.store
            .call(move |slot| {
                assert!(matches!(
                    open(slot)?.accept_command(&pending)?,
                    crate::store::Accept::Stored { .. }
                ));
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(
            f.manager.reconcile_native_input(f.witness(), offer).await,
            PendingControl
        );
        f.actor.on_offered_input(delayed).await.unwrap();
        assert!(f.no_frame());
        assert!(f.actor.read_replay().await.unwrap().contains(&control));
        f.actor.on_command(control).await.unwrap();
        if kind == "stop" {
            assert!(matches!(
                read_catalog_down(&mut f.peer).await,
                down::Msg::Stop(_)
            ));
        } else {
            let target = f.input.command_id.clone();
            assert_eq!(
                f.store
                    .call(move |slot| Ok(open(slot)?.input_control_outcome(
                        &target,
                        1,
                        kind == "cancel"
                    )?))
                    .await
                    .unwrap(),
                Some(true)
            );
        }
        assert!(!f.receipt().await.1);
        f.close().await;
    }
}

#[tokio::test]
async fn g2_584_ambiguous_store_and_missing_lineage_never_prove_prevention() {
    for case in [
        "reopen",
        "tombstone",
        "restore",
        "sealed",
        "journal",
        "different_body",
        "other_command",
    ] {
        let mut f = text_fixture().await;
        if case == "journal" {
            f.peer = relink(&mut f.actor, Uuid::now_v7()).await;
        }
        let offer = f.ready().await;
        let delayed = f.queued_input(&offer).await;
        let witness = f.witness();
        let command = f.input.clone();
        match case {
            "reopen" => {
                f.store_pending().await;
                let before = f.receipt().await;
                f = partial_write::reopen(f).await;
                assert_eq!(f.receipt().await, before);
                assert!(f.actor.read_replay().await.unwrap().contains(&command));
            }
            "tombstone" => f
                .store
                .call(move |slot| {
                    open(slot)?.mark_terminal(&command.command_id, command.dispatch_attempt)?;
                    Ok(())
                })
                .await
                .unwrap(),
            "restore" => fs::write(
                f._root.path().join("store/hub.toml"),
                format!(
                    "restore_generation = {{ version = 4, uuid = \"{}\" }}\n",
                    Uuid::now_v7()
                ),
            )
            .unwrap(),
            "sealed" => f
                .store
                .call(|slot| {
                    open(slot)?
                        .resolve_cj_truncation(canterlot_journal::TruncationDecision::Seal, 0)?;
                    Ok(())
                })
                .await
                .unwrap(),
            "different_body" | "other_command" => {
                let mut other = offer.clone();
                if case == "different_body" {
                    change_text(&mut other);
                } else {
                    other.command.as_mut().unwrap().command_id = Uuid::now_v7().to_string();
                }
                let dispatch = f.control.dispatch.as_ref().unwrap().for_input_offer();
                admit_test_input_offer(&f.store, &dispatch, &other.command.unwrap(), f.journal)
                    .await;
                dispatch.revoke();
            }
            "journal" => {}
            _ => unreachable!(),
        }
        assert_eq!(
            f.manager.reconcile_native_input(witness, offer).await,
            Unknown,
            "{case}"
        );
        f.actor.on_offered_input(delayed).await.unwrap();
        assert!(!f.receipt().await.1 && f.no_frame());
        f.close().await;
    }
}

#[tokio::test]
async fn g2_584_partial_frame_needs_supervisor_even_after_retirement() {
    use tokio::io::AsyncReadExt;
    let (mut f, capacity) = partial_write::bounded_fixture().await;
    let offer = f.ready().await;
    let delayed = f.queued_input(&offer).await;
    let witness = f.witness();
    let mut prefix = [0; 16];
    timeout(BOUND, async {
        let send = f.actor.on_offered_input(delayed);
        tokio::pin!(send);
        tokio::select! {
            biased;
            result = &mut send => panic!("write ended before prefix: {result:?}"),
            result = f.peer.read_exact(&mut prefix) => result.unwrap(),
        };
        let length = u32::from_be_bytes(prefix[..4].try_into().unwrap()) as usize;
        assert!(length > capacity);
        assert_eq!(
            f.manager.reconcile_native_input(witness, offer).await,
            Unknown
        );
        send.await.unwrap();
        let mut frame = prefix.to_vec();
        f.peer.read_to_end(&mut frame).await.unwrap();
        assert!(frame.len() < length + 4);
    })
    .await
    .expect("retirement during bounded IPC write");
    assert!(f.actor.link.is_none());
    assert!(f.receipt().await.1);
    f.close().await;
}

#[tokio::test]
async fn g2_584_delayed_delivery_reply_does_not_consume_successor() {
    let mut f = text_fixture().await;
    let old = f.ready().await;
    f.deliver(old.clone()).await;
    assert!(matches!(
        read_catalog_down(&mut f.peer).await,
        down::Msg::GoNativeInputDelivery(_)
    ));
    write_catalog_up(
        &mut f.peer,
        up::Msg::GoNativeInputReadinessReply(GoNativeInputReadinessReply {
            go_native_input_reconcile_v1: None,
            correlation: old.correlation.clone(),
            offer_id: old.offer_id.clone(),
            status: GoNativeInputReadinessStatus::DeliveryStale as i32,
        }),
    )
    .await;
    let Some(Up::ProbeReply(original, reply, permit)) =
        timeout(BOUND, recv_up(&mut f.actor.link)).await.unwrap()
    else {
        panic!("matching old reply")
    };
    drop(permit);
    assert_eq!(
        f.manager
            .reconcile_native_input(f.witness(), old.clone())
            .await,
        f.candidate(&old).await
    );
    let reserved = f.receipt().await;
    let next = f.ready().await;
    f.actor.on_native_probe_reply(original, reply);
    f.deliver(next.clone()).await;
    assert!(matches!(read_catalog_down(&mut f.peer).await,
        down::Msg::GoNativeInputDelivery(frame) if frame.offer_id == next.offer_id));
    assert_eq!(f.receipt().await, reserved);
    assert!(f.no_frame());
    f.close().await;
}
