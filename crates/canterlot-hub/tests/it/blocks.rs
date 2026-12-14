use canterlot_hub::{
    executions,
    ingest::{Ingest, IngestOutcome, JournalKind},
    model::ExecutionState,
    testkit::{self, Seed},
};
use canterlot_proto::worker::v1::{record_body::Body, *};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::cases::{Snapshot, restore, run_cases};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

struct Run {
    seed: Seed,
    execution: executions::StartedExecution,
    journal: Uuid,
    ingest: Ingest,
    seq: u64,
}
impl Run {
    async fn new(pool: &PgPool) -> Self {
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
        let mut run = Self {
            seed,
            execution,
            journal: Uuid::now_v7(),
            ingest: Ingest::new(pool.clone()),
            seq: 0,
        };
        run.send(vec![Body::JournalOpened(JournalOpened {
            execution_id: run.execution.execution_id.to_string(),
            generation: run.execution.generation as u64,
            supervisor_protocol_version: 1,
        })])
        .await;
        run
    }
    async fn send(&mut self, bodies: Vec<Body>) {
        let records = bodies
            .into_iter()
            .map(|body| {
                self.seq += 1;
                JournalRecord {
                    seq: self.seq,
                    body: Some(RecordBody { body: Some(body) }),
                }
            })
            .collect();
        let batch = JournalRecords {
            journal_id: self.journal.to_string(),
            records,
        };
        assert_eq!(
            self.ingest
                .apply_batch(
                    self.seed.machine_id,
                    &self.seed.credential_digest(),
                    JournalKind::Sj,
                    &batch
                )
                .await
                .unwrap(),
            IngestOutcome::Committed {
                up_to_seq: self.seq
            }
        );
    }
}
fn hash(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
fn start(id: Uuid) -> Body {
    Body::BlockStarted(BlockStarted {
        block_id: id.to_string(),
        rev: 0,
        kind: "text".into(),
        input_command_id: String::new(),
        parent_block_id: String::new(),
        ..Default::default()
    })
}
fn delta(id: Uuid, base: u64, rev: u64, text: &str) -> Body {
    Body::BlockDelta(BlockDelta {
        block_id: id.to_string(),
        base_rev: base,
        rev,
        append: text.into(),
    })
}
fn final_fact(id: Uuid, rev: u64, text: &str) -> Body {
    Body::BlockFinal(BlockFinal {
        block_id: id.to_string(),
        rev,
        text: text.into(),
        checksum: hash(text),
        text_omitted: false,
        ..Default::default()
    })
}
async fn block(pool: &PgPool, id: Uuid) -> (String, i64, String, Option<String>) {
    let mut conn = pool.acquire().await.unwrap();
    let text = canterlot_hub::blocks::read_text(&mut conn, id)
        .await
        .unwrap();
    let (rev, state, reason) =
        sqlx::query_as("select rev, state, incomplete_reason from blocks where block_id = $1")
            .bind(id)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    (text, rev, state, reason)
}
async fn events(pool: &PgPool, id: Uuid) -> Vec<(String, i64, Value)> {
    sqlx::query_as("select kind, scope_seq, payload from events where payload->>'block_id' = $1 order by scope_seq").bind(id.to_string()).fetch_all(pool).await.unwrap()
}

fn start_main_text(id: Uuid, main_assistant_text: bool) -> Body {
    Body::BlockStarted(BlockStarted {
        block_id: id.to_string(),
        rev: 0,
        kind: "text".into(),
        agent: "main".into(),
        model: "demo".into(),
        main_assistant_text,
        ..Default::default()
    })
}

async fn stored_provenance(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar("select main_assistant_text from blocks where block_id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn history_provenance(pool: &PgPool, run: &Run, ids: &[Uuid]) -> Vec<bool> {
    let mut conn = pool.acquire().await.unwrap();
    let page = canterlot_hub::history::page(
        &mut conn,
        run.seed.owner_id,
        run.seed.conversation_id,
        canterlot_hub::history::HistoryCursor::Tail,
        50,
    )
    .await
    .unwrap()
    .expect("history page");
    ids.iter()
        .map(|id| {
            page.items
                .iter()
                .find_map(|item| match item {
                    canterlot_hub::history::TimelineItem::Block(view) if view.id == *id => {
                        Some(view.main_assistant_text)
                    }
                    _ => None,
                })
                .expect("block in history")
        })
        .collect()
}

async fn set_start_revision(pool: &PgPool, run: &Run, revision: i64) {
    // Попытку старта не трогаем: настоящий запуск остаётся с нулём до выдачи и после.
    let updated = sqlx::query(
        "update commands
            set payload = payload || jsonb_build_object('inline_suggestion_revision', $2::bigint)
          where execution_id = $1 and kind = 'start_execution'",
    )
    .bind(run.execution.execution_id)
    .bind(revision)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(updated, 1, "the start command carries the revision");
}

/// Принятый обычный ввод владельца: команда того же исполнения и подтверждение агента.
async fn owner_turn(pool: &PgPool, run: &Run) -> Uuid {
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into commands
             (id, machine_id, conversation_id, execution_id, execution_generation,
              kind, payload, delivery_state, dispatch_attempt)
         values ($1, $2, $3, $4, $5, 'deliver_input', '{}', 'completed', 1)",
    )
    .bind(command)
    .bind(run.seed.machine_id)
    .bind(run.seed.conversation_id)
    .bind(run.execution.execution_id)
    .bind(run.execution.generation)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into inputs
             (id, conversation_id, owner_id, input_seq, idempotency_key, content, state,
              command_id, received_at, owner_authored, direct_owner_input, agent_confirmed_at)
         select $1, $2, $3, coalesce(max(input_seq), 0) + 1, $4, '[]', 'accepted',
                $5, clock_timestamp(), true, true, clock_timestamp()
           from inputs where conversation_id = $2",
    )
    .bind(Uuid::now_v7())
    .bind(run.seed.conversation_id)
    .bind(run.seed.owner_id)
    .bind(Uuid::now_v7().to_string())
    .bind(command)
    .execute(pool)
    .await
    .unwrap();
    command
}

fn start_inline_text(id: Uuid, input: Uuid, revision: u64) -> Body {
    Body::BlockStarted(BlockStarted {
        block_id: id.to_string(),
        rev: 0,
        kind: "text".into(),
        input_command_id: input.to_string(),
        agent: "main".into(),
        model: "demo".into(),
        main_assistant_text: true,
        inline_suggestion_revision: revision,
        ..Default::default()
    })
}

