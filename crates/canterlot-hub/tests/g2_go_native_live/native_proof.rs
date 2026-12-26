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

async fn prove_in(
    f: &Fixture,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    binding: &pb::GoNativeExecutionBinding,
    limits: &LimitsConfig,
) -> Option<approval::ExecutionProof> {
    let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    approval::prove_execution_in_tx(tx, &f.hub.registry, control, binding, limits)
        .await
        .unwrap()
}

async fn proves(f: &Fixture, binding: &pb::GoNativeExecutionBinding) -> bool {
    let mut tx = f.pool.begin().await.unwrap();
    let proof = prove_in(f, &mut tx, binding, &LimitsConfig::default()).await;
    tx.commit().await.unwrap();
    proof.is_some()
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

async fn named_fixture(pool: PgPool) -> (Fixture, pb::GoNativeExecutionBinding) {
    let f = Fixture::new(pool).await;
    let receipt = f.approve(MAIN.0).await;
    let binding = active_binding(&f, &receipt).await;
    activate(&f).await;
    reading_now(&f).await;
    assert!(proves(&f, &binding).await);
    (f, binding)
}

#[tokio::test]
async fn paid_proof_checks_each_binding_field_and_does_not_mutate_quota() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let before = f.quota_counts().await;
    let other = Uuid::now_v7().to_string();
    let mutations: [fn(&mut pb::GoNativeExecutionBinding, &str); 12] = [
        |b, id| b.approval_request_id = id.into(),
        |b, id| b.native_profile_id = id.into(),
        |b, id| b.native_revision = id.into(),
        |b, id| b.source_profile_id = id.into(),
        |b, id| b.source_binding_revision = id.into(),
        |b, id| b.target_machine_id = id.into(),
        |b, id| b.restore_generation = id.into(),
        |b, _| b.account_revision += 1,
        |b, _| b.pair_generation += 1,
        |b, _| b.usage_source = PI.1.into(),
        |b, _| b.model = MODEL_SECOND.into(),
        |b, _| b.pricing = pb::GoPricing::Free as i32,
    ];
    let mut tx = f.pool.begin().await.unwrap();
    for mutate in mutations {
        let mut proposed = binding.clone();
        mutate(&mut proposed, &other);
        assert!(
            prove_in(&f, &mut tx, &proposed, &LimitsConfig::default())
                .await
                .is_none()
        );
    }
    let proof = prove_in(&f, &mut tx, &binding, &LimitsConfig::default())
        .await
        .unwrap();
    let approval::ExecutionMeasurement::Paid(snapshot) = proof.measurement else {
        panic!("paid control must carry a measurement");
    };
    assert_eq!(snapshot.attempt, before.2.last_success_attempt.unwrap());
    assert_eq!(
        proof.approval.request_id.to_string(),
        binding.approval_request_id
    );
    tx.commit().await.unwrap();
    assert_eq!(f.quota_counts().await, before);
}

#[tokio::test]
async fn paid_proof_denies_window_age_floor_restore_and_drain_boundaries() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let limits = LimitsConfig {
        stale_after: Duration::from_secs(3600),
        ..LimitsConfig::default()
    };
    let statements = [
        "update go_usage_snapshots set rolling_percent=100",
        "update go_usage_snapshots set weekly_status='rate_limited'",
        "update go_usage_snapshots set monthly_resets_at=clock_timestamp()",
        "update go_usage_snapshots set hub_started_at=clock_timestamp()-interval '5 minutes'",
        "update go_usage_snapshots set hub_received_at=clock_timestamp()+interval '1 minute'",
        "update go_native_owner_approvals set attempt_floor=1",
        "update quota_pair_lifecycle set activation_attempt_floor=1",
        "update quota_pair_lifecycle set polling_machine_id=gen_random_uuid()",
        "update installation set restore_generation=gen_random_uuid()",
        "insert into go_legacy_drain(owner_id,machine_id,account,untracked)
         select owner_id,polling_machine_id,account,false from quota_pair_lifecycle",
    ];
    for statement in statements {
        let mut tx = f.pool.begin().await.unwrap();
        sqlx::raw_sql(statement).execute(&mut *tx).await.unwrap();
        assert!(
            prove_in(&f, &mut tx, &binding, &limits).await.is_none(),
            "{statement}"
        );
        tx.rollback().await.unwrap();
    }
    assert!(proves(&f, &binding).await);
    let mut tx = f.pool.begin().await.unwrap();
    let no_age = LimitsConfig {
        stale_after: Duration::ZERO,
        ..limits
    };
    assert!(prove_in(&f, &mut tx, &binding, &no_age).await.is_none());
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn paid_proof_requires_new_samples_and_receipts_after_activation_and_revision_aba() {
    let pool = testkit::db().await;
    let (mut f, binding) = named_fixture(pool).await;
    sqlx::query("update quota_pair_lifecycle set converted_at=converted_at+interval '1 second'")
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(
        !proves(&f, &binding).await,
        "same confirmation, new activation"
    );
    reading_now(&f).await;
    assert!(proves(&f, &binding).await);

    let mut revised = catalog();
    revised.entries[0].native_revision = Uuid::now_v7().to_string();
    f.report("revised", declarations(), revised).await;
    assert!(!proves(&f, &binding).await);
    f.report("reverted", declarations(), catalog()).await;
    assert!(!proves(&f, &binding).await);
    let receipt = f.approve(MAIN.0).await;
    let renewed = active_binding(&f, &receipt).await;
    assert!(!proves(&f, &renewed).await, "new receipt has its own floor");
    reading_now(&f).await;
    assert!(proves(&f, &renewed).await);
    assert!(!proves(&f, &binding).await);
    assert!(
        approval::disable(&f.pool, &f.hub.registry, f.scope(), MAIN.0)
            .await
            .unwrap()
    );
    assert!(!proves(&f, &renewed).await);
}

