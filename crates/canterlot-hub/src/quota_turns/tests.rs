use super::*;

use canterlot_proto::worker::v1::{
    GoUsagePollResult, GoUsagePollSuccess, GoUsagePollWindow, GoUsageWindowStatus, JournalOpened,
    JournalRecord, JournalRecords, LimitReached, LimitWindow, RecordBody, RunEnd, RunFinished,
    record_body::Body,
};
use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;

use crate::go_usage::{
    self, AuthenticatedConnection, PollReplyTrust, PollSource, PollStart, PollStartRequest,
    RecordedPollReply,
};
use crate::ingest::{Ingest, IngestOutcome, JournalKind};
use crate::quota_lifecycle::{self, GO_SUBSCRIPTION};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const PROFILE: Uuid = Uuid::from_u128(0x4220_0000_0000_7000_8000_0000_0000_0001);
const REVISION: Uuid = Uuid::from_u128(0x4220_0000_0000_7000_8000_0000_0000_0002);
const CONNECTION: Uuid = Uuid::from_u128(0x4220_0000_0000_7000_8000_0000_0000_0003);
const RESTORE: Uuid = Uuid::from_u128(0x4220_0000_0000_7000_8000_0000_0000_0004);

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-17T12:00:00Z")
        .expect("fixed UTC start")
        .with_timezone(&Utc)
        + Duration::seconds(seconds)
}

fn source(machine: Uuid) -> PollSource {
    PollSource {
        machine_id: machine,
        profile_id: PROFILE,
        binding_revision: REVISION,
    }
}

fn connection(machine: Uuid) -> AuthenticatedConnection {
    AuthenticatedConnection {
        machine_id: machine,
        connection_id: CONNECTION,
    }
}

fn wire_window(percent: u32, reset: DateTime<Utc>) -> GoUsagePollWindow {
    GoUsagePollWindow {
        status: GoUsageWindowStatus::Ok as i32,
        percent: Some(percent),
        resets_at_seconds: u64::try_from(reset.timestamp()).expect("positive reset second"),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    }
}

fn success_reply(
    started: &go_usage::StartedPoll,
    fetched_at: DateTime<Utc>,
    percent: u32,
) -> GoUsagePollResult {
    let pin = &started.request;
    GoUsagePollResult {
        account: pin.account.clone(),
        profile_id: pin.profile_id.to_string(),
        binding_revision: pin.binding_revision.to_string(),
        attempt: pin.attempt,
        restore_generation: pin.restore_generation.to_string(),
        connection_id: pin.connection_id.to_string(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(fetched_at.timestamp_millis()).expect("positive ms"),
            rolling: Some(wire_window(percent, fetched_at + Duration::hours(4))),
            weekly: Some(wire_window(percent, fetched_at + Duration::days(6))),
            monthly: Some(wire_window(percent, fetched_at + Duration::days(20))),
        }),
        failure: None,
    }
}

async fn mark_named(
    pool: &PgPool,
    owner: Uuid,
    polling_machine: Option<Uuid>,
    account: &str,
) -> TestResult {
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, converted_at, confirmation_id, polling_machine_id, updated_at)
         values($1,'opencode',$2,'named',$3,$4,$5,$3)",
    )
    .bind(owner)
    .bind(account)
    .bind(at(0))
    .bind(Uuid::now_v7())
    .bind(polling_machine)
    .execute(pool)
    .await?;
    Ok(())
}

async fn set_source_request(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
) -> TestResult {
    let mut tx = crate::db::begin(pool).await?;
    go_usage::set_poll_source_in_tx(&mut tx, owner, account, source(machine), at(0)).await?;
    go_usage::request_poll_in_tx(&mut tx, owner, account, at(0)).await?;
    tx.commit().await?;
    Ok(())
}

async fn seed_command(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    harness: &str,
    account: &str,
) -> (Uuid, Uuid) {
    let conversation = Uuid::now_v7();
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,model,workdir,title)
         values($1,$2,$3,$4,'opencode-go/deepseek-v4.1-flash','/tmp/w','turn')",
    )
    .bind(conversation)
    .bind(owner)
    .bind(machine)
    .bind(harness)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state)
         values($1,$2,$3,'deliver_input','{}'::jsonb,'pending')",
    )
    .bind(command)
    .bind(machine)
    .bind(conversation)
    .execute(pool)
    .await
    .unwrap();
    let mut tx = crate::db::begin(pool).await.unwrap();
    register_turn_assignment_in_tx(
        &mut tx,
        &TurnRegistration {
            turn_id: command,
            owner_id: owner,
            conversation_id: conversation,
            harness: harness.to_owned(),
            pair: QuotaPair::new(GO_SUBSCRIPTION, account).unwrap(),
            billing: TurnBilling::Paid,
        },
        at(0),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    (conversation, command)
}

async fn backend_pid(tx: &mut sqlx::Transaction<'static, sqlx::Postgres>) -> i32 {
    sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut **tx)
        .await
        .unwrap_or_else(|_| panic!("backend pid"))
}

async fn wait_until_blocked(pool: &PgPool, holder: i32, count: i64) -> Result<(), String> {
    for _ in 0..200_000 {
        let waiting: i64 = sqlx::query_scalar(
            "with recursive chain(pid) as (
               select pid from pg_stat_activity
                where datname=current_database() and $1=any(pg_blocking_pids(pid))
               union
               select a.pid from pg_stat_activity a
                 join chain c on c.pid=any(pg_blocking_pids(a.pid))
             ) select count(*) from chain",
        )
        .bind(holder)
        .fetch_one(pool)
        .await
        .map_err(|error| error.to_string())?;
        if waiting >= count {
            return Ok(());
        }
        tokio::task::yield_now().await;
    }
    Err(format!("{count} waiting backends never appeared"))
}

async fn state_row_locked_nowait(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
) -> Result<bool, String> {
    let mut conn = pool.acquire().await.map_err(|error| error.to_string())?;
    match sqlx::query(
        "select owner_id from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account=$2 for update nowait",
    )
    .bind(owner)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await
    {
        Ok(_) => Ok(false),
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("55P03") => Ok(true),
        Err(error) => Err(error.to_string()),
    }
}

