#[path = "reservation/issuance.rs"]
mod issuance;

use super::*;

pub(super) async fn target(f: &Fixture, binding: &pb::GoNativeExecutionBinding) -> (Uuid, Uuid) {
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
    reserve_with_registry(f, &registry, tx, conversation, operation, command).await
}

async fn reserve_with_registry(
    f: &Fixture,
    registry: &canterlot_hub::session::Registry,
    tx: &mut Transaction<'_, Postgres>,
    conversation: Uuid,
    operation: Uuid,
    command: &pb::Command,
) -> Option<testkit::NativeReservation> {
    let control = approval::ExecutionControl::capture(registry, f.scope()).unwrap();
    testkit::reserve_native_in_tx(
        tx,
        registry,
        control,
        testkit::NativeOperationKey {
            conversation,
            operation_id: operation,
            command,
        },
        testkit::OperationAuthority::DirectOwner {
            owner: f.scope().owner,
        },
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

pub(super) async fn start(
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

    sqlx::query(
        "update owners set routing_policy=jsonb_set(routing_policy,'{providers,opencode,max_monthly_percent}','100')
          where id=$1",
    )
    .bind(f.scope().owner)
    .execute(&f.pool)
    .await
    .unwrap();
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
    // Этот конфликт обнаруживается после вставки команды. Фиксация вызвавшего
    // не должна оставить ни команду, ни назначение для проигравшего запроса.
    let mut same_input = input.clone();
    same_input.command_id = Uuid::now_v7().to_string();
    let losing_id = same_input.command_id.parse::<Uuid>().unwrap();
    assert!(
        reserve(&f, &mut tx, conversation, Uuid::now_v7(), &same_input)
            .await
            .is_none()
    );
    let different_input = self::input(conversation, execution, &binding);
    assert!(
        reserve(&f, &mut tx, conversation, operation, &different_input)
            .await
            .is_none()
    );
    tx.commit().await.unwrap();
    assert_eq!(workload(&f).await.free, 1);
    assert!(
        !sqlx::query_scalar::<_, bool>("select exists(select 1 from commands where id=$1)")
            .bind(losing_id)
            .fetch_one(&f.pool)
            .await
            .unwrap()
    );
    let mut changed_activation = f.pool.begin().await.unwrap();
    sqlx::query(
        "update quota_pair_lifecycle set confirmation_id=$1 where owner_id=$2 and account=$3",
    )
    .bind(Uuid::now_v7())
    .bind(f.scope().owner)
    .bind(MAIN.1)
    .execute(&mut *changed_activation)
    .await
    .unwrap();
    let registry = free_price_registry(&f);
    let control = approval::ExecutionControl::capture(&registry, f.scope()).unwrap();
    assert!(
        approval::prove_execution_in_tx(
            &mut changed_activation,
            &registry,
            control,
            &binding,
            &LimitsConfig::default()
        )
        .await
        .unwrap()
        .is_some(),
        "control: free proof survives a synthetic change of activation"
    );
    assert!(
        reserve(&f, &mut changed_activation, conversation, operation, &input)
            .await
            .is_none()
    );
    changed_activation.rollback().await.unwrap();

    let mut cancelled = f.pool.begin().await.unwrap();
    quota_turns::cancel_turn_before_transmission_in_tx(
        &mut cancelled,
        f.scope().owner,
        winner.command_id,
        f.now().await,
    )
    .await
    .unwrap();
    assert!(
        reserve(&f, &mut cancelled, conversation, operation, &input)
            .await
            .is_none()
    );
    cancelled.rollback().await.unwrap();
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

async fn cancel_unsent_compact(
    f: &Fixture,
    tx: &mut Transaction<'_, Postgres>,
    compact: &testkit::NativeReservation,
) {
    let cancelled = quota_turns::cancel_turn_before_transmission_in_tx(
        tx,
        f.scope().owner,
        compact.command_id,
        f.now().await,
    )
    .await
    .unwrap();
    assert!(cancelled.changed());
    assert_eq!(
        cancelled.assignment().state,
        quota_turns::TurnState::Cancelled
    );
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
    let reserved = reserve(&f, &mut tx, conversation, Uuid::now_v7(), &first)
        .await
        .expect("compact before switch");

    let mut switched = binding.clone();
    switched.pricing = pb::GoPricing::Free as i32;
    let change = input(conversation, execution, &switched);
    let operation = Uuid::now_v7();
    assert!(
        reserve(&f, &mut tx, conversation, operation, &change)
            .await
            .is_none(),
        "outstanding compact must block an explicit switch"
    );
    cancel_unsent_compact(&f, &mut tx, &reserved).await;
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
    input: &pb::DeliverInput,
    command: Uuid,
    seq: i64,
    state: &str,
) {
    let content: Vec<_> = input
        .content
        .iter()
        .map(|block| {
            use canterlot_hub::delivery::submit::ContentBlock;
            match block.block.as_ref().unwrap() {
                pb::content_block::Block::Text(text) => ContentBlock::Text {
                    text: text.text.clone(),
                },
                pb::content_block::Block::Attachment(reference) => {
                    ContentBlock::from_ref(reference).unwrap()
                }
            }
        })
        .collect();
    sqlx::query(
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,command_id,received_at,agent_confirmed_at)
         values($1,$2,$3,$4,$5,$6,$7,$8,clock_timestamp(), case when $7='accepted' then clock_timestamp() end)",
    )
    .bind(input.input_id.parse::<Uuid>().unwrap())
    .bind(input.conversation_id.parse::<Uuid>().unwrap())
    .bind(f.scope().owner)
    .bind(seq)
    .bind(&input.input_id)
    .bind(serde_json::to_value(content).unwrap())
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
        input_body(&mut running),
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
    use canterlot_hub::model::RunSlot;
    let running_slot = RunSlot::Running {
        input_id: running_id.parse().unwrap(),
    };
    let (slot, id, attempt) = running_slot.to_columns();
    sqlx::query("update queue_state set run_slot=$2,run_slot_input_id=$3,run_slot_attempt=$4 where conversation_id=$1")
        .bind(conversation).bind(slot).bind(id).bind(attempt).execute(&mut *tx).await.unwrap();
    let (slot, id, attempt): (String, Option<Uuid>, Option<i32>) = sqlx::query_as(
        "select run_slot,run_slot_input_id,run_slot_attempt from queue_state where conversation_id=$1",
    ).bind(conversation).fetch_one(&mut *tx).await.unwrap();
    assert_eq!(
        RunSlot::from_columns(&slot, id, attempt).unwrap(),
        running_slot
    );
    let mut queued = input(conversation, execution, &binding);
    let queued_body = input_body(&mut queued);
    queued_body.content = vec![
        text_block("first"),
        pb::ContentBlock {
            block: Some(pb::content_block::Block::Attachment(pb::AttachmentRef {
                attachment_id: Uuid::now_v7().to_string(),
                name: "synthetic.txt".into(),
                mime: "text/plain".into(),
                size: 3,
                sha256: format!("{:064x}", 1),
                image: false,
            })),
        },
    ];
    queued_body.settings = None;
    let target_input = queued_body.input_id.clone();
    let content = queued_body.content.clone();
    let queued_res = reserve(&f, &mut tx, conversation, Uuid::now_v7(), &queued)
        .await
        .unwrap();
    materialize_input(
        &f,
        &mut tx,
        input_body(&mut queued),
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
    let mut reordered = content.clone();
    reordered.reverse();
    let altered = steer(reordered);
    let wrong = reserve(&f, &mut tx, conversation, Uuid::now_v7(), &altered).await;
    tx.rollback().await.unwrap();

    let mut tx = f.pool.begin().await.unwrap();
    let mut changed_attachment = content.clone();
    let Some(pb::content_block::Block::Attachment(attachment)) = &mut changed_attachment[1].block
    else {
        unreachable!()
    };
    attachment.attachment_id = Uuid::now_v7().to_string();
    assert!(
        reserve(
            &f,
            &mut tx,
            conversation,
            Uuid::now_v7(),
            &steer(changed_attachment)
        )
        .await
        .is_none()
    );

    let exact = steer(content);
    let mut paid = exact.clone();
    let Some(pb::command::Kind::GoNativeSteer(body)) = &mut paid.kind else {
        unreachable!()
    };
    body.binding.as_mut().unwrap().pricing = pb::GoPricing::Paid as i32;
    assert!(
        reserve(&f, &mut tx, conversation, Uuid::now_v7(), &paid)
            .await
            .is_none()
    );

    let target_id = target_input.parse::<Uuid>().unwrap();
    sqlx::query("update inputs set content='[]' where id=$1")
        .bind(target_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(
        reserve(&f, &mut tx, conversation, Uuid::now_v7(), &exact)
            .await
            .is_none(),
        "the materialized input must match independently of the reserved body"
    );
    tx.rollback().await.unwrap();

    let operation = Uuid::now_v7();
    let grant_id = set_grant(&f, &binding, 0).await;
    let mut tx = f.pool.begin().await.unwrap();
    let delegated = testkit::OperationAuthority::DirectDelegate {
        owner: f.scope().owner,
        sender: Uuid::now_v7(),
        grant_id,
    };
    assert!(
        reserve_as(&f, &mut tx, operation_key(conversation, &exact), delegated)
            .await
            .is_none(),
        "a delegate grant cannot promote the owner's queued input"
    );
    let mut delegate_input = queued.clone();
    delegate_input.command_id = Uuid::now_v7().to_string();
    let delegate_input_id = Uuid::now_v7().to_string();
    input_body(&mut delegate_input).input_id = delegate_input_id.clone();
    let delegate_res = reserve_as(
        &f,
        &mut tx,
        operation_key(conversation, &delegate_input),
        delegated,
    )
    .await
    .unwrap();
    materialize_input(
        &f,
        &mut tx,
        input_body(&mut delegate_input),
        delegate_res.command_id,
        3,
        "queued",
    )
    .await;
    let mut delegate_steer = exact.clone();
    delegate_steer.command_id = Uuid::now_v7().to_string();
    let Some(pb::command::Kind::GoNativeSteer(body)) = delegate_steer.kind.as_mut() else {
        unreachable!()
    };
    body.steer.as_mut().unwrap().input_id = delegate_input_id;
    let delegate_key = operation_key(conversation, &delegate_steer);
    let another_sender = testkit::OperationAuthority::DirectDelegate {
        owner: f.scope().owner,
        sender: Uuid::now_v7(),
        grant_id,
    };
    assert!(
        reserve_as(&f, &mut tx, delegate_key, another_sender)
            .await
            .is_none()
    );
    assert!(
        reserve_as(&f, &mut tx, delegate_key, delegated)
            .await
            .unwrap()
            .assignment
            .is_none()
    );
    assert!(revalidate(&f, &mut tx, delegate_key).await);

    tx.rollback().await.unwrap();

    let mut tx = f.pool.begin().await.unwrap();
    let accepted = reserve(&f, &mut tx, conversation, operation, &exact)
        .await
        .expect("exact content is representable");
    assert!(accepted.assignment.is_none());
    assert_eq!(
        reserve(&f, &mut tx, conversation, operation, &exact).await,
        Some(accepted)
    );
    sqlx::query("update queue_state set run_slot_attempt=1 where conversation_id=$1")
        .bind(conversation)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(
        reserve(&f, &mut tx, conversation, operation, &exact)
            .await
            .is_none(),
        "a running slot with a dispatch attempt is malformed"
    );
    sqlx::query("update queue_state set run_slot_attempt=null where conversation_id=$1")
        .bind(conversation)
        .execute(&mut *tx)
        .await
        .unwrap();

    let running_id = running_id.parse::<Uuid>().unwrap();
    sqlx::query("update inputs set state='acceptance_unconfirmed' where id=$1")
        .bind(running_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(
        reserve(&f, &mut tx, conversation, operation, &exact)
            .await
            .is_none(),
        "unconfirmed acceptance cannot establish the running target"
    );
    sqlx::query("update inputs set state='accepted' where id=$1")
        .bind(running_id)
        .execute(&mut *tx)
        .await
        .unwrap();

    sqlx::query("update queue_state set run_slot_input_id=$2 where conversation_id=$1")
        .bind(conversation)
        .bind(target_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(
        reserve(&f, &mut tx, conversation, operation, &exact)
            .await
            .is_none(),
        "a different input cannot occupy the slot of the pinned running command"
    );
    sqlx::query("update queue_state set run_slot_input_id=$2 where conversation_id=$1")
        .bind(conversation)
        .bind(running_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("update inputs set cancel_requested=true where id=$1")
        .bind(target_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(
        reserve(&f, &mut tx, conversation, operation, &exact)
            .await
            .is_none()
    );
    tx.commit().await.unwrap();
    assert!(
        wrong.is_none(),
        "reordered target content occupied the steering slot"
    );
    assert_eq!(workload(&f).await.free, 2);
}

#[tokio::test]
async fn reservation_review_model_switch_blocks_implicit_input_and_ambiguous_compact() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool).await;
    let mut two_models = catalog();
    two_models.entries[0]
        .models
        .push(model(MODEL_SECOND, &["low"], "low"));
    f.report("two-model-control", declarations(), two_models)
        .await;
    let receipt = f.approve(MAIN.0).await;
    let a = active_binding(&f, &receipt).await;
    let mut b = a.clone();
    b.model = MODEL_SECOND.into();
    b.pricing = pb::GoPricing::Free as i32;
    activate(&f).await;
    reading_now(&f).await;
    let prices =
        canterlot_hub::pricing::PriceBook::with_overrides(&std::collections::BTreeMap::from([
            (
                MODEL.into(),
                canterlot_hub::config::PriceConfig {
                    input: 1.0,
                    output: 1.0,
                    cache_read: None,
                    cache_write: None,
                },
            ),
            (
                MODEL_SECOND.into(),
                canterlot_hub::config::PriceConfig {
                    input: 0.0,
                    output: 0.0,
                    cache_read: None,
                    cache_write: None,
                },
            ),
        ]));
    let registry = f
        .hub
        .registry
        .clone()
        .with_named_authority(std::sync::Arc::new(
            canterlot_hub::go_policy::PolicyNamedAuthority::new(prices),
        ));
    let (conversation, execution) = target(&f, &a).await;
    let mut tx = f.pool.begin().await.unwrap();
    let control = approval::ExecutionControl::capture(&registry, f.scope()).unwrap();
    for binding in [&a, &b] {
        assert!(
            approval::prove_execution_in_tx(
                &mut tx,
                &registry,
                control,
                binding,
                &LimitsConfig::default()
            )
            .await
            .unwrap()
            .is_some(),
            "both catalog models must prove under the same price book"
        );
    }
    let initial = start_command(conversation, execution, &a, "");
    assert!(
        reserve_with_registry(
            &f,
            &registry,
            &mut tx,
            conversation,
            Uuid::now_v7(),
            &initial
        )
        .await
        .is_some()
    );
    let switch = input(conversation, execution, &b);
    assert!(
        reserve_with_registry(
            &f,
            &registry,
            &mut tx,
            conversation,
            Uuid::now_v7(),
            &switch
        )
        .await
        .is_some()
    );
    let mut implicit = input(conversation, execution, &a);
    input_body(&mut implicit).settings = None;
    let implicit = reserve_with_registry(
        &f,
        &registry,
        &mut tx,
        conversation,
        Uuid::now_v7(),
        &implicit,
    )
    .await;
    let mut compacts = Vec::new();
    for binding in [&a, &b] {
        compacts.push(
            reserve_with_registry(
                &f,
                &registry,
                &mut tx,
                conversation,
                Uuid::now_v7(),
                &compact(execution, binding),
            )
            .await,
        );
    }
    tx.commit().await.unwrap();
    assert!(
        implicit.is_none(),
        "implicit input assumed the original model after a queued switch"
    );
    assert!(
        compacts.iter().all(Option::is_none),
        "compact assumed an effective binding without switch settlement"
    );
}

#[tokio::test]
async fn reservation_denies_a_conversation_bound_to_v1() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let mut tx = f.pool.begin().await.unwrap();
    let command = register(&f, &mut tx, &binding.harness, f.now().await).await;
    mark_v1_input(&mut tx, command, &binding).await;
    let conversation: Uuid = sqlx::query_scalar("select conversation_id from commands where id=$1")
        .bind(command)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    sqlx::query("insert into queue_state(conversation_id) values($1)")
        .bind(conversation)
        .execute(&mut *tx)
        .await
        .unwrap();
    let execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'created')",
    )
    .bind(execution)
    .bind(conversation)
    .execute(&mut *tx)
    .await
    .unwrap();
    let start = command_for_v1_target(execution, conversation, &binding);
    assert!(
        reserve(&f, &mut tx, conversation, Uuid::now_v7(), &start)
            .await
            .is_none()
    );
    tx.commit().await.unwrap();
    assert_eq!(workload(&f).await.active_paid, 1);
}

fn command_for_v1_target(
    execution: Uuid,
    conversation: Uuid,
    binding: &pb::GoNativeExecutionBinding,
) -> pb::Command {
    let mut command = start_command(conversation, execution, binding, "");
    let Some(pb::command::Kind::GoNativeStart(body)) = &mut command.kind else {
        unreachable!()
    };
    body.start.as_mut().unwrap().workdir = "/tmp/w".into();
    command
}

async fn ordinary_model_command(f: &Fixture, conversation: Uuid, kind: &str) -> Uuid {
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into commands (id,machine_id,conversation_id,kind,payload,delivery_state)
         values ($1,$2,$3,$4,'{}','held')",
    )
    .bind(command)
    .bind(f.scope().machine)
    .bind(conversation)
    .bind(kind)
    .execute(&f.pool)
    .await
    .unwrap();
    command
}

async fn assign_model(
    tx: &mut Transaction<'_, Postgres>,
    command: Uuid,
    execution: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update commands set kind='deliver_input',execution_id=$2,execution_generation=1,
                             delivery_state='pending' where id=$1",
    )
    .bind(command)
    .bind(execution)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[tokio::test]
async fn exclusion_control_ordinary_assignment_on_another_execution() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let (conversation, execution) = target(&f, &binding).await;
    let (other, other_execution) = target(&f, &binding).await;
    let ordinary = ordinary_model_command(&f, other, "deliver_input").await;
    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, conversation, execution, &binding).await;
    tx.commit().await.unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    assign_model(&mut tx, ordinary, other_execution)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn exclusion_native_first_refuses_held_assignment_after_lock_wait() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let (conversation, execution) = target(&f, &binding).await;
    let ordinary = ordinary_model_command(&f, conversation, "deliver_input").await;
    let mut tx = f.pool.begin().await.unwrap();
    let holder = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    start(&f, &mut tx, conversation, execution, &binding).await;
    let pool = f.pool.clone();
    let waiter = tokio::spawn(async move {
        let mut tx = pool.begin().await.unwrap();
        let assignment = assign_model(&mut tx, ordinary, execution).await;
        if assignment.is_ok() {
            tx.commit().await.unwrap();
        } else {
            tx.rollback().await.unwrap();
        }
        assignment
    });
    wait_blocking_query(&f.pool, holder, "update commands set kind=%").await;
    tx.commit().await.unwrap();
    let result = waiter.await.unwrap();
    assert!(
        matches!(&result, Err(sqlx::Error::Database(err))
            if err.constraint() == Some("go_native_mode_conflict")),
        "held assignment crossed the native reservation: {result:?}"
    );
    let row: (Option<Uuid>, String) =
        sqlx::query_as("select execution_id,delivery_state from commands where id=$1")
            .bind(ordinary)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(row, (None, "held".into()));
}

