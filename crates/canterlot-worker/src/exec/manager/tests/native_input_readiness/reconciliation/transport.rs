use super::*;
use canterlot_proto::{
    go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1, release::ReleaseGates,
};

const ENABLED: ReleaseGates = ReleaseGates::tests_with_go_native_execution();

fn capabilities() -> Vec<String> {
    [
        IPC_CAP_GO_NATIVE_EXECUTION_V1,
        CAPABILITY_GO_NATIVE_INPUT_READY_V1,
        CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1,
        IPC_CAP_SHUTDOWN_STOP,
    ]
    .map(str::to_owned)
    .into()
}

async fn attach(f: &mut Fixture, gates: ReleaseGates, caps: Vec<String>) -> Option<bool> {
    f.manager.set_release_gates(gates);
    f.manager.set_input_reconciliation_for_tests(gates);
    attach_current(f, caps).await
}

async fn attach_current(f: &mut Fixture, caps: Vec<String>) -> Option<bool> {
    let path = f._root.path().join("synthetic.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let secret = b"synthetic-attach";
    let (linked, (peer, flag)) = tokio::join!(
        spawn::connect_attach_negotiated(
            &path,
            secret,
            f.actor.id,
            1,
            Some(std::process::id()),
            None,
            f.manager.shared.input_reconciliation_gates(true)
        ),
        async {
            let (mut client, _) = listener.accept().await.unwrap();
            let down::Msg::Attach(request) = read_catalog_down(&mut client).await else {
                panic!("expected attach");
            };
            assert!(request.secret == secret);
            assert_eq!(request.execution_id, f.actor.id.to_string());
            write_catalog_up(
                &mut client,
                up::Msg::Attached(Attached {
                    sj_journal_id: f.journal.to_string(),
                    last_sj_seq: 7,
                    acked_sj_seq: 3,
                    ipc_capabilities: caps,
                    ..Default::default()
                }),
            )
            .await;
            (client, request.go_native_input_reconcile_v1)
        }
    );
    let (linked, offered) = linked.unwrap();
    linked.write.writable().await.unwrap();
    f.actor.relink_negotiated(linked, offered);
    f.peer = peer;
    flag
}

async fn probe(f: &mut Fixture, flag: Option<bool>) -> Option<GoNativeInputDelivery> {
    let (tx, mut rx) = mpsc::channel(1);
    let correlation = f.correlation();
    f.control
        .try_reconcilable_probe(
            correlation.clone(),
            &tx,
            &capabilities(),
            &capabilities(),
            NativeHubLink::input_deadline(),
        )
        .await;
    let native_probe::Ingress::Probe(request) = f.ingress().await else {
        panic!("probe not admitted");
    };
    f.actor.on_native_probe(request);
    assert_eq!(
        read_catalog_down(&mut f.peer).await,
        down::Msg::GoNativeInputProbe(correlation.clone())
    );
    let reply = GoNativeInputReadinessReply {
        correlation: Some(correlation.clone()),
        status: GoNativeInputReadinessStatus::ProbeReady as i32,
        offer_id: Uuid::now_v7().to_string(),
        go_native_input_reconcile_v1: flag,
    };
    write_catalog_up(
        &mut f.peer,
        up::Msg::GoNativeInputReadinessReply(reply.clone()),
    )
    .await;
    // Маркер после ответа отличает отбрасывание в читателе от задержки.
    write_catalog_up(&mut f.peer, up::Msg::CliStarted(Default::default())).await;
    loop {
        match timeout(BOUND, recv_up(&mut f.actor.link)).await.unwrap() {
            Some(Up::ProbeReply(original, observed, _permit)) => {
                f.actor.on_native_probe_reply(original, observed)
            }
            Some(Up::Msg(up::Msg::CliStarted(_))) => break,
            _ => panic!("unexpected IPC event"),
        }
    }
    let control_up::Msg::GoNativeInputReadinessReply(relayed) = rx.try_recv().ok()?.msg? else {
        panic!("unexpected Control event")
    };
    assert_eq!(relayed, reply);
    Some(GoNativeInputDelivery {
        correlation: Some(correlation),
        offer_id: reply.offer_id,
        command: Some(f.input.clone()),
    })
}

#[tokio::test]
async fn g2_597_explicit_attach() {
    let mut f = text_fixture().await;
    let flag = attach(&mut f, ENABLED, capabilities()).await;
    f.close().await;
    assert_eq!(flag, Some(true));
}

#[tokio::test]
async fn g2_597_negotiated_ready_is_relayed() {
    let mut f = text_fixture().await;
    attach(&mut f, ENABLED, capabilities()).await;
    let ready = probe(&mut f, Some(true)).await;
    f.close().await;
    assert!(
        ready.is_some(),
        "negotiated Ready disappeared before the IPC marker"
    );
}

#[tokio::test]
async fn g2_597_release_ignores_unsolicited_flag() {
    let mut f = text_fixture().await;
    assert_eq!(
        attach(&mut f, ReleaseGates::RELEASE, capabilities()).await,
        None
    );
    assert!(probe(&mut f, Some(true)).await.is_none());
    assert!(probe(&mut f, None).await.is_some());
    f.close().await;
}

use canterlot_proto::worker::{
    ipc::GoNativeInputReconcileReply as IpcReply,
    v1::{
        GoNativeInputDisposition as Disposition, GoNativeInputObservation,
        GoNativeInputReceipt as Receipt, GoNativeInputReconcileReply as Reply,
        GoNativeInputReconcileRequest as Request, GoNativeInputSjEvidence, StopExecution,
    },
};

fn request(f: &Fixture, wrapper: &GoNativeInputDelivery) -> Request {
    Request {
        observation: Some(GoNativeInputObservation {
            observation_id: Uuid::now_v7().to_string(),
            correlation: wrapper.correlation.clone(),
            offer_id: wrapper.offer_id.clone(),
            sj_journal_id: f.journal.to_string(),
        }),
        command_sha256: f.issuance(wrapper).command_digest,
    }
}

fn response(request: &Request, complete: bool, intent: bool) -> IpcReply {
    IpcReply {
        observation: request.observation.clone(),
        disposition: if intent {
            Disposition::Intent
        } else {
            Disposition::Prevented
        } as i32,
        sj: Some(GoNativeInputSjEvidence {
            journal_id: request.observation.as_ref().unwrap().sj_journal_id.clone(),
            through_seq: (!intent).then_some(7),
            intent_seq: intent.then_some(8),
            frame_observed: Some(complete),
        }),
    }
}

async fn ready() -> (Fixture, GoNativeInputDelivery, Request) {
    let mut f = text_fixture().await;
    assert_eq!(attach(&mut f, ENABLED, capabilities()).await, Some(true));
    let wrapper = probe(&mut f, Some(true)).await.unwrap();
    let req = request(&f, &wrapper);
    (f, wrapper, req)
}

async fn observe(link: &NativeHubLink, req: &Request) -> Option<Reply> {
    link.observe_native_input(
        req,
        &capabilities(),
        &capabilities(),
        link.issued_input(req)?,
        NativeHubLink::input_deadline(),
    )
    .await
}

async fn run_actor<T>(actor: &mut Actor, task: impl std::future::Future<Output = T>) -> T {
    timeout(BOUND, async {
        tokio::select! {
            result = actor.main_loop() => panic!("actor exited: {result:?}"),
            result = task => result,
        }
    })
    .await
    .expect("actor deadline")
}

async fn check_request(peer: &mut UnixStream, req: &Request, issued: &NativeInputIssuance) {
    let down::Msg::GoNativeInputReconcileRequest(frame) = read_catalog_down(peer).await else {
        panic!("expected observation")
    };
    assert_eq!(frame.observation, req.observation);
    assert!(frame.binding_sha256 == issued.binding_digest);
    assert!(frame.delivery_sha256 == issued.delivery_digest);
}

#[tokio::test]
async fn g2_597_before_ipc_retires_only_correlated_child() {
    for pending in [false, true] {
        let (mut f, wrapper, req) = ready().await;
        let delayed = f.queued_input(&wrapper).await;
        if pending {
            f.store_pending().await;
        }
        let receipt = f.receipt().await;
        let cj = f.cursor().await;
        for fault in 0..5 {
            let mut wrong = req.clone();
            let key = wrong.observation.as_mut().unwrap();
            match fault {
                0 => wrong.command_sha256[0] ^= 1,
                1 => key.offer_id = Uuid::now_v7().to_string(),
                2 => key.observation_id.clone_from(&key.offer_id),
                3 => key.correlation.as_mut().unwrap().dispatch_attempt += 1,
                _ => key.sj_journal_id = Uuid::now_v7().to_string(),
            }
            assert!(observe(&f.control, &wrong).await.is_none());
            assert!(f.manager.native_input_witness(f.actor.id).is_some());
        }
        let result = run_actor(&mut f.actor, observe(&f.control, &req))
            .await
            .unwrap();
        assert_eq!(result.disposition, Disposition::PreIpc as i32);
        assert_eq!(
            result.receipt,
            if pending {
                Receipt::Pending
            } else {
                Receipt::Absent
            } as i32
        );
        assert_eq!(result.cj, Some(cj));
        assert_eq!(result.observation, req.observation);
        assert!(result.sj.is_none());
        f.actor.on_offered_input(delayed).await.unwrap();
        assert!(observe(&f.control, &req).await.is_none());
        assert_eq!(f.receipt().await, receipt);
        assert!(f.no_frame());
        f.close().await;
    }
}

async fn complete_write(intent: bool) {
    let (mut f, wrapper, req) = ready().await;
    let issued = f.issuance(&wrapper);
    f.deliver(wrapper.clone()).await;
    let receipt = f.receipt().await;
    let cj = f.cursor().await;
    assert!(receipt.1);
    let response = response(&req, true, intent);
    let (result, ()) = run_actor(&mut f.actor, async {
        tokio::join!(observe(&f.control, &req), async {
            assert!(
                read_catalog_down(&mut f.peer).await == partial_write::expected_delivery(&wrapper)
            );
            check_request(&mut f.peer, &req, &issued).await;
            assert!(observe(&f.control, &req).await.is_none());
            for fault in 0..9 {
                let mut wrong = response.clone();
                let key = wrong.observation.as_mut().unwrap();
                let sj = wrong.sj.as_mut().unwrap();
                match fault {
                    0 => key.observation_id = Uuid::now_v7().to_string(),
                    1 => key.correlation.as_mut().unwrap().execution_generation += 1,
                    2 => key.offer_id = Uuid::now_v7().to_string(),
                    3 => sj.journal_id = Uuid::now_v7().to_string(),
                    4 => sj.frame_observed = Some(false),
                    5 => wrong.disposition = 999,
                    6 => sj.frame_observed = None,
                    7 => wrong.disposition = Disposition::PreIpc as i32,
                    _ if intent => sj.intent_seq = Some(7),
                    _ => sj.through_seq = Some(6),
                }
                write_catalog_up(&mut f.peer, up::Msg::GoNativeInputReconcileReply(wrong)).await;
            }
            for _ in 0..2 {
                write_catalog_up(
                    &mut f.peer,
                    up::Msg::GoNativeInputReconcileReply(response.clone()),
                )
                .await;
            }
        })
    })
    .await;
    let result = result.unwrap();
    assert_eq!(result.observation, req.observation);
    assert_eq!(result.disposition, response.disposition);
    assert_eq!(result.sj, response.sj);
    assert_eq!(result.cj, (!intent).then_some(cj));
    assert_eq!(
        result.receipt,
        if intent {
            Receipt::Unspecified
        } else {
            Receipt::ExactHandoff
        } as i32
    );
    assert!(observe(&f.control, &req).await.is_none());
    f.control.try_input_delivery(wrapper, true);
    assert_eq!(f.receipt().await, receipt);
    assert!(f.no_frame());
    f.shutdown_stop().await;
    f.close().await;
}

#[tokio::test]
async fn g2_597_fifo_prevention_ignores_wrong_cuts_and_duplicates() {
    complete_write(false).await;
}

#[tokio::test]
async fn g2_597_fifo_intent_is_only_historical() {
    complete_write(true).await;
}

#[tokio::test]
async fn g2_597_reserved_but_not_started_waits_for_actor() {
    let (mut f, wrapper, req) = ready().await;
    let issued = f.issuance(&wrapper);
    let delayed = f.queued_input(&wrapper).await;
    let (reached, entered) = oneshot::channel();
    let (resume, wait) = oneshot::channel();
    *f.manager.shared.native_handoff_barrier.lock().unwrap() = Some((reached, wait));
    let result = timeout(BOUND, async {
        tokio::select! {
            result = async {
                f.actor.on_offered_input(delayed).await.unwrap();
                f.actor.main_loop().await
            } => panic!("actor exited: {result:?}"),
            result = async {
                entered.await.unwrap();
                let (result, ()) = tokio::join!(biased; observe(&f.control, &req), async {
                    // После опроса замера это задание идёт уже за отзывом.
                    f.store.call(|_| Ok(())).await.unwrap();
                    assert!(f.manager.native_input_witness(issued.probe.execution_id.parse().unwrap()).is_none());
                    resume.send(()).unwrap();
                    check_request(&mut f.peer, &req, &issued).await;
                    write_catalog_up(&mut f.peer, up::Msg::GoNativeInputReconcileReply(response(&req, false, false))).await;
                });
                result
            } => result,
        }
    }).await.unwrap().unwrap();
    assert_eq!(result.disposition, Disposition::Prevented as i32);
    assert_eq!(result.sj.unwrap().frame_observed, Some(false));
    assert!(f.receipt().await.1 && f.no_frame());
    f.close().await;
}

#[tokio::test]
async fn g2_597_partial_write_retires_stream_without_appending() {
    use rustix::net::sockopt::set_socket_send_buffer_size;
    use tokio::io::AsyncReadExt;
    let (mut f, _) = partial_write::bounded_fixture().await;
    attach(&mut f, ENABLED, capabilities()).await;
    set_socket_send_buffer_size(f.actor.link.as_ref().unwrap().write.as_ref(), 4096).unwrap();
    let wrapper = probe(&mut f, Some(true)).await.unwrap();
    let req = request(&f, &wrapper);
    let delayed = f.queued_input(&wrapper).await;
    let mut prefix = [0; 16];
    timeout(BOUND, async {
        let send = f.actor.on_offered_input(delayed);
        tokio::pin!(send);
        tokio::select! {
            biased;
            _ = &mut send => panic!("write ended before prefix"),
            result = f.peer.read_exact(&mut prefix) => result.unwrap(),
        };
        assert!(observe(&f.control, &req).await.is_none());
        send.await.unwrap();
        let mut bytes = prefix.to_vec();
        f.peer.read_to_end(&mut bytes).await.unwrap();
        let body = ControlToSupervisor {
            msg: Some(partial_write::expected_delivery(&wrapper)),
        }
        .encode_to_vec();
        let mut frame = (body.len() as u32).to_be_bytes().to_vec();
        frame.extend(body);
        assert!(bytes.len() < frame.len() && frame.starts_with(&bytes));
    })
    .await
    .unwrap();
    assert!(f.actor.link.is_none() && f.receipt().await.1);
    f.close().await;
}

#[tokio::test]
async fn g2_597_pending_controls_before_and_after_the_ipc_request_win() {
    for late in [false, true] {
        for kind in ["stop", "cancel", "withdraw"] {
            let (mut f, wrapper, req) = ready().await;
            let issued = f.issuance(&wrapper);
            f.deliver(wrapper.clone()).await;
            assert!(
                read_catalog_down(&mut f.peer).await == partial_write::expected_delivery(&wrapper)
            );
            let receipt = f.receipt().await;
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
            let store = f.store.call(move |slot| {
                assert!(matches!(
                    open(slot)?.accept_command(&pending)?,
                    crate::store::Accept::Stored { .. }
                ));
                Ok(())
            });
            let result = if late {
                run_actor(&mut f.actor, async {
                    let (result, ()) = tokio::join!(observe(&f.control, &req), async {
                        check_request(&mut f.peer, &req, &issued).await;
                        store.await.unwrap();
                        write_catalog_up(
                            &mut f.peer,
                            up::Msg::GoNativeInputReconcileReply(response(&req, true, false)),
                        )
                        .await;
                    });
                    result
                })
                .await
            } else {
                store.await.unwrap();
                run_actor(&mut f.actor, observe(&f.control, &req)).await
            };
            assert!(result.is_none());
            assert!(f.actor.read_replay().await.unwrap().contains(&control));
            assert_eq!(f.receipt().await, receipt);
            assert!(f.no_frame());
            f.close().await;
        }
    }
}

#[tokio::test]
async fn g2_597_original_control_and_ipc_must_survive_the_wait() {
    for ipc in [false, true] {
        let (mut f, wrapper, req) = ready().await;
        let issued = f.issuance(&wrapper);
        f.deliver(wrapper.clone()).await;
        assert!(read_catalog_down(&mut f.peer).await == partial_write::expected_delivery(&wrapper));
        let receipt = f.receipt().await;
        {
            let observation = observe(&f.control, &req);
            tokio::pin!(observation);
            tokio::select! {
                _ = &mut observation => panic!("missing IPC barrier"),
                () = run_actor(&mut f.actor, check_request(&mut f.peer, &req, &issued)) => {}
            }
            if ipc {
                f.peer = relink(&mut f.actor, f.journal).await;
                write_catalog_up(
                    &mut f.peer,
                    up::Msg::GoNativeInputReconcileReply(response(&req, true, false)),
                )
                .await;
                assert!(timeout(BOUND, observation).await.unwrap().is_none());
            } else {
                let prior = f.control.dispatch.as_ref().unwrap();
                let replacement = f
                    .manager
                    .native_hub_link(prior.connection_id, Some(prior.admission));
                write_catalog_up(
                    &mut f.peer,
                    up::Msg::GoNativeInputReconcileReply(response(&req, true, false)),
                )
                .await;
                assert!(timeout(BOUND, observation).await.unwrap().is_none());
                assert!(observe(&replacement, &req).await.is_none());
            }
        }
        assert!(f.no_frame());
        assert_eq!(f.receipt().await, receipt);
        f.close().await;
    }
}

#[tokio::test]
async fn g2_597_lost_reply_expires_and_late_echo_cannot_take_successor() {
    let (mut f, wrapper, req) = ready().await;
    let issued = f.issuance(&wrapper);
    f.deliver(wrapper.clone()).await;
    assert!(read_catalog_down(&mut f.peer).await == partial_write::expected_delivery(&wrapper));
    let before = f.receipt().await;
    let (result, ()) = run_actor(&mut f.actor, async {
        tokio::join!(
            observe(&f.control, &req),
            check_request(&mut f.peer, &req, &issued)
        )
    })
    .await;
    assert!(result.is_none());
    assert_eq!(f.receipt().await, before);
    assert!(observe(&f.control, &req).await.is_none());
    f.input.command_id = Uuid::now_v7().to_string();
    let Some(Kind::GoNativeInput(input)) = &mut f.input.kind else {
        unreachable!()
    };
    input.input.as_mut().unwrap().input_id = Uuid::now_v7().to_string();
    let next = probe(&mut f, Some(true)).await.unwrap();
    let successor = request(&f, &next);
    let issued = f.issuance(&next);
    f.deliver(next.clone()).await;
    assert!(read_catalog_down(&mut f.peer).await == partial_write::expected_delivery(&next));
    let (result, ()) = run_actor(&mut f.actor, async {
        tokio::join!(observe(&f.control, &successor), async {
            check_request(&mut f.peer, &successor, &issued).await;
            write_catalog_up(
                &mut f.peer,
                up::Msg::GoNativeInputReconcileReply(response(&req, true, false)),
            )
            .await;
            write_catalog_up(
                &mut f.peer,
                up::Msg::GoNativeInputReconcileReply(response(&successor, true, true)),
            )
            .await;
        })
    })
    .await;
    assert_eq!(result.unwrap().disposition, Disposition::Intent as i32);
    assert!(f.no_frame());
    f.close().await;
}

#[tokio::test]
async fn g2_597_blocked_store_does_not_hold_stop_or_sj_relay() {
    let (mut f, wrapper, req) = ready().await;
    let _delayed = f.queued_input(&wrapper).await;
    let (entered, wait) = oneshot::channel();
    let (resume, permit) = std::sync::mpsc::channel();
    let blocked = f.store.call(move |_| {
        entered.send(()).unwrap();
        permit.recv().unwrap();
        Ok(())
    });
    let journal = f.journal;
    let execution = f.actor.id;
    let (done, ()) = timeout(BOUND, async {
        tokio::join!(blocked, async {
            wait.await.unwrap();
            let (result, ()) = run_actor(&mut f.actor, async {
                tokio::join!(biased; observe(&f.control, &req), async {
                    for _ in 0..32 {
                        write_catalog_up(&mut f.peer, up::Msg::GoNativeInputReconcileReply(response(&req, false, false))).await;
                    }
                    write_catalog_up(&mut f.peer, up::Msg::SjBatch(SjBatch {
                        journal_id: journal.to_string(),
                        records: vec![canterlot_proto::worker::v1::JournalRecord { seq: 8, body: None }],
                    })).await;
                    let batch = f.relay.recv().await.unwrap();
                    assert_eq!((batch.journal_id, batch.records[0].seq), (journal, 8));
                    let stopping = f.manager.machine_shutdown(Duration::from_secs(2)).await;
                    assert_eq!(stopping, [execution]);
                    assert!(matches!(read_catalog_down(&mut f.peer).await, down::Msg::Stop(stop) if stop.machine_shutdown));
                })
            }).await;
            resume.send(()).unwrap();
            assert!(result.is_none());
        })
    }).await.unwrap();
    done.unwrap();
    assert!(f.no_frame());
    assert_eq!(f.receipt().await, (None, false));
    f.close().await;
}

#[tokio::test]
async fn g2_597_missing_negotiation_and_old_peers_cannot_upgrade() {
    for legacy in [true, false] {
        let mut f = text_fixture().await;
        let mut caps = capabilities();
        if legacy {
            caps.remove(2);
        }
        attach(&mut f, ENABLED, caps).await;
        if legacy {
            assert!(probe(&mut f, Some(true)).await.is_none());
        }
        let wrapper = probe(&mut f, None).await.unwrap();
        let req = request(&f, &wrapper);
        f.deliver(wrapper.clone()).await;
        assert!(read_catalog_down(&mut f.peer).await == partial_write::expected_delivery(&wrapper));
        assert!(observe(&f.control, &req).await.is_none());
        assert!(f.no_frame());
        f.shutdown_stop().await;
        f.close().await;
    }
    let (mut f, wrapper, req) = ready().await;
    let _delayed = f.queued_input(&wrapper).await;
    let caps = capabilities();
    assert!(
        f.control
            .observe_native_input(
                &req,
                &caps,
                &caps[..2],
                f.control.issued_input(&req).unwrap(),
                NativeHubLink::input_deadline()
            )
            .await
            .is_none()
    );
    assert!(
        f.control
            .observe_native_input(
                &req,
                &caps[..2],
                &caps,
                f.control.issued_input(&req).unwrap(),
                NativeHubLink::input_deadline()
            )
            .await
            .is_none()
    );
    f.manager.set_release_gates(ReleaseGates::RELEASE);
    assert!(observe(&f.control, &req).await.is_none());
    assert!(f.manager.native_input_witness(f.actor.id).is_some());
    assert!(f.no_frame());
    f.close().await;
}

#[tokio::test]
async fn g2_597_saturated_ingress_retires_without_waiting_for_a_slot() {
    let (mut f, wrapper, req) = ready().await;
    for _ in 0..2 {
        f.control.try_input_delivery(wrapper.clone(), true);
    }
    assert!(observe(&f.control, &req).await.is_none());
    assert!(f.manager.native_input_witness(f.actor.id).is_none());
    f.shutdown_stop().await;
    for _ in 0..2 {
        let native_probe::Ingress::Delivery(delayed) = f.ingress().await else {
            panic!("expected original delivery")
        };
        f.actor.on_offered_input(*delayed).await.unwrap();
    }
    assert!(f.no_frame());
    assert_eq!(f.receipt().await, (None, false));
    f.close().await;
}

#[tokio::test]
async fn g2_597_unknown_reply_and_unrelated_frames_are_not_evidence() {
    let (mut f, wrapper, req) = ready().await;
    let issued = f.issuance(&wrapper);
    f.deliver(wrapper.clone()).await;
    assert!(read_catalog_down(&mut f.peer).await == partial_write::expected_delivery(&wrapper));
    let before = f.receipt().await;
    let (result, ()) = run_actor(&mut f.actor, async {
        tokio::join!(observe(&f.control, &req), async {
            check_request(&mut f.peer, &req, &issued).await;
            write_catalog_up(
                &mut f.peer,
                up::Msg::GoNativeInputReconcileReply(IpcReply {
                    observation: req.observation.clone(),
                    disposition: Disposition::Unknown as i32,
                    sj: None,
                }),
            )
            .await;
            write_catalog_up(
                &mut f.peer,
                up::Msg::GoNativeInputReconcileReply(response(&req, true, false)),
            )
            .await;
        })
    })
    .await;
    assert!(result.is_none());
    assert!(f.no_frame());
    assert_eq!(f.receipt().await, before);
    f.close().await;
}

#[tokio::test]
async fn g2_597_requires_unchanged_paid_binding_and_non_owner_text() {
    for case in ["model", "pricing", "owner"] {
        let (mut f, mut wrapper, _) = ready().await;
        let Some(Kind::GoNativeInput(op)) = &mut wrapper.command.as_mut().unwrap().kind else {
            unreachable!()
        };
        match case {
            "model" => op.binding.as_mut().unwrap().model = "opencode-go/other".into(),
            "pricing" => {
                op.binding.as_mut().unwrap().pricing =
                    canterlot_proto::worker::v1::GoPricing::Free as i32
            }
            _ => op.input.as_mut().unwrap().direct_owner_input = true,
        }
        let req = request(&f, &wrapper);
        let _delayed = f.queued_input(&wrapper).await;
        assert!(observe(&f.control, &req).await.is_none());
        assert_eq!(f.receipt().await, (None, false));
        assert!(f.no_frame());
        f.close().await;
    }
}

#[tokio::test]
async fn g2_600_catalog_gate_never_requests_an_audit() {
    let mut f = text_fixture().await;
    f.manager
        .set_release_gates(ReleaseGates::tests_with_native_input_and_catalog());
    let flag = attach_current(&mut f, capabilities()).await;
    f.close().await;
    assert_eq!(flag, None, "catalog gate requested a negotiated Attach");
}

#[tokio::test]
async fn g2_600_manager_gate_must_also_be_native_only() {
    let f = text_fixture().await;
    f.manager
        .set_release_gates(ReleaseGates::tests_with_native_input_and_catalog());
    f.manager.set_input_reconciliation_for_tests(ENABLED);
    assert!(!f.manager.input_reconciliation_enabled());
    f.close().await;
}

#[tokio::test]
async fn g2_609_combined_gate_requires_matching_explicit_opt_in() {
    let catalog = ReleaseGates::tests_with_native_input_and_catalog();
    let mut f = text_fixture().await;
    f.manager.set_release_gates(ENABLED);
    f.manager.set_input_reconciliation_for_tests(catalog);
    assert!(!f.manager.input_reconciliation_enabled());
    assert_eq!(attach(&mut f, catalog, capabilities()).await, Some(true));
    assert!(probe(&mut f, Some(true)).await.is_some());
    f.close().await;
}
