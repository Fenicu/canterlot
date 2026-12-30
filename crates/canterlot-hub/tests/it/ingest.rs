use canterlot_hub::{
    delivery::{
        dispatch::{DispatchOutcome, GateInputs, dispatch_next},
        submit::{ContentBlock, SubmitInput, SubmittedInput, submit_input},
    },
    executions,
    ingest::{Ingest, IngestError, IngestOutcome, JournalKind},
    model::{ExecutionState, HoldReason},
    testkit::{self, Seed},
};
use canterlot_proto::{limits::MAX_EVENT_BATCH_BYTES, worker::v1::*};
use chrono::Utc;
use serde_json::{Value, json};
use sha2::Digest as _;
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::cases::{Snapshot, restore, run_cases};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

async fn wait_for_lock(pool: &PgPool, query_prefix: &str, event: &str) -> TestResult {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar("select exists(select 1 from pg_stat_activity where datname = current_database() and query like $1 and wait_event_type = 'Lock' and wait_event = $2)")
                .bind(format!("{query_prefix}%")).bind(event).fetch_one(pool).await?;
            if waiting { return Ok::<_, sqlx::Error>(()); }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }).await??;
    Ok(())
}

async fn first_record_racing_credential_change(pool: PgPool, rotate: bool) -> TestResult {
    use canterlot_hub::machines;
    sqlx::query("create function pause_first_record() returns trigger language plpgsql as $$ begin perform pg_advisory_xact_lock(120501); return new; end $$")
        .execute(&pool).await?;
    sqlx::query("create trigger pause_first_record before insert on journal_cursors for each row execute function pause_first_record()")
        .execute(&pool).await?;
    let seed = testkit::seed(&pool).await;
    for _ in 0..50 {
        let machine = machines::add(&pool, seed.owner_id, "lock-order").await?;
        let id = machine.machine_id;
        let journal = Uuid::now_v7();
        let mut gate = pool.begin().await?;
        sqlx::query("select pg_advisory_xact_lock(120501)")
            .execute(&mut *gate)
            .await?;
        let ingest = Ingest::new(pool.clone());
        let record = tokio::spawn(async move {
            ingest
                .apply_batch(
                    id,
                    &sha2::Sha256::digest(machine.token.as_bytes()),
                    JournalKind::Cj,
                    &batch(journal, vec![stored(Uuid::now_v7())]),
                )
                .await
        });
        wait_for_lock(&pool, "insert into journal_cursors", "advisory").await?;
        let task_pool = pool.clone();
        let change = tokio::spawn(async move {
            if rotate {
                machines::rotate_token(&task_pool, id, false, false)
                    .await
                    .map(|token| token.is_some())
            } else {
                machines::revoke(&task_pool, id).await.map_err(Into::into)
            }
        });
        wait_for_lock(&pool, "update machine_credentials", "transactionid").await?;
        gate.commit().await?;
        let (record, change) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(record, change)
        })
        .await?;
        assert_eq!(record??, IngestOutcome::Committed { up_to_seq: 1 });
        assert!(change??);
        assert_eq!(cursor(&pool, journal).await, 1);
    }
    Ok(())
}

// Свой триггер на журнальных курсорах: отдельный тест, а не случай таблицы.
#[tokio::test]
async fn concurrent_revoke_and_first_record_has_no_deadlock() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    first_record_racing_credential_change(pool, false).await
}

// Свой триггер на журнальных курсорах: отдельный тест, а не случай таблицы.
#[tokio::test]
async fn concurrent_rotation_and_first_record_has_no_deadlock() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    first_record_racing_credential_change(pool, true).await
}

async fn rotated_session_cannot_ingest_before_session_close(pool: PgPool) -> TestResult {
    use canterlot_hub::machines;
    let seed = testkit::seed(&pool).await;
    let machine = machines::add(&pool, seed.owner_id, "rotated-session").await?;
    let new_token = machines::rotate_token(&pool, machine.machine_id, false, false)
        .await?
        .unwrap();
    assert_eq!(
        machines::verify(&pool, &new_token).await?,
        Some(machine.machine_id)
    );
    let journal = Uuid::now_v7();
    let records = batch(journal, vec![stored(Uuid::now_v7())]);
    let result = Ingest::new(pool.clone())
        .apply_batch(
            machine.machine_id,
            &sha2::Sha256::digest(machine.token.as_bytes()),
            JournalKind::Cj,
            &records,
        )
        .await;
    assert!(matches!(result, Err(IngestError::CredentialRevoked)));
    let count: i64 =
        sqlx::query_scalar("select count(*) from journal_cursors where journal_id = $1")
            .bind(journal)
            .fetch_one(&pool)
            .await?;
    assert_eq!(count, 0);
    assert_eq!(
        Ingest::new(pool.clone())
            .apply_batch(
                machine.machine_id,
                &sha2::Sha256::digest(new_token.as_bytes()),
                JournalKind::Cj,
                &records
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 1 }
    );
    Ok(())
}

async fn rotated_session_cannot_ingest_after_batch_check(pool: PgPool) -> TestResult {
    use canterlot_hub::machines;
    let seed = testkit::seed(&pool).await;
    let machine = machines::add(&pool, seed.owner_id, "rotation-after-check").await?;
    let id = machine.machine_id;
    let journal = Uuid::now_v7();
    let mut gate = pool.begin().await?;
    sqlx::query("lock table journal_cursors in access exclusive mode")
        .execute(&mut *gate)
        .await?;
    let ingest = Ingest::new(pool.clone());
    let record = tokio::spawn(async move {
        ingest
            .apply_batch(
                id,
                &sha2::Sha256::digest(machine.token.as_bytes()),
                JournalKind::Cj,
                &batch(journal, vec![stored(Uuid::now_v7())]),
            )
            .await
    });
    wait_for_lock(&pool, "select machine_id, kind, committed_seq", "relation").await?;
    machines::rotate_token(&pool, id, false, false)
        .await?
        .unwrap();
    gate.commit().await?;
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), record).await??;
    assert!(matches!(result, Err(IngestError::CredentialRevoked)));
    let count: i64 =
        sqlx::query_scalar("select count(*) from journal_cursors where journal_id = $1")
            .bind(journal)
            .fetch_one(&pool)
            .await?;
    assert_eq!(count, 0);
    Ok(())
}

async fn setup(pool: &PgPool) -> (Seed, executions::StartedExecution, SubmittedInput) {
    let seed = testkit::seed(pool).await;
    let (execution, input) = setup_for(pool, &seed).await;
    (seed, execution, input)
}

async fn setup_for(pool: &PgPool, seed: &Seed) -> (executions::StartedExecution, SubmittedInput) {
    let execution = executions::start(pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, execution.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    let input = submit_input(
        pool,
        SubmitInput {
            owner_id: seed.owner_id,
            conversation_id: seed.conversation_id,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text {
                text: "synthetic input".into(),
            }],
            received_at: Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        dispatch_next(
            pool,
            seed.conversation_id,
            GateInputs {
                machine_available: true,
                machine_reconciled: true,
                session_capabilities: vec!["pilot_v1".into()],
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap(),
        DispatchOutcome::Dispatched { attempt: 1, .. }
    ));
    (execution, input)
}

fn batch(journal_id: Uuid, bodies: Vec<record_body::Body>) -> JournalRecords {
    JournalRecords {
        journal_id: journal_id.to_string(),
        records: bodies
            .into_iter()
            .enumerate()
            .map(|(i, body)| JournalRecord {
                seq: i as u64 + 1,
                body: Some(RecordBody { body: Some(body) }),
            })
            .collect(),
    }
}

fn stored(command_id: Uuid) -> record_body::Body {
    record_body::Body::CommandStored(CommandStored {
        machine_time_ms: 0,
        command_id: command_id.to_string(),
        dispatch_attempt: 1,
    })
}

fn accepted(command_id: Uuid) -> record_body::Body {
    record_body::Body::InputAccepted(InputAccepted {
        machine_time_ms: 0,
        command_id: command_id.to_string(),
        dispatch_attempt: 1,
        fork_cut: None,
    })
}

async fn cursor(pool: &PgPool, journal_id: Uuid) -> i64 {
    sqlx::query_scalar("select committed_seq from journal_cursors where journal_id = $1")
        .bind(journal_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn snapshot(pool: &PgPool, input_id: Uuid) -> Value {
    sqlx::query_scalar(
        "select jsonb_build_object('input', to_jsonb(i), 'command', to_jsonb(c),
            'queue', to_jsonb(q), 'events', (select count(*) from events where conversation_id = i.conversation_id))
         from inputs i join commands c on c.id = i.command_id
         join queue_state q on q.conversation_id = i.conversation_id where i.id = $1",
    ).bind(input_id).fetch_one(pool).await.unwrap()
}

async fn stored_record_moves_input_on_machine(pool: PgPool) -> TestResult {
    let (seed, _, input) = setup(&pool).await;
    let journal = Uuid::now_v7();
    let outcome = Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &batch(journal, vec![stored(input.command_id)]),
        )
        .await?;
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 1 });
    let state = snapshot(&pool, input.input_id).await;
    assert_eq!(state["input"]["state"], "on_machine");
    assert_eq!(state["command"]["delivery_state"], "stored_on_machine");
    assert!(!state["command"]["stored_at"].is_null());
    assert_eq!(state["queue"]["run_slot"], "dispatching");
    assert_eq!(cursor(&pool, journal).await, 1);
    Ok(())
}

async fn duplicate_records_are_skipped_but_acked(pool: PgPool) -> TestResult {
    let (seed, _, input) = setup(&pool).await;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    let records = batch(journal, vec![stored(input.command_id)]);
    let first = ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &records,
        )
        .await?;
    let before = snapshot(&pool, input.input_id).await;
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &records
            )
            .await?,
        first
    );
    assert_eq!(first, IngestOutcome::Committed { up_to_seq: 1 });
    assert_eq!(snapshot(&pool, input.input_id).await, before);
    let transitions: i64 = sqlx::query_scalar(
        "select count(*) from events where kind = 'input_state_changed' and payload->>'cause' = 'stored' and conversation_id = $1",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(transitions, 1);
    assert_eq!(cursor(&pool, journal).await, 1);
    Ok(())
}

async fn gap_stops_before_the_hole(pool: PgPool) -> TestResult {
    let (seed, _, input) = setup(&pool).await;
    let journal = Uuid::now_v7();
    let mut records = batch(
        journal,
        vec![stored(input.command_id), accepted(input.command_id)],
    );
    records.records[1].seq = 3;
    let ingest = Ingest::new(pool.clone());
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Sj,
                &records
            )
            .await?,
        IngestOutcome::Gap {
            committed_seq: 1,
            got_seq: 3
        }
    );
    assert_eq!(cursor(&pool, journal).await, 1);
    assert_eq!(
        snapshot(&pool, input.input_id).await["input"]["state"],
        "on_machine"
    );
    records.records[1].seq = 2;
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Sj,
                &records
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    assert_eq!(
        snapshot(&pool, input.input_id).await["input"]["state"],
        "accepted"
    );
    Ok(())
}

