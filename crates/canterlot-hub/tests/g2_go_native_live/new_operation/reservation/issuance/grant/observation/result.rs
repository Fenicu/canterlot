use super::*;

async fn recorded(pool: &PgPool, issuance: Uuid) -> Option<serde_json::Value> {
    sqlx::query_scalar(
        "select to_jsonb(o) from go_native_input_observations o where issuance_id=$1",
    )
    .bind(issuance)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn finish(pending: PendingInputObservation) -> Option<testkit::RecordedInputObservation> {
    pending.wait_and_record().await.unwrap()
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
            (select count(*) from go_completed_paid_workload where owner_id=$4),
            (select count(*) from go_purged_paid_workload where owner_id=$4),
            (select count(*) from commands where conversation_id=$3))",
    )
    .bind(draft.command)
    .bind(draft.input)
    .bind(n.conversation)
    .bind(n.owner())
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
    attempt(&mut n, grant).await;
    if receipt != Receipt::Absent {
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
    let proof = finish(pending).await;
    assert_eq!(image(&n, &draft).await, before);
    assert!(
        second
            .start(&pool, &LimitsConfig::default(), WAIT)
            .await
            .is_none()
    );
    assert_control_alive(&mut n.g.f.peer, 913).await;
    let row = recorded(&pool, issuance).await;
    if let Some(proof) = &proof {
        assert_eq!(proof.issuance_id(), issuance);
        assert_eq!(proof.observation_id().to_string(), nonce);
        assert_eq!(
            proof.revalidate().await.unwrap(),
            testkit::InputObservationCurrency::Current
        );
    }
    shutdown(n).await;
    let row = row.expect("authenticated covered fence must record a durable observation");
    assert!(proof.is_some(), "caller receives the committed result");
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
    assert!(finish(pending).await.is_none());
    assert!(recorded(&pool, issuance).await.is_none());
    assert_eq!(image(&n, &draft).await, before);
    assert_control_alive(&mut n.g.f.peer, 914).await;
    shutdown(n).await;
}

#[tokio::test]
async fn targeted_record_past_attested_cut_cannot_record() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let issuance = grant.issuance_id();
    let observer = grant.observer().unwrap();
    attempt(&mut n, grant).await;
    let pending = begin_observer(&n, observer).await;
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
    assert!(finish(pending).await.is_none());
    assert!(recorded(&pool, issuance).await.is_none());
    assert_eq!(image(&n, &draft).await, before);
    assert_control_alive(&mut n.g.f.peer, 915).await;
    shutdown(n).await;
}

#[tokio::test]
async fn stop_after_authenticated_reply_cannot_record() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let issuance = grant.issuance_id();
    let observer = grant.observer().unwrap();
    attempt(&mut n, grant).await;
    let pending = begin_observer(&n, observer).await;
    let req = request(&mut n).await;
    reply(&n, cut(&n, &req, Receipt::Absent)).await;
    assert_control_alive(&mut n.g.f.peer, 916).await;
    mutate_after_issue(&n, &draft, GrantMutation::Stop).await;
    let before = image(&n, &draft).await;
    assert!(finish(pending).await.is_none());
    assert!(recorded(&pool, issuance).await.is_none());
    assert_eq!(image(&n, &draft).await, before);
    settle_mutation_postcondition(&n, &draft, GrantMutation::Stop).await;
    shutdown(n).await;
}

#[tokio::test]
async fn replaced_data_after_authenticated_reply_cannot_record() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let before = image(&n, &draft).await;
    let issuance = grant.issuance_id();
    let observer = grant.observer().unwrap();
    attempt(&mut n, grant).await;
    let pending = begin_observer(&n, observer).await;
    let req = request(&mut n).await;
    reply(&n, cut(&n, &req, Receipt::Absent)).await;
    assert_control_alive(&mut n.g.f.peer, 917).await;
    drop(n.g.data_tx.take());
    wait_data_detached(&n).await;
    n.g.attach_replacement_data().await;
    assert!(finish(pending).await.is_none());
    assert!(recorded(&pool, issuance).await.is_none());
    assert_eq!(image(&n, &draft).await, before);
    shutdown(n).await;
}

#[cfg(feature = "fault-injection")]
mod concurrent {
    use super::*;
    use testkit::InputObservationCurrency;

    async fn saw_backlog(signal: &tokio::sync::Notify) {
        timeout(WAIT, signal.notified())
            .await
            .expect("recorder must see the actual durable backlog");
    }

