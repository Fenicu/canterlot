//! Исход именованной команды Go через настоящий управляющий поток: безопасный
//! конфликт до хаба, корреляция с машиной, соединением, поколением восстановления
//! и попыткой, устойчивость к повторам и устаревшим/чужим сообщениям.

use std::time::Duration;

use crate::support::task3::{Client, connect_with, installed_wire_seed};
use canterlot_hub::{config::HubTimers, testkit};
use canterlot_proto::worker::v1::{
    ControlUp, Heartbeat, NamedGoCommandOutcome, NamedGoCommandOutcomeKind, control_up,
};
use sqlx::PgPool;
use tokio::time::timeout;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const WAIT: Duration = Duration::from_secs(10);
const ACCOUNT: &str = "go-primary";
const PROFILE: &str = "00000000-0000-0000-0000-000000000005";
const REVISION: &str = "00000000-0000-0000-0000-000000000006";

async fn barrier(client: &mut Client) -> TestResult {
    let seq = Uuid::now_v7().as_u128() as u64;
    client
        .tx
        .send(ControlUp {
            msg: Some(control_up::Msg::Heartbeat(Heartbeat {
                seq,
                machine_time_ms: 0,
            })),
        })
        .await?;
    timeout(WAIT, async {
        loop {
            let Some(message) = client.stream.message().await?.map(|m| m.msg) else {
                continue;
            };
            if matches!(
                message,
                Some(canterlot_proto::worker::v1::control_down::Msg::HeartbeatAck(ack))
                    if ack.seq == seq
            ) {
                return Ok::<_, tonic::Status>(());
            }
        }
    })
    .await??;
    Ok(())
}

struct NamedState {
    execution: Uuid,
    next_named_seq: u64,
}

async fn prepare_named_state(
    pool: &PgPool,
    seed: &testkit::Seed,
) -> Result<NamedState, sqlx::Error> {
    sqlx::query("update conversations set harness='pi', model='opencode-go/deepseek-v4.1-flash' where id=$1")
        .bind(seed.conversation_id)
        .execute(pool)
        .await?;
    sqlx::query(
        "insert into go_chat_bindings
           (conversation_id, owner_id, machine_id, harness, account, profile_id,
            current_binding_revision, last_account_revision, last_catalog_generation)
         values ($1,$2,$3,'pi',$4,$5::uuid,$6::uuid,1,1)",
    )
    .bind(seed.conversation_id)
    .bind(seed.owner_id)
    .bind(seed.machine_id)
    .bind(ACCOUNT)
    .bind(PROFILE)
    .bind(REVISION)
    .execute(pool)
    .await?;
    let execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions (id, conversation_id, generation, state)
         values ($1,$2,1,'running')",
    )
    .bind(execution)
    .bind(seed.conversation_id)
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into go_execution_bindings
           (execution_id, conversation_id, execution_generation, machine_id, harness,
            account, profile_id, binding_revision, account_revision, catalog_generation,
            model, pricing)
         values ($1,$2,1,$3,'pi',$4,$5::uuid,$6::uuid,1,1,
                 'opencode-go/deepseek-v4.1-flash','paid')",
    )
    .bind(execution)
    .bind(seed.conversation_id)
    .bind(seed.machine_id)
    .bind(ACCOUNT)
    .bind(PROFILE)
    .bind(REVISION)
    .execute(pool)
    .await?;
    sqlx::query(
        "update queue_state set hold_reasons='[]'::jsonb, pause_reasons='[]'::jsonb,
                run_slot='free', run_slot_input_id=null, run_slot_attempt=null
          where conversation_id=$1",
    )
    .bind(seed.conversation_id)
    .execute(pool)
    .await?;
    Ok(NamedState {
        execution,
        next_named_seq: 1,
    })
}