#[tokio::test]
async fn completion_and_poll_serialize_in_both_orders_without_losing_turns() -> TestResult {
    let pool = crate::testkit::db().await;
    let owner = Uuid::now_v7();
    let machine = Uuid::now_v7();
    sqlx::query("insert into owners(id) values($1)")
        .bind(owner)
        .execute(&pool)
        .await?;
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'m')")
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await?;

    // Порядок 1: опрос уже начат и держит пару и состояние, завершение ждёт; ход
    // остаётся в ожидающих отражения до следующего снимка.
    mark_named(&pool, owner, Some(machine), "a").await?;
    set_source_request(&pool, owner, machine, "a").await?;
    let (_conv, turn) = seed_command(&pool, owner, machine, "opencode", "a").await;
    let mut poll_tx = crate::db::begin(&pool).await?;
    let first = match go_usage::start_poll_in_tx(
        &mut poll_tx,
        &PollStartRequest {
            owner_id: owner,
            account: "a".into(),
            connection: connection(machine),
            restore_generation: RESTORE,
            reply_deadline: at(300),
        },
        at(0),
    )
    .await?
    {
        PollStart::Started(started) => started,
        other => panic!("expected started try, got {other:?}"),
    };
    let poll_pid = backend_pid(&mut poll_tx).await;
    let completion_pool = pool.clone();
    let completion_task = tokio::spawn(async move {
        let mut tx = crate::db::begin(&completion_pool)
            .await
            .map_err(|error| error.to_string())?;
        let outcome = match complete_turn_with_source_in_tx(&mut tx, owner, turn, at(5), true).await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                let _ = tx.rollback().await;
                return Err(format!("{error}"));
            }
        };
        if let Err(error) = tx.commit().await {
            return Err(error.to_string());
        }
        Ok::<_, String>(outcome)
    });
    if let Err(error) = wait_until_blocked(&pool, poll_pid, 1).await {
        let _ = poll_tx.rollback().await;
        let _ = completion_task.await;
        return Err(error.into());
    }
    if !state_row_locked_nowait(&pool, owner, "a").await? {
        let _ = poll_tx.rollback().await;
        let _ = completion_task.await;
        return Err("poll state was not held against NOWAIT".into());
    }
    poll_tx.commit().await?;
    let completion = completion_task
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("completion task: {error}"))?;
    assert!(completion.advanced_completion());
    let state = {
        let mut conn = pool.acquire().await?;
        go_usage::load_poll_state_in_tx(&mut conn, owner, "a")
            .await?
            .expect("state")
    };
    assert_eq!(state.completion_seq, 1);
    assert_eq!(state.covered_completion_seq, 0);
    assert_eq!(
        state
            .outstanding
            .as_ref()
            .map(|attempt| attempt.completion_boundary),
        Some(0)
    );
    assert!(state.pending_refresh);

    let reply = success_reply(&first, at(2), 30);
    {
        let mut tx = crate::db::begin(&pool).await?;
        let recorded = go_usage::record_reply_in_tx(
            &mut tx,
            PollReplyTrust {
                owner_id: owner,
                connection: connection(machine),
                restore_generation: RESTORE,
                hub_received_at: at(6),
                next_due_at: at(5),
            },
            &reply,
        )
        .await?;
        assert!(matches!(recorded, RecordedPollReply::Published { .. }));
        tx.commit().await?;
    }
    {
        let mut conn = pool.acquire().await?;
        let after = go_usage::load_poll_state_in_tx(&mut conn, owner, "a")
            .await?
            .expect("state");
        assert_eq!(after.completion_seq, 1);
        assert_eq!(after.covered_completion_seq, 0);
        let workload =
            turn_workload_in_tx(&mut conn, owner, &QuotaPair::new(GO_SUBSCRIPTION, "a")?).await?;
        assert_eq!(workload.awaiting_reflection_paid, 1);
    }
    // Следующий опрос фиксирует уже новую границу и завершает ожидание отражения.
    let second_tx = crate::db::begin(&pool).await?;
    let mut second_tx = second_tx;
    let second = match go_usage::start_poll_in_tx(
        &mut second_tx,
        &PollStartRequest {
            owner_id: owner,
            account: "a".into(),
            connection: connection(machine),
            restore_generation: RESTORE,
            reply_deadline: at(310),
        },
        at(10),
    )
    .await?
    {
        PollStart::Started(started) => started,
        other => panic!("expected second poll, got {other:?}"),
    };
    second_tx.commit().await?;
    assert_eq!(second.completion_boundary, 1);
    let reply2 = success_reply(&second, at(12), 32);
    {
        let mut tx = crate::db::begin(&pool).await?;
        let recorded = go_usage::record_reply_in_tx(
            &mut tx,
            PollReplyTrust {
                owner_id: owner,
                connection: connection(machine),
                restore_generation: RESTORE,
                hub_received_at: at(16),
                next_due_at: at(300),
            },
            &reply2,
        )
        .await?;
        assert!(matches!(recorded, RecordedPollReply::Published { .. }));
        tx.commit().await?;
    }
    {
        let mut conn = pool.acquire().await?;
        let workload =
            turn_workload_in_tx(&mut conn, owner, &QuotaPair::new(GO_SUBSCRIPTION, "a")?).await?;
        assert_eq!(workload.awaiting_reflection_paid, 0);
        let state = go_usage::load_poll_state_in_tx(&mut conn, owner, "a")
            .await?
            .expect("state");
        assert_eq!(state.covered_completion_seq, 1);
    }

    // Порядок 2: завершение первым держит пару и состояние, старт опроса ждёт и
    // получает границу уже с учтённым завершением.
    mark_named(&pool, owner, Some(machine), "b").await?;
    set_source_request(&pool, owner, machine, "b").await?;
    let (_conv_b, turn_b) = seed_command(&pool, owner, machine, "opencode", "b").await;
    let mut completion_tx = crate::db::begin(&pool).await?;
    let completion =
        complete_turn_with_source_in_tx(&mut completion_tx, owner, turn_b, at(2), true).await?;
    assert!(completion.advanced_completion());
    let completion_pid = backend_pid(&mut completion_tx).await;
    let poll_pool = pool.clone();
    let poll_task = tokio::spawn(async move {
        let mut tx = crate::db::begin(&poll_pool)
            .await
            .map_err(|error| error.to_string())?;
        let outcome = match go_usage::start_poll_in_tx(
            &mut tx,
            &PollStartRequest {
                owner_id: owner,
                account: "b".into(),
                connection: connection(machine),
                restore_generation: RESTORE,
                reply_deadline: at(303),
            },
            at(3),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                let _ = tx.rollback().await;
                return Err(error.to_string());
            }
        };
        if let Err(error) = tx.commit().await {
            return Err(error.to_string());
        }
        Ok::<_, String>(outcome)
    });
    if let Err(error) = wait_until_blocked(&pool, completion_pid, 1).await {
        let _ = completion_tx.rollback().await;
        let _ = poll_task.await;
        return Err(error.into());
    }
    if !state_row_locked_nowait(&pool, owner, "b").await? {
        let _ = completion_tx.rollback().await;
        let _ = poll_task.await;
        return Err("completion did not hold poll state".into());
    }
    completion_tx.commit().await?;
    let start = poll_task
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("poll task: {error}"))?;
    let PollStart::Started(started_b) = start else {
        panic!("expected started poll after completion, got {start:?}");
    };
    assert_eq!(started_b.completion_boundary, 1);
    let reply_b = success_reply(&started_b, at(5), 20);
    {
        let mut tx = crate::db::begin(&pool).await?;
        let recorded = go_usage::record_reply_in_tx(
            &mut tx,
            PollReplyTrust {
                owner_id: owner,
                connection: connection(machine),
                restore_generation: RESTORE,
                hub_received_at: at(9),
                next_due_at: at(300),
            },
            &reply_b,
        )
        .await?;
        assert!(matches!(recorded, RecordedPollReply::Published { .. }));
        tx.commit().await?;
    }
    {
        let mut conn = pool.acquire().await?;
        let state = go_usage::load_poll_state_in_tx(&mut conn, owner, "b")
            .await?
            .expect("state");
        assert_eq!(state.completion_seq, 1);
        assert_eq!(state.covered_completion_seq, 1);
        let workload =
            turn_workload_in_tx(&mut conn, owner, &QuotaPair::new(GO_SUBSCRIPTION, "b")?).await?;
        assert_eq!(workload.awaiting_reflection_paid, 0);
    }
    Ok(())
}

