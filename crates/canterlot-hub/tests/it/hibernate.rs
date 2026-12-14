//! Усыпление простаивающих сессий:-blocking условия, пробуждение вводом и skвозной маршрут.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use canterlot_hub::{
    delivery::{
        control::{SendNowOutcome, continue_queue, request_send_now, request_stop_execution},
        dispatch::{DispatchOutcome, GateInputs, dispatch_next},
        receipts::{InputReceipt, apply_input_receipt, apply_run_finished},
        submit::{ContentBlock, SubmitInput, submit_input},
    },
    executions::{self, StartedExecution},
    hibernate::{self},
    http,
    ingest::{Ingest, JournalKind},
    model::{ExecutionState, PauseReason},
    presence::Presence,
    testkit::{self, Seed, TestClient},
};
use canterlot_proto::worker::v1::{
    CommandStored, ExecutionState as ExecutionFact, InputAcceptanceUnconfirmed, InputAccepted,
    InputTransmissionStarted, JournalOpened, JournalRecord, JournalRecords, RecordBody,
    RunFinished, record_body::Body,
};
use chrono::{TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

use crate::support::locks::{assert_free, finishes_without_waiting, pid, waiting_behind};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

async fn start_running(pool: &PgPool, seed: &Seed) -> StartedExecution {
    let run = executions::start(pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
        .await
        .unwrap();
    for next in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, run.execution_id, next, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    sqlx::query("update executions set native_conversation_id=$2 where id=$1")
        .bind(run.execution_id)
        .bind(format!("native-{}", run.execution_id))
        .execute(pool)
        .await
        .unwrap();
    testkit::seed_recorded_turn(pool, seed.conversation_id).await;
    sqlx::query(
        "update queue_state set next_input_seq =
           (select coalesce(max(input_seq),0)+1 from inputs where conversation_id=$1)
         where conversation_id=$1",
    )
    .bind(seed.conversation_id)
    .execute(pool)
    .await
    .unwrap();
    run
}

/// Доказанный простой длительностью больше часа (или заданной давности).
async fn idle_since(pool: &PgPool, conversation: Uuid, quiet: Duration) {
    let since = Utc::now() - TimeDelta::from_std(quiet).unwrap();
    sqlx::query(
        "insert into conversation_derived(conversation_id,activity_state,activity_evidence,activity_since,queue_queued)
         values($1,'idle',$2,$3,0)
         on conflict(conversation_id) do update set activity_state='idle',
           activity_evidence=excluded.activity_evidence,activity_since=excluded.activity_since,
           queue_queued=0,hold_reasons='[]'::jsonb",
    )
    .bind(conversation)
    .bind(json!({"kind":"idle","last_turn_at":null,"background_work":null,"process_alive":true}))
    .bind(since)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("update queue_state set hold_reasons='[]'::jsonb where conversation_id=$1")
        .bind(conversation)
        .execute(pool)
        .await
        .unwrap();
}

async fn setup(pool: &PgPool) -> (Seed, StartedExecution) {
    let seed = testkit::seed(pool).await;
    let run = start_running(pool, &seed).await;
    idle_since(pool, seed.conversation_id, Duration::from_secs(61 * 60)).await;
    (seed, run)
}

async fn stop_command(pool: &PgPool, conversation: Uuid) -> Option<Value> {
    sqlx::query_scalar(
        "select payload from commands where conversation_id=$1 and kind='stop_execution'
           and payload->>'reason'='hibernated' order by created_at desc limit 1",
    )
    .bind(conversation)
    .fetch_optional(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn proven_idle_for_an_hour_hibernates() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, run) = setup(&pool).await;
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 1);
    assert_eq!(
        stop_command(&pool, seed.conversation_id).await,
        Some(json!({"force": false, "reason": "hibernated"}))
    );
    let requested: bool =
        sqlx::query_scalar("select hibernate_requested from executions where id=$1")
            .bind(run.execution_id)
            .fetch_one(&pool)
            .await?;
    assert!(requested);
    let pauses: Value =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(pauses, json!([{"reason":"hibernated"}]));
    // Повторный обход не создаёт вторую команду.
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);
    Ok(())
}

fn batch(journal: Uuid, bodies: Vec<Body>) -> JournalRecords {
    JournalRecords {
        journal_id: journal.to_string(),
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

fn execution_fact(run: &StartedExecution, state: &str, outcome: &str) -> Body {
    Body::ExecutionState(ExecutionFact {
        native_conversation_id: String::new(),
        execution_id: run.execution_id.to_string(),
        generation: run.generation as u64,
        state: state.into(),
        outcome: outcome.into(),
        fresh_fork: false,
        canonical_workdir: String::new(),
        canonical_source: String::new(),
        interrupted_git: None,
    })
}

/// Те же типизированные факты SJ, которые пишет сопровождение: тест не подменяет
/// итоговое состояние строк напрямую, а проводит его через приём журнала.
fn opened_fact(run: &StartedExecution) -> Body {
    Body::JournalOpened(JournalOpened {
        execution_id: run.execution_id.to_string(),
        generation: run.generation as u64,
        supervisor_protocol_version: 1,
    })
}

fn stored_fact(command: Uuid, attempt: u32) -> Body {
    Body::CommandStored(CommandStored {
        command_id: command.to_string(),
        dispatch_attempt: attempt,
        machine_time_ms: 0,
    })
}

fn transmission_started_fact(command: Uuid, attempt: u32) -> Body {
    Body::TransmissionStarted(InputTransmissionStarted {
        command_id: command.to_string(),
        dispatch_attempt: attempt,
        machine_time_ms: 0,
    })
}

fn accepted_fact(command: Uuid, attempt: u32) -> Body {
    Body::InputAccepted(InputAccepted {
        command_id: command.to_string(),
        dispatch_attempt: attempt,
        machine_time_ms: 0,
        fork_cut: None,
    })
}

fn unconfirmed_fact(command: Uuid, attempt: u32) -> Body {
    Body::AcceptanceUnconfirmed(InputAcceptanceUnconfirmed {
        command_id: command.to_string(),
        dispatch_attempt: attempt,
        reason: "undetermined".into(),
    })
}

fn finished_fact(run: &StartedExecution, command: Uuid) -> Body {
    Body::RunFinished(RunFinished {
        execution_id: run.execution_id.to_string(),
        input_command_id: command.to_string(),
        duration_ms: 1000,
        end: canterlot_proto::worker::v1::RunEnd::Completed as i32,
        ..Default::default()
    })
}

#[tokio::test]
async fn owner_message_through_http_wakes_and_replies() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, dir) = testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner_id = deps.installation.owner_id;
    let machine_id = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'test')")
        .bind(machine_id)
        .bind(owner_id)
        .execute(&pool)
        .await?;
    use sha2::{Digest, Sha256};
    sqlx::query("insert into machine_credentials(machine_id,token_sha256) values($1,$2)")
        .bind(machine_id)
        .bind(Sha256::digest(machine_id.as_bytes()).as_slice())
        .execute(&pool)
        .await?;
    testkit::seed_catalog(&pool, machine_id).await;
    let conversation_id = testkit::seed_conversation(&pool, owner_id, machine_id).await;
    let seed = Seed {
        owner_id,
        machine_id,
        conversation_id,
    };
    let run = start_running(&pool, &seed).await;
    idle_since(&pool, conversation_id, Duration::from_secs(61 * 60)).await;

    let state = http::AppState::new(deps);
    let client = TestClient::in_process(http::router(state)).as_owner();
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 1);

    // Владелец пишет в усыплённую сессию через HTTP.
    let response = client
        .send(
            axum::http::Method::POST,
            &format!("/api/v1/conversations/{conversation_id}/inputs"),
            Some(Uuid::now_v7().to_string()).as_deref(),
            Some(json!({"content":[{"type":"text","text":"wake"}]})),
        )
        .await;
    let submitted: Value = response.json();
    assert_eq!(response.status.as_u16(), 201, "{submitted:?}");
    let input_id: Uuid = serde_json::from_value(submitted["input_id"].clone())?;

    // Синтетический воркер подтверждает остановку; сессия возобновляется по нативному id.
    let journal = Uuid::now_v7();
    Ingest::new(pool.clone())
        .apply_batch(
            machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                journal,
                vec![
                    execution_fact(&run, "stopping", ""),
                    execution_fact(&run, "stopped", "user_stop"),
                ],
            ),
        )
        .await?;
    let native: String = sqlx::query_scalar(
        "select native_conversation_id from executions where conversation_id=$1
         order by generation desc limit 1",
    )
    .bind(conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(native, format!("native-{}", run.execution_id));
    let delivered: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='start_execution'",
    )
    .bind(conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(delivered, 2, "the original start and the wake-up start");
    let resumed_id: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(conversation_id)
    .fetch_one(&pool)
    .await?;
    for next in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(&pool, resumed_id, next, None, Uuid::now_v7()).await?;
    }
    let dispatched = dispatch_next(
        &pool,
        conversation_id,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into()],
        },
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        matches!(dispatched, DispatchOutcome::Dispatched { input_id: id, .. } if id == input_id),
        "the owner's message reaches the resumed execution"
    );
    drop(dir);
    Ok(())
}

