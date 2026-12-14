//! Настоящий успешный ход владельца для проверок подсказки: запуск, отправка из
//! композера, выдача, типизированные факты SJ, закрытый блок и конец хода.

use canterlot_hub::{
    delivery::dispatch::{DispatchOutcome, GateInputs, dispatch_next},
    executions,
    ingest::{Ingest, IngestOutcome, JournalKind},
    model::ExecutionState,
    suggestion_consent::{self, Harness, PutConsent, SUPPORTED_NOTICE_VERSION},
    testkit::TestClient,
};
use canterlot_proto::worker::v1::{
    BlockFinal, BlockStarted, CommandStored, InputAccepted, InputTransmissionStarted,
    JournalOpened, JournalRecord, JournalRecords, RecordBody, RunEnd, RunFinished,
    record_body::Body,
};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

pub struct CompletedTurn {
    pub conversation_id: Uuid,
    pub execution_id: Uuid,
    pub generation: i64,
    pub input_id: Uuid,
    pub command_id: Uuid,
    pub block_id: Uuid,
    pub consent_revision: i64,
}

fn checksum(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Включить согласие, сохранив уже действующую ревизию.
pub async fn enable_consent(pool: &PgPool, owner_id: Uuid, harness: Harness) -> i64 {
    let current = canterlot_hub::db::in_tx(pool, move |conn| {
        Box::pin(suggestion_consent::read(conn, owner_id, harness))
    })
    .await
    .expect("read consent");
    if current.enabled && current.notice_version == Some(SUPPORTED_NOTICE_VERSION) {
        return current.revision;
    }
    let consent = canterlot_hub::db::in_tx(pool, move |conn| {
        Box::pin(suggestion_consent::put_in_tx(
            conn,
            owner_id,
            harness,
            PutConsent {
                enabled: true,
                expected_revision: current.revision,
                notice_version: Some(SUPPORTED_NOTICE_VERSION),
            },
        ))
    })
    .await
    .expect("enable consent");
    consent.revision
}

fn batch(journal: Uuid, bodies: Vec<Body>) -> JournalRecords {
    JournalRecords {
        journal_id: journal.to_string(),
        records: bodies
            .into_iter()
            .enumerate()
            .map(|(index, body)| JournalRecord {
                seq: index as u64 + 1,
                body: Some(RecordBody { body: Some(body) }),
            })
            .collect(),
    }
}

/// Один ход: обычный ввод из композера, выдача, закрытый главный текст с меткой и
/// успешный конец хода. Никакой текст блока не вставляется в базу напрямую.
#[allow(clippy::too_many_arguments)]
pub async fn complete_owner_turn(
    pool: &PgPool,
    client: &TestClient,
    owner_id: Uuid,
    machine_id: Uuid,
    conversation_id: Uuid,
    harness: &str,
    prompt: &str,
    reply: &str,
) -> CompletedTurn {
    complete_owner_turn_ordered(
        pool,
        client,
        owner_id,
        machine_id,
        conversation_id,
        harness,
        prompt,
        reply,
        false,
    )
    .await
}

/// Тот же ход, но блок закрывается уже после конца хода: начало до, финал после.
#[allow(clippy::too_many_arguments)]
pub async fn complete_owner_turn_final_after_finish(
    pool: &PgPool,
    client: &TestClient,
    owner_id: Uuid,
    machine_id: Uuid,
    conversation_id: Uuid,
    harness: &str,
    prompt: &str,
    reply: &str,
) -> CompletedTurn {
    complete_owner_turn_ordered(
        pool,
        client,
        owner_id,
        machine_id,
        conversation_id,
        harness,
        prompt,
        reply,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn complete_owner_turn_ordered(
    pool: &PgPool,
    client: &TestClient,
    owner_id: Uuid,
    machine_id: Uuid,
    conversation_id: Uuid,
    harness: &str,
    prompt: &str,
    reply: &str,
    final_after_finish: bool,
) -> CompletedTurn {
    sqlx::query(
        "insert into machine_credentials(machine_id, token_sha256) values($1, $2)
         on conflict do nothing",
    )
    .bind(machine_id)
    .bind(testkit_digest(machine_id))
    .execute(pool)
    .await
    .expect("machine credential");
    sqlx::query("update conversations set harness=$2 where id=$1")
        .bind(conversation_id)
        .bind(harness)
        .execute(pool)
        .await
        .expect("set conversation harness");
    let consent_revision = enable_consent(pool, owner_id, harness.parse().expect("harness")).await;
    let started = executions::start(pool, owner_id, conversation_id, Uuid::now_v7())
        .await
        .expect("start execution");
    sqlx::query(
        "update commands set dispatch_attempt=1
          where execution_id=$1 and kind='start_execution'",
    )
    .bind(started.execution_id)
    .execute(pool)
    .await
    .expect("mark start command dispatched");
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, started.execution_id, state, None, Uuid::now_v7())
            .await
            .expect("execution state");
    }
    let response = client
        .send(
            axum::http::Method::POST,
            &format!("/api/v1/conversations/{conversation_id}/inputs"),
            Some(&Uuid::now_v7().to_string()),
            Some(serde_json::json!({
                "content": [{"type": "text", "text": prompt}],
                "device_id": "phone",
            })),
        )
        .await;
    assert!(
        response.status.is_success(),
        "submit input: {} {}",
        response.status,
        String::from_utf8_lossy(&response.body)
    );
    let submitted: serde_json::Value = response.json();
    let input_id: Uuid = serde_json::from_value(submitted["input_id"].clone()).expect("input id");
    let command_id: Uuid =
        serde_json::from_value(submitted["command_id"].clone()).expect("command id");

    let dispatched = dispatch_next(
        pool,
        conversation_id,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into()],
        },
        Uuid::now_v7(),
    )
    .await
    .expect("dispatch input");
    assert!(
        matches!(dispatched, DispatchOutcome::Dispatched { .. }),
        "input must be dispatched"
    );

    let journal = Uuid::now_v7();
    let now_ms = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0);
    let block_id = Uuid::now_v7();
    let attempt = 1u32;
    let opened = Body::JournalOpened(JournalOpened {
        execution_id: started.execution_id.to_string(),
        generation: started.generation as u64,
        supervisor_protocol_version: 1,
    });
    let stored = Body::CommandStored(CommandStored {
        command_id: command_id.to_string(),
        dispatch_attempt: attempt,
        machine_time_ms: now_ms,
    });
    let transmitting = Body::TransmissionStarted(InputTransmissionStarted {
        command_id: command_id.to_string(),
        dispatch_attempt: attempt,
        machine_time_ms: now_ms,
    });
    let accepted = Body::InputAccepted(InputAccepted {
        command_id: command_id.to_string(),
        dispatch_attempt: attempt,
        machine_time_ms: now_ms,
        fork_cut: None,
    });
    let started_block = Body::BlockStarted(BlockStarted {
        block_id: block_id.to_string(),
        rev: 0,
        kind: "text".into(),
        input_command_id: command_id.to_string(),
        agent: "main".into(),
        model: "demo".into(),
        main_assistant_text: true,
        inline_suggestion_revision: consent_revision as u64,
        ..Default::default()
    });
    let final_block = Body::BlockFinal(BlockFinal {
        block_id: block_id.to_string(),
        rev: 1,
        text: reply.into(),
        checksum: checksum(reply),
        text_omitted: false,
        ..Default::default()
    });
    let finished = Body::RunFinished(RunFinished {
        execution_id: started.execution_id.to_string(),
        input_command_id: command_id.to_string(),
        duration_ms: 1000,
        machine_time_ms: now_ms,
        end: RunEnd::Completed as i32,
        ..Default::default()
    });
    let last_seq = 7;
    let bodies = if final_after_finish {
        vec![
            opened,
            stored,
            transmitting,
            accepted,
            started_block,
            finished,
            final_block,
        ]
    } else {
        vec![
            opened,
            stored,
            transmitting,
            accepted,
            started_block,
            final_block,
            finished,
        ]
    };
    let outcome = Ingest::new(pool.clone())
        .apply_batch(
            machine_id,
            &testkit_digest(machine_id),
            JournalKind::Sj,
            &batch(journal, bodies),
        )
        .await
        .expect("apply journal batch");
    assert_eq!(
        outcome,
        IngestOutcome::Committed {
            up_to_seq: last_seq
        }
    );

    CompletedTurn {
        conversation_id,
        execution_id: started.execution_id,
        generation: started.generation,
        input_id,
        command_id,
        block_id,
        consent_revision,
    }
}

fn testkit_digest(machine_id: Uuid) -> Vec<u8> {
    Sha256::digest(machine_id.as_bytes()).to_vec()
}
