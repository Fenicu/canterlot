//! Проверки раздельного хранения, доступа и явной отправки на выпущенном хабе.

#[path = "o1_release_checkpoint/fixture.rs"]
mod fixture;

use axum::http::{Method, StatusCode as Status};
use canterlot_hub::session_tools::{Caller, ToolErrorCode as Code};
use fixture::Hub;
use serde_json::{Value, json};
use uuid::Uuid;

const SOURCE_PROJECT: &str = "/srv/projects/atlas";
const SIBLING_PROJECT: &str = "/srv/projects/beacon";
const SOURCE_MESSAGE: &str = "the amber heron transcript marker";
const SIBLING_MESSAGE: &str = "the blue heron transcript marker";

#[tokio::test]
async fn project_note_survives_source_purge_while_its_chat_bookmark_disappears() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = Hub::new(pool).await;
    let source = hub.conversation(SOURCE_PROJECT).await;
    let sibling = hub.conversation(SIBLING_PROJECT).await;
    let reader = hub.conversation(SOURCE_PROJECT).await;
    let goal = "Verify documentation. Open question: which example should ship?";
    let sibling_goal = "Keep the separate packaging check open.";
    let note = hub.note(source, "Continuation", goal).await;
    let separate = hub.note(sibling, "Continuation", sibling_goal).await;
    assert_ne!(note["id"], separate["id"]);

    let source_link = format!("/api/v1/conversations/{}", source.conversation_id);
    let source_block = hub.message(source, SOURCE_MESSAGE).await;
    let sibling_block = hub.message(sibling, SIBLING_MESSAGE).await;
    let bookmark = format!("{source_link}/bookmarks/block/{source_block}");
    let sibling_link = format!(
        "/api/v1/conversations/{}/bookmarks/block/{sibling_block}",
        sibling.conversation_id
    );
    let saved: Value = hub
        .http(Method::PUT, &bookmark, Status::CREATED)
        .await
        .json();
    assert_eq!(saved["target_id"], json!(source_block));
    assert_eq!(saved["excerpt"], SOURCE_MESSAGE);
    let independent: Value = hub
        .http(Method::PUT, &sibling_link, Status::CREATED)
        .await
        .json();
    assert_eq!(independent["target_id"], json!(sibling_block));
    assert_eq!(independent["excerpt"], SIBLING_MESSAGE);
    let bookmarks = || hub.http(Method::GET, "/api/v1/bookmarks", Status::OK);
    let before: Value = bookmarks().await.json();
    let rows = before["bookmarks"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.contains(&saved) && rows.contains(&independent));
    assert_eq!(read_note(&hub, reader, &note).await, note);
    assert_eq!(read_note(&hub, sibling, &separate).await, separate);
    assert_eq!(note["body"], goal);
    assert_eq!(separate["body"], sibling_goal);
    assert_eq!(
        note["created_by"]["conversation_id"],
        json!(source.conversation_id)
    );
    let positive = inspect_block(&hub, reader, source, source_block)
        .await
        .unwrap();
    assert!(positive.to_string().contains(SOURCE_MESSAGE), "{positive}");

    hub.http(Method::DELETE, &source_link, Status::NO_CONTENT)
        .await;
    hub.http(
        Method::DELETE,
        &format!("{source_link}/trash"),
        Status::NO_CONTENT,
    )
    .await;
    let effects = hub.deliveries().await;
    let gone: Value = hub
        .http(Method::GET, &source_link, Status::NOT_FOUND)
        .await
        .json();
    assert_eq!(gone["error"]["code"], "conversation_deleted");
    hub.http(Method::PUT, &bookmark, Status::NOT_FOUND).await;
    assert_eq!(
        inspect_block(&hub, reader, source, source_block)
            .await
            .unwrap_err()
            .code,
        Code::SessionNotFound
    );
    let after: Value = bookmarks().await.json();
    assert_eq!(after["bookmarks"], json!([independent]));
    assert!(after["next_cursor"].is_null());

    let kept = read_note(&hub, reader, &note).await;
    assert_eq!(kept, note);
    let public_fields = kept.to_string();
    assert!(!public_fields.contains(SOURCE_MESSAGE));
    assert!(!public_fields.contains(&source_block.to_string()));
    assert_eq!(read_note(&hub, sibling, &separate).await, separate);
    let history = hub
        .call(reader, "history.search", json!({"query":"heron"}))
        .await
        .unwrap();
    assert_eq!(history["total"], 1, "{history}");
    assert_eq!(
        history["hits"][0]["session_id"],
        json!(sibling.conversation_id)
    );
    assert!(!history.to_string().contains(SOURCE_MESSAGE));
    let source_exists: bool =
        sqlx::query_scalar("select exists(select 1 from conversations where id=$1)")
            .bind(source.conversation_id)
            .fetch_one(&hub.pool)
            .await
            .unwrap();
    assert!(!source_exists);
    assert_eq!(hub.deliveries().await, effects);
}

