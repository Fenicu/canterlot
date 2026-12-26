use std::time::Duration;

use canterlot_hub::{
    activity::{self, ActivityState, Evidence, Thresholds},
    delivery::{
        control::{ControlError, SendNowOutcome, request_send_now},
        dispatch::{self, BlockReason, DispatchOutcome, GateInputs},
        receipts::{InputReceipt, apply_input_receipt},
        submit::{ContentBlock, SubmitInput, submit_input},
    },
    events::StoredEvent,
    executions,
    history::{self, HistoryCursor, TimelineItem},
    ingest::{Ingest, IngestOutcome, JournalKind},
    model::{ExecutionState, HoldReason},
    requests::{RequestKind, RequestRow, RequestState},
    snapshot,
    testkit::{self, Seed},
};
use canterlot_proto::worker::v1::{
    BlockStarted, DecisionApplied, DecisionNotApplied, DecisionTransmissionStarted, JournalOpened,
    JournalRecord, JournalRecords, PhaseChanged, RecordBody, RequestClosed, RequestOpened,
    record_body,
};
use chrono::{TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::cases::{Snapshot, restore, run_cases};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn schema() -> Value {
    serde_json::from_str(include_str!("../../../../docs/api/events.schema.json")).unwrap()
}

fn validator(name: &str) -> jsonschema::Validator {
    let mut s = schema();
    s["$ref"] = json!(format!("#/$defs/{name}"));
    s.as_object_mut().unwrap().remove("oneOf");
    jsonschema::validator_for(&s).unwrap()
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

fn opened(execution: &executions::StartedExecution) -> record_body::Body {
    record_body::Body::JournalOpened(opened_body(execution))
}

fn opened_body(execution: &executions::StartedExecution) -> JournalOpened {
    JournalOpened {
        execution_id: execution.execution_id.to_string(),
        generation: execution.generation as u64,
        supervisor_protocol_version: 1,
    }
}

async fn setup_running_execution(pool: &PgPool) -> (Seed, executions::StartedExecution) {
    let seed = testkit::seed(pool).await;
    let execution = executions::start(pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, execution.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    (seed, execution)
}

fn block_started(id: Uuid, kind: &str) -> record_body::Body {
    record_body::Body::BlockStarted(BlockStarted {
        block_id: id.to_string(),
        kind: kind.into(),
        ..Default::default()
    })
}

async fn worker_journal_cannot_open_hub_owned_requests(pool: PgPool) -> TestResult {
    let (seed, execution) = setup_running_execution(&pool).await;
    for kind in ["settings_change", "spawn_approval"] {
        let request = Uuid::now_v7();
        let block = Uuid::now_v7();
        let records = batch(
            Uuid::now_v7(),
            vec![
                opened(&execution),
                record_body::Body::RequestOpened(RequestOpened {
                    request_id: request.to_string(),
                    execution_id: execution.execution_id.to_string(),
                    generation: execution.generation as u64,
                    kind: kind.into(),
                    payload_json: serde_json::to_vec(&json!({"setting":"routing"}))?,
                }),
                block_started(block, "text"),
            ],
        );
        Ingest::new(pool.clone())
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Sj,
                &records,
            )
            .await?;
    }
    let stored: i64 = sqlx::query_scalar(
        "select count(*) from requests where kind in ('settings_change','spawn_approval')",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, 0, "worker must not create hub-owned requests");
    let blocks: i64 = sqlx::query_scalar("select count(*) from blocks where conversation_id=$1")
        .bind(seed.conversation_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(blocks, 2, "the rest of the journal still moves");
    Ok(())
}

async fn worker_journal_cannot_close_hub_owned_requests(pool: PgPool) -> TestResult {
    let (seed, execution) = setup_running_execution(&pool).await;
    let mut facts = Vec::new();
    for (kind, state, winner) in [
        ("settings_change", "open", None),
        ("spawn_approval", "decision_saved", Some(Uuid::now_v7())),
    ] {
        let request = Uuid::now_v7();
        sqlx::query(
            "insert into requests(id,conversation_id,execution_id,generation,kind,
                native_request_id,state,request_payload,winner_decision_id)
             values($1,$2,$3,$4,$5,$6,$7,'{}',$8)",
        )
        .bind(request)
        .bind(seed.conversation_id)
        .bind(execution.execution_id)
        .bind(execution.generation)
        .bind(kind)
        .bind(format!("hub:{request}"))
        .bind(state)
        .bind(winner)
        .execute(&pool)
        .await?;
        facts.push(record_body::Body::RequestClosed(RequestClosed {
            request_id: request.to_string(),
            reason: "worker_lied".into(),
        }));
        facts.push(record_body::Body::DecisionApplied(DecisionApplied {
            request_id: request.to_string(),
            decision_id: winner.unwrap_or_else(Uuid::now_v7).to_string(),
            proof_kind: "text".into(),
            proof_payload_json: Vec::new(),
        }));
    }
    let records = batch(
        Uuid::now_v7(),
        vec![opened(&execution)].into_iter().chain(facts).collect(),
    );
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &records,
        )
        .await?;
    let states: Vec<String> = sqlx::query_scalar(
        "select state from requests where kind in ('settings_change','spawn_approval') order by kind",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        states,
        ["open", "decision_saved"],
        "worker cannot close hub cards"
    );
    Ok(())
}

async fn request_keeps_its_place_in_history_among_the_blocks(pool: PgPool) -> TestResult {
    let (seed, execution) = setup_running_execution(&pool).await;
    let (call, later, request) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let question = json!({"questions": [{"id": "q1", "text": "Продолжать?", "options": ["Да"]}]});
    let records = batch(
        Uuid::now_v7(),
        vec![
            opened(&execution),
            block_started(call, "tool_call"),
            record_body::Body::RequestOpened(RequestOpened {
                request_id: request.to_string(),
                execution_id: execution.execution_id.to_string(),
                generation: execution.generation as u64,
                kind: "question".into(),
                payload_json: serde_json::to_vec(&question)?,
            }),
            block_started(later, "text"),
        ],
    );
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &records,
        )
        .await?;
    sqlx::query(
        "update requests set state = 'decision_applied', decision_payload = $2 where id = $1",
    )
    .bind(request)
    .bind(json!({"kind": "question", "answers": {"q1": "Да"}}))
    .execute(&pool)
    .await?;
    let mut conn = pool.acquire().await?;
    let page = history::page(
        &mut conn,
        seed.owner_id,
        seed.conversation_id,
        HistoryCursor::Tail,
        100,
    )
    .await?
    .expect("own conversation");
    let order: Vec<String> = page
        .items
        .iter()
        .map(|item| match item {
            TimelineItem::Block(block) => block.id.to_string(),
            TimelineItem::Request(view) => view.id.to_string(),
            TimelineItem::Input(view) => view.id.to_string(),
            TimelineItem::Compaction(view) => view.id.to_string(),
            TimelineItem::ModelChange(view) => view.id.to_string(),
            TimelineItem::Branch(view) => view.id.to_string(),
            TimelineItem::Rewind(view) => view.id.to_string(),
        })
        .collect();
    assert_eq!(
        order,
        [call, request, later].map(|id| id.to_string()),
        "the request stays between the blocks around it"
    );
    let Some(TimelineItem::Request(view)) = page.items.get(1) else {
        panic!("request item");
    };
    assert_eq!(view.request_kind, "question");
    assert_eq!(view.state, "decision_applied");
    assert_eq!(view.request_payload, question);
    assert_eq!(
        view.decision_payload.as_ref().unwrap()["answers"]["q1"],
        "Да"
    );
    Ok(())
}

async fn open_request_of_a_stopped_execution_comes_back_closed_in_history(
    pool: PgPool,
) -> TestResult {
    let (seed, execution) = setup_running_execution(&pool).await;
    let request = Uuid::now_v7();
    let question = json!({"questions": [{"id": "q1", "text": "Продолжать?", "options": ["Да"]}]});
    let records = batch(
        Uuid::now_v7(),
        vec![
            opened(&execution),
            record_body::Body::RequestOpened(RequestOpened {
                request_id: request.to_string(),
                execution_id: execution.execution_id.to_string(),
                generation: execution.generation as u64,
                kind: "question".into(),
                payload_json: serde_json::to_vec(&question)?,
            }),
        ],
    );
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &records,
        )
        .await?;
    sqlx::query("update executions set state = 'stopped' where id = $1")
        .bind(execution.execution_id)
        .execute(&pool)
        .await?;
    let mut conn = pool.acquire().await?;
    let page = history::page(
        &mut conn,
        seed.owner_id,
        seed.conversation_id,
        HistoryCursor::Tail,
        100,
    )
    .await?
    .expect("own conversation");
    let Some(TimelineItem::Request(view)) = page.items.first() else {
        panic!("request item");
    };
    assert_eq!(view.state, "closed_without_decision");
    Ok(())
}