/// Ввод после уже записанной остановки перезагрузкой будит сессию тем же путём, что
/// и усыплённую: новое исполнение с нативным id, паузы `process_exited` и `owner_lost` сняты.
#[tokio::test]
async fn owner_message_after_a_reboot_stop_wakes_the_session() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let run = start_running(&pool, &seed).await;
    stop_by_reboot(&pool, &seed, &run).await;
    assert!(
        queued_pauses(&pool, seed.conversation_id)
            .await?
            .as_array()
            .is_some_and(|pauses| !pauses.is_empty()),
        "a reboot stops the queue"
    );
    let submitted = owner_input(&pool, seed.conversation_id, "проснись").await?;
    let resumed = resumed_execution(&pool, &seed, &run).await;
    assert_eq!(queued_pauses(&pool, seed.conversation_id).await?, json!([]));
    deliver_once(&pool, &seed, resumed, submitted.input_id).await
}

/// Остановка перед выключением машины будит сессию так же, как перезагрузка: продолжает её
/// следующее сообщение, само исполнение не поднимается.
#[tokio::test]
async fn owner_message_after_a_shutdown_stop_wakes_the_session() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let run = start_running(&pool, &seed).await;
    stop_by_shutdown(&pool, &seed, &run).await;
    assert_eq!(live_executions(&pool, seed.conversation_id).await?, 0);
    assert!(
        queued_pauses(&pool, seed.conversation_id)
            .await?
            .as_array()
            .is_some_and(|pauses| !pauses.is_empty()),
        "a shutdown stops the queue"
    );
    let submitted = owner_input(&pool, seed.conversation_id, "продолжай").await?;
    let resumed = resumed_execution(&pool, &seed, &run).await;
    assert_eq!(queued_pauses(&pool, seed.conversation_id).await?, json!([]));
    deliver_once(&pool, &seed, resumed, submitted.input_id).await
}

/// Выключение машины не отменяет остановку владельца, пришедшую раньше.
#[tokio::test]
async fn shutdown_does_not_restart_a_session_the_owner_stopped() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let run = start_running(&pool, &seed).await;
    request_stop_execution(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        false,
        &Uuid::now_v7().to_string(),
        Uuid::now_v7(),
    )
    .await?;
    let submitted = owner_input(&pool, seed.conversation_id, "потом").await?;
    stop_by_shutdown(&pool, &seed, &run).await;
    assert_eq!(live_executions(&pool, seed.conversation_id).await?, 0);
    assert_eq!(input_state(&pool, submitted.input_id).await?, "queued");
    Ok(())
}

/// Выключение: сопровождение само проходит `stopping` и пишет `stopped(machine_shutdown)`.
async fn stop_by_shutdown(pool: &PgPool, seed: &Seed, run: &StartedExecution) {
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![
                    execution_fact(run, "stopping", ""),
                    execution_fact(run, "stopped", "machine_shutdown"),
                ],
            ),
        )
        .await
        .expect("machine shutdown facts");
}

async fn owner_input(
    pool: &PgPool,
    conversation: Uuid,
    text: &str,
) -> Result<canterlot_hub::delivery::SubmittedInput, Box<dyn std::error::Error + Send + Sync>> {
    Ok(submit_input(
        pool,
        SubmitInput {
            owner_id: sqlx::query_scalar("select owner_id from conversations where id=$1")
                .bind(conversation)
                .fetch_one(pool)
                .await?,
            conversation_id: conversation,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text { text: text.into() }],
            received_at: Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await?)
}

/// Перезагрузка: воркер сообщает `stopped(machine_rebooted)` при следующем старте.
async fn stop_by_reboot(pool: &PgPool, seed: &Seed, run: &StartedExecution) {
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![execution_fact(run, "stopped", "machine_rebooted")],
            ),
        )
        .await
        .expect("machine reboot fact");
}

async fn queued_pauses(pool: &PgPool, conversation: Uuid) -> Result<Value, sqlx::Error> {
    sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
        .bind(conversation)
        .fetch_one(pool)
        .await
}

/// Новое исполнение продолжило ту же нативную беседу; возвращает его id и поколение.
async fn resumed_execution(pool: &PgPool, seed: &Seed, run: &StartedExecution) -> (Uuid, i64) {
    let live: Vec<(Uuid, i64, String)> = sqlx::query_as(
        "select id,generation,state from executions where conversation_id=$1 and state not in ('stopped','failed')",
    )
    .bind(seed.conversation_id)
    .fetch_all(pool)
    .await
    .expect("executions");
    assert_eq!(live.len(), 1, "exactly one resumed execution");
    assert_eq!(live[0].1, run.generation + 1);
    let native: String =
        sqlx::query_scalar("select native_conversation_id from executions where id=$1")
            .bind(live[0].0)
            .fetch_one(pool)
            .await
            .expect("native id");
    assert_eq!(native, format!("native-{}", run.execution_id));
    (live[0].0, live[0].1)
}

/// Сообщение уходит новому исполнению ровно один раз.
async fn deliver_once(
    pool: &PgPool,
    seed: &Seed,
    resumed: (Uuid, i64),
    input_id: Uuid,
) -> TestResult {
    for next in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, resumed.0, next, None, Uuid::now_v7()).await?;
    }
    let gate = || GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into()],
    };
    let delivered = dispatch_next(pool, seed.conversation_id, gate(), Uuid::now_v7()).await?;
    assert!(
        matches!(delivered, DispatchOutcome::Dispatched { input_id: id, .. } if id == input_id),
        "the queued message reaches the resumed execution"
    );
    let again = dispatch_next(pool, seed.conversation_id, gate(), Uuid::now_v7()).await?;
    assert!(
        !matches!(again, DispatchOutcome::Dispatched { input_id: id, .. } if id == input_id),
        "the message is delivered once, not again"
    );
    let deliveries: i64 = sqlx::query_scalar(
        "select count(*) from commands where execution_id=$1 and kind='deliver_input'",
    )
    .bind(resumed.0)
    .fetch_one(pool)
    .await?;
    assert_eq!(deliveries, 1, "exactly one delivery of the queued message");
    Ok(())
}

fn gate() -> GateInputs {
    GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into()],
    }
}

/// Выдаёт голову очереди и проводит ввод по квитанциям воркера.
async fn dispatch_with_receipts(
    pool: &PgPool,
    seed: &Seed,
    receipts: Vec<InputReceipt>,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let (input, command, attempt) =
        match dispatch_next(pool, seed.conversation_id, gate(), Uuid::now_v7()).await? {
            DispatchOutcome::Dispatched {
                input_id,
                command_id,
                attempt,
                ..
            } => (input_id, command_id, attempt),
            other => panic!("not dispatched: {other:?}"),
        };
    for receipt in receipts {
        apply_input_receipt(pool, command, attempt, receipt, Uuid::now_v7()).await?;
    }
    Ok(input)
}

async fn slot_and_state(pool: &PgPool, seed: &Seed, input: Uuid) -> (String, String) {
    let slot: String =
        sqlx::query_scalar("select run_slot from queue_state where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(pool)
            .await
            .unwrap();
    let state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input)
        .fetch_one(pool)
        .await
        .unwrap();
    (slot, state)
}

/// Ввод уже передаётся агенту, а проектор активности ещё не пересчитал сессию: проекция
/// `idle` с часовой давностью. Обход не должен останавливать процесс посреди хода.
#[tokio::test]
async fn transmitting_input_blocks_despite_a_stale_idle_projection() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, _run) = setup(&pool).await;
    owner_input(&pool, seed.conversation_id, "работай").await?;
    let input = dispatch_with_receipts(
        &pool,
        &seed,
        vec![InputReceipt::Stored, InputReceipt::TransmissionStarted],
    )
    .await?;
    assert_eq!(
        slot_and_state(&pool, &seed, input).await,
        ("dispatching".to_owned(), "transmitting".to_owned())
    );
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);
    assert!(stop_command(&pool, seed.conversation_id).await.is_none());
    Ok(())
}