async fn ack_never_exceeds_commit(pool: PgPool) -> TestResult {
    let (seed, execution, input) = setup(&pool).await;
    let journal = Uuid::now_v7();
    let mut records = batch(
        journal,
        vec![
            stored(input.command_id),
            accepted(input.command_id),
            stored(input.command_id),
            record_body::Body::RunFinished(RunFinished {
                execution_id: execution.execution_id.to_string(),
                input_command_id: input.command_id.to_string(),
                ..Default::default()
            }),
        ],
    );
    records.records[2].body = None;
    let ingest = Ingest::new(pool.clone());
    assert!(matches!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Sj,
                &records
            )
            .await,
        Err(IngestError::UnknownRecord)
    ));
    assert_eq!(cursor(&pool, journal).await, 2);
    let state = snapshot(&pool, input.input_id).await;
    assert_eq!(state["input"]["state"], "accepted");
    assert_eq!(state["queue"]["run_slot"], "running");
    let mut replay = records.clone();
    replay.records.truncate(2);
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Sj,
                &replay
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    assert_eq!(snapshot(&pool, input.input_id).await, state);
    records.records[2].body = Some(RecordBody::default());
    assert!(matches!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Sj,
                &records
            )
            .await,
        Err(IngestError::UnknownRecord)
    ));
    assert_eq!(cursor(&pool, journal).await, 2);
    assert_eq!(snapshot(&pool, input.input_id).await, state);
    Ok(())
}

async fn foreign_journal_is_rejected(pool: PgPool) -> TestResult {
    let (seed, _, input) = setup(&pool).await;
    let other = testkit::seed(&pool).await;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &batch(journal, vec![stored(input.command_id)]),
        )
        .await?;
    let before = snapshot(&pool, input.input_id).await;
    assert!(matches!(
        ingest
            .apply_batch(
                other.machine_id,
                &other.credential_digest(),
                JournalKind::Cj,
                &batch(journal, vec![accepted(input.command_id)])
            )
            .await,
        Err(IngestError::ForeignJournal)
    ));
    let owners: i64 =
        sqlx::query_scalar("select count(*) from journal_cursors where journal_id = $1")
            .bind(journal)
            .fetch_one(&pool)
            .await?;
    assert_eq!(owners, 1);
    assert_eq!(cursor(&pool, journal).await, 1);
    assert_eq!(snapshot(&pool, input.input_id).await, before);
    Ok(())
}

async fn rejected_start_fails_execution(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let execution =
        executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7()).await?;
    let journal = Uuid::now_v7();
    let outcome = Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &batch(
                journal,
                vec![record_body::Body::CommandRejected(CommandRejected {
                    command_id: execution.command_id.to_string(),
                    dispatch_attempt: 0,
                    reason: "resource_limit".into(),
                })],
            ),
        )
        .await?;
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 1 });
    let state: (String, String, String, bool) = sqlx::query_as(
        "select e.state, e.outcome, c.delivery_state, c.completed_at is not null
         from executions e join commands c on c.execution_id = e.id where c.id = $1",
    )
    .bind(execution.command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        state,
        (
            "failed".into(),
            "start_rejected".into(),
            "completed".into(),
            true
        )
    );
    assert_eq!(cursor(&pool, journal).await, 1);
    Ok(())
}

async fn start_failure_reaches_hub_as_outcome(pool: PgPool) -> TestResult {
    for reason in [
        "worktree_not_git",
        "worktree_base_unknown",
        "worktree_failed",
        // Команда ждала в очереди, пока песочница была в отчёте, а воркер её уже не нашёл.
        "codex_sandbox_unavailable",
    ] {
        let seed = testkit::seed(&pool).await;
        let execution =
            executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7()).await?;
        let outcome = Ingest::new(pool.clone())
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &batch(
                    Uuid::now_v7(),
                    vec![record_body::Body::CommandRejected(CommandRejected {
                        command_id: execution.command_id.to_string(),
                        dispatch_attempt: 0,
                        reason: reason.into(),
                    })],
                ),
            )
            .await?;
        assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 1 });
        let state: (String, String) = sqlx::query_as(
            "select e.state, e.outcome from executions e join commands c on c.execution_id = e.id where c.id = $1",
        )
        .bind(execution.command_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(state, ("failed".into(), reason.into()));
    }
    Ok(())
}

async fn dispatch_deferred_requeues(pool: PgPool) -> TestResult {
    let (seed, _, input) = setup(&pool).await;
    let journal = Uuid::now_v7();
    assert_eq!(
        Ingest::new(pool.clone())
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Sj,
                &batch(
                    journal,
                    vec![
                        stored(input.command_id),
                        record_body::Body::DispatchDeferred(InputDispatchDeferred {
                            command_id: input.command_id.to_string(),
                            dispatch_attempt: 1,
                            reason: "generation_closed".into(),
                        })
                    ]
                )
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let state = snapshot(&pool, input.input_id).await;
    assert_eq!(state["input"]["state"], "queued");
    assert_eq!(state["input"]["input_seq"], input.input_seq);
    assert_eq!(state["command"]["delivery_state"], "held");
    assert_eq!(state["queue"]["run_slot"], "free");
    assert_eq!(
        state["queue"]["hold_reasons"],
        json!([HoldReason::NoLiveExecution])
    );
    assert_eq!(cursor(&pool, journal).await, 2);
    Ok(())
}

async fn receipt_mapping_and_run_finished(pool: PgPool) -> TestResult {
    for (body, expected, cause) in [
        (
            "transmission_started",
            "transmitting",
            "transmission_started",
        ),
        (
            "acceptance_unconfirmed",
            "acceptance_unconfirmed",
            "acceptance_undetermined",
        ),
        ("cancel_won", "cancelled", "cancel_won"),
        ("cancel_lost", "on_machine", "cancel_lost"),
        ("input_withdrawn", "queued", "withdrawn"),
        ("input_rejected", "rejected", "explicit_rejection"),
        (
            "command_rejected",
            "rejected",
            "rejected_before_transmission",
        ),
        ("run_finished", "accepted", "accepted"),
    ] {
        let (seed, execution, input) = setup(&pool).await;
        let command_id = input.command_id.to_string();
        let dispatch_attempt = 1;
        let reason = "synthetic_reason".to_owned();
        let fact = match body {
            "transmission_started" => {
                record_body::Body::TransmissionStarted(InputTransmissionStarted {
                    machine_time_ms: 0,
                    command_id,
                    dispatch_attempt,
                })
            }
            "acceptance_unconfirmed" => {
                record_body::Body::AcceptanceUnconfirmed(InputAcceptanceUnconfirmed {
                    command_id,
                    dispatch_attempt,
                    reason,
                })
            }
            "cancel_won" => record_body::Body::CancelWon(InputCancelWon {
                command_id,
                dispatch_attempt,
            }),
            "cancel_lost" => {
                sqlx::query("update inputs set cancel_requested = true where id = $1")
                    .bind(input.input_id)
                    .execute(&pool)
                    .await?;
                record_body::Body::CancelLost(InputCancelLost {
                    command_id,
                    dispatch_attempt,
                    reason,
                })
            }
            "input_withdrawn" => record_body::Body::InputWithdrawn(InputWithdrawn {
                command_id,
                dispatch_attempt,
            }),
            "input_rejected" => record_body::Body::InputRejected(InputRejected {
                command_id,
                dispatch_attempt,
                reason,
            }),
            "command_rejected" => record_body::Body::CommandRejected(CommandRejected {
                command_id,
                dispatch_attempt,
                reason,
            }),
            "run_finished" => record_body::Body::RunFinished(RunFinished {
                execution_id: execution.execution_id.to_string(),
                input_command_id: command_id,
                ..Default::default()
            }),
            _ => unreachable!(),
        };
        let mut bodies = vec![stored(input.command_id)];
        if body == "run_finished" {
            bodies.push(accepted(input.command_id));
        }
        bodies.push(fact);
        let journal = Uuid::now_v7();
        let records = batch(journal, bodies);
        assert_eq!(
            Ingest::new(pool.clone())
                .apply_batch(
                    seed.machine_id,
                    &seed.credential_digest(),
                    JournalKind::Sj,
                    &records
                )
                .await?,
            IngestOutcome::Committed {
                up_to_seq: records.records.len() as u64
            }
        );
        let state = snapshot(&pool, input.input_id).await;
        assert_eq!(state["input"]["state"], expected, "{body}");
        assert_eq!(
            state["command"]["last_status"],
            if body == "cancel_lost" {
                "stored"
            } else {
                cause
            },
            "{body}"
        );
        if body == "run_finished" {
            assert_eq!(state["queue"]["run_slot"], "free");
        }
        if body == "cancel_lost" {
            assert_eq!(state["input"]["cancel_requested"], false);
        }
    }
    Ok(())
}

async fn execution_facts_and_unknown_command_receipts_are_consumed(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let execution =
        executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7()).await?;
    let fact = |state: &str| {
        record_body::Body::ExecutionState(canterlot_proto::worker::v1::ExecutionState {
            native_conversation_id: String::new(),
            execution_id: execution.execution_id.to_string(),
            generation: execution.generation as u64,
            state: state.into(),
            outcome: String::new(),
            fresh_fork: false,
            canonical_workdir: String::new(),
            canonical_source: String::new(),
            interrupted_git: None,
        })
    };
    let journal = Uuid::now_v7();
    let records = batch(
        journal,
        vec![
            fact("starting"),
            fact("running"),
            fact("created"),
            stored(Uuid::now_v7()),
            stored(Uuid::now_v7()),
            stored(Uuid::now_v7()),
            stored(Uuid::now_v7()),
            stored(Uuid::now_v7()),
            stored(Uuid::now_v7()),
        ],
    );
    assert_eq!(
        Ingest::new(pool.clone())
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Sj,
                &records
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 9 }
    );
    assert_eq!(cursor(&pool, journal).await, 9);
    let state: String = sqlx::query_scalar("select state from executions where id = $1")
        .bind(execution.execution_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "running");
    let diagnostic: Value = sqlx::query_scalar(
        "select payload from events where kind = 'execution_fact_rejected' and execution_id = $1",
    )
    .bind(execution.execution_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(diagnostic["from"], "running");
    assert_eq!(diagnostic["to"], "created");
    Ok(())
}

#[tokio::test]
async fn failed_record_rolls_back_effect_and_cursor() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, _, input) = setup(&pool).await;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    let records = batch(
        journal,
        vec![stored(input.command_id), accepted(input.command_id)],
    );
    sqlx::query("alter table events add constraint reject_acceptance check (kind <> 'input_state_changed' or payload->>'state' <> 'accepted') not valid")
        .execute(&pool).await?;
    let error = ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &records,
        )
        .await
        .unwrap_err();
    assert!(!format!("{error:?} {error}").contains("synthetic"));
    assert_eq!(cursor(&pool, journal).await, 1);
    let state = snapshot(&pool, input.input_id).await;
    assert_eq!(state["input"]["state"], "on_machine");
    assert_eq!(state["command"]["last_status"], "stored");
    sqlx::query("alter table events drop constraint reject_acceptance")
        .execute(&pool)
        .await?;
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Sj,
                &records
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    Ok(())
}

async fn limits_are_checked_before_any_record(pool: PgPool) -> TestResult {
    let (seed, _, input) = setup(&pool).await;
    let journal = Uuid::now_v7();
    let records = batch(
        journal,
        vec![
            stored(input.command_id),
            record_body::Body::BlockFinal(BlockFinal {
                text: "private_record_text".repeat(MAX_EVENT_BATCH_BYTES / 10),
                ..BlockFinal::default()
            }),
        ],
    );
    let before = snapshot(&pool, input.input_id).await;
    let error = Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &records,
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "batch_limit");
    assert!(!format!("{error:?} {error}").contains("private_record_text"));
    assert_eq!(snapshot(&pool, input.input_id).await, before);
    let count: i64 = sqlx::query_scalar("select count(*) from journal_cursors")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 0);
    Ok(())
}