async fn ingest_request_opened_inserts_request_row_and_emits_wss_event(pool: PgPool) -> TestResult {
    let (seed, execution) = setup_running_execution(&pool).await;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    let req_id = Uuid::now_v7();
    let question_payload = json!({
        "questions": [
            {
                "id": "q1",
                "text": "Deploy to production?",
                "options": ["yes", "no"]
            }
        ]
    });

    // Проверяем, что приём запроса переносит сохранённые ненулевые ревизии без увеличения.
    sqlx::query(
        "update queue_state set auto_resume_arm_revision=17, auto_resume_cancel_revision=29
         where conversation_id=$1",
    )
    .bind(seed.conversation_id)
    .execute(&pool)
    .await?;

    let records = batch(
        journal,
        vec![
            opened(&execution),
            record_body::Body::RequestOpened(RequestOpened {
                request_id: req_id.to_string(),
                execution_id: execution.execution_id.to_string(),
                generation: execution.generation as u64,
                kind: "question".into(),
                payload_json: serde_json::to_vec(&question_payload)?,
            }),
        ],
    );

    let outcome = ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &records,
        )
        .await?;
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 2 });

    // Проверяем строку в таблице requests
    let row: RequestRow = sqlx::query_as("select * from requests where id = $1")
        .bind(req_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(row.conversation_id, seed.conversation_id);
    assert_eq!(row.execution_id, execution.execution_id);
    assert_eq!(row.generation, execution.generation);
    assert_eq!(row.kind, RequestKind::Question);
    assert_eq!(row.state, RequestState::Open);
    assert_eq!(row.request_payload, question_payload);

    // Проверяем событие WSS
    let ev: StoredEvent = sqlx::query_as(
        "select * from events where conversation_id = $1 and kind = 'request_opened'",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(ev.payload["request_id"], req_id.to_string());
    assert_eq!(ev.payload["kind"], "question");
    assert_eq!(ev.payload["payload"], question_payload);

    let queue_events: Vec<(Value, bool)> = sqlx::query_as(
        "select e.payload, e.xmin = q.xmin from events e
         join queue_state q on q.conversation_id = e.conversation_id
         where e.conversation_id=$1 and e.correlation_id=$2 and e.kind='queue_state_changed'",
    )
    .bind(seed.conversation_id)
    .bind(ev.correlation_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(queue_events.len(), 1, "exactly one queue event per request");
    let (payload, same_tx) = &queue_events[0];
    assert!(*same_tx, "queue event must commit with the hold");
    assert_eq!(
        payload,
        &json!({
            "pause_reasons": [],
            "manual_pi_pauses": [],
            "hold_reasons": [{"reason":"awaiting_user_request"}],
            "run_slot": "free",
            "auto_resume_arm_revision": "17",
            "auto_resume_cancel_revision": "29",
        })
    );
    let snapshot =
        canterlot_hub::snapshot::conversation(&pool, seed.owner_id, seed.conversation_id, 10)
            .await?
            .expect("own conversation");
    assert!(snapshot.data.queue.manual_pi_pauses.is_empty());
    assert_eq!(snapshot.data.queue.auto_resume_arm_revision, "17");
    assert_eq!(snapshot.data.queue.auto_resume_cancel_revision, "29");

    // Дедупликация: повторный анонс того же запроса после перезапуска воркера
    let restart_journal = Uuid::now_v7();
    let reannounce_records = batch(
        restart_journal,
        vec![
            opened(&execution),
            record_body::Body::RequestOpened(RequestOpened {
                request_id: req_id.to_string(),
                execution_id: execution.execution_id.to_string(),
                generation: execution.generation as u64,
                kind: "question".into(),
                payload_json: serde_json::to_vec(&question_payload)?,
            }),
        ],
    );

    let reannounce_outcome = ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &reannounce_records,
        )
        .await?;
    assert_eq!(
        reannounce_outcome,
        IngestOutcome::Committed { up_to_seq: 2 }
    );

    let count: i64 = sqlx::query_scalar("select count(*) from requests where id = $1")
        .bind(req_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        count, 1,
        "re-announced request must not create duplicate row"
    );

    let event_count: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id = $1 and kind = 'request_opened'",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        event_count, 1,
        "re-announced request must be idempotent and not emit duplicate event"
    );

    Ok(())
}

async fn open_request_sets_activity_waiting_for_user_with_question_summary(
    pool: PgPool,
) -> TestResult {
    let (seed, execution) = setup_running_execution(&pool).await;
    let req_id = Uuid::now_v7();
    let long_question = "A".repeat(150);
    let question_payload = json!({
        "questions": [
            {
                "id": "q1",
                "text": long_question,
            }
        ]
    });

    let mut tx = pool.begin().await?;
    canterlot_hub::requests::create_request_in_tx(
        &mut tx,
        &canterlot_hub::requests::NewRequest {
            id: req_id,
            conversation_id: seed.conversation_id,
            execution_id: execution.execution_id,
            generation: execution.generation,
            kind: RequestKind::Question,
            native_request_id: "q-test".into(),
            request_payload: question_payload,
            expires_at: None,
        },
    )
    .await?;
    tx.commit().await?;

    let mut conn = pool.acquire().await?;
    let inputs = activity::load_inputs(
        &mut conn,
        seed.conversation_id,
        Utc::now(),
        Duration::from_secs(60),
    )
    .await?;
    assert_eq!(inputs.open_requests, 1);
    let expected_truncated = "A".repeat(120);
    assert_eq!(
        inputs.question_summary.as_deref(),
        Some(expected_truncated.as_str())
    );

    let thresholds = Thresholds {
        stalled_generating: Duration::from_secs(300),
        stalled_tool: Duration::from_secs(1800),
        hung_generating: Duration::from_secs(600),
        hung_rescue: canterlot_hub::config::HungRescue::Auto,
        idle_quiet: Duration::from_secs(5),
        idle_background_max: std::time::Duration::from_secs(15 * 60),
    };
    let act = activity::compute(&inputs, &thresholds);
    assert_eq!(act.state, ActivityState::WaitingForUser);
    match act.evidence {
        Evidence::WaitingForUser { question, .. } => {
            assert_eq!(question.as_deref(), Some(expected_truncated.as_str()));
        }
        other => panic!("expected Evidence::WaitingForUser, got {other:?}"),
    }

    Ok(())
}

async fn waiting_for_user_with_open_request_is_immune_from_stalled(pool: PgPool) -> TestResult {
    let (seed, execution) = setup_running_execution(&pool).await;
    let mut tx = pool.begin().await?;
    canterlot_hub::requests::create_request_in_tx(
        &mut tx,
        &canterlot_hub::requests::NewRequest {
            id: Uuid::now_v7(),
            conversation_id: seed.conversation_id,
            execution_id: execution.execution_id,
            generation: execution.generation,
            kind: RequestKind::Permission,
            native_request_id: "perm-test".into(),
            request_payload: json!({"tool_name": "Bash", "command": "rm -rf /"}),
            expires_at: None,
        },
    )
    .await?;
    tx.commit().await?;

    let mut conn = pool.acquire().await?;
    let distant_future = Utc::now() + TimeDelta::days(7);
    let mut inputs = activity::load_inputs(
        &mut conn,
        seed.conversation_id,
        distant_future,
        Duration::from_secs(60),
    )
    .await?;
    inputs.now = distant_future;
    assert_eq!(inputs.open_requests, 1);

    let thresholds = Thresholds {
        stalled_generating: Duration::from_secs(300),
        stalled_tool: Duration::from_secs(1800),
        hung_generating: Duration::from_secs(600),
        hung_rescue: canterlot_hub::config::HungRescue::Auto,
        idle_quiet: Duration::from_secs(5),
        idle_background_max: std::time::Duration::from_secs(15 * 60),
    };
    let act = activity::compute(&inputs, &thresholds);
    assert_eq!(
        act.state,
        ActivityState::WaitingForUser,
        "silence duration must not degrade waiting_for_user to stalled"
    );

    Ok(())
}