async fn stored_inline(pool: &PgPool, id: Uuid) -> Option<i64> {
    sqlx::query_scalar("select inline_suggestion_revision from blocks where block_id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn confirmed_inline_revision_is_stored_only_with_all_bindings(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    set_start_revision(&pool, &run, 4).await;
    let good = owner_turn(&pool, &run).await;
    let stale = owner_turn(&pool, &run).await;
    // Пересланный ввод остаётся owner_authored, но происхождение уже не прямое.
    let forwarded = owner_turn(&pool, &run).await;
    sqlx::query(
        "update inputs set origin = '{\"from\":\"other\"}'::jsonb, direct_owner_input = false
          where command_id = $1",
    )
    .bind(forwarded)
    .execute(&pool)
    .await
    .unwrap();
    let scheduled = owner_turn(&pool, &run).await;
    sqlx::query(
        "update inputs set owner_authored = false, direct_owner_input = false,
                         idempotency_key = 'scheduled-input:test'
          where command_id = $1",
    )
    .bind(scheduled)
    .execute(&pool)
    .await
    .unwrap();
    let service = owner_turn(&pool, &run).await;
    sqlx::query(
        "update inputs set owner_authored = false, direct_owner_input = false, service_note = true
          where command_id = $1",
    )
    .bind(service)
    .execute(&pool)
    .await
    .unwrap();
    let late = owner_turn(&pool, &run).await;
    sqlx::query(
        "update inputs set state = 'queued', direct_owner_input = false,
                         agent_confirmed_at = null
          where command_id = $1",
    )
    .bind(late)
    .execute(&pool)
    .await
    .unwrap();
    let ids = [
        Uuid::now_v7(), // good
        Uuid::now_v7(), // stale requested revision
        Uuid::now_v7(), // absent on the block
        Uuid::now_v7(), // forwarded origin even with owner_authored
        Uuid::now_v7(), // scheduled input
        Uuid::now_v7(), // service note
        Uuid::now_v7(), // acceptance unknown
        Uuid::now_v7(), // reasoning, not a main text
        Uuid::now_v7(), // good with the orchestrator label of Pi/OpenCode
        Uuid::now_v7(), // child agent, never main
    ];
    run.send(vec![
        start_inline_text(ids[0], good, 4),
        start_inline_text(ids[1], stale, 5),
        Body::BlockStarted(BlockStarted {
            block_id: ids[2].to_string(),
            rev: 0,
            kind: "text".into(),
            input_command_id: good.to_string(),
            agent: "main".into(),
            main_assistant_text: true,
            ..Default::default()
        }),
        start_inline_text(ids[3], forwarded, 4),
        start_inline_text(ids[4], scheduled, 4),
        start_inline_text(ids[5], service, 4),
        start_inline_text(ids[6], late, 4),
        Body::BlockStarted(BlockStarted {
            block_id: ids[7].to_string(),
            rev: 0,
            kind: "reasoning".into(),
            input_command_id: good.to_string(),
            agent: "main".into(),
            main_assistant_text: true,
            inline_suggestion_revision: 4,
            ..Default::default()
        }),
        Body::BlockStarted(BlockStarted {
            block_id: ids[8].to_string(),
            rev: 0,
            kind: "text".into(),
            input_command_id: good.to_string(),
            agent: "orchestrator".into(),
            model: "demo".into(),
            main_assistant_text: true,
            inline_suggestion_revision: 4,
            ..Default::default()
        }),
        Body::BlockStarted(BlockStarted {
            block_id: ids[9].to_string(),
            rev: 0,
            kind: "text".into(),
            input_command_id: good.to_string(),
            agent: "general".into(),
            model: "demo".into(),
            main_assistant_text: true,
            inline_suggestion_revision: 4,
            ..Default::default()
        }),
    ])
    .await;
    assert_eq!(stored_inline(&pool, ids[0]).await, Some(4));
    assert_eq!(stored_inline(&pool, ids[8]).await, Some(4));
    for (index, id) in ids.iter().enumerate().skip(1) {
        if index == 8 {
            continue;
        }
        assert_eq!(
            stored_inline(&pool, *id).await,
            None,
            "no proof may store a revision: {id}"
        );
    }
    // Повтор того же блока без подтверждения доверие не повышает.
    run.send(vec![Body::BlockStarted(BlockStarted {
        block_id: ids[0].to_string(),
        rev: 0,
        kind: "text".into(),
        input_command_id: good.to_string(),
        agent: "main".into(),
        main_assistant_text: true,
        ..Default::default()
    })])
    .await;
    assert_eq!(stored_inline(&pool, ids[0]).await, Some(4));
    Ok(())
}

async fn block_lifecycle_materializes_text(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![
        start(id),
        delta(id, 0, 1, "one"),
        delta(id, 1, 2, " two"),
        delta(id, 2, 3, " три"),
        final_fact(id, 4, "one two три"),
    ])
    .await;
    assert_eq!(
        block(&pool, id).await,
        ("one two три".into(), 4, "final".into(), None)
    );
    let ev = events(&pool, id).await;
    assert_eq!(
        ev.iter().map(|e| e.0.as_str()).collect::<Vec<_>>(),
        [
            "block_started",
            "block_delta",
            "block_delta",
            "block_delta",
            "block_final"
        ]
    );
    assert!(ev.windows(2).all(|w| w[1].1 == w[0].1 + 1));
    assert_eq!(ev[1].2["append"], "one");
    // Дельты уже несли весь текст: финал повторяет только сумму и признак.
    assert!(ev[4].2.get("text").is_none());
    assert_eq!(ev[4].2["text_omitted"], true);
    assert_eq!(ev[4].2["checksum"], hash("one two три"));
    Ok(())
}

async fn final_without_deltas_keeps_the_text(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![start(id), final_fact(id, 2, "short answer")])
        .await;
    let ev = events(&pool, id).await;
    let (_, _, payload) = ev.iter().find(|event| event.0 == "block_final").unwrap();
    assert_eq!(payload["text"], "short answer");
    assert_eq!(payload["text_omitted"], false);
    assert_eq!(payload["checksum"], hash("short answer"));
    Ok(())
}

