use super::*;

async fn active_binding(f: &Fixture, receipt: &ApprovalReceipt) -> pb::GoNativeExecutionBinding {
    let candidate = resolve(
        &f.pool,
        &f.hub,
        f.scope().owner,
        f.scope().machine,
        f.scope().control,
        f.scope().restore,
        MAIN.0,
    )
    .await
    .unwrap();
    let pair_generation = sqlx::query_scalar(
        "select pair_generation from go_native_owner_approvals where request_id=$1",
    )
    .bind(receipt.request_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    pb::GoNativeExecutionBinding {
        profile_name: candidate.profile_name,
        harness: candidate.harness,
        native_profile_id: candidate.native_profile_id.to_string(),
        native_revision: candidate.native_revision.to_string(),
        usage_source: candidate.usage_source,
        source_profile_id: candidate.source_profile_id.to_string(),
        source_binding_revision: candidate.source_binding_revision.to_string(),
        account_revision: candidate.account_revision,
        pair_generation,
        approval_request_id: receipt.request_id.to_string(),
        restore_generation: f.scope().restore.to_string(),
        target_machine_id: f.scope().machine.to_string(),
        model: MODEL.into(),
        pricing: pb::GoPricing::Paid as i32,
    }
}

async fn activate(f: &Fixture) {
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id,provider,account,mode,origin,converted_at,confirmation_id,polling_machine_id)
         values($1,'opencode',$2,'named','fresh',clock_timestamp(),$3,$4)",
    )
    .bind(f.scope().owner)
    .bind(MAIN.1)
    .bind(Uuid::now_v7())
    .bind(f.scope().machine)
    .execute(&f.pool)
    .await
    .unwrap();
}

async fn reading_now(f: &Fixture) -> PublishedSnapshot {
    let now = f.now().await;
    f.reading_at(MAIN.1, now, now).await
}

async fn proves(f: &Fixture, binding: &pb::GoNativeExecutionBinding) -> bool {
    matches!(
        f.eligible(&binding.profile_name).await,
        Eligibility::Fresh(receipt) if receipt.request_id.to_string() == binding.approval_request_id
    )
}

#[tokio::test]
async fn named_paid_proof_rejects_approval_only_trial() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let receipt = f.approve(MAIN.0).await;
    let binding = active_binding(&f, &receipt).await;
    let trial = reading_now(&f).await;
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Fresh(receipt));
    let trial_proof = proves(&f, &binding).await;

    activate(&f).await;
    let named = reading_now(&f).await;
    assert!(named.attempt > trial.attempt);
    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        go_usage::has_current_named_provenance_in_tx(
            &mut tx,
            f.scope().owner,
            MAIN.1,
            named.attempt
        )
        .await
        .unwrap(),
        "control: named poll really has current provenance"
    );
    tx.commit().await.unwrap();
    assert!(
        proves(&f, &binding).await,
        "control: post-activation paid poll"
    );
    assert!(
        !trial_proof,
        "approval-only Fresh trial must not prove paid execution"
    );
}