async fn concurrent_registration_has_one_owner(pool: PgPool) -> TestResult {
    let first = testkit::seed(&pool).await;
    let second = testkit::seed(&pool).await;
    let journal = Uuid::now_v7();
    let records = batch(journal, vec![stored(Uuid::now_v7())]);
    let ingest = Ingest::new(pool.clone());
    let first_credential = first.credential_digest();
    let second_credential = second.credential_digest();
    let (a, b) = tokio::join!(
        ingest.apply_batch(
            first.machine_id,
            &first_credential,
            JournalKind::Cj,
            &records
        ),
        ingest.apply_batch(
            second.machine_id,
            &second_credential,
            JournalKind::Cj,
            &records
        ),
    );
    assert!(matches!(
        (a, b),
        (
            Ok(IngestOutcome::Committed { up_to_seq: 1 }),
            Err(IngestError::ForeignJournal)
        ) | (
            Err(IngestError::ForeignJournal),
            Ok(IngestOutcome::Committed { up_to_seq: 1 })
        )
    ));
    let owners: i64 =
        sqlx::query_scalar("select count(*) from journal_cursors where journal_id = $1")
            .bind(journal)
            .fetch_one(&pool)
            .await?;
    assert_eq!(owners, 1);
    Ok(())
}

async fn stale_and_unknown_receipts_are_consumed(pool: PgPool) -> TestResult {
    let (seed, _, input) = setup(&pool).await;
    let before = snapshot(&pool, input.input_id).await;
    let journal = Uuid::now_v7();
    let records = batch(
        journal,
        vec![
            record_body::Body::CommandStored(CommandStored {
                machine_time_ms: 0,
                command_id: input.command_id.to_string(),
                dispatch_attempt: 0,
            }),
            stored(Uuid::now_v7()),
        ],
    );
    assert_eq!(
        Ingest::new(pool.clone())
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &records
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    assert_eq!(cursor(&pool, journal).await, 2);
    assert_eq!(snapshot(&pool, input.input_id).await, before);
    Ok(())
}

async fn other_commands_are_stored_and_rejected(pool: PgPool) -> TestResult {
    let (seed, _, input) = setup(&pool).await;
    let command = Uuid::now_v7();
    sqlx::query("insert into commands (id, machine_id, conversation_id, kind, payload, delivery_state) values ($1, $2, $3, 'interrupt', '{}', 'pending')")
        .bind(command).bind(seed.machine_id).bind(seed.conversation_id).execute(&pool).await?;
    let before = snapshot(&pool, input.input_id).await;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    let stored = record_body::Body::CommandStored(CommandStored {
        machine_time_ms: 0,
        command_id: command.to_string(),
        dispatch_attempt: 0,
    });
    ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &batch(journal, vec![stored.clone()]),
        )
        .await?;
    let state: (String, bool) =
        sqlx::query_as("select delivery_state, stored_at is not null from commands where id = $1")
            .bind(command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(state, ("stored_on_machine".into(), true));
    let records = batch(
        journal,
        vec![
            stored.clone(),
            record_body::Body::CommandRejected(CommandRejected {
                command_id: command.to_string(),
                dispatch_attempt: 0,
                reason: "unsupported\0command".into(),
            }),
            stored,
        ],
    );
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &records
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    let state: (String, Value, bool) = sqlx::query_as(
        "select delivery_state, result, completed_at is not null from commands where id = $1",
    )
    .bind(command)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        state,
        (
            "completed".into(),
            json!({"rejected": "unsupportedcommand"}),
            true
        )
    );
    assert_eq!(snapshot(&pool, input.input_id).await, before);
    Ok(())
}

async fn cursor_is_locked_before_queue_state(pool: PgPool) -> TestResult {
    use std::time::Duration;
    use tokio::time::{sleep, timeout};

    let (seed, _, input) = setup(&pool).await;
    let journal = Uuid::now_v7();
    sqlx::query("insert into journal_cursors (machine_id, journal_id, kind) values ($1, $2, 'cj')")
        .bind(seed.machine_id)
        .bind(journal)
        .execute(&pool)
        .await?;
    let mut queue_lock = pool.begin().await?;
    sqlx::query("select conversation_id from queue_state where conversation_id = $1 for update")
        .bind(seed.conversation_id)
        .execute(&mut *queue_lock)
        .await?;
    let ingest = Ingest::new(pool.clone());
    let task = tokio::spawn(async move {
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &batch(journal, vec![stored(input.command_id)]),
            )
            .await
    });
    timeout(Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar("select exists(select 1 from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock' and query like 'select q.%queue_state%')")
                .fetch_one(&pool).await.unwrap();
            if waiting { break; }
            sleep(Duration::from_millis(10)).await;
        }
    }).await?;
    let error = sqlx::query(
        "select committed_seq from journal_cursors where journal_id = $1 for update nowait",
    )
    .bind(journal)
    .execute(&pool)
    .await
    .unwrap_err();
    assert_eq!(
        error
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref(),
        Some("55P03")
    );
    assert_eq!(cursor(&pool, journal).await, 0);
    queue_lock.commit().await?;
    assert_eq!(
        timeout(Duration::from_secs(2), task).await???,
        IngestOutcome::Committed { up_to_seq: 1 }
    );
    assert_eq!(cursor(&pool, journal).await, 1);
    Ok(())
}

async fn world(pool: &PgPool, conversation_id: Uuid) -> Value {
    sqlx::query_scalar(
        "select jsonb_build_object(
            'executions', (select coalesce(jsonb_agg(to_jsonb(e) order by e.id), '[]') from executions e where e.conversation_id = $1),
            'commands', (select coalesce(jsonb_agg(to_jsonb(c) order by c.id), '[]') from commands c where c.conversation_id = $1),
            'inputs', (select coalesce(jsonb_agg(to_jsonb(i) order by i.id), '[]') from inputs i where i.conversation_id = $1),
            'queue', (select to_jsonb(q) from queue_state q where q.conversation_id = $1),
            'events', (select count(*) from events where conversation_id = $1))",
    )
    .bind(conversation_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn execution_fact(execution_id: Uuid, generation: i64, state: &str) -> record_body::Body {
    record_body::Body::ExecutionState(canterlot_proto::worker::v1::ExecutionState {
        native_conversation_id: String::new(),
        execution_id: execution_id.to_string(),
        generation: generation as u64,
        state: state.into(),
        outcome: String::new(),
        fresh_fork: false,
        canonical_workdir: String::new(),
        canonical_source: String::new(),
        interrupted_git: None,
    })
}

async fn start_only(pool: &PgPool, seed: &Seed) -> executions::StartedExecution {
    executions::start(pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
        .await
        .unwrap()
}

async fn late_start_rejection_for_stopped_execution_is_consumed(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let execution = start_only(&pool, &seed).await;
    executions::set_state(
        &pool,
        execution.execution_id,
        ExecutionState::Stopped,
        Some("start_cancelled"),
        Uuid::now_v7(),
    )
    .await?;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    let records = batch(
        journal,
        vec![
            record_body::Body::CommandRejected(CommandRejected {
                command_id: execution.command_id.to_string(),
                dispatch_attempt: 0,
                reason: "resource_limit".into(),
            }),
            stored(Uuid::now_v7()),
        ],
    );
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &records
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    assert_eq!(cursor(&pool, journal).await, 2);
    let state: (String, String, String) = sqlx::query_as(
        "select e.state, e.outcome, c.delivery_state
         from executions e join commands c on c.execution_id = e.id where c.id = $1",
    )
    .bind(execution.command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        state,
        (
            "stopped".into(),
            "start_cancelled".into(),
            "completed".into()
        )
    );
    let diagnostic: Value = sqlx::query_scalar(
        "select payload from events where kind = 'execution_fact_rejected' and execution_id = $1",
    )
    .bind(execution.execution_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(diagnostic["from"], "stopped");
    assert_eq!(diagnostic["to"], "failed");
    assert_eq!(diagnostic["generation"], execution.generation);
    Ok(())
}

async fn start_rejection_for_completed_command_leaves_execution_untouched(
    pool: PgPool,
) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let execution = start_only(&pool, &seed).await;
    sqlx::query("update commands set delivery_state = 'completed', completed_at = now(), result = '{\"done\": true}' where id = $1")
        .bind(execution.command_id)
        .execute(&pool)
        .await?;
    let before = world(&pool, seed.conversation_id).await;
    let journal = Uuid::now_v7();
    let outcome = Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &batch(
                journal,
                vec![record_body::Body::CommandRejected(CommandRejected {
                    command_id: execution.command_id.to_string(),
                    dispatch_attempt: 0,
                    reason: "late".into(),
                })],
            ),
        )
        .await?;
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 1 });
    assert_eq!(world(&pool, seed.conversation_id).await, before);
    assert_eq!(cursor(&pool, journal).await, 1);
    Ok(())
}

async fn start_rejection_for_other_attempt_is_ignored(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let execution = start_only(&pool, &seed).await;
    let before = world(&pool, seed.conversation_id).await;
    let journal = Uuid::now_v7();
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &batch(
                journal,
                vec![record_body::Body::CommandRejected(CommandRejected {
                    command_id: execution.command_id.to_string(),
                    dispatch_attempt: 7,
                    reason: "stale".into(),
                })],
            ),
        )
        .await?;
    assert_eq!(world(&pool, seed.conversation_id).await, before);
    assert_eq!(cursor(&pool, journal).await, 1);
    Ok(())
}

async fn start_rejection_without_execution_or_queue_is_consumed(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let execution = start_only(&pool, &seed).await;
    sqlx::query("update commands set execution_id = null where id = $1")
        .bind(execution.command_id)
        .execute(&pool)
        .await?;
    let other = testkit::seed(&pool).await;
    let second = start_only(&pool, &other).await;
    sqlx::query("delete from queue_state where conversation_id = $1")
        .bind(other.conversation_id)
        .execute(&pool)
        .await?;
    let journal = Uuid::now_v7();
    let rejected = |command: Uuid| {
        record_body::Body::CommandRejected(CommandRejected {
            command_id: command.to_string(),
            dispatch_attempt: 0,
            reason: "resource_limit".into(),
        })
    };
    assert_eq!(
        Ingest::new(pool.clone())
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &batch(journal, vec![rejected(execution.command_id)]),
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 1 }
    );
    let state: String = sqlx::query_scalar("select delivery_state from commands where id = $1")
        .bind(execution.command_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "completed");
    let journal = Uuid::now_v7();
    assert_eq!(
        Ingest::new(pool.clone())
            .apply_batch(
                other.machine_id,
                &other.credential_digest(),
                JournalKind::Cj,
                &batch(journal, vec![rejected(second.command_id)]),
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 1 }
    );
    let state: (String, String) = sqlx::query_as(
        "select e.state, c.delivery_state from executions e join commands c on c.execution_id = e.id where c.id = $1",
    )
    .bind(second.command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(state, ("created".into(), "completed".into()));
    Ok(())
}

async fn unchanged_execution_state_emits_no_event(pool: PgPool) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let execution = start_only(&pool, &seed).await;
    let before = world(&pool, seed.conversation_id).await;
    let journal = Uuid::now_v7();
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &batch(
                journal,
                vec![execution_fact(
                    execution.execution_id,
                    execution.generation,
                    "created",
                )],
            ),
        )
        .await?;
    assert_eq!(world(&pool, seed.conversation_id).await, before);
    assert_eq!(cursor(&pool, journal).await, 1);
    Ok(())
}