/// Старый клиент без возможности получить финал без текста берёт его из блока.
async fn omitted_final_text_is_hydrated_for_an_old_client(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![
        start(id),
        delta(id, 0, 1, "one two три"),
        final_fact(id, 2, "one two три"),
    ])
    .await;
    let scope = canterlot_hub::events::Scope::Conversation {
        id: run.seed.conversation_id,
    };
    let canterlot_hub::events::ReadAfter::Events(rows) =
        canterlot_hub::events::read_after(&pool, &scope, 0, 100).await?
    else {
        panic!("the journal is readable");
    };
    let final_event = rows
        .iter()
        .find(|event| event.kind == "block_final")
        .unwrap();
    assert!(final_event.payload.get("text").is_none());
    let canterlot_hub::events::ReadAfter::Events(rows) =
        canterlot_hub::events::read_after_hydrated(&pool, &scope, 0, 100).await?
    else {
        panic!("the journal is readable");
    };
    let final_event = rows
        .iter()
        .find(|event| event.kind == "block_final")
        .unwrap();
    assert_eq!(final_event.payload["text"], "one two три");
    assert_eq!(final_event.payload["text_omitted"], false);
    Ok(())
}

/// Пропуск крупного финала делает воркер: старый вид с пустым текстом остаётся как есть.
async fn worker_omitted_final_keeps_the_old_wire_form(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    let piece = "a".repeat(14_000);
    let mut bodies = vec![start(id)];
    for rev in 1..=5 {
        bodies.push(delta(id, rev - 1, rev, &piece));
    }
    let text = piece.repeat(5);
    bodies.push(omitted_final(id, 6, hash(&text)));
    run.send(bodies).await;
    let ev = events(&pool, id).await;
    let (_, _, payload) = ev
        .iter()
        .find(|event| event.0 == "block_final")
        .expect("final event");
    assert_eq!(payload["text"], "");
    assert_eq!(payload["text_omitted"], true);
    let scope = canterlot_hub::events::Scope::Conversation {
        id: run.seed.conversation_id,
    };
    let canterlot_hub::events::ReadAfter::Events(rows) =
        canterlot_hub::events::read_after_hydrated(&pool, &scope, 0, 100).await?
    else {
        panic!("the journal is readable");
    };
    let final_event = rows
        .iter()
        .find(|event| event.kind == "block_final")
        .unwrap();
    assert_eq!(final_event.payload["text"], "");
    assert_eq!(final_event.payload["text_omitted"], true);
    Ok(())
}

/// Тело блока могло исчезнуть между записью события и чтением: компактный финал
/// старому клиенту не отдаётся, он берёт снимок.
async fn legacy_hydration_requires_a_resync_when_the_body_is_gone(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![
        start(id),
        delta(id, 0, 1, "one two три"),
        final_fact(id, 2, "one two три"),
    ])
    .await;
    sqlx::query("delete from blocks where block_id = $1")
        .bind(id)
        .execute(&pool)
        .await?;
    let scope = canterlot_hub::events::Scope::Conversation {
        id: run.seed.conversation_id,
    };
    assert!(matches!(
        canterlot_hub::events::read_after_hydrated(&pool, &scope, 0, 100).await?,
        canterlot_hub::events::ReadAfter::ResyncRequired { .. }
    ));
    Ok(())
}

async fn revision_gap_keeps_the_inline_final_text(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![
        start(id),
        delta(id, 0, 1, "A"),
        // База не совпадает: дельта отвергнута, у блока остаётся разрыв ревизий.
        delta(id, 9, 2, "B"),
        final_fact(id, 3, "A"),
    ])
    .await;
    let payload = events(&pool, id)
        .await
        .into_iter()
        .find(|event| event.0 == "block_final")
        .expect("final event")
        .2;
    assert_eq!(payload["text"], "A");
    assert_eq!(payload["text_omitted"], false);
    Ok(())
}

async fn covered_final_does_not_repeat_a_ten_kilobyte_text(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    let text = "abcdefghij".repeat(1024);
    let mut bodies = vec![start(id)];
    let mut rev = 0;
    for chunk in text.as_bytes().chunks(2048) {
        bodies.push(delta(id, rev, rev + 1, std::str::from_utf8(chunk)?));
        rev += 1;
    }
    bodies.push(final_fact(id, rev + 1, &text));
    while !bodies.is_empty() {
        let rest = bodies.split_off(bodies.len().min(8));
        run.send(bodies).await;
        bodies = rest;
    }
    assert_eq!(block(&pool, id).await.0, text);
    let payload: Value = sqlx::query_scalar(
        "select payload from events where kind='block_final' and payload->>'block_id'=$1",
    )
    .bind(id.to_string())
    .fetch_one(&pool)
    .await?;
    assert!(payload.get("text").is_none());
    let (bytes, legacy): (i64, i64) = sqlx::query_as(
        "select octet_length(payload::text)::bigint,
                octet_length((payload || jsonb_build_object('text', (select content from blocks where block_id=$1)))::text)::bigint
         from events where kind='block_final' and payload->>'block_id'=$1::text",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert!(
        bytes < 512 && bytes * 10 < legacy,
        "block_final payload {bytes} bytes, with the repeated text {legacy} bytes"
    );
    println!("block_final payload {bytes} bytes, before {legacy} bytes");
    Ok(())
}

async fn duplicate_and_stale_deltas_do_not_change_text(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![
        start(id),
        delta(id, 0, 1, "a"),
        delta(id, 0, 1, "a"),
        delta(id, 0, 0, "x"),
        start(id),
    ])
    .await;
    assert_eq!(block(&pool, id).await.0, "a");
    assert_eq!(events(&pool, id).await.len(), 2);
    assert_eq!(run.ingest.ignored_record_count(), 3);
    run.send(vec![delta(id, 3, 4, "gap"), delta(id, 0, 2, "overlap")])
        .await;
    assert_eq!(block(&pool, id).await.0, "a");
    assert_eq!(block(&pool, id).await.1, 1);
    assert_eq!(
        events(&pool, id)
            .await
            .iter()
            .filter(|e| e.0 == "block_revision_gap")
            .count(),
        2
    );
    Ok(())
}

async fn late_delta_after_final_is_ignored(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![
        start(id),
        final_fact(id, 2, "final"),
        delta(id, 2, 3, "late"),
        final_fact(id, 9, "final"),
        final_fact(id, 10, "conflict"),
    ])
    .await;
    assert_eq!(
        block(&pool, id).await,
        ("final".into(), 2, "final".into(), None)
    );
    assert_eq!(run.ingest.ignored_record_count(), 2);
    assert_eq!(
        events(&pool, id)
            .await
            .iter()
            .filter(|e| e.0 == "block_conflicting_final")
            .count(),
        1
    );
    Ok(())
}

