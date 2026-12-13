//! Конкретная модель за псевдонимом: исполнение, проекция сессии и последнее
//! разрешение псевдонима на машине со сменой версии.
use crate::support::cases::run_cases;
use canterlot_hub::{
    activity::{self, Thresholds},
    config::ActivityConfig,
    conversations, executions, history,
    ingest::{Ingest, IngestOutcome, JournalKind},
    model::ExecutionState,
    model_resolution,
    testkit::{self, Seed},
};
use canterlot_proto::worker::v1::{record_body::Body, *};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// Журнал одного исполнения: поздние записи досылаются в него же следующими номерами.
struct Journal {
    execution_id: Uuid,
    journal_id: Uuid,
    next_seq: u64,
}

fn block(agent: &str, model: &str) -> Body {
    Body::BlockStarted(BlockStarted {
        block_id: Uuid::now_v7().to_string(),
        kind: "text".into(),
        agent: agent.into(),
        model: model.into(),
        ..Default::default()
    })
}

async fn send(pool: &PgPool, seed: &Seed, journal: &mut Journal, bodies: Vec<Body>) {
    let first = journal.next_seq;
    journal.next_seq += bodies.len() as u64;
    let batch = JournalRecords {
        journal_id: journal.journal_id.to_string(),
        records: bodies
            .into_iter()
            .enumerate()
            .map(|(index, body)| JournalRecord {
                seq: first + index as u64,
                body: Some(RecordBody { body: Some(body) }),
            })
            .collect(),
    };
    assert_eq!(
        Ingest::new(pool.clone())
            .apply_batch(
                seed.machine_id,
                &seed.credential_digest(),
                JournalKind::Sj,
                &batch
            )
            .await
            .unwrap(),
        IngestOutcome::Committed {
            up_to_seq: journal.next_seq - 1
        }
    );
}