/// Ввод принят, слот `running`: ход идёт, хотя проекция ещё говорит `idle`.
#[tokio::test]
async fn running_turn_blocks_despite_a_stale_idle_projection() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, run) = setup(&pool).await;
    owner_input(&pool, seed.conversation_id, "работай").await?;
    let input = dispatch_with_receipts(
        &pool,
        &seed,
        vec![
            InputReceipt::Stored,
            InputReceipt::TransmissionStarted,
            InputReceipt::Accepted,
        ],
    )
    .await?;
    assert_eq!(
        slot_and_state(&pool, &seed, input).await,
        ("running".to_owned(), "accepted".to_owned())
    );
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);
    assert!(stop_command(&pool, seed.conversation_id).await.is_none());
    let requested: bool =
        sqlx::query_scalar("select hibernate_requested from executions where id=$1")
            .bind(run.execution_id)
            .fetch_one(&pool)
            .await?;
    assert!(!requested);
    Ok(())
}

/// Исход передачи не определён: слот освобождён паузой `unconfirmed_delivery`, а CLI мог
/// ввод получить и работать. Ни обход, ни перепроверка под замком очереди такую сессию
/// не усыпляют, пока исход не прояснился.
#[tokio::test]
async fn undetermined_acceptance_blocks_hibernation() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, run) = setup(&pool).await;
    owner_input(&pool, seed.conversation_id, "работай").await?;
    let input = dispatch_with_receipts(
        &pool,
        &seed,
        vec![
            InputReceipt::Stored,
            InputReceipt::TransmissionStarted,
            InputReceipt::AcceptanceUndetermined,
        ],
    )
    .await?;
    assert_eq!(
        slot_and_state(&pool, &seed, input).await,
        ("free".to_owned(), "acceptance_unconfirmed".to_owned())
    );
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);
    let mut conn = pool.acquire().await?;
    assert!(
        !hibernate::hibernate_in_tx(&mut conn, seed.conversation_id).await?,
        "the recheck under the queue lock refuses too"
    );
    drop(conn);
    // Пауза держит и без строки ввода в этом состоянии.
    sqlx::query("update inputs set state='rejected' where id=$1")
        .bind(input)
        .execute(&pool)
        .await?;
    let mut conn = pool.acquire().await?;
    assert!(!hibernate::hibernate_in_tx(&mut conn, seed.conversation_id).await?);
    drop(conn);
    assert!(stop_command(&pool, seed.conversation_id).await.is_none());
    let requested: bool =
        sqlx::query_scalar("select hibernate_requested from executions where id=$1")
            .bind(run.execution_id)
            .fetch_one(&pool)
            .await?;
    assert!(!requested);
    Ok(())
}

/// Одна прямая выдача: передача началась, приём остался неопределён. Поздняя
/// настоящая квитанция Pi с той же командой и попыткой снимает только свою
/// паузу, ход доказанно кончается, сессия сама засыпает и просыпается одним
/// новым сообщением. Старый ввод не передаётся повторно, а повторные факты и
/// квитанции после конца хода ничего не добавляют.
#[tokio::test]
async fn late_acceptance_releases_pause_then_hibernates_and_wakes_with_one_new_input() -> TestResult
{
    let pool = canterlot_hub::testkit::db().await;
    let (seed, run) = setup(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let credential = seed.credential_digest();
    let submitted = owner_input(&pool, seed.conversation_id, "работай").await?;
    let (input, command, attempt) =
        match dispatch_next(&pool, seed.conversation_id, gate(), Uuid::now_v7()).await? {
            DispatchOutcome::Dispatched {
                input_id,
                command_id,
                attempt,
                ..
            } => {
                assert_eq!(input_id, submitted.input_id);
                (input_id, command_id, attempt)
            }
            other => panic!("not dispatched: {other:?}"),
        };
    assert_eq!(attempt, 1, "one delivery with the first attempt");
    let attempt = u32::try_from(attempt).unwrap();
    let started = batch(
        Uuid::now_v7(),
        vec![
            opened_fact(&run),
            stored_fact(command, attempt),
            transmission_started_fact(command, attempt),
            unconfirmed_fact(command, attempt),
        ],
    );
    ingest
        .apply_batch(seed.machine_id, &credential, JournalKind::Sj, &started)
        .await?;
    let pause = PauseReason::UnconfirmedDelivery { input_id: input };
    assert_eq!(input_state(&pool, input).await?, "acceptance_unconfirmed");
    let pauses: Json<Vec<PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(pauses.0, vec![pause.clone()], "the matching pause is set");
    assert_eq!(
        slot_and_state(&pool, &seed, input).await,
        ("free".to_owned(), "acceptance_unconfirmed".to_owned())
    );
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);

    // Повтор того же неподтверждения новым журналом паузу и счётчики не плодит.
    let duplicate = batch(
        Uuid::now_v7(),
        vec![opened_fact(&run), unconfirmed_fact(command, attempt)],
    );
    ingest
        .apply_batch(seed.machine_id, &credential, JournalKind::Sj, &duplicate)
        .await?;
    let pauses: Json<Vec<PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(pauses.0, vec![pause.clone()]);
    let deliveries: Vec<(i32, String)> =
        sqlx::query_as("select dispatch_attempt, delivery_state from commands where id=$1")
            .bind(command)
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        deliveries,
        vec![(attempt as i32, "completed".into())],
        "exactly one delivery, once"
    );

    // Позднее настоящее доказательство той же попытки: ввод принят, пауза снята,
    // слот снова занят начавшимся ходом.
    let late = batch(
        Uuid::now_v7(),
        vec![opened_fact(&run), accepted_fact(command, attempt)],
    );
    ingest
        .apply_batch(seed.machine_id, &credential, JournalKind::Sj, &late)
        .await?;
    assert_eq!(input_state(&pool, input).await?, "accepted");
    assert_eq!(
        slot_and_state(&pool, &seed, input).await,
        ("running".to_owned(), "accepted".to_owned())
    );
    let pauses: Json<Vec<PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(pauses.0, vec![], "only the matching uncertainty is cleared");
    let runs: i64 = sqlx::query_scalar("select count(*) from runs where input_command_id=$1")
        .bind(command)
        .fetch_one(&pool)
        .await?;
    assert_eq!(runs, 1, "the accepted turn opens exactly one run");

    // Повтор квитанции ничего не добавляет: ни состояния, ни второго хода.
    ingest
        .apply_batch(
            seed.machine_id,
            &credential,
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![opened_fact(&run), accepted_fact(command, attempt)],
            ),
        )
        .await?;
    assert_eq!(
        slot_and_state(&pool, &seed, input).await,
        ("running".to_owned(), "accepted".to_owned())
    );
    let runs: i64 = sqlx::query_scalar("select count(*) from runs where input_command_id=$1")
        .bind(command)
        .fetch_one(&pool)
        .await?;
    assert_eq!(runs, 1);

    // Конец доказанного хода: слот свободен, ход записан завершённым.
    ingest
        .apply_batch(
            seed.machine_id,
            &credential,
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![opened_fact(&run), finished_fact(&run, command)],
            ),
        )
        .await?;
    assert_eq!(
        slot_and_state(&pool, &seed, input).await,
        ("free".to_owned(), "accepted".to_owned())
    );
    let (finished, outcome): (bool, Option<String>) = sqlx::query_as(
        "select finished_at is not null, outcome from runs where input_command_id=$1",
    )
    .bind(command)
    .fetch_one(&pool)
    .await?;
    assert_eq!((finished, outcome.as_deref()), (true, Some("completed")));

    // Квитанция, пришедшая после конца хода, ход заново не открывает.
    ingest
        .apply_batch(
            seed.machine_id,
            &credential,
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![opened_fact(&run), accepted_fact(command, attempt)],
            ),
        )
        .await?;
    assert_eq!(
        slot_and_state(&pool, &seed, input).await,
        ("free".to_owned(), "accepted".to_owned())
    );

    // Доказанный простой: сессия засыпает сама, ровно одной командой остановки.
    idle_since(&pool, seed.conversation_id, Duration::from_secs(61 * 60)).await;
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 1);
    assert_eq!(
        stop_command(&pool, seed.conversation_id).await,
        Some(json!({"force": false, "reason": "hibernated"}))
    );
    assert_eq!(hibernated_stop_count(&pool, seed.conversation_id).await?, 1);
    let pauses: Json<Vec<PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(pauses.0, vec![PauseReason::Hibernated]);
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);

    // Остановка применилась, и одно новое сообщение поднимает ту же родную
    // сессию: новый ввод получает новое поколение и ровно одну выдачу.
    ingest
        .apply_batch(
            seed.machine_id,
            &credential,
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![
                    opened_fact(&run),
                    execution_fact(&run, "stopping", ""),
                    execution_fact(&run, "stopped", "user_stop"),
                ],
            ),
        )
        .await?;
    assert_eq!(live_executions(&pool, seed.conversation_id).await?, 0);
    let wake = owner_input(&pool, seed.conversation_id, "проснись").await?;
    let resumed = resumed_execution(&pool, &seed, &run).await;
    assert_eq!(queued_pauses(&pool, seed.conversation_id).await?, json!([]));
    deliver_once(&pool, &seed, resumed, wake.input_id).await?;
    let (new_execution, _) = resumed;
    let old: (i32, String) =
        sqlx::query_as("select dispatch_attempt, delivery_state from commands where id=$1")
            .bind(command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        old,
        (attempt as i32, "completed".into()),
        "the old delivery is not repeated"
    );
    let new_deliveries: i64 = sqlx::query_scalar(
        "select count(*) from commands where execution_id=$1 and kind='deliver_input'",
    )
    .bind(new_execution)
    .fetch_one(&pool)
    .await?;
    assert_eq!(new_deliveries, 1, "the wake input is delivered once");
    assert_eq!(
        input_state(&pool, input).await?,
        "accepted",
        "the old input keeps its truthful state and is not replayed"
    );
    assert_eq!(hibernated_stop_count(&pool, seed.conversation_id).await?, 1);
    Ok(())
}

