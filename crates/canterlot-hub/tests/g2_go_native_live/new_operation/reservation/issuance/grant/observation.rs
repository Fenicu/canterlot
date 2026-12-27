use super::*;
use canterlot_proto::go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1 as V1_PROOF;

#[tokio::test]
async fn control_accepts_explicit_reconciliation_once() {
    let pool = testkit::db().await;
    let n = GrantNative::with_offers(pool, &[V1_PROOF, V1_PROOF]).await;
    assert_eq!(
        n.g.f
            .peer
            .accepted
            .iter()
            .filter(|s| *s == V1_PROOF)
            .count(),
        1,
        "original Control acceptance"
    );
    shutdown(n).await;
}

async fn issue_with_indication(
    pool: PgPool,
    extra: &[&str],
    indication: Option<bool>,
    expected: Option<i16>,
) {
    let mut n = GrantNative::with_offers(pool.clone(), extra).await;
    let draft = n.draft("synthetic original grant");
    n.submit(&draft).await;
    let (ticket, request, offer) = n.indicated_ticket(&draft, None, indication).await;
    let grant = n.issue(ticket).await.unwrap();
    assert_eq!(grant.observer().is_some(), expected.is_some());
    assert_after_issue_charge(&n, &draft).await;
    assert_eq!(
        association::rows(&pool).await,
        [(offer, request, 1, expected)],
        "original negotiated proof"
    );
    grant
        .enqueue(&pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let marker = send_marker(&n).await;
    assert_eq!(
        delivered_wrappers(&drain_until_marker(&mut n.g.f.peer, marker).await),
        1
    );
    assert_control_alive(&mut n.g.f.peer, 908).await;
    shutdown(n).await;
}

#[tokio::test]
async fn original_control_and_ready_pin_proof() {
    let pool = testkit::db().await;
    issue_with_indication(pool, &[V1_PROOF], Some(true), Some(1)).await;
}

#[tokio::test]
async fn omitted_ready_keeps_legacy() {
    let pool = testkit::db().await;
    issue_with_indication(pool, &[V1_PROOF], None, None).await;
}

#[tokio::test]
async fn false_ready_keeps_legacy() {
    let pool = testkit::db().await;
    issue_with_indication(pool, &[V1_PROOF], Some(false), None).await;
}

#[tokio::test]
async fn unsolicited_ready_keeps_legacy() {
    let pool = testkit::db().await;
    issue_with_indication(pool, &["go_native_input_reconcile_v0"], Some(true), None).await;
}

async fn remove_version(pool: &PgPool) {
    // Имитируем потерю признака при сохранении точной корреляции.
    sqlx::query(
        "with old as (delete from go_native_input_probes returning *)
        insert into go_native_input_probes (issuance_id, request_id, format_version)
        select issuance_id, request_id, format_version from old",
    )
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn missing_negotiated_version_blocks_enqueue() {
    let pool = testkit::db().await;
    let mut n = GrantNative::with_offers(pool.clone(), &[V1_PROOF]).await;
    let draft = n.draft("synthetic missing negotiation");
    n.submit(&draft).await;
    let (ticket, _, _) = n.indicated_ticket(&draft, None, Some(true)).await;
    let grant = n.issue(ticket).await.unwrap();
    remove_version(&pool).await;
    let result = grant
        .enqueue(&pool, n.control(), &LimitsConfig::default())
        .await;
    assert!(
        matches!(result, Err(testkit::NativeGrantError::Refused)),
        "downgrade admitted at enqueue"
    );
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn missing_negotiated_version_blocks_dequeue() {
    let pool = testkit::db().await;
    let mut n = GrantNative::with_offers(pool.clone(), &[V1_PROOF]).await;
    let draft = n.draft("synthetic missing negotiation");
    n.submit(&draft).await;
    let (ticket, _, _) = n.indicated_ticket(&draft, None, Some(true)).await;
    let grant = n.issue(ticket).await.unwrap();
    let pause =
        n.g.f
            .hub
            .faults
            .pause_next(canterlot_hub::fault_injection::Point::BeforeCommandSend);
    grant
        .enqueue(&pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let resume = timeout(WAIT, pause).await.unwrap().unwrap();
    remove_version(&pool).await;
    let marker = send_marker(&n).await;
    resume.send(()).unwrap();
    assert_eq!(
        delivered_wrappers(&drain_until_marker(&mut n.g.f.peer, marker).await),
        0,
        "downgrade admitted at dequeue"
    );
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

use pb::{
    GoNativeInputDisposition as Disposition, GoNativeInputReceipt as Receipt,
    GoNativeInputReconcileReply as Reply, GoNativeInputReconcileRequest as ObservationRequest,
    control_down::Msg as Down,
};
use testkit::{GrantFence, PendingInputObservation, PersistedInputGrant};

async fn issued(pool: PgPool) -> (GrantNative, GrantDraft, PersistedInputGrant) {
    let mut n = GrantNative::with_history(pool, &[V1_PROOF], Some(Uuid::now_v7())).await;
    let draft = n.draft("synthetic observation");
    n.submit(&draft).await;
    let (ticket, _, _) = n.indicated_ticket(&draft, None, Some(true)).await;
    let grant = n.issue(ticket).await.unwrap();
    (n, draft, grant)
}

async fn begin(n: &GrantNative, grant: &PersistedInputGrant) -> PendingInputObservation {
    grant
        .observer()
        .unwrap()
        .start(&n.g.f.pool, &LimitsConfig::default(), WAIT)
        .await
        .unwrap()
}

async fn request(n: &mut GrantNative) -> ObservationRequest {
    loop {
        match next_down(&mut n.g.f.peer).await.msg {
            Some(Down::GoNativeInputReconcileRequest(req)) => return req,
            Some(Down::GoNativeInputDelivery(_)) => panic!("unexpected wrapper"),
            _ => {}
        }
    }
}

fn prevented(n: &GrantNative, req: &ObservationRequest) -> Reply {
    Reply {
        observation: req.observation.clone(),
        disposition: Disposition::Prevented as i32,
        receipt: Receipt::ExactHandoff as i32,
        cj: Some(pb::JournalCursor {
            journal_id: n.cj.to_string(),
            first_stored_seq: 2,
            last_seq: 2,
            acked_seq_known_to_worker: 1,
        }),
        sj: Some(pb::GoNativeInputSjEvidence {
            journal_id: n.sj.to_string(),
            through_seq: Some(4),
            frame_observed: Some(true),
            intent_seq: None,
        }),
    }
}

async fn reply(n: &GrantNative, reply: Reply) {
    n.g.f
        .peer
        .tx
        .send(pb::ControlUp {
            msg: Some(Up::GoNativeInputReconcileReply(reply)),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn attempted_wrapper_precedes_exact_provisional_cuts_and_duplicate_is_inert() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let observer = grant.observer().unwrap();
    let duplicate = grant.observer().unwrap();
    let command = n.stored_command(draft.command).await;
    let issuance = grant.issuance_id();
    grant
        .enqueue(&pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 1);
    let wrapper = frames
        .iter()
        .find_map(|frame| match &frame.msg {
            Some(Down::GoNativeInputDelivery(value)) => Some(value),
            _ => None,
        })
        .unwrap();
    let pending = observer
        .start(&pool, &LimitsConfig::default(), WAIT)
        .await
        .unwrap();
    let req = request(&mut n).await;
    let key = req.observation.as_ref().unwrap();
    assert_eq!(key.correlation, wrapper.correlation);
    assert_eq!(key.offer_id, issuance.to_string());
    assert_eq!(key.sj_journal_id, n.sj.to_string());
    let nonce = Uuid::parse_str(&key.observation_id).unwrap();
    assert_eq!(nonce.to_string(), key.observation_id);
    assert!(
        ![
            Uuid::nil(),
            n.sj,
            n.cj,
            n.execution,
            draft.command,
            issuance,
            key.correlation
                .as_ref()
                .unwrap()
                .request_id
                .parse()
                .unwrap()
        ]
        .contains(&nonce)
    );
    assert!(req.command_sha256 == Sha256::digest(command.encode_to_vec()).to_vec());
    let good = prevented(&n, &req);
    for change in 0..18 {
        let mut bad = good.clone();
        let k = bad.observation.as_mut().unwrap();
        let wire = k.correlation.as_mut().unwrap();
        let cj = bad.cj.as_mut().unwrap();
        let sj = bad.sj.as_mut().unwrap();
        let other = Uuid::now_v7().to_string();
        match change {
            0 => k.observation_id = other,
            1 => k.offer_id = other,
            2 => wire.request_id = other,
            3 => wire.command_id = other,
            4 => wire.execution_id = other,
            5 => wire.execution_generation += 1,
            6 => wire.dispatch_attempt += 1,
            7 => k.sj_journal_id = other,
            8 => sj.journal_id = other,
            9 => sj.through_seq = Some(2),
            10 => sj.frame_observed = None,
            11 => cj.journal_id = other,
            12 => cj.acked_seq_known_to_worker = 3,
            13 => cj.first_stored_seq = 3,
            14 => {
                cj.first_stored_seq = 1;
                cj.last_seq = 0;
                cj.acked_seq_known_to_worker = 0;
            }
            15 => bad.receipt = Receipt::Pending as i32,
            16 => bad.disposition = Disposition::PreIpc as i32,
            _ => sj.intent_seq = Some(4),
        }
        reply(&n, bad).await;
    }
    reply(&n, good.clone()).await;
    reply(&n, good.clone()).await;
    let candidate = pending.wait().await.unwrap();
    assert_eq!(candidate.fence, GrantFence::Attempted);
    assert_eq!(candidate.disposition, Disposition::Prevented);
    assert_eq!(candidate.reply, good);
    assert_eq!(candidate.cj_lower_bound.last_seq, 1);
    assert_eq!(candidate.sj_lower_bound.last_seq, 3);
    assert!(
        duplicate
            .start(&pool, &LimitsConfig::default(), WAIT)
            .await
            .is_none()
    );
    assert_control_alive(&mut n.g.f.peer, 802).await;
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[tokio::test]
async fn fence_before_enqueue_is_one_shot_and_stop_progresses_without_reply() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let duplicate = grant.observer().unwrap();
    let pending = begin(&n, &grant).await;
    let req = request(&mut n).await;
    assert!(
        grant
            .enqueue(&pool, n.control(), &LimitsConfig::default())
            .await
            .is_err()
    );
    let marker = send_marker(&n).await;
    assert_eq!(
        delivered_wrappers(&drain_until_marker(&mut n.g.f.peer, marker).await),
        0
    );
    mutate_after_issue(&n, &draft, GrantMutation::Stop).await;
    reply(&n, prevented(&n, &req)).await;
    assert!(pending.wait().await.is_none());
    assert!(
        duplicate
            .start(&pool, &LimitsConfig::default(), WAIT)
            .await
            .is_none()
    );
    settle_mutation_postcondition(&n, &draft, GrantMutation::Stop).await;
    assert_control_alive(&mut n.g.f.peer, 803).await;
    shutdown(n).await;
}

#[cfg(feature = "fault-injection")]
async fn fence_during_send(pool: PgPool, before_yield: bool) {
    use canterlot_hub::fault_injection::Point;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let observer = grant.observer().unwrap();
    let pause = n.g.f.hub.faults.pause_next(if before_yield {
        Point::BeforePrivateDeliveryYield
    } else {
        Point::BeforeCommandSend
    });
    grant
        .enqueue(&pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let resume = timeout(WAIT, pause).await.unwrap().unwrap();
    let first = send_marker(&n).await;
    let pending = observer
        .start(&pool, &LimitsConfig::default(), WAIT)
        .await
        .unwrap();
    let last = send_marker(&n).await;
    resume.send(()).unwrap();
    let frames = drain_until_marker(&mut n.g.f.peer, last).await;
    assert_eq!(delivered_wrappers(&frames), 0);
    let mut expected = Vec::new();
    let mut observation = None;
    for frame in frames {
        match frame.msg {
            Some(Down::GoNativeInputReconcileRequest(req)) => {
                expected.push(None);
                observation = Some(req);
            }
            Some(Down::Command(command)) => {
                expected.push(Some(command.command_id.parse().unwrap()))
            }
            _ => {}
        }
    }
    assert_eq!(expected, [Some(first), None, Some(last)]);
    let mut cut = prevented(&n, &observation.unwrap());
    cut.sj = None;
    cut.receipt = Receipt::Absent as i32;
    cut.disposition = Disposition::PreIpc as i32;
    reply(&n, cut).await;
    let candidate = pending.wait().await.unwrap();
    assert_eq!(
        candidate.fence,
        if before_yield {
            GrantFence::Attempted
        } else {
            GrantFence::Queued
        }
    );
    assert_eq!(candidate.disposition, Disposition::PreIpc);
    assert_after_issue_charge(&n, &draft).await;
    assert_control_alive(&mut n.g.f.peer, 804).await;
    shutdown(n).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn dequeued_wrapper_cannot_follow_observation() {
    let pool = testkit::db().await;
    fence_during_send(pool, false).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn attempted_before_yield_cannot_follow_observation() {
    let pool = testkit::db().await;
    fence_during_send(pool, true).await;
}

#[tokio::test]
async fn missing_original_cursors_refuse_without_reconstructing_remote_state() {
    let pool = testkit::db().await;
    let mut n = GrantNative::with_offers(pool.clone(), &[V1_PROOF]).await;
    let draft = n.draft("synthetic no cursors");
    n.submit(&draft).await;
    let (ticket, _, _) = n.indicated_ticket(&draft, None, Some(true)).await;
    let grant = n.issue(ticket).await.unwrap();
    assert!(
        grant
            .observer()
            .unwrap()
            .start(&pool, &LimitsConfig::default(), WAIT)
            .await
            .is_none()
    );
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[tokio::test]
async fn late_reply_after_waiter_drop_cannot_revive_grant() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let duplicate = grant.observer().unwrap();
    let pending = begin(&n, &grant).await;
    let req = request(&mut n).await;
    drop(pending);
    reply(&n, prevented(&n, &req)).await;
    assert!(
        duplicate
            .start(&pool, &LimitsConfig::default(), WAIT)
            .await
            .is_none()
    );
    assert!(
        grant
            .enqueue(&pool, n.control(), &LimitsConfig::default())
            .await
            .is_err()
    );
    assert_control_alive(&mut n.g.f.peer, 805).await;
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[tokio::test]
async fn replacement_data_invalidates_buffered_candidate() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool).await;
    let pending = begin(&n, &grant).await;
    let req = request(&mut n).await;
    reply(&n, prevented(&n, &req)).await;
    assert_control_alive(&mut n.g.f.peer, 806).await;
    drop(n.g.data_tx.take());
    wait_data_detached(&n).await;
    n.g.attach_replacement_data().await;
    assert!(pending.wait().await.is_none());
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[tokio::test]
async fn same_hello_id_cannot_complete_original_request() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool).await;
    let pending = begin(&n, &grant).await;
    let req = request(&mut n).await;
    let before = n.control().incarnation();
    let mut caps = GRANT_OFFERS.to_vec();
    caps.push(V1_PROOF);
    n.g.f.peer =
        n.g.f
            .peer
            .reconnect_reusing_id(&n.g.f.hub, &n.g.f.machine, &caps)
            .await;
    n.g.replace_report("reused").await;
    assert_ne!(before, n.control().incarnation());
    reply(&n, prevented(&n, &req)).await;
    assert!(pending.wait().await.is_none());
    assert_control_alive(&mut n.g.f.peer, 807).await;
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[tokio::test]
async fn credential_revocation_beats_buffered_reply() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let pending = begin(&n, &grant).await;
    let req = request(&mut n).await;
    reply(&n, prevented(&n, &req)).await;
    assert_control_alive(&mut n.g.f.peer, 808).await;
    assert!(
        machines::revoke(&pool, n.g.f.machine.machine_id)
            .await
            .unwrap()
    );
    assert!(pending.wait().await.is_none());
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[tokio::test]
async fn dropped_reply_expires_without_a_second_request() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let duplicate = grant.observer().unwrap();
    let pending = begin(&n, &grant).await;
    let req = request(&mut n).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::time::resume();
    assert!(pending.wait().await.is_none());
    reply(&n, prevented(&n, &req)).await;
    assert!(
        duplicate
            .start(&pool, &LimitsConfig::default(), WAIT)
            .await
            .is_none()
    );
    assert_control_alive(&mut n.g.f.peer, 809).await;
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[tokio::test]
async fn lost_ack_is_not_an_observer_or_delivery_right() {
    let pool = testkit::db().await;
    let mut n = GrantNative::with_history(pool.clone(), &[V1_PROOF], Some(Uuid::now_v7())).await;
    let draft = n.draft("synthetic lost ack");
    n.submit(&draft).await;
    let (ticket, request, offer) = n.indicated_ticket(&draft, None, Some(true)).await;
    assert!(matches!(
        ticket
            .test_lost_ack_issue(&pool, n.control(), &LimitsConfig::default())
            .await,
        Err(testkit::NativeGrantError::Ambiguous)
    ));
    assert_eq!(
        association::rows(&pool).await,
        [(offer, request, 1, Some(1))]
    );
    reply(&n, Reply::default()).await;
    let marker = send_marker(&n).await;
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert_eq!(delivered_wrappers(&frames), 0);
    assert!(
        !frames
            .iter()
            .any(|f| matches!(f.msg, Some(Down::GoNativeInputReconcileRequest(_))))
    );
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn blocked_observation_rechecks_cancellation_and_drops_raw_copies() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool).await;
    let pause =
        n.g.f
            .hub
            .faults
            .pause_next(canterlot_hub::fault_injection::Point::BeforeCommandSend);
    let pending = begin(&n, &grant).await;
    let resume = timeout(WAIT, pause).await.unwrap().unwrap();
    mutate_after_issue(&n, &draft, GrantMutation::Cancel).await;
    let sender =
        n.g.f
            .hub
            .registry
            .command_sender(n.g.f.machine.machine_id)
            .unwrap();
    sender
        .try_send(pb::ControlDown {
            msg: Some(Down::GoNativeInputReconcileRequest(
                ObservationRequest::default(),
            )),
        })
        .unwrap();
    let marker = send_marker(&n).await;
    resume.send(()).unwrap();
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert!(
        !frames
            .iter()
            .any(|f| matches!(f.msg, Some(Down::GoNativeInputReconcileRequest(_))))
    );
    assert!(pending.wait().await.is_none());
    settle_mutation_postcondition(&n, &draft, GrantMutation::Cancel).await;
    assert_control_alive(&mut n.g.f.peer, 810).await;
    shutdown(n).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn dropped_waiter_fences_queued_wrapper_and_queued_observation() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let observer = grant.observer().unwrap();
    let pause =
        n.g.f
            .hub
            .faults
            .pause_next(canterlot_hub::fault_injection::Point::BeforeCommandSend);
    let first = send_marker(&n).await;
    let resume = timeout(WAIT, pause).await.unwrap().unwrap();
    grant
        .enqueue(&pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let pending = observer
        .start(&pool, &LimitsConfig::default(), WAIT)
        .await
        .unwrap();
    drop(pending);
    let marker = send_marker(&n).await;
    resume.send(()).unwrap();
    let frames = drain_until_marker(&mut n.g.f.peer, marker).await;
    assert!(
        frames
            .iter()
            .any(|f| matches!(&f.msg,Some(Down::Command(c)) if c.command_id==first.to_string()))
    );
    assert_eq!(delivered_wrappers(&frames), 0);
    assert!(
        !frames
            .iter()
            .any(|f| matches!(f.msg, Some(Down::GoNativeInputReconcileRequest(_))))
    );
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[tokio::test]
async fn stored_receipt_permits_only_a_covering_correlated_cut() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let observer = grant.observer().unwrap();
    grant
        .enqueue(&pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let marker = send_marker(&n).await;
    assert_eq!(
        delivered_wrappers(&drain_until_marker(&mut n.g.f.peer, marker).await),
        1
    );
    commit_ingest(
        &pool,
        n.g.f.machine.machine_id,
        &n.g.f.machine.token,
        JournalKind::Cj,
        n.cj,
        2,
        vec![stored_body(&draft.command.to_string(), 1)],
    )
    .await;
    let pending = observer
        .start(&pool, &LimitsConfig::default(), WAIT)
        .await
        .unwrap();
    let req = request(&mut n).await;
    let mut cut = prevented(&n, &req);
    cut.sj = None;
    cut.receipt = Receipt::Pending as i32;
    cut.disposition = Disposition::PreIpc as i32;
    reply(&n, cut.clone()).await;
    assert_eq!(pending.wait().await.unwrap().reply, cut);
    assert_eq!(input_row(&n, draft.input).await.0, "on_machine");
    assert_eq!(grant_counts(&n).await.intents, 1);
    shutdown(n).await;
}

#[tokio::test]
async fn historical_intent_is_provisional_and_never_resends() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let observer = grant.observer().unwrap();
    grant
        .enqueue(&pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let marker = send_marker(&n).await;
    assert_eq!(
        delivered_wrappers(&drain_until_marker(&mut n.g.f.peer, marker).await),
        1
    );
    let pending = observer
        .start(&pool, &LimitsConfig::default(), WAIT)
        .await
        .unwrap();
    let req = request(&mut n).await;
    let mut intent = prevented(&n, &req);
    intent.cj = None;
    intent.receipt = Receipt::Unspecified as i32;
    intent.disposition = Disposition::Intent as i32;
    let sj = intent.sj.as_mut().unwrap();
    sj.through_seq = None;
    sj.intent_seq = Some(4);
    reply(&n, intent).await;
    assert_eq!(
        pending.wait().await.unwrap().disposition,
        Disposition::Intent
    );
    assert_after_issue_charge(&n, &draft).await;
    assert_control_alive(&mut n.g.f.peer, 811).await;
    shutdown(n).await;
}

#[tokio::test]
async fn lost_version_after_send_refuses_a_buffered_reply() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let pending = begin(&n, &grant).await;
    let req = request(&mut n).await;
    reply(&n, prevented(&n, &req)).await;
    assert_control_alive(&mut n.g.f.peer, 812).await;
    remove_version(&pool).await;
    assert!(pending.wait().await.is_none());
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[path = "observation/first_turn.rs"]
mod first_turn;

#[path = "observation/result.rs"]
mod result;