    #[tokio::test]
    async fn observed_prevention_waits_for_both_real_ingest_cuts() {
        let pool = testkit::db().await;
        let (mut n, draft, grant) = issued(pool.clone()).await;
        let issuance = grant.issuance_id();
        let observer = grant.observer().unwrap();
        attempt(&mut n, grant).await;
        let pending = begin_observer(&n, observer).await;
        let signal = pending.test_backlog_signal();
        let req = request(&mut n).await;
        let decision = tokio::spawn(finish(pending));
        reply(&n, prevented(&n, &req)).await;
        saw_backlog(&signal).await;
        assert!(recorded(&pool, issuance).await.is_none());

        // Первый настоящий ingest меняет состояние квитанции, оставляя
        // SJ за разрезом. Следующая проверка всё ещё не может записать ответ.
        apply(
            &n,
            JournalKind::Cj,
            2,
            vec![stored_body(&draft.command.to_string(), 1)],
        )
        .await;
        saw_backlog(&signal).await;
        assert!(recorded(&pool, issuance).await.is_none());
        let before = image(&n, &draft).await;
        apply(&n, JournalKind::Sj, 4, vec![diagnostic(&n)]).await;
        let proof = timeout(WAIT, decision).await.unwrap().unwrap().unwrap();
        assert_eq!(
            proof.revalidate().await.unwrap(),
            InputObservationCurrency::Current
        );
        assert_eq!(image(&n, &draft).await, before);
        assert_control_alive(&mut n.g.f.peer, 918).await;
        shutdown(n).await;
    }

    async fn loses_during_backlog(pool: PgPool, replace_data: bool) {
        let (mut n, draft, grant) = issued(pool.clone()).await;
        let issuance = grant.issuance_id();
        let observer = grant.observer().unwrap();
        attempt(&mut n, grant).await;
        let pending = begin_observer(&n, observer).await;
        let signal = pending.test_backlog_signal();
        let req = request(&mut n).await;
        let mut value = cut(&n, &req, Receipt::Absent);
        value.cj.as_mut().unwrap().last_seq = 2;
        let decision = tokio::spawn(finish(pending));
        reply(&n, value).await;
        saw_backlog(&signal).await;
        if replace_data {
            drop(n.g.data_tx.take());
            wait_data_detached(&n).await;
            n.g.attach_replacement_data().await;
        } else {
            mutate_after_issue(&n, &draft, GrantMutation::Stop).await;
            settle_mutation_postcondition(&n, &draft, GrantMutation::Stop).await;
        }
        let before = image(&n, &draft).await;
        apply(
            &n,
            JournalKind::Cj,
            2,
            vec![stored_body(&Uuid::now_v7().to_string(), 1)],
        )
        .await;
        assert!(timeout(WAIT, decision).await.unwrap().unwrap().is_none());
        assert!(recorded(&pool, issuance).await.is_none());
        assert_eq!(image(&n, &draft).await, before);
        assert_control_alive(&mut n.g.f.peer, 919).await;
        shutdown(n).await;
    }

    #[tokio::test]
    async fn real_stop_wins_against_waiting_recorder() {
        loses_during_backlog(testkit::db().await, false).await;
    }

    #[tokio::test]
    async fn original_data_replacement_wins_against_waiting_recorder() {
        loses_during_backlog(testkit::db().await, true).await;
    }
}

#[tokio::test]
async fn late_authenticated_conflict_leaves_history_but_invalidates_current_evidence() {
    use testkit::InputObservationCurrency;
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let issuance = grant.issuance_id();
    let observer = grant.observer().unwrap();
    attempt(&mut n, grant).await;
    let pending = begin_observer(&n, observer).await;
    let req = request(&mut n).await;
    reply(&n, cut(&n, &req, Receipt::Absent)).await;
    let proof = finish(pending).await.unwrap();
    let historical = recorded(&pool, issuance).await.unwrap();
    let before = image(&n, &draft).await;
    let unrelated = stored_body(&Uuid::now_v7().to_string(), 1);
    apply(&n, JournalKind::Cj, 2, vec![unrelated.clone()]).await;
    apply(&n, JournalKind::Cj, 2, vec![unrelated]).await;
    assert_eq!(
        proof.revalidate().await.unwrap(),
        InputObservationCurrency::Current
    );

    apply(
        &n,
        JournalKind::Cj,
        3,
        vec![stored_body(&draft.command.to_string(), 2)],
    )
    .await;
    assert_eq!(
        proof.revalidate().await.unwrap(),
        InputObservationCurrency::Historical
    );
    assert_eq!(recorded(&pool, issuance).await.unwrap(), historical);
    assert_eq!(image(&n, &draft).await, before);
    assert_control_alive(&mut n.g.f.peer, 920).await;
    assert!(
        sqlx::query("update go_native_input_observations set cj_head=cj_head where issuance_id=$1")
            .bind(issuance)
            .execute(&pool)
            .await
            .is_err(),
        "result is immutable"
    );
    shutdown(n).await;
}

async fn refused_reply(pool: PgPool, disposition: Disposition) {
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let before = image(&n, &draft).await;
    let issuance = grant.issuance_id();
    let observer = grant.observer().unwrap();
    attempt(&mut n, grant).await;
    let pending = begin_observer(&n, observer).await;
    let req = request(&mut n).await;
    let sj = (disposition == Disposition::Intent).then(|| pb::GoNativeInputSjEvidence {
        journal_id: n.sj.to_string(),
        through_seq: None,
        frame_observed: Some(true),
        intent_seq: Some(4),
    });
    reply(
        &n,
        Reply {
            observation: req.observation,
            disposition: disposition as i32,
            receipt: Receipt::Unspecified as i32,
            cj: None,
            sj,
        },
    )
    .await;
    assert!(finish(pending).await.is_none());
    assert!(recorded(&pool, issuance).await.is_none());
    assert_eq!(image(&n, &draft).await, before);
    assert_control_alive(&mut n.g.f.peer, 921).await;
    shutdown(n).await;
}

