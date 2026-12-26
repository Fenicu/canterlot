#![forbid(unsafe_code)]

//! Застрявшая сессия: факт воркера ставит очередь на паузу, владелец просит сжатие,
//! итог сжатия снимает паузу. Переполнение контекста идёт тем же путём после возобновления.

use canterlot_hub::{
    delivery::{
        control::{self, CompactOutcome, ControlError},
        dispatch::{BlockReason, DispatchOutcome, GateInputs, dispatch_next},
        submit::{ContentBlock, SubmitInput, submit_input},
    },
    executions,
    grpc::Ingest as _,
    ingest::{Ingest, IngestOutcome, JournalKind},
    model::{CompactionProgress, ExecutionState, PauseReason},
    outbox::{self, CommandRow},
    testkit::{self, Seed},
};
use canterlot_proto::worker::v1::{
    CommandStored, CompactionEvent, CompactionState, CompactionStatus, ContextProgress,
    InputAccepted, JournalOpened, JournalRecord, JournalRecords, RecordBody, RequestOpened, RunEnd,
    RunFinished, SessionStuck, command, record_body::Body,
};
use sqlx::PgPool;
use uuid::Uuid;

fn records(journal_id: Uuid, from: u64, bodies: Vec<Body>) -> JournalRecords {
    JournalRecords {
        journal_id: journal_id.to_string(),
        records: bodies
            .into_iter()
            .enumerate()
            .map(|(offset, body)| JournalRecord {
                seq: from + offset as u64,
                body: Some(RecordBody { body: Some(body) }),
            })
            .collect(),
    }
}

async fn apply(pool: &PgPool, seed: &Seed, batch: &JournalRecords) -> IngestOutcome {
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            batch,
        )
        .await
        .unwrap()
}

struct Run {
    seed: Seed,
    execution: executions::StartedExecution,
    journal: Uuid,
    seq: u64,
}