async fn final_checksum_mismatch_final_wins_with_diagnostic(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![
        start(id),
        delta(id, 0, 1, "partial"),
        final_fact(id, 2, "corrected"),
    ])
    .await;
    assert_eq!(block(&pool, id).await.0, "corrected");
    assert_eq!(
        events(&pool, id)
            .await
            .iter()
            .filter(|e| e.0 == "block_checksum_mismatch")
            .count(),
        1
    );
    let other = Uuid::now_v7();
    let Body::BlockFinal(mut fact) = final_fact(other, 1, "body") else {
        unreachable!()
    };
    fact.checksum = hash("different");
    run.send(vec![start(other), Body::BlockFinal(fact)]).await;
    assert_eq!(block(&pool, other).await.2, "final");
    assert_eq!(
        events(&pool, other)
            .await
            .iter()
            .filter(|e| e.0 == "block_checksum_mismatch")
            .count(),
        1
    );
    Ok(())
}

async fn inline_final_without_deltas_raises_no_checksum_mismatch(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![start(id), final_fact(id, 1, "целиком в финале")])
        .await;
    assert_eq!(block(&pool, id).await.2, "final");
    let seen = events(&pool, id).await;
    assert_eq!(kinds(&seen), ["block_started", "block_final"]);
    Ok(())
}

// Супервизор открывает блок ревизией 1, поэтому ревизия не говорит, были ли дельты.
async fn inline_final_after_a_supervisor_start_raises_no_checksum_mismatch(
    pool: PgPool,
) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    let Body::BlockStarted(mut opened) = start(id) else {
        unreachable!()
    };
    opened.rev = 1;
    run.send(vec![
        Body::BlockStarted(opened),
        final_fact(id, 2, "bad\n\nExited with code 3"),
    ])
    .await;
    assert_eq!(block(&pool, id).await.2, "final");
    assert!(
        !events(&pool, id)
            .await
            .iter()
            .any(|e| e.0 == "block_checksum_mismatch")
    );
    Ok(())
}

async fn oversized_final_uses_checksum_only_and_hub_verifies(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    let piece = "я".repeat(8192);
    let content = piece.repeat(5);
    run.send(vec![start(id)]).await;
    for rev in 1..=5 {
        run.send(vec![delta(id, rev - 1, rev, &piece)]).await;
    }
    run.send(vec![Body::BlockFinal(BlockFinal {
        block_id: id.to_string(),
        rev: 6,
        text: String::new(),
        checksum: hash(&content),
        text_omitted: true,
        ..Default::default()
    })])
    .await;
    let row = block(&pool, id).await;
    assert!(row.0 == content);
    assert_eq!((row.1, row.2.as_str()), (6, "final"));
    assert!(
        !events(&pool, id)
            .await
            .iter()
            .any(|e| e.0 == "block_checksum_mismatch")
    );
    let other = Uuid::now_v7();
    run.send(vec![
        start(other),
        delta(other, 0, 1, "partial"),
        Body::BlockFinal(BlockFinal {
            block_id: other.to_string(),
            rev: 2,
            checksum: hash("missing"),
            text_omitted: true,
            text: String::new(),
            ..Default::default()
        }),
    ])
    .await;
    assert_eq!(block(&pool, other).await.0, "partial");
    assert!(
        events(&pool, other)
            .await
            .iter()
            .any(|e| e.0 == "block_checksum_mismatch")
    );
    Ok(())
}

const NUL_TEXT: &str = "a\0b \u{fffd} c\0";
const NUL_STORED: &str = "a\u{fffd}b \u{fffd} c\u{fffd}";

fn omitted_final(id: Uuid, rev: u64, checksum: String) -> Body {
    Body::BlockFinal(BlockFinal {
        block_id: id.to_string(),
        rev,
        checksum,
        text_omitted: true,
        ..Default::default()
    })
}
async fn stored_checksum(pool: &PgPool, id: Uuid) -> Option<String> {
    sqlx::query_scalar("select checksum from blocks where block_id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}
fn kinds(events: &[(String, i64, Value)]) -> Vec<&str> {
    events.iter().map(|event| event.0.as_str()).collect()
}

async fn nul_in_deltas_and_final_is_replaced_and_keeps_the_checksum_valid(
    pool: PgPool,
) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    let (head, tail) = NUL_TEXT.split_at(2);
    run.send(vec![
        start(id),
        delta(id, 0, 1, head),
        delta(id, 1, 2, tail),
        final_fact(id, 3, NUL_TEXT),
    ])
    .await;
    let row = block(&pool, id).await;
    assert_eq!((row.0.as_str(), row.2.as_str()), (NUL_STORED, "final"));
    assert_eq!(
        stored_checksum(&pool, id).await.as_deref(),
        Some(hash(NUL_STORED).as_str())
    );
    let events = events(&pool, id).await;
    assert_eq!(
        kinds(&events),
        ["block_started", "block_delta", "block_delta", "block_final"]
    );
    let sent: String = events[1..3]
        .iter()
        .map(|event| event.2["append"].as_str().unwrap())
        .collect();
    assert_eq!(sent, NUL_STORED);
    assert!(events[3].2.get("text").is_none());
    assert_eq!(events[3].2["text_omitted"], true);
    assert_eq!(events[3].2["checksum"], hash(NUL_STORED));
    Ok(())
}

async fn nul_in_a_final_without_deltas_is_replaced(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![start(id), final_fact(id, 1, NUL_TEXT)]).await;
    let row = block(&pool, id).await;
    assert_eq!((row.0.as_str(), row.2.as_str()), (NUL_STORED, "final"));
    assert_eq!(
        stored_checksum(&pool, id).await.as_deref(),
        Some(hash(NUL_STORED).as_str())
    );
    Ok(())
}

// Текст крупнее финала хаб знает только по дельтам, а воркер считал сумму по оригиналу.
async fn omitted_final_of_nul_deltas_is_verified_against_the_original_text(
    pool: PgPool,
) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![
        start(id),
        delta(id, 0, 1, NUL_TEXT),
        omitted_final(id, 2, hash(NUL_TEXT)),
    ])
    .await;
    let row = block(&pool, id).await;
    assert_eq!((row.0.as_str(), row.2.as_str()), (NUL_STORED, "final"));
    assert_eq!(
        stored_checksum(&pool, id).await.as_deref(),
        Some(hash(NUL_STORED).as_str())
    );
    let events = events(&pool, id).await;
    assert_eq!(
        kinds(&events),
        ["block_started", "block_delta", "block_final"]
    );
    assert_eq!(events[2].2["checksum"], hash(NUL_STORED));
    Ok(())
}

