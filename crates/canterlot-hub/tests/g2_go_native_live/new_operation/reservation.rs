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
    use pb::command::Kind;
    let binding = match command.kind.as_ref().unwrap() {
        Kind::GoNativeStart(body) => body.binding.as_ref(),
        Kind::GoNativeInput(body) => body.binding.as_ref(),
        Kind::GoNativeSteer(body) => body.binding.as_ref(),
        Kind::GoNativeCompact(body) => body.binding.as_ref(),
        _ => None,
    };
    let registry = if binding.is_some_and(|binding| binding.pricing == pb::GoPricing::Free as i32) {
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

fn start_command(
    conversation: Uuid,
    execution: Uuid,
    binding: &pb::GoNativeExecutionBinding,
    native_id: &str,
) -> pb::Command {
    command(
        execution,
        pb::command::Kind::GoNativeStart(pb::GoNativeStart {
            binding: Some(binding.clone()),
            start: Some(pb::StartExecution {
                conversation_id: conversation.to_string(),
                harness: binding.harness.clone(),
                model: binding.model.clone(),
                workdir: "/tmp/synthetic".into(),
                native_conversation_id: native_id.into(),
                ..Default::default()
            }),
        }),
    )
}

async fn start(
    f: &Fixture,
    tx: &mut Transaction<'_, Postgres>,
    conversation: Uuid,
    execution: Uuid,
    binding: &pb::GoNativeExecutionBinding,
) {
    let start = start_command(conversation, execution, binding, "");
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
    assert_eq!(same.as_ref(), Some(&winner));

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

fn compact(execution: Uuid, binding: &pb::GoNativeExecutionBinding) -> pb::Command {
    command(
        execution,
        pb::command::Kind::GoNativeCompact(pb::GoNativeCompact {
            binding: Some(binding.clone()),
            compact: Some(pb::CompactSession {}),
        }),
    )
}

#[tokio::test]
async fn reservation_review_start_pins_fresh_and_resume_intent() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let (fresh_chat, fresh_execution) = target(&f, &binding).await;
    let (resumed_chat, resumed_execution) = target(&f, &binding).await;
    sqlx::query("update executions set native_conversation_id='ses_intended' where id=$1")
        .bind(resumed_execution)
        .execute(&f.pool)
        .await
        .unwrap();

    let mut tx = f.pool.begin().await.unwrap();
    let wrong = start_command(fresh_chat, fresh_execution, &binding, "ses_other");
    let wrong_fresh = reserve(&f, &mut tx, fresh_chat, Uuid::now_v7(), &wrong).await;
    tx.rollback().await.unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    let wrong = start_command(resumed_chat, resumed_execution, &binding, "");
    let wrong_resume = reserve(&f, &mut tx, resumed_chat, Uuid::now_v7(), &wrong).await;
    tx.rollback().await.unwrap();

    let mut tx = f.pool.begin().await.unwrap();
    let good = start_command(fresh_chat, fresh_execution, &binding, "");
    let op = Uuid::now_v7();
    let first = reserve(&f, &mut tx, fresh_chat, op, &good)
        .await
        .expect("fresh start");
    let good_resume = start_command(resumed_chat, resumed_execution, &binding, "ses_intended");
    assert!(
        reserve(&f, &mut tx, resumed_chat, Uuid::now_v7(), &good_resume)
            .await
            .is_some()
    );
    sqlx::query(
        "update executions set native_conversation_id='ses_assigned',state='running' where id=$1",
    )
    .bind(fresh_execution)
    .execute(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        reserve(&f, &mut tx, fresh_chat, op, &good).await,
        Some(first)
    );
    tx.commit().await.unwrap();
    assert!(
        wrong_fresh.is_none(),
        "fresh execution accepted an unrelated resume"
    );
    assert!(
        wrong_resume.is_none(),
        "resume execution accepted a fresh start"
    );
}

#[tokio::test]
async fn reservation_review_pending_switch_cannot_become_effective_binding() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let (conversation, execution) = target(&f, &binding).await;
    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, conversation, execution, &binding).await;
    let first = compact(execution, &binding);
    assert!(
        reserve(&f, &mut tx, conversation, Uuid::now_v7(), &first)
            .await
            .is_some()
    );

    let mut switched = binding.clone();
    switched.pricing = pb::GoPricing::Free as i32;
    let change = input(conversation, execution, &switched);
    let operation = Uuid::now_v7();
    let recorded = reserve(&f, &mut tx, conversation, operation, &change)
        .await
        .expect("explicit queued switch");
    assert_eq!(
        reserve(&f, &mut tx, conversation, operation, &change).await,
        Some(recorded)
    );
    let old_model = reserve(
        &f,
        &mut tx,
        conversation,
        Uuid::now_v7(),
        &compact(execution, &binding),
    )
    .await;
    let new_model = reserve(
        &f,
        &mut tx,
        conversation,
        Uuid::now_v7(),
        &compact(execution, &switched),
    )
    .await;
    let implicit = reserve(
        &f,
        &mut tx,
        conversation,
        Uuid::now_v7(),
        &input(conversation, execution, &binding),
    )
    .await;
    tx.commit().await.unwrap();
    assert!(
        old_model.is_none(),
        "queued switch left the original price usable by compact"
    );
    assert!(
        new_model.is_none(),
        "queued switch made its price effective without acceptance"
    );
    assert!(
        implicit.is_none(),
        "queued switch left the original binding usable by input"
    );
}