async fn run_journal(pool: &PgPool, seed: &Seed, blocks: &[(&str, &str)]) -> Journal {
    let execution = executions::start(pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, execution.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    let mut journal = Journal {
        execution_id: execution.execution_id,
        journal_id: Uuid::now_v7(),
        next_seq: 1,
    };
    let mut bodies = vec![Body::JournalOpened(JournalOpened {
        execution_id: execution.execution_id.to_string(),
        generation: execution.generation as u64,
        supervisor_protocol_version: 1,
    })];
    bodies.extend(blocks.iter().map(|(agent, model)| block(agent, model)));
    send(pool, seed, &mut journal, bodies).await;
    for (state, outcome) in [
        (ExecutionState::Stopping, None),
        (ExecutionState::Stopped, Some("normal_exit")),
    ] {
        executions::set_state(pool, execution.execution_id, state, outcome, Uuid::now_v7())
            .await
            .unwrap();
    }
    journal
}

async fn run_execution(pool: &PgPool, seed: &Seed, blocks: &[(&str, &str)]) -> Uuid {
    run_journal(pool, seed, blocks).await.execution_id
}

async fn set_model(pool: &PgPool, seed: &Seed, model: &str) {
    sqlx::query("update conversations set model = $2 where id = $1")
        .bind(seed.conversation_id)
        .bind(model)
        .execute(pool)
        .await
        .unwrap();
}

async fn resolved_detail(pool: &PgPool, seed: &Seed) -> Option<String> {
    activity::refresh(
        pool,
        seed.conversation_id,
        Utc::now(),
        &Thresholds::from(&ActivityConfig::default()),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    conversations::detail(&mut conn, seed.owner_id, seed.conversation_id)
        .await
        .unwrap()
        .unwrap()
        .model_resolved
}

#[tokio::test]
async fn alias_resolution_is_stored_and_tracks_new_version() {
    let pool = canterlot_hub::testkit::db().await;
    let seed = testkit::seed(&pool).await;
    set_model(&pool, &seed, "fable[1m]").await;
    assert_eq!(resolved_detail(&pool, &seed).await, None);

    // Субагент на Haiku не подменяет модель основного агента.
    let first = run_execution(
        &pool,
        &seed,
        &[("", "claude-fable-5-1"), ("Explore", "claude-haiku-5-5")],
    )
    .await;
    let pair: (Option<String>, Option<String>) =
        sqlx::query_as("select model_requested, model_resolved from executions where id = $1")
            .bind(first)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        pair,
        (Some("fable[1m]".into()), Some("claude-fable-5-1".into()))
    );
    assert_eq!(
        resolved_detail(&pool, &seed).await.as_deref(),
        Some("claude-fable-5-1")
    );

    run_execution(&pool, &seed, &[("main", "claude-fable-5-2")]).await;
    assert_eq!(
        resolved_detail(&pool, &seed).await.as_deref(),
        Some("claude-fable-5-2")
    );
    let mut conn = pool.acquire().await.unwrap();
    let machine = model_resolution::machine_resolutions(&mut conn, seed.machine_id)
        .await
        .unwrap();
    let fable = &machine[&("synthetic".to_owned(), "fable[1m]".to_owned())];
    assert_eq!(fable.model, "claude-fable-5-2");
    assert_eq!(fable.previous.as_deref(), Some("claude-fable-5-1"));
    assert!(fable.changed_at.is_some());
    assert_eq!(machine.len(), 1, "субагент не даёт разрешения псевдониму");

    // Повтор той же версии сохраняет отметку о смене.
    drop(conn);
    run_execution(&pool, &seed, &[("", "claude-fable-5-2")]).await;
    let mut conn = pool.acquire().await.unwrap();
    let again = model_resolution::machine_resolutions(&mut conn, seed.machine_id)
        .await
        .unwrap();
    assert_eq!(
        again[&("synthetic".to_owned(), "fable[1m]".to_owned())].changed_at,
        fable.changed_at
    );
}

#[tokio::test]
async fn switched_alias_falls_back_to_machine_resolution() {
    let pool = canterlot_hub::testkit::db().await;
    let seed = testkit::seed(&pool).await;
    set_model(&pool, &seed, "opus[1m]").await;
    run_execution(&pool, &seed, &[("", "claude-opus-5-5")]).await;
    // Другая сессия той же машины уже видела, во что разрешается `fable[1m]`.
    sqlx::query("insert into model_resolutions (machine_id, harness, alias, resolved, observed_at) values ($1, 'synthetic', 'fable[1m]', 'claude-fable-5-2', now())")
        .bind(seed.machine_id)
        .execute(&pool)
        .await
        .unwrap();
    set_model(&pool, &seed, "fable[1m]").await;
    assert_eq!(
        resolved_detail(&pool, &seed).await.as_deref(),
        Some("claude-fable-5-2")
    );
    // Блок прежней модели после смены не записывается ни в исполнение, ни на машину.
    let late = run_execution(&pool, &seed, &[("", "claude-opus-5-5")]).await;
    let resolved: Option<String> =
        sqlx::query_scalar("select model_resolved from executions where id = $1")
            .bind(late)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(resolved, None);
    // Полное имя модели — не псевдоним: на машине не запоминается.
    set_model(&pool, &seed, "claude-opus-5-5").await;
    run_execution(&pool, &seed, &[("", "claude-opus-5-5")]).await;
    assert_eq!(
        resolved_detail(&pool, &seed).await.as_deref(),
        Some("claude-opus-5-5")
    );
    let aliases: Vec<String> = sqlx::query_scalar(
        "select alias from model_resolutions where machine_id = $1 order by alias",
    )
    .bind(seed.machine_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(aliases, ["fable[1m]", "opus[1m]"]);
}

/// Строки ленты о смене модели в том виде, в каком их читает клиент после перезагрузки.
async fn model_lines(pool: &PgPool, seed: &Seed) -> Vec<Value> {
    let mut conn = pool.acquire().await.unwrap();
    let page = history::page(
        &mut conn,
        seed.owner_id,
        seed.conversation_id,
        history::HistoryCursor::Tail,
        200,
    )
    .await
    .unwrap()
    .unwrap();
    serde_json::to_value(page).unwrap()["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["kind"] == "model_change")
        .cloned()
        .collect()
}

fn pair(line: &Value) -> (&str, &str, &str) {
    (
        line["previous"].as_str().unwrap(),
        line["resolved"].as_str().unwrap(),
        line["direction"].as_str().unwrap(),
    )
}

/// `model_change` карточки сессии после пересчёта проекции.
async fn detail_change(pool: &PgPool, seed: &Seed) -> Value {
    resolved_detail(pool, seed).await;
    let mut conn = pool.acquire().await.unwrap();
    let detail = conversations::detail(&mut conn, seed.owner_id, seed.conversation_id)
        .await
        .unwrap()
        .unwrap();
    serde_json::to_value(detail).unwrap()["model_change"].clone()
}

async fn conversation_events(pool: &PgPool, seed: &Seed, kind: &str) -> Vec<(i64, Value)> {
    sqlx::query_as(
        "select scope_seq, payload from events where scope=$1 and kind=$2 order by scope_seq",
    )
    .bind(format!("conversation:{}", seed.conversation_id))
    .bind(kind)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn opus_session(pool: &PgPool) -> Seed {
    let seed = testkit::seed(pool).await;
    set_model(pool, &seed, "opus").await;
    seed
}

async fn downgrade_leaves_one_line_in_the_feed(pool: PgPool) {
    let seed = opus_session(&pool).await;
    run_execution(&pool, &seed, &[("", "claude-opus-5-5")]).await;
    assert!(model_lines(&pool, &seed).await.is_empty());
    assert_eq!(detail_change(&pool, &seed).await, Value::Null);

    // Повторный блок той же модели ничего не добавляет ни в этом ходе, ни в следующем.
    run_execution(
        &pool,
        &seed,
        &[("", "claude-opus-4-8"), ("", "claude-opus-4-8")],
    )
    .await;
    run_execution(&pool, &seed, &[("", "claude-opus-4-8")]).await;

    let lines = model_lines(&pool, &seed).await;
    assert_eq!(lines.len(), 1);
    assert_eq!(
        pair(&lines[0]),
        ("claude-opus-5-5", "claude-opus-4-8", "downgrade")
    );
    assert!(lines[0]["created_at"].is_string());

    // Строка стоит между ответом прежней модели и первым блоком новой.
    let events = conversation_events(&pool, &seed, "session_model_changed").await;
    assert_eq!(events.len(), 1);
    let (seq, payload) = &events[0];
    assert_eq!(lines[0]["created_seq"], seq.to_string());
    assert_eq!(payload["id"], lines[0]["id"]);
    assert_eq!(
        pair(payload),
        ("claude-opus-5-5", "claude-opus-4-8", "downgrade")
    );
    let blocks: Vec<(i64, String)> = sqlx::query_as(
        "select created_seq, model from blocks where conversation_id=$1 order by created_seq",
    )
    .bind(seed.conversation_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(blocks[0].0 < *seq && *seq < blocks[1].0);

    let expected = json!({"previous": "claude-opus-5-5", "direction": "downgrade"});
    assert_eq!(detail_change(&pool, &seed).await, expected);
    let derived = conversation_events(&pool, &seed, "derived_changed").await;
    assert_eq!(
        derived.last().unwrap().1["settings"]["model_change"],
        expected
    );

    let mut conn = pool.acquire().await.unwrap();
    let machine = model_resolution::machine_resolutions(&mut conn, seed.machine_id)
        .await
        .unwrap();
    let opus =
        serde_json::to_value(&machine[&("synthetic".to_owned(), "opus".to_owned())]).unwrap();
    assert_eq!(opus["previous"], "claude-opus-5-5");
    assert_eq!(opus["direction"], "downgrade");
}

async fn change_inside_one_execution_leaves_one_line(pool: PgPool) {
    let seed = opus_session(&pool).await;
    run_execution(
        &pool,
        &seed,
        &[
            ("", "claude-opus-5-5"),
            ("Explore", "claude-haiku-5-5"),
            ("", "claude-opus-4-8"),
            ("", "claude-opus-4-8"),
        ],
    )
    .await;
    let lines = model_lines(&pool, &seed).await;
    assert_eq!(lines.len(), 1);
    assert_eq!(
        pair(&lines[0]),
        ("claude-opus-5-5", "claude-opus-4-8", "downgrade")
    );
    assert_eq!(
        detail_change(&pool, &seed).await["previous"],
        "claude-opus-5-5"
    );
}

async fn upgrade_is_not_a_downgrade(pool: PgPool) {
    let seed = opus_session(&pool).await;
    run_execution(&pool, &seed, &[("", "claude-opus-5-5")]).await;
    run_execution(&pool, &seed, &[("", "claude-opus-5-6")]).await;
    let lines = model_lines(&pool, &seed).await;
    assert_eq!(lines.len(), 1);
    assert_eq!(
        pair(&lines[0]),
        ("claude-opus-5-5", "claude-opus-5-6", "upgrade")
    );
    assert_eq!(
        detail_change(&pool, &seed).await,
        json!({"previous": "claude-opus-5-5", "direction": "upgrade"})
    );
}

async fn late_block_of_an_older_execution_records_nothing(pool: PgPool) {
    let seed = opus_session(&pool).await;
    let mut silent = run_journal(&pool, &seed, &[]).await;
    run_execution(&pool, &seed, &[("", "claude-opus-4-8")]).await;
    send(
        &pool,
        &seed,
        &mut silent,
        vec![block("", "claude-opus-5-5")],
    )
    .await;

    assert!(model_lines(&pool, &seed).await.is_empty());
    let stored: Option<String> =
        sqlx::query_scalar("select model_resolved from executions where id = $1")
            .bind(silent.execution_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, None);
    let machine: String =
        sqlx::query_scalar("select resolved from model_resolutions where machine_id = $1")
            .bind(seed.machine_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(machine, "claude-opus-4-8");
}

async fn owner_switch_is_not_a_downgrade_of_the_alias(pool: PgPool) {
    let seed = opus_session(&pool).await;
    run_execution(&pool, &seed, &[("", "claude-opus-5-5")]).await;
    set_model(&pool, &seed, "sonnet").await;
    // Блок прежней модели после смены ничего не записывает.
    run_execution(&pool, &seed, &[("", "claude-opus-5-5")]).await;
    assert!(model_lines(&pool, &seed).await.is_empty());

    run_execution(&pool, &seed, &[("", "claude-sonnet-5-5")]).await;
    let lines = model_lines(&pool, &seed).await;
    assert_eq!(lines.len(), 1);
    assert_eq!(
        pair(&lines[0]),
        ("claude-opus-5-5", "claude-sonnet-5-5", "unknown")
    );
    assert_eq!(detail_change(&pool, &seed).await, Value::Null);
}

/// Новая сессия сразу получила старую версию: строки в ленте нет, но карточка
/// называет прежнее разрешение псевдонима на машине.
async fn first_turn_is_compared_with_the_machine_alias(pool: PgPool) {
    let seed = opus_session(&pool).await;
    run_execution(&pool, &seed, &[("", "claude-opus-5-5")]).await;
    let fresh = Seed {
        owner_id: seed.owner_id,
        machine_id: seed.machine_id,
        conversation_id: testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await,
    };
    set_model(&pool, &fresh, "opus").await;
    run_execution(&pool, &fresh, &[("", "claude-opus-4-8")]).await;

    assert!(model_lines(&pool, &fresh).await.is_empty());
    let expected = json!({"previous": "claude-opus-5-5", "direction": "downgrade"});
    assert_eq!(detail_change(&pool, &fresh).await, expected);
    // Следующий ход той же модели пометку не снимает.
    run_execution(&pool, &fresh, &[("", "claude-opus-4-8")]).await;
    assert_eq!(detail_change(&pool, &fresh).await, expected);
}

fn started_block(
    block_id: Uuid,
    kind: &str,
    agent: &str,
    model: &str,
    parent: Option<Uuid>,
) -> Body {
    Body::BlockStarted(BlockStarted {
        block_id: block_id.to_string(),
        kind: kind.into(),
        agent: agent.into(),
        model: model.into(),
        parent_block_id: parent.map(|id| id.to_string()).unwrap_or_default(),
        ..Default::default()
    })
}

type ExecutionPair = (Option<String>, Option<String>, Option<i64>, Option<i64>);

async fn execution_pair(pool: &PgPool, execution_id: Uuid) -> ExecutionPair {
    sqlx::query_as(
        "select model_requested, model_resolved, context_tokens, context_window_tokens \
         from executions where id = $1",
    )
    .bind(execution_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn model_event_counts(pool: &PgPool, conversation_id: Uuid) -> (i64, i64) {
    let changed: i64 = sqlx::query_scalar(
        "select count(*) from events where kind='session_model_changed' and conversation_id=$1",
    )
    .bind(conversation_id)
    .fetch_one(pool)
    .await
    .unwrap();
    let context: i64 = sqlx::query_scalar(
        "select count(*) from events where kind='context_changed' and conversation_id=$1",
    )
    .bind(conversation_id)
    .fetch_one(pool)
    .await
    .unwrap();
    (changed, context)
}

/// Результат инструмента — вывод, а не порождённый моделью текст: модель
/// ребёнка в нём не доказывает смену модели основного агента.
#[tokio::test]
async fn child_tool_result_does_not_switch_main_model() {
    let pool = canterlot_hub::testkit::db().await;
    let seed = opus_session(&pool).await;
    let execution = executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(&pool, execution.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    let mut journal = Journal {
        execution_id: execution.execution_id,
        journal_id: Uuid::now_v7(),
        next_seq: 1,
    };
    let a = "claude-opus-5-5";
    let b = "claude-opus-4-8";
    let call = Uuid::now_v7();
    send(
        &pool,
        &seed,
        &mut journal,
        vec![
            Body::JournalOpened(JournalOpened {
                execution_id: execution.execution_id.to_string(),
                generation: execution.generation as u64,
                supervisor_protocol_version: 1,
            }),
            started_block(Uuid::now_v7(), "text", "main", a, None),
            Body::ContextProgress(ContextProgress {
                execution_id: execution.execution_id.to_string(),
                generation: execution.generation as u64,
                context_tokens: 180_000,
                context_window_tokens: 1_000_000,
            }),
            started_block(call, "tool_call", "main", a, None),
            started_block(Uuid::now_v7(), "text", "Explore", b, Some(call)),
        ],
    )
    .await;

    let before = execution_pair(&pool, execution.execution_id).await;
    assert_eq!(
        before,
        (
            Some("opus".into()),
            Some(a.into()),
            Some(180_000),
            Some(1_000_000)
        )
    );
    let before_events = model_event_counts(&pool, seed.conversation_id).await;

    send(
        &pool,
        &seed,
        &mut journal,
        vec![
            started_block(Uuid::now_v7(), "tool_result", "main", b, Some(call)),
            started_block(Uuid::now_v7(), "tool_result", "orchestrator", b, Some(call)),
            started_block(Uuid::now_v7(), "tool_result", "orchestrator", b, None),
        ],
    )
    .await;
    assert_eq!(
        execution_pair(&pool, execution.execution_id).await,
        before,
        "результат ребёнка не меняет разрешение и расход основного агента"
    );
    assert_eq!(
        model_event_counts(&pool, seed.conversation_id).await,
        before_events
    );
    assert!(model_lines(&pool, &seed).await.is_empty());

    // Настоящий основной текст новой модели смену доказывает и гасит расход.
    send(
        &pool,
        &seed,
        &mut journal,
        vec![started_block(Uuid::now_v7(), "text", "main", b, None)],
    )
    .await;
    let after = execution_pair(&pool, execution.execution_id).await;
    assert_eq!(after.1.as_deref(), Some(b));
    assert_eq!((after.2, after.3), (None, None));
    let (changed, context) = model_event_counts(&pool, seed.conversation_id).await;
    assert_eq!(
        (changed, context),
        (before_events.0 + 1, before_events.1 + 1)
    );
}

#[tokio::test]
async fn model_change_cases() {
    let pool = canterlot_hub::testkit::db().await;
    run_cases!(pool.clone();
        downgrade_leaves_one_line_in_the_feed,
        change_inside_one_execution_leaves_one_line,
        upgrade_is_not_a_downgrade,
        late_block_of_an_older_execution_records_nothing,
        owner_switch_is_not_a_downgrade_of_the_alias,
        first_turn_is_compared_with_the_machine_alias,
    );
}