async fn wrong_checksum_over_nul_text_is_still_a_mismatch(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let inline = Uuid::now_v7();
    let Body::BlockFinal(mut fact) = final_fact(inline, 2, NUL_TEXT) else {
        unreachable!()
    };
    fact.checksum = hash("другой текст");
    run.send(vec![
        start(inline),
        delta(inline, 0, 1, NUL_TEXT),
        Body::BlockFinal(fact),
    ])
    .await;
    assert_eq!(block(&pool, inline).await.2, "final");
    assert!(kinds(&events(&pool, inline).await).contains(&"block_checksum_mismatch"));

    let omitted = Uuid::now_v7();
    run.send(vec![
        start(omitted),
        delta(omitted, 0, 1, NUL_TEXT),
        omitted_final(omitted, 2, hash("другой текст")),
    ])
    .await;
    let row = block(&pool, omitted).await;
    assert_eq!((row.0.as_str(), row.2.as_str()), (NUL_STORED, "incomplete"));
    assert!(kinds(&events(&pool, omitted).await).contains(&"block_checksum_mismatch"));
    Ok(())
}

async fn repeated_final_of_nul_text_is_recognised_as_the_same_final(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let inline = Uuid::now_v7();
    run.send(vec![
        start(inline),
        delta(inline, 0, 1, NUL_TEXT),
        final_fact(inline, 2, NUL_TEXT),
        final_fact(inline, 2, NUL_TEXT),
    ])
    .await;
    let omitted = Uuid::now_v7();
    run.send(vec![
        start(omitted),
        delta(omitted, 0, 1, NUL_TEXT),
        omitted_final(omitted, 2, hash(NUL_TEXT)),
        omitted_final(omitted, 2, hash(NUL_TEXT)),
    ])
    .await;
    for id in [inline, omitted] {
        assert!(!kinds(&events(&pool, id).await).contains(&"block_conflicting_final"));
    }
    run.send(vec![final_fact(inline, 2, "a\0другое")]).await;
    assert!(kinds(&events(&pool, inline).await).contains(&"block_conflicting_final"));
    Ok(())
}

async fn journal_closed_marks_streaming_blocks_incomplete_and_late_final_wins(
    pool: PgPool,
) -> TestResult {
    let mut run = Run::new(&pool).await;
    let a = Uuid::now_v7();
    let b = Uuid::now_v7();
    let c = Uuid::now_v7();
    run.send(vec![
        start(a),
        delta(a, 0, 1, "partial"),
        start(b),
        final_fact(b, 1, "done"),
        start(c),
        Body::BlockIncomplete(BlockIncomplete {
            block_id: c.to_string(),
            rev: 1,
            reason: "interrupted".into(),
        }),
    ])
    .await;
    run.send(vec![
        Body::ExecutionState(canterlot_proto::worker::v1::ExecutionState {
            execution_id: run.execution.execution_id.to_string(),
            generation: run.execution.generation as u64,
            state: "stopping".into(),
            ..Default::default()
        }),
        Body::ExecutionState(canterlot_proto::worker::v1::ExecutionState {
            execution_id: run.execution.execution_id.to_string(),
            generation: run.execution.generation as u64,
            state: "stopped".into(),
            outcome: "normal_exit".into(),
            ..Default::default()
        }),
    ])
    .await;
    run.send(vec![Body::JournalClosed(JournalClosed {
        execution_id: run.execution.execution_id.to_string(),
        generation: run.execution.generation as u64,
        reason: "normal_exit".into(),
    })])
    .await;
    assert_eq!(
        block(&pool, a).await,
        (
            "partial".into(),
            1,
            "incomplete".into(),
            Some("normal_exit".into())
        )
    );
    assert_eq!(block(&pool, b).await.2, "final");
    assert_eq!(block(&pool, c).await.3.as_deref(), Some("interrupted"));
    let (bytes, lines): (i64, i32) =
        sqlx::query_as("select content_bytes, line_count from blocks where block_id=$1")
            .bind(a)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        (bytes, lines),
        (7, 1),
        "an incomplete block stores its size"
    );
    let (bytes, lines): (i64, i32) =
        sqlx::query_as("select content_bytes, line_count from blocks where block_id=$1")
            .bind(c)
            .fetch_one(&pool)
            .await?;
    assert_eq!((bytes, lines), (0, 0));
    assert!(
        sqlx::query_scalar::<_, bool>("select closed from journal_cursors where journal_id = $1")
            .bind(run.journal)
            .fetch_one(&pool)
            .await?
    );
    run.send(vec![final_fact(a, 2, "complete"), final_fact(c, 2, "late")])
        .await;
    assert_eq!(
        block(&pool, a).await,
        ("complete".into(), 2, "final".into(), None)
    );
    assert_eq!(block(&pool, c).await.2, "final");
    assert_eq!(
        events(&pool, a)
            .await
            .iter()
            .filter(|e| e.0 == "block_incomplete")
            .count(),
        1
    );
    let state: String = sqlx::query_scalar("select state from executions where id = $1")
        .bind(run.execution.execution_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "stopped");
    Ok(())
}

async fn blocks_of_one_machine_never_affect_another(pool: PgPool) -> TestResult {
    let mut victim = Run::new(&pool).await;
    let mut attacker = Run::new(&pool).await;
    let id = Uuid::now_v7();
    victim.send(vec![start(id), delta(id, 0, 1, "owned")]).await;
    let before = block(&pool, id).await;
    let before_events = events(&pool, id).await.len();
    attacker
        .send(vec![
            start(id),
            delta(id, 1, 2, "foreign"),
            final_fact(id, 3, "foreign"),
            Body::BlockIncomplete(BlockIncomplete {
                block_id: id.to_string(),
                rev: 4,
                reason: "foreign".into(),
            }),
            Body::JournalClosed(JournalClosed {
                execution_id: attacker.execution.execution_id.to_string(),
                generation: attacker.execution.generation as u64,
                reason: "normal_exit".into(),
            }),
        ])
        .await;
    assert_eq!(block(&pool, id).await, before);
    assert_eq!(events(&pool, id).await.len(), before_events);
    assert_eq!(attacker.ingest.ignored_record_count(), 4);
    Ok(())
}

