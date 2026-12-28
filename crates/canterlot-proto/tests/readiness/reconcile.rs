use super::*;
use canterlot_proto::{
    go_native_input_readiness::{CAPABILITY_GO_NATIVE_INPUT_READY_V1, valid_reply},
    go_native_input_reconcile::{
        CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1 as RECONCILE, Negotiation,
    },
    worker::v1::{
        GoNativeInputProbe, GoNativeInputReadinessReply as Ready,
        GoNativeInputReadinessStatus as Readiness,
    },
};

fn capabilities() -> Vec<String> {
    vec![
        CAPABILITY_GO_NATIVE_EXECUTION_V1.into(),
        CAPABILITY_GO_NATIVE_INPUT_READY_V1.into(),
        RECONCILE.into(),
    ]
}

fn negotiation(all: &[String]) -> Negotiation<'_> {
    Negotiation {
        offered: all,
        accepted: all,
        attach: Some(true),
        attached: all,
    }
}

fn ready() -> Ready {
    Ready {
        correlation: Some(GoNativeInputProbe {
            request_id: id(0xaa),
            command_id: COMMAND.into(),
            execution_id: EXECUTION.into(),
            execution_generation: GENERATION,
            dispatch_attempt: ATTEMPT,
        }),
        status: Readiness::ProbeReady as i32,
        offer_id: id(0xbb),
        go_native_input_reconcile_v1: Some(true),
    }
}

#[cfg(feature = "test-seams")]
#[test]
fn direct_poll_and_native_execution_do_not_opt_into_reconciliation() {
    let both = ReleaseGates::tests_with_native_and_direct_poll();
    assert!(both.go_native_execution() && both.go_direct_poll());
    assert!(!negotiation(&capabilities()).supported(both));
}

#[test]
fn release_and_old_peers_cannot_enable_reconciliation() {
    assert_eq!(RECONCILE, "go_native_input_reconcile_v1");
    assert!(!IPC_CAPABILITIES.contains(&RECONCILE));
    assert!(!negotiation(&capabilities()).supported(ReleaseGates::RELEASE));
    assert_eq!(ipc::Attach::default().go_native_input_reconcile_v1, None);
    assert_eq!(Ready::default().go_native_input_reconcile_v1, None);
    assert!(valid_reply(&ready()));
    for status in [
        Readiness::ProbeBusy,
        Readiness::ProbeStale,
        Readiness::DeliveryBusy,
        Readiness::DeliveryStale,
    ] {
        let mut reply = ready();
        reply.status = status as i32;
        if matches!(status, Readiness::ProbeBusy | Readiness::ProbeStale) {
            reply.offer_id.clear();
        }
        assert!(!valid_reply(&reply));
        reply.go_native_input_reconcile_v1 = None;
        assert!(valid_reply(&reply));
    }
}

#[cfg(feature = "test-seams")]
mod enabled {
    use super::*;
    use canterlot_proto::{
        go_native_input_reconcile::{Observation, Original},
        worker::v1::{
            ControlDown, ControlUp, GoNativeInputDisposition as Status,
            GoNativeInputObservation as Key, GoNativeInputReceipt as Receipt,
            GoNativeInputReconcileReply as Reply, GoNativeInputReconcileRequest as Request,
            GoNativeInputSjEvidence as Sj, JournalCursor, control_down, control_up,
        },
    };
    use sha2::{Digest, Sha256};

    fn cursor(slot: u8, last_seq: u64) -> JournalCursor {
        JournalCursor {
            journal_id: id(slot),
            first_stored_seq: 2,
            last_seq,
            acked_seq_known_to_worker: 2,
        }
    }

    fn gate() -> ReleaseGates {
        ReleaseGates::tests_with_go_native_execution()
    }

    struct Fixture {
        all: Vec<String>,
        ready: Ready,
        effective: GoNativeExecutionBinding,
        delivery: ipc::GoNativeInputDelivery,
        cj: JournalCursor,
        sj: JournalCursor,
    }

    impl Fixture {
        fn new() -> Self {
            let ready = ready();
            let effective = binding("pi");
            let mut input = input(&effective);
            input.settings = None;
            let command = native_command(command::Kind::GoNativeInput(GoNativeInput {
                binding: Some(effective.clone()),
                input: Some(input),
            }));
            let delivery = ipc::GoNativeInputDelivery {
                correlation: ready.correlation.clone(),
                offer_id: ready.offer_id.clone(),
                delivery: Some(ipc_deliver(&effective, command)),
            };
            Self {
                all: capabilities(),
                ready,
                effective,
                delivery,
                cj: cursor(0xcc, 7),
                sj: cursor(0xdd, 11),
            }
        }