async fn open_request_places_awaiting_user_request_queue_hold(pool: PgPool) -> TestResult {
    let (seed, execution) = setup_running_execution(&pool).await;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    let req_id = Uuid::now_v7();

    let records = batch(
        journal,
        vec![
            opened(&execution),
            record_body::Body::RequestOpened(RequestOpened {
                request_id: req_id.to_string(),
                execution_id: execution.execution_id.to_string(),
                generation: execution.generation as u64,
                kind: "permission".into(),
                payload_json: br#"{"tool_name":"Bash","command":"make build"}"#.to_vec(),
            }),
        ],
    );

    ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &records,
        )
        .await?;

    let holds: sqlx::types::Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id = $1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(
        holds.0.contains(&HoldReason::AwaitingUserRequest),
        "queue_state.hold_reasons must contain AwaitingUserRequest"
    );

    let gate = GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into()],
    };
    let outcome =
        dispatch::dispatch_next(&pool, seed.conversation_id, gate, Uuid::now_v7()).await?;
    match outcome {
        DispatchOutcome::Blocked(reasons) => {
            assert!(
                reasons.iter().any(|r| matches!(r, BlockReason::Held(h) if h.contains(&HoldReason::AwaitingUserRequest))),
                "dispatch must be blocked by AwaitingUserRequest hold: {reasons:?}"
            );
        }
        other => panic!("expected Blocked outcome, got {other:?}"),
    }

    Ok(())
}

async fn terminal_decision_applied_clears_queue_hold_and_emits_request_closed(
    pool: PgPool,
) -> TestResult {
    let (seed, execution) = setup_running_execution(&pool).await;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    let req_id = Uuid::now_v7();

    ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                journal,
                vec![
                    opened(&execution),
                    record_body::Body::RequestOpened(RequestOpened {
                        request_id: req_id.to_string(),
                        execution_id: execution.execution_id.to_string(),
                        generation: execution.generation as u64,
                        kind: "permission".into(),
                        payload_json: br#"{"tool_name":"Bash","command":"cargo test"}"#.to_vec(),
                    }),
                ],
            ),
        )
        .await?;

    let (winner, _) = decide(&pool, &seed, req_id, execution.generation).await;

    let mut sj2 = batch(
        journal,
        vec![
            record_body::Body::DecisionTransmissionStarted(DecisionTransmissionStarted {
                request_id: req_id.to_string(),
                decision_id: winner.to_string(),
                machine_time_ms: 100,
            }),
            record_body::Body::DecisionApplied(DecisionApplied {
                request_id: req_id.to_string(),
                decision_id: winner.to_string(),
                proof_kind: "tool_result".into(),
                proof_payload_json: br#"{"ok":true}"#.to_vec(),
            }),
        ],
    );
    sj2.records[0].seq = 3;
    sj2.records[1].seq = 4;

    let outcome = ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &sj2,
        )
        .await?;
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 4 });

    let row: RequestRow = sqlx::query_as("select * from requests where id = $1")
        .bind(req_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(row.state, RequestState::DecisionApplied);

    let closed_ev: StoredEvent = sqlx::query_as(
        "select * from events where conversation_id = $1 and kind = 'request_closed'",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(closed_ev.payload["request_id"], req_id.to_string());
    assert_eq!(closed_ev.payload["reason"], "applied");

    let cmd_state: String = sqlx::query_scalar(
        "select delivery_state from commands where conversation_id = $1 and kind = 'deliver_decision'",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(cmd_state, "completed");

    let holds: sqlx::types::Json<Vec<HoldReason>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id = $1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(
        !holds.0.contains(&HoldReason::AwaitingUserRequest),
        "AwaitingUserRequest hold must be cleared after request resolution"
    );

    Ok(())
}

async fn conversation_snapshot_includes_open_requests(pool: PgPool) -> TestResult {
    let (seed, execution) = setup_running_execution(&pool).await;

    let open_req_id = Uuid::now_v7();
    let closed_req_id = Uuid::now_v7();

    let mut tx = pool.begin().await?;
    canterlot_hub::requests::create_request_in_tx(
        &mut tx,
        &canterlot_hub::requests::NewRequest {
            id: open_req_id,
            conversation_id: seed.conversation_id,
            execution_id: execution.execution_id,
            generation: execution.generation,
            kind: RequestKind::Question,
            native_request_id: "q-open".into(),
            request_payload: json!({"question": "Are you sure?"}),
            expires_at: None,
        },
    )
    .await?;

    let closed = canterlot_hub::requests::create_request_in_tx(
        &mut tx,
        &canterlot_hub::requests::NewRequest {
            id: closed_req_id,
            conversation_id: seed.conversation_id,
            execution_id: execution.execution_id,
            generation: execution.generation,
            kind: RequestKind::Permission,
            native_request_id: "perm-closed".into(),
            request_payload: json!({"tool_name": "Bash"}),
            expires_at: None,
        },
    )
    .await?;
    sqlx::query("update requests set state = 'closed_without_decision' where id = $1")
        .bind(closed.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let snap = snapshot::conversation(&pool, seed.owner_id, seed.conversation_id, 50)
        .await?
        .expect("snapshot must exist");

    assert_eq!(snap.data.open_requests.len(), 1);
    let req_view = &snap.data.open_requests[0];
    assert_eq!(req_view.id, open_req_id);
    assert_eq!(req_view.kind, "question");
    assert_eq!(req_view.state, "open");
    assert_eq!(req_view.native_request_id, "q-open");
    assert_eq!(
        req_view.request_payload,
        json!({"question": "Are you sure?"})
    );

    Ok(())
}

async fn decision_transmission_started_emits_request_transmitting_event(
    pool: PgPool,
) -> TestResult {
    let (seed, execution) = setup_running_execution(&pool).await;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    let req_id = Uuid::now_v7();

    ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                journal,
                vec![
                    opened(&execution),
                    record_body::Body::RequestOpened(RequestOpened {
                        request_id: req_id.to_string(),
                        execution_id: execution.execution_id.to_string(),
                        generation: execution.generation as u64,
                        kind: "permission".into(),
                        payload_json: br#"{"tool_name":"Bash","command":"cargo test"}"#.to_vec(),
                    }),
                ],
            ),
        )
        .await?;

    let (winner, _) = decide(&pool, &seed, req_id, execution.generation).await;

    let count_transmitting = || async {
        sqlx::query_scalar::<_, i64>(
            "select count(*) from events where conversation_id = $1 and kind = 'request_transmitting'",
        )
        .bind(seed.conversation_id)
        .fetch_one(&pool)
        .await
    };
    assert_eq!(
        count_transmitting().await?,
        0,
        "до передачи агенту события нет"
    );

    let started = |seq: u64| {
        let mut records = batch(
            journal,
            vec![record_body::Body::DecisionTransmissionStarted(
                DecisionTransmissionStarted {
                    request_id: req_id.to_string(),
                    decision_id: winner.to_string(),
                    machine_time_ms: 100,
                },
            )],
        );
        records.records[0].seq = seq;
        records
    };

    let outcome = ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &started(3),
        )
        .await?;
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 3 });

    let row: RequestRow = sqlx::query_as("select * from requests where id = $1")
        .bind(req_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(row.state, RequestState::DecisionTransmitting);

    let event: StoredEvent = sqlx::query_as(
        "select * from events where conversation_id = $1 and kind = 'request_transmitting'",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(event.payload, json!({"request_id": req_id.to_string()}));
    assert_eq!(event.conversation_id, Some(seed.conversation_id));
    assert_eq!(event.execution_id, Some(execution.execution_id));
    assert!(
        canterlot_hub::events::is_client_visible("request_transmitting"),
        "событие видно клиентам"
    );
    let wire = canterlot_hub::events::project_for_client(vec![event]);
    assert_eq!(wire[0].kind, "request_transmitting");
    assert!(
        validator("request_transmitting").is_valid(&serde_json::to_value(&wire[0])?),
        "request_transmitting must pass schema"
    );

    // Повтор той же записи (курсор журнала) и новая запись с тем же фактом (состояние
    // уже сдвинулось) не дают второго события.
    ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &started(3),
        )
        .await?;
    ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &started(4),
        )
        .await?;
    assert_eq!(
        count_transmitting().await?,
        1,
        "replayed fact must not emit a second request_transmitting"
    );

    Ok(())
}

