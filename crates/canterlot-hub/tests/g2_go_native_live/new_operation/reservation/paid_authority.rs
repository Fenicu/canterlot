use super::*;

async fn backend_pid(tx: &mut Transaction<'_, Postgres>) -> i32 {
    sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut **tx)
        .await
        .unwrap()
}

async fn validate_paid(
    f: &Fixture,
    tx: &mut Transaction<'_, Postgres>,
    control: approval::ExecutionControl,
    key: testkit::NativeOperationKey<'_>,
) -> bool {
    testkit::revalidate_native_authority_in_tx(
        tx,
        &f.hub.registry,
        control,
        key,
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
}

async fn reserve_paid(
    f: &Fixture,
    tx: &mut Transaction<'_, Postgres>,
    control: approval::ExecutionControl,
    key: testkit::NativeOperationKey<'_>,
    authority: testkit::OperationAuthority,
) -> Option<testkit::NativeReservation> {
    testkit::reserve_native_in_tx(
        tx,
        &f.hub.registry,
        control,
        key,
        authority,
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
}

async fn revoke(tx: &mut Transaction<'_, Postgres>, change: testkit::DelegationChange) {
    let revision = change.expected_revision + 1;
    assert_eq!(
        testkit::revoke_native_delegation_in_tx(tx, change)
            .await
            .unwrap(),
        Some(testkit::DelegationState {
            revision,
            grant_id: None
        }),
    );
}

async fn paid_input_races_revoke(pool: PgPool, revalidation_first: bool) {
    let (f, binding) = named_fixture(pool).await;
    assert_eq!(binding.pricing, pb::GoPricing::Paid as i32);
    let owner = f.scope().owner;
    let control = approval::ExecutionControl::capture(&f.hub.registry, f.scope()).unwrap();
    let (conversation, execution) = target(&f, &binding).await;
    let anchor = start_command(conversation, execution, &binding, "");
    let anchor_key = operation_key(conversation, &anchor);
    let input_cmd = input(conversation, execution, &binding);
    let key = operation_key(conversation, &input_cmd);
    let grant_id = set_grant(&f, &binding, 0).await;
    let sender = Uuid::now_v7();
    let delegate = |grant_id| testkit::OperationAuthority::DirectDelegate {
        owner,
        sender,
        grant_id,
    };

    let mut tx = f.pool.begin().await.unwrap();
    let start = reserve_paid(
        &f,
        &mut tx,
        control,
        anchor_key,
        testkit::OperationAuthority::DirectOwner { owner },
    )
    .await
    .unwrap();
    assert!(start.assignment.is_none());
    let saved = reserve_paid(&f, &mut tx, control, key, delegate(grant_id))
        .await
        .expect("live grant and current paid measurement admit direct Input");
    let assigned = saved.assignment.as_ref().unwrap();
    assert_eq!(assigned.turn_id, saved.command_id);
    assert_eq!(assigned.billing, TurnBilling::Paid);
    assert_eq!(assigned.state, quota_turns::TurnState::Assigned);
    tx.commit().await.unwrap();

    let mut tx = f.pool.begin().await.unwrap();
    assert_eq!(
        reserve_paid(&f, &mut tx, control, key, delegate(grant_id))
            .await
            .as_ref(),
        Some(&saved)
    );
    tx.commit().await.unwrap();
    assert_eq!(workload(&f).await.active_paid, 1);

    // Возможная передача фиксируется отдельно, до транзакций выдачи и отзыва.
    let mut tx = f.pool.begin().await.unwrap();
    let transition =
        quota_turns::mark_turn_uncertain_in_tx(&mut tx, owner, saved.command_id, f.now().await)
            .await
            .unwrap();
    assert!(transition.changed());
    let uncertain = transition.assignment();
    assert_eq!(uncertain.state, quota_turns::TurnState::Uncertain);
    assert!(uncertain.transmission_started_at.is_some());
    tx.commit().await.unwrap();

    let mut tx = f.pool.begin().await.unwrap();
    assert!(validate_paid(&f, &mut tx, control, key).await);
    tx.commit().await.unwrap();

    let mut earlier = f.pool.begin().await.unwrap();
    let mut later = f.pool.begin().await.unwrap();
    let holder = backend_pid(&mut earlier).await;
    let waiter = backend_pid(&mut later).await;
    if revalidation_first {
        assert!(validate_paid(&f, &mut earlier, control, key).await);
    } else {
        revoke(&mut earlier, delegation(&f, &binding, 1)).await;
    }
    // До ожидания каждая транзакция вызывает только одну из двух проверяемых функций.
    let contender = async {
        if revalidation_first {
            revoke(&mut later, delegation(&f, &binding, 1)).await;
        } else {
            assert!(!validate_paid(&f, &mut later, control, key).await);
        }
        later.commit().await.unwrap();
    };
    let publish = async {
        assert_eq!(
            wait_blocking_query(&f.pool, holder, "select pg_advisory_xact_lock%").await,
            waiter,
        );
        earlier.commit().await.unwrap();
    };
    tokio::join!(contender, publish);

    let mut tx = f.pool.begin().await.unwrap();
    assert!(!validate_paid(&f, &mut tx, control, key).await);
    assert!(
        validate_paid(&f, &mut tx, control, anchor_key).await,
        "the same live paid proof still admits the owner anchor"
    );
    tx.commit().await.unwrap();

    let replacement = set_grant(&f, &binding, 2).await;
    assert_ne!(replacement, grant_id);
    let fresh_cmd = input(conversation, execution, &binding);
    let fresh_key = operation_key(conversation, &fresh_cmd);
    let mut tx = f.pool.begin().await.unwrap();
    assert!(!validate_paid(&f, &mut tx, control, key).await);
    assert!(
        reserve_paid(&f, &mut tx, control, fresh_key, delegate(grant_id))
            .await
            .is_none()
    );
    assert!(
        reserve_paid(&f, &mut tx, control, fresh_key, delegate(replacement))
            .await
            .unwrap()
            .assignment
            .is_some()
    );
    assert!(validate_paid(&f, &mut tx, control, fresh_key).await);
    tx.rollback().await.unwrap();

    let mut tx = f.pool.begin().await.unwrap();
    assert_eq!(
        quota_turns::turn_assignment_in_tx(&mut tx, owner, saved.command_id)
            .await
            .unwrap()
            .as_ref(),
        Some(uncertain)
    );
    tx.commit().await.unwrap();
    assert_eq!(
        workload(&f).await,
        quota_turns::TurnWorkload {
            active_paid: 1,
            uncertain_paid: 1,
            ..Default::default()
        },
    );
}

#[tokio::test]
async fn paid_input_revalidation_commits_before_revoke() {
    paid_input_races_revoke(testkit::db().await, true).await;
}

#[tokio::test]
async fn paid_input_revalidation_waits_for_revoke() {
    paid_input_races_revoke(testkit::db().await, false).await;
}

#[tokio::test]
async fn paid_authority_can_be_revoked_with_control_disconnected() {
    let (f, binding) = named_fixture(testkit::db().await).await;
    let scope = f.scope();
    let grant_id = set_grant(&f, &binding, 0).await;
    let (conversation, execution) = target(&f, &binding).await;
    let anchor = start_command(conversation, execution, &binding, "");
    let key = operation_key(conversation, &anchor);
    let control = approval::ExecutionControl::capture(&f.hub.registry, scope).unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    reserve_paid(
        &f,
        &mut tx,
        control,
        key,
        testkit::OperationAuthority::DirectOwner { owner: scope.owner },
    )
    .await
    .unwrap();
    assert!(validate_paid(&f, &mut tx, control, key).await);
    tx.commit().await.unwrap();

    let change = delegation(&f, &binding, 1);
    let Fixture {
        pool, hub, peer, ..
    } = f;
    let Peer { tx, mut down, .. } = peer;
    drop(tx);
    timeout(WAIT, async {
        while down.message().await.unwrap().is_some() {}
    })
    .await
    .expect("Control reached EOF");
    assert_eq!(hub.registry.connection_id(scope.machine), None);
    assert!(approval::ExecutionControl::capture(&hub.registry, scope).is_none());

    let mut tx = pool.begin().await.unwrap();
    assert_eq!(
        testkit::read_native_delegation_in_tx(&mut tx, scope.owner, change.approval_id)
            .await
            .unwrap(),
        Some(testkit::DelegationState {
            revision: 1,
            grant_id: Some(grant_id)
        }),
    );
    assert!(
        !testkit::revalidate_native_authority_in_tx(
            &mut tx,
            &hub.registry,
            control,
            key,
            &LimitsConfig::default(),
        )
        .await
        .unwrap(),
        "the owner anchor loses live control before any grant is revoked"
    );
    tx.commit().await.unwrap();

    let approval_id = change.approval_id;
    let mut tx = pool.begin().await.unwrap();
    revoke(&mut tx, change).await;
    tx.commit().await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    assert_eq!(
        testkit::read_native_delegation_in_tx(&mut tx, scope.owner, approval_id)
            .await
            .unwrap(),
        Some(testkit::DelegationState {
            revision: 2,
            grant_id: None
        }),
    );
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn stale_enable_waits_for_revoke_and_loses_to_current_revision() {
    let (f, binding) = named_fixture(testkit::db().await).await;
    let preview = grant_preview(&f, MAIN.0).await;

    // Ревизия подходит для включения до отзыва уже выключенного разрешения.
    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        testkit::grant_native_delegation_in_tx(
            &mut tx,
            &f.hub.registry,
            &preview,
            delegation(&f, &binding, 0),
        )
        .await
        .unwrap()
        .unwrap()
        .grant_id
        .is_some()
    );
    tx.rollback().await.unwrap();

    let mut earlier = f.pool.begin().await.unwrap();
    let mut later = f.pool.begin().await.unwrap();
    let holder = backend_pid(&mut earlier).await;
    let waiter = backend_pid(&mut later).await;
    revoke(&mut earlier, delegation(&f, &binding, 0)).await;
    let stale = async {
        assert!(
            testkit::grant_native_delegation_in_tx(
                &mut later,
                &f.hub.registry,
                &preview,
                delegation(&f, &binding, 0),
            )
            .await
            .unwrap()
            .is_none()
        );
        later.commit().await.unwrap();
    };
    let publish = async {
        assert_eq!(
            wait_blocking_query(&f.pool, holder, "select pg_advisory_xact_lock%").await,
            waiter,
        );
        earlier.commit().await.unwrap();
    };
    tokio::join!(stale, publish);
    let mut tx = f.pool.begin().await.unwrap();
    let current = delegation(&f, &binding, 1);
    let approval_id = current.approval_id;
    let grant = testkit::grant_native_delegation_in_tx(&mut tx, &f.hub.registry, &preview, current)
        .await
        .unwrap()
        .expect("the same live preview can enable the current revision");
    assert_eq!(grant.revision, 2);
    assert!(grant.grant_id.is_some());
    tx.commit().await.unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    assert_eq!(
        testkit::read_native_delegation_in_tx(&mut tx, f.scope().owner, approval_id)
            .await
            .unwrap(),
        Some(grant),
    );
    tx.commit().await.unwrap();
}