#[tokio::test]
async fn reservation_review_retirement_blocks_new_work_before_stop_ack() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let (conversation, execution) = target(&f, &binding).await;
    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, conversation, execution, &binding).await;
    sqlx::query("update executions set state='running' where id=$1")
        .bind(execution)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(
        reserve(
            &f,
            &mut tx,
            conversation,
            Uuid::now_v7(),
            &compact(execution, &binding)
        )
        .await
        .is_some()
    );
    sqlx::query("update executions set retired_reason='rewound' where id=$1")
        .bind(execution)
        .execute(&mut *tx)
        .await
        .unwrap();
    let denied = reserve(
        &f,
        &mut tx,
        conversation,
        Uuid::now_v7(),
        &compact(execution, &binding),
    )
    .await;
    tx.commit().await.unwrap();
    assert!(
        denied.is_none(),
        "retired generation still consumed a paid slot"
    );
    assert_eq!(workload(&f).await.active_paid, 1);
}

fn text_block(text: &str) -> pb::ContentBlock {
    pb::ContentBlock {
        block: Some(pb::content_block::Block::Text(pb::TextBlock {
            text: text.into(),
        })),
    }
}

fn input_body(command: &mut pb::Command) -> &mut pb::DeliverInput {
    let Some(pb::command::Kind::GoNativeInput(body)) = &mut command.kind else {
        panic!("expected input")
    };
    body.input.as_mut().unwrap()
}

async fn materialize_input(
    f: &Fixture,
    tx: &mut Transaction<'_, Postgres>,
    conversation: Uuid,
    id: &str,
    command: Uuid,
    seq: i64,
    state: &str,
) {
    sqlx::query(
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,command_id,received_at)
         values($1,$2,$3,$4,$5,'[]',$6,$7,clock_timestamp())",
    )
    .bind(id.parse::<Uuid>().unwrap())
    .bind(conversation)
    .bind(f.scope().owner)
    .bind(seq)
    .bind(id)
    .bind(state)
    .bind(command)
    .execute(&mut **tx).await.unwrap();
}

#[tokio::test]
async fn reservation_review_steer_checks_exact_ordered_target_content() {
    let pool = testkit::db().await;
    let (f, mut binding) = named_fixture(pool).await;
    binding.pricing = pb::GoPricing::Free as i32;
    let (conversation, execution) = target(&f, &binding).await;
    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, conversation, execution, &binding).await;
    let mut running = input(conversation, execution, &binding);
    let running_id = input_body(&mut running).input_id.clone();
    let running_res = reserve(&f, &mut tx, conversation, Uuid::now_v7(), &running)
        .await
        .unwrap();
    materialize_input(
        &f,
        &mut tx,
        conversation,
        &running_id,
        running_res.command_id,
        1,
        "accepted",
    )
    .await;
    quota_turns::mark_turn_transmission_started_in_tx(
        &mut tx,
        f.scope().owner,
        running_res.command_id,
        f.now().await,
    )
    .await
    .unwrap();
    sqlx::query("update executions set state='running' where id=$1")
        .bind(execution)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("update queue_state set run_slot='running',run_slot_input_id=$2,run_slot_attempt=1 where conversation_id=$1")
        .bind(conversation).bind(running_id.parse::<Uuid>().unwrap()).execute(&mut *tx).await.unwrap();
    let mut queued = input(conversation, execution, &binding);
    let queued_body = input_body(&mut queued);
    queued_body.content = vec![text_block("first"), text_block("second")];
    queued_body.settings = None;
    let target_input = queued_body.input_id.clone();
    let content = queued_body.content.clone();
    let queued_res = reserve(&f, &mut tx, conversation, Uuid::now_v7(), &queued)
        .await
        .unwrap();
    materialize_input(
        &f,
        &mut tx,
        conversation,
        &target_input,
        queued_res.command_id,
        2,
        "queued",
    )
    .await;
    tx.commit().await.unwrap();

    let steer = |content| {
        command(
            execution,
            pb::command::Kind::GoNativeSteer(pb::GoNativeSteer {
                binding: Some(binding.clone()),
                steer: Some(pb::SteerInput {
                    conversation_id: conversation.to_string(),
                    input_id: target_input.clone(),
                    expected_running_command_id: running.command_id.clone(),
                    content,
                    settings: None,
                }),
            }),
        )
    };
    let mut tx = f.pool.begin().await.unwrap();
    let altered = steer(vec![text_block("second"), text_block("first")]);
    let wrong = reserve(&f, &mut tx, conversation, Uuid::now_v7(), &altered).await;
    tx.rollback().await.unwrap();

    let mut tx = f.pool.begin().await.unwrap();
    let exact = steer(content);
    let operation = Uuid::now_v7();
    let accepted = reserve(&f, &mut tx, conversation, operation, &exact)
        .await
        .expect("exact content is representable");
    assert!(accepted.assignment.is_none());
    assert_eq!(
        reserve(&f, &mut tx, conversation, operation, &exact).await,
        Some(accepted)
    );
    tx.commit().await.unwrap();
    assert!(
        wrong.is_none(),
        "reordered target content occupied the steering slot"
    );
    assert_eq!(workload(&f).await.free, 2);
}