async fn duplicates_are_skipped_without_locking_the_cursor(pool: PgPool) -> TestResult {
    use std::time::Duration;
    use tokio::time::timeout;

    let (seed, _, input) = setup(&pool).await;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    let records = batch(
        journal,
        vec![stored(input.command_id), accepted(input.command_id)],
    );
    ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &records,
        )
        .await?;
    let mut holder = pool.begin().await?;
    sqlx::query("select committed_seq from journal_cursors where journal_id = $1 for update")
        .bind(journal)
        .execute(&mut *holder)
        .await?;
    let replay = timeout(
        Duration::from_secs(2),
        ingest.apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &records,
        ),
    )
    .await??;
    assert_eq!(replay, IngestOutcome::Committed { up_to_seq: 2 });
    holder.rollback().await?;
    Ok(())
}

async fn seq_zero_is_an_invalid_record(pool: PgPool) -> TestResult {
    let (seed, _, input) = setup(&pool).await;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    let mut records = batch(journal, vec![stored(input.command_id)]);
    records.records[0].seq = 0;
    let before = snapshot(&pool, input.input_id).await;
    assert!(matches!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &records
            )
            .await,
        Err(IngestError::InvalidRecord)
    ));
    let mut with_valid_first = batch(
        journal,
        vec![stored(input.command_id), accepted(input.command_id)],
    );
    with_valid_first.records[1].seq = 0;
    assert!(matches!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &with_valid_first
            )
            .await,
        Err(IngestError::InvalidRecord)
    ));
    let cursors: i64 = sqlx::query_scalar("select count(*) from journal_cursors")
        .fetch_one(&pool)
        .await?;
    assert_eq!(cursors, 0);
    assert_eq!(snapshot(&pool, input.input_id).await, before);
    Ok(())
}

async fn cursor_row_exists_only_after_the_first_record_is_applied(pool: PgPool) -> TestResult {
    let (seed, _, input) = setup(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let count = |journal: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "select count(*) from journal_cursors where journal_id = $1",
            )
            .bind(journal)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let gapped = Uuid::now_v7();
    let mut records = batch(gapped, vec![stored(input.command_id)]);
    records.records[0].seq = 2;
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &records
            )
            .await?,
        IngestOutcome::Gap {
            committed_seq: 0,
            got_seq: 2
        }
    );
    assert_eq!(count(gapped).await, 0);
    let unknown = Uuid::now_v7();
    let mut records = batch(unknown, vec![stored(input.command_id)]);
    records.records[0].body = None;
    assert!(matches!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &records
            )
            .await,
        Err(IngestError::UnknownRecord)
    ));
    assert_eq!(count(unknown).await, 0);
    let empty = batch(Uuid::now_v7(), vec![]);
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &empty
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 0 }
    );
    let applied = Uuid::now_v7();
    ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &batch(applied, vec![stored(input.command_id)]),
        )
        .await?;
    assert_eq!(count(applied).await, 1);
    Ok(())
}

async fn journal_id_has_a_single_owner_in_the_schema(pool: PgPool) -> TestResult {
    let first = testkit::seed(&pool).await;
    let second = testkit::seed(&pool).await;
    let journal = Uuid::now_v7();
    let insert = |machine: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "insert into journal_cursors (machine_id, journal_id, kind) values ($1, $2, 'cj')",
            )
            .bind(machine)
            .bind(journal)
            .execute(&pool)
            .await
        }
    };
    insert(first.machine_id).await?;
    let error = insert(second.machine_id).await.unwrap_err();
    assert_eq!(
        error
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref(),
        Some("23505")
    );
    Ok(())
}

async fn ignored_records_are_counted_per_ingest(pool: PgPool) -> TestResult {
    let (seed, execution, _) = setup(&pool).await;
    let block_id = Uuid::now_v7().to_string();
    let records = batch(
        Uuid::now_v7(),
        vec![
            opened(&execution),
            record_body::Body::BlockStarted(BlockStarted {
                block_id: block_id.clone(),
                rev: 0,
                kind: "text".into(),
                ..Default::default()
            }),
            record_body::Body::BlockDelta(BlockDelta {
                block_id: block_id.clone(),
                base_rev: 0,
                rev: 0,
                append: "ignored".into(),
            }),
            record_body::Body::BlockDelta(BlockDelta {
                block_id,
                base_rev: 0,
                rev: 0,
                append: "ignored".into(),
            }),
        ],
    );
    let first = Ingest::new(pool.clone());
    let second = Ingest::new(pool.clone());
    first
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &records,
        )
        .await?;
    assert_eq!(first.ignored_record_count(), 2);
    assert_eq!(second.ignored_record_count(), 0);
    first
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &records,
        )
        .await?;
    assert_eq!(first.ignored_record_count(), 2);
    Ok(())
}

struct Foreign {
    seed: Seed,
    execution: executions::StartedExecution,
    input: Option<SubmittedInput>,
}

#[derive(Clone, Copy)]
enum Stage {
    Created,
    Dispatched,
    Running,
}

async fn foreign_world(pool: &PgPool, stage: Stage) -> Foreign {
    let seed = testkit::seed(pool).await;
    if matches!(stage, Stage::Created) {
        let execution = start_only(pool, &seed).await;
        return Foreign {
            seed,
            execution,
            input: None,
        };
    }
    let (execution, input) = setup_for(pool, &seed).await;
    if matches!(stage, Stage::Running) {
        let own = batch(
            Uuid::now_v7(),
            vec![stored(input.command_id), accepted(input.command_id)],
        );
        Ingest::new(pool.clone())
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Sj,
                &own,
            )
            .await
            .unwrap();
    }
    Foreign {
        seed,
        execution,
        input: Some(input),
    }
}

async fn assert_isolated(
    pool: &PgPool,
    stage: Stage,
    name: &str,
    body: impl Fn(&Foreign) -> Vec<record_body::Body>,
) {
    let victim = foreign_world(pool, stage).await;
    let attacker = testkit::seed(pool).await;
    let before = world(pool, victim.seed.conversation_id).await;
    let journal = Uuid::now_v7();
    let mut bodies = body(&victim);
    bodies.push(stored(Uuid::now_v7()));
    let count = bodies.len() as u64;
    let outcome = Ingest::new(pool.clone())
        .apply_batch(
            attacker.machine_id,
            &attacker.credential_digest(),
            JournalKind::Sj,
            &batch(journal, bodies),
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        IngestOutcome::Committed { up_to_seq: count },
        "{name}"
    );
    assert_eq!(cursor(pool, journal).await, count as i64, "{name}");
    assert_eq!(
        world(pool, victim.seed.conversation_id).await,
        before,
        "{name} affected another machine"
    );
}

async fn records_of_one_machine_never_affect_another_machine(pool: PgPool) -> TestResult {
    let start = |v: &Foreign| v.execution.command_id.to_string();
    let input = |v: &Foreign| v.input.as_ref().unwrap().command_id.to_string();
    assert_isolated(
        &pool,
        Stage::Created,
        "command_stored(start_execution)",
        |v| {
            vec![record_body::Body::CommandStored(CommandStored {
                machine_time_ms: 0,
                command_id: start(v),
                dispatch_attempt: 0,
            })]
        },
    )
    .await;
    assert_isolated(
        &pool,
        Stage::Created,
        "command_rejected(start_execution)",
        |v| {
            vec![record_body::Body::CommandRejected(CommandRejected {
                command_id: start(v),
                dispatch_attempt: 0,
                reason: "resource_limit".into(),
            })]
        },
    )
    .await;
    assert_isolated(
        &pool,
        Stage::Dispatched,
        "command_stored(deliver_input)",
        |v| vec![stored(v.input.as_ref().unwrap().command_id)],
    )
    .await;
    assert_isolated(
        &pool,
        Stage::Dispatched,
        "command_rejected(deliver_input)",
        |v| {
            vec![record_body::Body::CommandRejected(CommandRejected {
                command_id: input(v),
                dispatch_attempt: 1,
                reason: "resource_limit".into(),
            })]
        },
    )
    .await;
    assert_isolated(&pool, Stage::Dispatched, "dispatch_deferred", |v| {
        vec![record_body::Body::DispatchDeferred(InputDispatchDeferred {
            command_id: input(v),
            dispatch_attempt: 1,
            reason: "generation_closed".into(),
        })]
    })
    .await;
    assert_isolated(&pool, Stage::Dispatched, "input_accepted", |v| {
        vec![accepted(v.input.as_ref().unwrap().command_id)]
    })
    .await;
    assert_isolated(&pool, Stage::Dispatched, "input_rejected", |v| {
        vec![record_body::Body::InputRejected(InputRejected {
            command_id: input(v),
            dispatch_attempt: 1,
            reason: "refused".into(),
        })]
    })
    .await;
    assert_isolated(&pool, Stage::Running, "run_finished", |v| {
        vec![record_body::Body::RunFinished(RunFinished {
            execution_id: v.execution.execution_id.to_string(),
            input_command_id: input(v),
            ..Default::default()
        })]
    })
    .await;
    assert_isolated(&pool, Stage::Running, "execution_state", |v| {
        vec![execution_fact(
            v.execution.execution_id,
            v.execution.generation,
            "stopping",
        )]
    })
    .await;
    Ok(())
}

/// Сверка `Resume` не оставляет ложных расхождений: номера, выданные уже после
/// продолжения, выше курсора хаба на момент отчёта, и их повтор — обычная доставка.
async fn a_replay_after_a_resume_is_not_a_mismatch(pool: PgPool) -> TestResult {
    let (seed, _, input) = setup(&pool).await;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &batch(journal, vec![stored(input.command_id)]),
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 1 }
    );
    // Потерянный хвост сверен как `Resume`: точка обрезки и курсор хаба совпали на 1.
    sqlx::query(
        "insert into journal_losses (journal_id, machine_id, last_intact_seq, committed_seq)
         values ($1, $2, 1, 1)",
    )
    .bind(journal)
    .bind(seed.machine_id)
    .execute(&pool)
    .await?;
    let later = batch(
        journal,
        vec![stored(input.command_id), stored(input.command_id)],
    );
    let later = JournalRecords {
        journal_id: later.journal_id,
        records: later
            .records
            .into_iter()
            .enumerate()
            .map(|(index, mut record)| {
                record.seq = index as u64 + 2;
                record
            })
            .collect(),
    };
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &later,
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    // Потерянный ACK: те же записи 2 и 3 пришли снова.
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &later,
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    let mismatches: i64 =
        sqlx::query_scalar("select count(*) from events where kind = 'journal_record_mismatch'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(mismatches, 0);
    Ok(())
}

/// Терминальное исполнение снимает стоп своего `SJ`: предупреждение на экране машины
/// не должно висеть после конца исполнения.
async fn a_terminal_execution_clears_its_sj_journal_stop(pool: PgPool) -> TestResult {
    let (seed, execution, _) = setup(&pool).await;
    let journal = Uuid::now_v7();
    sqlx::query(
        "insert into journal_cursors (machine_id, journal_id, kind, committed_seq, execution_id)
         values ($1, $2, 'sj', 0, $3)",
    )
    .bind(seed.machine_id)
    .bind(journal)
    .bind(execution.execution_id)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into journal_stops (journal_id, machine_id, kind, seq, reason)
         values ($1, $2, 'sj', 1, 'storage_lost_data')",
    )
    .bind(journal)
    .bind(seed.machine_id)
    .execute(&pool)
    .await?;
    let mut terminal = execution_fact(execution.execution_id, execution.generation, "failed");
    if let record_body::Body::ExecutionState(fact) = &mut terminal {
        fact.outcome = "supervisor_died".into();
    }
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &batch(Uuid::now_v7(), vec![terminal]),
        )
        .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from journal_stops where journal_id = $1")
            .bind(journal)
            .fetch_one(&pool)
            .await?,
        0
    );
    assert!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from events where kind = 'machine_journal_stops_changed'
               and payload->>'machine_id' = $1",
        )
        .bind(seed.machine_id.to_string())
        .fetch_one(&pool)
        .await?
            >= 1
    );
    Ok(())
}

