//! Три одинаковых отказа хода подряд: очередь встаёт, пока владелец не продолжит.
//!
//! Правило живёт в хабе: он один знает исход каждого хода (`runs`) и держит паузы
//! очереди. Текст отказа берётся из блока `error` хода и нормализуется, поэтому
//! меняющийся номер обращения не делает отказы разными.

use crate::support::task3::{Run, accepted, finished};
use canterlot_hub::{
    blocks::checksum,
    delivery::{
        ContentBlock, SubmitInput,
        control::continue_queue,
        dispatch::{BlockReason, DispatchOutcome, GateInputs, dispatch_next},
        receipts::{InputReceipt, apply_input_receipt, apply_run_finished},
        submit_input,
    },
    executions,
    ingest::{IngestOutcome, JournalKind},
    model::ExecutionState,
    runs,
    testkit::{self, Seed},
};
use canterlot_proto::worker::v1::{
    BlockFinal, BlockStarted, JournalOpened, JournalRecords, RunEnd, RunFinished, record_body::Body,
};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

struct T {
    pool: PgPool,
    r: Run,
}

impl T {
    async fn new() -> Self {
        let pool = canterlot_hub::testkit::db().await;
        Self::with_pool(&pool).await
    }

    /// Вторая сессия того же теста: тестовая база одна на тест, второй `db()` в том же
    /// потоке снёс бы её под живым пулом.
    async fn with_pool(pool: &PgPool) -> Self {
        let r = Run::new(pool).await;
        sqlx::query(
            "update machines set availability='available',availability_at=now() where id=$1",
        )
        .bind(r.seed.machine_id)
        .execute(pool)
        .await
        .unwrap();
        Self {
            pool: pool.clone(),
            r,
        }
    }

    fn id(&self) -> Uuid {
        self.r.seed.conversation_id
    }

    fn seed(&self) -> &Seed {
        &self.r.seed
    }

    async fn submit(&self, origin: Option<Value>) -> Uuid {
        submit_input(
            &self.pool,
            SubmitInput {
                owner_id: self.seed().owner_id,
                conversation_id: self.id(),
                idempotency_key: Uuid::now_v7().to_string(),
                content: vec![ContentBlock::Text {
                    text: "работай".into(),
                }],
                received_at: Utc::now(),
                correlation_id: Uuid::now_v7(),
                origin,
            },
        )
        .await
        .unwrap()
        .input_id
    }

    /// Сообщение владельца настоящим путём композера: только он снимает паузу.
    async fn owner_message(&self, text: &str) -> Uuid {
        canterlot_hub::conversations::submit_message_with_device(
            &self.pool,
            canterlot_hub::conversations::SubmitMessage {
                owner_id: self.seed().owner_id,
                conversation_id: self.id(),
                key: Uuid::now_v7().to_string(),
                content: vec![ContentBlock::Text { text: text.into() }],
                attachment_ids: Vec::new(),
                retry_of: None,
                received_at: Utc::now(),
            },
            Uuid::now_v7(),
            None,
        )
        .await
        .unwrap()
        .input_id
    }

    async fn agent_submit(&self) -> Uuid {
        self.submit(Some(json!({
            "kind": "message",
            "from": Uuid::now_v7(),
            "chain_depth": 1,
        })))
        .await
    }