/// Завершённый ход сам по себе не доказывает приём, а квитанция с чужой
/// попыткой не снимает паузу: выборка и перепроверка под замком очереди
/// отказывают, команды остановки нет.
#[tokio::test]
async fn completed_run_alone_and_wrong_attempt_leave_the_pause() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, run) = setup(&pool).await;
    let ingest = Ingest::new(pool.clone());
    let credential = seed.credential_digest();
    let submitted = owner_input(&pool, seed.conversation_id, "работай").await?;
    let (input, command, attempt) =
        match dispatch_next(&pool, seed.conversation_id, gate(), Uuid::now_v7()).await? {
            DispatchOutcome::Dispatched {
                input_id,
                command_id,
                attempt,
                ..
            } => {
                assert_eq!(input_id, submitted.input_id);
                (input_id, command_id, attempt)
            }
            other => panic!("not dispatched: {other:?}"),
        };
    let attempt = u32::try_from(attempt).unwrap();
    ingest
        .apply_batch(
            seed.machine_id,
            &credential,
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![
                    opened_fact(&run),
                    stored_fact(command, attempt),
                    transmission_started_fact(command, attempt),
                    unconfirmed_fact(command, attempt),
                ],
            ),
        )
        .await?;
    // Конец хода без квитанции: строка `runs` появляется, но приёма не доказывает.
    ingest
        .apply_batch(
            seed.machine_id,
            &credential,
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![opened_fact(&run), finished_fact(&run, command)],
            ),
        )
        .await?;
    let (finished, outcome): (bool, Option<String>) = sqlx::query_as(
        "select finished_at is not null, outcome from runs where input_command_id=$1",
    )
    .bind(command)
    .fetch_one(&pool)
    .await?;
    assert_eq!((finished, outcome.as_deref()), (true, Some("completed")));
    let pause = PauseReason::UnconfirmedDelivery { input_id: input };
    let pauses: Json<Vec<PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(pauses.0, vec![pause.clone()]);
    assert_eq!(input_state(&pool, input).await?, "acceptance_unconfirmed");
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);
    let mut conn = pool.acquire().await?;
    assert!(!hibernate::hibernate_in_tx(&mut conn, seed.conversation_id).await?);
    drop(conn);
    assert!(stop_command(&pool, seed.conversation_id).await.is_none());

    // Чужая попытка: квитанция не та, пауза и состояние не меняются.
    ingest
        .apply_batch(
            seed.machine_id,
            &credential,
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![opened_fact(&run), accepted_fact(command, attempt + 1)],
            ),
        )
        .await?;
    let pauses: Json<Vec<PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(pauses.0, vec![pause]);
    assert_eq!(input_state(&pool, input).await?, "acceptance_unconfirmed");
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);
    let mut conn = pool.acquire().await?;
    assert!(!hibernate::hibernate_in_tx(&mut conn, seed.conversation_id).await?);
    drop(conn);
    assert!(stop_command(&pool, seed.conversation_id).await.is_none());
    let requested: bool =
        sqlx::query_scalar("select hibernate_requested from executions where id=$1")
            .bind(run.execution_id)
            .fetch_one(&pool)
            .await?;
    assert!(!requested);
    Ok(())
}

/// Живой ребёнок с неразрешённым приёмом держит родителя: кандидат не может
/// усыпить сессию, пока процесс ребёнка жив, даже если сам родитель доказанно
/// простаивает.
#[tokio::test]
async fn active_uncertain_child_keeps_parent_from_hibernating() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (parent, parent_run) = setup(&pool).await;
    let child_id = testkit::seed_conversation(&pool, parent.owner_id, parent.machine_id).await;
    sqlx::query("update conversations set parent_conversation_id=$2 where id=$1")
        .bind(child_id)
        .bind(parent.conversation_id)
        .execute(&pool)
        .await?;
    let child = Seed {
        owner_id: parent.owner_id,
        machine_id: parent.machine_id,
        conversation_id: child_id,
    };
    let child_run = start_running(&pool, &child).await;
    idle_since(&pool, child_id, Duration::from_secs(61 * 60)).await;
    let ingest = Ingest::new(pool.clone());
    let credential = child.credential_digest();
    let submitted = owner_input(&pool, child_id, "ребёнок").await?;
    let (child_input, child_command, child_attempt) =
        match dispatch_next(&pool, child_id, gate(), Uuid::now_v7()).await? {
            DispatchOutcome::Dispatched {
                input_id,
                command_id,
                attempt,
                ..
            } => {
                assert_eq!(input_id, submitted.input_id);
                (input_id, command_id, attempt)
            }
            other => panic!("not dispatched: {other:?}"),
        };
    let child_attempt = u32::try_from(child_attempt).unwrap();
    ingest
        .apply_batch(
            child.machine_id,
            &credential,
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![
                    opened_fact(&child_run),
                    stored_fact(child_command, child_attempt),
                    transmission_started_fact(child_command, child_attempt),
                    unconfirmed_fact(child_command, child_attempt),
                ],
            ),
        )
        .await?;
    assert_eq!(
        input_state(&pool, child_input).await?,
        "acceptance_unconfirmed"
    );
    // Живой ребёнок отсекает родителя уже в выборке; собственную паузу
    // ребёнка подтверждает и перепроверка под замком очереди.
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);
    let mut conn = pool.acquire().await?;
    assert!(
        !hibernate::hibernate_in_tx(&mut conn, child_id).await?,
        "the child's own uncertainty is not overlooked"
    );
    drop(conn);
    for conversation in [parent.conversation_id, child_id] {
        assert!(stop_command(&pool, conversation).await.is_none());
    }
    for execution in [parent_run.execution_id, child_run.execution_id] {
        let requested: bool =
            sqlx::query_scalar("select hibernate_requested from executions where id=$1")
                .bind(execution)
                .fetch_one(&pool)
                .await?;
        assert!(!requested);
    }
    Ok(())
}

/// Исполняемое поколение, в котором случилось неподтверждение, уже может быть
/// остановлено и сменено новым с той же родной сессией.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoricMode {
    Complete,
    NoLater,
    CurrentGeneration,
    ActiveSteer,
}

struct HistoricShape {
    seed: Seed,
    uncertain_id: Uuid,
    uncertain_deliver_command: Uuid,
    uncertain_command: Uuid,
    later_id: Option<Uuid>,
    old_execution_id: Uuid,
    live_run: Option<StartedExecution>,
}

