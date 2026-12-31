//! Контракт `job_quiet_v1`: аддитивные поля 16/37/35, проверка привязки и
//! доказательства отмены до передачи, смешанные пары версий.

use canterlot_proto::{
    job_quiet::{
        self, CAPABILITY_JOB_QUIET_V1, release_proof, valid_announcement, valid_release_proof,
        valid_reply, valid_request,
    },
    worker::v1::*,
};
use prost::Message;

fn id(n: u128) -> String {
    let raw = format!("{n:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &raw[0..8],
        &raw[8..12],
        &raw[12..16],
        &raw[16..20],
        &raw[20..32]
    )
}

fn nil_id() -> String {
    "00000000-0000-0000-0000-000000000000".to_owned()
}

fn announcement() -> JobQuietAnnouncement {
    JobQuietAnnouncement {
        process_generation: id(0x101),
        lease_generation: id(0x102),
    }
}

fn request(action: JobQuietAction) -> JobQuietRequest {
    JobQuietRequest {
        request_id: id(0x201),
        challenge: id(0x202),
        action: action as i32,
        installation_id: id(0x301),
        machine_id: id(0x302),
        restore_generation: id(0x303),
        operation_id: id(0x304),
        round: 7,
        admission_generation: 3,
        connection_id: id(0x305),
        process_generation: id(0x306),
        lease_generation: id(0x307),
        release_proof: String::new(),
        scope_digest: job_quiet::scope_digest_hex(&[0x55; 32]),
    }
}

fn reply() -> JobQuietReply {
    JobQuietReply {
        request_id: id(0x201),
        challenge: id(0x202),
        installation_id: id(0x301),
        machine_id: id(0x302),
        restore_generation: id(0x303),
        operation_id: id(0x304),
        round: 7,
        admission_generation: 3,
        connection_id: id(0x305),
        process_generation: id(0x306),
        lease_generation: id(0x307),
        fence_process_generation: id(0x306),
        fence_lease_generation: id(0x307),
        state: JobQuietFenceState::Closed as i32,
        drain: JobQuietDrainState::Drained as i32,
        pending_jobs: 0,
        unknown_jobs: 0,
        pending_leases: 0,
        pending_fallbacks: 0,
        outstanding: vec![],
        cj_journal_id: id(0x401),
        cj_last_seq: 12,
        cj_acknowledged_seq: 12,
        cj_pending_batches: 0,
        cj_dirty: false,
        cj_ready_batch: false,
        cj_store_ack_pending: false,
        pending_results: 0,
        pending_fact_writes: 0,
        pending_uploads: 0,
        tracked_jobs: 0,
        uploading_jobs: 0,
        code: "ok".into(),
        scope_digest: job_quiet::scope_digest_hex(&[0x55; 32]),
        worker_version: "1.2.3".into(),
    }
}

