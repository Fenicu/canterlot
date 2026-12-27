use super::*;
use crate::store::NativeInputObservation;
use canterlot_proto::worker::v1::StopExecution;
use std::io::Write as _;

fn journal_dir(f: &Fixture, name: &str) -> std::path::PathBuf {
    f._root.path().join("store").join(name)
}

fn segment(f: &Fixture, name: &str) -> std::path::PathBuf {
    journal_dir(f, name).join("seg-00000000000000000001.log")
}

fn tear(f: &Fixture, name: &str) {
    fs::OpenOptions::new()
        .append(true)
        .open(segment(f, name))
        .unwrap()
        .write_all(&[1, 2, 3])
        .unwrap();
}

async fn observe(f: &Fixture, offer: GoNativeInputDelivery) -> NativeInputObservation {
    f.manager.reconcile_native_input(f.witness(), offer).await
}

async fn issued() -> (Fixture, GoNativeInputDelivery) {
    let mut f = text_fixture().await;
    let offer = f.ready().await;
    f.deliver(offer.clone()).await;
    assert!(matches!(read_catalog_down(&mut f.peer).await,
        down::Msg::GoNativeInputDelivery(frame) if frame.offer_id == offer.offer_id));
    assert!(f.receipt().await.1);
    (f, offer)
}

#[tokio::test]
async fn g2_592_torn_receipts_keep_header_and_remain_unmodified() {
    let mut f = text_fixture().await;
    let offer = f.ready().await;
    f.queued_input(&offer).await;
    tear(&f, "receipts");
    let path = segment(&f, "receipts");
    let before = fs::read(&path).unwrap();
    let result = observe(&f, offer).await;
    assert_eq!(before, fs::read(path).unwrap());
    assert!(!journal_dir(&f, "receipts").join("truncated").exists());
    f.close().await;
    assert_eq!(result, Unknown);
}

#[tokio::test]
async fn g2_592_visible_loss_and_replaced_directories_are_not_a_cut() {
    let mut unsafe_cuts = Vec::new();
    for name in ["cj", "inbox", "receipts", "ownership"] {
        for fault in ["loss", "replacement", "torn"] {
            let mut f = text_fixture().await;
            let offer = f.ready().await;
            f.queued_input(&offer).await;
            let dir = journal_dir(&f, name);
            match fault {
                "loss" => {
                    let lost = dir.join("quarantine");
                    fs::create_dir_all(&lost).unwrap();
                    fs::write(lost.join("tail"), b"lost").unwrap();
                }
                "replacement" => {
                    let old = dir.with_extension("old");
                    fs::rename(&dir, &old).unwrap();
                    fs::create_dir(&dir).unwrap();
                    for entry in fs::read_dir(old).unwrap() {
                        let entry = entry.unwrap();
                        if entry.file_type().unwrap().is_file() {
                            fs::copy(entry.path(), dir.join(entry.file_name())).unwrap();
                        }
                    }
                }
                _ => tear(&f, name),
            }
            if observe(&f, offer).await != Unknown {
                unsafe_cuts.push((name, fault));
            }
            f.close().await;
        }
    }
    assert!(unsafe_cuts.is_empty(), "{unsafe_cuts:?}");
}

#[tokio::test]
async fn g2_592_clean_receipt_prefix_disagrees_with_writer() {
    let mut f = text_fixture().await;
    let offer = f.ready().await;
    f.queued_input(&offer).await;
    let path = segment(&f, "receipts");
    let len = fs::metadata(&path).unwrap().len();
    f.store_pending().await;
    assert!(fs::metadata(&path).unwrap().len() > len);
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(len)
        .unwrap();
    let result = observe(&f, offer).await;
    f.close().await;
    assert_eq!(result, Unknown);
}