async fn command_of(pool: &PgPool, input_id: Uuid) -> Uuid {
    sqlx::query_scalar("select command_id from inputs where id=$1")
        .bind(input_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn finish_turn(pool: &PgPool, execution_id: Uuid, input_id: Uuid) {
    let command_id = command_of(pool, input_id).await;
    apply_run_finished(pool, execution_id, command_id, Uuid::now_v7())
        .await
        .unwrap();
}

/// Собирает вымышленную прежнюю форму: принятый ход, неподтверждённая передача
/// вливания (или прямой выдачи), явное продолжение владельцем, обычный принятый
/// и завершённый ход позже, остановка старого исполнения и живое следующее
/// поколение с тем же нативным id. Переходы вводов — обычными квитанциями.
async fn historic_shape(pool: &PgPool, steer: bool, mode: HistoricMode) -> HistoricShape {
    let seed = testkit::seed(pool).await;
    let old_run = start_running(pool, &seed).await;
    let native = format!("native-{}", old_run.execution_id);
    sqlx::query("update conversations set harness='codex' where id=$1")
        .bind(seed.conversation_id)
        .execute(pool)
        .await
        .unwrap();
    let first = owner_input(pool, seed.conversation_id, "первый")
        .await
        .unwrap();
    let first_id = dispatch_with_receipts(
        pool,
        &seed,
        vec![
            InputReceipt::Stored,
            InputReceipt::TransmissionStarted,
            InputReceipt::Accepted,
        ],
    )
    .await
    .unwrap();
    assert_eq!(first_id, first.input_id);

    let uncertain = owner_input(pool, seed.conversation_id, "неподтверждённый")
        .await
        .unwrap();
    let uncertain_id = uncertain.input_id;
    let uncertain_deliver_command = uncertain.command_id;
    let uncertain_command = if steer {
        let caps = vec!["send_now_v1".to_string()];
        let outcome = request_send_now(
            pool,
            seed.owner_id,
            seed.conversation_id,
            uncertain_id,
            "historic-steer",
            Uuid::now_v7(),
            &caps,
        )
        .await
        .unwrap();
        let SendNowOutcome::Requested { steer_command_id } = outcome else {
            panic!("steer must be requested, got {outcome:?}");
        };
        apply_input_receipt(
            pool,
            steer_command_id,
            0,
            InputReceipt::AcceptanceUndetermined,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        finish_turn(pool, old_run.execution_id, first_id).await;
        steer_command_id
    } else {
        finish_turn(pool, old_run.execution_id, first_id).await;
        let dispatched = dispatch_with_receipts(
            pool,
            &seed,
            vec![
                InputReceipt::Stored,
                InputReceipt::TransmissionStarted,
                InputReceipt::AcceptanceUndetermined,
            ],
        )
        .await
        .unwrap();
        assert_eq!(dispatched, uncertain_id);
        uncertain_deliver_command
    };

    // Владелец явно продолжил очередь: пауза снята, состояние ввода правдиво осталось.
    let resumed = continue_queue(
        pool,
        seed.owner_id,
        seed.conversation_id,
        &format!("resume-{}", Uuid::now_v7()),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(
        resumed.removed.iter().any(|reason| matches!(
            reason,
            canterlot_hub::model::PauseReason::UnconfirmedDelivery { input_id }
                if *input_id == uncertain_id
        )),
        "owner resume removes the pause: {:?}",
        resumed.removed
    );
    // Детерминированное вымышленное время неподтверждения — три часа назад.
    sqlx::query(
        "update commands set completed_at=clock_timestamp()-interval '3 hours' where id=$1",
    )
    .bind(uncertain_command)
    .execute(pool)
    .await
    .unwrap();

    let mut later_id = None;
    if mode != HistoricMode::NoLater {
        let later = owner_input(pool, seed.conversation_id, "позже обычный")
            .await
            .unwrap();
        let dispatched = dispatch_with_receipts(
            pool,
            &seed,
            vec![
                InputReceipt::Stored,
                InputReceipt::TransmissionStarted,
                InputReceipt::Accepted,
            ],
        )
        .await
        .unwrap();
        assert_eq!(dispatched, later.input_id);
        later_id = Some(later.input_id);
        sqlx::query(
            "update inputs set agent_confirmed_at=clock_timestamp()-interval '2 hours' where id=$1",
        )
        .bind(later.input_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into runs(input_command_id,execution_id,conversation_id,provider,started_at,finished_at,duration_ms,outcome)
             values($1,$2,$3,'codex',clock_timestamp()-interval '2 hours',clock_timestamp()-interval '1 hour',3600000,'completed')",
        )
        .bind(later.command_id)
        .bind(old_run.execution_id)
        .bind(seed.conversation_id)
        .execute(pool)
        .await
        .unwrap();
        finish_turn(pool, old_run.execution_id, later.input_id).await;
    }

    let mut live_run = None;
    if mode != HistoricMode::CurrentGeneration {
        for (state, outcome) in [
            (ExecutionState::Stopping, None),
            (ExecutionState::Stopped, Some("user_stop")),
        ] {
            executions::set_state(pool, old_run.execution_id, state, outcome, Uuid::now_v7())
                .await
                .unwrap();
        }
        let started = executions::start(pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
            .await
            .unwrap();
        for next in [ExecutionState::Starting, ExecutionState::Running] {
            executions::set_state(pool, started.execution_id, next, None, Uuid::now_v7())
                .await
                .unwrap();
        }
        sqlx::query("update executions set native_conversation_id=$2 where id=$1")
            .bind(started.execution_id)
            .bind(&native)
            .execute(pool)
            .await
            .unwrap();
        live_run = Some(started);
    }
    idle_since(pool, seed.conversation_id, Duration::from_secs(61 * 60)).await;
    if mode == HistoricMode::ActiveSteer {
        let live = live_run.as_ref().unwrap();
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,
                                   kind,payload,target_command_id,delivery_state,dispatch_attempt,
                                   dispatch_claimed_at)
             values($1,$2,$3,$4,$5,'steer_input',
                    jsonb_build_object('input_id',$6::text),$7,'pending',0,clock_timestamp())",
        )
        .bind(Uuid::now_v7())
        .bind(seed.machine_id)
        .bind(seed.conversation_id)
        .bind(live.execution_id)
        .bind(live.generation)
        .bind(uncertain_id.to_string())
        .bind(uncertain_deliver_command)
        .execute(pool)
        .await
        .unwrap();
    }
    HistoricShape {
        seed,
        uncertain_id,
        uncertain_deliver_command,
        uncertain_command,
        later_id,
        old_execution_id: old_run.execution_id,
        live_run,
    }
}

async fn hibernated_stop_count(pool: &PgPool, conversation: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='stop_execution'
           and payload->>'reason'='hibernated'",
    )
    .bind(conversation)
    .fetch_one(pool)
    .await
}

/// Историческое неподтверждение вливания: своя команда завершена, удержанная
/// выдача так и не уходила, а позже обычный ход на той же родной сессии
/// доказанно завершился. Такая сессия усыпляется ровно один раз и будится
/// следующим сообщением без повторной передачи старого ввода.
#[tokio::test]
async fn historic_steer_uncertainty_with_a_later_completed_turn_hibernates_once_and_wakes_once()
-> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let shape = historic_shape(&pool, true, HistoricMode::Complete).await;
    assert_eq!(
        input_state(&pool, shape.uncertain_id).await?,
        "acceptance_unconfirmed"
    );
    let (delivery, last_status): (String, Option<String>) =
        sqlx::query_as("select delivery_state,last_status from commands where id=$1")
            .bind(shape.uncertain_command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        (delivery.as_str(), last_status.as_deref()),
        ("completed", Some("acceptance_undetermined"))
    );
    let (held_delivery, attempt, execution_null): (String, i32, bool) = sqlx::query_as(
        "select delivery_state,dispatch_attempt,execution_id is null from commands where id=$1",
    )
    .bind(shape.uncertain_deliver_command)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        (held_delivery.as_str(), attempt, execution_null),
        ("held", 0, true)
    );
    assert_eq!(
        queued_pauses(&pool, shape.seed.conversation_id).await?,
        json!([])
    );
    let later_id = shape.later_id.unwrap();
    let (later_state, later_confirmed): (String, bool) =
        sqlx::query_as("select state,agent_confirmed_at is not null from inputs where id=$1")
            .bind(later_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!((later_state.as_str(), later_confirmed), ("accepted", true));

    // Ранее отклонённое вливание того же ввода усыплению не мешает: оно не
    // является вторым неподтверждённым получателем.
    let old_generation: i64 = sqlx::query_scalar("select generation from executions where id=$1")
        .bind(shape.old_execution_id)
        .fetch_one(&pool)
        .await?;
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,
                               kind,payload,target_command_id,delivery_state,last_status,
                               dispatch_attempt,completed_at)
         values($1,$2,$3,$4,$5,'steer_input',
                jsonb_build_object('input_id',$6::text),$7,'completed','explicit_rejection',0,clock_timestamp())",
    )
    .bind(Uuid::now_v7())
    .bind(shape.seed.machine_id)
    .bind(shape.seed.conversation_id)
    .bind(shape.old_execution_id)
    .bind(old_generation)
    .bind(shape.uncertain_id.to_string())
    .bind(shape.uncertain_deliver_command)
    .execute(&pool)
    .await?;

    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 1);
    assert_eq!(
        hibernated_stop_count(&pool, shape.seed.conversation_id).await?,
        1
    );
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);
    assert_eq!(
        hibernated_stop_count(&pool, shape.seed.conversation_id).await?,
        1,
        "exactly one ordinary hibernation command"
    );

    // Пробуждение без повтора: новое сообщение владельца возобновляет ту же
    // родную сессию и доставляется один раз; исторический ввод не тронут.
    let live = shape.live_run.as_ref().unwrap();
    Ingest::new(pool.clone())
        .apply_batch(
            shape.seed.machine_id,
            &shape.seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![
                    execution_fact(live, "stopping", ""),
                    execution_fact(live, "stopped", "user_stop"),
                ],
            ),
        )
        .await?;
    let wake = owner_input(&pool, shape.seed.conversation_id, "проснись").await?;
    let (new_id, new_generation, new_native): (Uuid, i64, String) = sqlx::query_as(
        "select id,generation,native_conversation_id from executions
          where conversation_id=$1 and state not in ('stopped','failed')
          order by generation desc limit 1",
    )
    .bind(shape.seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(new_generation, live.generation + 1);
    assert_eq!(new_native, format!("native-{}", shape.old_execution_id));
    for next in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(&pool, new_id, next, None, Uuid::now_v7()).await?;
    }
    let dispatched =
        dispatch_next(&pool, shape.seed.conversation_id, gate(), Uuid::now_v7()).await?;
    assert!(
        matches!(dispatched, DispatchOutcome::Dispatched { input_id: id, .. } if id == wake.input_id),
        "the wake message reaches the resumed execution: {dispatched:?}"
    );
    let again = dispatch_next(&pool, shape.seed.conversation_id, gate(), Uuid::now_v7()).await?;
    assert!(
        !matches!(again, DispatchOutcome::Dispatched { input_id: id, .. } if id == wake.input_id),
        "the wake message is delivered once, not again: {again:?}"
    );
    let deliveries: i64 = sqlx::query_scalar(
        "select count(*) from commands where execution_id=$1 and kind='deliver_input'",
    )
    .bind(new_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(deliveries, 1, "exactly one delivery after the wake");
    assert_eq!(
        input_state(&pool, shape.uncertain_id).await?,
        "acceptance_unconfirmed",
        "the historic input keeps its truthful state and is not replayed"
    );
    Ok(())
}