#[tokio::test]
async fn exclusion_ordinary_first_refuses_native_start_after_lock_wait() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let (conversation, execution) = target(&f, &binding).await;
    let ordinary = ordinary_model_command(&f, conversation, "deliver_input").await;
    let mut tx = f.pool.begin().await.unwrap();
    let holder = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assign_model(&mut tx, ordinary, execution).await.unwrap();
    let native_command = start_command(conversation, execution, &binding, "");
    let operation = Uuid::now_v7();
    let waiting = async {
        let mut native_tx = f.pool.begin().await.unwrap();
        let result = reserve(&f, &mut native_tx, conversation, operation, &native_command).await;
        native_tx.commit().await.unwrap();
        result
    };
    let release = async {
        wait_blocking_query(&f.pool, holder, "select go_native_lock_execution_mode%").await;
        tx.commit().await.unwrap();
    };
    let (result, ()) = tokio::join!(waiting, release);
    assert!(
        result.is_none(),
        "native start crossed an ordinary assignment"
    );
    let recorded: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_reservations where operation_id=$1)",
    )
    .bind(operation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(!recorded);
}

async fn write_v1_chat(
    tx: &mut Transaction<'_, Postgres>,
    conversation: Uuid,
    binding: &pb::GoNativeExecutionBinding,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into go_chat_bindings
           (conversation_id,owner_id,machine_id,harness,account,profile_id,
            current_binding_revision,last_account_revision,last_catalog_generation)
         select id,owner_id,machine_id,harness,$2,$3,$4,$5,1 from conversations where id=$1",
    )
    .bind(conversation)
    .bind(&binding.usage_source)
    .bind(binding.source_profile_id.parse::<Uuid>().unwrap())
    .bind(binding.source_binding_revision.parse::<Uuid>().unwrap())
    .bind(binding.account_revision)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn write_v1_execution(
    tx: &mut Transaction<'_, Postgres>,
    execution: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into go_execution_bindings
           (execution_id,conversation_id,execution_generation,machine_id,harness,account,profile_id,
            binding_revision,account_revision,catalog_generation,model,pricing)
         select e.id,e.conversation_id,e.generation,b.machine_id,b.harness,b.account,b.profile_id,
                b.current_binding_revision,b.last_account_revision,b.last_catalog_generation,
                c.model,'paid'
         from executions e join go_chat_bindings b on b.conversation_id=e.conversation_id
                           join conversations c on c.id=e.conversation_id
         where e.id=$1",
    )
    .bind(execution)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

