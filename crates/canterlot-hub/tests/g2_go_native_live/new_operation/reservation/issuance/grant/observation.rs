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
