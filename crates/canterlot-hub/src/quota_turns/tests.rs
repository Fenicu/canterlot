use super::*;

use canterlot_proto::worker::v1::{
    GoUsagePollResult, GoUsagePollSuccess, GoUsagePollWindow, GoUsageWindowStatus, JournalOpened,
    JournalRecord, JournalRecords, RecordBody, RunEnd, RunFinished, record_body::Body,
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

async fn mark_named(pool: &PgPool, owner: Uuid, account: &str) -> TestResult {
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, converted_at, confirmation_id, updated_at)
         values($1,'opencode',$2,'named',$3,$4,$3)",
    )
    .bind(owner)
    .bind(account)
    .bind(at(0))
    .bind(Uuid::now_v7())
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
    mark_named(&pool, owner, "a").await?;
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
        let outcome = match complete_turn_in_tx(&mut tx, owner, turn, at(5)).await {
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
    mark_named(&pool, owner, "b").await?;
    set_source_request(&pool, owner, machine, "b").await?;
    let (_conv_b, turn_b) = seed_command(&pool, owner, machine, "opencode", "b").await;
    let mut completion_tx = crate::db::begin(&pool).await?;
    let completion = complete_turn_in_tx(&mut completion_tx, owner, turn_b, at(2)).await?;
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
    mark_named(&pool, owner, "a").await?;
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
         values($1,$2,$3,$4,1,'deliver_input','{}'::jsonb,'pending')",
    )
    .bind(command)
    .bind(machine)
    .bind(conversation)
    .bind(execution)
    .execute(&pool)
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
