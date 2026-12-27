use super::*;

async fn recorded(pool: &PgPool, issuance: Uuid) -> Option<serde_json::Value> {
    let table: bool =
        sqlx::query_scalar("select to_regclass('go_native_input_observations') is not null")
            .fetch_one(pool)
            .await
            .unwrap();
    if !table {
        return None;
    }
    sqlx::query_scalar(
        "select to_jsonb(o) from go_native_input_observations o where issuance_id=$1",
    )
    .bind(issuance)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn finish(pending: PendingInputObservation) {
    // До появления регистратора здесь завершается существующий путь сверки.
    let _ = pending.wait().await;
}

async fn apply(n: &GrantNative, kind: JournalKind, first: u64, bodies: Vec<Body>) {
    let journal = match kind {
        JournalKind::Cj => n.cj,
        JournalKind::Sj => n.sj,
    };
    commit_ingest(
        &n.g.f.pool,
        n.g.f.machine.machine_id,
        &n.g.f.machine.token,
        kind,
        journal,
        first,
        bodies,
    )
    .await;
}

fn diagnostic(n: &GrantNative) -> Body {
    Body::AdapterDiagnostic(pb::AdapterDiagnostic {
        execution_id: n.execution.to_string(),
        ..Default::default()
    })
}

fn cut(n: &GrantNative, req: &ObservationRequest, receipt: Receipt) -> Reply {
    let mut value = prevented(n, req);
    if receipt != Receipt::ExactHandoff {
        value.disposition = Disposition::PreIpc as i32;
        value.receipt = receipt as i32;
        value.sj = None;
    }
    if receipt == Receipt::Absent {
        let cj = value.cj.as_mut().unwrap();
        cj.last_seq = 1;
        cj.first_stored_seq = 1;
    }
    value
}

async fn image(n: &GrantNative, draft: &GrantDraft) -> serde_json::Value {
    sqlx::query_scalar(
        "select jsonb_build_array(
            (select to_jsonb(a) from quota_turn_assignments a where turn_id=$1),
            (select to_jsonb(i) from go_native_transfer_intents i where command_id=$1),
            (select to_jsonb(c) from commands c where id=$1),
            (select to_jsonb(x) from inputs x where id=$2),
            (select jsonb_build_array(run_slot, run_slot_input_id, run_slot_attempt)
                from queue_state where conversation_id=$3),
            (select count(*) from runs where conversation_id=$3),
            (select count(*) from commands where conversation_id=$3))",
    )
    .bind(draft.command)
    .bind(draft.input)
    .bind(n.conversation)
    .fetch_one(&n.g.f.pool)
    .await
    .unwrap()
}

