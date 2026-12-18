//! Именованный ввод владельца проходит через настоящий журнал сопровождения:
//! ответ начинается, течёт дельтами и закрывается, инструменты связаны с ходом,
//! а чужие исполнение и разговор не принимаются. Проверяется и то, что именованный
//! ввод не получает происхождение inline-подсказки без отдельного доказательства.

use canterlot_hub::delivery::{
    dispatch::{DispatchOutcome, GateInputs, dispatch_next_with_named_context},
    receipts::{InputReceipt, apply_input_receipt},
};
use canterlot_proto::worker::v1::{
    BlockDelta, BlockFinal, BlockStarted, JournalOpened, record_body::Body,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::go_named_fixture::{Fixture, MODEL_PAID};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn hash(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn start_text(
    id: Uuid,
    input_command: Uuid,
    kind: &str,
    parent: Option<Uuid>,
    revision: u64,
) -> Body {
    Body::BlockStarted(BlockStarted {
        block_id: id.to_string(),
        rev: 0,
        kind: kind.into(),
        input_command_id: input_command.to_string(),
        parent_block_id: parent.map(|id| id.to_string()).unwrap_or_default(),
        agent: "main".into(),
        model: MODEL_PAID.into(),
        tool_name: if matches!(kind, "tool_call" | "tool_result") {
            "read".into()
        } else {
            String::new()
        },
        summary: if kind == "tool_result" {
            "file".into()
        } else {
            String::new()
        },
        main_assistant_text: true,
        inline_suggestion_revision: revision,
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

async fn dispatch_and_accept(
    f: &Fixture,
    conversation: Uuid,
    execution: Uuid,
    key: &str,
    text: &str,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let (_, command) = f.submit_owner_input(conversation, key, text).await?;
    let gate = GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec![
            "pilot_v1".into(),
            "instructions_v1".into(),
            "go_execution_v1".into(),
            "send_now_v1".into(),
        ],
    };
    let dispatched = dispatch_next_with_named_context(
        &f.pool,
        conversation,
        gate,
        Some(f.named_context()),
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        matches!(
            dispatched,
            DispatchOutcome::Dispatched {
                command_id,
                execution_id,
                ..
            } if command_id == command && execution_id == execution
        ),
        "{dispatched:?}"
    );
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::Accepted,
    ] {
        apply_input_receipt(&f.pool, command, 1, receipt, Uuid::now_v7()).await?;
    }
    Ok(command)
}

async fn named_turn(
    f: &Fixture,
    prefix: &str,
) -> Result<(Uuid, Uuid, i64, Uuid), Box<dyn std::error::Error + Send + Sync>> {
    let (conversation, execution) = f.create_named_chat(&format!("{prefix}-create")).await?;
    f.confirm_start(execution).await?;
    let generation: i64 = sqlx::query_scalar("select generation from executions where id=$1")
        .bind(execution)
        .fetch_one(&f.pool)
        .await?;
    let command =
        dispatch_and_accept(f, conversation, execution, &format!("{prefix}-input"), "вопрос")
            .await?;
    Ok((conversation, execution, generation, command))
}

async fn events_for(pool: &PgPool, block: Uuid) -> Vec<(String, i64, Value)> {
    sqlx::query_as(
        "select kind, scope_seq, payload from events
          where payload->>'block_id' = $1 order by scope_seq",
    )
    .bind(block.to_string())
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn named_journal_response_persists_and_rejects_foreign_blocks() -> TestResult {
    let f = Fixture::new().await?;
    let (conversation, execution) = f.create_named_chat("blocks-a-create").await?;
    let generation: i64 = sqlx::query_scalar("select generation from executions where id=$1")
        .bind(execution)
        .fetch_one(&f.pool)
        .await?;
    let journal = Uuid::now_v7();
    let mut seq = f
        .ingest_sj(
            journal,
            0,
            vec![
                Body::JournalOpened(JournalOpened {
                    execution_id: execution.to_string(),
                    generation: generation as u64,
                    supervisor_protocol_version: 1,
                }),
                Body::ExecutionState(crate::support::go_named_fixture::execution_state(
                    execution,
                    generation,
                    "starting",
                    "",
                )),
                Body::ExecutionState(crate::support::go_named_fixture::execution_state(
                    execution,
                    generation,
                    "running",
                    "",
                )),
            ],
        )
        .await?;
    let command =
        dispatch_and_accept(&f, conversation, execution, "blocks-a-input", "вопрос").await?;
    let text_id = Uuid::now_v7();
    let tool_call_id = Uuid::now_v7();
    let tool_result_id = Uuid::now_v7();
    seq = f
        .ingest_sj(
            journal,
            seq,
            vec![
                start_text(text_id, command, "text", None, 4),
                delta(text_id, 0, 1, "Ответ "),
                delta(text_id, 1, 2, "готов."),
                final_fact(text_id, 3, "Ответ готов."),
                start_text(tool_call_id, command, "tool_call", None, 0),
                final_fact(tool_call_id, 1, ""),
                start_text(
                    tool_result_id,
                    command,
                    "tool_result",
                    Some(tool_call_id),
                    0,
                ),
                delta(tool_result_id, 0, 1, "вывод инструмента"),
                final_fact(tool_result_id, 2, "вывод инструмента"),
            ],
        )
        .await?;

    let mut conn = f.pool.acquire().await?;
    let text = canterlot_hub::blocks::read_text(&mut conn, text_id).await?;
    assert_eq!(text, "Ответ готов.");
    let row: (
        i64,
        String,
        String,
        Option<Uuid>,
        bool,
        Option<i64>,
        Option<String>,
        String,
        Option<String>,
    ) = sqlx::query_as(
        "select rev, state, agent, input_command_id, main_assistant_text,
                inline_suggestion_revision, checksum, model, tool_name
           from blocks where block_id=$1",
    )
    .bind(text_id)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(row.0, 3);
    assert_eq!(row.1, "final");
    assert_eq!(row.2, "main");
    assert_eq!(row.3, Some(command));
    assert!(row.4, "main assistant text provenance");
    assert_eq!(
        row.5, None,
        "named go_input must not prove inline suggestion provenance"
    );
    assert_eq!(row.6.as_deref(), Some(hash("Ответ готов.").as_str()));
    assert_eq!(row.7, MODEL_PAID);
    assert_eq!(row.8, None);

    let events = events_for(&f.pool, text_id).await;
    assert_eq!(
        events.iter().map(|event| event.0.as_str()).collect::<Vec<_>>(),
        [
            "block_started",
            "block_delta",
            "block_delta",
            "block_final"
        ]
    );
    assert!(events.windows(2).all(|pair| pair[1].1 == pair[0].1 + 1));
    assert_eq!(
        events[0].2["input_command_id"],
        json!(command.to_string())
    );
    assert_eq!(events[0].2["parent_block_id"], Value::Null);
    assert_eq!(events[0].2["main_assistant_text"], json!(true));
    assert_eq!(events[0].2["agent"], json!("main"));
    assert_eq!(events[1].2["append"], json!("Ответ "));
    assert_eq!(events[3].2["checksum"], json!(hash("Ответ готов.")));

    // Инструменты принадлежат тому же именованному ходу; результат связан с вызовом,
    // но происхождение основного текста к ним не применяется.
    let tool: (String, Option<Uuid>, bool, Option<Uuid>) = sqlx::query_as(
        "select state, parent_block_id, main_assistant_text, input_command_id
           from blocks where block_id=$1",
    )
    .bind(tool_call_id)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(tool.0, "final");
    assert_eq!(tool.1, None);
    assert!(!tool.2);
    assert_eq!(tool.3, Some(command));
    let result: (
        String,
        Option<Uuid>,
        bool,
        Option<Uuid>,
        String,
    ) = sqlx::query_as(
        "select state, parent_block_id, main_assistant_text, input_command_id, tool_name
           from blocks where block_id=$1",
    )
    .bind(tool_result_id)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(result.0, "final");
    assert_eq!(result.1, Some(tool_call_id));
    assert!(!result.2);
    assert_eq!(result.3, Some(command));
    assert_eq!(result.4, "read");
    let result_events = events_for(&f.pool, tool_result_id).await;
    assert_eq!(result_events[0].0, "block_started");
    assert_eq!(
        result_events[0].2["parent_block_id"],
        json!(tool_call_id.to_string())
    );

    // Чужой именованный ход другого разговора: ни блок, ни родительская ссылка
    // через границу исполнения/разговора не принимаются.
    let (other_conversation, other_execution, other_generation, other_command) =
        named_turn(&f, "blocks-b").await?;
    let foreign_block = Uuid::now_v7();
    f.ingest_sj(
        journal,
        seq,
        vec![
            start_text(foreign_block, other_command, "text", None, 0),
            final_fact(foreign_block, 1, "чужой"),
        ],
    )
    .await?;
    let foreign_events = events_for(&f.pool, foreign_block).await;
    assert!(
        foreign_events.is_empty(),
        "cross-execution input command must not create a block: {foreign_events:?}"
    );

    let other_journal = Uuid::now_v7();
    let cross_parent = Uuid::now_v7();
    f.ingest_sj(
        other_journal,
        0,
        vec![
            Body::JournalOpened(JournalOpened {
                execution_id: other_execution.to_string(),
                generation: other_generation as u64,
                supervisor_protocol_version: 1,
            }),
            start_text(cross_parent, other_command, "text", Some(text_id), 0),
        ],
    )
    .await?;
    let cross_parent_events = events_for(&f.pool, cross_parent).await;
    assert!(
        cross_parent_events.is_empty(),
        "a block of another conversation cannot be a parent: {cross_parent_events:?}"
    );
    let stray: i64 = sqlx::query_scalar(
        "select count(*) from blocks where block_id = any($1)",
    )
    .bind(vec![foreign_block, cross_parent])
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(stray, 0);
    // Второй разговор не пострадал от чужих записей.
    let untouched: i64 = sqlx::query_scalar(
        "select count(*) from blocks where conversation_id=$1",
    )
    .bind(other_conversation)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(untouched, 0);
    Ok(())
}