#[tokio::test]
async fn correlated_intent_cannot_record() {
    refused_reply(testkit::db().await, Disposition::Intent).await;
}

#[tokio::test]
async fn correlated_unknown_cannot_record() {
    refused_reply(testkit::db().await, Disposition::Unknown).await;
}

#[sqlx::test(migrations = false)]
async fn observation_upgrade_does_not_invent_a_provisional_result(pool: PgPool) {
    use canterlot_hub::db::{MIGRATOR, SchemaNewer, schema_newer_than};
    use sqlx::migrate::Migrator;
    let old = Migrator {
        migrations: MIGRATOR
            .iter()
            .filter(|m| m.version <= 236)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..Migrator::DEFAULT
    };
    old.run(&pool).await.unwrap();
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let observer = grant.observer().unwrap();
    let pending = begin(&n, &grant).await;
    let req = request(&mut n).await;
    reply(&n, cut(&n, &req, Receipt::Absent)).await;
    assert!(pending.wait().await.is_some());
    let before = image(&n, &draft).await;

    MIGRATOR.run(&pool).await.unwrap();
    assert_eq!(
        schema_newer_than(&pool, &old).await.unwrap(),
        Some(SchemaNewer {
            from: MIGRATOR.iter().last().unwrap().version,
            to: 236,
        })
    );
    assert!(recorded(&pool, grant.issuance_id()).await.is_none());
    assert!(
        observer
            .start(&pool, &LimitsConfig::default(), WAIT)
            .await
            .is_none()
    );
    assert_eq!(image(&n, &draft).await, before);
    shutdown(n).await;
}

#[tokio::test]
async fn reply_cannot_attest_an_image_before_the_original_wrapper() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let before = image(&n, &draft).await;
    let pending = begin(&n, &grant).await;
    let req = request(&mut n).await;
    reply(&n, cut(&n, &req, Receipt::Absent)).await;
    assert!(finish(pending).await.is_none());
    assert!(recorded(&pool, grant.issuance_id()).await.is_none());
    assert_eq!(image(&n, &draft).await, before);
    assert_control_alive(&mut n.g.f.peer, 922).await;
    shutdown(n).await;
}

#[tokio::test]
async fn historical_recording_does_not_require_a_new_usage_measurement() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let issuance = grant.issuance_id();
    let observer = grant.observer().unwrap();
    attempt(&mut n, grant).await;
    let pending = begin_observer(&n, observer).await;
    let req = request(&mut n).await;
    mutate_after_issue(&n, &draft, GrantMutation::ExpireQuota).await;
    let before = image(&n, &draft).await;
    reply(&n, cut(&n, &req, Receipt::Absent)).await;
    let proof = finish(pending).await.unwrap();
    assert!(recorded(&pool, issuance).await.is_some());
    assert_eq!(
        proof.revalidate().await.unwrap(),
        testkit::InputObservationCurrency::Current
    );
    assert_eq!(image(&n, &draft).await, before);
    assert_control_alive(&mut n.g.f.peer, 923).await;
    shutdown(n).await;
}

#[tokio::test]
async fn changed_assignment_source_cannot_record() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let issuance = grant.issuance_id();
    let observer = grant.observer().unwrap();
    attempt(&mut n, grant).await;
    let pending = begin_observer(&n, observer).await;
    let req = request(&mut n).await;
    sqlx::query("update quota_turn_assignments set completion_profile_id=$2 where turn_id=$1")
        .bind(draft.command)
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await
        .unwrap();
    let before = image(&n, &draft).await;
    reply(&n, cut(&n, &req, Receipt::Absent)).await;
    assert!(finish(pending).await.is_none());
    assert!(recorded(&pool, issuance).await.is_none());
    assert_eq!(image(&n, &draft).await, before);
    assert_control_alive(&mut n.g.f.peer, 924).await;
    shutdown(n).await;
}

#[tokio::test]
async fn dropped_reply_cannot_record_and_does_not_reopen_the_issuance() {
    let pool = testkit::db().await;
    let (mut n, draft, grant) = issued(pool.clone()).await;
    let issuance = grant.issuance_id();
    let observer = grant.observer().unwrap();
    let duplicate = grant.observer().unwrap();
    attempt(&mut n, grant).await;
    let before = image(&n, &draft).await;
    let pending = begin_observer(&n, observer).await;
    let req = request(&mut n).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::time::resume();
    assert!(finish(pending).await.is_none());
    reply(&n, cut(&n, &req, Receipt::Absent)).await;
    assert!(
        duplicate
            .start(&pool, &LimitsConfig::default(), WAIT)
            .await
            .is_none()
    );
    assert!(recorded(&pool, issuance).await.is_none());
    assert_eq!(image(&n, &draft).await, before);
    assert_control_alive(&mut n.g.f.peer, 925).await;
    shutdown(n).await;
}