async fn snapshot_open_requests_include_saved_and_transmitting_requests(
    pool: PgPool,
) -> TestResult {
    let (seed, execution) = setup_running_execution(&pool).await;

    let states = [
        ("transmitting", "decision_transmitting"),
        ("applied", "decision_applied"),
        ("open", "open"),
        ("not-applied", "decision_not_applied"),
        ("saved", "decision_saved"),
        ("closed", "closed_without_decision"),
    ];
    let mut ids = std::collections::HashMap::new();
    let mut tx = pool.begin().await?;
    for (offset, (name, state)) in states.iter().enumerate() {
        let id = Uuid::now_v7();
        canterlot_hub::requests::create_request_in_tx(
            &mut tx,
            &canterlot_hub::requests::NewRequest {
                id,
                conversation_id: seed.conversation_id,
                execution_id: execution.execution_id,
                generation: execution.generation,
                kind: RequestKind::Permission,
                native_request_id: format!("native-{name}"),
                request_payload: json!({"tool_name": "Bash"}),
                expires_at: None,
            },
        )
        .await?;
        sqlx::query(
            "update requests set state = $2, created_at = now() + make_interval(secs => $3) where id = $1",
        )
        .bind(id)
        .bind(state)
        .bind(offset as f64)
        .execute(&mut *tx)
        .await?;
        ids.insert(*name, id);
    }
    tx.commit().await?;

    let snap = snapshot::conversation(&pool, seed.owner_id, seed.conversation_id, 50)
        .await?
        .expect("snapshot must exist");

    let listed: Vec<(Uuid, String)> = snap
        .data
        .open_requests
        .iter()
        .map(|r| (r.id, r.state.clone()))
        .collect();
    assert_eq!(
        listed,
        vec![
            (ids["transmitting"], "decision_transmitting".to_owned()),
            (ids["open"], "open".to_owned()),
            (ids["saved"], "decision_saved".to_owned()),
        ],
        "незавершённые запросы по created_at, завершённые и закрытые исключены"
    );

    Ok(())
}

#[test]
fn events_schema_validates_request_opened_decided_closed() {
    let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let conv_id = Uuid::now_v7().to_string();
    let exec_id = Uuid::now_v7().to_string();
    let req_id = Uuid::now_v7().to_string();
    let win_id = Uuid::now_v7().to_string();

    // 1. request_opened
    let valid_opened = json!({
        "v": 1,
        "id": Uuid::now_v7().to_string(),
        "scope": format!("conversation:{conv_id}"),
        "scope_seq": "1",
        "scope_seq_from": "1",
        "committed_at": now.clone(),
        "committed_at_from": now.clone(),
        "conversation_id": conv_id,
        "execution_id": exec_id,
        "correlation_id": Uuid::now_v7().to_string(),
        "kind": "request_opened",
        "payload": {
            "request_id": req_id,
            "kind": "question",
            "payload": {
                "questions": [{"id": "q1", "text": "Deploy?"}]
            }
        }
    });
    assert!(
        validator("request_opened").is_valid(&valid_opened),
        "valid request_opened must pass schema"
    );

    let mut invalid_opened = valid_opened.clone();
    invalid_opened["payload"]["extra_field"] = json!("forbidden");
    assert!(
        !validator("request_opened").is_valid(&invalid_opened),
        "additionalProperties: false must reject extra fields"
    );

    // 2. request_decided
    let valid_decided = json!({
        "v": 1,
        "id": Uuid::now_v7().to_string(),
        "scope": format!("conversation:{conv_id}"),
        "scope_seq": "2",
        "scope_seq_from": "2",
        "committed_at": now.clone(),
        "committed_at_from": now.clone(),
        "conversation_id": conv_id,
        "execution_id": exec_id,
        "correlation_id": Uuid::now_v7().to_string(),
        "kind": "request_decided",
        "payload": {
            "request_id": req_id,
            "winner_decision_id": win_id,
            "decision": {
                "kind": "permission",
                "behavior": "allow"
            }
        }
    });
    assert!(
        validator("request_decided").is_valid(&valid_decided),
        "valid request_decided must pass schema"
    );

    let mut invalid_decided = valid_decided.clone();
    invalid_decided["payload"]
        .as_object_mut()
        .unwrap()
        .remove("winner_decision_id");
    assert!(
        !validator("request_decided").is_valid(&invalid_decided),
        "missing winner_decision_id must fail schema"
    );

    // 3. request_closed
    let valid_closed = json!({
        "v": 1,
        "id": Uuid::now_v7().to_string(),
        "scope": format!("conversation:{conv_id}"),
        "scope_seq": "3",
        "scope_seq_from": "3",
        "committed_at": now.clone(),
        "committed_at_from": now.clone(),
        "conversation_id": conv_id,
        "execution_id": exec_id,
        "correlation_id": Uuid::now_v7().to_string(),
        "kind": "request_closed",
        "payload": {
            "request_id": req_id,
            "reason": "applied"
        }
    });
    assert!(
        validator("request_closed").is_valid(&valid_closed),
        "valid request_closed must pass schema"
    );

    let mut invalid_closed = valid_closed.clone();
    invalid_closed["payload"]
        .as_object_mut()
        .unwrap()
        .remove("reason");
    assert!(
        !validator("request_closed").is_valid(&invalid_closed),
        "missing reason must fail schema"
    );
}

async fn sj_poison_record_rolls_back_synchronously(pool: PgPool) -> TestResult {
    let (seed, execution) = setup_running_execution(&pool).await;
    let journal = Uuid::now_v7();
    let ingest = Ingest::new(pool.clone());
    let records = JournalRecords {
        journal_id: journal.to_string(),
        records: vec![
            JournalRecord {
                seq: 1,
                body: Some(RecordBody {
                    body: Some(record_body::Body::JournalOpened(opened_body(&execution))),
                }),
            },
            JournalRecord { seq: 2, body: None },
        ],
    };
    let mut probe = pool.acquire().await?;
    for _ in 0..10 {
        let result = ingest
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Sj,
                &records,
            )
            .await;
        assert!(result.is_err(), "poison record must fail");
        // Курсор блокировался FOR UPDATE: пропуск — висячий откат.
        let free: Option<Uuid> = sqlx::query_scalar(
            "select machine_id from journal_cursors where journal_id=$1 for update skip locked",
        )
        .bind(journal)
        .fetch_optional(&mut *probe)
        .await?;
        assert!(free.is_some(), "cursor row still locked");
    }
    // Частичный прогресс первой записи при этом зафиксирован.
    let committed: i64 =
        sqlx::query_scalar("select committed_seq from journal_cursors where journal_id=$1")
            .bind(journal)
            .fetch_one(&pool)
            .await?;
    assert_eq!(committed, 1);
    Ok(())
}

