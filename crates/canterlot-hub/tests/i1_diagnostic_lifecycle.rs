//! Устойчивость диагностической истории на границах области, срока и соединения.

#[path = "i1_diagnostic_lifecycle/history.rs"]
mod history;
#[path = "i1_diagnostic_lifecycle/hub_process.rs"]
mod hub_process;
#[path = "i1_diagnostic_lifecycle/projection.rs"]
mod projection;
#[path = "i1_diagnostic_lifecycle/reader.rs"]
mod reader;
#[path = "it/support/task3.rs"]
mod wire;

use canterlot_hub::testkit::Seed;
use sqlx::PgPool;
use uuid::Uuid;

async fn disconnect(peer: wire::Client) {
    let wire::Client { tx, mut stream, .. } = peer;
    drop(tx);
    tokio::time::timeout(wire::WAIT, async {
        while stream.message().await.unwrap().is_some() {}
    })
    .await
    .expect("test peer did not detach from Control");
}

async fn installation(pool: &PgPool, seed: &Seed) -> Uuid {
    let restore = Uuid::now_v7();
    sqlx::query(
        "insert into installation(installation_id,restore_generation,owner_id) values($1,$2,$3)",
    )
    .bind(Uuid::now_v7())
    .bind(restore)
    .bind(seed.owner_id)
    .execute(pool)
    .await
    .unwrap();
    restore
}

#[tokio::test]
async fn known_sj_vocabulary_does_not_make_arbitrary_field_names_safe() {
    let pool = canterlot_hub::testkit::db().await;
    use canterlot_hub::{
        executions,
        ingest::{Ingest, IngestOutcome, JournalKind},
        testkit,
    };
    use canterlot_proto::worker::v1::{
        AdapterDiagnostic, JournalRecord, JournalRecords, RecordBody, record_body::Body,
    };
    use serde_json::Value;
    let seed = testkit::seed(&pool).await;
    let execution_id =
        executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
            .await
            .unwrap()
            .execution_id;
    let journal_id = Uuid::now_v7().to_string();
    let ingest = Ingest::new(pool.clone());
    let fixture_fields = (0..40).map(|n| format!("fixture_field_{n}_{}", "x".repeat(96)));
    let batch = JournalRecords {
        journal_id,
        records: vec![JournalRecord {
            seq: 1,
            body: Some(RecordBody {
                body: Some(Body::AdapterDiagnostic(AdapterDiagnostic {
                    execution_id: execution_id.to_string(),
                    kind: "unknown_optional_event".into(),
                    event_type: "record_too_large".into(),
                    field_names: fixture_fields.chain(["type".to_owned()]).collect(),
                })),
            }),
        }],
    };
    for _ in 0..2 {
        assert_eq!(
            ingest
                .apply_batch(
                    seed.machine_id,
                    &seed.credential_digest(),
                    JournalKind::Sj,
                    &batch
                )
                .await
                .unwrap(),
            IngestOutcome::Committed { up_to_seq: 1 },
        );
    }
    let rows: Vec<Value> = sqlx::query_scalar(
        "select payload from events where execution_id=$1 and kind='adapter_diagnostic'",
    )
    .bind(execution_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["kind"], "unknown_optional_event");
    assert_eq!(rows[0]["event_type"], "record_too_large");
    assert_eq!(rows[0]["field_names"], serde_json::json!(["type"]));
    assert!(
        !rows[0].to_string().contains("fixture_field_"),
        "SJ replay must preserve only allowlisted metadata"
    );
}