async fn latest_record_replays_compare_committed_body_digest(pool: PgPool) -> TestResult {
    use prost::Message;
    use sha2::{Digest, Sha256};

    let (seed, _, input) = setup(&pool).await;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    let original = batch(journal, vec![stored(input.command_id)]);
    let expected = IngestOutcome::Committed { up_to_seq: 1 };
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &original
            )
            .await?,
        expected
    );
    let digest: Vec<u8> =
        sqlx::query_scalar("select last_record_digest from journal_cursors where journal_id = $1")
            .bind(journal)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        digest,
        Sha256::digest(original.records[0].body.as_ref().unwrap().encode_to_vec()).to_vec()
    );
    let before: i64 = sqlx::query_scalar("select count(*) from events")
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &original
            )
            .await?,
        expected
    );
    let after: i64 = sqlx::query_scalar("select count(*) from events")
        .fetch_one(&pool)
        .await?;
    assert_eq!(before, after);
    let different = batch(journal, vec![accepted(input.command_id)]);
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &different
            )
            .await?,
        expected
    );
    let diagnostics: Vec<Value> =
        sqlx::query_scalar("select payload from events where kind = 'journal_record_mismatch'")
            .fetch_all(&pool)
            .await?;
    assert_eq!(diagnostics, vec![json!({"journal_id": journal, "seq": 1})]);
    assert_eq!(cursor(&pool, journal).await, 1);
    let state: String = sqlx::query_scalar("select state from inputs where id = $1")
        .bind(input.input_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "on_machine");
    let retained: Vec<u8> =
        sqlx::query_scalar("select last_record_digest from journal_cursors where journal_id = $1")
            .bind(journal)
            .fetch_one(&pool)
            .await?;
    assert_eq!(retained, digest);
    Ok(())
}

// Переиспользованный потерянный номер — это потеря, даже если он не последний:
// digest хабу известен только у последней записи, а точка обрезки — у всех.
async fn every_reused_committed_number_records_a_mismatch(pool: PgPool) -> TestResult {
    let (seed, _, input) = setup(&pool).await;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    let first = batch(
        journal,
        vec![
            stored(input.command_id),
            stored(input.command_id),
            stored(input.command_id),
        ],
    );
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &first
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    // Хранилище машины потеряло хвост после записи 1: номера 2 и 3 выше точки обрезки,
    // а курсор хаба на момент отчёта был 3.
    sqlx::query(
        "insert into journal_losses (journal_id, machine_id, last_intact_seq, committed_seq)
         values ($1, $2, 1, 3)",
    )
    .bind(journal)
    .bind(seed.machine_id)
    .execute(&pool)
    .await?;
    // Другие записи с теми же номерами 2 и 3: последняя отличается digest, вторая —
    // нет, и раньше она пропускалась без события.
    let reused = JournalRecords {
        journal_id: journal.to_string(),
        records: vec![
            JournalRecord {
                seq: 2,
                body: Some(RecordBody {
                    body: Some(accepted(input.command_id)),
                }),
            },
            JournalRecord {
                seq: 3,
                body: Some(RecordBody {
                    body: Some(accepted(input.command_id)),
                }),
            },
        ],
    };
    assert_eq!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &reused
            )
            .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    let diagnostics: Vec<Value> = sqlx::query_scalar(
        "select payload from events where kind = 'journal_record_mismatch'
         order by (payload->>'seq')::bigint",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        diagnostics,
        vec![
            json!({"journal_id": journal, "seq": 2}),
            json!({"journal_id": journal, "seq": 3}),
        ]
    );
    assert_eq!(cursor(&pool, journal).await, 3);
    Ok(())
}

fn opened(execution: &executions::StartedExecution) -> record_body::Body {
    record_body::Body::JournalOpened(JournalOpened {
        execution_id: execution.execution_id.to_string(),
        generation: execution.generation as u64,
        supervisor_protocol_version: 1,
    })
}

async fn control_command(
    pool: &PgPool,
    seed: &Seed,
    execution: &executions::StartedExecution,
    kind: &str,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("insert into commands (id, machine_id, conversation_id, execution_id, execution_generation, kind, payload, delivery_state) values ($1, $2, $3, $4, $5, $6, '{}', 'pending')")
        .bind(id).bind(seed.machine_id).bind(seed.conversation_id).bind(execution.execution_id).bind(execution.generation).bind(kind).execute(pool).await.unwrap();
    id
}
async fn command_result(pool: &PgPool, id: Uuid) -> (String, Option<String>, Option<Value>) {
    sqlx::query_as("select delivery_state, last_status, result from commands where id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn sj_batch_for_foreign_execution_is_rejected(pool: PgPool) -> TestResult {
    let (victim, execution, _) = setup(&pool).await;
    let attacker = testkit::seed(&pool).await;
    let journal = Uuid::now_v7();
    let before = world(&pool, victim.conversation_id).await;
    let result = Ingest::new(pool.clone())
        .apply_batch(
            attacker.machine_id,
            &attacker.credential_digest(),
            JournalKind::Sj,
            &batch(journal, vec![opened(&execution)]),
        )
        .await;
    assert_eq!(result.unwrap_err().to_string(), "foreign_execution");
    assert_eq!(world(&pool, victim.conversation_id).await, before);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from journal_cursors where journal_id = $1")
            .bind(journal)
            .fetch_one(&pool)
            .await?,
        0
    );
    let mut wrong_generation = opened(&execution);
    if let record_body::Body::JournalOpened(fact) = &mut wrong_generation {
        fact.generation += 1;
    }
    let result = Ingest::new(pool.clone())
        .apply_batch(
            victim.machine_id,
            &victim.credential_digest(),
            JournalKind::Sj,
            &batch(journal, vec![wrong_generation]),
        )
        .await;
    assert_eq!(result.unwrap_err().to_string(), "foreign_execution");
    Ok(())
}

async fn sj_record_before_journal_opened_is_invalid(pool: PgPool) -> TestResult {
    let (seed, execution, _) = setup(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let facts = vec![
        record_body::Body::BlockStarted(BlockStarted {
            block_id: Uuid::now_v7().to_string(),
            kind: "text".into(),
            ..Default::default()
        }),
        record_body::Body::BlockDelta(BlockDelta {
            block_id: Uuid::now_v7().to_string(),
            rev: 1,
            ..Default::default()
        }),
        record_body::Body::BlockFinal(BlockFinal {
            block_id: Uuid::now_v7().to_string(),
            ..Default::default()
        }),
        record_body::Body::BlockIncomplete(BlockIncomplete {
            block_id: Uuid::now_v7().to_string(),
            ..Default::default()
        }),
        record_body::Body::PhaseChanged(PhaseChanged {
            execution_id: execution.execution_id.to_string(),
            phase: "idle".into(),
            ..Default::default()
        }),
        record_body::Body::JournalClosed(JournalClosed {
            execution_id: execution.execution_id.to_string(),
            generation: execution.generation as u64,
            reason: "normal_exit".into(),
        }),
    ];
    for kind in [JournalKind::Sj, JournalKind::Cj] {
        for fact in &facts {
            let result = ingest
                .apply_batch(
                    seed.machine_id,
                    &seed.credential_digest(),
                    kind,
                    &batch(Uuid::now_v7(), vec![fact.clone()]),
                )
                .await;
            assert!(matches!(result, Err(IngestError::InvalidRecord)));
        }
    }
    assert!(matches!(
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Cj,
                &batch(Uuid::now_v7(), vec![opened(&execution)])
            )
            .await,
        Err(IngestError::InvalidRecord)
    ));
    let journal = Uuid::now_v7();
    let result = ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(journal, vec![stored(Uuid::now_v7()), opened(&execution)]),
        )
        .await;
    assert!(matches!(result, Err(IngestError::InvalidRecord)));
    assert_eq!(cursor(&pool, journal).await, 1);
    Ok(())
}

async fn phase_changed_updates_execution_phase(pool: PgPool) -> TestResult {
    let (seed, execution, _) = setup(&pool).await;
    let journal = Uuid::now_v7();
    let before = Utc::now();
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                journal,
                vec![
                    opened(&execution),
                    record_body::Body::PhaseChanged(PhaseChanged {
                        execution_id: execution.execution_id.to_string(),
                        phase: "awaiting_input".into(),
                        ..Default::default()
                    }),
                ],
            ),
        )
        .await?;
    let row: (String, chrono::DateTime<Utc>) =
        sqlx::query_as("select phase, phase_at from executions where id = $1")
            .bind(execution.execution_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(row.0, "awaiting_input");
    assert!(row.1 >= before);
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>(
            "select execution_id from journal_cursors where journal_id = $1"
        )
        .bind(journal)
        .fetch_one(&pool)
        .await?,
        execution.execution_id
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from events where execution_id = $1 and kind = 'phase_changed'"
        )
        .bind(execution.execution_id)
        .fetch_one(&pool)
        .await?,
        1
    );
    Ok(())
}

async fn phase_retry_reaches_the_event_the_phase_detail_and_the_activity_evidence(
    pool: PgPool,
) -> TestResult {
    use canterlot_hub::activity::{self, Evidence, Thresholds};
    let (seed, execution, _) = setup(&pool).await;
    let journal = Uuid::now_v7();
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                journal,
                vec![
                    opened(&execution),
                    record_body::Body::PhaseChanged(PhaseChanged {
                        execution_id: execution.execution_id.to_string(),
                        phase: "generating".into(),
                        summary: "retry 2/10".into(),
                        retry: Some(RetryInfo {
                            attempt: 2,
                            max_retries: 10,
                            delay_ms: 8000,
                            http_status: 529,
                            // Хаб не доверяет воркеру: неизвестная категория становится unknown.
                            category: "Rate limit: sk-secret".into(),
                            no_response_waited_ms: 185_000,
                        }),
                        ..Default::default()
                    }),
                ],
            ),
        )
        .await?;
    let expected = json!({"attempt":2,"max_retries":10,"delay_ms":8000,"http_status":529,
        "category":"unknown","no_response_waited_ms":185000});
    let payload: Value = sqlx::query_scalar(
        "select payload from events where execution_id = $1 and kind = 'phase_changed'",
    )
    .bind(execution.execution_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(payload["summary"], "retry 2/10");
    assert_eq!(payload["retry"], expected);
    let detail: Value = sqlx::query_scalar("select phase_detail from executions where id = $1")
        .bind(execution.execution_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(detail["retry"], expected);

    let mut conn = pool.acquire().await?;
    let inputs = activity::load_inputs(
        &mut conn,
        seed.conversation_id,
        Utc::now(),
        std::time::Duration::from_secs(60),
    )
    .await?;
    let t = Thresholds {
        stalled_generating: std::time::Duration::from_secs(1800),
        stalled_tool: std::time::Duration::from_secs(1800),
        hung_generating: std::time::Duration::from_secs(600),
        hung_rescue: canterlot_hub::config::HungRescue::Auto,
        idle_quiet: std::time::Duration::from_secs(5),
        idle_background_max: std::time::Duration::from_secs(15 * 60),
    };
    let Evidence::Working { retry, .. } = activity::compute(&inputs, &t).evidence else {
        panic!("working evidence");
    };
    assert_eq!(serde_json::to_value(retry.unwrap())?, expected);
    Ok(())
}

async fn phase_without_retry_has_no_retry_key(pool: PgPool) -> TestResult {
    let (seed, execution, _) = setup(&pool).await;
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![
                    opened(&execution),
                    record_body::Body::PhaseChanged(PhaseChanged {
                        execution_id: execution.execution_id.to_string(),
                        phase: "generating".into(),
                        ..Default::default()
                    }),
                ],
            ),
        )
        .await?;
    let payload: Value = sqlx::query_scalar(
        "select payload from events where execution_id = $1 and kind = 'phase_changed'",
    )
    .bind(execution.execution_id)
    .fetch_one(&pool)
    .await?;
    assert!(payload.get("retry").is_none(), "{payload}");
    Ok(())
}