fn assert_native_conflict<T: std::fmt::Debug>(result: Result<T, sqlx::Error>) {
    assert!(
        matches!(&result, Err(sqlx::Error::Database(err))
            if err.is_check_violation() && err.constraint() == Some("go_native_mode_conflict")),
        "expected the native mode constraint: {result:?}"
    );
}

#[tokio::test]
async fn exclusion_v1_binding_waits_then_conflicts_and_old_native_history_is_local() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let (conversation, execution) = target(&f, &binding).await;
    let mut tx = f.pool.begin().await.unwrap();
    let holder = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    start(&f, &mut tx, conversation, execution, &binding).await;

    let writer = async {
        let mut writer = f.pool.begin().await.unwrap();
        assert_native_conflict(write_v1_chat(&mut writer, conversation, &binding).await);
        writer.rollback().await.unwrap();
    };
    let release = async {
        wait_blocking_query(&f.pool, holder, "insert into go_chat_bindings%").await;
        tx.commit().await.unwrap();
    };
    tokio::join!(writer, release);

    let latest = Uuid::now_v7();
    let mut tx = f.pool.begin().await.unwrap();
    sqlx::query("update executions set state='stopped' where id=$1")
        .bind(execution)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,2,'created')",
    )
    .bind(latest)
    .bind(conversation)
    .execute(&mut *tx)
    .await
    .unwrap();
    let stale = start_command(conversation, execution, &binding, "");
    assert!(
        reserve(&f, &mut tx, conversation, Uuid::now_v7(), &stale)
            .await
            .is_none()
    );
    write_v1_chat(&mut tx, conversation, &binding)
        .await
        .unwrap();
    write_v1_execution(&mut tx, latest).await.unwrap();
    tx.commit().await.unwrap();

    let mut tx = f.pool.begin().await.unwrap();
    assert_native_conflict(write_v1_execution(&mut tx, execution).await);
    tx.rollback().await.unwrap();
    let bound: Vec<Uuid> = sqlx::query_scalar(
        "select execution_id from go_execution_bindings where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(bound, vec![latest]);

    let mut tx = f.pool.begin().await.unwrap();
    let result = sqlx::query(
        "insert into go_command_bindings
           (command_id,conversation_id,execution_id,execution_generation,machine_id,harness,account,
            profile_id,binding_revision,account_revision,catalog_generation,model,pricing,kind)
         select r.command_id,r.conversation_id,r.execution_id,r.execution_generation,r.machine_id,
                b.harness,b.account,b.profile_id,b.current_binding_revision,b.last_account_revision,
                b.last_catalog_generation,c.model,'paid','go_start'
           from go_native_reservations r join go_chat_bindings b using (conversation_id)
           join conversations c on c.id=r.conversation_id
          where r.execution_id=$1 and r.start_anchor",
    )
    .bind(execution)
    .execute(&mut *tx)
    .await;
    assert_native_conflict(result);
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn exclusion_real_submission_stays_held_and_stop_reaches_the_outbox() {
    use canterlot_hub::delivery::{
        control::{self, StopExecutionOutcome},
        dispatch::{self, BlockReason, DispatchOutcome, GateInputs},
        submit::{self, ContentBlock, SubmitInput},
    };
    use canterlot_hub::outbox;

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
    tx.commit().await.unwrap();

    let input = submit::submit_input(
        &f.pool,
        SubmitInput {
            owner_id: f.scope().owner,
            conversation_id: conversation,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text {
                text: "synthetic input".into(),
            }],
            received_at: f.now().await,
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap();

    let outcome = dispatch::dispatch_next(
        &f.pool,
        conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec![],
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        DispatchOutcome::Blocked(vec![BlockReason::BindingConflict])
    );
    let row: (Option<Uuid>, String) =
        sqlx::query_as("select execution_id,delivery_state from commands where id=$1")
            .bind(input.command_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(row, (None, "held".into()));

    let StopExecutionOutcome::Requested { command_id, .. } = control::request_stop_execution(
        &f.pool,
        f.scope().owner,
        conversation,
        false,
        &Uuid::now_v7().to_string(),
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("stop must remain available");
    };
    let pending = sqlx::query_as::<_, outbox::CommandRow>(
        "select * from commands where execution_id=$1 and delivery_state='pending'",
    )
    .bind(execution)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(pending.len(), 1);
    let claim = outbox::claim_for_send(&f.pool, &pending[0])
        .await
        .unwrap()
        .unwrap();
    let command = outbox::to_proto(&claim.row).unwrap();
    assert_eq!(command.command_id, command_id.to_string());
    assert!(matches!(
        command.kind,
        Some(pb::command::Kind::StopExecution(_))
    ));
}

#[tokio::test]
async fn exclusion_kind_change_rolls_back_and_other_owner_is_unaffected() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let (conversation, execution) = target(&f, &binding).await;
    let control = ordinary_model_command(&f, conversation, "cancel_input").await;
    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, conversation, execution, &binding).await;
    sqlx::query("update commands set execution_id=$2,execution_generation=1 where id=$1")
        .bind(control)
        .bind(execution)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut tx = f.pool.begin().await.unwrap();
    let result = sqlx::query("update commands set kind='go_input' where id=$1")
        .bind(control)
        .execute(&mut *tx)
        .await;
    assert_native_conflict(result);
    tx.rollback().await.unwrap();
    let kind: String = sqlx::query_scalar("select kind from commands where id=$1")
        .bind(control)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(kind, "cancel_input");

    let other = testkit::seed(&f.pool).await;
    assert_ne!(other.owner_id, f.scope().owner);
    let started = canterlot_hub::executions::start(
        &f.pool,
        other.owner_id,
        other.conversation_id,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_ne!(started.execution_id, execution);
}

#[tokio::test]
async fn exclusion_v1_chat_first_refuses_native_start_after_lock_wait() {
    let pool = testkit::db().await;
    check_native_start_waits_for_v1_chat(pool, true).await;
}

#[tokio::test]
async fn exclusion_v1_chat_rollback_allows_native_start_after_lock_wait() {
    let pool = testkit::db().await;
    check_native_start_waits_for_v1_chat(pool, false).await;
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WaiterLockSample {
    blockers: Vec<i32>,
    stage: String,
    wait_type: Option<String>,
    wait_event: Option<String>,
    next: Vec<(i32, String, Vec<i32>)>,
}

async fn sample_backend_lock(
    conn: &mut sqlx::PgConnection,
    pid: i32,
) -> Option<(Vec<i32>, String, Option<String>, Option<String>)> {
    sqlx::query_as(
        "select pg_blocking_pids(pid),
                case when query like '%from conversations%for no key update'
                       then 'conversation'
                     when query like '%from queue_state%for update'
                       then 'queue'
                     when query like 'select pg_advisory_xact_lock%'
                       then 'advisory'
                     else 'other' end,
                wait_event_type, wait_event
           from pg_stat_activity
          where pid=$1 and datname=current_database()",
    )
    .bind(pid)
    .fetch_optional(&mut *conn)
    .await
    .unwrap()
}

async fn sample_refresh_queue_lock(
    conn: &mut sqlx::PgConnection,
    pid: i32,
) -> Option<(Vec<i32>, String, Option<String>, Option<String>)> {
    sqlx::query_as(
        "select pg_blocking_pids(pid),
                case regexp_replace(query, '\\s+', ' ', 'g')
                  when 'select conversation_id from queue_state where conversation_id=$1 for update'
                    then 'queue'
                  else 'other' end,
                wait_event_type, wait_event
           from pg_stat_activity
          where pid=$1 and datname=current_database()",
    )
    .bind(pid)
    .fetch_optional(&mut *conn)
    .await
    .unwrap()
}

async fn check_native_start_waits_for_v1_chat(pool: PgPool, commit_v1_binding: bool) {
    let (f, binding) = named_fixture(pool).await;
    let (conversation, execution) = target(&f, &binding).await;
    let mut holder_tx = f.pool.begin().await.unwrap();
    let mut waiter_tx = f.pool.begin().await.unwrap();
    let mut observer = f.pool.acquire().await.unwrap();
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder_tx)
        .await
        .unwrap();
    let waiter: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *waiter_tx)
        .await
        .unwrap();
    // Отдельный пул из одного соединения закрепляет точный PID проекции активности.
    let refresh_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(f.pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    let refresh_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&refresh_pool)
        .await
        .unwrap();
    // Фоновая проекция активности берёт очередь раньше разговора. Заранее держим
    // очередь в транзакции ожидающего, чтобы третья сторона не встала между
    // держателем привязки и выдающим, но оба замка остались настоящими.
    let queue_open: Option<bool> = sqlx::query_scalar(
        "select not closed from queue_state where conversation_id=$1 for update",
    )
    .bind(conversation)
    .fetch_optional(&mut *waiter_tx)
    .await
    .unwrap();
    assert_eq!(queue_open, Some(true));
    write_v1_chat(&mut holder_tx, conversation, &binding)
        .await
        .unwrap();
    let thresholds = canterlot_hub::activity::Thresholds::from(
        &canterlot_hub::config::ActivityConfig::default(),
    );
    let stale_after = canterlot_hub::config::MachinesConfig::default().metrics_stale_after;
    let refresh = tokio::spawn(async move {
        canterlot_hub::activity::refresh_live(
            &refresh_pool,
            conversation,
            &thresholds,
            stale_after,
            true,
            Uuid::now_v7(),
        )
        .await
    });
    tokio::pin!(refresh);
    // Ждём именно закреплённый процесс на запросе очереди прямо за ожидающим:
    // соседний процесс или другой запрос не могут подтвердить эту гонку.
    let refresh_wait = tokio::select! {
        result = &mut refresh => {
            let outcome = match result {
                Ok(Ok(_)) => "completed",
                Ok(Err(_)) => "db_error",
                Err(_) => "join_error",
            };
            panic!("activity projection {outcome} before waiting on queue behind waiter {waiter}");
        }
        wait = observe_backend(async || {
            let (blockers, stage, wait_type, wait_event) =
                sample_refresh_queue_lock(&mut observer, refresh_pid).await?;
            (blockers == [waiter]
                && stage == "queue"
                && wait_type.as_deref() == Some("Lock")
                && wait_event.is_some())
                .then_some(())
        }) => wait,
    };
    refresh_wait.unwrap_or_else(|| {
        panic!("refresh {refresh_pid} did not wait on queue held by waiter {waiter}")
    });
    let command = start_command(conversation, execution, &binding, "");
    let command_id: Uuid = command.command_id.parse().unwrap();
    let operation = Uuid::now_v7();
    let waiting = async {
        let decision = reserve(&f, &mut waiter_tx, conversation, operation, &command).await;
        (decision, waiter_tx)
    };
    tokio::pin!(waiting);
    let mut last_unexpected: Option<WaiterLockSample> = None;
    let lock = tokio::select! {
        (decision, _) = &mut waiting => {
            panic!("native reservation completed before the conversation lock was observed (reserved={})",
                decision.is_some());
        }
        lock = observe_backend(async || {
            // Снимок активности читается отдельным запросом вне транзакций участников.
            // Текст запроса используется только для закрытой метки этапа.
            let (blockers, stage, wait_type, wait_event) =
                sample_backend_lock(&mut observer, waiter).await?;
            // Состояние запроса и список блокировщиков могут обновиться между чтениями.
            if blockers == [holder]
                && stage == "conversation"
                && wait_type.as_deref() == Some("Lock")
            {
                return Some(WaiterLockSample {
                    blockers,
                    stage,
                    wait_type,
                    wait_event,
                    next: Vec::new(),
                });
            }
            if !blockers.is_empty() {
                let changed = match &last_unexpected {
                    Some(last) => {
                        last.blockers != blockers
                            || last.stage != stage
                            || last.wait_type != wait_type
                            || last.wait_event != wait_event
                    }
                    None => true,
                };
                if changed {
                    let mut next = Vec::new();
                    for blocker in &blockers {
                        if let Some((next_blockers, next_stage, _, _)) =
                            sample_backend_lock(&mut observer, *blocker).await
                        {
                            next.push((*blocker, next_stage, next_blockers));
                        }
                    }
                    last_unexpected = Some(WaiterLockSample {
                        blockers,
                        stage,
                        wait_type,
                        wait_event,
                        next,
                    });
                }
            }
            None
        }) => lock,
    };
    let wait = lock.unwrap_or_else(|| {
        panic!(
            "waiter {waiter} did not reach the conversation lock held by {holder}; last unexpected lock observation: {last_unexpected:?}"
        )
    });
    assert!(
        wait.blockers == [holder]
            && wait.stage == "conversation"
            && wait.wait_type.as_deref() == Some("Lock"),
        "waiter {waiter} reached an unexpected lock: stage={}, event={:?}/{:?}, blockers={:?}, next={:?}, expected holder={holder}",
        wait.stage,
        wait.wait_type,
        wait.wait_event,
        wait.blockers,
        wait.next
    );
    if commit_v1_binding {
        holder_tx.commit().await.unwrap();
    } else {
        holder_tx.rollback().await.unwrap();
    }
    let (decision, waiter_tx) = timeout(WAIT, waiting)
        .await
        .expect("native reservation must complete after the v1 transaction releases the lock");
    assert_eq!(
        decision.as_ref().map(|reserved| reserved.command_id),
        (!commit_v1_binding).then_some(command_id)
    );
    // Фиксируем и отказ, чтобы откат теста не скрыл частичную запись.
    waiter_tx.commit().await.unwrap();
    refresh
        .await
        .expect("activity projection task")
        .expect("concurrent activity projection");
    let stored: (bool, Option<String>, bool, bool) = sqlx::query_as(
        "select exists(select 1 from go_chat_bindings where conversation_id=$1),
                (select delivery_state from commands where id=$2),
                exists(select 1 from go_native_reservations
                        where conversation_id=$1 and operation_id=$3),
                exists(select 1 from quota_turn_assignments where turn_id=$2)",
    )
    .bind(conversation)
    .bind(command_id)
    .bind(operation)
    .fetch_one(&mut *observer)
    .await
    .unwrap();
    let delivery_state = (!commit_v1_binding).then(|| "native_reserved".to_owned());
    assert_eq!(
        stored,
        (commit_v1_binding, delivery_state, !commit_v1_binding, false)
    );
}

#[tokio::test]
async fn exclusion_checks_goal_payload_and_rejects_a_stale_target_generation() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let (conversation, execution) = target(&f, &binding).await;
    let goal = ordinary_model_command(&f, conversation, "goal_command").await;
    let model = ordinary_model_command(&f, conversation, "deliver_input").await;
    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, conversation, execution, &binding).await;
    sqlx::query(
        "update commands set execution_id=$2,execution_generation=1,payload='{\"action\":\"pause\"}' where id=$1",
    )
    .bind(goal)
    .bind(execution)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let result = sqlx::query("update commands set payload='{\"action\":\"resume\"}' where id=$1")
        .bind(goal)
        .execute(&f.pool)
        .await;
    assert_native_conflict(result);
    let result = sqlx::query(
        "update commands set execution_id=$2,execution_generation=2,delivery_state='pending' where id=$1",
    )
    .bind(model)
    .bind(execution)
    .execute(&f.pool)
    .await;
    assert_native_conflict(result);
    let goal_action: String =
        sqlx::query_scalar("select payload->>'action' from commands where id=$1")
            .bind(goal)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(goal_action, "pause");
}