    async fn dispatch(&self) -> DispatchOutcome {
        dispatch_next(
            &self.pool,
            self.id(),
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

    async fn command_of(&self, input: Uuid) -> Uuid {
        sqlx::query_scalar("select command_id from inputs where id=$1")
            .bind(input)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// Ход с отказом: ввод владельца, приём, блок ошибки и конец хода.
    async fn failed_turn(&mut self, category: &str, text: &str) -> Uuid {
        self.diagnosed_turn(category, text, "").await
    }

    async fn diagnosed_turn(&mut self, category: &str, text: &str, summary: &str) -> Uuid {
        let input = self.owner_message("работай").await;
        let DispatchOutcome::Dispatched { .. } = self.dispatch().await else {
            panic!("the owner input is dispatched: {:?}", self.dispatch().await);
        };
        let command = self.command_of(input).await;
        apply_input_receipt(
            &self.pool,
            command,
            1,
            InputReceipt::Accepted,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        let ms = Utc::now().timestamp_millis();
        self.r.send(vec![accepted(command, ms)]).await;
        self.error(command, text, summary).await;
        let Body::RunFinished(mut fact) = finished(&self.r, command, ms) else {
            unreachable!()
        };
        fact.end = RunEnd::Failed as i32;
        fact.error_category = category.into();
        self.r.send(vec![Body::RunFinished(fact)]).await;
        apply_run_finished(
            &self.pool,
            self.r.execution.execution_id,
            command,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        command
    }

    /// Удачный ход: счётчик одинаковых отказов начинается заново.
    async fn successful_turn(&mut self) -> Uuid {
        let input = self.owner_message("работай").await;
        let DispatchOutcome::Dispatched { .. } = self.dispatch().await else {
            panic!("the owner input is dispatched: {:?}", self.dispatch().await);
        };
        let command = self.command_of(input).await;
        apply_input_receipt(
            &self.pool,
            command,
            1,
            InputReceipt::Accepted,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        let ms = Utc::now().timestamp_millis();
        self.r.send(vec![accepted(command, ms)]).await;
        self.r.send(vec![finished(&self.r, command, ms)]).await;
        apply_run_finished(
            &self.pool,
            self.r.execution.execution_id,
            command,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        command
    }

    async fn pauses(&self) -> Vec<Value> {
        let pauses: Value =
            sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
                .bind(self.id())
                .fetch_one(&self.pool)
                .await
                .unwrap();
        pauses.as_array().cloned().unwrap_or_default()
    }

    async fn repeated_failure(&self) -> bool {
        self.pauses()
            .await
            .iter()
            .any(|reason| reason["reason"] == "repeated_failure")
    }

    async fn input_state(&self, input: Uuid) -> String {
        sqlx::query_scalar("select state from inputs where id=$1")
            .bind(input)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    fn fact(
        &self,
        command: Uuid,
        end: RunEnd,
        category: &str,
        adopted: bool,
        ms: i64,
    ) -> RunFinished {
        let Body::RunFinished(mut fact) = finished(&self.r, command, ms) else {
            unreachable!()
        };
        fact.end = end as i32;
        fact.error_category = category.into();
        fact.adopted = adopted;
        fact
    }

    /// Тот же пакет журнала ещё раз: приём обязан узнать прежние номера.
    async fn send_raw(&self, batch: &JournalRecords) {
        let outcome = self
            .r
            .ingest
            .apply_batch(
                self.r.seed.machine_id,
                &self.r.seed.credential_digest(),
                JournalKind::Sj,
                batch,
            )
            .await
            .unwrap();
        assert_eq!(
            outcome,
            IngestOutcome::Committed {
                up_to_seq: batch.records.last().unwrap().seq
            }
        );
    }
}

fn assert_paused_by_failure(outcome: &DispatchOutcome) {
    match outcome {
        DispatchOutcome::Blocked(reasons) => assert!(
            reasons.iter().any(|reason| matches!(
                reason,
                BlockReason::Paused(pauses)
                    if pauses.iter().any(|pause| pause.as_str() == "repeated_failure")
            )),
            "the queue is paused by the repeated failure: {reasons:?}"
        ),
        other => panic!("the queued input must wait: {other:?}"),
    }
}

#[tokio::test]
async fn three_identical_failures_hold_the_next_agent_input() {
    let mut t = T::new().await;
    t.failed_turn(
        "authentication_failed",
        "organization disabled (Reference: TS-1001)",
    )
    .await;
    t.failed_turn(
        "authentication_failed",
        "organization disabled (Reference: TS-2002)",
    )
    .await;
    assert!(!t.repeated_failure().await, "two failures are not enough");
    t.failed_turn(
        "authentication_failed",
        "organization disabled (Reference: TS-3003)",
    )
    .await;
    assert!(
        t.repeated_failure().await,
        "the third identical failure pauses the queue: {:?}",
        t.pauses().await
    );

    let input = t.agent_submit().await;
    assert_paused_by_failure(&t.dispatch().await);
    assert_eq!(t.input_state(input).await, "queued");
}

#[tokio::test]
async fn an_owner_input_resumes_delivery_but_an_agent_input_does_not() {
    let mut t = T::new().await;
    for _ in 0..3 {
        t.failed_turn("authentication_failed", "organization disabled")
            .await;
    }
    assert!(t.repeated_failure().await);

    let agent = t.agent_submit().await;
    assert_paused_by_failure(&t.dispatch().await);
    assert_eq!(t.input_state(agent).await, "queued");
    let counts: i64 =
        sqlx::query_scalar("select count(*) from executions where conversation_id=$1")
            .bind(t.id())
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(counts, 1, "an agent input does not start an execution");

    t.owner_message("работай").await;
    assert!(
        !t.repeated_failure().await,
        "the owner's message resumes the queue: {:?}",
        t.pauses().await
    );
    assert!(matches!(
        t.dispatch().await,
        DispatchOutcome::Dispatched { .. }
    ));
}

#[tokio::test]
async fn a_successful_turn_resets_the_count_and_different_errors_do_not_trip() {
    let mut t = T::new().await;
    t.failed_turn("authentication_failed", "organization disabled")
        .await;
    t.failed_turn("authentication_failed", "organization disabled")
        .await;
    t.successful_turn().await;
    t.failed_turn("authentication_failed", "organization disabled")
        .await;
    t.failed_turn("authentication_failed", "organization disabled")
        .await;
    assert!(
        !t.repeated_failure().await,
        "a successful turn resets the series: {:?}",
        t.pauses().await
    );
    t.failed_turn("authentication_failed", "organization disabled")
        .await;
    assert!(t.repeated_failure().await);

    let mut other = T::with_pool(&t.pool).await;
    other
        .failed_turn("invalid_request", "model does not exist")
        .await;
    other
        .failed_turn("invalid_request", "context window is full")
        .await;
    other
        .failed_turn("invalid_request", "model does not exist")
        .await;
    assert!(
        !other.repeated_failure().await,
        "different errors of one category are not one failure: {:?}",
        other.pauses().await
    );
}

#[tokio::test]
async fn transient_errors_keep_their_automatic_continuation() {
    let mut t = T::new().await;
    for _ in 0..3 {
        t.failed_turn("overloaded", "overloaded").await;
    }
    assert!(
        !t.repeated_failure().await,
        "retryable failures are handled by continuation: {:?}",
        t.pauses().await
    );
}

/// Отказ входа, подписки и региона останавливает исполнение, но не забирает очередь:
/// сообщение другой сессии ждёт, владелец продолжает сам.
#[tokio::test]
async fn account_and_sign_in_outcomes_keep_agent_inputs_queued() {
    let outcomes = [
        "auth_required",
        "provider_go_access",
        "provider_region",
        "provider_account_disabled",
        "provider_billing",
    ];
    let pool = canterlot_hub::testkit::db().await;
    let seed = testkit::seed(&pool).await;
    sqlx::query("update machines set availability='available',availability_at=now() where id=$1")
        .bind(seed.machine_id)
        .execute(&pool)
        .await
        .unwrap();
    for outcome in outcomes {
        let conversation = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
        let started = executions::start(&pool, seed.owner_id, conversation, Uuid::now_v7())
            .await
            .unwrap();
        for state in [ExecutionState::Starting, ExecutionState::Stopping] {
            executions::set_state(&pool, started.execution_id, state, None, Uuid::now_v7())
                .await
                .unwrap();
        }
        executions::set_state(
            &pool,
            started.execution_id,
            ExecutionState::Failed,
            Some(outcome),
            Uuid::now_v7(),
        )
        .await
        .unwrap();

        let agent = submit_input(
            &pool,
            SubmitInput {
                owner_id: seed.owner_id,
                conversation_id: conversation,
                idempotency_key: Uuid::now_v7().to_string(),
                content: vec![ContentBlock::Text {
                    text: "итог делегата".into(),
                }],
                received_at: Utc::now(),
                correlation_id: Uuid::now_v7(),
                origin: Some(json!({
                    "kind": "message",
                    "from": Uuid::now_v7(),
                    "chain_depth": 1,
                })),
            },
        )
        .await
        .unwrap();
        let gate = || GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into()],
        };
        let executions_before: i64 =
            sqlx::query_scalar("select count(*) from executions where conversation_id=$1")
                .bind(conversation)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            matches!(
                dispatch_next(&pool, conversation, gate(), Uuid::now_v7())
                    .await
                    .unwrap(),
                DispatchOutcome::Blocked(_)
            ),
            "{outcome}: an agent input waits"
        );
        let executions_after: i64 =
            sqlx::query_scalar("select count(*) from executions where conversation_id=$1")
                .bind(conversation)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            executions_before, executions_after,
            "{outcome}: an agent input does not restart the execution"
        );
        let state: String = sqlx::query_scalar("select state from inputs where id=$1")
            .bind(agent.input_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state, "queued", "{outcome}");

        // Владелец пишет своё сообщение и запускает сессию: это и есть «Продолжить».
        let resumed = executions::start(&pool, seed.owner_id, conversation, Uuid::now_v7())
            .await
            .unwrap();
        for state in [ExecutionState::Starting, ExecutionState::Running] {
            executions::set_state(&pool, resumed.execution_id, state, None, Uuid::now_v7())
                .await
                .unwrap();
        }
        continue_queue(
            &pool,
            seed.owner_id,
            conversation,
            &Uuid::now_v7().to_string(),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        assert!(
            matches!(
                dispatch_next(&pool, conversation, gate(), Uuid::now_v7())
                    .await
                    .unwrap(),
                DispatchOutcome::Dispatched { .. }
            ),
            "{outcome}: the owner's resume delivers the queued input"
        );
    }
}

/// Поздний настоящий конец старого хода не снимает паузу, поставленную новыми
/// отказами: старый ход уже не хвост разговора.
#[tokio::test]
async fn a_late_completion_does_not_clear_a_newer_hold() {
    let mut t = T::new().await;
    let old_command = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,kind,payload,delivery_state)
         values($1,$2,$3,$4,$5,'deliver_input','{}','completed')",
    )
    .bind(old_command)
    .bind(t.seed().machine_id)
    .bind(t.id())
    .bind(t.r.execution.execution_id)
    .bind(t.r.execution.generation)
    .execute(&t.pool)
    .await
    .unwrap();
    let old_at = Utc::now() - chrono::TimeDelta::hours(1);
    let mut tx = canterlot_hub::db::begin(&t.pool).await.unwrap();
    runs::start_in_tx(&mut tx, old_command, &t.r.reference(), old_at, old_at)
        .await
        .unwrap();
    // Хаб закрыл ход сам при терминальном исполнении: это и заменяет поздний факт.
    sqlx::query(
        "update runs set finished_at=$2, forced_close=true, outcome=null
         where input_command_id=$1",
    )
    .bind(old_command)
    .bind(old_at + chrono::TimeDelta::seconds(1))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    for _ in 0..3 {
        t.failed_turn("authentication_failed", "organization disabled")
            .await;
    }
    assert!(t.repeated_failure().await);
    let agent = t.agent_submit().await;
    assert_paused_by_failure(&t.dispatch().await);

    let ms = (old_at + chrono::TimeDelta::seconds(2)).timestamp_millis();
    let fact = t.fact(old_command, RunEnd::Completed, "", false, ms);
    t.r.send(vec![Body::RunFinished(fact)]).await;
    assert!(
        t.repeated_failure().await,
        "a late completion of an older turn keeps the hold: {:?}",
        t.pauses().await
    );
    assert_eq!(t.input_state(agent).await, "queued");
}

/// Приписанный удачный ход — настоящий успех: серия начинается заново, хотя строка
/// `runs` осталась с прежним исходом.
#[tokio::test]
async fn an_adopted_completion_resets_the_streak() {
    let mut t = T::new().await;
    let command = t
        .failed_turn("authentication_failed", "organization disabled")
        .await;
    let ms: i64 = sqlx::query_scalar(
        "select (extract(epoch from finished_at)*1000)::bigint
           from runs where input_command_id=$1",
    )
    .bind(command)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    let fact = t.fact(command, RunEnd::Completed, "", true, ms);
    t.r.send(vec![Body::RunFinished(fact)]).await;
    t.failed_turn("authentication_failed", "organization disabled")
        .await;
    t.failed_turn("authentication_failed", "organization disabled")
        .await;
    assert!(
        !t.repeated_failure().await,
        "the adopted success starts the count from zero: {:?}",
        t.pauses().await
    );
}

/// Повтор того же приписанного отказа с тем же временем машины считается одним
/// сегментом, а не вторым.
#[tokio::test]
async fn a_replayed_adopted_failure_counts_once() {
    let mut t = T::new().await;
    let command = t
        .failed_turn("authentication_failed", "organization disabled")
        .await;
    let ms = Utc::now().timestamp_millis();
    let fact = t.fact(command, RunEnd::Failed, "authentication_failed", true, ms);
    let batch = t.r.batch(vec![Body::RunFinished(fact)]);
    t.send_raw(&batch).await;
    t.send_raw(&batch).await;
    assert!(
        !t.repeated_failure().await,
        "the replayed fact is the same segment: {:?}",
        t.pauses().await
    );
    t.failed_turn("authentication_failed", "organization disabled")
        .await;
    assert!(
        t.repeated_failure().await,
        "the next real failure completes three segments: {:?}",
        t.pauses().await
    );
}

/// Боковой чат живёт по своим правилам: одинаковые отказы его очередь не ставят.
#[tokio::test]
async fn a_side_chat_keeps_its_delivery_rules() {
    let mut t = T::new().await;
    let parent = testkit::seed_conversation(&t.pool, t.seed().owner_id, t.seed().machine_id).await;
    sqlx::query("update conversations set side_of=$2, side_kind='chat' where id=$1")
        .bind(t.id())
        .bind(parent)
        .execute(&t.pool)
        .await
        .unwrap();
    for _ in 0..3 {
        t.failed_turn("authentication_failed", "organization disabled")
            .await;
    }
    assert!(
        !t.repeated_failure().await,
        "a side chat is not paused by repeated failures: {:?}",
        t.pauses().await
    );
    let input = t.agent_submit().await;
    assert!(
        matches!(t.dispatch().await, DispatchOutcome::Dispatched { .. }),
        "the normal side queue still delivers"
    );
    assert_eq!(t.input_state(input).await, "dispatched");
}

/// Без категории и текста у отказа нет личности: серия не копится, очередь не встаёт.
#[tokio::test]
async fn failures_without_identity_break_the_streak() {
    let mut t = T::new().await;
    for _ in 0..3 {
        t.failed_turn("", "").await;
    }
    assert!(
        !t.repeated_failure().await,
        "an empty error pair is not a repeated failure: {:?}",
        t.pauses().await
    );
}

/// Поздний конец прошлого поколения не сеет серию нового, даже если нового хода ещё
/// нет: запуск нового поколения уже сбросил серию.
#[tokio::test]
async fn a_late_finish_of_the_old_generation_does_not_seed_the_new_streak() {
    let mut t = T::new().await;
    let old_command = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,kind,payload,delivery_state)
         values($1,$2,$3,$4,$5,'deliver_input','{}','completed')",
    )
    .bind(old_command)
    .bind(t.seed().machine_id)
    .bind(t.id())
    .bind(t.r.execution.execution_id)
    .bind(t.r.execution.generation)
    .execute(&t.pool)
    .await
    .unwrap();
    let old_at = Utc::now() - chrono::TimeDelta::minutes(10);
    let mut tx = canterlot_hub::db::begin(&t.pool).await.unwrap();
    runs::start_in_tx(&mut tx, old_command, &t.r.reference(), old_at, old_at)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // Поколение 1 закончилось, и началось поколение 2 без первого ввода.
    for state in [ExecutionState::Stopping] {
        executions::set_state(
            &t.pool,
            t.r.execution.execution_id,
            state,
            None,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }
    executions::set_state(
        &t.pool,
        t.r.execution.execution_id,
        ExecutionState::Stopped,
        Some("normal_exit"),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let started = executions::start(&t.pool, t.seed().owner_id, t.id(), Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(&t.pool, started.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    let mut r2 = Run {
        seed: Seed {
            owner_id: t.seed().owner_id,
            machine_id: t.seed().machine_id,
            conversation_id: t.id(),
        },
        execution: started,
        journal: Uuid::now_v7(),
        ingest: canterlot_hub::ingest::Ingest::new(t.pool.clone()),
        seq: 0,
    };
    r2.send(vec![Body::JournalOpened(JournalOpened {
        execution_id: r2.execution.execution_id.to_string(),
        generation: r2.execution.generation as u64,
        supervisor_protocol_version: 1,
    })])
    .await;
    let mut t2 = T {
        pool: t.pool.clone(),
        r: r2,
    };
    // Продолжение после нормальной остановки снимает process_exited, как это делает
    // владелец явным «Продолжить».
    continue_queue(
        &t.pool,
        t.seed().owner_id,
        t.id(),
        &Uuid::now_v7().to_string(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();

    // Поздний отказ поколения 1 приходит после запуска поколения 2.
    let late = t.fact(
        old_command,
        RunEnd::Failed,
        "authentication_failed",
        false,
        Utc::now().timestamp_millis(),
    );
    t.r.send(vec![Body::RunFinished(late)]).await;

    t2.failed_turn("authentication_failed", "organization disabled")
        .await;
    t2.failed_turn("authentication_failed", "organization disabled")
        .await;
    assert!(
        !t2.repeated_failure().await,
        "the old generation does not seed the new streak: {:?}",
        t2.pauses().await
    );
}

impl T {
    async fn error(&mut self, command: Uuid, text: &str, summary: &str) {
        let block = Uuid::now_v7();
        self.r
            .send(vec![
                Body::BlockStarted(BlockStarted {
                    block_id: block.to_string(),
                    summary: summary.into(),
                    kind: "error".into(),
                    input_command_id: command.to_string(),
                    agent: "main".into(),
                    ..Default::default()
                }),
                Body::BlockFinal(BlockFinal {
                    block_id: block.to_string(),
                    summary: summary.into(),
                    rev: 1,
                    text: text.into(),
                    checksum: checksum(text),
                    ..Default::default()
                }),
            ])
            .await;
    }
    async fn codex() -> Self {
        let t = Self::new().await;
        testkit::offer_provider(&t.pool, t.seed().machine_id, "codex").await;
        sqlx::query("update conversations set harness='codex' where id=$1")
            .bind(t.id())
            .execute(&t.pool)
            .await
            .unwrap();
        t
    }
    async fn continuation_count(&self) -> i64 {
        sqlx::query_scalar("select count(*) from scheduled_jobs where conversation_id=$1 and payload->>'action'='continuation'").bind(self.id()).fetch_one(&self.pool).await.unwrap()
    }
}

#[tokio::test]
async fn codex548_unknown_breaks_the_streak() {
    let mut t = T::codex().await;
    for _ in 0..3 {
        t.failed_turn("", "Ошибка Codex").await;
    }
    assert!(!t.repeated_failure().await);
    assert_eq!(t.continuation_count().await, 0);
}

#[tokio::test]
async fn codex548_signature_uses_code_and_status() {
    let mut t = T::codex().await;
    for (i, summary) in [
        "codex:v1:httpConnectionFailed:400",
        "codex:v1:responseStreamDisconnected:400",
        "codex:v1:responseStreamDisconnected:404",
        "codex:v1:responseStreamDisconnected:404",
        "codex:v1:responseStreamDisconnected:404",
    ]
    .into_iter()
    .enumerate()
    {
        let text = if i < 3 { "Сбой" } else { "Обрыв" };
        let command = t.diagnosed_turn("invalid_request", text, summary).await;
        let (stored,live,saved):(Option<String>,Option<String>,String)=sqlx::query_as("select r.error_signature,q.failure_signature,b.summary from runs r join blocks b using(input_command_id) join queue_state q on q.conversation_id=b.conversation_id where r.input_command_id=$1 and b.kind='error'").bind(command).fetch_one(&t.pool).await.unwrap();
        assert_eq!(saved, summary);
        assert!(stored.is_some());
        assert_eq!(stored, live);
        assert_eq!(t.repeated_failure().await, i == 4);
    }
}

#[tokio::test]
async fn codex548_only_confirmed_transport_continues() {
    let mut t = T::codex().await;
    t.diagnosed_turn("server_error", "Сбой", "codex:v1:httpConnectionFailed:401")
        .await;
    assert_eq!(t.continuation_count().await, 0);
    t.diagnosed_turn(
        "transport_error",
        "Сбой",
        "codex:v1:responseStreamDisconnected",
    )
    .await;
    assert_eq!(t.continuation_count().await, 1);
}

#[tokio::test]
async fn codex548_disabled_duplicate_and_malformed_evidence() {
    use canterlot_hub::session_tools::continuations::{
        ContinuationSettings, replace_settings_in_tx,
    };
    let mut t = T::codex().await;
    let cmd = t
        .diagnosed_turn("server_error", "Сбой", "codex:v1:CANARY:503")
        .await;
    let stored:(String,Option<String>)=sqlx::query_as("select b.summary,r.error_signature from blocks b join runs r using(input_command_id) where b.input_command_id=$1 and b.kind='error'").bind(cmd).fetch_one(&t.pool).await.unwrap();
    assert_eq!(stored, ("codex:v1:other".into(), None));
    assert_eq!(t.continuation_count().await, 0);
    let mut tx = canterlot_hub::db::begin(&t.pool).await.unwrap();
    replace_settings_in_tx(
        &mut tx,
        t.seed().owner_id,
        ContinuationSettings { enabled: false },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let command = t
        .diagnosed_turn("transport_error", "Сбой", "codex:v1:httpConnectionFailed")
        .await;
    let duplicate = t.fact(
        command,
        RunEnd::Failed,
        "transport_error",
        false,
        Utc::now().timestamp_millis(),
    );
    t.r.send(vec![Body::RunFinished(duplicate)]).await;
    assert_eq!(t.continuation_count().await, 0);
    let count: i32 = sqlx::query_scalar("select finish_count from runs where input_command_id=$1")
        .bind(command)
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

impl T {
    async fn adopted_segment(
        &mut self,
        command: Uuid,
        category: &str,
        summary: Option<&str>,
        end: RunEnd,
    ) {
        if let Some(summary) = summary {
            self.error(command, "Сбой", summary).await;
        }
        let fact = self.fact(command, end, category, true, Utc::now().timestamp_millis());
        let batch = self.r.batch(vec![Body::RunFinished(fact)]);
        self.send_raw(&batch).await;
        self.send_raw(&batch).await;
    }

    async fn segment_state(
        &self,
        command: Uuid,
        finishes: i32,
        streak: i32,
        category: Option<&str>,
    ) -> (Option<String>, Option<i64>) {
        type Segment = (
            Option<String>,
            Option<String>,
            i32,
            i32,
            String,
            Option<String>,
            i64,
            Option<i64>,
        );
        let (stored, live, count, actual, original, latest, tokens, boundary) =
            sqlx::query_as::<_, Segment>(
                "select r.error_signature,q.failure_signature,q.failure_count,r.finish_count,
                    r.outcome,r.error_category,u.input_tokens,r.last_block_seq
             from runs r join queue_state q using(conversation_id)
             join run_model_usage u using(input_command_id)
             where r.input_command_id=$1",
            )
            .bind(command)
            .fetch_one(&self.pool)
            .await
            .unwrap();
        assert_eq!(actual, finishes);
        assert_eq!(tokens, 10 * i64::from(finishes));
        assert_eq!(original, "failed");
        assert_eq!(latest.as_deref(), category);
        assert_eq!(stored, live);
        assert_eq!(stored.is_some(), streak > 0);
        assert_eq!(count, streak);
        (stored, boundary)
    }
}

#[tokio::test]
async fn codex_segment_missing_evidence_breaks_the_streak() {
    let mut t = T::codex().await;
    let cmd = t
        .diagnosed_turn("invalid_request", "Запрос", "codex:v1:badRequest")
        .await;
    for _ in 0..2 {
        t.adopted_segment(cmd, "", None, RunEnd::Failed).await;
    }
    assert!(!t.repeated_failure().await);
    t.segment_state(cmd, 3, 0, None).await;
    t.adopted_segment(
        cmd,
        "transport_error",
        Some("codex:v1:httpConnectionFailed"),
        RunEnd::Failed,
    )
    .await;
    assert_eq!(t.continuation_count().await, 1);
    t.adopted_segment(cmd, "transport_error", None, RunEnd::Failed)
        .await;
    assert_eq!(t.continuation_count().await, 1);
    t.segment_state(cmd, 5, 0, None).await;
}

#[tokio::test]
async fn codex_segment_updates_latest_identity_preserving_original_history() {
    let mut t = T::codex().await;
    let cmd = t
        .diagnosed_turn("invalid_request", "Запрос", "codex:v1:badRequest")
        .await;
    let (first, boundary) = t.segment_state(cmd, 1, 1, Some("invalid_request")).await;
    let sandbox = Some("codex:v1:sandboxError");
    t.adopted_segment(cmd, "unknown", sandbox, RunEnd::Failed)
        .await;
    let (second, after) = t.segment_state(cmd, 2, 1, Some("unknown")).await;
    assert_eq!(after, boundary);
    assert_ne!(first, second);
    t.adopted_segment(cmd, "", None, RunEnd::Completed).await;
    t.segment_state(cmd, 3, 0, None).await;
    t.adopted_segment(cmd, "unknown", None, RunEnd::Failed)
        .await;
    t.segment_state(cmd, 4, 0, None).await;
    for n in 1..=3 {
        t.adopted_segment(cmd, "unknown", sandbox, RunEnd::Failed)
            .await;
        assert_eq!(
            t.segment_state(cmd, 4 + n, n, Some("unknown")).await,
            (second.clone(), boundary)
        );
        assert_eq!(t.repeated_failure().await, n == 3);
    }
}

#[tokio::test]
async fn codex_segment_category_mismatch_has_no_identity() {
    let mut t = T::codex().await;
    for _ in 0..3 {
        t.diagnosed_turn("server_error", "Сбой", "codex:v1:httpConnectionFailed:401")
            .await;
    }
    assert!(!t.repeated_failure().await);
    assert_eq!(t.continuation_count().await, 0);
}

#[tokio::test]
async fn codex_legacy_transport_requires_exact_typed_server_evidence() {
    let mut t = T::codex().await;
    for (category, text) in [
        ("server_error", "Ошибка соединения (HTTP 503)"),
        ("overloaded", "Ошибка соединения (HTTP 529)"),
        ("server_error", "Слишком много неудачных попыток (HTTP 500)"),
        ("overloaded", "Слишком много неудачных попыток (HTTP 529)"),
        ("server_error", "Внутренняя ошибка сервера (HTTP 529)"),
        ("overloaded", "Сервер перегружен (HTTP 503)"),
    ] {
        let before = t.continuation_count().await;
        t.failed_turn(category, text).await;
        assert_eq!(t.continuation_count().await, before + 1, "{text}");
    }
}

#[tokio::test]
async fn codex_legacy_rejects_ambiguous_evidence() {
    let mut t = T::codex().await;
    for (category, text) in [
        ("server_error", "Ошибка соединения (HTTP 529)"),
        ("overloaded", "Ошибка соединения (HTTP 503)"),
        ("server_error", "Ошибка соединения (HTTP 503) extra"),
        ("server_error", "Ошибка соединения (HTTP 600)"),
        ("server_error", "Ошибка соединения (HTTP 429)"),
        ("overloaded", "Слишком много неудачных попыток"),
        ("server_error", "Ошибка Codex (HTTP 503)"),
        ("server_error", "Сервер перегружен (HTTP 500)"),
    ] {
        t.failed_turn(category, text).await;
        assert_eq!(t.continuation_count().await, 0, "{text}");
    }
}

#[tokio::test]
async fn codex_segment_ambiguous_or_purged_boundary_is_not_evidence() {
    use canterlot_hub::events::{Scope, purge_before};
    let mut t = T::codex().await;
    let cmd = t
        .diagnosed_turn("invalid_request", "Запрос", "codex:v1:badRequest")
        .await;
    t.error(cmd, "Отказ", "codex:v1:badRequest").await;
    let transport = Some("codex:v1:responseStreamDisconnected");
    t.adopted_segment(cmd, "transport_error", transport, RunEnd::Failed)
        .await;
    t.segment_state(cmd, 2, 0, None).await;
    purge_before(&t.pool, &Scope::Conversation { id: t.id() }, i64::MAX)
        .await
        .unwrap();
    t.adopted_segment(cmd, "transport_error", transport, RunEnd::Failed)
        .await;
    t.segment_state(cmd, 3, 0, None).await;
    assert_eq!(t.continuation_count().await, 0);
    t.adopted_segment(cmd, "transport_error", transport, RunEnd::Failed)
        .await;
    assert_eq!(t.continuation_count().await, 1);
}

#[tokio::test]
async fn codex_segment_old_execution_does_not_schedule_transport() {
    let mut t = T::codex().await;
    let command = t.successful_turn().await;
    t.error(command, "Сбой", "codex:v1:responseStreamDisconnected")
        .await;
    for (state, outcome) in [
        (ExecutionState::Stopping, None),
        (ExecutionState::Stopped, Some("normal_exit")),
    ] {
        executions::set_state(
            &t.pool,
            t.r.execution.execution_id,
            state,
            outcome,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }
    executions::start(&t.pool, t.seed().owner_id, t.id(), Uuid::now_v7())
        .await
        .unwrap();
    t.adopted_segment(command, "transport_error", None, RunEnd::Failed)
        .await;
    let category:Option<String>=sqlx::query_scalar("select error_category from runs where input_command_id=$1 and outcome='completed' and finish_count=2").bind(command).fetch_one(&t.pool).await.unwrap();
    assert_eq!(category.as_deref(), Some("transport_error"));
    assert_eq!(t.continuation_count().await, 0);
}