async fn execution_running_completes_start_command_and_records_native_id(
    pool: PgPool,
) -> TestResult {
    let seed = testkit::seed(&pool).await;
    let execution = start_only(&pool, &seed).await;
    let mut running = execution_fact(execution.execution_id, execution.generation, "running");
    if let record_body::Body::ExecutionState(fact) = &mut running {
        fact.native_conversation_id = "native-id".into();
    }
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![
                    opened(&execution),
                    execution_fact(execution.execution_id, execution.generation, "starting"),
                    running,
                ],
            ),
        )
        .await?;
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "select native_conversation_id from executions where id = $1"
        )
        .bind(execution.execution_id)
        .fetch_one(&pool)
        .await?,
        "native-id"
    );
    let command = command_result(&pool, execution.command_id).await;
    assert_eq!(command.0, "completed");
    assert_eq!(command.2, Some(json!({"started": true})));
    Ok(())
}

#[tokio::test]
async fn execution_running_with_invalid_outcome_does_not_complete_start() -> TestResult {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let execution = start_only(&pool, &seed).await;
    let mut invalid = execution_fact(execution.execution_id, execution.generation, "running");
    if let record_body::Body::ExecutionState(fact) = &mut invalid {
        fact.outcome = "invalid_outcome".into();
    }
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![
                    execution_fact(execution.execution_id, execution.generation, "starting"),
                    invalid,
                ],
            ),
        )
        .await?;
    let state: String = sqlx::query_scalar("select state from executions where id=$1")
        .bind(execution.execution_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "starting");
    let command = command_result(&pool, execution.command_id).await;
    assert_eq!(command.0, "pending");
    assert!(command.2.is_none());
    let running_events: i64 = sqlx::query_scalar(
        "select count(*) from events where execution_id=$1 and kind='execution_state_changed'
            and payload->>'state'='running'",
    )
    .bind(execution.execution_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(running_events, 0);
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![execution_fact(
                    execution.execution_id,
                    execution.generation,
                    "running",
                )],
            ),
        )
        .await?;
    let command = command_result(&pool, execution.command_id).await;
    assert_eq!(command.0, "completed");
    assert_eq!(command.2, Some(json!({"started": true})));
    Ok(())
}

async fn terminal_execution_completes_stop_and_interrupt_commands(pool: PgPool) -> TestResult {
    for (state, outcome) in [("stopped", "normal_exit"), ("failed", "crashed")] {
        let (seed, execution, _) = setup(&pool).await;
        let stop = control_command(&pool, &seed, &execution, "stop_execution").await;
        let stop2 = control_command(&pool, &seed, &execution, "stop_execution").await;
        let interrupt = control_command(&pool, &seed, &execution, "interrupt").await;
        let completed = control_command(&pool, &seed, &execution, "stop_execution").await;
        sqlx::query("update commands set delivery_state = 'completed', result = '{\"prior\":true}' where id = $1").bind(completed).execute(&pool).await?;
        let mut terminal = execution_fact(execution.execution_id, execution.generation, state);
        if let record_body::Body::ExecutionState(fact) = &mut terminal {
            fact.outcome = outcome.into();
        }
        Ingest::new(pool.clone())
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Sj,
                &batch(
                    Uuid::now_v7(),
                    vec![
                        opened(&execution),
                        execution_fact(execution.execution_id, execution.generation, "stopping"),
                        terminal,
                    ],
                ),
            )
            .await?;
        for id in [stop, stop2] {
            let result = command_result(&pool, id).await;
            assert_eq!(result.0, "completed");
            assert_eq!(result.2, Some(json!({"outcome": outcome})));
        }
        let result = command_result(&pool, interrupt).await;
        assert_eq!(result.0, "completed");
        assert_eq!(result.1.as_deref(), Some("superseded"));
        assert_eq!(
            command_result(&pool, completed).await.2,
            Some(json!({"prior":true}))
        );
    }
    Ok(())
}

async fn interrupt_statuses_complete_command_on_terminal_status(pool: PgPool) -> TestResult {
    let (seed, execution, _) = setup(&pool).await;
    let ingest = Ingest::new(pool.clone());
    for (terminal, name) in [
        (InterruptState::Completed, "completed"),
        (InterruptState::NotApplicable, "not_applicable"),
        (InterruptState::Superseded, "superseded"),
        (InterruptState::RejectedStale, "rejected_stale"),
    ] {
        let command = control_command(&pool, &seed, &execution, "interrupt").await;
        let journal = Uuid::now_v7();
        for (index, status) in [
            InterruptState::SentToAgent,
            InterruptState::Acknowledged,
            terminal,
        ]
        .into_iter()
        .enumerate()
        {
            let mut records = batch(
                journal,
                vec![record_body::Body::InterruptStatus(InterruptStatus {
                    command_id: command.to_string(),
                    dispatch_attempt: 0,
                    state: status.into(),
                })],
            );
            records.records[0].seq = index as u64 + 1;
            ingest
                .apply_batch(
                    seed.machine_id,
                    &seed.credential_digest(),
                    JournalKind::Sj,
                    &records,
                )
                .await?;
            let result = command_result(&pool, command).await;
            assert_eq!(result.0, if index == 2 { "completed" } else { "pending" });
            assert_eq!(
                result.1.as_deref(),
                Some(if index == 0 {
                    "sent_to_agent"
                } else if index == 1 {
                    "acknowledged"
                } else {
                    name
                })
            );
        }
        assert_eq!(sqlx::query_scalar::<_, i64>("select count(*) from events where kind = 'interrupt_state_changed' and payload->>'command_id' = $1").bind(command.to_string()).fetch_one(&pool).await?, 3);
    }
    Ok(())
}

async fn withdraw_refused_completes_withdraw_command(pool: PgPool) -> TestResult {
    let (seed, execution, input) = setup(&pool).await;
    let withdraw = control_command(&pool, &seed, &execution, "withdraw_input").await;
    sqlx::query("update commands set target_command_id = $2 where id = $1")
        .bind(withdraw)
        .bind(input.command_id)
        .execute(&pool)
        .await?;
    let before = snapshot(&pool, input.input_id).await;
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![record_body::Body::WithdrawRefused(WithdrawRefused {
                    command_id: withdraw.to_string(),
                    dispatch_attempt: 0,
                    reason: "already_transmitting".into(),
                })],
            ),
        )
        .await?;
    let result = command_result(&pool, withdraw).await;
    assert_eq!(result.0, "completed");
    assert_eq!(result.2, Some(json!({"refused": "already_transmitting"})));
    assert_eq!(snapshot(&pool, input.input_id).await, before);
    Ok(())
}

async fn issued_withdrawal(
    pool: &PgPool,
    seed: &Seed,
    execution: &executions::StartedExecution,
    target: Uuid,
    target_attempt: i32,
) -> Uuid {
    let withdrawal = control_command(pool, seed, execution, "withdraw_input").await;
    sqlx::query(
        "update commands set target_command_id = $2, dispatch_claimed_at = now(),
            payload = jsonb_build_object('target_command_id', $2::uuid, 'target_dispatch_attempt', $3::int)
         where id = $1",
    )
    .bind(withdrawal)
    .bind(target)
    .bind(target_attempt)
    .execute(pool)
    .await
    .unwrap();
    withdrawal
}

fn withdrawal_refusal(command: Uuid, dispatch_attempt: u32, reason: &str) -> record_body::Body {
    record_body::Body::WithdrawRefused(WithdrawRefused {
        command_id: command.to_string(),
        dispatch_attempt,
        reason: reason.into(),
    })
}

async fn assert_target_withdrawal_refusal(kind: JournalKind) -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, execution, input) = setup(&pool).await;
    let attacker = testkit::seed(&pool).await;
    sqlx::query("update commands set dispatch_attempt = 3 where id = $1")
        .bind(input.command_id)
        .execute(&pool)
        .await?;
    let withdraw = issued_withdrawal(&pool, &seed, &execution, input.command_id, 3).await;
    let outdated = issued_withdrawal(&pool, &seed, &execution, input.command_id, 2).await;
    let future = issued_withdrawal(&pool, &seed, &execution, input.command_id, 4).await;
    let before_input = snapshot(&pool, input.input_id).await;
    let before_delivery = command_result(&pool, input.command_id).await;
    let ingest = Ingest::new(pool.clone());
    let refused = |dispatch_attempt, reason| {
        let refusal = withdrawal_refusal(input.command_id, dispatch_attempt, reason);
        let bodies = if kind == JournalKind::Sj {
            vec![opened(&execution), refusal]
        } else {
            vec![refusal]
        };
        batch(Uuid::now_v7(), bodies)
    };
    ingest
        .apply_batch(
            attacker.machine_id,
            &attacker.credential_digest(),
            JournalKind::Cj,
            &batch(
                Uuid::now_v7(),
                vec![withdrawal_refusal(input.command_id, 3, "too_late")],
            ),
        )
        .await?;
    for wrong in [0, 2, 4] {
        ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                kind,
                &refused(wrong, "too_late"),
            )
            .await?;
    }
    assert_eq!(command_result(&pool, withdraw).await.0, "pending");
    assert_eq!(command_result(&pool, outdated).await.0, "pending");
    assert_eq!(command_result(&pool, future).await.0, "pending");

    let records = refused(3, "too_late");
    for records in [records.clone(), records, refused(3, "duplicate")] {
        ingest
            .apply_batch(seed.machine_id, &seed.credential_digest(), kind, &records)
            .await?;
    }
    let result = command_result(&pool, withdraw).await;
    assert_eq!(result.0, "completed");
    assert_eq!(result.2, Some(json!({"refused": "too_late"})));
    assert_eq!(command_result(&pool, outdated).await.0, "pending");
    assert_eq!(command_result(&pool, future).await.0, "pending");
    assert_eq!(
        command_result(&pool, input.command_id).await,
        before_delivery
    );
    assert_eq!(snapshot(&pool, input.input_id).await, before_input);
    Ok(())
}

#[tokio::test]
async fn g2_335_target_withdraw_refused_completes_sj() -> TestResult {
    assert_target_withdrawal_refusal(JournalKind::Sj).await
}

#[tokio::test]
async fn g2_335_target_withdraw_refused_completes_cj() -> TestResult {
    assert_target_withdrawal_refusal(JournalKind::Cj).await
}