#[tokio::test]
async fn g2_592_reconstructed_receipt_cannot_exclude_an_older_write() {
    let mut f = text_fixture().await;
    let path = segment(&f, "receipts");
    let len = fs::metadata(&path).unwrap().len();
    let first = f.ready().await;
    f.deliver(first).await;
    assert!(matches!(
        read_catalog_down(&mut f.peer).await,
        down::Msg::GoNativeInputDelivery(_)
    ));
    assert!(f.receipt().await.1);
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(len)
        .unwrap();
    let mut f = partial_write::reopen(f).await;
    let admission = f
        .store
        .call(|slot| {
            Ok(open(slot)?
                .activate_native_go_local_opt_in(
                    crate::store::NativeGoLocalOptInAuthorized::for_test(),
                )?
                .admission()
                .unwrap())
        })
        .await
        .unwrap();
    f.control = f.manager.native_hub_link(Uuid::now_v7(), Some(admission));
    assert!(matches!(f.receipt().await, (Some(_), false)));
    let next = f.ready().await;
    f.queued_input(&next).await;
    let result = observe(&f, next).await;
    f.close().await;
    assert_eq!(result, Unknown);
}

async fn rewrite(f: &Fixture) {
    let other = input_control_test_commands(Uuid::now_v7(), true).0;
    f.store
        .call(move |slot| {
            let store = open(slot)?;
            assert!(matches!(
                store.accept_command(&other)?,
                crate::store::Accept::Stored { .. }
            ));
            assert_eq!(store.forget_receipts(&[other.execution_id], "")?, 1);
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn g2_592_healthy_receipt_rewrite_keeps_pending_cut() {
    let mut f = text_fixture().await;
    let offer = f.ready().await;
    f.queued_input(&offer).await;
    f.store_pending().await;
    rewrite(&f).await;
    assert_eq!(
        observe(&f, offer).await,
        PreIpc {
            cj: f.cursor().await,
            sj: f.journal,
            inbox_seq: f.receipt().await.0,
        }
    );
    f.close().await;
}

#[tokio::test]
async fn g2_592_rewrite_cannot_erase_prior_loss() {
    let mut f = text_fixture().await;
    let offer = f.ready().await;
    f.queued_input(&offer).await;
    let lost = journal_dir(&f, "receipts").join("quarantine");
    fs::create_dir_all(&lost).unwrap();
    fs::write(lost.join("tail"), b"lost").unwrap();
    rewrite(&f).await;
    let result = observe(&f, offer).await;
    f.close().await;
    assert_eq!(result, Unknown);
}

#[tokio::test]
async fn g2_592_existing_reservation_after_partial_write_is_not_exclusive() {
    let (mut f, capacity) = partial_write::bounded_fixture().await;
    let first = f.ready().await;
    partial_write::revoke_during_write(&mut f, capacity, &first).await;
    let receipt = f.receipt().await;
    f.peer = relink(&mut f.actor, f.journal).await;
    let next = f.ready().await;
    assert_ne!(first.offer_id, next.offer_id);
    assert_eq!(first.command, next.command);
    assert!(
        matches!(partial_write::send_and_read(&mut f, next.clone()).await,
        down::Msg::GoNativeInputDelivery(frame) if frame.offer_id == next.offer_id)
    );
    assert_eq!(receipt, f.receipt().await);
    let result = observe(&f, next).await;
    f.close().await;
    assert_eq!(result, Unknown);
}

#[tokio::test]
async fn g2_592_reserved_input_still_defers_to_pending_manual_controls() {
    for kind in ["cancel", "withdraw", "stop"] {
        let (mut f, offer) = issued().await;
        let mut control = input_control_test_commands(f.actor.id, kind == "cancel").1;
        match &mut control.kind {
            _ if kind == "stop" => {
                control.kind = Some(Kind::StopExecution(StopExecution { force: false }))
            }
            Some(Kind::CancelInput(c)) => c.target_command_id.clone_from(&f.input.command_id),
            Some(Kind::WithdrawInput(c)) => c.target_command_id.clone_from(&f.input.command_id),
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
        let result = observe(&f, offer).await;
        assert!(f.actor.read_replay().await.unwrap().contains(&control));
        assert!(f.no_frame());
        f.close().await;
        assert_eq!(result, PendingControl, "{kind}");
    }
}

#[tokio::test]
async fn g2_592_handoff_does_not_override_store_or_actor_uncertainty() {
    let mut unsafe_cuts = Vec::new();
    for case in [
        "terminal",
        "transmitted",
        "shutdown",
        "cancel_lost",
        "torn",
        "replacement",
        "actor",
        "old",
    ] {
        let (mut f, mut offer) = issued().await;
        let command = f.input.clone();
        match case {
            "shutdown" => f
                .manager
                .shared
                .machine_shutdown
                .store(true, Ordering::SeqCst),
            "torn" => tear(&f, "receipts"),
            "actor" => {
                f.manager.shared.actors.lock().unwrap().remove(&f.actor.id);
            }
            "replacement" => {
                let prior = f.control.dispatch.as_ref().unwrap();
                f.control = f
                    .manager
                    .native_hub_link(prior.connection_id, Some(prior.admission));
            }
            "old" => {
                offer = f.ready().await;
                f.queued_input(&offer).await;
            }
            _ => {
                f.store
                    .call(move |slot| {
                        let store = open(slot)?;
                        match case {
                            "terminal" => store
                                .mark_terminal(&command.command_id, command.dispatch_attempt)?,
                            "transmitted" => store.note_transmitted(&command.command_id)?,
                            "cancel_lost" => store.settle_native_input_controls(
                                &command.execution_id,
                                command.execution_generation,
                                vec![Body::CancelLost(InputCancelLost {
                                    command_id: command.command_id,
                                    dispatch_attempt: command.dispatch_attempt,
                                    reason: "too_late".into(),
                                })],
                            )?,
                            _ => unreachable!(),
                        }
                        Ok(())
                    })
                    .await
                    .unwrap()
            }
        }
        if observe(&f, offer).await != Unknown {
            unsafe_cuts.push(case);
        }
        f.close().await;
    }
    assert!(unsafe_cuts.is_empty(), "{unsafe_cuts:?}");
}

#[tokio::test]
async fn g2_592_same_hello_replacement_before_actor_cleanup_is_unknown() {
    let mut f = text_fixture().await;
    let offer = f.ready().await;
    f.control.try_input_delivery(offer.clone(), true);
    let prior = f.control.dispatch.as_ref().unwrap();
    f.control = f
        .manager
        .native_hub_link(prior.connection_id, Some(prior.admission));
    let result = observe(&f, offer).await;
    f.close().await;
    assert_eq!(result, Unknown);
}

#[tokio::test]
async fn g2_592_actor_cleans_revoked_offer_before_next_probe() {
    let mut f = text_fixture().await;
    let offer = f.ready().await;
    f.control.try_input_delivery(offer.clone(), true);
    let witness = f.witness();
    let prior = f.control.dispatch.as_ref().unwrap();
    f.control = f
        .manager
        .native_hub_link(prior.connection_id, Some(prior.admission));
    let request = f.correlation();
    let (tx, _rx) = mpsc::channel(1);
    f.control.try_probe(request.clone(), &tx);
    timeout(BOUND, async {
        tokio::select! {
            result = f.actor.main_loop() => panic!("actor exited: {result:?}"),
            frame = read_catalog_down(&mut f.peer) => assert_eq!(frame, down::Msg::GoNativeInputProbe(request)),
        }
    }).await.unwrap();
    assert!(f.manager.native_input_witness(f.actor.id).is_none());
    assert_eq!(
        f.manager.reconcile_native_input(witness, offer).await,
        Unknown
    );
    assert_eq!(f.receipt().await, (None, false));
    assert!(f.no_frame());
    f.close().await;
}