#[test]
fn checksum_is_sha256_of_utf8() {
    assert_eq!(
        canterlot_hub::blocks::checksum(""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        canterlot_hub::blocks::checksum("abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(canterlot_hub::blocks::checksum("ёж"), hash("ёж"));
}

async fn sj_record_bounds_are_checked_before_applying_any_record(pool: PgPool) -> TestResult {
    use canterlot_hub::ingest::IngestError;
    use canterlot_proto::limits::{
        BLOCK_FINAL_INLINE_MAX_BYTES, MAX_BLOCK_DELTA_BYTES, MAX_SJ_BATCH_RECORDS,
    };
    let run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    for bodies in [
        vec![
            start(id),
            delta(id, 0, 1, &"x".repeat(MAX_BLOCK_DELTA_BYTES + 1)),
        ],
        vec![
            start(id),
            final_fact(id, 1, &"x".repeat(BLOCK_FINAL_INLINE_MAX_BYTES + 1)),
        ],
        vec![
            Body::CommandStored(CommandStored {
                command_id: Uuid::now_v7().to_string(),
                dispatch_attempt: 0,
                machine_time_ms: 0
            });
            MAX_SJ_BATCH_RECORDS + 1
        ],
    ] {
        let batch = JournalRecords {
            journal_id: run.journal.to_string(),
            records: bodies
                .into_iter()
                .enumerate()
                .map(|(index, body)| JournalRecord {
                    seq: index as u64 + 2,
                    body: Some(RecordBody { body: Some(body) }),
                })
                .collect(),
        };
        assert!(matches!(
            run.ingest
                .apply_batch(
                    run.seed.machine_id,
                    &run.seed.credential_digest(),
                    JournalKind::Sj,
                    &batch
                )
                .await,
            Err(IngestError::BatchLimit)
        ));
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "select committed_seq from journal_cursors where journal_id = $1"
            )
            .bind(run.journal)
            .fetch_one(&pool)
            .await?,
            1
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("select count(*) from blocks")
                .fetch_one(&pool)
                .await?,
            0
        );
    }
    Ok(())
}

fn start_approved(id: Uuid) -> Body {
    Body::BlockStarted(BlockStarted {
        block_id: id.to_string(),
        rev: 0,
        kind: "tool_call".into(),
        tool_name: "Bash".into(),
        approved_by: "cli_policy".into(),
        ..Default::default()
    })
}

async fn cli_policy_mark_survives_ingest_to_block_json(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![start_approved(id)]).await;
    let mut conn = pool.acquire().await?;
    let stored: Option<String> =
        sqlx::query_scalar("select approved_by from blocks where block_id=$1")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
    assert_eq!(stored.as_deref(), Some("cli_policy"));
    let ev = events(&pool, id).await;
    assert_eq!(ev[0].0, "block_started");
    assert_eq!(ev[0].2["approved_by"], "cli_policy");
    let page = canterlot_hub::history::page(
        &mut conn,
        run.seed.owner_id,
        run.seed.conversation_id,
        canterlot_hub::history::HistoryCursor::Tail,
        10,
    )
    .await?
    .expect("history page");
    let view = page
        .items
        .iter()
        .find_map(|item| match item {
            canterlot_hub::history::TimelineItem::Block(view) if view.id == id => Some(view),
            _ => None,
        })
        .expect("tool call block in snapshot");
    assert_eq!(view.approved_by.as_deref(), Some("cli_policy"));
    Ok(())
}

async fn unknown_approved_by_mark_is_not_stored_or_broadcast(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![Body::BlockStarted(BlockStarted {
        block_id: id.to_string(),
        rev: 0,
        kind: "tool_call".into(),
        tool_name: "Bash".into(),
        approved_by: "x".repeat(100_000),
        ..Default::default()
    })])
    .await;
    let stored: Option<String> =
        sqlx::query_scalar("select approved_by from blocks where block_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored, None);
    let ev = events(&pool, id).await;
    assert_eq!(ev[0].0, "block_started");
    assert!(ev[0].2["approved_by"].is_null(), "{}", ev[0].2);
    // Ограничение схемы: только известная отметка.
    let rejected = sqlx::query("update blocks set approved_by='owner' where block_id=$1")
        .bind(id)
        .execute(&pool)
        .await;
    assert!(
        rejected.is_err(),
        "blocks.approved_by accepts arbitrary text"
    );
    Ok(())
}

// Происхождение основного текста приходит только положительным признаком: событие,
// строка блока и история согласованы, повтор и невозможные сочетания доверие не повышают.
async fn confirmed_main_text_is_true_in_event_and_history(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![
        start_main_text(id, true),
        delta(id, 0, 1, "answer"),
        final_fact(id, 2, "answer"),
    ])
    .await;
    assert!(stored_provenance(&pool, id).await);
    let ev = events(&pool, id).await;
    assert_eq!(ev[0].2["main_assistant_text"], true, "{}", ev[0].2);
    assert_eq!(history_provenance(&pool, &run, &[id]).await, [true]);
    Ok(())
}

async fn unprovenanced_text_stays_false_and_a_repeat_cannot_raise_it(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![start_main_text(id, false), final_fact(id, 1, "old")])
        .await;
    assert!(!stored_provenance(&pool, id).await);
    let ev = events(&pool, id).await;
    assert_eq!(ev[0].2["main_assistant_text"], false, "{}", ev[0].2);
    // Повтор того же блока с подтверждением — дубль: начало уже записано.
    run.send(vec![start_main_text(id, true)]).await;
    assert!(!stored_provenance(&pool, id).await);
    let ev = events(&pool, id).await;
    assert_eq!(
        ev.iter().filter(|event| event.0 == "block_started").count(),
        1
    );
    assert_eq!(history_provenance(&pool, &run, &[id]).await, [false]);
    Ok(())
}