fn free_price_registry(f: &Fixture) -> canterlot_hub::session::Registry {
    let prices =
        canterlot_hub::pricing::PriceBook::with_overrides(&std::collections::BTreeMap::from([(
            MODEL.into(),
            canterlot_hub::config::PriceConfig {
                input: 0.0,
                output: 0.0,
                cache_read: None,
                cache_write: None,
            },
        )]));
    f.hub
        .registry
        .clone()
        .with_named_authority(std::sync::Arc::new(
            canterlot_hub::go_policy::PolicyNamedAuthority::new(prices),
        ))
}

#[tokio::test]
async fn stale_registry_credential_denies_free_and_paid_even_with_a_live_replacement() {
    let pool = testkit::db().await;
    let (f, paid) = named_fixture(pool).await;
    let scope = f.scope();
    let control = approval::ExecutionControl::capture(&f.hub.registry, scope).unwrap();
    let free_registry = free_price_registry(&f);
    let mut free = paid.clone();
    free.pricing = pb::GoPricing::Free as i32;
    let limits = LimitsConfig::default();
    let mut control_tx = f.pool.begin().await.unwrap();
    let free_control =
        approval::prove_execution_in_tx(&mut control_tx, &free_registry, control, &free, &limits)
            .await
            .unwrap()
            .unwrap();
    assert!(matches!(
        free_control.measurement,
        approval::ExecutionMeasurement::Free
    ));
    control_tx.commit().await.unwrap();

    let (mut rotation, _) = machines::begin_rotation_keep_revoked(&f.pool, scope.machine)
        .await
        .unwrap()
        .unwrap();
    let counts: (i64, i64) = sqlx::query_as(
        "select count(*) filter (where revoked_at is null),
                count(*) filter (where revoked_at is not null)
           from machine_credentials where machine_id=$1",
    )
    .bind(scope.machine)
    .fetch_one(&mut *rotation)
    .await
    .unwrap();
    assert_eq!(counts, (1, 1));
    assert_eq!(
        approval::ExecutionControl::capture(&f.hub.registry, scope),
        Some(control),
        "rotation is uncommitted and registry still holds the old session"
    );

    let paid_proof =
        approval::prove_execution_in_tx(&mut rotation, &f.hub.registry, control, &paid, &limits)
            .await
            .unwrap();
    let free_proof =
        approval::prove_execution_in_tx(&mut rotation, &free_registry, control, &free, &limits)
            .await
            .unwrap();
    rotation.rollback().await.unwrap();
    assert!(
        proves(&f, &paid).await,
        "rollback preserves the original control"
    );
    assert_eq!(
        (paid_proof.is_some(), free_proof.is_some()),
        (false, false),
        "neither pricing class can use the revoked credential of the captured session"
    );
}