async fn insert_pending_named_input(
    pool: &PgPool,
    seed: &testkit::Seed,
    state: &mut NamedState,
    attempt: i32,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::now_v7();
    let input_id = Uuid::now_v7();
    sqlx::query(
        "insert into commands
           (id, machine_id, conversation_id, execution_id, execution_generation, kind,
            delivery_state, dispatch_attempt, payload, created_at)
         values ($1,$2,$3,$4,1,'go_input','pending',$5,'{}'::jsonb,clock_timestamp())",
    )
    .bind(id)
    .bind(seed.machine_id)
    .bind(seed.conversation_id)
    .bind(state.execution)
    .bind(attempt)
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into go_command_bindings
           (command_id, conversation_id, execution_id, execution_generation, machine_id,
            harness, account, profile_id, binding_revision, account_revision,
            catalog_generation, model, pricing, kind)
         values ($1,$2,$3,1,$4,'pi',$5,$6::uuid,$7::uuid,1,1,
                 'opencode-go/deepseek-v4.1-flash','paid','go_input')",
    )
    .bind(id)
    .bind(seed.conversation_id)
    .bind(state.execution)
    .bind(seed.machine_id)
    .bind(ACCOUNT)
    .bind(PROFILE)
    .bind(REVISION)
    .execute(pool)
    .await?;
    let seq = state.next_named_seq;
    state.next_named_seq += 1;
    sqlx::query(
        "insert into inputs
           (id, conversation_id, owner_id, input_seq, idempotency_key, content, state,
            command_id, received_at)
         values ($1,$2,$3,$4,$5,'[]'::jsonb,'dispatched',$6,clock_timestamp())",
    )
    .bind(input_id)
    .bind(seed.conversation_id)
    .bind(seed.owner_id)
    .bind(seq as i64)
    .bind(format!("named-outcome-{id}"))
    .bind(id)
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into quota_turn_assignments
           (turn_id, owner_id, conversation_id, harness, subscription, account, billing,
            state, updated_at)
         values ($1,$2,$3,'pi','opencode',$4,'paid','assigned',now())",
    )
    .bind(id)
    .bind(seed.owner_id)
    .bind(seed.conversation_id)
    .bind(ACCOUNT)
    .execute(pool)
    .await?;
    sqlx::query(
        "update queue_state
            set run_slot='dispatching', run_slot_input_id=$2, run_slot_attempt=$3
          where conversation_id=$1",
    )
    .bind(seed.conversation_id)
    .bind(input_id)
    .bind(attempt)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn insert_command(
    pool: &PgPool,
    machine: Uuid,
    conversation: Uuid,
    kind: &str,
    delivery: &str,
    attempt: i32,
    outcome: (Option<&str>, Option<serde_json::Value>),
) -> Result<Uuid, sqlx::Error> {
    let (last_status, result) = outcome;
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into commands
           (id, machine_id, conversation_id, kind, delivery_state, dispatch_attempt,
            payload, last_status, last_status_rank, result, created_at)
         values ($1,$2,$3,$4,$5,$6,'{}'::jsonb,$7,
                 case when $7 is null then 0 else 3 end,
                 $8, clock_timestamp())",
    )
    .bind(id)
    .bind(machine)
    .bind(conversation)
    .bind(kind)
    .bind(delivery)
    .bind(attempt)
    .bind(last_status)
    .bind(result)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn insert_input_for_accepted(
    pool: &PgPool,
    seed: &testkit::Seed,
    state: &mut NamedState,
    command: Uuid,
) -> Result<Uuid, sqlx::Error> {
    let input_id = Uuid::now_v7();
    let seq = state.next_named_seq;
    state.next_named_seq += 1;
    sqlx::query(
        "insert into inputs
           (id, conversation_id, owner_id, input_seq, idempotency_key, content, state,
            command_id, received_at)
         values ($1,$2,$3,$4,$5,'[]'::jsonb,'accepted',$6,clock_timestamp())",
    )
    .bind(input_id)
    .bind(seed.conversation_id)
    .bind(seed.owner_id)
    .bind(seq as i64)
    .bind(format!("named-outcome-{command}"))
    .bind(command)
    .execute(pool)
    .await?;
    Ok(input_id)
}