#[tokio::test]
async fn ordinary_run_finished_advances_paid_turn_without_quota_facts() -> TestResult {
    let pool = crate::testkit::db().await;
    let seed = crate::testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    let conversation = seed.conversation_id;
    sqlx::query(
        "update conversations
            set harness='opencode', model='opencode-go/deepseek-v4.1-flash', crunch_enabled=true
          where id=$1",
    )
    .bind(conversation)
    .execute(&pool)
    .await?;
    mark_named(&pool, owner, Some(machine), "a").await?;
    let execution = Uuid::now_v7();
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id, conversation_id, generation, state)
         values($1,$2,1,'running')",
    )
    .bind(execution)
    .bind(conversation)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,
                              kind,payload,delivery_state)
         values($1,$2,$3,$4,1,'go_input','{}'::jsonb,'pending')",
    )
    .bind(command)
    .bind(machine)
    .bind(conversation)
    .bind(execution)
    .execute(&pool)
    .await?;
    insert_go_bindings(
        &pool,
        owner,
        machine,
        conversation,
        execution,
        1,
        "opencode",
        "a",
        "opencode-go/deepseek-v4.1-flash",
        "paid",
        command,
        1,
    )
    .await?;
    sqlx::query(
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,
                            state,command_id,received_at,committed_at)
         values($1,$2,$3,1,'turn-input','[]'::jsonb,'accepted',$4,clock_timestamp(),clock_timestamp())",
    )
    .bind(Uuid::now_v7())
    .bind(conversation)
    .bind(owner)
    .bind(command)
    .execute(&pool)
    .await?;
    {
        let mut tx = crate::db::begin(&pool).await?;
        register_turn_assignment_in_tx(
            &mut tx,
            &TurnRegistration {
                turn_id: command,
                owner_id: owner,
                conversation_id: conversation,
                harness: "opencode".into(),
                pair: QuotaPair::new(GO_SUBSCRIPTION, "a")?,
                billing: TurnBilling::Paid,
            },
            at(0),
        )
        .await?;
        mark_turn_transmission_started_in_tx(&mut tx, owner, command, at(1)).await?;
        tx.commit().await?;
    }
    let finished = RunFinished {
        execution_id: execution.to_string(),
        input_command_id: command.to_string(),
        duration_ms: 1000,
        end: RunEnd::Completed as i32,
        ..Default::default()
    };
    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![
            JournalRecord {
                seq: 1,
                body: Some(RecordBody {
                    body: Some(Body::JournalOpened(JournalOpened {
                        execution_id: execution.to_string(),
                        generation: 1,
                        supervisor_protocol_version: 1,
                    })),
                }),
            },
            JournalRecord {
                seq: 2,
                body: Some(RecordBody {
                    body: Some(Body::RunFinished(finished.clone())),
                }),
            },
        ],
    };
    let ingest = Ingest::new(pool.clone());
    assert_eq!(
        ingest
            .apply_batch(machine, &seed.credential_digest(), JournalKind::Sj, &batch)
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let (state, seq): (String, Option<i64>) =
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(state, "completed");
    assert_eq!(seq, Some(1));
    let poll: (i64, i64, bool) = sqlx::query_as(
        "select completion_seq, covered_completion_seq, pending_refresh
           from go_usage_poll_state where owner_id=$1 and provider='opencode' and account='a'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(poll, (1, 0, true));
    let run_finished: Option<DateTime<Utc>> =
        sqlx::query_scalar("select finished_at from runs where input_command_id=$1")
            .bind(command)
            .fetch_one(&pool)
            .await?;
    assert!(run_finished.is_some());

    // Повтор факта в новом журнале не продвигает счётчик второй раз.
    let replay = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![JournalRecord {
            seq: 1,
            body: Some(RecordBody {
                body: Some(Body::RunFinished(finished)),
            }),
        }],
    };
    assert_eq!(
        ingest
            .apply_batch(machine, &seed.credential_digest(), JournalKind::Sj, &replay)
            .await?,
        IngestOutcome::Committed { up_to_seq: 1 }
    );
    let poll: (i64, i64, bool) = sqlx::query_as(
        "select completion_seq, covered_completion_seq, pending_refresh
           from go_usage_poll_state where owner_id=$1 and provider='opencode' and account='a'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(poll.0, 1);
    let _ = quota_lifecycle::is_named_pair_in_tx(
        &mut *pool.acquire().await?,
        owner,
        GO_SUBSCRIPTION,
        "a",
    )
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn insert_go_bindings(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    conversation: Uuid,
    execution: Uuid,
    execution_generation: i64,
    harness: &str,
    account: &str,
    model: &str,
    pricing: &str,
    command: Uuid,
    command_generation: i64,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let profile_id = Uuid::now_v7();
    let revision = Uuid::now_v7();
    sqlx::query(
        "insert into go_chat_bindings
           (conversation_id,owner_id,machine_id,harness,account,profile_id,
            current_binding_revision,last_account_revision,last_catalog_generation,created_at,updated_at)
         values($1,$2,$3,$4,$5,$6,$7,1,1,$8,$8)",
    )
    .bind(conversation)
    .bind(owner)
    .bind(machine)
    .bind(harness)
    .bind(account)
    .bind(profile_id)
    .bind(revision)
    .bind(Utc::now())
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into go_execution_bindings
           (execution_id,conversation_id,execution_generation,machine_id,harness,account,profile_id,
            binding_revision,account_revision,catalog_generation,model,pricing,created_at)
         values($1,$2,$3,$4,$5,$6,$7,$8,1,1,$9,$10,$11)",
    )
    .bind(execution)
    .bind(conversation)
    .bind(execution_generation)
    .bind(machine)
    .bind(harness)
    .bind(account)
    .bind(profile_id)
    .bind(revision)
    .bind(model)
    .bind(pricing)
    .bind(Utc::now())
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into go_command_bindings
           (command_id,conversation_id,execution_id,execution_generation,machine_id,harness,
            account,profile_id,binding_revision,account_revision,catalog_generation,model,pricing,
            kind,created_at)
         values($1,$2,$3,$4,$5,$6,$7,$8,$9,1,1,$10,$11,'go_input',$12)",
    )
    .bind(command)
    .bind(conversation)
    .bind(execution)
    .bind(command_generation)
    .bind(machine)
    .bind(harness)
    .bind(account)
    .bind(profile_id)
    .bind(revision)
    .bind(model)
    .bind(pricing)
    .bind(Utc::now())
    .execute(pool)
    .await?;
    Ok(())
}

struct SeededTurn {
    conversation: Uuid,
    execution: Uuid,
    command: Uuid,
    generation: i64,
}

#[allow(clippy::too_many_arguments)]
async fn seed_turn_for_run(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    harness: &str,
    account: &str,
    binding_harness: &str,
    command_generation: i64,
    execution_generation: i64,
) -> Result<SeededTurn, Box<dyn std::error::Error + Send + Sync>> {
    let conversation = Uuid::now_v7();
    let execution = Uuid::now_v7();
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,model,workdir,title)
         values($1,$2,$3,$4,'opencode-go/deepseek-v4.1-flash','/tmp/w','turn')",
    )
    .bind(conversation)
    .bind(owner)
    .bind(machine)
    .bind(harness)
    .execute(pool)
    .await?;
    sqlx::query("insert into queue_state(conversation_id) values($1)")
        .bind(conversation)
        .execute(pool)
        .await?;
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,$3,'running')",
    )
    .bind(execution)
    .bind(conversation)
    .bind(execution_generation)
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,
                              kind,payload,delivery_state)
         values($1,$2,$3,$4,$5,'go_input','{}'::jsonb,'pending')",
    )
    .bind(command)
    .bind(machine)
    .bind(conversation)
    .bind(execution)
    .bind(command_generation)
    .execute(pool)
    .await?;
    let bindings = insert_go_bindings(
        pool,
        owner,
        machine,
        conversation,
        execution,
        execution_generation,
        harness,
        account,
        "opencode-go/deepseek-v4.1-flash",
        "paid",
        command,
        command_generation,
    )
    .await;
    if command_generation == execution_generation {
        bindings?;
    }
    let mut tx = crate::db::begin(pool).await?;
    register_turn_assignment_in_tx(
        &mut tx,
        &TurnRegistration {
            turn_id: command,
            owner_id: owner,
            conversation_id: conversation,
            harness: binding_harness.to_owned(),
            pair: QuotaPair::new(GO_SUBSCRIPTION, account).unwrap(),
            billing: TurnBilling::Paid,
        },
        at(0),
    )
    .await?;
    tx.commit().await?;
    Ok(SeededTurn {
        conversation,
        execution,
        command,
        generation: execution_generation,
    })
}