#[tokio::test]
async fn free_proof_requires_explicit_price_but_no_measurement() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let receipt = f.approve(MAIN.0).await;
    let mut binding = active_binding(&f, &receipt).await;
    binding.pricing = pb::GoPricing::Free as i32;
    activate(&f).await;
    assert!(!proves(&f, &binding).await);
    let registry = free_price_registry(&f);
    let control = approval::ExecutionControl::capture(&registry, f.scope()).unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    let proof = approval::prove_execution_in_tx(
        &mut tx,
        &registry,
        control,
        &binding,
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(
        proof.measurement,
        approval::ExecutionMeasurement::Free
    ));
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn captured_control_and_catalog_are_revalidated() {
    let pool = testkit::db().await;
    let (mut f, binding) = named_fixture(pool).await;
    let old_control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    let mut changed = catalog();
    changed.entries[0].models = vec![model(MODEL_SECOND, &["low"], "low")];
    f.report("model-replaced", declarations(), changed).await;
    assert!(!proves(&f, &binding).await);
    f.peer = f
        .peer
        .reconnect_reusing_id(&f.hub, &f.machine, &[PILOT, V1, NATIVE])
        .await;
    f.report("replacement-control", declarations(), catalog())
        .await;
    reading_now(&f).await;
    let new_control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    assert_ne!(old_control.incarnation(), new_control.incarnation());
    assert!(
        proves(&f, &binding).await,
        "replacement with the same Hello UUID has a valid current reading"
    );
    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        approval::prove_execution_in_tx(
            &mut tx,
            &f.hub.registry,
            old_control,
            &binding,
            &LimitsConfig::default(),
        )
        .await
        .unwrap()
        .is_none()
    );
    tx.commit().await.unwrap();
}

fn start_non_ready_writer(mut peer: Peer) -> tokio::task::JoinHandle<()> {
    let mut declared = declarations();
    declared.sources.truncate(1);
    declared.sources[0].source_state = pb::GoSourceState::Changed as i32;
    let report = report("sibling-non-ready", Some(declared), None);
    tokio::spawn(async move { peer.commit(report).await })
}

async fn wait_blocking_query(pool: &PgPool, holder: i32, prefix: &str) -> i32 {
    timeout(WAIT, async {
        loop {
            let waiter = sqlx::query_scalar(
                "select pid from pg_stat_activity where datname=current_database()
                  and $1=any(pg_blocking_pids(pid)) and query like $2 limit 1",
            )
            .bind(holder)
            .bind(prefix)
            .fetch_optional(pool)
            .await
            .unwrap();
            if let Some(waiter) = waiter {
                return waiter;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("backend must reach the expected lock")
}

async fn sibling(f: &Fixture) -> (NewMachine, Peer) {
    let machine = machines::add(&f.pool, f.scope().owner, "synthetic-sibling")
        .await
        .unwrap();
    let peer = Peer::connect(&f.hub, &machine, &[PILOT, V1]).await;
    (machine, peer)
}

#[tokio::test]
async fn proof_holds_owner_lock_through_commit_against_a_new_non_ready_declaration() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let (_, peer) = sibling(&f).await;
    let mut tx = f.pool.begin().await.unwrap();
    let pid = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert!(
        prove_in(&f, &mut tx, &binding, &LimitsConfig::default())
            .await
            .is_some()
    );
    let writer = start_non_ready_writer(peer);
    wait_blocking_query(&f.pool, pid, "select pg_advisory_xact_lock%").await;
    assert!(
        prove_in(&f, &mut tx, &binding, &LimitsConfig::default())
            .await
            .is_some()
    );
    tx.commit().await.unwrap();
    writer.await.unwrap();
    assert!(!proves(&f, &binding).await);
}

#[tokio::test]
async fn writer_first_invalidates_proof_after_waiting_for_new_non_ready_declaration() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let (machine, peer) = sibling(&f).await;
    let mut held = f.pool.begin().await.unwrap();
    let pid = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *held)
        .await
        .unwrap();
    sqlx::query("select id from machines where id=$1 for update")
        .bind(machine.machine_id)
        .execute(&mut *held)
        .await
        .unwrap();
    let writer = start_non_ready_writer(peer);
    let writer_pid = wait_blocking_query(&f.pool, pid, "select %machines%").await;
    let pool = f.pool.clone();
    let registry = f.hub.registry.clone();
    let control = approval::ExecutionControl::capture(&registry, f.scope()).unwrap();
    let proof = tokio::spawn(async move {
        let mut tx = pool.begin().await.unwrap();
        let proof = approval::prove_execution_in_tx(
            &mut tx,
            &registry,
            control,
            &binding,
            &LimitsConfig::default(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        proof.is_some()
    });
    wait_blocking_query(&f.pool, writer_pid, "select pg_advisory_xact_lock%").await;
    held.commit().await.unwrap();
    writer.await.unwrap();
    assert!(!proof.await.unwrap());
}
