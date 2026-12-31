use super::*;

async fn active_binding(f: &Fixture, receipt: &ApprovalReceipt) -> pb::GoNativeExecutionBinding {
    binding_for_profile(f, receipt, MAIN.0).await
}

async fn binding_for_profile(
    f: &Fixture,
    receipt: &ApprovalReceipt,
    profile: &str,
) -> pb::GoNativeExecutionBinding {
    let candidate = resolve(
        &f.pool,
        &f.hub,
        f.scope().owner,
        f.scope().machine,
        f.scope().control,
        f.scope().restore,
        profile,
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
    observe_backend(async || {
        sqlx::query_scalar(
            "select pid from pg_stat_activity where datname=current_database()
                  and $1=any(pg_blocking_pids(pid)) and query like $2 limit 1",
        )
        .bind(holder)
        .bind(prefix)
        .fetch_optional(pool)
        .await
        .unwrap()
    })
    .await
    .expect("backend must reach the expected lock")
}

async fn observe_backend<T>(mut observe: impl AsyncFnMut() -> Option<T>) -> Option<T> {
    timeout(WAIT, async {
        loop {
            if let Some(observation) = observe().await {
                return observation;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .ok()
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

mod new_operation {
    #[path = "ordinary_control.rs"]
    mod ordinary_control;
    #[path = "reservation.rs"]
    mod reservation;
    use super::*;
    use approval::{NewOperationDecision as Decision, NewOperationDenial as Denial};
    use canterlot_hub::limits::Window;
    use canterlot_hub::limits_forecast::{self, Reading};
    use canterlot_hub::quota_turns::{self, TurnBilling, TurnRegistration};
    use sqlx::{Postgres, Transaction};

    async fn policy(f: &Fixture, weekly: f64, monthly: f64, cost: i16) {
        sqlx::query("update owners set routing_policy=$2 where id=$1")
            .bind(f.scope().owner)
            .bind(serde_json::json!({"providers": {"opencode": {
                "max_weekly_percent": weekly, "max_monthly_percent": monthly
            }}}))
            .execute(&f.pool)
            .await
            .unwrap();
        let mut tx = f.pool.begin().await.unwrap();
        canterlot_hub::go_policy::save_turn_cost_in_tx(
            &mut tx,
            f.scope().owner,
            cost,
            0,
            f.now().await,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    async fn check(
        registry: &canterlot_hub::session::Registry,
        scope: Scope,
        tx: &mut Transaction<'_, Postgres>,
        binding: &pb::GoNativeExecutionBinding,
    ) -> Decision {
        let control = approval::ExecutionControl::capture(registry, scope).unwrap();
        approval::check_new_operation_in_tx(
            tx,
            registry,
            control,
            binding,
            &LimitsConfig::default(),
        )
        .await
        .unwrap()
    }

    async fn native(
        f: &Fixture,
        tx: &mut Transaction<'_, Postgres>,
        binding: &pb::GoNativeExecutionBinding,
    ) -> Decision {
        check(&f.hub.registry, f.scope(), tx, binding).await
    }

    #[tokio::test]
    async fn native_forecast_ignores_same_reset_unstamped_history() {
        let pool = testkit::db().await;
        let f = Fixture::new(pool).await;
        let receipt = f.approve(MAIN.0).await;
        let binding = active_binding(&f, &receipt).await;
        activate(&f).await;
        policy(&f, 26.0, 100.0, 0).await;

        let now = f.now().await;
        let past = now - TimeDelta::hours(3);
        sqlx::query("update quota_pair_lifecycle set activation_established_at=$1")
            .bind(past - TimeDelta::minutes(1))
            .execute(&f.pool)
            .await
            .unwrap();
        let historic = f.begin_at(MAIN.1, past, past + TimeDelta::minutes(1)).await;
        let mut reply = success(&historic, past);
        reply.success.as_mut().unwrap().weekly = Some(wire_window(24, now + TimeDelta::days(6)));
        assert!(matches!(
            f.record(&reply, past).await,
            RecordedPollReply::Published { .. }
        ));
        let present = f.reading_at(MAIN.1, now, now).await;
        let current = Reading {
            used_permille: 250,
            resets_at: Some(present.weekly.resets_at),
            observed_at: present.worker_fetched_at,
        };
        let baseline = limits_forecast::forecast(Window::Weekly, current, &[], now).unwrap();
        assert!(baseline.before_reset);

        let mut tx = f.pool.begin().await.unwrap();
        let Decision::Paid { facts, .. } = native(&f, &mut tx, &binding).await else {
            panic!("control: same-epoch causal history must support admission");
        };
        assert!(!facts.forecasts[1].as_ref().unwrap().before_reset);
        assert_eq!(
            facts.headroom.score, 1.0,
            "K=0 still requires positive margin"
        );
        tx.commit().await.unwrap();

        macro_rules! mutate_history {
            ($assignment:literal) => {
                (
                    concat!(
                        "update go_usage_snapshots set ",
                        $assignment,
                        " where attempt=$1"
                    ),
                    $assignment,
                )
            };
        }
        for (statement, mutation) in [
            mutate_history!("poll_kind='trial'"),
            mutate_history!(
                "poll_kind=null, activation_epoch=null, confirmation_id=null, source_revision=null"
            ),
            mutate_history!("activation_epoch=gen_random_uuid()"),
            mutate_history!("confirmation_id=gen_random_uuid()"),
            mutate_history!("profile_id=gen_random_uuid()"),
            mutate_history!("account='usage-pi'"),
            mutate_history!("source_machine_id=gen_random_uuid()"),
            mutate_history!("binding_revision=gen_random_uuid()"),
            mutate_history!("restore_generation=gen_random_uuid()"),
            mutate_history!("source_revision=source_revision+1"),
            mutate_history!("hub_started_at=hub_started_at-interval '2 minutes'"),
            mutate_history!("hub_received_at=hub_received_at+interval '4 hours'"),
            mutate_history!("weekly_resets_at=weekly_resets_at+interval '3 minutes'"),
        ] {
            let mut tx = f.pool.begin().await.unwrap();
            sqlx::query(statement)
                .bind(i64::try_from(historic.request.attempt).unwrap())
                .execute(&mut *tx)
                .await
                .unwrap();
            // Проекция v1 сохраняет тот же сброс и темп, даже когда отметка уже негодна.
            sqlx::query(
                "insert into limit_snapshots(provider,account,window_kind,used_permille,resets_at,observed_at,source)
                 values('opencode',$1,'weekly',240,$2,$3,'poll')",
            )
            .bind(MAIN.1)
            .bind(current.resets_at)
            .bind(past)
            .execute(&mut *tx).await.unwrap();
            let Decision::Denied(Denial::ForecastBlocked {
                window: Window::Weekly,
                facts,
            }) = native(&f, &mut tx, &binding).await
            else {
                panic!("{mutation}: unusable history must leave the cold-start projection");
            };
            assert_eq!(facts.forecasts[1].as_ref(), Some(&baseline), "{mutation}");
            tx.rollback().await.unwrap();
        }
    }

    async fn register(
        f: &Fixture,
        tx: &mut Transaction<'_, Postgres>,
        harness: &str,
        now: DateTime<Utc>,
    ) -> Uuid {
        let registration = prepare_turn(f, tx, harness).await;
        quota_turns::register_turn_assignment_in_tx(tx, &registration, now)
            .await
            .unwrap();
        registration.turn_id
    }

    async fn prepare_turn(
        f: &Fixture,
        tx: &mut Transaction<'_, Postgres>,
        harness: &str,
    ) -> TurnRegistration {
        let conversation = Uuid::now_v7();
        let turn_id = Uuid::now_v7();
        let scope = f.scope();
        sqlx::query(
            "insert into conversations(id,owner_id,machine_id,harness,model,workdir,title)
             values($1,$2,$3,$4,$5,'/tmp/w','synthetic turn')",
        )
        .bind(conversation)
        .bind(scope.owner)
        .bind(scope.machine)
        .bind(harness)
        .bind(MODEL)
        .execute(&mut **tx)
        .await
        .unwrap();
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state)
             values($1,$2,$3,'deliver_input','{}'::jsonb,'pending')",
        )
        .bind(turn_id)
        .bind(scope.machine)
        .bind(conversation)
        .execute(&mut **tx)
        .await
        .unwrap();
        TurnRegistration {
            turn_id,
            owner_id: scope.owner,
            conversation_id: conversation,
            harness: harness.into(),
            pair: QuotaPair::new("opencode", MAIN.1).unwrap(),
            billing: TurnBilling::Paid,
        }
    }

    async fn mark_v1_input(
        tx: &mut Transaction<'_, Postgres>,
        turn: Uuid,
        binding: &pb::GoNativeExecutionBinding,
    ) {
        let profile = Uuid::parse_str(&binding.source_profile_id).unwrap();
        let revision = Uuid::parse_str(&binding.source_binding_revision).unwrap();
        sqlx::query(
            "insert into go_chat_bindings
               (conversation_id,owner_id,machine_id,harness,account,profile_id,
                current_binding_revision,last_account_revision,last_catalog_generation)
             select c.id,c.owner_id,c.machine_id,c.harness,$2,$3,$4,$5,1
               from commands cmd join conversations c on c.id=cmd.conversation_id
              where cmd.id=$1",
        )
        .bind(turn)
        .bind(MAIN.1)
        .bind(profile)
        .bind(revision)
        .bind(binding.account_revision)
        .execute(&mut **tx)
        .await
        .unwrap();
        sqlx::query(
            "with command as (
                 update commands set kind='go_input' where id=$1 returning *
             )
             insert into go_command_bindings
               (command_id,conversation_id,machine_id,harness,account,profile_id,
                binding_revision,account_revision,catalog_generation,model,pricing,kind)
             select cmd.id,c.id,c.machine_id,c.harness,$2,$3,$4,$5,1,c.model,'paid','go_input'
               from command cmd join conversations c on c.id=cmd.conversation_id",
        )
        .bind(turn)
        .bind(MAIN.1)
        .bind(profile)
        .bind(revision)
        .bind(binding.account_revision)
        .execute(&mut **tx)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn native_explicit_operation_requires_workload_adjusted_headroom() {
        let pool = testkit::db().await;
        let (f, binding) = named_fixture(pool).await;
        policy(&f, 100.0, 63.5, 5).await;
        let mut tx = f.pool.begin().await.unwrap();
        let Decision::Paid { facts, .. } = native(&f, &mut tx, &binding).await else {
            panic!("control: one slot remains");
        };
        assert_eq!(facts.headroom.score, 3.5);
        let registration = prepare_turn(&f, &mut tx, "opencode").await;
        let turn = registration.turn_id;
        mark_v1_input(&mut tx, turn, &binding).await;
        let now = f.now().await;
        quota_turns::register_turn_assignment_in_tx(&mut tx, &registration, now)
            .await
            .unwrap();
        let exact_source: bool = sqlx::query_scalar(
            "select row(a.completion_machine_id, a.completion_profile_id,
                        a.completion_binding_revision, a.completion_account_revision,
                        a.completion_activation_epoch, a.completion_restore_generation)
                    is not distinct from row($2::uuid, $3::uuid, $4::uuid, $5::bigint,
                                             l.activation_epoch, $6::uuid)
               from quota_turn_assignments a
               join quota_pair_lifecycle l
                 on (l.owner_id, l.provider, l.account) =
                    (a.owner_id, a.subscription, a.account)
              where a.turn_id = $1 and l.activation_epoch is not null",
        )
        .bind(turn)
        .bind(f.scope().machine)
        .bind(Uuid::parse_str(&binding.source_profile_id).unwrap())
        .bind(Uuid::parse_str(&binding.source_binding_revision).unwrap())
        .bind(binding.account_revision)
        .bind(f.scope().restore)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert!(
            exact_source,
            "paid assignment must capture its exact poll source"
        );
        quota_turns::mark_turn_transmission_started_in_tx(&mut tx, f.scope().owner, turn, now)
            .await
            .unwrap();
        quota_turns::mark_turn_uncertain_in_tx(&mut tx, f.scope().owner, turn, now)
            .await
            .unwrap();
        let Decision::Denied(Denial::NonPositiveHeadroom(facts)) =
            native(&f, &mut tx, &binding).await
        else {
            panic!("new operation must be refused after the last slot is assigned");
        };
        assert_eq!(facts.workload.uncertain_paid, 1);
        assert_eq!((facts.headroom.unobserved, facts.headroom.score), (1, -1.5));
        quota_turns::complete_turn_in_tx(&mut tx, f.scope().owner, turn, now)
            .await
            .unwrap();
        let Decision::Denied(Denial::NonPositiveHeadroom(facts)) =
            native(&f, &mut tx, &binding).await
        else {
            panic!("completion must await reflection in a covering poll");
        };
        assert_eq!(
            (
                facts.workload.active_paid,
                facts.workload.awaiting_reflection_paid
            ),
            (0, 1)
        );
        assert_eq!(facts.headroom.score, -1.5);
        tx.commit().await.unwrap();
        let poll = reading_now(&f).await;
        assert_eq!(poll.completion_boundary, 1);
        let mut tx = f.pool.begin().await.unwrap();
        let Decision::Paid { facts, .. } = native(&f, &mut tx, &binding).await else {
            panic!("a matching poll must retire the proven completion");
        };
        assert_eq!(facts.workload.awaiting_reflection_paid, 0);
        assert_eq!((facts.headroom.unobserved, facts.headroom.score), (0, 3.5));
        tx.commit().await.unwrap();
    }

    #[tokio::test]
    async fn native_poll_keeps_completion_with_late_v1_binding_counted() {
        let pool = testkit::db().await;
        let (f, binding) = named_fixture(pool).await;
        policy(&f, 100.0, 63.5, 5).await;
        let mut tx = f.pool.begin().await.unwrap();
        let Decision::Paid { proof, facts } = native(&f, &mut tx, &binding).await else {
            panic!("control: one slot remains before the unproven assignment");
        };
        assert_eq!(facts.headroom.score, 3.5);
        let turn = register(&f, &mut tx, "opencode", proof.checked_at).await;
        mark_v1_input(&mut tx, turn, &binding).await;
        quota_turns::complete_turn_in_tx(&mut tx, f.scope().owner, turn, proof.checked_at)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let poll = reading_now(&f).await;
        assert_eq!(poll.completion_boundary, 1);
        let mut tx = f.pool.begin().await.unwrap();
        let Decision::Denied(Denial::NonPositiveHeadroom(facts)) =
            native(&f, &mut tx, &binding).await
        else {
            panic!("a poll must keep counting completion with an unproven source");
        };
        assert_eq!(facts.workload.awaiting_reflection_paid, 1);
        assert_eq!((facts.headroom.unobserved, facts.headroom.score), (1, -1.5));
        tx.commit().await.unwrap();
    }

    async fn bind_shared_source(f: &mut Fixture, index: usize) -> pb::GoNativeExecutionBinding {
        // Протокол допускает лишь один профиль на источник в живом каталоге.
        let mut single = catalog();
        let mut entry = single.entries.remove(index);
        entry.usage_source = MAIN.1.into();
        entry.models = vec![model(MODEL, &["low"], "low")];
        let profile = entry.profile_name.clone();
        single.entries = vec![entry];
        f.report("shared-source", declarations(), single).await;
        let receipt = f.approve(&profile).await;
        let binding = binding_for_profile(f, &receipt, &profile).await;
        reading_now(f).await;
        binding
    }

    #[tokio::test]
    async fn native_last_paid_slot_serializes_and_survives_switching_harnesses() {
        let pool = testkit::db().await;
        let mut f = Fixture::new(pool).await;
        activate(&f).await;
        policy(&f, 100.0, 63.0, 5).await;
        for (first_index, next_index) in [(0, 1), (1, 0)] {
            let first = bind_shared_source(&mut f, first_index).await;
            let mut held = f.pool.begin().await.unwrap();
            let pid = sqlx::query_scalar("select pg_backend_pid()")
                .fetch_one(&mut *held)
                .await
                .unwrap();
            let Decision::Paid { proof, .. } = native(&f, &mut held, &first).await else {
                panic!("{} must have the remaining slot", first.harness);
            };
            let pool = f.pool.clone();
            let registry = f.hub.registry.clone();
            let scope = f.scope();
            let second_operation = first.clone();
            let waiter = tokio::spawn(async move {
                let mut tx = pool.begin().await.unwrap();
                let decision = check(&registry, scope, &mut tx, &second_operation).await;
                tx.commit().await.unwrap();
                decision
            });
            wait_blocking_query(&f.pool, pid, "select pg_advisory_xact_lock%").await;
            let turn = register(&f, &mut held, &first.harness, proof.checked_at).await;
            held.commit().await.unwrap();
            let Decision::Denied(Denial::NonPositiveHeadroom(facts)) = waiter.await.unwrap() else {
                panic!("the waiter must see the winner's assignment");
            };
            assert_eq!(
                (facts.workload.active_paid, facts.headroom.score),
                (1, -2.0)
            );

            let next = bind_shared_source(&mut f, next_index).await;
            assert_ne!(first.harness, next.harness);
            assert_eq!(first.usage_source, next.usage_source);
            let mut tx = f.pool.begin().await.unwrap();
            let Decision::Denied(Denial::NonPositiveHeadroom(facts)) =
                native(&f, &mut tx, &next).await
            else {
                panic!("the other harness must see the same assignment");
            };
            assert_eq!(
                (facts.workload.active_paid, facts.headroom.score),
                (1, -2.0)
            );
            quota_turns::cancel_turn_before_transmission_in_tx(
                &mut tx,
                f.scope().owner,
                turn,
                f.now().await,
            )
            .await
            .unwrap();
            assert!(matches!(
                native(&f, &mut tx, &next).await,
                Decision::Paid { .. }
            ));
            tx.commit().await.unwrap();
        }
    }

    #[tokio::test]
    async fn free_requires_binding_price_access_and_free_pair_rules_only() {
        let pool = testkit::db().await;
        let f = Fixture::new(pool).await;
        let receipt = f.approve(MAIN.0).await;
        let mut binding = active_binding(&f, &receipt).await;
        binding.pricing = pb::GoPricing::Free as i32;
        activate(&f).await;
        let registry = free_price_registry(&f);
        let mut tx = f.pool.begin().await.unwrap();
        assert!(matches!(
            native(&f, &mut tx, &binding).await,
            Decision::Denied(Denial::ProofUnavailable)
        ));
        assert!(matches!(
            check(&registry, f.scope(), &mut tx, &binding).await,
            Decision::Free(_)
        ));
        tx.commit().await.unwrap();

        let legacy = canterlot_hub::free_tier::LEGACY_ACCOUNT;
        for (converted, mapping, harness, model, account, blocked, ambiguous) in [
            (false, None, "opencode", MODEL, MAIN.1, true, false),
            (false, None, "opencode", MODEL, legacy, false, false),
            (true, None, "opencode", MODEL, legacy, true, true),
            (true, Some(MAIN.1), "opencode", MODEL, legacy, true, false),
            (true, Some(PI.1), "opencode", MODEL, legacy, false, false),
            (true, None, "pi", MODEL, legacy, false, false),
            (
                true,
                None,
                "opencode",
                "synthetic/model",
                legacy,
                false,
                false,
            ),
            (
                true,
                None,
                "opencode",
                "opencode/model",
                MAIN.1,
                false,
                false,
            ),
        ] {
            let mut tx = f.pool.begin().await.unwrap();
            if converted {
                sqlx::query("update quota_pair_lifecycle set origin='converted'")
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            if let Some(mapped_account) = mapping {
                if mapped_account != MAIN.1 {
                    sqlx::query(
                        "insert into quota_pair_lifecycle
                           (owner_id,provider,account,mode,origin)
                         values($1,'opencode',$2,'legacy','converted')",
                    )
                    .bind(f.scope().owner)
                    .bind(mapped_account)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                }
                sqlx::query(
                    "insert into quota_pair_legacy_scopes(owner_id,provider,account,machine_id,harness)
                     values($1,'opencode',$2,$3,'opencode')",
                )
                .bind(f.scope().owner).bind(mapped_account).bind(f.scope().machine)
                .execute(&mut *tx).await.unwrap();
            }
            canterlot_hub::free_tier::record_scoped_in_tx(
                &mut tx,
                f.scope().machine,
                harness,
                model,
                account,
                None,
                f.now().await,
            )
            .await
            .unwrap();
            let decision = check(&registry, f.scope(), &mut tx, &binding).await;
            match decision {
                Decision::Denied(Denial::FreeBlocked(facts)) => {
                    assert!(blocked);
                    assert_eq!(facts.ambiguous_legacy, ambiguous);
                }
                Decision::Free(_) => assert!(!blocked, "free pair restriction must be enforced"),
                other => panic!("unexpected free decision: {other:?}"),
            }
            tx.rollback().await.unwrap();
        }

        reading_now(&f).await;
        let mut tx = f.pool.begin().await.unwrap();
        canterlot_hub::free_tier::record_scoped_in_tx(
            &mut tx,
            f.scope().machine,
            "opencode",
            MODEL,
            MAIN.1,
            None,
            f.now().await,
        )
        .await
        .unwrap();
        let mut paid = binding.clone();
        paid.pricing = pb::GoPricing::Paid as i32;
        assert!(matches!(
            native(&f, &mut tx, &paid).await,
            Decision::Paid { .. }
        ));
        tx.rollback().await.unwrap();

        let mut tx = f.pool.begin().await.unwrap();
        sqlx::query("update go_usage_poll_state set hard_failure_code='wire_access_not_confirmed'")
            .execute(&mut *tx)
            .await
            .unwrap();
        assert!(matches!(
            check(&registry, f.scope(), &mut tx, &binding).await,
            Decision::Denied(Denial::HardAccess(
                go_selection::HardAccessBlock::AccessDenied
            ))
        ));
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn free_converted_carryover_is_scoped_to_the_exact_model_provider() {
        let pool = testkit::db().await;
        let f = Fixture::new(pool).await;
        let receipt = f.approve(MAIN.0).await;
        let mut binding = active_binding(&f, &receipt).await;
        binding.pricing = pb::GoPricing::Free as i32;
        activate(&f).await;
        let registry = free_price_registry(&f);
        let scope = f.scope();
        let now = f.now().await;
        let mut tx = f.pool.begin().await.unwrap();
        sqlx::query("update quota_pair_lifecycle set origin='converted'")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "insert into quota_pair_legacy_scopes(owner_id,provider,account,machine_id,harness)
             values($1,'opencode',$2,$3,'opencode')",
        )
        .bind(scope.owner)
        .bind(MAIN.1)
        .bind(scope.machine)
        .execute(&mut *tx)
        .await
        .unwrap();
        canterlot_hub::free_tier::record_in_tx(
            &mut tx,
            scope.machine,
            "opencode",
            "opencode/deepseek-v4.1-flash-free",
            None,
            now,
        )
        .await
        .unwrap();
        let copied = canterlot_hub::free_tier::carry_over_legacy_to_account_in_tx(
            &mut tx,
            scope.machine,
            "opencode",
            "opencode",
            MAIN.1,
            now,
        )
        .await
        .unwrap();
        assert_eq!(copied, 1, "control: converted pair has a carried v1 row");
        let v1_facts = quota_lifecycle::named_pair_free_block_facts_in_tx(
            &mut tx,
            scope.owner,
            scope.machine,
            "opencode",
            "opencode",
            MAIN.1,
            now,
        )
        .await
        .unwrap();
        assert!(v1_facts.blocked, "v1 still sees its own model provider");

        let unrelated = check(&registry, scope, &mut tx, &binding).await;
        canterlot_hub::free_tier::record_in_tx(
            &mut tx,
            scope.machine,
            "opencode",
            MODEL_SECOND,
            None,
            now,
        )
        .await
        .unwrap();
        assert!(
            matches!(
                check(&registry, scope, &mut tx, &binding).await,
                Decision::Denied(Denial::FreeBlocked(facts)) if facts.blocked && !facts.ambiguous_legacy
            ),
            "control: matching Go model provider must block through the legacy mapping"
        );
        assert!(
            matches!(unrelated, Decision::Free(_)),
            "carried exhaustion of a different model provider must not block native Go"
        );
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn paid_refuses_reserve_hard_hold_and_stale_measurement() {
        let pool = testkit::db().await;
        let (f, paid) = named_fixture(pool).await;
        let mut tx = f.pool.begin().await.unwrap();
        sqlx::query("update provider_limits set weekly_reserve_active=true where provider='opencode' and account=$1")
            .bind(MAIN.1).execute(&mut *tx).await.unwrap();
        assert!(matches!(
            native(&f, &mut tx, &paid).await,
            Decision::Denied(Denial::ReserveActive)
        ));
        tx.rollback().await.unwrap();

        let mut tx = f.pool.begin().await.unwrap();
        sqlx::query(
            "insert into quota_episodes
               (id,owner_id,subscription,account,kind,window_kind,config_generation,state,opened_at)
             values($1,$2,'opencode',$3,'quota','weekly',0,'active',clock_timestamp())",
        )
        .bind(Uuid::now_v7())
        .bind(f.scope().owner)
        .bind(MAIN.1)
        .execute(&mut *tx)
        .await
        .unwrap();
        assert!(matches!(
            native(&f, &mut tx, &paid).await,
            Decision::Denied(Denial::PaidHardHold)
        ));
        tx.rollback().await.unwrap();

        let mut tx = f.pool.begin().await.unwrap();
        sqlx::query(
            "update go_usage_snapshots set hub_started_at=clock_timestamp()-interval '6 minutes'",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        assert!(matches!(
            native(&f, &mut tx, &paid).await,
            Decision::Denied(Denial::ProofUnavailable)
        ));
        tx.rollback().await.unwrap();
    }
}

#[tokio::test]
async fn reservation_schema_isolates_native_command_from_ordinary_pending() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let scope = f.scope();
    let mut tx = f.pool.begin().await.unwrap();
    let conversation = Uuid::now_v7();
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,model,workdir)
         values($1,$2,$3,$4,$5,'/tmp/synthetic')",
    )
    .bind(conversation)
    .bind(scope.owner)
    .bind(scope.machine)
    .bind(&binding.harness)
    .bind(&binding.model)
    .execute(&mut *tx)
    .await
    .unwrap();
    let insert = |kind: &'static str, state: &'static str| {
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state)
             values($1,$2,$3,$4,'{}'::jsonb,$5)",
        )
        .bind(Uuid::now_v7())
        .bind(scope.machine)
        .bind(conversation)
        .bind(kind)
        .bind(state)
    };
    insert("go_input", "pending")
        .execute(&mut *tx)
        .await
        .expect("control: v1 commands still use the ordinary outbox");
    insert("go_native_input", "native_reserved")
        .execute(&mut *tx)
        .await
        .expect("native command needs its own durable, non-dispatchable lifecycle state");
    {
        use sqlx::Acquire as _;
        let mut promote = tx.begin().await.unwrap();
        assert!(
            sqlx::query(
                "update commands set delivery_state='pending' where kind='go_native_input'"
            )
            .execute(&mut *promote)
            .await
            .is_err(),
            "a reserved native command cannot enter the ordinary outbox"
        );
        promote.rollback().await.unwrap();
    }
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and delivery_state='pending'",
    )
    .bind(conversation)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(pending, 1);
    tx.rollback().await.unwrap();
}

#[path = "manual_choices.rs"]
mod manual_choices;

#[path = "go_profiles_live.rs"]
mod go_profiles_live;

#[path = "go_conversion_read.rs"]
mod go_conversion_read;

#[path = "go_legacy_conversion.rs"]
mod go_legacy_conversion;

#[path = "go_registration.rs"]
mod go_registration;

#[path = "go_native_pair.rs"]
mod go_native_pair;

#[path = "go_permissions.rs"]
mod go_permissions;