#[tokio::test]
async fn stale_or_foreign_run_finished_does_not_complete_named_turn() -> TestResult {
    let pool = crate::testkit::db().await;
    let seed = crate::testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    mark_named(&pool, owner, Some(machine), "a").await?;
    set_source_request(&pool, owner, machine, "a").await?;
    sqlx::query(
        "update go_usage_poll_state
            set pending_refresh=false, next_due_at=null
          where owner_id=$1 and provider='opencode' and account='a'",
    )
    .bind(owner)
    .execute(&pool)
    .await?;

    // Чужая физическая гарнесса в назначении хода не даёт завершить ход этим
    // RunFinished, хотя команда принадлежит тому же разговору и исполнению.
    let bad_harness = seed_turn_for_run(&pool, owner, machine, "opencode", "a", "pi", 1, 1).await?;
    let ingest = Ingest::new(pool.clone());
    let digest = seed.credential_digest();
    let finished = |turn: &SeededTurn| RunFinished {
        execution_id: turn.execution.to_string(),
        input_command_id: turn.command.to_string(),
        duration_ms: 1000,
        end: RunEnd::Completed as i32,
        ..Default::default()
    };
    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![
            JournalRecord {
                seq: 1,
                body: Some(RecordBody {
                    body: Some(Body::JournalOpened(JournalOpened {
                        execution_id: bad_harness.execution.to_string(),
                        generation: u64::try_from(bad_harness.generation).unwrap(),
                        supervisor_protocol_version: 1,
                    })),
                }),
            },
            JournalRecord {
                seq: 2,
                body: Some(RecordBody {
                    body: Some(Body::RunFinished(finished(&bad_harness))),
                }),
            },
        ],
    };
    assert_eq!(
        ingest
            .apply_batch(machine, &digest, JournalKind::Sj, &batch)
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let state: (String, Option<i64>) =
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(bad_harness.command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(state, ("assigned".into(), None));

    // Поколение исполнения в команде не совпадает с фактическим исполнением.
    let bad_generation =
        seed_turn_for_run(&pool, owner, machine, "opencode", "a", "opencode", 2, 1).await?;
    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![
            JournalRecord {
                seq: 1,
                body: Some(RecordBody {
                    body: Some(Body::JournalOpened(JournalOpened {
                        execution_id: bad_generation.execution.to_string(),
                        generation: u64::try_from(bad_generation.generation).unwrap(),
                        supervisor_protocol_version: 1,
                    })),
                }),
            },
            JournalRecord {
                seq: 2,
                body: Some(RecordBody {
                    body: Some(Body::RunFinished(finished(&bad_generation))),
                }),
            },
        ],
    };
    assert_eq!(
        ingest
            .apply_batch(machine, &digest, JournalKind::Sj, &batch)
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let state: (String, Option<i64>) =
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(bad_generation.command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(state, ("assigned".into(), None));

    let valid = seed_turn_for_run(&pool, owner, machine, "opencode", "a", "opencode", 1, 1).await?;
    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![
            JournalRecord {
                seq: 1,
                body: Some(RecordBody {
                    body: Some(Body::JournalOpened(JournalOpened {
                        execution_id: valid.execution.to_string(),
                        generation: u64::try_from(valid.generation).unwrap(),
                        supervisor_protocol_version: 1,
                    })),
                }),
            },
            JournalRecord {
                seq: 2,
                body: Some(RecordBody {
                    body: Some(Body::RunFinished(finished(&valid))),
                }),
            },
        ],
    };
    assert_eq!(
        ingest
            .apply_batch(machine, &digest, JournalKind::Sj, &batch)
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let state: (String, Option<i64>) =
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(valid.command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(state, ("completed".into(), Some(1)));
    let poll: (i64, bool) = sqlx::query_as(
        "select completion_seq, pending_refresh from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account='a'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(poll, (1, true));
    let mut tx = crate::db::begin(&pool).await?;
    let started = match go_usage::start_poll_in_tx(
        &mut tx,
        &PollStartRequest {
            owner_id: owner,
            account: "a".into(),
            connection: connection(machine),
            restore_generation: RESTORE,
            reply_deadline: at(60),
        },
        at(10),
    )
    .await?
    {
        PollStart::Started(started) => started,
        other => panic!("expected completion demand to start a poll, got {other:?}"),
    };
    tx.commit().await?;
    assert_eq!(started.completion_boundary, 1);
    let _ = (
        bad_harness.conversation,
        bad_generation.conversation,
        valid.conversation,
    );
    Ok(())
}

async fn apply_turn_journal(
    pool: &PgPool,
    machine: Uuid,
    records: Vec<(u64, Body)>,
) -> Result<IngestOutcome, Box<dyn std::error::Error + Send + Sync>> {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(machine.as_bytes()).to_vec();
    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: records
            .into_iter()
            .map(|(seq, body)| JournalRecord {
                seq,
                body: Some(RecordBody { body: Some(body) }),
            })
            .collect(),
    };
    Ok(Ingest::new(pool.clone())
        .apply_batch(machine, &digest, JournalKind::Sj, &batch)
        .await?)
}

#[allow(clippy::too_many_arguments)]
async fn insert_followup_turn_command(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    conversation: Uuid,
    execution: Uuid,
    generation: i64,
    model: &str,
    pricing: &str,
    billing: TurnBilling,
    created_at: DateTime<Utc>,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let (harness, account, profile_id, revision): (String, String, Uuid, Uuid) = sqlx::query_as(
        "select harness,account,profile_id,current_binding_revision
           from go_chat_bindings where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(pool)
    .await?;
    let command = Uuid::now_v7();
    let input_id = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,
                              kind,payload,delivery_state)
         values($1,$2,$3,$4,$5,'go_input','{}'::jsonb,'pending')",
    )
    .bind(command)
    .bind(machine)
    .bind(conversation)
    .bind(execution)
    .bind(generation)
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into go_command_bindings
           (command_id,conversation_id,execution_id,execution_generation,machine_id,harness,
            account,profile_id,binding_revision,account_revision,catalog_generation,model,
            pricing,kind,created_at)
         values($1,$2,$3,$4,$5,$6,$7,$8,$9,1,1,$10,$11,'go_input',$12)",
    )
    .bind(command)
    .bind(conversation)
    .bind(execution)
    .bind(generation)
    .bind(machine)
    .bind(&harness)
    .bind(&account)
    .bind(profile_id)
    .bind(revision)
    .bind(model)
    .bind(pricing)
    .bind(created_at)
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,
                            state,command_id,received_at,committed_at)
         select $1,$2,$3,coalesce(max(input_seq),0)+1,$4,'[]'::jsonb,'accepted',$5,
                clock_timestamp(),clock_timestamp()
           from inputs where conversation_id=$2",
    )
    .bind(input_id)
    .bind(conversation)
    .bind(owner)
    .bind(Uuid::now_v7().to_string())
    .bind(command)
    .execute(pool)
    .await?;
    let mut tx = crate::db::begin(pool).await?;
    register_turn_assignment_in_tx(
        &mut tx,
        &TurnRegistration {
            turn_id: command,
            owner_id: owner,
            conversation_id: conversation,
            harness,
            pair: QuotaPair::new(GO_SUBSCRIPTION, &account)?,
            billing,
        },
        created_at,
    )
    .await?;
    mark_turn_transmission_started_in_tx(&mut tx, owner, command, created_at).await?;
    tx.commit().await?;
    Ok(command)
}