#[tokio::test]
async fn g2_335_target_withdraw_refused_requires_unique_issued_control() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, execution, input) = setup(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let apply = |body| {
        let ingest = &ingest;
        let seed = &seed;
        async move {
            ingest
                .apply_batch(
                    seed.machine_id,
                    &seed.credential_digest(),
                    JournalKind::Cj,
                    &batch(Uuid::now_v7(), vec![body]),
                )
                .await
        }
    };
    let before_input = snapshot(&pool, input.input_id).await;
    let before_delivery = command_result(&pool, input.command_id).await;
    let fact = withdrawal_refusal(input.command_id, 1, "too_late");
    apply(fact.clone()).await?;
    let first = issued_withdrawal(&pool, &seed, &execution, input.command_id, 1).await;
    sqlx::query("update commands set dispatch_claimed_at = null where id = $1")
        .bind(first)
        .execute(&pool)
        .await?;
    apply(fact.clone()).await?;
    assert_eq!(command_result(&pool, first).await.0, "pending");

    sqlx::query("update commands set dispatch_claimed_at = now() where id = $1")
        .bind(first)
        .execute(&pool)
        .await?;
    let second = issued_withdrawal(&pool, &seed, &execution, input.command_id, 1).await;
    apply(fact.clone()).await?;
    assert_eq!(command_result(&pool, first).await.0, "pending");
    assert_eq!(command_result(&pool, second).await.0, "pending");

    apply(withdrawal_refusal(first, 0, "command_form")).await?;
    apply(fact).await?;
    assert_eq!(
        command_result(&pool, first).await.2,
        Some(json!({"refused": "command_form"}))
    );
    assert_eq!(command_result(&pool, second).await.0, "pending");
    assert_eq!(
        command_result(&pool, input.command_id).await,
        before_delivery
    );
    assert_eq!(snapshot(&pool, input.input_id).await, before_input);
    Ok(())
}

async fn machine_times_are_stored_from_records(pool: PgPool) -> TestResult {
    let (seed, execution, input) = setup(&pool).await;
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![
                    record_body::Body::CommandStored(CommandStored {
                        command_id: execution.command_id.to_string(),
                        dispatch_attempt: 0,
                        machine_time_ms: 101,
                    }),
                    record_body::Body::CommandStored(CommandStored {
                        command_id: input.command_id.to_string(),
                        dispatch_attempt: 1,
                        machine_time_ms: 202,
                    }),
                    record_body::Body::TransmissionStarted(InputTransmissionStarted {
                        command_id: input.command_id.to_string(),
                        dispatch_attempt: 1,
                        machine_time_ms: 303,
                    }),
                    record_body::Body::InputAccepted(InputAccepted {
                        command_id: input.command_id.to_string(),
                        dispatch_attempt: 1,
                        machine_time_ms: 404,
                        fork_cut: None,
                    }),
                ],
            ),
        )
        .await?;
    for (id, value) in [(execution.command_id, 101), (input.command_id, 202)] {
        assert_eq!(
            sqlx::query_scalar::<_, i64>("select machine_stored_at_ms from commands where id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await?,
            value
        );
    }
    let times: (i64, i64) = sqlx::query_as(
        "select transmitted_machine_ms, agent_confirmed_machine_ms from inputs where id = $1",
    )
    .bind(input.input_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(times, (303, 404));
    Ok(())
}

async fn adapter_diagnostic_and_new_status_records_are_machine_scoped(pool: PgPool) -> TestResult {
    let (seed, execution, _) = setup(&pool).await;
    let attacker = testkit::seed(&pool).await;
    let interrupt = control_command(&pool, &seed, &execution, "interrupt").await;
    let withdraw = control_command(&pool, &seed, &execution, "withdraw_input").await;
    let bodies = vec![
        record_body::Body::InterruptStatus(InterruptStatus {
            command_id: interrupt.to_string(),
            dispatch_attempt: 0,
            state: InterruptState::Completed.into(),
        }),
        record_body::Body::WithdrawRefused(WithdrawRefused {
            command_id: withdraw.to_string(),
            dispatch_attempt: 0,
            reason: "already_transmitting".into(),
        }),
        record_body::Body::AdapterDiagnostic(AdapterDiagnostic {
            execution_id: execution.execution_id.to_string(),
            kind: "unknown_optional".into(),
            event_type: "notice".into(),
            ..Default::default()
        }),
    ];
    let ingest = Ingest::new(pool.clone());
    ingest
        .apply_batch(
            attacker.machine_id,
            &attacker.credential_digest(),
            JournalKind::Sj,
            &batch(Uuid::now_v7(), bodies.clone()),
        )
        .await?;
    assert_eq!(command_result(&pool, interrupt).await.0, "pending");
    assert_eq!(command_result(&pool, withdraw).await.0, "pending");
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from events where kind = 'adapter_diagnostic'"
        )
        .fetch_one(&pool)
        .await?,
        0
    );
    ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(Uuid::now_v7(), bodies),
        )
        .await?;
    let payload: Value =
        sqlx::query_scalar("select payload from events where kind = 'adapter_diagnostic'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        payload,
        json!({"kind":"unknown_optional", "event_type":"notice"})
    );
    Ok(())
}

async fn adapter_diagnostic_keeps_bounded_field_names_and_omits_empty_ones(
    pool: PgPool,
) -> TestResult {
    let (seed, execution, _) = setup(&pool).await;
    let diagnostic = |event_type: &str, field_names: Vec<String>| {
        record_body::Body::AdapterDiagnostic(AdapterDiagnostic {
            execution_id: execution.execution_id.to_string(),
            kind: "unknown_optional_event".into(),
            event_type: event_type.into(),
            field_names,
        })
    };
    let noisy: Vec<String> = (0..40)
        .map(|n| format!("name{n:02}{}", "k".repeat(100)))
        .chain(
            canterlot_proto::diagnostics::FIELDS
                .iter()
                .copied()
                .map(str::to_owned),
        )
        .collect();
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![
                    diagnostic("old_worker", Vec::new()),
                    diagnostic("new_worker", vec!["type".into(), "data".into()]),
                    diagnostic("noisy", noisy),
                ],
            ),
        )
        .await?;
    let rows: Vec<Value> = sqlx::query_scalar(
        "select payload from events where kind = 'adapter_diagnostic' order by scope_seq",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0],
        json!({"kind": "unknown_optional_event", "event_type": "unknown_reason"})
    );
    assert_eq!(rows[1]["field_names"], json!(["data", "type"]));
    let names = rows[2]["field_names"].as_array().unwrap();
    assert_eq!(names.len(), 32);
    assert!(
        names
            .iter()
            .all(|name| name.as_str().unwrap().chars().count() <= 64)
    );
    Ok(())
}

async fn machine_times_survive_late_receipts_and_reset_for_new_attempt(pool: PgPool) -> TestResult {
    let (seed, _, input) = setup(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let time_fact = |attempt, time| {
        record_body::Body::CommandStored(CommandStored {
            command_id: input.command_id.to_string(),
            dispatch_attempt: attempt,
            machine_time_ms: time,
        })
    };
    ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![
                    time_fact(1, 100),
                    record_body::Body::InputWithdrawn(InputWithdrawn {
                        command_id: input.command_id.to_string(),
                        dispatch_attempt: 1,
                    }),
                ],
            ),
        )
        .await?;
    assert!(matches!(
        dispatch_next(
            &pool,
            seed.conversation_id,
            GateInputs {
                machine_available: true,
                machine_reconciled: true,
                session_capabilities: vec!["pilot_v1".into()],
            },
            Uuid::now_v7()
        )
        .await?,
        DispatchOutcome::Dispatched { attempt: 2, .. }
    ));
    assert_eq!(
        sqlx::query_scalar::<_, Option<i64>>(
            "select machine_stored_at_ms from commands where id = $1"
        )
        .bind(input.command_id)
        .fetch_one(&pool)
        .await?,
        None
    );
    ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![
                    time_fact(1, 999),
                    record_body::Body::InputAccepted(InputAccepted {
                        command_id: input.command_id.to_string(),
                        dispatch_attempt: 2,
                        machine_time_ms: 400,
                        fork_cut: None,
                    }),
                    time_fact(2, 200),
                    record_body::Body::TransmissionStarted(InputTransmissionStarted {
                        command_id: input.command_id.to_string(),
                        dispatch_attempt: 2,
                        machine_time_ms: 300,
                    }),
                    time_fact(2, 888),
                ],
            ),
        )
        .await?;
    assert_eq!(
        sqlx::query_scalar::<_, Option<i64>>(
            "select machine_stored_at_ms from commands where id = $1"
        )
        .bind(input.command_id)
        .fetch_one(&pool)
        .await?,
        Some(200)
    );
    let row: (String, i64, i64) = sqlx::query_as("select state, transmitted_machine_ms, agent_confirmed_machine_ms from inputs where id = $1").bind(input.input_id).fetch_one(&pool).await?;
    assert_eq!(row, ("accepted".into(), 300, 400));
    Ok(())
}

async fn bound_sj_rejects_foreign_phase_and_close_without_effect(pool: PgPool) -> TestResult {
    let (victim, victim_execution, _) = setup(&pool).await;
    let (seed, execution, _) = setup(&pool).await;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(journal, vec![opened(&execution)]),
        )
        .await?;
    let before = world(&pool, victim.conversation_id).await;
    for body in [
        record_body::Body::PhaseChanged(PhaseChanged {
            execution_id: victim_execution.execution_id.to_string(),
            phase: "awaiting_input".into(),
            ..Default::default()
        }),
        record_body::Body::JournalClosed(JournalClosed {
            execution_id: victim_execution.execution_id.to_string(),
            generation: victim_execution.generation as u64,
            reason: "foreign".into(),
        }),
    ] {
        let mut records = batch(journal, vec![body]);
        records.records[0].seq = 2;
        assert!(matches!(
            ingest
                .apply_batch(
                    seed.machine_id,
                    &seed.credential_digest(),
                    JournalKind::Sj,
                    &records
                )
                .await,
            Err(IngestError::ForeignExecution)
        ));
        assert_eq!(cursor(&pool, journal).await, 1);
        assert_eq!(world(&pool, victim.conversation_id).await, before);
        assert!(
            !sqlx::query_scalar::<_, bool>(
                "select closed from journal_cursors where journal_id = $1"
            )
            .bind(journal)
            .fetch_one(&pool)
            .await?
        );
    }
    Ok(())
}