async fn command_state(
    pool: &PgPool,
    id: Uuid,
) -> Result<(String, String, Option<String>, i32, serde_json::Value), sqlx::Error> {
    let row: (
        String,
        String,
        Option<String>,
        i32,
        Option<serde_json::Value>,
    ) = sqlx::query_as(
        "select delivery_state, kind, last_status, last_status_rank, result
           from commands where id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    Ok((
        row.0,
        row.1,
        row.2,
        row.3,
        row.4.unwrap_or(serde_json::Value::Null),
    ))
}

fn outcome(
    client: &Client,
    restore: Uuid,
    command_id: impl Into<String>,
    attempt: u32,
    kind: NamedGoCommandOutcomeKind,
) -> NamedGoCommandOutcome {
    NamedGoCommandOutcome {
        command_id: command_id.into(),
        dispatch_attempt: attempt,
        restore_generation: restore.to_string(),
        connection_id: client.connection.to_string(),
        kind: kind as i32,
        reason: String::new(),
    }
}

async fn send_outcome(client: &Client, outcome: NamedGoCommandOutcome) -> TestResult {
    client
        .tx
        .send(ControlUp {
            msg: Some(control_up::Msg::NamedGoCommandOutcome(outcome)),
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn collision_outcome_records_safe_conflict_and_ignores_stale_foreign_and_malformed()
-> TestResult {
    let pool = testkit::db().await;
    let hub = testkit::spawn_test_hub(
        pool.clone(),
        HubTimers {
            handshake: Duration::from_secs(5),
            dispatch_sweep: Duration::from_secs(60),
            ..HubTimers::default()
        },
    )
    .await;
    let seed = installed_wire_seed(&pool, &hub).await;
    let mut named = prepare_named_state(&pool, &seed).await?;
    let restore = hub.installation.restore_generation;
    let journal = Uuid::now_v7();
    let mut client = connect_with(
        &hub,
        &seed,
        journal,
        &["pilot_v1", "go_execution_v1"],
        chrono::Utc::now().timestamp_millis() as u64,
    )
    .await;

    let pending = insert_pending_named_input(&pool, &seed, &mut named, 1).await?;
    let pending_input: Uuid = sqlx::query_scalar("select id from inputs where command_id=$1")
        .bind(pending)
        .fetch_one(&pool)
        .await?;
    let events_before: i64 =
        sqlx::query_scalar("select count(*) from events where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;

    send_outcome(
        &client,
        outcome(
            &client,
            restore,
            pending.to_string(),
            1,
            NamedGoCommandOutcomeKind::Collision,
        ),
    )
    .await?;
    timeout(WAIT, async {
        loop {
            let state = command_state(&pool, pending).await.unwrap();
            if state.0 == "completed" {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let state = command_state(&pool, pending).await?;
    assert_eq!(state.0, "completed");
    assert_eq!(state.1, "go_input");
    assert_eq!(state.2.as_deref(), Some("collision"));
    assert_eq!(state.3, 3);
    assert_eq!(state.4, serde_json::json!({"status": "collision"}));
    // Конфликт не доказывает отсутствие передачи: ввод, слот, очередь и ход
    // переходят в явную восстановимую неопределённость, а не в отказ.
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(pending_input)
        .fetch_one(&pool)
        .await?;
    assert_eq!(input_state, "acceptance_unconfirmed");
    let queue: (String, Option<Uuid>, serde_json::Value) = sqlx::query_as(
        "select run_slot, run_slot_input_id, pause_reasons from queue_state where conversation_id=$1",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(queue.0, "free");
    assert!(queue.1.is_none());
    assert!(queue.2.to_string().contains("unconfirmed_delivery"));
    let assignment: (String, Option<i64>) =
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(pending)
            .fetch_one(&pool)
            .await?;
    assert_eq!(assignment, ("uncertain".into(), None));
    let events_after: i64 =
        sqlx::query_scalar("select count(*) from events where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(
        events_after > events_before,
        "uncertainty is visible in the journal"
    );

    // Повтор того же исхода ничего не меняет.
    let before = state.clone();
    send_outcome(
        &client,
        outcome(
            &client,
            restore,
            pending.to_string(),
            1,
            NamedGoCommandOutcomeKind::Collision,
        ),
    )
    .await?;
    barrier(&mut client).await?;
    assert_eq!(command_state(&pool, pending).await?, before);

    // Вторая ожидающая команда остаётся нетронутой чужими и некорректными исходами.
    let second = insert_pending_named_input(&pool, &seed, &mut named, 2).await?;
    let baseline = command_state(&pool, second).await?;
    let mut cases = vec![
        NamedGoCommandOutcome {
            dispatch_attempt: 1,
            ..outcome(
                &client,
                restore,
                second.to_string(),
                1,
                NamedGoCommandOutcomeKind::Collision,
            )
        },
        NamedGoCommandOutcome {
            restore_generation: Uuid::now_v7().to_string(),
            ..outcome(
                &client,
                restore,
                second.to_string(),
                2,
                NamedGoCommandOutcomeKind::Collision,
            )
        },
        NamedGoCommandOutcome {
            connection_id: Uuid::now_v7().to_string(),
            ..outcome(
                &client,
                restore,
                second.to_string(),
                2,
                NamedGoCommandOutcomeKind::Collision,
            )
        },
        outcome(
            &client,
            restore,
            Uuid::now_v7().to_string(),
            2,
            NamedGoCommandOutcomeKind::Collision,
        ),
        outcome(
            &client,
            restore,
            second.to_string(),
            2,
            NamedGoCommandOutcomeKind::Duplicate,
        ),
        NamedGoCommandOutcome {
            kind: NamedGoCommandOutcomeKind::Unspecified as i32,
            ..outcome(
                &client,
                restore,
                second.to_string(),
                2,
                NamedGoCommandOutcomeKind::Collision,
            )
        },
        NamedGoCommandOutcome {
            command_id: "not-a-uuid".into(),
            ..outcome(
                &client,
                restore,
                second.to_string(),
                2,
                NamedGoCommandOutcomeKind::Collision,
            )
        },
        NamedGoCommandOutcome {
            kind: NamedGoCommandOutcomeKind::Rejected as i32,
            reason: "not_in_closed_list".into(),
            ..outcome(
                &client,
                restore,
                second.to_string(),
                2,
                NamedGoCommandOutcomeKind::Collision,
            )
        },
    ];
    // Исход для команды другой машины не принимается даже на её потоке.
    let other_machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'other-go-box')")
        .bind(other_machine)
        .bind(seed.owner_id)
        .execute(&pool)
        .await?;
    let foreign = insert_command(
        &pool,
        other_machine,
        seed.conversation_id,
        "go_input",
        "pending",
        1,
        (None, None),
    )
    .await?;
    cases.push(outcome(
        &client,
        restore,
        foreign.to_string(),
        1,
        NamedGoCommandOutcomeKind::Collision,
    ));
    for bad in cases {
        send_outcome(&client, bad).await?;
        barrier(&mut client).await?;
        assert_eq!(command_state(&pool, second).await?, baseline);
        assert_eq!(
            command_state(&pool, foreign).await?,
            (
                "pending".into(),
                "go_input".into(),
                None,
                0,
                serde_json::Value::Null
            )
        );
    }
    // Верный исход того же соединения всё ещё применяется.
    send_outcome(
        &client,
        outcome(
            &client,
            restore,
            second.to_string(),
            2,
            NamedGoCommandOutcomeKind::Collision,
        ),
    )
    .await?;
    barrier(&mut client).await?;
    let state = command_state(&pool, second).await?;
    assert_eq!(state.0, "completed");
    assert_eq!(state.2.as_deref(), Some("collision"));
    // Позднее достоверное подтверждение исходной команды снимает неопределённость.
    let second_input: Uuid = sqlx::query_scalar("select id from inputs where command_id=$1")
        .bind(second)
        .fetch_one(&pool)
        .await?;
    canterlot_hub::delivery::receipts::apply_input_receipt(
        &pool,
        second,
        2,
        canterlot_hub::delivery::receipts::InputReceipt::Accepted,
        Uuid::now_v7(),
    )
    .await?;
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(second_input)
        .fetch_one(&pool)
        .await?;
    assert_eq!(input_state, "accepted");
    assert_eq!(
        command_state(&pool, second).await?,
        (
            "completed".into(),
            "go_input".into(),
            Some("accepted".into()),
            3,
            serde_json::Value::Null
        )
    );

    // Исход не переписывает уже принятую квитанцию другой команды.
    let accepted = insert_command(
        &pool,
        seed.machine_id,
        seed.conversation_id,
        "go_input",
        "completed",
        1,
        (
            Some("accepted"),
            Some(serde_json::json!({"status": "accepted"})),
        ),
    )
    .await?;
    let _ = insert_input_for_accepted(&pool, &seed, &mut named, accepted).await?;
    let accepted_before = command_state(&pool, accepted).await?;
    send_outcome(
        &client,
        outcome(
            &client,
            restore,
            accepted.to_string(),
            1,
            NamedGoCommandOutcomeKind::Collision,
        ),
    )
    .await?;
    barrier(&mut client).await?;
    assert_eq!(command_state(&pool, accepted).await?, accepted_before);

    // После переподключения старый connection_id не принимается, новый — принимается.
    let third = insert_pending_named_input(&pool, &seed, &mut named, 1).await?;
    let old_connection = client.connection;
    drop(client);
    timeout(WAIT, async {
        loop {
            if hub.registry.connection_id(seed.machine_id).is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let mut client = connect_with(
        &hub,
        &seed,
        journal,
        &["pilot_v1", "go_execution_v1"],
        chrono::Utc::now().timestamp_millis() as u64,
    )
    .await;
    let stale = NamedGoCommandOutcome {
        connection_id: old_connection.to_string(),
        ..outcome(
            &client,
            restore,
            third.to_string(),
            1,
            NamedGoCommandOutcomeKind::Collision,
        )
    };
    send_outcome(&client, stale).await?;
    barrier(&mut client).await?;
    assert_eq!(command_state(&pool, third).await?.0, "pending");
    send_outcome(
        &client,
        outcome(
            &client,
            restore,
            third.to_string(),
            1,
            NamedGoCommandOutcomeKind::Collision,
        ),
    )
    .await?;
    barrier(&mut client).await?;
    assert_eq!(command_state(&pool, third).await?.0, "completed");
    drop(client);

    // Без согласованной возможности исход закрывает поток и не меняет команду.
    timeout(WAIT, async {
        loop {
            if hub.registry.connection_id(seed.machine_id).is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let mut unnegotiated = connect_with(
        &hub,
        &seed,
        journal,
        &["pilot_v1"],
        chrono::Utc::now().timestamp_millis() as u64,
    )
    .await;
    let fourth = insert_pending_named_input(&pool, &seed, &mut named, 1).await?;
    send_outcome(
        &unnegotiated,
        outcome(
            &unnegotiated,
            restore,
            fourth.to_string(),
            1,
            NamedGoCommandOutcomeKind::Collision,
        ),
    )
    .await?;
    let error = timeout(WAIT, unnegotiated.stream.message())
        .await?
        .expect_err("unnegotiated outcome must close the stream");
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(command_state(&pool, fourth).await?.0, "pending");

    hub.shutdown.send(()).unwrap();
    hub.join.await??;
    Ok(())
}