#[tokio::test]
async fn exclusion_request_decision_cannot_resume_model_work_on_native_execution() {
    use canterlot_hub::requests::{self, DecisionResult, NewRequest, RequestKind, RequestState};
    use canterlot_proto::requests::{DecisionPayload, PermissionBehavior};

    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let (native_chat, native_execution) = target(&f, &binding).await;
    let (ordinary_chat, ordinary_execution) = target(&f, &binding).await;
    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, native_chat, native_execution, &binding).await;
    tx.commit().await.unwrap();

    for (chat, execution, native) in [
        (native_chat, native_execution, true),
        (ordinary_chat, ordinary_execution, false),
    ] {
        let mut tx = f.pool.begin().await.unwrap();
        let id = Uuid::now_v7();
        requests::create_request_in_tx(
            &mut tx,
            &NewRequest {
                id,
                conversation_id: chat,
                execution_id: execution,
                generation: 1,
                kind: RequestKind::Permission,
                native_request_id: id.to_string(),
                request_payload: serde_json::json!({}),
                expires_at: None,
            },
        )
        .await
        .unwrap();
        let decision = requests::save_decision_in_tx(
            &mut tx,
            chat,
            id,
            1,
            &DecisionPayload::Permission {
                behavior: PermissionBehavior::Allow,
                message: None,
            },
            &Uuid::now_v7().to_string(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        if native {
            assert_eq!(
                decision,
                DecisionResult::AlreadyClosed {
                    current_state: RequestState::Open,
                    reason: "native_execution".into(),
                }
            );
        } else {
            assert!(matches!(decision, DecisionResult::Committed { .. }));
        }
        let count: i64 = sqlx::query_scalar(
            "select count(*) from commands where execution_id=$1 and kind='deliver_decision'",
        )
        .bind(execution)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(count, i64::from(!native));
    }
}

#[tokio::test]
async fn authority_refuses_legacy_reservation_replay() {
    let (f, mut binding) = named_fixture(testkit::db().await).await;
    binding.pricing = pb::GoPricing::Free as i32;
    let (conversation, execution) = target(&f, &binding).await;
    let command = start_command(conversation, execution, &binding, "");
    let operation = Uuid::now_v7();
    let mut tx = f.pool.begin().await.unwrap();
    let saved = reserve(&f, &mut tx, conversation, operation, &command)
        .await
        .expect("live native reserve");
    let row: serde_json::Value = sqlx::query_scalar(
        "delete from go_native_reservations where command_id=$1
         returning to_jsonb(go_native_reservations)-'authority_actor'-'authority_origin'
                   -'authority_selection'-'authority_grant_id'-'authority_initiator'",
    )
    .bind(saved.command_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "insert into go_native_reservations
         select * from jsonb_populate_record(null::go_native_reservations,$1)",
    )
    .bind(row)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        reserve(&f, &mut tx, conversation, operation, &command)
            .await
            .is_none(),
        "a legacy receipt cannot establish explicit operation authority"
    );
}