async fn impossible_provenance_combinations_stay_false(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let root = Uuid::now_v7();
    let reasoning = Uuid::now_v7();
    let child = Uuid::now_v7();
    let foreign = Uuid::now_v7();
    let empty_agent = Uuid::now_v7();
    run.send(vec![
        start(root),
        Body::BlockStarted(BlockStarted {
            block_id: reasoning.to_string(),
            rev: 0,
            kind: "reasoning".into(),
            agent: "main".into(),
            main_assistant_text: true,
            ..Default::default()
        }),
        Body::BlockStarted(BlockStarted {
            block_id: child.to_string(),
            rev: 0,
            kind: "text".into(),
            parent_block_id: root.to_string(),
            agent: "main".into(),
            main_assistant_text: true,
            ..Default::default()
        }),
        Body::BlockStarted(BlockStarted {
            block_id: foreign.to_string(),
            rev: 0,
            kind: "text".into(),
            agent: "Explore".into(),
            main_assistant_text: true,
            ..Default::default()
        }),
        // Пустое имя агента — основной агент старых адаптеров.
        Body::BlockStarted(BlockStarted {
            block_id: empty_agent.to_string(),
            rev: 0,
            kind: "text".into(),
            agent: String::new(),
            main_assistant_text: true,
            ..Default::default()
        }),
    ])
    .await;
    let ids = [root, reasoning, child, foreign, empty_agent];
    assert_eq!(
        history_provenance(&pool, &run, &ids).await,
        [false, false, false, false, true]
    );
    for id in [reasoning, child, foreign] {
        assert!(!stored_provenance(&pool, id).await);
        let ev = events(&pool, id).await;
        assert_eq!(ev[0].2["main_assistant_text"], false, "{}", ev[0].2);
    }
    assert!(stored_provenance(&pool, empty_agent).await);
    Ok(())
}