async fn open_native_request(
    pool: &PgPool,
    ingest: &Ingest,
    seed: &Seed,
    execution: &executions::StartedExecution,
    journal: Uuid,
    seq: u64,
    native: &str,
) -> Uuid {
    let mut records = vec![record_body::Body::RequestOpened(RequestOpened {
        request_id: native.into(),
        execution_id: execution.execution_id.to_string(),
        generation: execution.generation as u64,
        kind: "permission".into(),
        payload_json: br#"{"tool_name":"Bash","command":"cargo test"}"#.to_vec(),
    })];
    if seq == 1 {
        records.insert(0, opened(execution));
    }
    let mut records = batch(journal, records);
    for (index, record) in records.records.iter_mut().enumerate() {
        record.seq = if seq == 1 { index as u64 + 1 } else { seq };
    }
    ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &records,
        )
        .await
        .unwrap();
    sqlx::query_scalar("select id from requests where execution_id = $1 and native_request_id = $2")
        .bind(execution.execution_id)
        .bind(native)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn decide(pool: &PgPool, seed: &Seed, request: Uuid, generation: i64) -> (Uuid, Uuid) {
    let mut tx = pool.begin().await.unwrap();
    let outcome = canterlot_hub::requests::save_decision_in_tx(
        &mut tx,
        seed.conversation_id,
        request,
        generation,
        &canterlot_proto::requests::DecisionPayload::Permission {
            behavior: canterlot_proto::requests::PermissionBehavior::Allow,
            message: None,
        },
        &Uuid::now_v7().to_string(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let canterlot_hub::requests::DecisionResult::Committed { row, command_id } = outcome else {
        panic!("decision must be committed");
    };
    (row.winner_decision_id.unwrap(), command_id)
}

fn cj(journal: Uuid, bodies: Vec<record_body::Body>) -> JournalRecords {
    batch(journal, bodies)
}

async fn cj_decision_not_applied_closes_request_and_keeps_control_journal_moving(
    pool: PgPool,
) -> TestResult {
    let (seed, execution) = setup_running_execution(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let request = open_native_request(
        &pool,
        &ingest,
        &seed,
        &execution,
        Uuid::now_v7(),
        1,
        "item_7/3",
    )
    .await;
    let (decision, command) = decide(&pool, &seed, request, execution.generation).await;
    // Управляющая служба отвечает отказом в CJ: исполнение уже не принимает решений.
    let outcome = ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &cj(
                Uuid::now_v7(),
                vec![
                    record_body::Body::DecisionNotApplied(DecisionNotApplied {
                        request_id: "item_7/3".into(),
                        decision_id: decision.to_string(),
                        reason: "request_closed".into(),
                    }),
                    // Отказ по неизвестному решению не останавливает журнал.
                    record_body::Body::DecisionNotApplied(DecisionNotApplied {
                        request_id: "item_8/1".into(),
                        decision_id: Uuid::now_v7().to_string(),
                        reason: "stale_generation".into(),
                    }),
                ],
            ),
        )
        .await;
    assert_eq!(
        outcome.map_err(|error| error.to_string()),
        Ok(IngestOutcome::Committed { up_to_seq: 2 })
    );
    let state: String = sqlx::query_scalar("select state from requests where id = $1")
        .bind(request)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "decision_not_applied");
    let (delivery, result): (String, Value) =
        sqlx::query_as("select delivery_state, result from commands where id = $1")
            .bind(command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(delivery, "completed");
    assert_eq!(
        result,
        json!({"applied": false, "reason": "request_closed"})
    );
    let closed: Vec<Value> = sqlx::query_scalar(
        "select payload from events where conversation_id = $1 and kind = 'request_closed'",
    )
    .bind(seed.conversation_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        closed,
        vec![json!({"request_id": request, "reason": "request_closed"})]
    );
    Ok(())
}

async fn sj(
    ingest: &Ingest,
    seed: &Seed,
    journal: Uuid,
    seq: &mut u64,
    bodies: Vec<record_body::Body>,
) {
    let mut records = batch(journal, bodies);
    for record in &mut records.records {
        *seq += 1;
        record.seq = *seq;
    }
    let outcome = ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &records,
        )
        .await
        .unwrap();
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: *seq });
}

fn applied(native: &str, decision: Uuid) -> record_body::Body {
    record_body::Body::DecisionApplied(DecisionApplied {
        request_id: native.into(),
        decision_id: decision.to_string(),
        proof_kind: "tool_result".into(),
        proof_payload_json: br#"{"ok":true}"#.to_vec(),
    })
}

fn closed(native: &str, reason: &str) -> record_body::Body {
    record_body::Body::RequestClosed(canterlot_proto::worker::v1::RequestClosed {
        request_id: native.into(),
        reason: reason.into(),
    })
}

async fn request_state(pool: &PgPool, request: Uuid) -> String {
    sqlx::query_scalar("select state from requests where id = $1")
        .bind(request)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn command_state(pool: &PgPool, command: Uuid) -> String {
    sqlx::query_scalar("select delivery_state from commands where id = $1")
        .bind(command)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn closed_events(pool: &PgPool, request: Uuid) -> usize {
    sqlx::query_scalar::<_, i64>(
        "select count(*) from events where kind = 'request_closed' and payload->>'request_id' = $1",
    )
    .bind(request.to_string())
    .fetch_one(pool)
    .await
    .unwrap() as usize
}

async fn decision_outcome_completes_only_the_command_of_its_request(pool: PgPool) {
    let (seed, execution) = setup_running_execution(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let journal = Uuid::now_v7();
    let first = open_native_request(&pool, &ingest, &seed, &execution, journal, 1, "toolu_a").await;
    let second =
        open_native_request(&pool, &ingest, &seed, &execution, journal, 3, "toolu_b").await;
    let (first_decision, first_command) = decide(&pool, &seed, first, execution.generation).await;
    let (_, second_command) = decide(&pool, &seed, second, execution.generation).await;
    let mut seq = 3;
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![applied("toolu_a", first_decision)],
    )
    .await;
    assert_eq!(request_state(&pool, first).await, "decision_applied");
    assert_eq!(command_state(&pool, first_command).await, "completed");
    assert_eq!(
        command_state(&pool, second_command).await,
        "pending",
        "the other request's decision must still be delivered"
    );
    assert_eq!(request_state(&pool, second).await, "decision_saved");
}

async fn decision_facts_respect_request_state_and_winner(pool: PgPool) {
    let (seed, execution) = setup_running_execution(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let journal = Uuid::now_v7();
    let closed_first =
        open_native_request(&pool, &ingest, &seed, &execution, journal, 1, "toolu_c").await;
    let decided =
        open_native_request(&pool, &ingest, &seed, &execution, journal, 3, "toolu_d").await;
    let cancelled =
        open_native_request(&pool, &ingest, &seed, &execution, journal, 4, "toolu_e").await;
    let mut seq = 4;
    // Поздний факт применения не открывает заново закрытый запрос, повтор закрытия не шлёт событие.
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![closed("toolu_c", "cancelled")],
    )
    .await;
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![
            applied("toolu_c", Uuid::now_v7()),
            closed("toolu_c", "cancelled"),
        ],
    )
    .await;
    assert_eq!(
        request_state(&pool, closed_first).await,
        "closed_without_decision"
    );
    assert_eq!(closed_events(&pool, closed_first).await, 1);
    // Чужое решение игнорируется; после применения поздние факты ничего не меняют.
    let (winner, command) = decide(&pool, &seed, decided, execution.generation).await;
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![applied("toolu_d", Uuid::now_v7())],
    )
    .await;
    assert_eq!(request_state(&pool, decided).await, "decision_saved");
    assert_eq!(command_state(&pool, command).await, "pending");
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![
            applied("toolu_d", winner),
            record_body::Body::DecisionNotApplied(DecisionNotApplied {
                request_id: "toolu_d".into(),
                decision_id: winner.to_string(),
                reason: "request_closed".into(),
            }),
            closed("toolu_d", "decided"),
        ],
    )
    .await;
    assert_eq!(request_state(&pool, decided).await, "decision_applied");
    assert_eq!(closed_events(&pool, decided).await, 1);
    // Закрытие на машине до передачи решения: решение не применено, команда погашена.
    let (_, command) = decide(&pool, &seed, cancelled, execution.generation).await;
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![closed("toolu_e", "cancelled")],
    )
    .await;
    assert_eq!(
        request_state(&pool, cancelled).await,
        "decision_not_applied"
    );
    assert_eq!(command_state(&pool, command).await, "completed");
}

async fn unconfirmed_decision_leaves_transmitting_and_late_proof_applies_it(pool: PgPool) {
    let (seed, execution) = setup_running_execution(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let journal = Uuid::now_v7();
    let request =
        open_native_request(&pool, &ingest, &seed, &execution, journal, 1, "toolu_u").await;
    let (winner, command) = decide(&pool, &seed, request, execution.generation).await;
    let mut seq = 2;
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![
            record_body::Body::DecisionTransmissionStarted(DecisionTransmissionStarted {
                request_id: "toolu_u".into(),
                decision_id: winner.to_string(),
                machine_time_ms: 1,
            }),
            record_body::Body::DecisionUnconfirmed(
                canterlot_proto::worker::v1::DecisionUnconfirmed {
                    request_id: "toolu_u".into(),
                    decision_id: winner.to_string(),
                    reason: "undetermined".into(),
                },
            ),
        ],
    )
    .await;
    assert_eq!(request_state(&pool, request).await, "decision_unconfirmed");
    assert_eq!(command_state(&pool, command).await, "completed");
    let reasons = || async {
        sqlx::query_scalar::<_, String>(
            "select payload->>'reason' from events where kind = 'request_closed' and payload->>'request_id' = $1 order by id",
        )
        .bind(request.to_string())
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    assert_eq!(reasons().await, ["unconfirmed"]);
    let snapshot = snapshot::conversation(&pool, seed.owner_id, seed.conversation_id, 10)
        .await
        .unwrap()
        .unwrap();
    assert!(snapshot.data.open_requests.is_empty());
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![applied("toolu_u", winner)],
    )
    .await;
    assert_eq!(request_state(&pool, request).await, "decision_applied");
    assert_eq!(reasons().await, ["unconfirmed", "applied"]);
}

