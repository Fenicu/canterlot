use super::*;

async fn assignments(pool: &PgPool, owner: Uuid) -> Vec<serde_json::Value> {
    sqlx::query_scalar(
        "select to_jsonb(a) from quota_turn_assignments a where owner_id=$1 order by turn_id",
    )
    .bind(owner)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn paid_start_checks_current_workload_at_the_exact_boundary_without_charging() {
    let mut f = Fixture::new(testkit::db().await).await;
    activate(&f).await;
    let cost = 5_u8;
    let boundary = f64::from(PERCENTS[2]) + f64::from(cost);
    policy(&f, 100.0, boundary + 1.0, i16::from(cost)).await;
    let binding = bind_shared_source(&mut f, 0).await;
    let (conversation, execution) = target(&f, &binding).await;
    let scope = f.scope();
    let control = approval::ExecutionControl::capture(&f.hub.registry, scope).unwrap();
    let command = start_command(conversation, execution, &binding, "");
    let key = operation_key(conversation, &command);

    let now = f.now().await;
    let mut tx = f.pool.begin().await.unwrap();
    let other = register(&f, &mut tx, &binding.harness, now).await;
    mark_v1_input(&mut tx, other, &binding).await;
    quota_turns::mark_turn_transmission_started_in_tx(&mut tx, scope.owner, other, now)
        .await
        .unwrap();
    assert!(
        reserve(&f, &mut tx, conversation, key.operation_id, &command)
            .await
            .expect("paid Start reserves without an extra prompt")
            .assignment
            .is_none()
    );
    tx.commit().await.unwrap();
    let before = assignments(&f.pool, scope.owner).await;
    assert_eq!(before.len(), 1);
    assert_eq!(before[0]["turn_id"], other.to_string());
    assert_eq!(before[0]["state"], "active");
    assert_eq!(before[0]["billing"], "paid");

    for (threshold, eligible) in [(boundary + 1.0, true), (boundary, false)] {
        let mut tx = f.pool.begin().await.unwrap();
        sqlx::query(
            "update owners set routing_policy=jsonb_set(
                routing_policy,'{providers,opencode,max_monthly_percent}',to_jsonb($2::float8))
             where id=$1",
        )
        .bind(scope.owner)
        .bind(threshold)
        .execute(&mut *tx)
        .await
        .unwrap();
        let Decision::Denied(Denial::NonPositiveHeadroom(facts)) =
            native(&f, &mut tx, &binding).await
        else {
            panic!("a new paid turn must exceed the remaining headroom");
        };
        assert_eq!(facts.workload.active_paid, 1);
        assert_eq!(facts.headroom.unobserved, 1);
        assert_eq!(facts.headroom.turn_cost, cost);
        assert_eq!(facts.headroom.margin, threshold - f64::from(PERCENTS[2]));
        assert_eq!(
            current(&mut tx, &f.hub.registry, control, key)
                .await
                .is_some(),
            eligible,
            "paid Start with monthly threshold {threshold}"
        );
        tx.commit().await.unwrap();
        assert_eq!(assignments(&f.pool, scope.owner).await, before);
    }
}

async fn lock_exact_assignment(pool: &PgPool, turn_id: Uuid) -> (Transaction<'_, Postgres>, i32) {
    let mut writer = pool.begin().await.unwrap();
    let pid = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    let locked: Uuid = sqlx::query_scalar(
        "select turn_id from quota_turn_assignments
         where turn_id=$1 and state='assigned' and transmission_started_at is null for update",
    )
    .bind(turn_id)
    .fetch_one(&mut *writer)
    .await
    .unwrap();
    assert_eq!(locked, turn_id);
    (writer, pid)
}

#[tokio::test]
async fn input_rechecks_live_control_after_waiting_for_unchanged_assignment() {
    let reserved = ReservedPaid::new(testkit::db().await, false).await;
    let f = &reserved.fixture;
    let scope = f.scope();
    let control = approval::ExecutionControl::capture(&f.hub.registry, scope).unwrap();
    let turn = reserved.command_id();
    let before = assignments(&f.pool, scope.owner).await;
    let (writer, pid) = lock_exact_assignment(&f.pool, turn).await;
    let release = async {
        wait_blocking_query(&f.pool, pid, "select turn_id from quota_turn_assignments%").await;
        writer.commit().await.unwrap();
    };
    let (eligible, ()) = tokio::join!(reserved.current_eligibility(), release);
    assert!(
        eligible,
        "live Control and unchanged assignment must pass after the wait"
    );
    assert_eq!(assignments(&f.pool, scope.owner).await, before);

    let Fixture {
        pool,
        hub,
        machine,
        mut peer,
    } = reserved.fixture;
    let registry = &hub.registry;
    let key = testkit::NativeOperationKey {
        conversation: reserved.conversation,
        operation_id: reserved.operation,
        command: &reserved.command,
    };
    let (writer, pid) = lock_exact_assignment(&pool, turn).await;
    let check = async {
        let mut tx = pool.begin().await.unwrap();
        let eligibility = current(&mut tx, registry, control, key).await;
        tx.rollback().await.unwrap();
        eligibility
    };
    let disconnect_during_wait = async {
        wait_blocking_query(&pool, pid, "select turn_id from quota_turn_assignments%").await;
        drop(peer.tx);
        timeout(WAIT, async {
            while peer.down.message().await.unwrap().is_some() {}
        })
        .await
        .expect("original Control must close while issuance still waits");
        assert_eq!(registry.connection_id(scope.machine), None);
        assert!(approval::ExecutionControl::capture(registry, scope).is_none());

        // При допуске Control нужен этот же замок до регистрации в реестре.
        let error = sqlx::query(
            "select owner_id, cj_journal_id from machines where id=$1 for no key update nowait",
        )
        .bind(scope.machine)
        .execute(&pool)
        .await
        .expect_err("issuance must still hold the machine lock");
        assert_eq!(
            error
                .as_database_error()
                .and_then(|db| db.code())
                .as_deref(),
            Some("55P03")
        );
        writer.commit().await.unwrap();
    };
    let (eligibility, ()) = tokio::join!(check, disconnect_during_wait);
    assert!(
        eligibility.is_none(),
        "closed Control must fail after the wait"
    );
    assert_eq!(assignments(&pool, scope.owner).await, before);

    let peer = Peer::open(
        &hub,
        &machine,
        &[PILOT, V1, NATIVE],
        peer.journal,
        peer.connection,
    )
    .await;
    let mut f = Fixture {
        pool,
        hub,
        machine,
        peer,
    };
    assert_eq!(f.scope().control, scope.control);
    f.report("replacement-after-issuance-wait", declarations(), catalog())
        .await;
    reading_now(&f).await;
    let replacement = approval::ExecutionControl::capture(&f.hub.registry, scope).unwrap();
    assert_ne!(replacement.incarnation(), control.incarnation());
    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        current(&mut tx, &f.hub.registry, control, key)
            .await
            .is_none()
    );
    let result = current(&mut tx, &f.hub.registry, replacement, key)
        .await
        .expect("same persisted Input must pass with the new live incarnation");
    assert_eq!(result.scope.connection, scope.control);
    assert_eq!(result.scope.incarnation, replacement.incarnation());
    tx.commit().await.unwrap();
    assert_eq!(assignments(&f.pool, scope.owner).await, before);
}