#[tokio::test]
async fn scope_change_withdraws_old_reads_without_transferring_queued_work() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = Hub::new(pool).await;
    let source = hub.conversation(SOURCE_PROJECT).await;
    let sibling = hub.conversation(SIBLING_PROJECT).await;
    let viewer = hub.conversation(SOURCE_PROJECT).await;
    let source_note = hub
        .note(source, "Delivery decision", "Preserve the accepted check.")
        .await;
    let sibling_note = hub
        .note(sibling, "Delivery decision", "Review the separate package.")
        .await;
    let block = hub.message(source, SOURCE_MESSAGE).await;
    assert_eq!(read_note(&hub, viewer, &source_note).await, source_note);
    assert!(
        inspect_block(&hub, viewer, source, block)
            .await
            .unwrap()
            .to_string()
            .contains(SOURCE_MESSAGE)
    );
    let update = json!({
        "id": source_note["id"], "expected_version": 1, "body": "Unapproved replacement",
    });
    let no_write = hub
        .call(viewer, "memory.update", update.clone())
        .await
        .unwrap_err();
    assert_eq!(no_write.code, Code::MemoryNotOwned);

    let pending = hub.call(viewer, "sessions.send", json!({
        "session_id": sibling.conversation_id, "text": "Queue the independent packaging check",
        "subscribe": false,
    })).await.unwrap();
    let input_id: Uuid = serde_json::from_value(pending["input_id"].clone()).unwrap();
    assert_eq!(pending["subscribed"], false);
    let effects = hub.deliveries().await;
    assert_eq!(effects["inputs"].as_array().unwrap().len(), 1);
    let input = &effects["inputs"][0];
    assert_eq!(input["id"], json!(input_id));
    assert_eq!(input["conversation_id"], json!(sibling.conversation_id));
    assert_eq!(input["state"], "queued");
    // У поставленного в очередь ввода уже есть строка команды, но выдачи ещё не было.
    let [held] = effects["commands"].as_array().unwrap().as_slice() else {
        panic!("expected exactly one held input command: {effects}");
    };
    assert_eq!(held["id"], input["command_id"]);
    assert_eq!(held["conversation_id"], json!(sibling.conversation_id));
    assert_eq!(held["payload"]["input_id"], json!(input_id));
    assert_eq!(held["kind"], "deliver_input");
    assert_eq!(held["delivery_state"], "held");
    assert_eq!(held["dispatch_attempt"], 0);
    assert!(held["execution_id"].is_null());
    assert!(effects["scheduled_jobs"].is_null());
    assert!(effects["subscriptions"].is_null());

    let change = sqlx::query("update conversations set memory_domain='personal' where id=$1")
        .bind(viewer.conversation_id)
        .execute(&hub.pool)
        .await
        .unwrap();
    assert_eq!(change.rows_affected(), 1);

    let missing = Uuid::now_v7();
    for (tool, old, absent, code) in [
        (
            "memory.get",
            json!({"id": source_note["id"]}),
            json!({"id":missing}),
            Code::NotFound,
        ),
        (
            "sessions.inspect",
            json!({"session_id":source.conversation_id,"block_id":block}),
            json!({"session_id":missing,"block_id":block}),
            Code::SessionNotFound,
        ),
    ] {
        let absent = hub.call(viewer, tool, absent).await.unwrap_err();
        assert_eq!(absent.code, code);
        assert_eq!(hub.call(viewer, tool, old).await.unwrap_err(), absent);
    }
    let hidden = hub
        .call(viewer, "history.search", json!({"query":"heron"}))
        .await
        .unwrap();
    assert_eq!(hidden["total"], 0, "{hidden}");
    assert_eq!(hidden["hits"], json!([]));
    assert!(
        !hidden
            .to_string()
            .contains(&source.conversation_id.to_string())
    );
    let refused = hub
        .call(
            viewer,
            "sessions.send",
            json!({
                "session_id": source.conversation_id, "text": "Request another check",
                "subscribe": false,
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, Code::SessionNotFound);

    assert_eq!(read_note(&hub, source, &source_note).await, source_note);
    assert_eq!(read_note(&hub, sibling, &sibling_note).await, sibling_note);
    let visible = inspect_block(&hub, sibling, source, block).await.unwrap();
    assert!(visible.to_string().contains(SOURCE_MESSAGE), "{visible}");
    let out_of_scope_write = hub.call(viewer, "memory.update", update).await.unwrap_err();
    assert_eq!(out_of_scope_write.code, Code::NotFound);
    assert_eq!(read_note(&hub, source, &source_note).await, source_note);
    assert_eq!(hub.deliveries().await, effects);
}

async fn read_note(hub: &Hub, reader: Caller, note: &Value) -> Value {
    hub.call(reader, "memory.get", json!({"id": note["id"]}))
        .await
        .unwrap()
}

async fn inspect_block(
    hub: &Hub,
    reader: Caller,
    author: Caller,
    block: Uuid,
) -> Result<Value, canterlot_hub::session_tools::ToolError> {
    hub.call(
        reader,
        "sessions.inspect",
        json!({"session_id":author.conversation_id,"block_id":block}),
    )
    .await
}