#[test]
fn job_quiet_wire_fields_are_additive_and_old_readers_skip_them() {
    let announce = announcement();
    assert_roundtrip(announce.clone());
    let hello = Hello {
        job_quiet: Some(announce),
        ..Default::default()
    };
    let encoded = hello.encode_to_vec();
    assert!(
        encoded.starts_with(&[0x82, 0x01]),
        "Hello.job_quiet is field 16: {:?}",
        &encoded[..encoded.len().min(2)]
    );

    let req = request(JobQuietAction::Begin);
    assert_roundtrip(req.clone());
    let down = ControlDown {
        msg: Some(control_down::Msg::JobQuietRequest(req)),
    };
    assert!(
        down.encode_to_vec().starts_with(&[0x9a, 0x02]),
        "ControlDown.job_quiet_request is field 35"
    );
    assert_roundtrip(down.clone());

    let up_reply = reply();
    assert_roundtrip(up_reply.clone());
    let up = ControlUp {
        msg: Some(control_up::Msg::JobQuietReply(up_reply)),
    };
    assert!(
        up.encode_to_vec().starts_with(&[0xaa, 0x02]),
        "ControlUp.job_quiet_reply is field 37"
    );
    assert_roundtrip(up.clone());

    // Старый получатель знает только прежние поля: новое сообщение пропускается целиком.
    #[derive(Clone, PartialEq, prost::Message)]
    struct OldHello {
        #[prost(string, optional, tag = "15")]
        data_incarnation: Option<String>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    struct OldControlDown {
        #[prost(message, optional, tag = "34")]
        diagnostic_ack: Option<DiagnosticAck>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    struct OldControlUp {
        #[prost(message, optional, tag = "36")]
        diagnostic_batch: Option<DiagnosticBatch>,
    }
    assert!(
        OldHello::decode(hello.encode_to_vec().as_slice())
            .unwrap()
            .data_incarnation
            .is_none()
    );
    assert!(
        OldControlDown::decode(down.encode_to_vec().as_slice())
            .unwrap()
            .diagnostic_ack
            .is_none()
    );
    assert!(
        OldControlUp::decode(up.encode_to_vec().as_slice())
            .unwrap()
            .diagnostic_batch
            .is_none()
    );
}

fn assert_roundtrip<M>(value: M)
where
    M: Message + Default + PartialEq + std::fmt::Debug,
{
    let bytes = value.encode_to_vec();
    assert_eq!(M::decode(bytes.as_slice()).unwrap(), value);
}

#[test]
fn negotiation_needs_worker_offer_and_hub_acceptance_for_both_mixed_pairs() {
    let offered: Vec<String> = vec![CAPABILITY_JOB_QUIET_V1.into()];
    let accepted: Vec<String> = vec![CAPABILITY_JOB_QUIET_V1.into()];
    assert!(job_quiet::offered(&offered));
    assert!(job_quiet::negotiated(&offered, &accepted));

    // Новый воркер и старый хаб: предложение есть, согласия нет.
    assert!(!job_quiet::negotiated(&offered, &[]));
    // Старый воркер и новый хаб: согласие есть, предложения нет.
    assert!(!job_quiet::offered(&[]));
    assert!(!job_quiet::negotiated(&[], &accepted));
    assert!(!job_quiet::negotiated(&[], &[]));
}

#[test]
fn validation_rejects_malformed_bindings_and_requires_exact_release_proof() {
    assert!(valid_announcement(&announcement()));
    let mut bad = announcement();
    bad.process_generation = "not-a-uuid".into();
    assert!(!valid_announcement(&bad));
    let mut bad = announcement();
    bad.lease_generation = nil_id();
    assert!(!valid_announcement(&bad));

    let begin = request(JobQuietAction::Begin);
    assert!(valid_request(&begin));
    let mut malformed = begin.clone();
    malformed.round = 0;
    assert!(!valid_request(&malformed));
    let mut malformed = begin.clone();
    malformed.action = JobQuietAction::Unspecified as i32;
    assert!(!valid_request(&malformed));
    let mut malformed = begin.clone();
    malformed.request_id = String::new();
    assert!(!valid_request(&malformed));
    let mut malformed = begin.clone();
    malformed.machine_id = nil_id();
    assert!(!valid_request(&malformed));
    let mut malformed = begin.clone();
    malformed.admission_generation = -1;
    assert!(!valid_request(&malformed));
    let mut malformed = begin.clone();
    malformed.release_proof = release_proof(&[7; 32]);
    assert!(
        !valid_request(&malformed),
        "proof is forbidden outside RELEASE"
    );
    let mut malformed = begin.clone();
    malformed.scope_digest = "00".repeat(31);
    assert!(!valid_request(&malformed), "scope digest must be 32 bytes");
    let mut malformed = begin.clone();
    malformed.scope_digest = "AA".repeat(32);
    assert!(
        !valid_request(&malformed),
        "scope digest must be lowercase hex"
    );

    let mut release = request(JobQuietAction::Release);
    assert!(!valid_request(&release), "release without proof");
    release.release_proof = release_proof(&[7; 32]);
    assert!(valid_request(&release));
    release.release_proof = "pre_handoff_abort:short".into();
    assert!(!valid_request(&release));
    release.release_proof = format!("pre_handoff_abort:{}", "g".repeat(64));
    assert!(!valid_request(&release));

    let digest = [0xab; 32];
    let proof = release_proof(&digest);
    assert!(proof.starts_with(job_quiet::RELEASE_PROOF_PREFIX));
    assert!(valid_release_proof(&proof));
    assert!(!valid_release_proof(""));

    let good = reply();
    assert!(valid_reply(&good));
    let mut malformed = good.clone();
    malformed.state = JobQuietFenceState::Unspecified as i32;
    assert!(!valid_reply(&malformed));
    let mut malformed = good.clone();
    malformed.drain = JobQuietDrainState::Unspecified as i32;
    assert!(!valid_reply(&malformed));
    let mut malformed = good.clone();
    malformed.code = "unexpected_code".into();
    assert!(!valid_reply(&malformed));
    let mut malformed = good.clone();
    malformed.scope_digest = "not-hex".into();
    assert!(!valid_reply(&malformed));
    let mut malformed = good.clone();
    malformed.outstanding.push(JobQuietOutstandingAttempt {
        job_id: id(0x501),
        attempt: 1,
        command_id: id(0x502),
        dispatch_attempt: 1,
        lease: "build".into(),
    });
    assert!(
        !valid_reply(&malformed),
        "drained reply cannot leave outstanding attempts"
    );
    let mut with_outstanding = good;
    with_outstanding.drain = JobQuietDrainState::Pending as i32;
    with_outstanding.pending_jobs = 1;
    with_outstanding
        .outstanding
        .push(JobQuietOutstandingAttempt {
            job_id: id(0x501),
            attempt: 1,
            command_id: id(0x502),
            dispatch_attempt: 1,
            lease: "build".into(),
        });
    assert!(valid_reply(&with_outstanding));
}

#[test]
fn scope_digest_hex_is_canonical_and_release_proof_binds_it() {
    let digest = [0xab; 32];
    let hex = job_quiet::scope_digest_hex(&digest);
    assert_eq!(hex.len(), 64);
    assert!(job_quiet::valid_scope_digest(&hex));
    assert_eq!(release_proof(&digest), format!("pre_handoff_abort:{hex}"));
    let mut release = request(JobQuietAction::Release);
    release.scope_digest = hex;
    release.release_proof = release_proof(&digest);
    assert!(valid_request(&release));
}

#[test]
fn reconcile_action_and_post_handoff_release_proof_are_validated_exactly() {
    let mut reconcile = request(JobQuietAction::Begin);
    reconcile.action = 4;
    assert!(
        valid_request(&reconcile),
        "reconcile quiet action uses the additive action value 4"
    );

    let digest = [0x55; 32];
    let scope = job_quiet::scope_digest_hex(&digest);
    let mut release = request(JobQuietAction::Release);
    release.scope_digest = scope.clone();
    release.release_proof = format!("post_handoff_reconcile:{scope}");
    assert!(
        valid_request(&release),
        "post-handoff reconciliation release proof is distinct and accepted"
    );
    assert!(
        !valid_release_proof(&release.release_proof),
        "the old pre-handoff proof helper must not accept the reconciliation prefix"
    );
    release.release_proof = format!("post_handoff_reconcile:{}", "A".repeat(64));
    assert!(!valid_request(&release));
    release.release_proof = format!("post_handoff_reconcile:{}", "0".repeat(63));
    assert!(!valid_request(&release));
    release.release_proof = format!("pre_handoff_abort:{scope}");
    assert!(valid_request(&release));
}