// После падения новое исполнение читает хвост истории и шлёт те же идентификаторы. Хаб их не
// задваивает, а результат инструмента садится под вызов прежнего исполнения: разговор один.
async fn resumed_execution_repeats_nothing_and_closes_the_old_call(pool: PgPool) -> TestResult {
    let mut first = Run::new(&pool).await;
    let text = Uuid::now_v7();
    let call = Uuid::now_v7();
    first
        .send(vec![
            start(text),
            final_fact(text, 2, "готово"),
            Body::BlockStarted(BlockStarted {
                block_id: call.to_string(),
                rev: 1,
                kind: "tool_call".into(),
                ..Default::default()
            }),
        ])
        .await;
    for (state, outcome) in [
        (ExecutionState::OwnerLost, None),
        (ExecutionState::Failed, Some("supervisor_died")),
    ] {
        executions::set_state(
            &pool,
            first.execution.execution_id,
            state,
            outcome,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }
    let before = events(&pool, text).await.len();
    let execution = executions::start(
        &pool,
        first.seed.owner_id,
        first.seed.conversation_id,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(&pool, execution.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    let mut second = Run {
        seed: first.seed,
        execution,
        journal: Uuid::now_v7(),
        ingest: Ingest::new(pool.clone()),
        seq: 0,
    };
    let result = Uuid::now_v7();
    second
        .send(vec![
            Body::JournalOpened(JournalOpened {
                execution_id: second.execution.execution_id.to_string(),
                generation: second.execution.generation as u64,
                supervisor_protocol_version: 1,
            }),
            start(text),
            final_fact(text, 2, "готово"),
            Body::BlockStarted(BlockStarted {
                block_id: result.to_string(),
                rev: 1,
                kind: "tool_result".into(),
                parent_block_id: call.to_string(),
                ..Default::default()
            }),
            final_fact(result, 2, "прерван"),
        ])
        .await;
    assert_eq!(block(&pool, text).await.0, "готово");
    assert_eq!(
        events(&pool, text).await.len(),
        before,
        "nothing is repeated"
    );
    let parent: Option<Uuid> =
        sqlx::query_scalar("select parent_block_id from blocks where block_id=$1")
            .bind(result)
            .fetch_optional(&pool)
            .await?
            .flatten();
    assert_eq!(parent, Some(call), "the result is not lost");
    assert_eq!(block(&pool, result).await.0, "прерван");
    Ok(())
}

async fn chunks(pool: &PgPool, id: Uuid) -> i64 {
    sqlx::query_scalar("select count(*) from block_chunks where block_id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

// Дельты нужны, только пока блок пишется: потом текст лежит в blocks.content.
async fn sealed_blocks_keep_no_chunks(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let [done, omitted, broken, open] = [(); 4].map(|_| Uuid::now_v7());
    run.send(vec![
        start(done),
        delta(done, 0, 1, "раз"),
        delta(done, 1, 2, " два"),
        final_fact(done, 3, "раз два"),
        start(omitted),
        delta(omitted, 0, 1, "длинный"),
        omitted_final(omitted, 2, hash("длинный")),
        start(broken),
        delta(broken, 0, 1, "обрыв"),
        Body::BlockIncomplete(BlockIncomplete {
            block_id: broken.to_string(),
            rev: 2,
            reason: "interrupted".into(),
        }),
        start(open),
        delta(open, 0, 1, "пишется"),
    ])
    .await;
    for id in [done, omitted, broken] {
        assert_eq!(chunks(&pool, id).await, 0);
    }
    assert_eq!(block(&pool, done).await.0, "раз два");
    assert_eq!(block(&pool, omitted).await.0, "длинный");
    assert_eq!(block(&pool, broken).await.0, "обрыв");
    assert_eq!(chunks(&pool, open).await, 1);
    assert_eq!(block(&pool, open).await.0, "пишется");
    Ok(())
}

// Сумму оригинала с NUL хаб помнит и без дельт: поздний финал после обрыва проверяется по ней.
async fn omitted_nul_final_after_incomplete_is_verified_without_chunks(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![
        start(id),
        delta(id, 0, 1, NUL_TEXT),
        Body::BlockIncomplete(BlockIncomplete {
            block_id: id.to_string(),
            rev: 1,
            reason: "interrupted".into(),
        }),
    ])
    .await;
    assert_eq!(chunks(&pool, id).await, 0);
    run.send(vec![omitted_final(id, 2, hash(NUL_TEXT))]).await;
    let row = block(&pool, id).await;
    assert_eq!((row.0.as_str(), row.2.as_str()), (NUL_STORED, "final"));
    assert!(!kinds(&events(&pool, id).await).contains(&"block_checksum_mismatch"));
    Ok(())
}

// Дельты блоков, закрытых до исправления, убираются пачками; пишущийся блок не трогается.
async fn purge_sealed_chunks_removes_leftovers_in_batches(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let [plain, nul, open] = [(); 3].map(|_| Uuid::now_v7());
    run.send(vec![
        start(plain),
        delta(plain, 0, 1, "текст"),
        final_fact(plain, 2, "текст"),
        start(nul),
        delta(nul, 0, 1, NUL_TEXT),
        omitted_final(nul, 2, hash(NUL_TEXT)),
        start(open),
        delta(open, 0, 1, "пишется"),
    ])
    .await;
    // Состояние до исправления: дельты остались, суммы оригинала нет.
    sqlx::query("update blocks set raw_checksum = null")
        .execute(&pool)
        .await?;
    sqlx::query("insert into block_chunks (block_id, seq, text) values ($1, 1, 'текст')")
        .bind(plain)
        .execute(&pool)
        .await?;
    sqlx::query("insert into block_chunks (block_id, seq, text, raw) values ($1, 1, $2, $3)")
        .bind(nul)
        .bind(NUL_STORED)
        .bind(NUL_TEXT.as_bytes())
        .execute(&pool)
        .await?;
    let purged = canterlot_hub::blocks::purge_sealed_chunks(&pool, 1).await?;
    assert_eq!(purged, 2);
    assert_eq!(
        (chunks(&pool, plain).await, chunks(&pool, nul).await),
        (0, 0)
    );
    assert_eq!(chunks(&pool, open).await, 1);
    assert_eq!(
        canterlot_hub::blocks::purge_sealed_chunks(&pool, 1).await?,
        0
    );
    run.send(vec![omitted_final(nul, 2, hash(NUL_TEXT))]).await;
    assert!(!kinds(&events(&pool, nul).await).contains(&"block_conflicting_final"));
    Ok(())
}

/// Блок в 1 МБ закрывается: индекс поиска берёт только первые 32768 символов, и
/// `to_tsvector` не упирается в свой предел 1 МБ внутри транзакции закрытия.
async fn megabyte_text_block_finalizes_and_is_indexed(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    let piece = "слово word ".repeat(1000);
    let mut bodies = vec![start(id)];
    let mut text = String::new();
    let mut rev = 0;
    while text.len() < 1024 * 1024 {
        bodies.push(delta(id, rev, rev + 1, &piece));
        text.push_str(&piece);
        rev += 1;
    }
    bodies.push(Body::BlockFinal(BlockFinal {
        block_id: id.to_string(),
        rev: rev + 1,
        text: String::new(),
        checksum: hash(&text),
        text_omitted: true,
        ..Default::default()
    }));
    // Пачка журнала ограничена по размеру: дельты идут несколькими пачками.
    while !bodies.is_empty() {
        let rest = bodies.split_off(bodies.len().min(8));
        run.send(bodies).await;
        bodies = rest;
    }
    let (stored, _, state, _) = block(&pool, id).await;
    assert_eq!(state, "final");
    assert_eq!(stored.len(), text.len());
    let (chunks, finished): (i64, bool) = sqlx::query_as(
        "select (select count(*) from block_chunks where block_id = $1),
                finished_at is not null from blocks where block_id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!((chunks, finished), (0, true));
    let found: bool = sqlx::query_scalar(
        "select canterlot_block_doc(content) @@ websearch_to_tsquery('russian', 'слова')
         from blocks where block_id = $1 and kind = 'text' and state <> 'streaming'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert!(found);
    Ok(())
}

/// Размышление без видимого текста закрывается пустым итогом: блок становится `final`,
/// а не висит `streaming` до конца хода.
async fn an_empty_reasoning_final_closes_the_block(pool: PgPool) -> TestResult {
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![
        Body::BlockStarted(BlockStarted {
            block_id: id.to_string(),
            rev: 0,
            kind: "reasoning".into(),
            ..Default::default()
        }),
        final_fact(id, 1, ""),
    ])
    .await;
    let (text, rev, state, reason) = block(&pool, id).await;
    assert_eq!(
        (text.as_str(), rev, state.as_str(), reason),
        ("", 1, "final", None)
    );
    assert!(kinds(&events(&pool, id).await).contains(&"block_final"));
    Ok(())
}

/// Блоки ответа: жизненный цикл текста, дубли и устаревшие дельты, поздняя дельта,
/// расхождение контрольной суммы, большой финал, NUL в дельтах.
/// Перед каждым случаем база возвращается к снимку пустой базы.
#[tokio::test]
async fn block_text_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        block_lifecycle_materializes_text,
        final_without_deltas_keeps_the_text,
        covered_final_does_not_repeat_a_ten_kilobyte_text,
        omitted_final_text_is_hydrated_for_an_old_client,
        worker_omitted_final_keeps_the_old_wire_form,
        legacy_hydration_requires_a_resync_when_the_body_is_gone,
        revision_gap_keeps_the_inline_final_text,
        duplicate_and_stale_deltas_do_not_change_text,
        late_delta_after_final_is_ignored,
        final_checksum_mismatch_final_wins_with_diagnostic,
        inline_final_without_deltas_raises_no_checksum_mismatch,
        inline_final_after_a_supervisor_start_raises_no_checksum_mismatch,
        oversized_final_uses_checksum_only_and_hub_verifies,
        nul_in_deltas_and_final_is_replaced_and_keeps_the_checksum_valid,
        confirmed_main_text_is_true_in_event_and_history,
        confirmed_inline_revision_is_stored_only_with_all_bindings,
        unprovenanced_text_stays_false_and_a_repeat_cannot_raise_it,
        impossible_provenance_combinations_stay_false,
    );
}

/// NUL в финале без дельт и пропущенный финал, закрытый журнал, чужая машина,
/// границы записи SJ, метка политики CLI.
/// Перед каждым случаем база возвращается к снимку пустой базы.
#[tokio::test]
async fn block_nul_and_bounds_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        nul_in_a_final_without_deltas_is_replaced,
        omitted_final_of_nul_deltas_is_verified_against_the_original_text,
        wrong_checksum_over_nul_text_is_still_a_mismatch,
        repeated_final_of_nul_text_is_recognised_as_the_same_final,
        journal_closed_marks_streaming_blocks_incomplete_and_late_final_wins,
        blocks_of_one_machine_never_affect_another,
        sj_record_bounds_are_checked_before_applying_any_record,
        cli_policy_mark_survives_ingest_to_block_json,
    );
}

/// Неизвестная метка одобрения, продолжение исполнения, запечатанные блоки и их
/// куски, мегабайтный блок, пустой финал рассуждения.
/// Перед каждым случаем база возвращается к снимку пустой базы.
#[tokio::test]
async fn block_resume_and_purge_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        unknown_approved_by_mark_is_not_stored_or_broadcast,
        resumed_execution_repeats_nothing_and_closes_the_old_call,
        sealed_blocks_keep_no_chunks,
        omitted_nul_final_after_incomplete_is_verified_without_chunks,
        purge_sealed_chunks_removes_leftovers_in_batches,
        megabyte_text_block_finalizes_and_is_indexed,
        an_empty_reasoning_final_closes_the_block,
    );
}