/// Та же доказанная форма, но неподтверждение было прямой выдачей, а не вливанием.
#[tokio::test]
async fn historic_direct_uncertainty_with_a_later_completed_turn_hibernates() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let shape = historic_shape(&pool, false, HistoricMode::Complete).await;
    assert_eq!(
        input_state(&pool, shape.uncertain_id).await?,
        "acceptance_unconfirmed"
    );
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 1);
    assert_eq!(
        hibernated_stop_count(&pool, shape.seed.conversation_id).await?,
        1
    );
    assert_eq!(
        input_state(&pool, shape.uncertain_id).await?,
        "acceptance_unconfirmed"
    );
    Ok(())
}

/// Историческое неподтверждение не ослабляет безопасность: без более позднего
/// доказанного хода, на том же живом поколении, с активным нынешним вливанием
/// или с возвращённой перед перепроверкой паузой усыпления нет ни в выборке,
/// ни под замком очереди.
#[tokio::test]
async fn historic_uncertainty_is_not_relaxed_for_incomplete_or_active_shapes() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let no_later = historic_shape(&pool, true, HistoricMode::NoLater).await;
    let current = historic_shape(&pool, true, HistoricMode::CurrentGeneration).await;
    let active = historic_shape(&pool, true, HistoricMode::ActiveSteer).await;
    let paused = historic_shape(&pool, true, HistoricMode::Complete).await;
    sqlx::query(
        "update queue_state set pause_reasons = pause_reasons ||
           jsonb_build_array(jsonb_build_object('reason','unconfirmed_delivery','input_id',$2::text))
          where conversation_id=$1",
    )
    .bind(paused.seed.conversation_id)
    .bind(paused.uncertain_id.to_string())
    .execute(&pool)
    .await?;

    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);
    for shape in [&no_later, &current, &active, &paused] {
        let mut conn = pool.acquire().await?;
        assert!(
            !hibernate::hibernate_in_tx(&mut conn, shape.seed.conversation_id).await?,
            "locked recheck refuses conversation {}",
            shape.seed.conversation_id
        );
        drop(conn);
        assert_eq!(
            hibernated_stop_count(&pool, shape.seed.conversation_id).await?,
            0
        );
    }
    Ok(())
}

/// Противоречия в самой исторической записи усыплению мешают: второе
/// неподтверждение того же ввода, поколение команды не того исполнения или
/// ожидание исходной выдачи вместо нетронутой удержанной. Ни выборка, ни
/// перепроверка под замком такую сессию не усыпляют.
#[tokio::test]
async fn contradictory_historic_uncertainty_shapes_stay_blocked() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;

    let duplicate = historic_shape(&pool, true, HistoricMode::Complete).await;
    let old_generation: i64 = sqlx::query_scalar("select generation from executions where id=$1")
        .bind(duplicate.old_execution_id)
        .fetch_one(&pool)
        .await?;
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,
                               kind,payload,target_command_id,delivery_state,last_status,
                               dispatch_attempt,completed_at)
         values($1,$2,$3,$4,$5,'steer_input',
                jsonb_build_object('input_id',$6::text),$7,'completed','acceptance_undetermined',0,clock_timestamp()-interval '3 hours')",
    )
    .bind(Uuid::now_v7())
    .bind(duplicate.seed.machine_id)
    .bind(duplicate.seed.conversation_id)
    .bind(duplicate.old_execution_id)
    .bind(old_generation)
    .bind(duplicate.uncertain_id.to_string())
    .bind(duplicate.uncertain_deliver_command)
    .execute(&pool)
    .await?;

    let uc_generation = historic_shape(&pool, true, HistoricMode::Complete).await;
    sqlx::query("update commands set execution_generation=execution_generation+9 where id=$1")
        .bind(uc_generation.uncertain_command)
        .execute(&pool)
        .await?;

    let later_generation = historic_shape(&pool, true, HistoricMode::Complete).await;
    let later_command = command_of(&pool, later_generation.later_id.unwrap()).await;
    sqlx::query("update commands set execution_generation=execution_generation+9 where id=$1")
        .bind(later_command)
        .execute(&pool)
        .await?;

    let pending_deliver = historic_shape(&pool, true, HistoricMode::Complete).await;
    sqlx::query("update commands set delivery_state='pending' where id=$1")
        .bind(pending_deliver.uncertain_deliver_command)
        .execute(&pool)
        .await?;

    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);
    for shape in [
        &duplicate,
        &uc_generation,
        &later_generation,
        &pending_deliver,
    ] {
        let mut conn = pool.acquire().await?;
        assert!(
            !hibernate::hibernate_in_tx(&mut conn, shape.seed.conversation_id).await?,
            "locked recheck refuses conversation {}",
            shape.seed.conversation_id
        );
        drop(conn);
        assert_eq!(
            hibernated_stop_count(&pool, shape.seed.conversation_id).await?,
            0
        );
    }
    Ok(())
}

/// Первый и единственный ввод не разрешён: завершённый ход для него самого и
/// живое исполнение ребёнка доказательством более позднего хода не являются.
#[tokio::test]
async fn unresolved_first_input_stays_blocked_even_with_a_finished_run_and_a_live_child()
-> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, run) = setup(&pool).await;
    let first = owner_input(&pool, seed.conversation_id, "работай").await?;
    let input = dispatch_with_receipts(
        &pool,
        &seed,
        vec![
            InputReceipt::Stored,
            InputReceipt::TransmissionStarted,
            InputReceipt::AcceptanceUndetermined,
        ],
    )
    .await?;
    assert_eq!(input, first.input_id);
    continue_queue(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        &format!("resume-{}", Uuid::now_v7()),
        Uuid::now_v7(),
    )
    .await?;
    sqlx::query(
        "insert into runs(input_command_id,execution_id,conversation_id,provider,started_at,finished_at,duration_ms,outcome)
         values($1,$2,$3,'synthetic',clock_timestamp()-interval '2 hours',clock_timestamp()-interval '1 hour',3600000,'completed')",
    )
    .bind(first.command_id)
    .bind(run.execution_id)
    .bind(seed.conversation_id)
    .execute(&pool)
    .await?;
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);
    let mut conn = pool.acquire().await?;
    assert!(!hibernate::hibernate_in_tx(&mut conn, seed.conversation_id).await?);
    drop(conn);

    let child = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    sqlx::query("update conversations set parent_conversation_id=$2 where id=$1")
        .bind(child)
        .bind(seed.conversation_id)
        .execute(&pool)
        .await?;
    let child_seed = Seed {
        owner_id: seed.owner_id,
        machine_id: seed.machine_id,
        conversation_id: child,
    };
    let _child_run = start_running(&pool, &child_seed).await;
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);
    assert_eq!(hibernated_stop_count(&pool, seed.conversation_id).await?, 0);
    Ok(())
}

/// Ход без ввода (агент проснулся сам): слот свободен, но фаза исполнения рабочая.
#[tokio::test]
async fn self_started_turn_blocks_despite_a_stale_idle_projection() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, run) = setup(&pool).await;
    sqlx::query("update executions set phase='generating', phase_at=clock_timestamp() where id=$1")
        .bind(run.execution_id)
        .execute(&pool)
        .await?;
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);
    assert!(stop_command(&pool, seed.conversation_id).await.is_none());
    Ok(())
}

async fn set_worktree(pool: &PgPool, seed: &Seed, state: &str) {
    sqlx::query("update conversations set worktree=$2 where id=$1")
        .bind(seed.conversation_id)
        .bind(
            json!({"state": state, "source_workdir": "/src", "branch": "b", "base": "main",
                     "path": "/wt"}),
        )
        .execute(pool)
        .await
        .unwrap();
}

