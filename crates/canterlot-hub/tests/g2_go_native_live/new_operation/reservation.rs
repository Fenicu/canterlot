use super::*;

async fn target(f: &Fixture, binding: &pb::GoNativeExecutionBinding) -> (Uuid, Uuid) {
    let conversation = Uuid::now_v7();
    let execution = Uuid::now_v7();
    let mut tx = f.pool.begin().await.unwrap();
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,model,workdir)
         values($1,$2,$3,$4,$5,'/tmp/synthetic')",
    )
    .bind(conversation)
    .bind(f.scope().owner)
    .bind(f.scope().machine)
    .bind(&binding.harness)
    .bind(&binding.model)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("insert into queue_state(conversation_id) values($1)")
        .bind(conversation)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'created')",
    )
    .bind(execution)
    .bind(conversation)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    (conversation, execution)
}

fn command(execution: Uuid, kind: pb::command::Kind) -> pb::Command {
    pb::Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: execution.to_string(),
        execution_generation: 1,
        kind: Some(kind),
    }
}

async fn reserve(
    f: &Fixture,
    tx: &mut Transaction<'_, Postgres>,
    conversation: Uuid,
    operation: Uuid,
    command: &pb::Command,
) -> Option<testkit::NativeReservation> {
    let registry = if matches!(&command.kind, Some(pb::command::Kind::GoNativeStart(body))
        if body.binding.as_ref().is_some_and(|binding| binding.pricing == pb::GoPricing::Free as i32))
        || matches!(&command.kind, Some(pb::command::Kind::GoNativeInput(body))
        if body.binding.as_ref().is_some_and(|binding| binding.pricing == pb::GoPricing::Free as i32))
    {
        free_price_registry(f)
    } else {
        f.hub.registry.clone()
    };
    let control = approval::ExecutionControl::capture(&registry, f.scope()).unwrap();
    testkit::reserve_native_in_tx(
        tx,
        &registry,
        control,
        conversation,
        operation,
        command,
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
}

async fn start(
    f: &Fixture,
    tx: &mut Transaction<'_, Postgres>,
    conversation: Uuid,
    execution: Uuid,
    binding: &pb::GoNativeExecutionBinding,
) {
    let start = command(
        execution,
        pb::command::Kind::GoNativeStart(pb::GoNativeStart {
            binding: Some(binding.clone()),
            start: Some(pb::StartExecution {
                conversation_id: conversation.to_string(),
                harness: binding.harness.clone(),
                model: binding.model.clone(),
                workdir: "/tmp/synthetic".into(),
                ..Default::default()
            }),
        }),
    );
    assert!(
        reserve(f, tx, conversation, Uuid::now_v7(), &start)
            .await
            .expect("start proof")
            .assignment
            .is_none()
    );
}

fn input(
    conversation: Uuid,
    execution: Uuid,
    binding: &pb::GoNativeExecutionBinding,
) -> pb::Command {
    command(
        execution,
        pb::command::Kind::GoNativeInput(pb::GoNativeInput {
            binding: Some(binding.clone()),
            input: Some(pb::DeliverInput {
                conversation_id: conversation.to_string(),
                input_id: Uuid::now_v7().to_string(),
                settings: Some(pb::SettingsOverride {
                    model: binding.model.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        }),
    )
}

async fn workload(f: &Fixture) -> quota_turns::TurnWorkload {
    let mut tx = f.pool.begin().await.unwrap();
    let result = quota_turns::turn_workload_in_tx(
        &mut tx,
        f.scope().owner,
        &QuotaPair::new("opencode", MAIN.1).unwrap(),
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    result
}

#[tokio::test]
async fn reservation_races_distinct_and_exact_at_last_paid_slot() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool).await;
    activate(&f).await;
    policy(&f, 100.0, 68.0, 5).await;
    let binding = bind_shared_source(&mut f, 0).await;
    let (conversation, execution) = target(&f, &binding).await;
    let (mut original, mut contender) =
        (f.pool.begin().await.unwrap(), f.pool.begin().await.unwrap());
    let now = f.now().await;
    let v1 = register(&f, &mut original, &binding.harness, now).await;
    mark_v1_input(&mut original, v1, &binding).await;
    quota_turns::mark_turn_transmission_started_in_tx(&mut original, f.scope().owner, v1, now)
        .await
        .unwrap();
    original.commit().await.unwrap();
    let mut original = f.pool.begin().await.unwrap();
    start(&f, &mut original, conversation, execution, &binding).await;
    let input = input(conversation, execution, &binding);
    let operation = Uuid::now_v7();
    let winner = reserve(&f, &mut original, conversation, operation, &input)
        .await
        .unwrap();
    assert_eq!(
        winner.assignment.as_ref().unwrap().turn_id,
        winner.command_id
    );
    let mut compact = command(
        execution,
        pb::command::Kind::GoNativeCompact(pb::GoNativeCompact {
            binding: Some(binding.clone()),
            compact: Some(pb::CompactSession {}),
        }),
    );
    let pid = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *original)
        .await
        .unwrap();
    let denied_operation = Uuid::now_v7();
    let race = async {
        let denied = reserve(&f, &mut contender, conversation, denied_operation, &compact).await;
        contender.commit().await.unwrap();
        denied
    };
    let publish = async {
        wait_blocking_query(&f.pool, pid, "select pg_advisory_xact_lock%").await;
        original.commit().await.unwrap();
    };
    let duplicate = async {
        let mut tx = f.pool.begin().await.unwrap();
        let same = reserve(&f, &mut tx, conversation, operation, &input).await;
        tx.commit().await.unwrap();
        same
    };
    let (denied, same, ()) = tokio::join!(race, duplicate, publish);
    assert!(denied.is_none());
    assert_eq!(same, Some(winner.clone()));

    let mut replay = f.pool.begin().await.unwrap();
    let mut changed = input.clone();
    changed.dispatch_attempt += 1;
    assert!(
        reserve(&f, &mut replay, conversation, operation, &changed)
            .await
            .is_none()
    );
    changed = input.clone();
    let Some(pb::command::Kind::GoNativeInput(body)) = &mut changed.kind else {
        unreachable!()
    };
    body.input.as_mut().unwrap().direct_owner_input = true;
    assert!(
        reserve(&f, &mut replay, conversation, operation, &changed)
            .await
            .is_none()
    );
    assert!(
        reserve(&f, &mut replay, conversation, Uuid::now_v7(), &input)
            .await
            .is_none()
    );
    replay.commit().await.unwrap();
    let native_count: i64 = sqlx::query_scalar("select count(*) from go_native_reservations")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(native_count, 2);
    assert_eq!(workload(&f).await.active_paid, 2);
    let row = sqlx::query_as::<_, (String,)>("select delivery_state from commands where id=$1")
        .bind(winner.command_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(row.0, "native_reserved");
    let row = sqlx::query_as::<_, canterlot_hub::outbox::CommandRow>(
        "select * from commands where id=$1",
    )
    .bind(winner.command_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(canterlot_hub::outbox::to_proto(&row).is_err());

    let other = bind_shared_source(&mut f, 1).await;
    let (conversation, execution) = target(&f, &other).await;
    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, conversation, execution, &other).await;
    compact.command_id = Uuid::now_v7().to_string();
    compact.execution_id = execution.to_string();
    compact.kind = Some(pb::command::Kind::GoNativeCompact(pb::GoNativeCompact {
        binding: Some(other.clone()),
        compact: Some(pb::CompactSession {}),
    }));
    assert!(
        reserve(&f, &mut tx, conversation, Uuid::now_v7(), &compact)
            .await
            .is_none()
    );
    tx.commit().await.unwrap();

    policy(&f, 100.0, 100.0, 5).await;
    let mut tx = f.pool.begin().await.unwrap();
    let compact = reserve(&f, &mut tx, conversation, Uuid::now_v7(), &compact)
        .await
        .unwrap();
    assert_eq!(compact.assignment.unwrap().turn_id, compact.command_id);
    tx.commit().await.unwrap();
    assert_eq!(workload(&f).await.active_paid, 3);
}

#[tokio::test]
async fn reservation_rolls_back_and_retains_revoked_evidence() {
    let pool = testkit::db().await;
    let (f, mut binding) = named_fixture(pool).await;
    binding.pricing = pb::GoPricing::Free as i32;
    let (conversation, execution) = target(&f, &binding).await;
    let (foreign_chat, _) = target(&f, &binding).await;
    let input = input(conversation, execution, &binding);
    let operation = Uuid::now_v7();
    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, conversation, execution, &binding).await;
    assert_eq!(
        reserve(&f, &mut tx, conversation, operation, &input)
            .await
            .unwrap()
            .assignment
            .unwrap()
            .billing,
        TurnBilling::Free
    );
    tx.rollback().await.unwrap();
    assert_eq!(workload(&f).await.free, 0);

    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, conversation, execution, &binding).await;
    let mut foreign = input.clone();
    foreign.execution_generation += 1;
    assert!(
        reserve(&f, &mut tx, conversation, operation, &foreign)
            .await
            .is_none()
    );
    assert!(
        reserve(&f, &mut tx, foreign_chat, operation, &input)
            .await
            .is_none()
    );
    let existing = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state)
         values($1,$2,$3,'go_input','{}','held')",
    )
    .bind(existing)
    .bind(f.scope().machine)
    .bind(conversation)
    .execute(&mut *tx)
    .await
    .unwrap();
    foreign = input.clone();
    foreign.command_id = existing.to_string();
    assert!(
        reserve(&f, &mut tx, conversation, operation, &foreign)
            .await
            .is_none()
    );
    let winner = reserve(&f, &mut tx, conversation, operation, &input)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(workload(&f).await.free, 1);
    sqlx::query(
        "update go_native_owner_approvals set state='revoked', revoked_at=clock_timestamp()
          where request_id=$1",
    )
    .bind(binding.approval_request_id.parse::<Uuid>().unwrap())
    .execute(&f.pool)
    .await
    .unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        reserve(&f, &mut tx, conversation, operation, &input)
            .await
            .is_none()
    );
    assert_eq!(
        quota_turns::turn_assignment_in_tx(&mut tx, f.scope().owner, winner.command_id)
            .await
            .unwrap(),
        winner.assignment
    );
    tx.commit().await.unwrap();
}