/// Неподтверждённое решение снимает удержание запросом, но опубликованная фаза
/// `awaiting_permission` сама не сбрасывается: следующий проход диспетчеризации
/// возвращает удержание по фазе, и «Отправить сейчас» остаётся закрытым молчащим
/// CLI. Сброс приходит отдельным фактом фазы от воркера (`unknown` — точная фаза
/// адаптера неизвестна, открытого запроса нет), и тогда удержание не возвращается.
async fn unconfirmed_decision_keeps_awaiting_phase_until_worker_clears_it(pool: PgPool) {
    let (seed, execution) = setup_running_execution(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let journal = Uuid::now_v7();
    let request =
        open_native_request(&pool, &ingest, &seed, &execution, journal, 1, "toolu_w").await;
    let phase = |name: &str| {
        record_body::Body::PhaseChanged(PhaseChanged {
            execution_id: execution.execution_id.to_string(),
            phase: name.into(),
            ..Default::default()
        })
    };
    let mut seq = 2;
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![phase("awaiting_permission")],
    )
    .await;
    assert_eq!(
        execution_phase(&pool, execution.execution_id)
            .await
            .as_deref(),
        Some("awaiting_permission")
    );
    let (winner, _) = decide(&pool, &seed, request, execution.generation).await;
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![
            record_body::Body::DecisionTransmissionStarted(DecisionTransmissionStarted {
                request_id: "toolu_w".into(),
                decision_id: winner.to_string(),
                machine_time_ms: 1,
            }),
            record_body::Body::DecisionUnconfirmed(
                canterlot_proto::worker::v1::DecisionUnconfirmed {
                    request_id: "toolu_w".into(),
                    decision_id: winner.to_string(),
                    reason: "undetermined".into(),
                },
            ),
        ],
    )
    .await;
    assert_eq!(request_state(&pool, request).await, "decision_unconfirmed");
    assert!(
        !holds(&pool, seed.conversation_id)
            .await
            .contains(&HoldReason::AwaitingUserRequest),
        "closing by the unconfirmed fact releases the request hold"
    );
    // Фаза ожидания в БД жива: диспетчеризация возвращает удержание по ней.
    assert_eq!(
        execution_phase(&pool, execution.execution_id)
            .await
            .as_deref(),
        Some("awaiting_permission")
    );
    let dispatched = |gate_capabilities: Vec<String>| GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: gate_capabilities,
    };
    dispatch::dispatch_next(
        &pool,
        seed.conversation_id,
        dispatched(vec!["pilot_v1".into()]),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(
        holds(&pool, seed.conversation_id)
            .await
            .contains(&HoldReason::AwaitingUserRequest),
        "the stale awaiting phase re-arms the hold on the next dispatch pass"
    );
    // Воркер публикует сброс фазы: открытого запроса нет, фаза больше не ожидание.
    sj(&ingest, &seed, journal, &mut seq, vec![phase("unknown")]).await;
    assert_eq!(
        execution_phase(&pool, execution.execution_id)
            .await
            .as_deref(),
        Some("unknown")
    );
    let snapshot = snapshot::conversation(&pool, seed.owner_id, seed.conversation_id, 10)
        .await
        .unwrap()
        .unwrap();
    assert!(snapshot.data.open_requests.is_empty());
    dispatch::dispatch_next(
        &pool,
        seed.conversation_id,
        dispatched(vec!["pilot_v1".into()]),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(
        !holds(&pool, seed.conversation_id)
            .await
            .contains(&HoldReason::AwaitingUserRequest),
        "the cleared phase does not re-arm the hold"
    );
}

/// Настоящий «Отправить сейчас» в идущий ход: пока опубликованная фаза —
/// ожидание, гейт отказывает, хотя неподтверждённое решение запрос уже закрыло;
/// после сброса фазы воркером (`unknown`) тот же ввод вливается.
async fn send_now_after_unconfirmed_and_cleared_phase(pool: PgPool) {
    let (seed, execution) = setup_running_execution(&pool).await;
    sqlx::query("update conversations set harness = 'claude_code' where id = $1")
        .bind(seed.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
    let submit = |text: &str, key: Uuid| SubmitInput {
        owner_id: seed.owner_id,
        conversation_id: seed.conversation_id,
        idempotency_key: key.to_string(),
        content: vec![ContentBlock::Text { text: text.into() }],
        received_at: Utc::now(),
        correlation_id: Uuid::now_v7(),
        origin: None,
    };
    let first = submit_input(&pool, submit("first", Uuid::now_v7()))
        .await
        .unwrap();
    let second = submit_input(&pool, submit("second", Uuid::now_v7()))
        .await
        .unwrap();
    let gate = GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into(), "send_now_v1".into()],
    };
    let dispatched = dispatch::dispatch_next(&pool, seed.conversation_id, gate, Uuid::now_v7())
        .await
        .unwrap();
    assert!(
        matches!(dispatched, DispatchOutcome::Dispatched { .. }),
        "{dispatched:?}"
    );
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&pool, first.command_id, 1, receipt, Uuid::now_v7())
            .await
            .unwrap();
    }
    let ingest = Ingest::new(pool.clone());
    let journal = Uuid::now_v7();
    let request =
        open_native_request(&pool, &ingest, &seed, &execution, journal, 1, "toolu_sn").await;
    let phase = |name: &str| {
        record_body::Body::PhaseChanged(PhaseChanged {
            execution_id: execution.execution_id.to_string(),
            phase: name.into(),
            ..Default::default()
        })
    };
    let mut seq = 2;
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![phase("awaiting_permission")],
    )
    .await;
    let (winner, _) = decide(&pool, &seed, request, execution.generation).await;
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![
            record_body::Body::DecisionTransmissionStarted(DecisionTransmissionStarted {
                request_id: "toolu_sn".into(),
                decision_id: winner.to_string(),
                machine_time_ms: 1,
            }),
            record_body::Body::DecisionUnconfirmed(
                canterlot_proto::worker::v1::DecisionUnconfirmed {
                    request_id: "toolu_sn".into(),
                    decision_id: winner.to_string(),
                    reason: "undetermined".into(),
                },
            ),
        ],
    )
    .await;
    assert_eq!(request_state(&pool, request).await, "decision_unconfirmed");
    assert_eq!(
        execution_phase(&pool, execution.execution_id)
            .await
            .as_deref(),
        Some("awaiting_permission")
    );
    let caps = vec!["send_now_v1".to_string()];
    let refused = request_send_now(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        second.input_id,
        "sn-before-clear",
        Uuid::now_v7(),
        &caps,
    )
    .await;
    assert!(
        matches!(
            refused,
            Err(ControlError::InvalidRequest {
                reason: "request_open"
            })
        ),
        "the stale awaiting phase refuses send-now before the worker clears it: {refused:?}"
    );
    sj(&ingest, &seed, journal, &mut seq, vec![phase("unknown")]).await;
    let outcome = request_send_now(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        second.input_id,
        "sn-after-clear",
        Uuid::now_v7(),
        &caps,
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, SendNowOutcome::Requested { .. }),
        "send-now is accepted once the worker clears the phase: {outcome:?}"
    );
}