        fn original(&self) -> Original<'_> {
            Original {
                negotiation: negotiation(&self.all),
                ready: &self.ready,
                issuance_id: &self.ready.offer_id,
                effective: &self.effective,
                delivery: &self.delivery,
                cj: &self.cj,
                sj: &self.sj,
            }
        }

        fn observe(&self) -> Option<Observation> {
            Observation::new(gate(), self.original(), negotiation(&self.all), &id(0xee))
        }

        fn key(&self) -> Key {
            Key {
                observation_id: id(0xee),
                correlation: self.ready.correlation.clone(),
                offer_id: self.ready.offer_id.clone(),
                sj_journal_id: self.sj.journal_id.clone(),
            }
        }

        fn requests(&self) -> (Request, ipc::GoNativeInputReconcileRequest) {
            let frame = self.delivery.delivery.as_ref().unwrap();
            let command = frame.deliver.as_ref().unwrap().command.as_ref().unwrap();
            (
                Request {
                    observation: Some(self.key()),
                    command_sha256: Sha256::digest(command.encode_to_vec()).to_vec(),
                },
                ipc::GoNativeInputReconcileRequest {
                    observation: Some(self.key()),
                    binding_sha256: Sha256::digest(self.effective.encode_to_vec()).to_vec(),
                    delivery_sha256: Sha256::digest(frame.encode_to_vec()).to_vec(),
                },
            )
        }