async fn live_executions(pool: &PgPool, conversation: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "select count(*) from executions where conversation_id=$1
         and state not in ('stopped','failed')",
    )
    .bind(conversation)
    .fetch_one(pool)
    .await
}

async fn input_state(pool: &PgPool, input: Uuid) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input)
        .fetch_one(pool)
        .await
}

/// Усыплённую сессию приняли, рабочая копия убрана. Следующее сообщение разбудить её не
/// может, но и теряться не должно: ввод встаёт в очередь, как у любой остановленной сессии.
#[tokio::test]
async fn message_to_a_hibernated_session_without_worktree_stays_queued() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, run) = setup(&pool).await;
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 1);
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![
                    execution_fact(&run, "stopping", ""),
                    execution_fact(&run, "stopped", "user_stop"),
                ],
            ),
        )
        .await?;
    set_worktree(&pool, &seed, "removed").await;
    let submitted = owner_input(&pool, seed.conversation_id, "ещё одно").await?;
    assert_eq!(input_state(&pool, submitted.input_id).await?, "queued");
    assert_eq!(live_executions(&pool, seed.conversation_id).await?, 0);
    assert_eq!(
        queued_pauses(&pool, seed.conversation_id).await?,
        json!([{"reason":"hibernated"}]),
        "nothing woke up, so the pause stays"
    );
    Ok(())
}

/// Остановка усыпления в полёте, в сессию пришёл ввод, и её приняли: рабочая копия уже
/// убирается. Запись `stopped` обязана примениться — иначе встаёт журнал всей машины.
#[tokio::test]
async fn stop_fact_applies_when_the_wake_cannot_start() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, run) = setup(&pool).await;
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 1);
    let submitted = owner_input(&pool, seed.conversation_id, "wake").await?;
    set_worktree(&pool, &seed, "removing").await;
    let journal = Uuid::now_v7();
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                journal,
                vec![
                    execution_fact(&run, "stopping", ""),
                    execution_fact(&run, "stopped", "user_stop"),
                ],
            ),
        )
        .await?;
    let (state, outcome, committed): (String, Option<String>, i64) = sqlx::query_as(
        "select e.state, e.outcome, j.committed_seq from executions e, journal_cursors j
         where e.id=$1 and j.journal_id=$2",
    )
    .bind(run.execution_id)
    .bind(journal)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        (state.as_str(), outcome.as_deref(), committed),
        ("stopped", Some("hibernated"), 2)
    );
    assert_eq!(live_executions(&pool, seed.conversation_id).await?, 0);
    assert_eq!(input_state(&pool, submitted.input_id).await?, "queued");
    let stops: i64 = sqlx::query_scalar("select count(*) from journal_stops")
        .fetch_one(&pool)
        .await?;
    assert_eq!(stops, 0, "the journal went on without a stop");
    Ok(())
}

/// Владелец остановил сессию, а машина перезагрузилась раньше, чем остановка применилась.
/// Ввод в очереди процесс не поднимает: остановка владельца ждёт владельца.
#[tokio::test]
async fn reboot_does_not_restart_a_session_the_owner_stopped() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let run = start_running(&pool, &seed).await;
    request_stop_execution(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        false,
        &Uuid::now_v7().to_string(),
        Uuid::now_v7(),
    )
    .await?;
    let submitted = owner_input(&pool, seed.conversation_id, "потом").await?;
    stop_by_reboot(&pool, &seed, &run).await;
    assert_eq!(live_executions(&pool, seed.conversation_id).await?, 0);
    assert_eq!(input_state(&pool, submitted.input_id).await?, "queued");
    assert!(
        queued_pauses(&pool, seed.conversation_id)
            .await?
            .as_array()
            .is_some_and(|pauses| pauses.iter().any(|pause| pause["reason"] == "user_stop")),
        "the owner's stop is still in force"
    );
    // И следующее сообщение не будит: решение владельца не отменяет ни перезагрузка, ни ввод.
    owner_input(&pool, seed.conversation_id, "ещё").await?;
    assert_eq!(live_executions(&pool, seed.conversation_id).await?, 0);
    Ok(())
}

/// Фоновая задача сессии, завершившаяся `ended_ago` назад.
async fn background_task_ended(
    pool: &PgPool,
    run: &StartedExecution,
    conversation: Uuid,
    ended_ago: Duration,
) {
    let ended = Utc::now() - TimeDelta::from_std(ended_ago).unwrap();
    sqlx::query(
        "insert into background_tasks(conversation_id,task_id,execution_id,generation,
             source_revision,kind,description,state,started_at,ended_at)
         values($1,$2,$3,$4,1,'agent','субагент','completed',$5,$6)",
    )
    .bind(conversation)
    .bind(format!("task-{}", Uuid::now_v7()))
    .bind(run.execution_id)
    .bind(run.generation)
    .bind(ended - TimeDelta::hours(3))
    .bind(ended)
    .execute(pool)
    .await
    .unwrap();
}

/// Ход кончился давно, но фоновый субагент завершился только что: CLI вот-вот начнёт
/// ход пробуждения с его результатом. Простой отсчитывается от последнего признака
/// работы, поэтому ни обход, ни перепроверка под замком очереди сессию не усыпляют.
#[tokio::test]
async fn background_task_that_just_ended_blocks_hibernation() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, run) = setup(&pool).await;
    background_task_ended(
        &pool,
        &run,
        seed.conversation_id,
        Duration::from_secs(61 * 60),
    )
    .await;
    background_task_ended(&pool, &run, seed.conversation_id, Duration::from_secs(1)).await;
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 0);
    let mut conn = pool.acquire().await?;
    assert!(
        !hibernate::hibernate_in_tx(&mut conn, seed.conversation_id).await?,
        "the recheck under the queue lock refuses too"
    );
    drop(conn);
    assert!(stop_command(&pool, seed.conversation_id).await.is_none());
    Ok(())
}

/// Последняя фоновая задача кончилась раньше, чем истёк срок простоя: сессия засыпает.
/// Задача прежнего, уже мёртвого исполнения навсегда осталась `running` без `ended_at`:
/// она не работает и сессию не держит.
#[tokio::test]
async fn background_task_that_ended_long_ago_allows_hibernation() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, run) = setup(&pool).await;
    background_task_ended(
        &pool,
        &run,
        seed.conversation_id,
        Duration::from_secs(61 * 60),
    )
    .await;
    sqlx::query(
        "insert into background_tasks(conversation_id,task_id,execution_id,generation,
             source_revision,kind,description,state,started_at)
         values($1,'task-of-a-dead-execution',$2,0,1,'bash','сборка','running',$3)",
    )
    .bind(seed.conversation_id)
    .bind(Uuid::now_v7())
    .bind(Utc::now() - TimeDelta::hours(5))
    .execute(&pool)
    .await?;
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 1);
    assert!(stop_command(&pool, seed.conversation_id).await.is_some());
    Ok(())
}

/// Перепроверка под замком сама держит срок простоя: только что начавшийся простой
/// не усыпляется, даже если вызвать её мимо выборки кандидатов.
#[tokio::test]
async fn recheck_refuses_a_fresh_idle_state() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, _run) = setup(&pool).await;
    idle_since(&pool, seed.conversation_id, Duration::from_secs(1)).await;
    let mut conn = pool.acquire().await?;
    assert!(!hibernate::hibernate_in_tx(&mut conn, seed.conversation_id).await?);
    drop(conn);
    assert!(stop_command(&pool, seed.conversation_id).await.is_none());
    Ok(())
}

/// Ввод будит усыплённую сессию уже под её очередью, а разбор лимитов берёт строку
/// провайдера раньше очередей. Занятую строку пробуждение не ждёт: запуск откладывается на
/// отдельную транзакцию в обычном порядке и не теряется.
#[tokio::test]
async fn a_wake_never_waits_for_the_provider_row() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, run) = setup(&pool).await;
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 1);
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(
                Uuid::now_v7(),
                vec![
                    execution_fact(&run, "stopping", ""),
                    execution_fact(&run, "stopped", "user_stop"),
                ],
            ),
        )
        .await?;
    let mut limits = pool.begin().await?;
    let locked = sqlx::query("select provider from provider_limits for update")
        .execute(&mut *limits)
        .await?
        .rows_affected();
    assert_eq!(locked, 1, "the first start created the provider row");
    let holder = pid(&mut limits).await;
    let done = AtomicBool::new(false);
    let input = async {
        let submitted = owner_input(&pool, seed.conversation_id, "проснись").await;
        done.store(true, Ordering::SeqCst);
        submitted
    };
    let probe = async {
        finishes_without_waiting(&pool, holder, &done).await;
        assert_free(
            &mut limits,
            "select conversation_id from queue_state where conversation_id=$1 for update nowait",
            seed.conversation_id,
        )
        .await;
        limits.commit().await.unwrap();
    };
    let (submitted, ()) = tokio::join!(input, probe);
    let submitted = submitted?;
    canterlot_hub::rewinds::run_deferred_restarts(&pool).await?;
    assert_eq!(live_executions(&pool, seed.conversation_id).await?, 1);
    assert_eq!(queued_pauses(&pool, seed.conversation_id).await?, json!([]));
    assert_eq!(input_state(&pool, submitted.input_id).await?, "queued");
    // Отметка отложенного запуска одноразовая.
    let due: bool = sqlx::query_scalar("select exists(select 1 from executions where restart_due)")
        .fetch_one(&pool)
        .await?;
    assert!(!due);
    Ok(())
}