async fn poll_completion_seq(pool: &PgPool, owner: Uuid, account: &str) -> Option<i64> {
    sqlx::query_scalar(
        "select completion_seq from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(owner)
    .bind(account)
    .fetch_one(pool)
    .await
    .unwrap_or(None)
}

#[tokio::test]
async fn command_model_and_price_switches_within_execution_track_refusals_and_completion()
-> TestResult {
    const PAID: &str = "opencode-go/deepseek-v4.1-flash";
    const FREE: &str = "opencode-go/subq-savant-1.4-free";
    let pool = crate::testkit::db().await;
    let seed = crate::testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    let conversation = seed.conversation_id;
    sqlx::query(
        "update conversations
            set harness='opencode', model=$2, crunch_enabled=true, workdir='/tmp/w'
          where id=$1",
    )
    .bind(conversation)
    .bind(FREE)
    .execute(&pool)
    .await?;
    sqlx::query("update queue_state set hold_reasons='[]'::jsonb where conversation_id=$1")
        .bind(conversation)
        .execute(&pool)
        .await?;
    mark_named(&pool, owner, Some(machine), "a").await?;
    set_source_request(&pool, owner, machine, "a").await?;
    sqlx::query(
        "update go_usage_poll_state set pending_refresh=false,next_due_at=null
          where owner_id=$1 and provider='opencode' and account='a'",
    )
    .bind(owner)
    .execute(&pool)
    .await?;

    let execution = Uuid::now_v7();
    let first = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id, conversation_id, generation, state)
         values($1,$2,1,'running')",
    )
    .bind(execution)
    .bind(conversation)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,
                              kind,payload,delivery_state)
         values($1,$2,$3,$4,1,'go_input','{}'::jsonb,'pending')",
    )
    .bind(first)
    .bind(machine)
    .bind(conversation)
    .bind(execution)
    .execute(&pool)
    .await?;
    insert_go_bindings(
        &pool,
        owner,
        machine,
        conversation,
        execution,
        1,
        "opencode",
        "a",
        FREE,
        "free",
        first,
        1,
    )
    .await?;
    sqlx::query(
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,
                            state,command_id,received_at,committed_at)
         values($1,$2,$3,1,'first-free','[]'::jsonb,'accepted',$4,clock_timestamp(),clock_timestamp())",
    )
    .bind(Uuid::now_v7())
    .bind(conversation)
    .bind(owner)
    .bind(first)
    .execute(&pool)
    .await?;
    {
        let mut tx = crate::db::begin(&pool).await?;
        register_turn_assignment_in_tx(
            &mut tx,
            &TurnRegistration {
                turn_id: first,
                owner_id: owner,
                conversation_id: conversation,
                harness: "opencode".into(),
                pair: QuotaPair::new(GO_SUBSCRIPTION, "a")?,
                billing: TurnBilling::Free,
            },
            at(0),
        )
        .await?;
        mark_turn_transmission_started_in_tx(&mut tx, owner, first, at(1)).await?;
        tx.commit().await?;
    }

    // Бесплатная команда в бесплатном исполнении: отказ ограничен бесплатным
    // запретом, завершение не двигает платный счётчик.
    let reset_free = at(500);
    assert_eq!(
        apply_turn_journal(
            &pool,
            machine,
            vec![
                (
                    1,
                    Body::JournalOpened(JournalOpened {
                        execution_id: execution.to_string(),
                        generation: 1,
                        supervisor_protocol_version: 1,
                    }),
                ),
                (
                    2,
                    Body::LimitReached(LimitReached {
                        execution_id: execution.to_string(),
                        provider: "opencode".into(),
                        window: LimitWindow::Weekly as i32,
                        resets_at_ms: u64::try_from(reset_free.timestamp_millis()).unwrap(),
                        input_command_id: first.to_string(),
                        account: "foreign-raw".into(),
                        model: FREE.into(),
                    }),
                ),
            ],
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let free_scope: String = sqlx::query_scalar(
        "select account from free_tier_exhaustions
          where machine_id=$1 and harness='opencode' and provider='opencode-go'
            and model=$2",
    )
    .bind(machine)
    .bind(FREE)
    .fetch_one(&pool)
    .await?;
    assert_eq!(free_scope, "a");
    let episodes: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='a'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(episodes, 0);
    assert_eq!(
        apply_turn_journal(
            &pool,
            machine,
            vec![(
                1,
                Body::RunFinished(RunFinished {
                    execution_id: execution.to_string(),
                    input_command_id: first.to_string(),
                    duration_ms: 1000,
                    end: RunEnd::Completed as i32,
                    ..Default::default()
                }),
            )],
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 1 }
    );
    let first_state: (String, Option<i64>) =
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(first)
            .fetch_one(&pool)
            .await?;
    assert_eq!(first_state, ("completed".into(), None));
    assert_eq!(poll_completion_seq(&pool, owner, "a").await, Some(0));

    // Бесплатная → платная в том же исполнении: точные модель и цена команды
    // разрешают платный отказ и завершение, хотя исполнение началось бесплатным.
    let paid = insert_followup_turn_command(
        &pool,
        owner,
        machine,
        conversation,
        execution,
        1,
        PAID,
        "paid",
        TurnBilling::Paid,
        at(10),
    )
    .await?;
    let reset_paid = at(5000);
    assert_eq!(
        apply_turn_journal(
            &pool,
            machine,
            vec![
                (
                    1,
                    Body::JournalOpened(JournalOpened {
                        execution_id: execution.to_string(),
                        generation: 1,
                        supervisor_protocol_version: 1,
                    }),
                ),
                (
                    2,
                    Body::LimitReached(LimitReached {
                        execution_id: execution.to_string(),
                        provider: "opencode".into(),
                        window: LimitWindow::Weekly as i32,
                        resets_at_ms: u64::try_from(reset_paid.timestamp_millis()).unwrap(),
                        input_command_id: paid.to_string(),
                        account: "another-raw".into(),
                        model: PAID.into(),
                    }),
                ),
            ],
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let paid_episode: Option<DateTime<Utc>> = sqlx::query_scalar(
        "select resets_at from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='a'
            and kind='quota' and window_kind='weekly' and state='active'",
    )
    .bind(owner)
    .fetch_optional(&pool)
    .await?
    .flatten();
    assert_eq!(paid_episode, Some(reset_paid));
    let holds: serde_json::Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert!(
        holds.to_string().contains("\"account\":\"a\""),
        "paid refusal holds the bound pair: {holds}"
    );
    let pending: bool = sqlx::query_scalar(
        "select pending_refresh from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account='a'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert!(pending);
    assert_eq!(
        apply_turn_journal(
            &pool,
            machine,
            vec![(
                1,
                Body::RunFinished(RunFinished {
                    execution_id: execution.to_string(),
                    input_command_id: paid.to_string(),
                    duration_ms: 1000,
                    end: RunEnd::Completed as i32,
                    ..Default::default()
                }),
            )],
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 1 }
    );
    let paid_state: (String, Option<i64>) =
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(paid)
            .fetch_one(&pool)
            .await?;
    assert_eq!(paid_state, ("completed".into(), Some(1)));
    assert_eq!(poll_completion_seq(&pool, owner, "a").await, Some(1));

    // Платная → бесплатная в том же исполнении: бесплатный отказ независим, а его
    // завершение не теряет и не двигает платный счётчик.
    let free_again = insert_followup_turn_command(
        &pool,
        owner,
        machine,
        conversation,
        execution,
        1,
        FREE,
        "free",
        TurnBilling::Free,
        at(20),
    )
    .await?;
    let reset_free_again = at(7000);
    assert_eq!(
        apply_turn_journal(
            &pool,
            machine,
            vec![
                (
                    1,
                    Body::JournalOpened(JournalOpened {
                        execution_id: execution.to_string(),
                        generation: 1,
                        supervisor_protocol_version: 1,
                    }),
                ),
                (
                    2,
                    Body::LimitReached(LimitReached {
                        execution_id: execution.to_string(),
                        provider: "opencode".into(),
                        window: LimitWindow::Weekly as i32,
                        resets_at_ms: u64::try_from(reset_free_again.timestamp_millis()).unwrap(),
                        input_command_id: free_again.to_string(),
                        account: "another-raw".into(),
                        model: FREE.into(),
                    }),
                ),
            ],
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let episodes_after_free: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='a'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        episodes_after_free, 1,
        "free refusal must not open paid episode"
    );
    let unchanged_reset: Option<DateTime<Utc>> = sqlx::query_scalar(
        "select resets_at from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='a'
            and kind='quota' and window_kind='weekly' and state='active'",
    )
    .bind(owner)
    .fetch_optional(&pool)
    .await?
    .flatten();
    assert_eq!(unchanged_reset, Some(reset_paid));
    let free_again_scope: String = sqlx::query_scalar(
        "select account from free_tier_exhaustions
          where machine_id=$1 and harness='opencode' and provider='opencode-go'
            and model=$2",
    )
    .bind(machine)
    .bind(FREE)
    .fetch_one(&pool)
    .await?;
    assert_eq!(free_again_scope, "a");
    assert_eq!(
        apply_turn_journal(
            &pool,
            machine,
            vec![(
                1,
                Body::RunFinished(RunFinished {
                    execution_id: execution.to_string(),
                    input_command_id: free_again.to_string(),
                    duration_ms: 1000,
                    end: RunEnd::Completed as i32,
                    ..Default::default()
                }),
            )],
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 1 }
    );
    let free_again_state: (String, Option<i64>) =
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(free_again)
            .fetch_one(&pool)
            .await?;
    assert_eq!(free_again_state, ("completed".into(), None));
    assert_eq!(poll_completion_seq(&pool, owner, "a").await, Some(1));

    // Противоречивая цена отклоняется без изменения платного эпизода и счётчика.
    let conflicting = insert_followup_turn_command(
        &pool,
        owner,
        machine,
        conversation,
        execution,
        1,
        PAID,
        "free",
        TurnBilling::Paid,
        at(30),
    )
    .await?;
    let reset_conflict = at(9000);
    assert_eq!(
        apply_turn_journal(
            &pool,
            machine,
            vec![
                (
                    1,
                    Body::JournalOpened(JournalOpened {
                        execution_id: execution.to_string(),
                        generation: 1,
                        supervisor_protocol_version: 1,
                    }),
                ),
                (
                    2,
                    Body::LimitReached(LimitReached {
                        execution_id: execution.to_string(),
                        provider: "opencode".into(),
                        window: LimitWindow::Weekly as i32,
                        resets_at_ms: u64::try_from(reset_conflict.timestamp_millis()).unwrap(),
                        input_command_id: conflicting.to_string(),
                        account: "a".into(),
                        model: PAID.into(),
                    }),
                ),
            ],
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let still_reset: Option<DateTime<Utc>> = sqlx::query_scalar(
        "select resets_at from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='a'
            and kind='quota' and window_kind='weekly' and state='active'",
    )
    .bind(owner)
    .fetch_optional(&pool)
    .await?
    .flatten();
    assert_eq!(still_reset, Some(reset_paid));
    assert_eq!(
        apply_turn_journal(
            &pool,
            machine,
            vec![(
                1,
                Body::RunFinished(RunFinished {
                    execution_id: execution.to_string(),
                    input_command_id: conflicting.to_string(),
                    duration_ms: 1000,
                    end: RunEnd::Completed as i32,
                    ..Default::default()
                }),
            )],
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 1 }
    );
    let conflict_state: (String, Option<i64>) =
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(conflicting)
            .fetch_one(&pool)
            .await?;
    assert_eq!(conflict_state, ("active".into(), None));
    assert_eq!(poll_completion_seq(&pool, owner, "a").await, Some(1));
    Ok(())
}

async fn seed_paid_conversation_turn(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    canary: &str,
) -> Result<(Uuid, Uuid, Uuid), Box<dyn std::error::Error + Send + Sync>> {
    let conversation = crate::testkit::seed_conversation(pool, owner, machine).await;
    sqlx::query(
        "update conversations
            set harness='opencode', model='opencode-go/deepseek-v4.1-flash'
          where id=$1",
    )
    .bind(conversation)
    .execute(pool)
    .await?;
    let execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id, conversation_id, generation, state)
         values($1,$2,1,'stopped')",
    )
    .bind(execution)
    .bind(conversation)
    .execute(pool)
    .await?;
    let command = Uuid::now_v7();
    let input = Uuid::now_v7();
    sqlx::query(
        "insert into commands
           (id, machine_id, conversation_id, execution_id, execution_generation,
            kind, payload, delivery_state)
         values($1,$2,$3,$4,1,'go_input',$5,'pending')",
    )
    .bind(command)
    .bind(machine)
    .bind(conversation)
    .bind(execution)
    .bind(serde_json::json!({"text": canary}))
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into inputs
           (id, conversation_id, owner_id, input_seq, idempotency_key, content, state,
            command_id, received_at)
         values($1,$2,$3,1,$4,$5,'accepted',$6,$7)",
    )
    .bind(input)
    .bind(conversation)
    .bind(owner)
    .bind(format!("purge-input-{}", input.simple()))
    .bind(serde_json::json!([{"type":"text","text":canary}]))
    .bind(command)
    .bind(at(0))
    .execute(pool)
    .await?;
    let mut tx = crate::db::begin(pool).await?;
    register_turn_assignment_in_tx(
        &mut tx,
        &TurnRegistration {
            turn_id: command,
            owner_id: owner,
            conversation_id: conversation,
            harness: "opencode".into(),
            pair: QuotaPair::new(GO_SUBSCRIPTION, account)?,
            billing: TurnBilling::Paid,
        },
        at(0),
    )
    .await?;
    mark_turn_transmission_started_in_tx(&mut tx, owner, command, at(1)).await?;
    tx.commit().await?;
    Ok((conversation, execution, command))
}

async fn complete_synthetic_paid_turn(
    pool: &PgPool,
    owner: Uuid,
    command: Uuid,
    now: DateTime<Utc>,
) -> Result<TurnCompletion, Box<dyn std::error::Error + Send + Sync>> {
    let mut tx = crate::db::begin(pool).await?;
    let outcome = complete_turn_with_source_in_tx(&mut tx, owner, command, now, true).await?;
    tx.commit().await?;
    Ok(outcome)
}

async fn start_test_poll(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    now: DateTime<Utc>,
    deadline: DateTime<Utc>,
) -> Result<go_usage::StartedPoll, Box<dyn std::error::Error + Send + Sync>> {
    let mut tx = crate::db::begin(pool).await?;
    let started = go_usage::start_poll_in_tx(
        &mut tx,
        &PollStartRequest {
            owner_id: owner,
            account: account.into(),
            connection: connection(machine),
            restore_generation: RESTORE,
            reply_deadline: deadline,
        },
        now,
    )
    .await?;
    tx.commit().await?;
    match started {
        PollStart::Started(started) => Ok(started),
        other => panic!("expected started poll, got {other:?}"),
    }
}

#[tokio::test]
async fn named_pair_needs_designated_poller_to_start_attempt() -> TestResult {
    let pool = crate::testkit::db().await;
    let seed = crate::testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    mark_named(&pool, owner, None, "a").await?;
    set_source_request(&pool, owner, machine, "a").await?;

    let mut tx = crate::db::begin(&pool).await?;
    let request = PollStartRequest {
        owner_id: owner,
        account: "a".into(),
        connection: connection(machine),
        restore_generation: RESTORE,
        reply_deadline: at(300),
    };
    assert!(matches!(
        go_usage::start_poll_in_tx(&mut tx, &request, at(0)).await?,
        PollStart::SourceMissing
    ));
    let state = go_usage::load_poll_state_in_tx(&mut tx, owner, "a")
        .await?
        .expect("state with pending poll");
    assert_eq!(state.latest_attempt, 0);
    assert!(state.outstanding.is_none());
    assert!(state.pending_refresh);
    tx.commit().await?;

    sqlx::query(
        "update quota_pair_lifecycle set polling_machine_id=$1
          where owner_id=$2 and provider='opencode' and account='a'",
    )
    .bind(machine)
    .bind(owner)
    .execute(&pool)
    .await?;
    let started = start_test_poll(&pool, owner, machine, "a", at(0), at(300)).await?;
    assert_eq!(started.request.attempt, 1);
    Ok(())
}

struct PollReplyTimes {
    percent: u32,
    fetched_at: DateTime<Utc>,
    received_at: DateTime<Utc>,
    next_due_at: DateTime<Utc>,
}

async fn commit_poll_reply(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    started: &go_usage::StartedPoll,
    timing: PollReplyTimes,
) -> TestResult {
    let reply = success_reply(started, timing.fetched_at, timing.percent);
    let mut tx = crate::db::begin(pool).await?;
    let recorded = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: owner,
            connection: connection(machine),
            restore_generation: RESTORE,
            hub_received_at: timing.received_at,
            next_due_at: timing.next_due_at,
        },
        &reply,
    )
    .await?;
    assert!(matches!(recorded, RecordedPollReply::Published { .. }));
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn purge_conversation(
    pool: &PgPool,
    owner: Uuid,
    id: Uuid,
    key: &str,
) -> TestResult {
    let directory = crate::testkit::scratch_dir()?;
    let (_config, store) = crate::testkit::test_blob_store(directory.path());
    crate::deletion::trash(pool, owner, id, &format!("trash-{key}"), Uuid::now_v7()).await?;
    crate::deletion::purge(
        pool,
        store.as_ref(),
        owner,
        id,
        DateTime::<Utc>::MAX_UTC,
        key,
        Uuid::now_v7(),
    )
    .await?;
    Ok(())
}

async fn pair_workload(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
) -> Result<TurnWorkload, Box<dyn std::error::Error + Send + Sync>> {
    let mut conn = pool.acquire().await?;
    let pair = QuotaPair::new(GO_SUBSCRIPTION, account)?;
    Ok(turn_workload_in_tx(&mut conn, owner, &pair).await?)
}

async fn table_mentions(
    pool: &PgPool,
    needles: &[String],
) -> Result<std::collections::BTreeMap<String, Vec<String>>, sqlx::Error> {
    let tables: Vec<String> = sqlx::query_scalar(
        "select tablename::text from pg_tables
          where schemaname='public' and tablename <> '_sqlx_migrations' order by 1",
    )
    .fetch_all(pool)
    .await?;
    let mut found = std::collections::BTreeMap::new();
    for table in tables {
        let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            r#"select t::text from "{table}" t
               where exists(select 1 from unnest($1::text[]) n where t::text like '%'||n||'%')
               order by 1"#
        )))
        .bind(needles)
        .fetch_all(pool)
        .await?;
        if !rows.is_empty() {
            found.insert(table, rows);
        }
    }
    Ok(found)
}