fn operation_key<'a>(
    conversation: Uuid,
    command: &'a pb::Command,
) -> testkit::NativeOperationKey<'a> {
    testkit::NativeOperationKey {
        conversation,
        operation_id: Uuid::now_v7(),
        command,
    }
}

fn delegation(
    f: &Fixture,
    binding: &pb::GoNativeExecutionBinding,
    revision: i64,
) -> testkit::DelegationChange {
    testkit::DelegationChange {
        owner: f.scope().owner,
        approval_id: binding.approval_request_id.parse().unwrap(),
        expected_revision: revision,
    }
}

async fn grant_preview(f: &Fixture, profile: &str) -> approval::Preview {
    approval::preview(&f.pool, &f.hub.registry, f.scope(), profile)
        .await
        .unwrap()
        .expect("ready pair")
}

async fn set_grant(f: &Fixture, binding: &pb::GoNativeExecutionBinding, revision: i64) -> Uuid {
    let preview = grant_preview(f, &binding.profile_name).await;
    let mut tx = f.pool.begin().await.unwrap();
    let grant = testkit::grant_native_delegation_in_tx(
        &mut tx,
        &f.hub.registry,
        &preview,
        delegation(f, binding, revision),
    )
    .await
    .unwrap()
    .expect("grant applied");
    assert_eq!(grant.revision, revision + 1);
    tx.commit().await.unwrap();
    grant.grant_id.unwrap()
}