/// Боковой чат усыпляется, пока в него приходит вопрос, и пробуждение откладывается из-за
/// занятой строки провайдера. Второй вопрос опережает отложенный запуск и сам поднимает копию:
/// паузы пробуждения должны уйти вместе с ним, иначе оба вопроса останутся в очереди.
async fn a_second_message_before_the_deferred_wake(outcome: &str) -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let parent = seed.conversation_id;
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state,native_conversation_id)
         values($1,$2,1,'stopped','parent-native')",
    )
    .bind(Uuid::now_v7())
    .bind(parent)
    .execute(&pool)
    .await?;
    testkit::seed_recorded_turn(&pool, parent).await;
    let copy = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    sqlx::query("update conversations set side_of=$2,side_kind='chat' where id=$1")
        .bind(copy)
        .bind(parent)
        .execute(&pool)
        .await?;
    let copy_seed = Seed {
        conversation_id: copy,
        ..seed
    };
    let run = start_running(&pool, &copy_seed).await;
    idle_since(&pool, copy, Duration::from_secs(61 * 60)).await;
    let rebooted = outcome == "machine_rebooted";
    if !rebooted {
        let mut conn = pool.acquire().await?;
        assert!(hibernate::hibernate_in_tx(&mut conn, copy).await?);
    }
    let say = async |text: &str| {
        canterlot_hub::conversations::submit_message(
            &pool,
            canterlot_hub::conversations::SubmitMessage {
                owner_id: copy_seed.owner_id,
                conversation_id: copy,
                key: Uuid::now_v7().to_string(),
                content: vec![ContentBlock::Text { text: text.into() }],
                attachment_ids: Vec::new(),
                retry_of: None,
                received_at: Utc::now(),
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap()
    };
    let first = say("первый вопрос").await;
    let mut limits = pool.begin().await?;
    sqlx::query("select provider from provider_limits for update")
        .execute(&mut *limits)
        .await?;
    let mut facts = Vec::new();
    if !rebooted {
        facts.push(execution_fact(&run, "stopping", ""));
    }
    facts.push(execution_fact(&run, "stopped", outcome));
    Ingest::new(pool.clone())
        .apply_batch(
            seed.machine_id,
            &seed.credential_digest(),
            JournalKind::Sj,
            &batch(Uuid::now_v7(), facts),
        )
        .await?;
    limits.commit().await?;
    assert_eq!(
        live_executions(&pool, copy).await?,
        0,
        "the wake is deferred"
    );

    say("второй вопрос").await;
    assert_eq!(live_executions(&pool, copy).await?, 1);
    canterlot_hub::rewinds::run_deferred_restarts(&pool).await?;
    assert_eq!(live_executions(&pool, copy).await?, 1);
    assert_eq!(queued_pauses(&pool, copy).await?, json!([]));
    let due: bool = sqlx::query_scalar("select exists(select 1 from executions where restart_due)")
        .fetch_one(&pool)
        .await?;
    assert!(!due, "the start that happened supersedes the deferred one");

    let next: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(copy)
    .fetch_one(&pool)
    .await?;
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(&pool, next, state, None, Uuid::now_v7()).await?;
    }
    let delivered = dispatch_next(
        &pool,
        copy,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into()],
        },
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        matches!(delivered, DispatchOutcome::Dispatched { .. }),
        "{delivered:?}"
    );
    assert_eq!(input_state(&pool, first.input_id).await?, "dispatched");
    Ok(())
}

#[tokio::test]
async fn a_second_message_does_not_strand_a_deferred_hibernation_wake() -> TestResult {
    a_second_message_before_the_deferred_wake("user_stop").await
}

#[tokio::test]
async fn a_second_message_does_not_strand_a_deferred_reboot_wake() -> TestResult {
    a_second_message_before_the_deferred_wake("machine_rebooted").await
}

const OWNER_RESERVE: &str = "select exists(select 1 from queue_state q,
   jsonb_array_elements(q.hold_reasons) h
   where q.conversation_id=$1 and h->>'reason'='weekly_reserve'
     and coalesce(h->>'account','owner')='owner')";

async fn relabel(pool: &PgPool, machine: Uuid, account: &str) {
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account)
         values($1,'synthetic','claude','synthetic',$2)
         on conflict(machine_id,harness) do update set account=excluded.account",
    )
    .bind(machine)
    .bind(account)
    .execute(pool)
    .await
    .unwrap();
}

async fn owner_reserve(pool: &PgPool) {
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_reserve_active)
         values('claude','owner',true)
         on conflict(provider,account) do update set weekly_reserve_active=true",
    )
    .execute(pool)
    .await
    .unwrap();
}

/// Харнесса ещё нет в отчётах машины, и старт читает запасную запись `owner`. Отчёт добавляет
/// его под другой записью раньше, чем строка пары взята: удержание по чужой записи не пишется,
/// а запуск повторяется.
#[tokio::test]
async fn a_start_never_holds_for_an_account_the_session_has_left() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, run) = setup(&pool).await;
    sqlx::query("delete from machine_harnesses where machine_id=$1")
        .bind(seed.machine_id)
        .execute(&pool)
        .await?;
    assert_eq!(hibernate::sweep(&pool, &Presence::default()).await?, 1);
    owner_input(&pool, seed.conversation_id, "проснись").await?;
    for (state, outcome) in [
        (ExecutionState::Stopping, None),
        (ExecutionState::Stopped, Some("user_stop")),
    ] {
        executions::set_state(&pool, run.execution_id, state, outcome, Uuid::now_v7()).await?;
    }
    owner_reserve(&pool).await;
    // Замок таблицы останавливает старт между чтением учётной записи и замком строки.
    let mut gate = pool.begin().await?;
    sqlx::query("lock table provider_limits in exclusive mode")
        .execute(&mut *gate)
        .await?;
    let holder = pid(&mut gate).await;
    let wake = async {
        let mut tx = pool.begin().await?;
        let woken = hibernate::wake_in_tx(&mut tx, seed.conversation_id, Uuid::now_v7()).await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(woken)
    };
    let report = async {
        waiting_behind(&pool, holder, 1).await;
        relabel(&pool, seed.machine_id, "work").await;
        gate.commit().await.unwrap();
    };
    let (woken, ()) = tokio::join!(wake, report);
    assert!(!woken?, "the stale pair is not used");
    canterlot_hub::rewinds::run_deferred_restarts(&pool).await?;
    assert_eq!(live_executions(&pool, seed.conversation_id).await?, 1);
    let held: bool = sqlx::query_scalar(OWNER_RESERVE)
        .bind(seed.conversation_id)
        .fetch_one(&pool)
        .await?;
    assert!(!held);
    Ok(())
}

/// Удержание по записи, из которой разговор уже ушёл без смены метки (харнесса не было в
/// отчётах), снимает выход этой записи из резерва. Разрешение обойти резерв своей записи он
/// не трогает.
#[tokio::test]
async fn leaving_the_reserve_releases_a_session_that_moved_to_another_account() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let seed = testkit::seed(&pool).await;
    relabel(&pool, seed.machine_id, "work").await;
    owner_reserve(&pool).await;
    sqlx::query("update provider_limits set weekly_low_count=2")
        .execute(&pool)
        .await?;
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(seed.conversation_id)
        .bind(json!([{"reason":"weekly_reserve","provider":"claude","resets_at":null}]))
        .execute(&pool)
        .await?;
    sqlx::query(
        "update conversations set reserve_override_until=clock_timestamp()+interval '1 day'
          where id=$1",
    )
    .bind(seed.conversation_id)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    canterlot_hub::crunch::apply_weekly_rule_in_tx(
        &mut tx,
        seed.owner_id,
        "claude",
        "owner",
        &Default::default(),
        Utc::now(),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    let held: bool = sqlx::query_scalar(OWNER_RESERVE)
        .bind(seed.conversation_id)
        .fetch_one(&pool)
        .await?;
    assert!(!held);
    let overridden: bool = sqlx::query_scalar(
        "select reserve_override_until is not null from conversations where id=$1",
    )
    .bind(seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert!(overridden);
    Ok(())
}