pub(crate) async fn assert_purged_clean(
    pool: &PgPool,
    conversation: Uuid,
    execution: Uuid,
    command: Uuid,
    canary: &str,
) -> TestResult {
    assert_purged_clean_with_rollup(pool, conversation, execution, command, canary, None).await
}

pub(crate) async fn assert_purged_clean_with_rollup(
    pool: &PgPool,
    conversation: Uuid,
    execution: Uuid,
    command: Uuid,
    canary: &str,
    parent: Option<Uuid>,
) -> TestResult {
    let needles = [
        conversation.to_string(),
        execution.to_string(),
        command.to_string(),
    ];
    let mut left = table_mentions(pool, &needles).await?;
    for allowed in [
        "conversation_tombstones",
        "events",
        "scheduled_jobs",
        "secret_revocations",
    ] {
        left.remove(allowed);
    }
    if let Some(parent) = parent {
        let expected = format!("({parent},{conversation},");
        let rollup = left.remove("conversation_usage_rollup").unwrap_or_default();
        assert_eq!(rollup.len(), 1);
        assert!(rollup[0].starts_with(&expected));
        assert!(!rollup[0].contains(&needles[1]) && !rollup[0].contains(&needles[2]));
    }
    assert!(
        left.is_empty(),
        "purged chat identity or command remains: {left:?}"
    );
    let private = table_mentions(pool, &[canary.to_owned()]).await?;
    assert!(
        private.is_empty(),
        "private text survived the purge: {private:?}"
    );
    Ok(())
}