async fn reserve_as(
    f: &Fixture,
    tx: &mut Transaction<'_, Postgres>,
    key: testkit::NativeOperationKey<'_>,
    authority: testkit::OperationAuthority,
) -> Option<testkit::NativeReservation> {
    let registry = free_price_registry(f);
    let control = approval::ExecutionControl::capture(&registry, f.scope()).unwrap();
    testkit::reserve_native_in_tx(
        tx,
        &registry,
        control,
        key,
        authority,
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
}

async fn revalidate(
    f: &Fixture,
    tx: &mut Transaction<'_, Postgres>,
    key: testkit::NativeOperationKey<'_>,
) -> bool {
    let registry = free_price_registry(f);
    let control = approval::ExecutionControl::capture(&registry, f.scope()).unwrap();
    testkit::revalidate_native_authority_in_tx(
        tx,
        &registry,
        control,
        key,
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn authority_pins_direct_actor_and_approval_across_revocation() {
    use testkit::OperationAuthority::*;
    let (mut f, mut binding) = named_fixture(testkit::db().await).await;
    binding.pricing = pb::GoPricing::Free as i32;
    let (conversation, execution) = target(&f, &binding).await;
    let sender = Uuid::now_v7();
    let owner = f.scope().owner;
    let delegated = |grant_id| DirectDelegate {
        owner,
        sender,
        grant_id,
    };
    let msg = input(conversation, execution, &binding);
    let key = operation_key(conversation, &msg);
    let compact_cmd = compact(execution, &binding);
    let compact_key = operation_key(conversation, &compact_cmd);
    let mut tx = f.pool.begin().await.unwrap();
    start(&f, &mut tx, conversation, execution, &binding).await;
    assert!(
        reserve_as(&f, &mut tx, key, delegated(Uuid::now_v7()))
            .await
            .is_none()
    );
    tx.commit().await.unwrap();

    let preview = grant_preview(&f, MAIN.0).await;
    let other_pair = grant_preview(&f, PI.0).await;
    let mut tx = f.pool.begin().await.unwrap();
    let mut foreign = delegation(&f, &binding, 0);
    foreign.owner = Uuid::now_v7();
    assert!(
        testkit::grant_native_delegation_in_tx(&mut tx, &f.hub.registry, &preview, foreign)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        testkit::grant_native_delegation_in_tx(
            &mut tx,
            &f.hub.registry,
            &other_pair,
            delegation(&f, &binding, 0)
        )
        .await
        .unwrap()
        .is_none()
    );
    tx.rollback().await.unwrap();

    let grant_id = set_grant(&f, &binding, 0).await;
    let actor = delegated(grant_id);
    let mut tx = f.pool.begin().await.unwrap();
    let reserved = reserve_as(&f, &mut tx, key, actor).await.unwrap();
    assert_eq!(
        reserve_as(&f, &mut tx, key, actor).await.as_ref(),
        Some(&reserved)
    );
    assert!(
        reserve_as(&f, &mut tx, key, DirectOwner { owner })
            .await
            .is_none()
    );
    assert!(
        reserve_as(
            &f,
            &mut tx,
            key,
            DirectDelegate {
                owner,
                sender: Uuid::now_v7(),
                grant_id
            }
        )
        .await
        .is_none()
    );
    assert!(reserve_as(&f, &mut tx, compact_key, actor).await.is_none());
    let owner_compact = reserve_as(&f, &mut tx, compact_key, DirectOwner { owner })
        .await
        .expect("owner may reserve compact");
    assert!(revalidate(&f, &mut tx, key).await);
    assert!(!revalidate(&f, &mut tx, operation_key(conversation, &msg)).await);
    quota_turns::mark_turn_uncertain_in_tx(&mut tx, owner, reserved.command_id, f.now().await)
        .await
        .unwrap();
    assert!(revalidate(&f, &mut tx, key).await);
    tx.commit().await.unwrap();

    // У отзыва есть только сохранённая квитанция, реестр ему не нужен.
    let mut tx = f.pool.begin().await.unwrap();
    assert_eq!(
        testkit::revoke_native_delegation_in_tx(&mut tx, delegation(&f, &binding, 1))
            .await
            .unwrap(),
        Some(testkit::DelegationState {
            revision: 2,
            grant_id: None
        }),
    );
    assert_eq!(
        testkit::read_native_delegation_in_tx(
            &mut tx,
            owner,
            delegation(&f, &binding, 0).approval_id
        )
        .await
        .unwrap(),
        Some(testkit::DelegationState {
            revision: 2,
            grant_id: None
        }),
    );
    assert!(!revalidate(&f, &mut tx, key).await);
    assert!(revalidate(&f, &mut tx, compact_key).await);
    let assignment = quota_turns::turn_assignment_in_tx(&mut tx, owner, reserved.command_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(assignment.state, quota_turns::TurnState::Uncertain);
    assert!(
        testkit::grant_native_delegation_in_tx(
            &mut tx,
            &f.hub.registry,
            &preview,
            delegation(&f, &binding, 0)
        )
        .await
        .unwrap()
        .is_none()
    );
    tx.commit().await.unwrap();

    let replacement = set_grant(&f, &binding, 2).await;
    assert_ne!(replacement, grant_id);
    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        testkit::revoke_native_delegation_in_tx(&mut tx, delegation(&f, &binding, 1))
            .await
            .unwrap()
            .is_none()
    );
    assert!(!revalidate(&f, &mut tx, key).await);
    assert!(
        reserve_as(&f, &mut tx, key, delegated(replacement))
            .await
            .is_none()
    );
    let fresh = input(conversation, execution, &binding);
    let fresh_key = operation_key(conversation, &fresh);
    assert!(
        reserve_as(&f, &mut tx, fresh_key, delegated(replacement))
            .await
            .is_none(),
        "outstanding owner compact must block fresh input even with a new grant"
    );
    cancel_unsent_compact(&f, &mut tx, &owner_compact).await;
    assert!(reserve_as(&f, &mut tx, fresh_key, actor).await.is_none());
    assert!(
        reserve_as(&f, &mut tx, fresh_key, delegated(replacement))
            .await
            .is_some()
    );
    tx.commit().await.unwrap();

    let mut changed = catalog();
    changed.entries[0].native_revision = Uuid::now_v7().to_string();
    f.report("changed", declarations(), changed).await;
    f.report("restored", declarations(), catalog()).await;
    let receipt = f.approve(MAIN.0).await;
    let mut restored = active_binding(&f, &receipt).await;
    restored.pricing = pb::GoPricing::Free as i32;
    assert_ne!(binding.pair_generation, restored.pair_generation);
    let (conversation, execution) = target(&f, &restored).await;
    let native_start = start_command(conversation, execution, &restored, "");
    let start_key = operation_key(conversation, &native_start);
    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        reserve_as(&f, &mut tx, start_key, delegated(replacement))
            .await
            .is_none()
    );
    assert!(
        reserve_as(&f, &mut tx, start_key, DirectOwner { owner })
            .await
            .is_some()
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn authority_serializes_reservation_and_issuance_with_revoke() {
    use testkit::OperationAuthority::DirectDelegate;
    let (f, mut binding) = named_fixture(testkit::db().await).await;
    binding.pricing = pb::GoPricing::Free as i32;
    let (conversation, execution) = target(&f, &binding).await;
    let actor = DirectDelegate {
        owner: f.scope().owner,
        sender: Uuid::now_v7(),
        grant_id: set_grant(&f, &binding, 0).await,
    };
    let msg = start_command(conversation, execution, &binding, "");
    let key = operation_key(conversation, &msg);
    let mut tx = f.pool.begin().await.unwrap();
    let pid = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert!(reserve_as(&f, &mut tx, key, actor).await.is_some());
    assert!(revalidate(&f, &mut tx, key).await);
    let revoke = async {
        let mut tx = f.pool.begin().await.unwrap();
        assert!(
            testkit::revoke_native_delegation_in_tx(&mut tx, delegation(&f, &binding, 1))
                .await
                .unwrap()
                .is_some()
        );
        tx.commit().await.unwrap();
    };
    let release = async {
        wait_blocking_query(&f.pool, pid, "select pg_advisory_xact_lock%").await;
        tx.commit().await.unwrap();
    };
    tokio::join!(revoke, release);
    let mut tx = f.pool.begin().await.unwrap();
    assert!(!revalidate(&f, &mut tx, key).await);
    tx.rollback().await.unwrap();

    let replacement = set_grant(&f, &binding, 2).await;
    let current = DirectDelegate {
        owner: f.scope().owner,
        sender: Uuid::now_v7(),
        grant_id: replacement,
    };
    let saved = input(conversation, execution, &binding);
    let issued_key = operation_key(conversation, &saved);
    let msg = input(conversation, execution, &binding);
    let key = operation_key(conversation, &msg);
    let mut tx = f.pool.begin().await.unwrap();
    assert!(reserve_as(&f, &mut tx, issued_key, current).await.is_some());
    assert!(revalidate(&f, &mut tx, issued_key).await);
    tx.commit().await.unwrap();

    let mut tx = f.pool.begin().await.unwrap();
    let pid = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert!(
        testkit::revoke_native_delegation_in_tx(&mut tx, delegation(&f, &binding, 3))
            .await
            .unwrap()
            .is_some()
    );
    let reserve = async {
        let mut tx = f.pool.begin().await.unwrap();
        assert!(!revalidate(&f, &mut tx, issued_key).await);
        assert!(reserve_as(&f, &mut tx, key, current).await.is_none());
        tx.commit().await.unwrap();
    };
    let release = async {
        wait_blocking_query(&f.pool, pid, "select pg_advisory_xact_lock%").await;
        tx.commit().await.unwrap();
    };
    tokio::join!(reserve, release);
}

#[path = "reservation/paid_authority.rs"]
mod paid_authority;