        fn reply(&self, status: Status) -> Reply {
            let mut reply = Reply {
                observation: Some(self.key()),
                disposition: status as i32,
                ..Default::default()
            };
            if matches!(status, Status::PreIpc | Status::Prevented) {
                reply.cj = Some(cursor(0xcc, 8));
                reply.receipt = if status == Status::PreIpc {
                    Receipt::Absent
                } else {
                    Receipt::ExactHandoff
                } as i32;
            }
            if matches!(status, Status::Prevented | Status::Intent) {
                reply.sj = Some(Sj {
                    journal_id: self.sj.journal_id.clone(),
                    through_seq: (status == Status::Prevented).then_some(11),
                    frame_observed: Some(status == Status::Intent),
                    intent_seq: (status == Status::Intent).then_some(12),
                });
            }
            reply
        }
    }

    fn ipc_reply(reply: &Reply) -> ipc::GoNativeInputReconcileReply {
        ipc::GoNativeInputReconcileReply {
            observation: reply.observation.clone(),
            disposition: reply.disposition,
            sj: reply.sj.clone(),
        }
    }

    #[test]
    fn original_and_current_negotiation_require_all_parties() {
        let f = Fixture::new();
        let original = f.original();
        let both = original.negotiation;
        assert!(f.observe().is_some());
        assert!(Observation::new(ReleaseGates::RELEASE, original, both, &id(0xee)).is_none());
        let reject = |incomplete: Negotiation<'_>| {
            assert!(Observation::new(gate(), original, incomplete, &id(0xee)).is_none());
            assert!(
                Observation::new(
                    gate(),
                    Original {
                        negotiation: incomplete,
                        ..original
                    },
                    both,
                    &id(0xee)
                )
                .is_none()
            );
        };
        reject(Negotiation {
            attach: None,
            ..both
        });
        reject(Negotiation {
            attach: Some(false),
            ..both
        });
        for i in 0..3 {
            let mut old = capabilities();
            old[i].push_str("_future");
            reject(Negotiation {
                offered: &old,
                ..both
            });
            reject(Negotiation {
                accepted: &old,
                ..both
            });
            reject(Negotiation {
                attached: &old,
                ..both
            });
        }
        for flag in [None, Some(false)] {
            let mut old = Fixture::new();
            old.ready.go_native_input_reconcile_v1 = flag;
            assert!(old.observe().is_none());
        }
    }

    #[test]
    fn requires_original_issuance_independent_canonical_ids_and_valid_cursors() {
        let f = Fixture::new();
        let original = f.original();
        for nonce in [
            id(0),
            id(0xaa),
            id(0xbb),
            id(0xcc),
            id(0xdd),
            id(0xee).to_uppercase(),
            COMMAND.into(),
            EXECUTION.into(),
            "x".repeat(4096),
        ] {
            assert!(Observation::new(gate(), original, original.negotiation, &nonce).is_none());
        }
        let reject = |bad: Original<'_>| {
            assert!(Observation::new(gate(), bad, original.negotiation, &id(0xee)).is_none())
        };
        reject(Original {
            issuance_id: &id(0xff),
            ..original
        });
        reject(Original {
            sj: &f.cj,
            ..original
        });
        let mut bad = Fixture::new();
        bad.delivery.correlation.as_mut().unwrap().request_id = id(0xfa);
        assert!(bad.observe().is_none());
        for malformed in [id(0), id(0xab).to_uppercase(), String::new()] {
            let mut bad = Fixture::new();
            bad.sj.journal_id = malformed.clone();
            assert!(bad.observe().is_none());
            bad.sj = f.sj.clone();
            bad.cj.journal_id = malformed;
            assert!(bad.observe().is_none());
        }
    }

    #[test]
    fn exact_file_free_fixed_paid_projection_only() {
        let mut f = Fixture::new();
        f.effective.model.push_str("-other");
        assert!(f.observe().is_none());
        let mut f = Fixture::new();
        f.effective.pricing = GoPricing::Free as i32;
        assert!(f.observe().is_none());
        for case in 0..6 {
            let mut f = Fixture::new();
            let inner = f
                .delivery
                .delivery
                .as_mut()
                .unwrap()
                .deliver
                .as_mut()
                .unwrap();
            let command = inner.command.as_mut().unwrap();
            let Some(command::Kind::GoNativeInput(op)) = &mut command.kind else {
                unreachable!()
            };
            let input = op.input.as_mut().unwrap();
            match case {
                0 => input.settings = Some(SettingsOverride::default()),
                1 => input.merge_branches.push("branch".into()),
                2 => input.direct_owner_input = true,
                3 => input.content.clear(),
                4 => *command = native_steer(&f.effective),
                _ => {
                    let file = attachment();
                    input.content.push(ContentBlock {
                        block: Some(content_block::Block::Attachment(file.clone())),
                    });
                    inner.files.push(ipc::LocalFile {
                        name: file.name,
                        size: file.size,
                        image: file.image,
                        mime: file.mime,
                        path: "/tmp/mock.txt".into(),
                    });
                    assert!(valid_ipc_deliver(f.delivery.delivery.as_ref().unwrap()));
                }
            }
            assert!(f.observe().is_none());
        }
    }

    #[test]
    fn three_distinct_digests_cannot_be_substituted_resized_or_reused() {
        let f = Fixture::new();
        let o = f.observe().unwrap();
        let (control, ipc) = f.requests();
        assert!(o.matches_control_request(&control));
        assert!(o.matches_ipc_request(&ipc));
        for wrong in [
            vec![],
            vec![0; 31],
            vec![0; 32],
            vec![0; 33],
            vec![0; 4096],
            control.command_sha256.clone(),
            ipc.binding_sha256.clone(),
            ipc.delivery_sha256.clone(),
        ] {
            let mut c = control.clone();
            c.command_sha256.clone_from(&wrong);
            assert_eq!(
                o.matches_control_request(&c),
                wrong == control.command_sha256
            );
            let mut i = ipc.clone();
            i.binding_sha256.clone_from(&wrong);
            assert_eq!(o.matches_ipc_request(&i), wrong == ipc.binding_sha256);
            let mut i = ipc.clone();
            i.delivery_sha256.clone_from(&wrong);
            assert_eq!(o.matches_ipc_request(&i), wrong == ipc.delivery_sha256);
        }
        let mut other = Fixture::new();
        let cmd = other
            .delivery
            .delivery
            .as_mut()
            .unwrap()
            .deliver
            .as_mut()
            .unwrap()
            .command
            .as_mut()
            .unwrap();
        let Some(command::Kind::GoNativeInput(op)) = &mut cmd.kind else {
            unreachable!()
        };
        op.input.as_mut().unwrap().input_id = id(0x66);
        let (c, i) = other.requests();
        assert!(!o.matches_control_request(&c));
        assert!(!o.matches_ipc_request(&i));
    }

    #[test]
    fn all_four_frames_require_the_exact_original_tuple_and_nonce() {
        let f = Fixture::new();
        let o = f.observe().unwrap();
        let (mut c, mut i) = f.requests();
        let mut reply = f.reply(Status::Prevented);
        for case in 0..11 {
            let mut key = f.key();
            let probe = key.correlation.as_mut().unwrap();
            match case {
                0 => key.observation_id = id(0xff),
                1 => key.offer_id = id(0xff),
                2 => key.sj_journal_id = id(0xff),
                3 => key.correlation = None,
                4 => probe.request_id = id(0xff),
                5 => probe.command_id = id(0xff),
                6 => probe.execution_id = id(0xff),
                7 => probe.execution_generation += 1,
                8 => probe.dispatch_attempt += 1,
                9 => key.observation_id = "x".repeat(4096),
                _ => {}
            }
            reply.observation = (case != 10).then_some(key);
            c.observation.clone_from(&reply.observation);
            i.observation.clone_from(&reply.observation);
            assert!(!o.matches_control_request(&c));
            assert!(!o.matches_ipc_request(&i));
            assert!(o.control_reply(&reply).is_none());
            assert!(o.ipc_reply(&ipc_reply(&reply)).is_none());
        }
    }

    #[test]
    fn closed_dispositions_keep_historical_intent_separate_from_negatives() {
        let f = Fixture::new();
        let o = f.observe().unwrap();
        for status in [
            Status::Unknown,
            Status::PreIpc,
            Status::Prevented,
            Status::Intent,
        ] {
            let mut reply = f.reply(status);
            assert_eq!(o.control_reply(&reply), Some(status));
            assert_eq!(
                o.ipc_reply(&ipc_reply(&reply)),
                (status != Status::PreIpc).then_some(status)
            );
            for receipt in [0, 1, 2, 3, 4, -1, i32::MAX] {
                reply.receipt = receipt;
                let valid = match status {
                    Status::PreIpc => matches!(receipt, 1 | 2),
                    Status::Prevented => receipt == 3,
                    _ => receipt == 0,
                };
                assert_eq!(o.control_reply(&reply).is_some(), valid);
            }
            let mut reply = f.reply(status);
            reply.cj = if reply.cj.is_some() {
                None
            } else {
                Some(f.cj.clone())
            };
            assert!(o.control_reply(&reply).is_none());
            let mut reply = f.reply(status);
            reply.sj = if reply.sj.is_some() {
                None
            } else {
                f.reply(Status::Prevented).sj
            };
            assert!(o.control_reply(&reply).is_none());
            assert!(o.ipc_reply(&ipc_reply(&reply)).is_none());
        }
        for disposition in [0, -1, 5, i32::MAX] {
            let mut reply = f.reply(Status::Unknown);
            reply.disposition = disposition;
            assert!(o.control_reply(&reply).is_none());
            assert!(o.ipc_reply(&ipc_reply(&reply)).is_none());
        }
    }

    #[test]
    fn worker_cut_must_cover_the_original_contiguous_cj() {
        let f = Fixture::new();
        let o = f.observe().unwrap();
        for status in [Status::PreIpc, Status::Prevented] {
            let mut reply = f.reply(status);
            for case in 0..9 {
                let mut cut = cursor(0xcc, 8);
                match case {
                    0 => cut.journal_id = id(0xff),
                    1 => cut.journal_id = f.sj.journal_id.clone(),
                    2 => cut.first_stored_seq = 0,
                    3 => cut.first_stored_seq = 4,
                    4 => cut.acked_seq_known_to_worker = 9,
                    5 => cut.last_seq = 6,
                    6 => cut.acked_seq_known_to_worker = 1,
                    7 => cut.last_seq = u64::MAX,
                    _ => cut.first_stored_seq = 1,
                }
                reply.cj = Some(cut);
                assert!(o.control_reply(&reply).is_none());
            }
            reply.cj = Some(JournalCursor {
                first_stored_seq: 9,
                acked_seq_known_to_worker: 8,
                ..cursor(0xcc, 8)
            });
            assert_eq!(o.control_reply(&reply), Some(status));
        }
    }

    #[test]
    fn supervisor_cut_requires_explicit_frame_state_and_exclusive_seq() {
        let f = Fixture::new();
        let o = f.observe().unwrap();
        for status in [Status::Prevented, Status::Intent] {
            for frame in [None, Some(false), Some(true)] {
                for through in [None, Some(0), Some(10), Some(11), Some(12), Some(u64::MAX)] {
                    for intent in [None, Some(0), Some(11), Some(12), Some(u64::MAX)] {
                        let mut reply = f.reply(status);
                        reply.sj = Some(Sj {
                            journal_id: id(0xdd),
                            through_seq: through,
                            frame_observed: frame,
                            intent_seq: intent,
                        });
                        let valid = match status {
                            Status::Prevented => {
                                frame.is_some()
                                    && matches!(through, Some(11 | 12))
                                    && intent.is_none()
                            }
                            _ => frame == Some(true) && through.is_none() && intent == Some(12),
                        };
                        assert_eq!(o.control_reply(&reply).is_some(), valid);
                        assert_eq!(o.ipc_reply(&ipc_reply(&reply)).is_some(), valid);
                        reply.sj.as_mut().unwrap().journal_id = id(0xff);
                        assert!(o.control_reply(&reply).is_none());
                        assert!(o.ipc_reply(&ipc_reply(&reply)).is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn four_non_executing_frames_round_trip_and_redact_even_nested_values() {
        let f = Fixture::new();
        let (c, i) = f.requests();
        let reply = f.reply(Status::Prevented);
        let sj = reply.sj.as_ref().unwrap();
        let mut debug = format!("{:?} {sj:?}", f.key());
        macro_rules! check {
            ($outer:ident, $variant:path, $value:expr) => {{
                let frame = $outer {
                    msg: Some($variant($value)),
                };
                let bytes = frame.encode_to_vec();
                assert!(bytes.len() < 512);
                assert!(!bytes.windows(9).any(|w| w == b"Synthetic"));
                let decoded = $outer::decode(bytes.as_slice()).unwrap();
                assert!(decoded == frame);
                debug.push_str(&format!("{decoded:?}"));
            }};
        }
        use ipc::{ControlToSupervisor, SupervisorToControl, supervisor_to_control};
        check!(
            ControlDown,
            control_down::Msg::GoNativeInputReconcileRequest,
            c.clone()
        );
        check!(
            ControlUp,
            control_up::Msg::GoNativeInputReconcileReply,
            reply.clone()
        );
        check!(
            ControlToSupervisor,
            control_to_supervisor::Msg::GoNativeInputReconcileRequest,
            i.clone()
        );
        check!(
            SupervisorToControl,
            supervisor_to_control::Msg::GoNativeInputReconcileReply,
            ipc_reply(&reply)
        );
        for hidden in [
            "00000000-",
            "Synthetic",
            "mock-paid",
            "sha256",
            "journal_id",
            "observation_id",
        ] {
            assert!(!debug.contains(hidden));
        }
        for digest in [c.command_sha256, i.binding_sha256, i.delivery_sha256] {
            assert!(!debug.contains(&format!("{digest:?}")));
        }
    }
    #[test]
    fn supervisor_without_a_frame_can_only_match_the_offer() {
        use canterlot_proto::go_native_input_reconcile::{IpcMatch, SupervisorOffer};
        let f = Fixture::new();
        let offer = SupervisorOffer {
            attach: Some(true),
            attached: &f.all,
            ready: &f.ready,
            sj_journal_id: &f.sj.journal_id,
            effective: &f.effective,
        };
        let (_, mut request) = f.requests();
        let nonce = id(0xee);
        let frame = Some(&f.delivery);
        assert_eq!(
            offer.check_request(gate(), &nonce, &request, None),
            Some(IpcMatch::OfferOnly)
        );
        assert_eq!(
            offer.check_request(gate(), &nonce, &request, frame),
            Some(IpcMatch::ExactFrame)
        );
        assert!(
            offer
                .check_request(ReleaseGates::RELEASE, &nonce, &request, frame)
                .is_none()
        );
        assert!(
            offer
                .check_request(gate(), &id(0xff), &request, frame)
                .is_none()
        );
        assert!(
            SupervisorOffer {
                attach: None,
                ..offer
            }
            .check_request(gate(), &nonce, &request, None)
            .is_none()
        );
        assert!(
            SupervisorOffer {
                attached: &f.all[..2],
                ..offer
            }
            .check_request(gate(), &nonce, &request, None)
            .is_none()
        );
        request.binding_sha256[0] ^= 1;
        assert!(
            offer
                .check_request(gate(), &nonce, &request, None)
                .is_none()
        );
        request.binding_sha256[0] ^= 1;
        request.delivery_sha256[0] ^= 1;
        assert!(
            offer
                .check_request(gate(), &nonce, &request, frame)
                .is_none()
        );
        assert_eq!(
            offer.check_request(gate(), &nonce, &request, None),
            Some(IpcMatch::OfferOnly)
        );
        assert!(!f.observe().unwrap().matches_ipc_request(&request));
        request.delivery_sha256.pop();
        assert!(
            offer
                .check_request(gate(), &nonce, &request, None)
                .is_none()
        );
    }
}