impl Run {
    async fn start(pool: &PgPool) -> Self {
        let seed = testkit::seed(pool).await;
        let execution =
            executions::start(pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
                .await
                .unwrap();
        for state in [ExecutionState::Starting, ExecutionState::Running] {
            executions::set_state(pool, execution.execution_id, state, None, Uuid::now_v7())
                .await
                .unwrap();
        }
        let journal = Uuid::now_v7();
        let mut run = Self {
            seed,
            execution,
            journal,
            seq: 0,
        };
        let opened = Body::JournalOpened(JournalOpened {
            execution_id: run.execution.execution_id.to_string(),
            generation: run.execution.generation as u64,
            supervisor_protocol_version: 1,
        });
        run.send(pool, opened).await;
        run
    }

    async fn send(&mut self, pool: &PgPool, body: Body) {
        self.seq += 1;
        let batch = records(self.journal, self.seq, vec![body]);
        assert_eq!(
            apply(pool, &self.seed, &batch).await,
            IngestOutcome::Committed {
                up_to_seq: self.seq
            }
        );
    }

    async fn stuck(&mut self, pool: &PgPool) {
        let fact = Body::SessionStuck(SessionStuck {
            execution_id: self.execution.execution_id.to_string(),
            generation: self.execution.generation as u64,
        });
        self.send(pool, fact).await;
    }

    /// Исполнение упало переполнением контекста: тот же переход, что приносит воркер.
    async fn overflow(&self, pool: &PgPool) {
        for (state, outcome) in [
            (ExecutionState::Stopping, None),
            (ExecutionState::Failed, Some("context_exhausted")),
        ] {
            executions::set_state(
                pool,
                self.execution.execution_id,
                state,
                outcome,
                Uuid::now_v7(),
            )
            .await
            .unwrap();
        }
    }

    /// Новое исполнение той же беседы; очередь и её паузы остаются как есть.
    async fn resume(&mut self, pool: &PgPool) {
        self.execution = executions::start(
            pool,
            self.seed.owner_id,
            self.seed.conversation_id,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        for state in [ExecutionState::Starting, ExecutionState::Running] {
            executions::set_state(
                pool,
                self.execution.execution_id,
                state,
                None,
                Uuid::now_v7(),
            )
            .await
            .unwrap();
        }
        self.journal = Uuid::now_v7();
        self.seq = 0;
        let opened = Body::JournalOpened(JournalOpened {
            execution_id: self.execution.execution_id.to_string(),
            generation: self.execution.generation as u64,
            supervisor_protocol_version: 1,
        });
        self.send(pool, opened).await;
    }

    async fn status(&mut self, pool: &PgPool, command: Uuid, state: CompactionState) {
        let fact = Body::CompactionStatus(CompactionStatus {
            command_id: command.to_string(),
            dispatch_attempt: 0,
            state: state.into(),
        });
        self.send(pool, fact).await;
    }

    async fn progress(&mut self, pool: &PgPool, tokens: u64, window: u64) {
        let fact = Body::ContextProgress(ContextProgress {
            execution_id: self.execution.execution_id.to_string(),
            generation: self.execution.generation as u64,
            context_tokens: tokens,
            context_window_tokens: window,
        });
        self.send(pool, fact).await;
    }

    async fn compaction(
        &mut self,
        pool: &PgPool,
        started: bool,
        ok: bool,
        pre_tokens: u64,
    ) -> Uuid {
        let id = Uuid::now_v7();
        let fact = Body::CompactionEvent(CompactionEvent {
            id: id.to_string(),
            execution_id: self.execution.execution_id.to_string(),
            generation: self.execution.generation as u64,
            started,
            manual: true,
            ok,
            pre_tokens,
        });
        self.send(pool, fact).await;
        id
    }

    async fn context(&self, pool: &PgPool) -> (Option<i64>, Option<i64>) {
        sqlx::query_as("select context_tokens, context_window_tokens from executions where id = $1")
            .bind(self.execution.execution_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn last_context_payload(&self, pool: &PgPool) -> serde_json::Value {
        sqlx::query_scalar(
            "select payload from events where kind = 'context_changed' \
             and conversation_id = $1 order by scope_seq desc limit 1",
        )
        .bind(self.seed.conversation_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn pauses(&self, pool: &PgPool) -> Vec<PauseReason> {
        let row: (sqlx::types::Json<Vec<PauseReason>>,) =
            sqlx::query_as("select pause_reasons from queue_state where conversation_id = $1")
                .bind(self.seed.conversation_id)
                .fetch_one(pool)
                .await
                .unwrap();
        row.0.0
    }

    async fn compact(&self, pool: &PgPool, key: &str) -> Result<CompactOutcome, ControlError> {
        control::request_compaction(
            pool,
            self.seed.owner_id,
            self.seed.conversation_id,
            key,
            Uuid::now_v7(),
        )
        .await
    }
}

fn stuck(compaction: Option<CompactionProgress>) -> PauseReason {
    PauseReason::SessionStuck { compaction }
}

fn overflowed(compaction: Option<CompactionProgress>) -> Vec<PauseReason> {
    vec![
        PauseReason::FatalError,
        PauseReason::ContextExhausted { compaction },
    ]
}

fn id_of(outcome: CompactOutcome) -> Uuid {
    match outcome {
        CompactOutcome::Requested { command_id }
        | CompactOutcome::AlreadyRequested { command_id } => command_id,
    }
}

const KEY: &str = "0191d2f0-0000-7000-8000-000000000001";
const OTHER_KEY: &str = "0191d2f0-0000-7000-8000-000000000002";

#[tokio::test]
async fn request_makes_one_command_and_a_repeat_changes_nothing() {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::start(&pool).await;
    run.stuck(&pool).await;
    let first = run.compact(&pool, KEY).await.unwrap();
    let CompactOutcome::Requested { command_id } = first else {
        panic!("{first:?}");
    };
    assert_eq!(
        run.pauses(&pool).await,
        vec![stuck(Some(CompactionProgress::Requested))]
    );
    assert_eq!(run.compact(&pool, KEY).await.unwrap(), first, "same key");
    assert_eq!(
        run.compact(&pool, OTHER_KEY).await.unwrap(),
        CompactOutcome::AlreadyRequested { command_id }
    );
    let row: (String, Uuid, i64) = sqlx::query_as(
        "select kind, execution_id, execution_generation from commands where id = $1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "compact_session".to_owned(),
            run.execution.execution_id,
            run.execution.generation
        )
    );
}

#[tokio::test]
async fn finished_compaction_lifts_the_pause() {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::start(&pool).await;
    run.stuck(&pool).await;
    let command = id_of(run.compact(&pool, KEY).await.unwrap());
    run.status(&pool, command, CompactionState::SentToAgent)
        .await;
    assert_eq!(
        run.pauses(&pool).await,
        vec![stuck(Some(CompactionProgress::Requested))]
    );
    run.status(&pool, command, CompactionState::Completed).await;
    assert_eq!(run.pauses(&pool).await, vec![]);
    let row: (String, serde_json::Value) =
        sqlx::query_as("select delivery_state, result from commands where id = $1")
            .bind(command)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row.0, "completed");
    assert_eq!(row.1["status"], "completed");
}

#[tokio::test]
async fn completed_manual_compaction_with_timeline_episode_clears_pause() {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::start(&pool).await;
    run.stuck(&pool).await;
    let command = id_of(run.compact(&pool, KEY).await.unwrap());
    run.status(&pool, command, CompactionState::SentToAgent)
        .await;
    let episode = Uuid::now_v7();
    let execution_id = run.execution.execution_id.to_string();
    let generation = run.execution.generation as u64;
    for (started, ok, pre_tokens) in [(true, false, 0), (false, true, 9_000)] {
        run.send(
            &pool,
            Body::CompactionEvent(CompactionEvent {
                id: episode.to_string(),
                execution_id: execution_id.clone(),
                generation,
                started,
                manual: true,
                ok,
                pre_tokens,
            }),
        )
        .await;
    }
    run.status(&pool, command, CompactionState::Completed).await;
    assert_eq!(run.pauses(&pool).await, vec![]);
    let row: (String, Option<i64>, Option<bool>) =
        sqlx::query_as("select trigger, pre_tokens, ok from compactions where id = $1")
            .bind(episode)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row, ("manual".to_owned(), Some(9_000), Some(true)));
    let commands: (String, serde_json::Value) =
        sqlx::query_as("select delivery_state, result from commands where id = $1")
            .bind(command)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(commands.0, "completed");
    assert_eq!(commands.1["status"], "completed");
}

#[tokio::test]
async fn context_overflow_names_the_pause_and_compaction_lifts_it() {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::start(&pool).await;
    run.overflow(&pool).await;
    assert_eq!(run.pauses(&pool).await, overflowed(None));
    // Без живого исполнения сжимать нечем.
    assert!(run.compact(&pool, KEY).await.is_err());

    run.resume(&pool).await;
    assert_eq!(run.pauses(&pool).await, overflowed(None));
    let command = id_of(run.compact(&pool, OTHER_KEY).await.unwrap());
    assert_eq!(
        run.pauses(&pool).await,
        overflowed(Some(CompactionProgress::Requested))
    );
    run.status(&pool, command, CompactionState::SentToAgent)
        .await;
    run.status(&pool, command, CompactionState::Completed).await;
    // Причина снята вместе с общей «ошибкой агента»: очередь идёт дальше сама.
    assert_eq!(run.pauses(&pool).await, vec![]);
}

#[tokio::test]
async fn failed_compaction_of_an_overflow_keeps_the_pause() {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::start(&pool).await;
    run.overflow(&pool).await;
    run.resume(&pool).await;
    let command = id_of(run.compact(&pool, KEY).await.unwrap());
    run.status(&pool, command, CompactionState::SentToAgent)
        .await;
    run.status(&pool, command, CompactionState::Failed).await;
    assert_eq!(
        run.pauses(&pool).await,
        overflowed(Some(CompactionProgress::Failed))
    );
}

async fn claim(pool: &PgPool, id: Uuid) -> canterlot_proto::worker::v1::Command {
    let row: CommandRow = sqlx::query_as(
        "select id, machine_id, conversation_id, execution_id, execution_generation,
                kind, payload, dispatch_attempt from commands where id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    let claim = outbox::claim_for_send(pool, &row).await.unwrap().unwrap();
    outbox::to_proto(&claim.row).unwrap()
}

async fn dispatched_compact(run: &mut Run, pool: &PgPool, key: &str) -> Uuid {
    let id = id_of(run.compact(pool, key).await.unwrap());
    let command = claim(pool, id).await;
    assert!(matches!(
        command.kind,
        Some(command::Kind::CompactSession(_))
    ));
    assert_eq!(command.execution_id, run.execution.execution_id.to_string());
    assert_eq!(
        command.execution_generation,
        run.execution.generation as u64
    );
    let stored = records(
        Uuid::now_v7(),
        1,
        vec![Body::CommandStored(CommandStored {
            command_id: command.command_id,
            dispatch_attempt: command.dispatch_attempt,
            machine_time_ms: 0,
        })],
    );
    assert_eq!(
        Ingest::new(pool.clone())
            .apply_batch(
                run.seed.machine_id,
                &run.seed.credential_digest(),
                JournalKind::Cj,
                &stored
            )
            .await
            .unwrap(),
        IngestOutcome::Committed { up_to_seq: 1 }
    );
    run.status(pool, id, CompactionState::SentToAgent).await;
    id
}

async fn submit(run: &Run, pool: &PgPool) {
    submit_input(
        pool,
        SubmitInput {
            owner_id: run.seed.owner_id,
            conversation_id: run.seed.conversation_id,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text {
                text: "synthetic input".into(),
            }],
            received_at: chrono::Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap();
}

async fn dispatch(run: &Run, pool: &PgPool) -> DispatchOutcome {
    dispatch_next(
        pool,
        run.seed.conversation_id,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into()],
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap()
}

async fn failed_turn(run: &mut Run, pool: &PgPool) {
    submit(run, pool).await;
    let DispatchOutcome::Dispatched { command_id, .. } = dispatch(run, pool).await else {
        panic!("ordinary input must dispatch while compact is pending");
    };
    let command = claim(pool, command_id).await;
    run.send(
        pool,
        Body::InputAccepted(InputAccepted {
            command_id: command.command_id.clone(),
            dispatch_attempt: command.dispatch_attempt,
            ..Default::default()
        }),
    )
    .await;
    run.send(
        pool,
        Body::RunFinished(RunFinished {
            execution_id: command.execution_id,
            input_command_id: command.command_id,
            end: RunEnd::Failed.into(),
            error_category: "invalid_request".into(),
            ..Default::default()
        }),
    )
    .await;
}

async fn assert_compact_result(pool: &PgPool, id: Uuid, status: &str) {
    let row: (String, String, String, bool) = sqlx::query_as(
        "select delivery_state, last_status, result->>'status', completed_at is not null
         from commands where id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        ("completed".into(), status.into(), status.into(), true)
    );
}

#[tokio::test]
async fn late_compact_success_leaves_new_stuck_pause_and_blocks_dispatch() {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::start(&pool).await;
    let command = dispatched_compact(&mut run, &pool, KEY).await;
    failed_turn(&mut run, &pool).await;
    failed_turn(&mut run, &pool).await;
    // Повтор отказа распознаёт адаптер. Хаб получает его отдельным фактом.
    run.stuck(&pool).await;
    assert_eq!(run.pauses(&pool).await, vec![stuck(None)]);
    submit(&run, &pool).await;

    run.status(&pool, command, CompactionState::Completed).await;
    assert_compact_result(&pool, command, "completed").await;
    assert_eq!(run.pauses(&pool).await, vec![stuck(None)]);
    assert!(matches!(
        dispatch(&run, &pool).await,
        DispatchOutcome::Blocked(reasons) if reasons.contains(&BlockReason::Paused(vec![stuck(None)]))
    ));
    control::continue_queue(
        &pool,
        run.seed.owner_id,
        run.seed.conversation_id,
        OTHER_KEY,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(matches!(
        dispatch(&run, &pool).await,
        DispatchOutcome::Dispatched { .. }
    ));
}

#[tokio::test]
async fn late_compact_failure_leaves_new_stuck_progress_unset() {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::start(&pool).await;
    let command = dispatched_compact(&mut run, &pool, KEY).await;
    run.stuck(&pool).await;
    assert_eq!(
        run.compact(&pool, OTHER_KEY).await.unwrap(),
        CompactOutcome::AlreadyRequested {
            command_id: command
        }
    );
    run.status(&pool, command, CompactionState::Failed).await;
    assert_compact_result(&pool, command, "failed").await;
    assert_eq!(run.pauses(&pool).await, vec![stuck(None)]);
}

#[tokio::test]
async fn old_execution_compact_settles_without_touching_new_generation_progress() {
    let pool = canterlot_hub::testkit::db().await;
    let mut old = Run::start(&pool).await;
    let old_command = dispatched_compact(&mut old, &pool, KEY).await;
    for (state, outcome) in [("stopping", ""), ("failed", "context_exhausted")] {
        old.send(
            &pool,
            Body::ExecutionState(canterlot_proto::worker::v1::ExecutionState {
                execution_id: old.execution.execution_id.to_string(),
                generation: old.execution.generation as u64,
                state: state.into(),
                outcome: outcome.into(),
                ..Default::default()
            }),
        )
        .await;
    }
    assert_eq!(old.pauses(&pool).await, overflowed(None));
    let mut current = Run {
        seed: Seed { ..old.seed },
        execution: executions::StartedExecution {
            execution_id: old.execution.execution_id,
            generation: old.execution.generation,
            command_id: old.execution.command_id,
        },
        journal: old.journal,
        seq: old.seq,
    };
    current.resume(&pool).await;
    let new_command = dispatched_compact(&mut current, &pool, OTHER_KEY).await;

    old.status(&pool, old_command, CompactionState::Completed)
        .await;
    assert_compact_result(&pool, old_command, "completed").await;
    assert_eq!(
        current.pauses(&pool).await,
        overflowed(Some(CompactionProgress::Requested))
    );
    current
        .status(&pool, new_command, CompactionState::Completed)
        .await;
    assert!(current.pauses(&pool).await.is_empty());
}

#[tokio::test]
async fn compact_success_clears_only_the_pause_marked_at_request() {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::start(&pool).await;
    run.overflow(&pool).await;
    run.resume(&pool).await;
    let command = dispatched_compact(&mut run, &pool, KEY).await;
    run.stuck(&pool).await;
    run.status(&pool, command, CompactionState::Completed).await;
    assert_compact_result(&pool, command, "completed").await;
    assert_eq!(run.pauses(&pool).await, vec![stuck(None)]);
}

#[tokio::test]
async fn duplicate_and_nonterminal_compact_receipts_preserve_first_result() {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::start(&pool).await;
    let old = dispatched_compact(&mut run, &pool, KEY).await;
    run.status(&pool, old, CompactionState::Completed).await;
    assert_compact_result(&pool, old, "completed").await;
    assert!(run.pauses(&pool).await.is_empty());

    run.stuck(&pool).await;
    let current = dispatched_compact(&mut run, &pool, OTHER_KEY).await;
    for state in [
        CompactionState::Completed,
        CompactionState::Failed,
        CompactionState::SentToAgent,
    ] {
        run.status(&pool, old, state).await;
        assert_compact_result(&pool, old, "completed").await;
        assert_eq!(
            run.pauses(&pool).await,
            vec![stuck(Some(CompactionProgress::Requested))]
        );
    }
    run.status(&pool, current, CompactionState::Failed).await;
    assert_compact_result(&pool, current, "failed").await;
    assert_eq!(
        run.pauses(&pool).await,
        vec![stuck(Some(CompactionProgress::Failed))]
    );
}

#[tokio::test]
async fn superseded_compact_attempt_cannot_settle_current_attempt() {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::start(&pool).await;
    run.stuck(&pool).await;
    let id = id_of(run.compact(&pool, KEY).await.unwrap());
    // Подменяем только номер попытки, чтобы проверить запоздалый факт с прежним номером.
    sqlx::query("update commands set dispatch_attempt = 1 where id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let command = claim(&pool, id).await;
    assert_eq!(command.dispatch_attempt, 1);
    run.status(&pool, id, CompactionState::Superseded).await;
    assert_eq!(
        run.pauses(&pool).await,
        vec![stuck(Some(CompactionProgress::Requested))]
    );
    run.send(
        &pool,
        Body::CompactionStatus(CompactionStatus {
            command_id: command.command_id,
            dispatch_attempt: command.dispatch_attempt,
            state: CompactionState::Completed.into(),
        }),
    )
    .await;
    assert_compact_result(&pool, id, "completed").await;
    assert!(run.pauses(&pool).await.is_empty());
}

async fn compacting_overflow(pool: &PgPool) -> (Run, Uuid) {
    let mut run = Run::start(pool).await;
    run.overflow(pool).await;
    run.resume(pool).await;
    let command = dispatched_compact(&mut run, pool, KEY).await;
    assert_eq!(
        run.pauses(pool).await,
        overflowed(Some(CompactionProgress::Requested))
    );
    (run, command)
}

async fn ship_sj(run: &mut Run, pool: &PgPool, bodies: Vec<Body>) {
    let first = run.seq + 1;
    run.seq += bodies.len() as u64;
    let batch = records(run.journal, first, bodies);
    assert_eq!(
        Ingest::new(pool.clone())
            .sj_records(run.seed.machine_id, &run.seed.credential_digest(), batch)
            .await
            .unwrap()
            .up_to_seq,
        run.seq
    );
}

fn refused_sj(run: &Run) -> Body {
    // Одиночный суррогат не декодируется в UTF-8. Хаб пропускает запись и останавливает исполнение.
    Body::RequestOpened(RequestOpened {
        request_id: "request".into(),
        execution_id: run.execution.execution_id.to_string(),
        generation: run.execution.generation as u64,
        kind: "permission".into(),
        payload_json: br#"{"text":"\ud83d"}"#.to_vec(),
    })
}

fn compact_terminal(command: Uuid) -> Body {
    Body::CompactionStatus(CompactionStatus {
        command_id: command.to_string(),
        dispatch_attempt: 0,
        state: CompactionState::Completed.into(),
    })
}

async fn forced_stop(run: &Run, pool: &PgPool) -> Uuid {
    let stops: Vec<(Uuid, String, bool)> = sqlx::query_as(
        "select id, delivery_state, (payload->>'force')::bool
         from commands where execution_id = $1 and kind = 'stop_execution'",
    )
    .bind(run.execution.execution_id)
    .fetch_all(pool)
    .await
    .unwrap();
    let [(id, delivery_state, true)] = stops.as_slice() else {
        panic!("one forced Stop expected: {stops:?}");
    };
    assert_eq!(delivery_state, "pending");
    *id
}

async fn resumed_events(run: &Run, pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "select count(*) from events where conversation_id = $1 and kind = 'queue_resumed'",
    )
    .bind(run.seed.conversation_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn compact_success_preserves_fatal_pause_from_sj_containment() {
    let pool = canterlot_hub::testkit::db().await;
    let (mut run, command) = compacting_overflow(&pool).await;
    let resumed_before = resumed_events(&run, &pool).await;
    let refused = refused_sj(&run);
    ship_sj(&mut run, &pool, vec![refused, compact_terminal(command)]).await;
    assert_compact_result(&pool, command, "completed").await;
    let stop = forced_stop(&run, &pool).await;
    let diagnostic: String = sqlx::query_scalar(
        "select payload->>'event_type' from events where execution_id = $1
         and kind = 'adapter_diagnostic' and payload->>'kind' = 'journal_record_rejected'",
    )
    .bind(run.execution.execution_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(diagnostic, format!("invalid_record seq={}", run.seq - 1));
    assert_eq!(
        resumed_events(&run, &pool).await,
        resumed_before,
        "contained SJ must not resume the queue"
    );
    assert_eq!(run.pauses(&pool).await, vec![PauseReason::FatalError]);

    submit(&run, &pool).await;
    assert!(matches!(
        dispatch(&run, &pool).await,
        DispatchOutcome::Blocked(reasons) if reasons.contains(&BlockReason::Paused(vec![PauseReason::FatalError]))
    ));
    run.progress(&pool, 100, 1_000).await;
    ship_sj(&mut run, &pool, vec![compact_terminal(command)]).await;
    assert_eq!(run.pauses(&pool).await, vec![PauseReason::FatalError]);
    assert_eq!(resumed_events(&run, &pool).await, resumed_before);
    assert_eq!(forced_stop(&run, &pool).await, stop);
}

#[tokio::test]
async fn compact_success_through_sj_resumes_overflow_without_containment() {
    let pool = canterlot_hub::testkit::db().await;
    let (mut run, command) = compacting_overflow(&pool).await;
    let resumed_before = resumed_events(&run, &pool).await;
    ship_sj(&mut run, &pool, vec![compact_terminal(command)]).await;
    assert_compact_result(&pool, command, "completed").await;
    assert!(run.pauses(&pool).await.is_empty());
    assert_eq!(resumed_events(&run, &pool).await, resumed_before + 1);
}

#[tokio::test]
async fn continue_and_new_pause_during_containment_survive_old_compact_receipts() {
    let pool = canterlot_hub::testkit::db().await;
    let (mut run, command) = compacting_overflow(&pool).await;
    let refused = refused_sj(&run);
    ship_sj(&mut run, &pool, vec![refused]).await;
    let stop = forced_stop(&run, &pool).await;
    control::continue_queue(
        &pool,
        run.seed.owner_id,
        run.seed.conversation_id,
        OTHER_KEY,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(run.pauses(&pool).await.is_empty());
    run.stuck(&pool).await;
    let resumed_before = resumed_events(&run, &pool).await;
    ship_sj(
        &mut run,
        &pool,
        vec![compact_terminal(command), compact_terminal(command)],
    )
    .await;
    assert_compact_result(&pool, command, "completed").await;
    assert_eq!(run.pauses(&pool).await, vec![stuck(None)]);
    assert_eq!(resumed_events(&run, &pool).await, resumed_before);
    assert_eq!(forced_stop(&run, &pool).await, stop);
}

async fn finish_forced_stop(run: &mut Run, pool: &PgPool) {
    let stop = forced_stop(run, pool).await;
    let states = [("stopping", ""), ("stopped", "force_stopped")]
        .into_iter()
        .map(|(state, outcome)| {
            Body::ExecutionState(canterlot_proto::worker::v1::ExecutionState {
                execution_id: run.execution.execution_id.to_string(),
                generation: run.execution.generation as u64,
                state: state.into(),
                outcome: outcome.into(),
                ..Default::default()
            })
        })
        .collect();
    ship_sj(run, pool, states).await;
    let result: String =
        sqlx::query_scalar("select result->>'outcome' from commands where id = $1")
            .bind(stop)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(result, "force_stopped");
}

#[tokio::test]
async fn journal_pause_survives_force_stopped_and_resume_without_continue() {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::start(&pool).await;
    run.overflow(&pool).await;
    run.resume(&pool).await;
    let refused = refused_sj(&run);
    ship_sj(&mut run, &pool, vec![refused]).await;
    finish_forced_stop(&mut run, &pool).await;
    assert_eq!(run.pauses(&pool).await, overflowed(None));
    assert!(
        canterlot_hub::events::purge_older_than(&pool, std::time::Duration::ZERO)
            .await
            .unwrap()
            > 0
    );

    run.resume(&pool).await;
    let command = dispatched_compact(&mut run, &pool, KEY).await;
    let resumed_before = resumed_events(&run, &pool).await;
    ship_sj(&mut run, &pool, vec![compact_terminal(command)]).await;
    assert_compact_result(&pool, command, "completed").await;
    assert_eq!(
        run.pauses(&pool).await,
        vec![PauseReason::FatalError],
        "Resume must keep containment"
    );
    assert_eq!(resumed_events(&run, &pool).await, resumed_before);
}

#[tokio::test]
async fn owner_continue_releases_journal_pause_before_a_later_overflow() {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::start(&pool).await;
    let refused = refused_sj(&run);
    ship_sj(&mut run, &pool, vec![refused]).await;
    finish_forced_stop(&mut run, &pool).await;
    control::continue_queue(
        &pool,
        run.seed.owner_id,
        run.seed.conversation_id,
        KEY,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(run.pauses(&pool).await.is_empty());

    run.resume(&pool).await;
    run.overflow(&pool).await;
    run.resume(&pool).await;
    let command = dispatched_compact(&mut run, &pool, OTHER_KEY).await;
    ship_sj(&mut run, &pool, vec![compact_terminal(command)]).await;
    assert_compact_result(&pool, command, "completed").await;
    assert!(run.pauses(&pool).await.is_empty());
}

#[tokio::test]
async fn forced_owner_stop_is_reused_and_only_containment_preserves_fatal_error() {
    let pool = canterlot_hub::testkit::db().await;
    for refuse in [false, true] {
        let (mut run, command) = compacting_overflow(&pool).await;
        let outcome = control::request_stop_execution(
            &pool,
            run.seed.owner_id,
            run.seed.conversation_id,
            true,
            OTHER_KEY,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        let control::StopExecutionOutcome::Requested {
            command_id,
            force: true,
        } = outcome
        else {
            panic!("expected owner forced Stop: {outcome:?}");
        };
        let mut bodies = Vec::new();
        if refuse {
            bodies.push(refused_sj(&run));
        }
        bodies.push(compact_terminal(command));
        ship_sj(&mut run, &pool, bodies).await;
        assert_compact_result(&pool, command, "completed").await;
        assert_eq!(forced_stop(&run, &pool).await, command_id);
        let mut expected = vec![PauseReason::UserStop];
        if refuse {
            expected.insert(0, PauseReason::FatalError);
        }
        assert_eq!(run.pauses(&pool).await, expected);
    }
}

#[derive(Clone, Copy)]
enum LegacyEvidence {
    Refusal,
    PurgedRefusal,
    ClearedRefusal,
    OwnerStop,
}

async fn legacy_compact(pool: &PgPool, evidence: LegacyEvidence) -> (Run, Uuid) {
    use canterlot_hub::events::{self, NewEvent, Scope};

    let seed = testkit::seed(pool).await;
    let old_execution = Uuid::now_v7();
    let execution_id = Uuid::now_v7();
    let journal = Uuid::now_v7();
    let command_id = Uuid::now_v7();
    let stop = Uuid::now_v7();
    let stop_execution = if matches!(evidence, LegacyEvidence::ClearedRefusal) {
        old_execution
    } else {
        execution_id
    };
    let mut tx = canterlot_hub::db::begin(pool).await.unwrap();
    // Строки, которые остаются после подтверждённого отказа SJ в старом хабе.
    sqlx::query(
        "insert into executions(id, conversation_id, generation, state, outcome, owner_stop_requested)
         values ($1,$3,1,'failed','context_exhausted',false), ($2,$3,2,'running',null,$4)",
    )
    .bind(old_execution).bind(execution_id).bind(seed.conversation_id)
    .bind(matches!(evidence, LegacyEvidence::OwnerStop))
    .execute(&mut *tx).await.unwrap();
    sqlx::query(
        r#"insert into commands (id,machine_id,conversation_id,execution_id,execution_generation,
         kind,payload,delivery_state,last_status,completed_at) values
         ($1,$4,$5,$3,2,'compact_session','{}','stored_on_machine','sent_to_agent',null),
         ($2,$4,$5,$6,$7,'stop_execution','{"force":true}',
            case when $6=$3 then 'pending' else 'completed' end,null,
            case when $6=$3 then null else clock_timestamp() end)"#,
    )
    .bind(command_id)
    .bind(stop)
    .bind(execution_id)
    .bind(seed.machine_id)
    .bind(seed.conversation_id)
    .bind(stop_execution)
    .bind(if stop_execution == execution_id {
        2_i64
    } else {
        1_i64
    })
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "update queue_state set pause_reasons=$2,hold_reasons='[]' where conversation_id=$1",
    )
    .bind(seed.conversation_id)
    .bind(sqlx::types::Json(overflowed(Some(
        CompactionProgress::Requested,
    ))))
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "insert into journal_cursors(machine_id,journal_id,kind,execution_id,committed_seq)
         values ($1,$2,'sj',$3,2),($1,$4,'sj',$5,2)",
    )
    .bind(seed.machine_id)
    .bind(journal)
    .bind(execution_id)
    .bind(Uuid::now_v7())
    .bind(old_execution)
    .execute(&mut *tx)
    .await
    .unwrap();
    let cause = if matches!(evidence, LegacyEvidence::OwnerStop) {
        "owner_stop"
    } else {
        "journal_record_rejected"
    };
    events::append(
        &mut tx,
        NewEvent {
            scope: Scope::Conversation {
                id: seed.conversation_id,
            },
            kind: "adapter_diagnostic",
            conversation_id: Some(seed.conversation_id),
            execution_id: Some(stop_execution),
            payload: serde_json::json!({"kind": cause, "event_type": "invalid_record seq=2"}),
            correlation_id: Uuid::now_v7(),
        },
    )
    .await
    .unwrap();
    if matches!(evidence, LegacyEvidence::ClearedRefusal) {
        sqlx::query("update commands set completed_at=clock_timestamp() where id=$1")
            .bind(stop)
            .execute(&mut *tx)
            .await
            .unwrap();
        events::append(
            &mut tx,
            NewEvent {
                scope: Scope::Conversation {
                    id: seed.conversation_id,
                },
                kind: "queue_resumed",
                conversation_id: Some(seed.conversation_id),
                execution_id: None,
                payload: serde_json::json!({"pause_reasons": []}),
                correlation_id: Uuid::now_v7(),
            },
        )
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();

    let run = Run {
        seed,
        execution: executions::StartedExecution {
            execution_id,
            generation: 2,
            command_id: Uuid::nil(),
        },
        journal,
        seq: 2,
    };
    (run, command_id)
}

fn schema_through(version: i64) -> sqlx::migrate::Migrator {
    sqlx::migrate::Migrator {
        migrations: canterlot_hub::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version <= version)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    }
}

async fn legacy_schema(pool: &PgPool) -> sqlx::migrate::Migrator {
    let old = schema_through(221);
    old.run(pool).await.unwrap();
    old
}

#[sqlx::test(migrations = false)]
async fn unmarked_legacy_stop_and_committed_refusal_survive_upgrade(pool: PgPool) {
    let old = legacy_schema(&pool).await;
    let (mut run, command) = legacy_compact(&pool, LegacyEvidence::Refusal).await;
    let stop = forced_stop(&run, &pool).await;
    let resumed_before = resumed_events(&run, &pool).await;
    let committed_seq = async |run: &Run| {
        sqlx::query_scalar::<_, i64>(
            "select committed_seq from journal_cursors
             where machine_id = $1 and journal_id = $2 and execution_id = $3 and kind = 'sj'",
        )
        .bind(run.seed.machine_id)
        .bind(run.journal)
        .bind(run.execution.execution_id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(committed_seq(&run).await, 2);

    schema_through(222).run(&pool).await.unwrap();
    assert!(
        sqlx::query_scalar::<_, bool>(
            "select journal_fatal_pause from queue_state where conversation_id = $1",
        )
        .bind(run.seed.conversation_id)
        .fetch_one(&pool)
        .await
        .unwrap()
    );
    assert_eq!(
        run.pauses(&pool).await,
        overflowed(Some(CompactionProgress::Requested))
    );
    assert_eq!(
        canterlot_hub::db::schema_newer_than(&pool, &old)
            .await
            .unwrap(),
        Some(canterlot_hub::db::SchemaNewer { from: 222, to: 221 })
    );
    assert!(matches!(
        old.run(&pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(222))
    ));

    // Приём SJ сохраняет очередь с ревизиями, которых ещё нет в схеме 0222.
    canterlot_hub::db::MIGRATOR.run(&pool).await.unwrap();
    assert_eq!(committed_seq(&run).await, 2);
    assert_eq!(resumed_events(&run, &pool).await, resumed_before);
    ship_sj(&mut run, &pool, vec![compact_terminal(command)]).await;
    assert_eq!(committed_seq(&run).await, 3);
    assert_compact_result(&pool, command, "completed").await;
    assert_eq!(forced_stop(&run, &pool).await, stop);
    assert_eq!(
        run.pauses(&pool).await,
        vec![PauseReason::FatalError],
        "upgrade must keep containment"
    );
    assert_eq!(resumed_events(&run, &pool).await, resumed_before);
}

#[sqlx::test(migrations = false)]
async fn purged_legacy_refusal_is_held_until_owner_continue(pool: PgPool) {
    legacy_schema(&pool).await;
    let (mut run, command) = legacy_compact(&pool, LegacyEvidence::PurgedRefusal).await;
    assert!(
        canterlot_hub::events::purge_older_than(&pool, std::time::Duration::ZERO)
            .await
            .unwrap()
            > 0
    );
    canterlot_hub::db::MIGRATOR.run(&pool).await.unwrap();
    ship_sj(&mut run, &pool, vec![compact_terminal(command)]).await;
    assert_compact_result(&pool, command, "completed").await;
    assert_eq!(
        run.pauses(&pool).await,
        vec![PauseReason::FatalError],
        "purged evidence must not resume the queue"
    );
    control::continue_queue(
        &pool,
        run.seed.owner_id,
        run.seed.conversation_id,
        OTHER_KEY,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(run.pauses(&pool).await.is_empty());
}

#[sqlx::test(migrations = false)]
async fn legacy_owner_stop_and_already_cleared_diagnostic_do_not_own_new_pause(pool: PgPool) {
    legacy_schema(&pool).await;
    let fixtures = [
        legacy_compact(&pool, LegacyEvidence::ClearedRefusal).await,
        legacy_compact(&pool, LegacyEvidence::OwnerStop).await,
    ];
    canterlot_hub::db::MIGRATOR.run(&pool).await.unwrap();
    for (mut run, command) in fixtures {
        ship_sj(&mut run, &pool, vec![compact_terminal(command)]).await;
        assert_compact_result(&pool, command, "completed").await;
        assert!(run.pauses(&pool).await.is_empty());
    }
}

/// Новое измерение без окна: окно неизвестно, а не прежнее окно другой модели.
#[tokio::test]
async fn context_progress_without_window_drops_the_previous_window() {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::start(&pool).await;
    run.progress(&pool, 180_000, 200_000).await;
    assert_eq!(run.context(&pool).await, (Some(180_000), Some(200_000)));
    run.progress(&pool, 50_000, 0).await;
    assert_eq!(
        run.context(&pool).await,
        (Some(50_000), None),
        "stored snapshot drops the stale window"
    );
    assert_eq!(
        run.last_context_payload(&pool).await,
        serde_json::json!({"tokens": 50_000, "window_tokens": null}),
        "live event drops the stale window"
    );
    // Известная пара обновляет оба значения.
    run.progress(&pool, 51_000, 300_000).await;
    assert_eq!(run.context(&pool).await, (Some(51_000), Some(300_000)));
    assert_eq!(
        run.last_context_payload(&pool).await,
        serde_json::json!({"tokens": 51_000, "window_tokens": 300_000})
    );
    // Неудачное сжатие само по себе расход не трогает.
    run.compaction(&pool, false, false, 51_000).await;
    assert_eq!(run.context(&pool).await, (Some(51_000), Some(300_000)));
    // Удачное сжатие с нулевым пост-размером гасит токены.
    run.compaction(&pool, false, true, 51_000).await;
    run.progress(&pool, 0, 0).await;
    assert_eq!(run.context(&pool).await.0, None);
    assert!(run.last_context_payload(&pool).await["tokens"].is_null());
}

#[tokio::test]
async fn execution_ending_mid_compaction_closes_the_overflow_progress() {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::start(&pool).await;
    run.overflow(&pool).await;
    run.resume(&pool).await;
    run.compact(&pool, KEY).await.unwrap();
    run.overflow(&pool).await;
    // Второй отказ подряд не плодит причин и начинает карточку заново.
    assert_eq!(run.pauses(&pool).await, overflowed(None));
}