#[tokio::test]
async fn purged_paid_completion_stays_in_workload_until_covering_poll_commits() -> TestResult {
    let pool = crate::testkit::db().await;
    let seed = crate::testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    mark_named(&pool, owner, Some(machine), "a").await?;
    set_source_request(&pool, owner, machine, "a").await?;
    let (conversation, execution, command) =
        seed_paid_conversation_turn(&pool, owner, machine, "a", "private-turn-canary-one").await?;
    let completion = complete_synthetic_paid_turn(&pool, owner, command, at(1)).await?;
    assert!(matches!(
        completion,
        TurnCompletion::Completed {
            advanced_completion: true,
            completion_seq: Some(1),
            ..
        }
    ));
    let replay = complete_synthetic_paid_turn(&pool, owner, command, at(2)).await?;
    assert!(matches!(replay, TurnCompletion::Replayed { .. }));
    assert_eq!(poll_completion_seq(&pool, owner, "a").await, Some(1));

    let started = start_test_poll(&pool, owner, machine, "a", at(3), at(300)).await?;
    assert_eq!(started.completion_boundary, 1);
    let directory = crate::testkit::scratch_dir()?;
    let (_config, store) = crate::testkit::test_blob_store(directory.path());
    crate::deletion::trash(&pool, owner, conversation, "trash-poller", Uuid::now_v7()).await?;
    crate::deletion::purge(
        &pool,
        store.as_ref(),
        owner,
        conversation,
        DateTime::<Utc>::MAX_UTC,
        "purge-poller",
        Uuid::now_v7(),
    )
    .await?;
    assert_purged_clean(
        &pool,
        conversation,
        execution,
        command,
        "private-turn-canary-one",
    )
    .await?;
    let workload = pair_workload(&pool, owner, "a").await?;
    assert_eq!(workload.active_paid, 0);
    assert_eq!(
        workload.awaiting_reflection_paid, 1,
        "purge must not erase the completed turn awaiting reflection"
    );
    assert_eq!(poll_completion_seq(&pool, owner, "a").await, Some(1));
    let before_retry: (i64, i64) = sqlx::query_as(
        "select completion_seq, covered_completion_seq from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account='a'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    crate::deletion::purge(
        &pool,
        store.as_ref(),
        owner,
        conversation,
        DateTime::<Utc>::MAX_UTC,
        "purge-poller",
        Uuid::now_v7(),
    )
    .await?;
    let after_retry: (i64, i64) = sqlx::query_as(
        "select completion_seq, covered_completion_seq from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account='a'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(after_retry, before_retry);
    assert_eq!(
        pair_workload(&pool, owner, "a")
            .await?
            .awaiting_reflection_paid,
        1
    );

    commit_poll_reply(
        &pool,
        owner,
        machine,
        &started,
        PollReplyTimes {
            percent: 30,
            fetched_at: at(4),
            received_at: at(6),
            next_due_at: at(7),
        },
    )
    .await?;
    let after = pair_workload(&pool, owner, "a").await?;
    assert_eq!(
        after.awaiting_reflection_paid, 0,
        "covering committed poll reflects the purged completion exactly once"
    );
    let state: (i64, i64) = sqlx::query_as(
        "select completion_seq, covered_completion_seq from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account='a'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(state, (1, 1));
    Ok(())
}

#[tokio::test]
async fn purged_completions_survive_inflight_poll_and_stay_pair_isolated() -> TestResult {
    let pool = crate::testkit::db().await;
    let seed = crate::testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    mark_named(&pool, owner, Some(machine), "a").await?;
    mark_named(&pool, owner, Some(machine), "b").await?;
    set_source_request(&pool, owner, machine, "a").await?;
    set_source_request(&pool, owner, machine, "b").await?;

    let (first_conversation, first_execution, first_command) =
        seed_paid_conversation_turn(&pool, owner, machine, "a", "private-turn-canary-a1").await?;
    assert!(matches!(
        complete_synthetic_paid_turn(&pool, owner, first_command, at(1)).await?,
        TurnCompletion::Completed {
            advanced_completion: true,
            completion_seq: Some(1),
            ..
        }
    ));
    let started_a = start_test_poll(&pool, owner, machine, "a", at(2), at(600)).await?;
    assert_eq!(started_a.completion_boundary, 1);

    let (second_conversation, second_execution, second_command) =
        seed_paid_conversation_turn(&pool, owner, machine, "a", "private-turn-canary-a2").await?;
    assert!(matches!(
        complete_synthetic_paid_turn(&pool, owner, second_command, at(3)).await?,
        TurnCompletion::Completed {
            advanced_completion: true,
            completion_seq: Some(2),
            ..
        }
    ));
    let (other_conversation, _other_execution, other_command) =
        seed_paid_conversation_turn(&pool, owner, machine, "b", "private-turn-canary-b1").await?;
    assert!(matches!(
        complete_synthetic_paid_turn(&pool, owner, other_command, at(4)).await?,
        TurnCompletion::Completed {
            advanced_completion: true,
            completion_seq: Some(1),
            ..
        }
    ));

    purge_conversation(&pool, owner, first_conversation, "purge-a1").await?;
    purge_conversation(&pool, owner, second_conversation, "purge-a2").await?;
    assert_purged_clean(
        &pool,
        first_conversation,
        first_execution,
        first_command,
        "private-turn-canary-a1",
    )
    .await?;
    assert_purged_clean(
        &pool,
        second_conversation,
        second_execution,
        second_command,
        "private-turn-canary-a2",
    )
    .await?;
    assert_eq!(
        pair_workload(&pool, owner, "a")
            .await?
            .awaiting_reflection_paid,
        2
    );
    assert_eq!(
        pair_workload(&pool, owner, "b")
            .await?
            .awaiting_reflection_paid,
        1
    );

    // Снимок, начатый до второго завершения, покрывает только первый ход.
    commit_poll_reply(
        &pool,
        owner,
        machine,
        &started_a,
        PollReplyTimes {
            percent: 31,
            fetched_at: at(4),
            received_at: at(6),
            next_due_at: at(7),
        },
    )
    .await?;
    assert_eq!(
        pair_workload(&pool, owner, "a")
            .await?
            .awaiting_reflection_paid,
        1
    );
    assert_eq!(
        pair_workload(&pool, owner, "b")
            .await?
            .awaiting_reflection_paid,
        1
    );

    // Опрос пары B не покрывает ход пары A.
    let started_b = start_test_poll(&pool, owner, machine, "b", at(8), at(600)).await?;
    assert_eq!(started_b.completion_boundary, 1);
    commit_poll_reply(
        &pool,
        owner,
        machine,
        &started_b,
        PollReplyTimes {
            percent: 32,
            fetched_at: at(9),
            received_at: at(10),
            next_due_at: at(15),
        },
    )
    .await?;
    assert_eq!(
        pair_workload(&pool, owner, "b")
            .await?
            .awaiting_reflection_paid,
        0
    );
    assert_eq!(
        pair_workload(&pool, owner, "a")
            .await?
            .awaiting_reflection_paid,
        1
    );

    let started_again = start_test_poll(&pool, owner, machine, "a", at(11), at(600)).await?;
    assert_eq!(started_again.completion_boundary, 2);
    commit_poll_reply(
        &pool,
        owner,
        machine,
        &started_again,
        PollReplyTimes {
            percent: 33,
            fetched_at: at(12),
            received_at: at(13),
            next_due_at: at(15),
        },
    )
    .await?;
    assert_eq!(
        pair_workload(&pool, owner, "a")
            .await?
            .awaiting_reflection_paid,
        0
    );
    let states: Vec<(String, i64, i64)> = sqlx::query_as(
        "select account, completion_seq, covered_completion_seq
           from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account in ('a','b')
          order by account",
    )
    .bind(owner)
    .fetch_all(&pool)
    .await?;
    assert_eq!(states, [("a".to_owned(), 2, 2), ("b".to_owned(), 1, 1),]);
    let other_rows: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where conversation_id=$1")
            .bind(other_conversation)
            .fetch_one(&pool)
            .await?;
    assert_eq!(other_rows, 1, "pair B conversation is untouched");
    let other_command_exists: bool =
        sqlx::query_scalar("select exists(select 1 from commands where id=$1)")
            .bind(other_command)
            .fetch_one(&pool)
            .await?;
    assert!(other_command_exists);
    let other_tombstones: i64 =
        sqlx::query_scalar("select count(*) from conversation_tombstones where conversation_id=$1")
            .bind(other_conversation)
            .fetch_one(&pool)
            .await?;
    assert_eq!(other_tombstones, 0);
    Ok(())
}

#[tokio::test]
async fn legacy_purge_keeps_named_pair_workload_and_creates_no_quota_rows() -> TestResult {
    let pool = crate::testkit::db().await;
    let seed = crate::testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    mark_named(&pool, owner, Some(machine), "a").await?;
    set_source_request(&pool, owner, machine, "a").await?;
    let (_named_conversation, _named_execution, named_command) =
        seed_paid_conversation_turn(&pool, owner, machine, "a", "private-turn-canary-named")
            .await?;
    assert!(matches!(
        complete_synthetic_paid_turn(&pool, owner, named_command, at(1)).await?,
        TurnCompletion::Completed {
            advanced_completion: true,
            ..
        }
    ));
    assert_eq!(
        pair_workload(&pool, owner, "a")
            .await?
            .awaiting_reflection_paid,
        1
    );

    let legacy = crate::testkit::seed_conversation(&pool, owner, machine).await;
    let legacy_command = Uuid::now_v7();
    sqlx::query(
        "insert into commands
           (id, machine_id, conversation_id, kind, payload, delivery_state)
         values($1,$2,$3,'deliver_input','{}'::jsonb,'pending')",
    )
    .bind(legacy_command)
    .bind(machine)
    .bind(legacy)
    .execute(&pool)
    .await?;
    let legacy_input = Uuid::now_v7();
    sqlx::query(
        "insert into inputs
           (id, conversation_id, owner_id, input_seq, idempotency_key, content, state,
            command_id, received_at)
         values($1,$2,$3,1,'legacy-purge-input','[{\"type\":\"text\",\"text\":\"private-legacy-canary\"}]','accepted',$4,clock_timestamp())",
    )
    .bind(legacy_input)
    .bind(legacy)
    .bind(owner)
    .bind(legacy_command)
    .execute(&pool)
    .await?;
    purge_conversation(&pool, owner, legacy, "purge-legacy").await?;
    let mut legacy_left = table_mentions(&pool, &[legacy.to_string()]).await?;
    for allowed in [
        "conversation_tombstones",
        "events",
        "scheduled_jobs",
        "secret_revocations",
    ] {
        legacy_left.remove(allowed);
    }
    assert!(
        legacy_left.is_empty(),
        "legacy purge left chat identity: {legacy_left:?}"
    );
    let legacy_private = table_mentions(&pool, &["private-legacy-canary".to_owned()]).await?;
    assert!(
        legacy_private.is_empty(),
        "legacy private text survived purge: {legacy_private:?}"
    );
    let legacy_quota: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where conversation_id=$1")
            .bind(legacy)
            .fetch_one(&pool)
            .await?;
    assert_eq!(legacy_quota, 0);
    assert_eq!(
        pair_workload(&pool, owner, "a")
            .await?
            .awaiting_reflection_paid,
        1,
        "legacy purge must not change named pair counters"
    );
    let accounts: Vec<String> = sqlx::query_scalar(
        "select account from go_usage_poll_state
          where owner_id=$1 and provider='opencode' order by account",
    )
    .bind(owner)
    .fetch_all(&pool)
    .await?;
    assert_eq!(accounts, ["a".to_owned()]);
    Ok(())
}

#[tokio::test]
async fn purged_assignment_without_source_identity_stays_on_historical_pair() -> TestResult {
    let pool = crate::testkit::db().await;
    let seed = crate::testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    mark_named(&pool, owner, Some(machine), "a").await?;
    let (conversation, execution, command) =
        seed_paid_conversation_turn(&pool, owner, machine, "a", "unknown-source-canary").await?;
    purge_conversation(&pool, owner, conversation, "purge-unknown-source").await?;
    set_source_request(&pool, owner, machine, "a").await?;
    set_source_request(&pool, owner, machine, "b").await?;
    assert_eq!(pair_workload(&pool, owner, "a").await?.unobserved_paid(), 1);
    assert_eq!(pair_workload(&pool, owner, "b").await?.unobserved_paid(), 0);
    assert_purged_clean(
        &pool,
        conversation,
        execution,
        command,
        "unknown-source-canary",
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn purged_native_reservation_without_issuance_creates_no_workload() -> TestResult {
    let pool = crate::testkit::db().await;
    let seed = crate::testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    let conversation = seed.conversation_id;
    mark_named(&pool, owner, Some(machine), "a").await?;
    let command = Uuid::now_v7();
    // Стенд проверяет только состояние команды и назначения, которое создаёт
    // нативный резерв. Выдача нативной команды остаётся выключенной.
    sqlx::query(
        "insert into commands (id,machine_id,conversation_id,kind,payload,delivery_state,dispatch_attempt)
         values($1,$2,$3,'go_native_compact','{}'::jsonb,'native_reserved',1)",
    )
    .bind(command)
    .bind(machine)
    .bind(conversation)
    .execute(&pool)
    .await?;
    let mut tx = crate::db::begin(&pool).await?;
    register_turn_assignment_in_tx(
        &mut tx,
        &TurnRegistration {
            turn_id: command,
            owner_id: owner,
            conversation_id: conversation,
            harness: "opencode".into(),
            pair: QuotaPair::new(GO_SUBSCRIPTION, "a")?,
            billing: TurnBilling::Paid,
        },
        at(0),
    )
    .await?;
    tx.commit().await?;
    assert_eq!(pair_workload(&pool, owner, "a").await?.active_paid, 1);
    purge_conversation(&pool, owner, conversation, "purge-native-unissued").await?;
    assert_eq!(pair_workload(&pool, owner, "a").await?.unobserved_paid(), 0);
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn completed_workload_upgrade_preserves_gaps_and_inflight_cutoff(pool: PgPool) -> TestResult {
    let through = |version| sqlx::migrate::Migrator {
        migrations: crate::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version <= version)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    let old = through(222);
    old.run(&pool).await?;
    let seed = crate::testkit::seed(&pool).await;
    let other = crate::testkit::seed(&pool).await;
    for fixture in [&seed, &other] {
        mark_named(&pool, fixture.owner_id, Some(fixture.machine_id), "a").await?;
        set_source_request(&pool, fixture.owner_id, fixture.machine_id, "a").await?;
    }
    sqlx::query(
        "update go_usage_poll_state
            set completion_seq=case when owner_id=$1 then 4 else 1 end,
                covered_completion_seq=case when owner_id=$1 then 2 else 0 end
          where account='a'",
    )
    .bind(seed.owner_id)
    .execute(&pool)
    .await?;
    let poll = start_test_poll(&pool, seed.owner_id, seed.machine_id, "a", at(3), at(300)).await?;
    assert_eq!(poll.completion_boundary, 4);
    sqlx::query(
        "update go_usage_poll_state set completion_seq=7 where owner_id=$1 and account='a'",
    )
    .bind(seed.owner_id)
    .execute(&pool)
    .await?;

    sqlx::query("update conversations set harness='opencode' where id=$1")
        .bind(seed.conversation_id)
        .execute(&pool)
        .await?;
    let execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'stopped')",
    )
    .bind(execution)
    .bind(seed.conversation_id)
    .execute(&pool)
    .await?;
    let initial = Uuid::now_v7();
    let later = Uuid::now_v7();
    sqlx::query(
        "insert into commands (id,machine_id,conversation_id,execution_id,execution_generation,
                               kind,payload,delivery_state)
         values ($1,$2,$3,$4,1,'go_input','{}','pending'),
                ($5,$2,$3,$4,1,'go_input','{}','pending')",
    )
    .bind(initial)
    .bind(seed.machine_id)
    .bind(seed.conversation_id)
    .bind(execution)
    .bind(later)
    .execute(&pool)
    .await?;
    insert_go_bindings(
        &pool,
        seed.owner_id,
        seed.machine_id,
        seed.conversation_id,
        execution,
        1,
        "opencode",
        "a",
        "opencode-go/deepseek-v4.1-flash",
        "paid",
        initial,
        1,
    )
    .await?;
    let profile: Uuid = sqlx::query_scalar(
        "insert into go_command_bindings
           (command_id,conversation_id,execution_id,execution_generation,machine_id,harness,
            account,profile_id,binding_revision,account_revision,catalog_generation,model,
            pricing,kind)
         select $2,conversation_id,execution_id,execution_generation,machine_id,harness,
                account,profile_id,binding_revision,account_revision,catalog_generation,model,
                pricing,kind
           from go_command_bindings where command_id=$1 returning profile_id",
    )
    .bind(initial)
    .bind(later)
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "insert into quota_turn_assignments
           (turn_id,owner_id,conversation_id,harness,subscription,account,billing,state,
            completion_seq,transmission_started_at,completed_at)
         select b.command_id,$3,b.conversation_id,b.harness,'opencode',b.account,'paid',
                'completed',case when b.command_id=$1 then 3 else 6 end,clock_timestamp(),
                clock_timestamp()
           from go_command_bindings b where b.command_id in ($1,$2)",
    )
    .bind(initial)
    .bind(later)
    .bind(seed.owner_id)
    .execute(&pool)
    .await?;

    through(223).run(&pool).await?;
    type Cohort = (Option<Uuid>, i64, i64, Option<i64>, i64, Option<i64>);
    let rows: Vec<Cohort> = sqlx::query_as(
        "select source_profile_id,outstanding_paid,earliest_seq,post_attempt,post_paid,
                post_earliest_seq
           from go_completed_paid_workload
          where owner_id=$1 and account='a' and activation_epoch is null and restore_generation is null
          order by source_profile_id nulls first",
    )
    .bind(seed.owner_id)
    .fetch_all(&pool)
    .await?;
    let attempt = Some(i64::try_from(poll.request.attempt)?);
    assert_eq!(
        rows,
        [
            (None, 3, 4, attempt, 2, Some(5)),
            (Some(profile), 2, 3, attempt, 1, Some(6))
        ]
    );
    assert_eq!(
        pair_workload(&pool, seed.owner_id, "a")
            .await?
            .awaiting_reflection_paid,
        5
    );
    assert_eq!(
        pair_workload(&pool, other.owner_id, "a")
            .await?
            .awaiting_reflection_paid,
        1
    );
    let state = go_usage::load_poll_state_in_tx(&mut *pool.acquire().await?, seed.owner_id, "a")
        .await?
        .expect("upgraded poll state");
    assert_eq!((state.covered_completion_seq, state.completion_seq), (2, 7));
    assert_eq!(
        state
            .outstanding
            .expect("preserved attempt")
            .completion_boundary,
        4
    );
    assert_eq!(
        crate::db::schema_newer_than(&pool, &old).await?,
        Some(crate::db::SchemaNewer { from: 223, to: 222 })
    );
    assert!(matches!(
        old.run(&pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(223))
    ));
    Ok(())
}