async fn attempt(n: &mut GrantNative, grant: PersistedInputGrant) {
    grant
        .enqueue(&n.g.f.pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let marker = send_marker(n).await;
    assert_eq!(
        delivered_wrappers(&drain_until_marker(&mut n.g.f.peer, marker).await),
        1,
    );
}

async fn begin_observer(
    n: &GrantNative,
    observer: testkit::NativeInputObserver,
) -> PendingInputObservation {
    observer
        .start(&n.g.f.pool, &LimitsConfig::default(), WAIT)
        .await
        .unwrap()
}

async fn positive(pool: PgPool, receipt: Receipt, frame_observed: bool) {
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let issuance = grant.issuance_id();
    let observer = grant.observer().unwrap();
    let second = grant.observer().unwrap();
    if receipt != Receipt::Absent {
        attempt(&mut n, grant).await;
        apply(
            &n,
            JournalKind::Cj,
            2,
            vec![stored_body(&draft.command.to_string(), 1)],
        )
        .await;
    }
    if receipt == Receipt::ExactHandoff {
        apply(&n, JournalKind::Sj, 4, vec![diagnostic(&n)]).await;
    }
    let before = image(&n, &draft).await;
    let pending = begin_observer(&n, observer).await;
    let req = request(&mut n).await;
    let mut value = cut(&n, &req, receipt);
    if let Some(sj) = value.sj.as_mut() {
        sj.frame_observed = Some(frame_observed);
    }
    let nonce = req.observation.as_ref().unwrap().observation_id.clone();
    reply(&n, value.clone()).await;
    reply(&n, value).await;
    finish(pending).await;
    assert_eq!(image(&n, &draft).await, before);
    assert!(
        second
            .start(&pool, &LimitsConfig::default(), WAIT)
            .await
            .is_none()
    );
    assert_control_alive(&mut n.g.f.peer, 913).await;
    let row = recorded(&pool, issuance).await;
    shutdown(n).await;
    let row = row.expect("authenticated covered fence must record a durable observation");
    assert_eq!(row["observation_id"], nonce);
    assert_eq!(
        row["sj_through"].as_u64(),
        (receipt == Receipt::ExactHandoff).then_some(4)
    );
}

#[tokio::test]
async fn records_pre_ipc_absent() {
    positive(testkit::db().await, Receipt::Absent, false).await;
}

#[tokio::test]
async fn records_pre_ipc_pending() {
    positive(testkit::db().await, Receipt::Pending, false).await;
}

#[tokio::test]
async fn records_prevented_before_frame() {
    positive(testkit::db().await, Receipt::ExactHandoff, false).await;
}

#[tokio::test]
async fn records_prevented_after_frame() {
    positive(testkit::db().await, Receipt::ExactHandoff, true).await;
}

#[tokio::test]
async fn missing_pending_receipt_cannot_record() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let issuance = grant.issuance_id();
    let observer = grant.observer().unwrap();
    attempt(&mut n, grant).await;
    apply(
        &n,
        JournalKind::Cj,
        2,
        vec![stored_body(&Uuid::now_v7().to_string(), 1)],
    )
    .await;
    let before = image(&n, &draft).await;
    let pending = begin_observer(&n, observer).await;
    let req = request(&mut n).await;
    reply(&n, cut(&n, &req, Receipt::Pending)).await;
    finish(pending).await;
    assert!(recorded(&pool, issuance).await.is_none());
    assert_eq!(image(&n, &draft).await, before);
    assert_control_alive(&mut n.g.f.peer, 914).await;
    shutdown(n).await;
}

#[tokio::test]
async fn targeted_record_past_attested_cut_cannot_record() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let pending = begin(&n, &grant).await;
    let req = request(&mut n).await;
    apply(
        &n,
        JournalKind::Cj,
        2,
        vec![stored_body(&draft.command.to_string(), 2)],
    )
    .await;
    let before = image(&n, &draft).await;
    reply(&n, cut(&n, &req, Receipt::Absent)).await;
    finish(pending).await;
    assert!(recorded(&pool, grant.issuance_id()).await.is_none());
    assert_eq!(image(&n, &draft).await, before);
    assert_control_alive(&mut n.g.f.peer, 915).await;
    shutdown(n).await;
}

#[tokio::test]
async fn stop_after_authenticated_reply_cannot_record() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let pending = begin(&n, &grant).await;
    let req = request(&mut n).await;
    reply(&n, cut(&n, &req, Receipt::Absent)).await;
    assert_control_alive(&mut n.g.f.peer, 916).await;
    mutate_after_issue(&n, &draft, GrantMutation::Stop).await;
    let before = image(&n, &draft).await;
    finish(pending).await;
    assert!(recorded(&pool, grant.issuance_id()).await.is_none());
    assert_eq!(image(&n, &draft).await, before);
    settle_mutation_postcondition(&n, &draft, GrantMutation::Stop).await;
    shutdown(n).await;
}

#[tokio::test]
async fn replaced_data_after_authenticated_reply_cannot_record() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let before = image(&n, &draft).await;
    let pending = begin(&n, &grant).await;
    let req = request(&mut n).await;
    reply(&n, cut(&n, &req, Receipt::Absent)).await;
    assert_control_alive(&mut n.g.f.peer, 917).await;
    drop(n.g.data_tx.take());
    wait_data_detached(&n).await;
    n.g.attach_replacement_data().await;
    finish(pending).await;
    assert!(recorded(&pool, grant.issuance_id()).await.is_none());
    assert_eq!(image(&n, &draft).await, before);
    shutdown(n).await;
}