async fn execution_phase(pool: &PgPool, execution_id: Uuid) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>("select phase from executions where id = $1")
        .bind(execution_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn holds(pool: &PgPool, conversation: Uuid) -> Vec<HoldReason> {
    sqlx::query_scalar::<_, sqlx::types::Json<Vec<HoldReason>>>(
        "select hold_reasons from queue_state where conversation_id = $1",
    )
    .bind(conversation)
    .fetch_one(pool)
    .await
    .unwrap()
    .0
}

async fn closed_reason(pool: &PgPool, request: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "select payload->>'reason' from events where kind = 'request_closed' and payload->>'request_id' = $1 order by id",
    )
    .bind(request.to_string())
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn ended_execution_closes_its_requests_and_releases_the_queue(pool: PgPool) {
    let (seed, execution) = setup_running_execution(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let journal = Uuid::now_v7();
    let open = open_native_request(&pool, &ingest, &seed, &execution, journal, 1, "toolu_o").await;
    let saved = open_native_request(&pool, &ingest, &seed, &execution, journal, 3, "toolu_s").await;
    let sent = open_native_request(&pool, &ingest, &seed, &execution, journal, 4, "toolu_t").await;
    let (_, saved_command) = decide(&pool, &seed, saved, execution.generation).await;
    let (winner, sent_command) = decide(&pool, &seed, sent, execution.generation).await;
    let mut seq = 4;
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![record_body::Body::DecisionTransmissionStarted(
            DecisionTransmissionStarted {
                request_id: "toolu_t".into(),
                decision_id: winner.to_string(),
                machine_time_ms: 1,
            },
        )],
    )
    .await;
    assert!(
        holds(&pool, seed.conversation_id)
            .await
            .contains(&HoldReason::AwaitingUserRequest)
    );
    // Машина перезагрузилась: исполнение закончилось без RequestClosed от сопровождения.
    executions::set_state(
        &pool,
        execution.execution_id,
        ExecutionState::Stopped,
        Some("machine_rebooted"),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(request_state(&pool, open).await, "closed_without_decision");
    assert_eq!(request_state(&pool, saved).await, "decision_not_applied");
    assert_eq!(request_state(&pool, sent).await, "decision_unconfirmed");
    assert_eq!(command_state(&pool, saved_command).await, "completed");
    assert_eq!(command_state(&pool, sent_command).await, "completed");
    assert_eq!(closed_reason(&pool, open).await, ["execution_ended"]);
    assert_eq!(closed_reason(&pool, saved).await, ["execution_ended"]);
    assert_eq!(closed_reason(&pool, sent).await, ["unconfirmed"]);
    assert!(
        !holds(&pool, seed.conversation_id)
            .await
            .contains(&HoldReason::AwaitingUserRequest)
    );
    let snapshot = snapshot::conversation(&pool, seed.owner_id, seed.conversation_id, 10)
        .await
        .unwrap()
        .unwrap();
    assert!(snapshot.data.open_requests.is_empty());
    // Новое поколение не держится старыми запросами.
    let next = executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(&pool, next.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    let gate = GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into()],
    };
    let outcome = dispatch::dispatch_next(&pool, seed.conversation_id, gate, Uuid::now_v7())
        .await
        .unwrap();
    assert!(
        !matches!(&outcome, DispatchOutcome::Blocked(reasons) if reasons.iter().any(|r| matches!(r, BlockReason::Held(h) if h.contains(&HoldReason::AwaitingUserRequest)))),
        "{outcome:?}"
    );
    // Поздний RequestOpened завершённого исполнения не открывает карточку заново.
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![record_body::Body::RequestOpened(RequestOpened {
            request_id: "toolu_late".into(),
            execution_id: execution.execution_id.to_string(),
            generation: execution.generation as u64,
            kind: "permission".into(),
            payload_json: b"{}".to_vec(),
        })],
    )
    .await;
    let open_rows: i64 = sqlx::query_scalar(
        "select count(*) from requests where conversation_id = $1 and state = 'open'",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(open_rows, 0);
    assert!(
        !holds(&pool, seed.conversation_id)
            .await
            .contains(&HoldReason::AwaitingUserRequest)
    );
}

async fn owner_lost_execution_closes_its_open_requests(pool: PgPool) {
    let (seed, execution) = setup_running_execution(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let request = open_native_request(
        &pool,
        &ingest,
        &seed,
        &execution,
        Uuid::now_v7(),
        1,
        "toolu_l",
    )
    .await;
    // Сверка без этого исполнения: сопровождение потеряно.
    ingest
        .reconcile(seed.machine_id, &Default::default())
        .await
        .unwrap();
    let state: String = sqlx::query_scalar("select state from executions where id = $1")
        .bind(execution.execution_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "owner_lost");
    assert_eq!(
        request_state(&pool, request).await,
        "closed_without_decision"
    );
    assert_eq!(closed_reason(&pool, request).await, ["owner_lost"]);
    assert!(
        !holds(&pool, seed.conversation_id)
            .await
            .contains(&HoldReason::AwaitingUserRequest)
    );
}

async fn decision_stored_on_the_machine_is_unconfirmed_when_the_owner_is_lost(pool: PgPool) {
    let (seed, execution) = setup_running_execution(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let journal = Uuid::now_v7();
    let stored =
        open_native_request(&pool, &ingest, &seed, &execution, journal, 1, "toolu_m").await;
    let queued =
        open_native_request(&pool, &ingest, &seed, &execution, journal, 3, "toolu_q").await;
    let (winner, stored_command) = decide(&pool, &seed, stored, execution.generation).await;
    let (_, queued_command) = decide(&pool, &seed, queued, execution.generation).await;
    sqlx::query("update commands set delivery_state = 'stored_on_machine' where id = $1")
        .bind(stored_command)
        .execute(&pool)
        .await
        .unwrap();

    // Управляющий поток обогнал журнал сессии: факты передачи ещё не доехали.
    ingest
        .reconcile(seed.machine_id, &Default::default())
        .await
        .unwrap();

    assert_eq!(request_state(&pool, stored).await, "decision_unconfirmed");
    assert_eq!(closed_reason(&pool, stored).await, ["unconfirmed"]);
    assert_eq!(command_state(&pool, stored_command).await, "completed");
    let result: Value = sqlx::query_scalar("select result from commands where id = $1")
        .bind(stored_command)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(result["applied"], Value::Null);
    assert_eq!(request_state(&pool, queued).await, "decision_not_applied");
    assert_eq!(closed_reason(&pool, queued).await, ["owner_lost"]);
    assert_eq!(command_state(&pool, queued_command).await, "completed");

    // Опоздавший журнал доказывает применение.
    let mut seq = 3;
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![applied("toolu_m", winner)],
    )
    .await;
    assert_eq!(request_state(&pool, stored).await, "decision_applied");
    assert_eq!(
        closed_reason(&pool, stored).await,
        ["unconfirmed", "applied"]
    );
}

fn not_applied(native: &str, decision: Uuid, reason: &str) -> record_body::Body {
    record_body::Body::DecisionNotApplied(DecisionNotApplied {
        request_id: native.into(),
        decision_id: decision.to_string(),
        reason: reason.into(),
    })
}

async fn resent_decision_refused_as_already_transmitted_keeps_request_state(pool: PgPool) {
    let (seed, execution) = setup_running_execution(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let journal = Uuid::now_v7();
    let request =
        open_native_request(&pool, &ingest, &seed, &execution, journal, 1, "toolu_r").await;
    let (winner, command) = decide(&pool, &seed, request, execution.generation).await;
    let mut seq = 2;
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![record_body::Body::DecisionTransmissionStarted(
            DecisionTransmissionStarted {
                request_id: "toolu_r".into(),
                decision_id: winner.to_string(),
                machine_time_ms: 1,
            },
        )],
    )
    .await;
    // После переподключения повторно присланная команда отклоняется как уже переданная:
    // исход первой передачи ещё впереди.
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![not_applied("toolu_r", winner, "already_transmitted")],
    )
    .await;
    assert_eq!(request_state(&pool, request).await, "decision_transmitting");
    assert_eq!(command_state(&pool, command).await, "pending");
    assert!(closed_reason(&pool, request).await.is_empty());
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![applied("toolu_r", winner)],
    )
    .await;
    // Тот же отказ после применения и из CJ не откатывает решение.
    sj(
        &ingest,
        &seed,
        journal,
        &mut seq,
        vec![not_applied("toolu_r", winner, "already_transmitted")],
    )
    .await;
    let outcome = ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &cj(
                Uuid::now_v7(),
                vec![not_applied("toolu_r", winner, "already_transmitted")],
            ),
        )
        .await
        .unwrap();
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 1 });
    assert_eq!(request_state(&pool, request).await, "decision_applied");
    assert_eq!(closed_reason(&pool, request).await, ["applied"]);
}

