//! Наблюдения на выпущенном хабе для сценариев готовности и истории выпуска.

#[path = "r7_release_readiness/hub.rs"]
mod hub;

use axum::http::{Method, StatusCode};
use hub::{Hub, Turns};
use serde_json::{Value, json};

const BASE: &str = "1111111111111111111111111111111111111111";
const CANDIDATE: &str = "2222222222222222222222222222222222222222";
const MOVED: &str = "3333333333333333333333333333333333333333";
const REPORT: &[u8] = b"check=passed\n";

#[tokio::test]
async fn a_later_turn_keeps_the_older_git_observation_and_message_cut() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = Hub::new(pool).await;
    let mut turns = Turns::open(&hub).await;
    let first = turns.finish("First synthetic check", BASE, CANDIDATE).await;
    let stored = turns.git(first.command_id).await;
    assert_eq!(stored["available"], true);
    assert_eq!(stored["head_before"], BASE);
    assert_eq!(stored["head_after"], CANDIDATE);
    assert_eq!(stored["commits"][0]["sha"], CANDIDATE);
    let cut = hub.branch_at(first.input_id).await;
    assert_eq!(cut["conversation_id"], json!(hub.seed.conversation_id));
    assert_eq!(cut["input_id"], json!(first.input_id));
    assert_eq!(cut["base"]["source"], "message");
    assert_eq!(cut["base"]["commit"], BASE);

    let second = turns
        .finish("Second synthetic check", CANDIDATE, MOVED)
        .await;
    let later = turns.git(second.command_id).await;
    assert_ne!(first.command_id, second.command_id);
    assert_eq!(later["head_before"], CANDIDATE);
    assert_eq!(later["head_after"], MOVED);
    assert_eq!(later["commits"][0]["sha"], MOVED);
    let writes = hub.write_snapshot().await;
    let new_cut = hub.branch_at(second.input_id).await;
    assert_eq!(new_cut["conversation_id"], cut["conversation_id"]);
    assert_eq!(new_cut["input_id"], json!(second.input_id));
    assert_eq!(new_cut["base"]["source"], "message");
    assert_eq!(new_cut["base"]["commit"], CANDIDATE);
    assert_eq!(hub.branch_at(first.input_id).await, cut);
    assert_eq!(turns.git(first.command_id).await, stored);
    assert_eq!(hub.write_snapshot().await, writes);
}

#[tokio::test]
async fn branch_history_retains_exact_provenance_after_hard_source_deletion() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = Hub::new(pool).await;
    let mut turns = Turns::open(&hub).await;
    let input = turns
        .finish("Synthetic branching point", CANDIDATE, MOVED)
        .await;
    turns.stop().await;

    let source = hub.seed.conversation_id;
    let source_path = format!("/api/v1/conversations/{source}");
    assert_eq!(hub.get(&source_path).await["id"], json!(source));
    let cut = hub.branch_at(input.input_id).await;
    assert_eq!(cut["base"]["commit"], CANDIDATE);
    let child = hub.create_branch(input.input_id).await;
    let history_path = format!("/api/v1/conversations/{child}/history");
    let before = hub.get(&history_path).await;
    let row = branch_entry(&before);
    assert_eq!(row["source_conversation_id"], json!(source));
    assert_eq!(row["source_input_id"], json!(input.input_id));
    assert_eq!(row["source_title"], cut["title"]);
    assert_eq!(row["base_commit"], CANDIDATE);
    assert_eq!(row["base_source"], "message");
    for key in ["id", "input_id", "created_at", "created_seq"] {
        assert!(
            row[key].as_str().is_some_and(|value| !value.is_empty()),
            "{key}: {row}"
        );
    }

    let archived = hub
        .request(
            Method::PATCH,
            &source_path,
            Some(json!({"archived":true})),
            StatusCode::OK,
        )
        .await
        .json::<Value>();
    assert_eq!(archived["archived"], true);
    for path in [source_path.clone(), format!("{source_path}/trash")] {
        hub.request(Method::DELETE, &path, None, StatusCode::NO_CONTENT)
            .await;
    }
    let source_row: bool =
        sqlx::query_scalar("select exists(select 1 from conversations where id=$1)")
            .bind(source)
            .fetch_one(&hub.pool)
            .await
            .unwrap();
    assert!(
        !source_row,
        "the source conversation must be physically removed"
    );
    let writes = hub.write_snapshot().await;
    let gone = hub
        .request(Method::GET, &source_path, None, StatusCode::NOT_FOUND)
        .await
        .json::<Value>();
    assert_eq!(gone["error"]["code"], "conversation_deleted");
    let after = hub.get(&history_path).await;
    let mut expected = row.clone();
    expected["source_conversation_id"] = Value::Null;
    expected["source_input_id"] = Value::Null;
    expected["source_title"] = json!("");
    assert_eq!(branch_entry(&after), &expected);
    assert_eq!(hub.get(&history_path).await, after);
    assert_eq!(hub.write_snapshot().await, writes);
}

fn branch_entry(history: &Value) -> &Value {
    let [entry] = history["items"].as_array().unwrap().as_slice() else {
        panic!("expected one branch history item: {history}");
    };
    assert_eq!(entry["kind"], "branch");
    entry
}

#[tokio::test]
async fn a_completed_report_record_does_not_make_missing_bytes_downloadable() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = Hub::new(pool).await;
    let (id, digest) = hub.upload_report(REPORT).await;
    let record_path = format!("/api/v1/attachments/{id}");
    let content_path = format!("{record_path}/content");

    let writes = hub.write_snapshot().await;
    let record = hub.get(&record_path).await;
    assert_eq!(record["id"], json!(id));
    assert_eq!(record["state"], "ready");
    assert_eq!(record["sha256"], digest);
    let download = hub
        .request(Method::GET, &content_path, None, StatusCode::OK)
        .await;
    assert_eq!(download.body.as_ref(), REPORT);
    assert_eq!(download.headers["etag"], format!("\"{digest}\""));

    let blob = hub.blobs.blob_path(id);
    std::fs::rename(&blob, blob.with_file_name("detached-report")).unwrap();
    let unavailable = hub
        .request(Method::GET, &content_path, None, StatusCode::CONFLICT)
        .await
        .json::<Value>();
    assert_eq!(unavailable["error"]["code"], "attachment_unavailable");
    assert_eq!(hub.get(&record_path).await, record);
    assert_eq!(hub.write_snapshot().await, writes);
}