/// Запись о вливании берёт замок очереди раньше строки команды, как захват
/// outbox и правка: иначе они взаимно блокируются, и Postgres рвёт одну сторону.
async fn steer_records_lock_the_queue_before_the_command(pool: PgPool) -> TestResult {
    use std::time::Duration;
    use tokio::time::{sleep, timeout};

    let (seed, execution, input) = setup(&pool).await;
    for rejected in [false, true] {
        let steer = Uuid::now_v7();
        sqlx::query(
            "insert into commands (id, machine_id, conversation_id, execution_id, execution_generation,
                                   kind, payload, target_command_id, delivery_state, dispatch_attempt,
                                   dispatch_claimed_at)
             values ($1, $2, $3, $4, 1, 'steer_input', '{}'::jsonb, $5, 'pending', 1, now())",
        )
        .bind(steer)
        .bind(seed.machine_id)
        .bind(seed.conversation_id)
        .bind(execution.execution_id)
        .bind(input.command_id)
        .execute(&pool)
        .await?;
        let body = if rejected {
            record_body::Body::CommandRejected(CommandRejected {
                command_id: steer.to_string(),
                dispatch_attempt: 1,
                reason: "invalid".into(),
            })
        } else {
            stored(steer)
        };
        let mut queue_lock = pool.begin().await?;
        sqlx::query(
            "select conversation_id from queue_state where conversation_id = $1 for update",
        )
        .bind(seed.conversation_id)
        .execute(&mut *queue_lock)
        .await?;
        let ingest = Ingest::new(pool.clone());
        let digest = seed.credential_digest();
        let task = tokio::spawn(async move {
            ingest
                .apply_batch(
                    seed.machine_id,
                    &digest,
                    JournalKind::Cj,
                    &batch(Uuid::now_v7(), vec![body]),
                )
                .await
        });
        timeout(Duration::from_secs(2), async {
            loop {
                let waiting: bool = sqlx::query_scalar("select exists(select 1 from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock' and query like 'select q.%queue_state%')")
                    .fetch_one(&pool).await.unwrap();
                if waiting { break; }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        // Строка вливания свободна: захват под замком очереди её получит.
        sqlx::query("select id from commands where id = $1 for update nowait")
            .bind(steer)
            .execute(&mut *queue_lock)
            .await?;
        queue_lock.commit().await?;
        assert!(matches!(
            timeout(Duration::from_secs(2), task).await???,
            IngestOutcome::Committed { .. }
        ));
        let delivery: String =
            sqlx::query_scalar("select delivery_state from commands where id = $1")
                .bind(steer)
                .fetch_one(&pool)
                .await?;
        assert_eq!(
            delivery,
            if rejected {
                "completed"
            } else {
                "stored_on_machine"
            }
        );
    }
    Ok(())
}

/// Время приёма влитого ввода пишется в сам ввод, хотя квитанция приходит на
/// команду вливания.
async fn steered_input_gets_agent_confirmation_time(pool: PgPool) -> TestResult {
    let (seed, execution, _) = setup(&pool).await;
    let queued = submit_input(
        &pool,
        SubmitInput {
            owner_id: seed.owner_id,
            conversation_id: seed.conversation_id,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text {
                text: "steered".into(),
            }],
            received_at: Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await?;
    let steer = Uuid::now_v7();
    sqlx::query(
        "insert into commands (id, machine_id, conversation_id, execution_id, execution_generation,
                               kind, payload, target_command_id, delivery_state, dispatch_attempt,
                               dispatch_claimed_at)
         values ($1, $2, $3, $4, 1, 'steer_input', '{}'::jsonb, $5, 'pending', 0, now())",
    )
    .bind(steer)
    .bind(seed.machine_id)
    .bind(seed.conversation_id)
    .bind(execution.execution_id)
    .bind(queued.command_id)
    .execute(&pool)
    .await?;
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![record_body::Body::InputAccepted(InputAccepted {
                    command_id: steer.to_string(),
                    dispatch_attempt: 0,
                    machine_time_ms: 505,
                    fork_cut: None,
                })],
            ),
        )
        .await?;
    let (state, confirmed): (String, Option<i64>) =
        sqlx::query_as("select state, agent_confirmed_machine_ms from inputs where id = $1")
            .bind(queued.input_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!((state.as_str(), confirmed), ("accepted", Some(505)));
    Ok(())
}

/// Исполнение кончилось смертью сопровождения: вливание, дошедшее до машины,
/// становится неподтверждённым приёмом, не ушедшее — возвращает ввод в
/// очередь. Ни одно не висит и не уходит второй раз.
async fn ended_execution_settles_its_open_steers(pool: PgPool) -> TestResult {
    let (seed, execution, _) = setup(&pool).await;
    let mut steers = Vec::new();
    for (text, stored) in [("stored", true), ("unsent", false)] {
        let queued = submit_input(
            &pool,
            SubmitInput {
                owner_id: seed.owner_id,
                conversation_id: seed.conversation_id,
                idempotency_key: Uuid::now_v7().to_string(),
                content: vec![ContentBlock::Text { text: text.into() }],
                received_at: Utc::now(),
                correlation_id: Uuid::now_v7(),
                origin: None,
            },
        )
        .await?;
        let steer = Uuid::now_v7();
        sqlx::query(
            "insert into commands (id, machine_id, conversation_id, execution_id, execution_generation,
                                   kind, payload, target_command_id, delivery_state, dispatch_attempt,
                                   dispatch_claimed_at)
             values ($1, $2, $3, $4, 1, 'steer_input', '{}'::jsonb, $5,
                     case when $6 then 'stored_on_machine' else 'pending' end, 0,
                     case when $6 then now() end)",
        )
        .bind(steer)
        .bind(seed.machine_id)
        .bind(seed.conversation_id)
        .bind(execution.execution_id)
        .bind(queued.command_id)
        .bind(stored)
        .execute(&pool)
        .await?;
        steers.push((steer, queued.input_id));
    }
    let mut failed = execution_fact(execution.execution_id, execution.generation, "failed");
    if let record_body::Body::ExecutionState(fact) = &mut failed {
        fact.outcome = "supervisor_died".into();
    }
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &batch(
                Uuid::now_v7(),
                vec![
                    execution_fact(execution.execution_id, execution.generation, "stopping"),
                    failed,
                ],
            ),
        )
        .await?;
    let mut states = Vec::new();
    for (steer, input) in steers {
        let (delivery, state): (String, String) = sqlx::query_as(
            "select c.delivery_state, i.state from commands c, inputs i where c.id = $1 and i.id = $2",
        )
        .bind(steer)
        .bind(input)
        .fetch_one(&pool)
        .await?;
        states.push((delivery, state));
    }
    assert_eq!(
        states,
        vec![
            ("completed".to_owned(), "acceptance_unconfirmed".to_owned()),
            ("completed".to_owned(), "queued".to_owned()),
        ]
    );
    Ok(())
}

/// Поздняя квитанция interrupt спасения против удаления разговора: удаление держит
/// блокировку очереди и потом удаляет строки команд, а приём квитанции обязан брать
/// очередь раньше строки команды, иначе две транзакции ждут друг друга.
async fn a_late_interrupt_receipt_does_not_deadlock_with_conversation_deletion(
    pool: PgPool,
) -> TestResult {
    let (seed, execution, _) = setup(&pool).await;
    let interrupt = control_command(&pool, &seed, &execution, "interrupt").await;
    sqlx::query(
        "insert into hung_rescues(conversation_id,pending_kind,pending_command_id,pending_action,pending_since)
         values($1,'interrupt',$2,'interrupted',now())",
    )
    .bind(seed.conversation_id)
    .bind(interrupt)
    .execute(&pool)
    .await?;
    // Удаление: очередь заблокирована, строки команд ещё на месте.
    let mut deleting = pool.begin().await?;
    sqlx::query("select 1 from queue_state where conversation_id=$1 for update")
        .bind(seed.conversation_id)
        .fetch_one(&mut *deleting)
        .await?;
    let receipt = {
        let pool = pool.clone();
        let machine = seed.machine_id;
        let digest = seed.credential_digest();
        tokio::spawn(async move {
            Ingest::new(pool)
                .apply_batch(
                    machine,
                    &digest,
                    JournalKind::Cj,
                    &batch(
                        Uuid::now_v7(),
                        vec![record_body::Body::InterruptStatus(InterruptStatus {
                            command_id: interrupt.to_string(),
                            dispatch_attempt: 0,
                            state: InterruptState::Superseded.into(),
                        })],
                    ),
                )
                .await
        })
    };
    // Квитанция дошла до блокировки и ждёт: опрос состояния базы, а не пауза.
    let mut waiting = 0_i64;
    for _ in 0..5000 {
        waiting = sqlx::query_scalar(
            "select count(*) from pg_stat_activity
             where datname = current_database() and wait_event_type = 'Lock'",
        )
        .fetch_one(&pool)
        .await?;
        if waiting > 0 {
            break;
        }
    }
    assert!(waiting > 0, "the receipt never reached a lock wait");
    sqlx::query("delete from hung_rescues where conversation_id=$1")
        .bind(seed.conversation_id)
        .execute(&mut *deleting)
        .await?;
    sqlx::query("delete from commands where id=$1")
        .bind(interrupt)
        .execute(&mut *deleting)
        .await?;
    deleting.commit().await?;
    let applied = tokio::time::timeout(std::time::Duration::from_secs(10), receipt)
        .await
        .expect("the late receipt must not wait on the deleting transaction")?;
    assert!(applied.is_ok(), "{applied:?}");
    Ok(())
}

/// Курсор журнала и квитанции: гонки отзыва и ротации, пропуски и дубли, чужой
/// журнал, отказ запуска, отложенная доставка, лимиты.
/// Перед каждым случаем база возвращается к снимку пустой базы.
#[tokio::test]
async fn cursor_and_receipt_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        rotated_session_cannot_ingest_before_session_close,
        rotated_session_cannot_ingest_after_batch_check,
        stored_record_moves_input_on_machine,
        duplicate_records_are_skipped_but_acked,
        gap_stops_before_the_hole,
        ack_never_exceeds_commit,
        foreign_journal_is_rejected,
        rejected_start_fails_execution,
        start_failure_reaches_hub_as_outcome,
        dispatch_deferred_requeues,
        receipt_mapping_and_run_finished,
        execution_facts_and_unknown_command_receipts_are_consumed,
        limits_are_checked_before_any_record,
    );
}

/// Регистрация журнала, устаревшие квитанции, отказы запуска по попыткам и
/// состояниям, курсор после первой записи, учёт пропущенных записей.
/// Перед каждым случаем база возвращается к снимку пустой базы.
#[tokio::test]
async fn rejection_and_cursor_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        concurrent_registration_has_one_owner,
        stale_and_unknown_receipts_are_consumed,
        other_commands_are_stored_and_rejected,
        cursor_is_locked_before_queue_state,
        late_start_rejection_for_stopped_execution_is_consumed,
        start_rejection_for_completed_command_leaves_execution_untouched,
        start_rejection_for_other_attempt_is_ignored,
        start_rejection_without_execution_or_queue_is_consumed,
        unchanged_execution_state_emits_no_event,
        duplicates_are_skipped_without_locking_the_cursor,
        seq_zero_is_an_invalid_record,
        cursor_row_exists_only_after_the_first_record_is_applied,
        journal_id_has_a_single_owner_in_the_schema,
        ignored_records_are_counted_per_ingest,
    );
}

/// Журнал сопровождения: чужое исполнение, фазы и повторы, завершение команд,
/// время машины, диагностика адаптера, вливания и поздние квитанции.
/// Перед каждым случаем база возвращается к снимку пустой базы.
#[tokio::test]
async fn sj_and_phase_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        records_of_one_machine_never_affect_another_machine,
        latest_record_replays_compare_committed_body_digest,
        every_reused_committed_number_records_a_mismatch,
        a_replay_after_a_resume_is_not_a_mismatch,
        a_terminal_execution_clears_its_sj_journal_stop,
        sj_batch_for_foreign_execution_is_rejected,
        sj_record_before_journal_opened_is_invalid,
        phase_changed_updates_execution_phase,
        phase_retry_reaches_the_event_the_phase_detail_and_the_activity_evidence,
        phase_without_retry_has_no_retry_key,
        execution_running_completes_start_command_and_records_native_id,
        terminal_execution_completes_stop_and_interrupt_commands,
        interrupt_statuses_complete_command_on_terminal_status,
        withdraw_refused_completes_withdraw_command,
        machine_times_are_stored_from_records,
        adapter_diagnostic_and_new_status_records_are_machine_scoped,
        adapter_diagnostic_keeps_bounded_field_names_and_omits_empty_ones,
        machine_times_survive_late_receipts_and_reset_for_new_attempt,
        bound_sj_rejects_foreign_phase_and_close_without_effect,
        steer_records_lock_the_queue_before_the_command,
        steered_input_gets_agent_confirmation_time,
        ended_execution_settles_its_open_steers,
        a_late_interrupt_receipt_does_not_deadlock_with_conversation_deletion,
    );
}