async fn nul_in_request_payload_does_not_wedge_the_session_journal(pool: PgPool) {
    let (seed, execution) = setup_running_execution(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let journal = Uuid::now_v7();
    let outcome = ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                journal,
                vec![
                    opened(&execution),
                    record_body::Body::RequestOpened(RequestOpened {
                        request_id: "toolu_nul".into(),
                        execution_id: execution.execution_id.to_string(),
                        generation: execution.generation as u64,
                        kind: "permission".into(),
                        payload_json:
                            br#"{"tool_name":"Write","input":{"content":"a\u0000b","n\u0000":1}}"#
                                .to_vec(),
                    }),
                ],
            ),
        )
        .await
        .map_err(|error| error.to_string());
    assert_eq!(outcome, Ok(IngestOutcome::Committed { up_to_seq: 2 }));
    let payload: Value = sqlx::query_scalar(
        "select request_payload from requests where native_request_id = 'toolu_nul'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        payload,
        json!({"tool_name":"Write","input":{"content":"ab","n":1}})
    );
}

/// Ждёт, пока фоновая транзакция встанет на блокировке строки или завершится.
async fn blocked_or_done<T>(pool: &PgPool, task: &tokio::task::JoinHandle<T>) {
    for _ in 0..300 {
        let waiting: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if task.is_finished() || waiting > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("background transaction neither blocked nor finished");
}

async fn request_opened_after_events_in_one_batch_does_not_invert_lock_order(pool: PgPool) {
    let (seed, execution) = setup_running_execution(&pool).await;
    // Решение владельца: строка разговора, затем счётчик событий разговора.
    let mut decision = pool.begin().await.unwrap();
    sqlx::query("select id from conversations where id = $1 for no key update")
        .bind(seed.conversation_id)
        .execute(&mut *decision)
        .await
        .unwrap();
    let batch_task = {
        let ingest = Ingest::new(pool.clone());
        let (machine, credential) = (seed.machine_id, seed.credential_digest());
        let records = batch(
            Uuid::now_v7(),
            vec![
                opened(&execution),
                record_body::Body::PhaseChanged(canterlot_proto::worker::v1::PhaseChanged {
                    execution_id: execution.execution_id.to_string(),
                    phase: "awaiting_permission".into(),
                    ..Default::default()
                }),
                record_body::Body::RequestOpened(RequestOpened {
                    request_id: "toolu_lock".into(),
                    execution_id: execution.execution_id.to_string(),
                    generation: execution.generation as u64,
                    kind: "permission".into(),
                    payload_json: b"{}".to_vec(),
                }),
            ],
        );
        tokio::spawn(async move {
            ingest
                .apply_batch(machine, &credential, JournalKind::Sj, &records)
                .await
                .map_err(|error| error.to_string())
        })
    };
    blocked_or_done(&pool, &batch_task).await;
    let appended = canterlot_hub::events::append(
        &mut decision,
        canterlot_hub::events::NewEvent {
            scope: canterlot_hub::events::Scope::Conversation {
                id: seed.conversation_id,
            },
            kind: "request_decided",
            conversation_id: Some(seed.conversation_id),
            execution_id: Some(execution.execution_id),
            payload: json!({}),
            correlation_id: Uuid::now_v7(),
        },
    )
    .await
    .map(|_| ())
    .map_err(|error| error.to_string());
    let committed = decision.commit().await.map_err(|error| error.to_string());
    let batch_result = batch_task.await.unwrap();
    assert_eq!(
        (appended, committed, batch_result),
        (
            Ok(()),
            Ok(()),
            Ok(IngestOutcome::Committed { up_to_seq: 3 })
        )
    );
}

async fn cj_decision_fact_of_another_machine_changes_nothing(pool: PgPool) {
    let (seed, execution) = setup_running_execution(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let request = open_native_request(
        &pool,
        &ingest,
        &seed,
        &execution,
        Uuid::now_v7(),
        1,
        "toolu_f",
    )
    .await;
    let (winner, command) = decide(&pool, &seed, request, execution.generation).await;
    let stranger = testkit::seed(&pool).await;
    let outcome = ingest
        .apply_batch(
            stranger.machine_id,
            &stranger.credential_digest(),
            JournalKind::Cj,
            &cj(
                Uuid::now_v7(),
                vec![not_applied("toolu_f", winner, "request_closed")],
            ),
        )
        .await
        .unwrap();
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 1 });
    assert_eq!(request_state(&pool, request).await, "decision_saved");
    assert_eq!(command_state(&pool, command).await, "pending");
}

async fn decision_command_rejected_by_the_worker_closes_the_request(pool: PgPool) {
    let (seed, execution) = setup_running_execution(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let request = open_native_request(
        &pool,
        &ingest,
        &seed,
        &execution,
        Uuid::now_v7(),
        1,
        "toolu_w",
    )
    .await;
    let (_, command) = decide(&pool, &seed, request, execution.generation).await;
    let attempt: i32 = sqlx::query_scalar("select dispatch_attempt from commands where id = $1")
        .bind(command)
        .fetch_one(&pool)
        .await
        .unwrap();
    ingest
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Cj,
            &cj(
                Uuid::now_v7(),
                vec![record_body::Body::CommandRejected(
                    canterlot_proto::worker::v1::CommandRejected {
                        command_id: command.to_string(),
                        dispatch_attempt: attempt as u32,
                        reason: "unsupported_command".into(),
                    },
                )],
            ),
        )
        .await
        .unwrap();
    assert_eq!(request_state(&pool, request).await, "decision_not_applied");
    assert_eq!(closed_reason(&pool, request).await, ["unsupported_command"]);
    assert!(
        !holds(&pool, seed.conversation_id)
            .await
            .contains(&HoldReason::AwaitingUserRequest)
    );
    let (delivery, payload): (String, Value) =
        sqlx::query_as("select delivery_state, payload from commands where id = $1")
            .bind(command)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(delivery, "completed");
    assert!(payload.get("decision_payload").is_none(), "{payload}");
}

/// Запросы владельцу: только хаб открывает и закрывает свои, место в истории,
/// событие WSS, ожидание владельца, удержание очереди и его снятие.
/// Перед каждым случаем база возвращается к снимку пустой базы.
#[tokio::test]
async fn request_open_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        worker_journal_cannot_open_hub_owned_requests,
        worker_journal_cannot_close_hub_owned_requests,
        request_keeps_its_place_in_history_among_the_blocks,
        open_request_of_a_stopped_execution_comes_back_closed_in_history,
        ingest_request_opened_inserts_request_row_and_emits_wss_event,
        open_request_sets_activity_waiting_for_user_with_question_summary,
        waiting_for_user_with_open_request_is_immune_from_stalled,
        open_request_places_awaiting_user_request_queue_hold,
        terminal_decision_applied_clears_queue_hold_and_emits_request_closed,
    );
}

/// Снимок с открытыми запросами, передача решения, отравленная запись SJ, решение
/// не применено, итог только своей команды, неподтверждённое решение.
/// Перед каждым случаем база возвращается к снимку пустой базы.
#[tokio::test]
async fn decision_transmit_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        conversation_snapshot_includes_open_requests,
        decision_transmission_started_emits_request_transmitting_event,
        snapshot_open_requests_include_saved_and_transmitting_requests,
        sj_poison_record_rolls_back_synchronously,
        cj_decision_not_applied_closes_request_and_keeps_control_journal_moving,
        decision_outcome_completes_only_the_command_of_its_request,
        decision_facts_respect_request_state_and_winner,
        unconfirmed_decision_leaves_transmitting_and_late_proof_applies_it,
        unconfirmed_decision_keeps_awaiting_phase_until_worker_clears_it,
        send_now_after_unconfirmed_and_cleared_phase,
        ended_execution_closes_its_requests_and_releases_the_queue,
    );
}

/// Потерянный владелец, повторно отправленное решение, NUL в запросе, порядок
/// замков в пакете, чужая машина, отказ воркера.
/// Перед каждым случаем база возвращается к снимку пустой базы.
#[tokio::test]
async fn lost_owner_and_refusal_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        owner_lost_execution_closes_its_open_requests,
        decision_stored_on_the_machine_is_unconfirmed_when_the_owner_is_lost,
        resent_decision_refused_as_already_transmitted_keeps_request_state,
        nul_in_request_payload_does_not_wedge_the_session_journal,
        request_opened_after_events_in_one_batch_does_not_invert_lock_order,
        cj_decision_fact_of_another_machine_changes_nothing,
        decision_command_rejected_by_the_worker_closes_the_request,
    );
}
