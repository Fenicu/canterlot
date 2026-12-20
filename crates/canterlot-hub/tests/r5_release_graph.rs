#[path = "r5_release_graph/board.rs"]
mod board;

use std::collections::BTreeSet;

use canterlot_hub::{session_tools::ToolErrorCode as Code, testkit};
use serde_json::{Value, json};
use tokio::sync::Barrier;

use board::{Hub, row, vector};

#[tokio::test]
async fn ordinary_board_resolves_late_archived_row_by_its_original_number() {
    let pool = testkit::db().await;
    let hub = Hub::new(pool).await;
    let input = vector("late_cycle");
    let rows = hub.add(hub.board, input["nodes"].as_array().unwrap()).await;
    let late = row(&rows, &input["archived"]);
    let number = &late["number"];

    let ids: BTreeSet<_> = rows
        .iter()
        .map(|task| task["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 23);
    let initial = hub.call(hub.board, "plan.list", json!({})).await.unwrap();
    let listed_ids: Vec<_> = initial["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| &task["id"])
        .collect();
    assert_eq!(
        listed_ids,
        rows.iter().map(|task| &task["id"]).collect::<Vec<_>>()
    );

    assert_eq!(hub.read(hub.board, number).await["id"], late["id"]);
    let closed = hub
        .update(hub.board, json!({"number": number, "state": "done"}))
        .await;
    assert_eq!(closed["id"], late["id"]);
    let archived = hub
        .call(hub.board, "plan.archive", json!({"numbers": [number]}))
        .await
        .unwrap();
    assert_eq!(archived["archived"], json!([23]));
    let history = hub.read(hub.board, number).await;
    assert_eq!(history["id"], late["id"]);
    assert_eq!(history["state"], "done");
    assert_eq!(history["archived"], true);
    let rest = hub.call(hub.board, "plan.list", json!({})).await.unwrap();
    let visible_ids: Vec<_> = rest["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| &task["id"])
        .collect();
    assert_eq!(visible_ids, listed_ids[..22]);

    let other = hub.another_board().await;
    let other_rows = hub.add(other, input["nodes"].as_array().unwrap()).await;
    let other_late = hub.read(other, number).await;
    assert_eq!(other_late["id"], other_rows[22]["id"]);
    assert_ne!(other_late["id"], history["id"]);
    assert_eq!(other_late["state"], "waiting");
    assert_eq!(other_late["archived"], false);
}

#[tokio::test]
async fn ordinary_board_archive_rejects_mixed_batch_without_partial_rows() {
    let pool = testkit::db().await;
    let hub = Hub::new(pool).await;
    let input = vector("replacement");
    let rows = hub.add(hub.board, input["nodes"].as_array().unwrap()).await;
    let first = &row(&rows, &json!("A"))["number"];
    let left_open = &row(&rows, &json!("B"))["number"];
    let last = &row(&rows, &json!("C"))["number"];

    for number in [first, last] {
        hub.update(hub.board, json!({"number": number, "state": "done"}))
            .await;
    }
    let valid_pack = json!({"numbers": [first, last]});
    let valid = hub
        .call(hub.board, "plan.archive", valid_pack)
        .await
        .unwrap();
    assert_eq!(valid["archived"], json!([1, 3]));
    for number in [first, last] {
        assert_eq!(hub.read(hub.board, number).await["archived"], true);
    }

    let second = hub.another_board().await;
    hub.add(second, input["nodes"].as_array().unwrap()).await;
    for number in [first, last] {
        hub.update(second, json!({"number": number, "state": "done"}))
            .await;
    }
    let before = hub.stored_rows(second).await;
    let error = hub
        .call(
            second,
            "plan.archive",
            json!({"numbers": [first, last, left_open]}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, Code::InvalidArguments);
    assert_eq!(hub.stored_rows(second).await, before);

    let invalid_add = hub
        .call(
            second,
            "plan.add",
            json!({"tasks": [{"title": "Reserved member"}, {"title": ""}]}),
        )
        .await
        .unwrap_err();
    assert_eq!(invalid_add.code, Code::InvalidArguments);
    assert_eq!(hub.stored_rows(second).await, before);
    let appended = hub
        .call(
            second,
            "plan.add",
            json!({"tasks": [{"title": "Next member"}]}),
        )
        .await
        .unwrap();
    assert_eq!(appended["numbers"], json!([4]));
}

#[tokio::test]
async fn ordinary_board_concurrent_edits_keep_both_disjoint_rows() {
    let pool = testkit::db().await;
    let hub = Hub::new(pool).await;
    let input = vector("concurrent");
    let rows = hub.add(hub.board, input["nodes"].as_array().unwrap()).await;
    for case_name in ["opposite_pair", "through_third_node"] {
        let case = &input[case_name];
        let first = row(&rows, &case["first"][0]);
        let second = row(&rows, &case["second"][0]);
        let barrier = Barrier::new(2);
        let change = |row: &Value, note: &str| {
            let number = row["number"].clone();
            let note = json!(note);
            let hub = &hub;
            let barrier = &barrier;
            async move {
                let before = hub.read(hub.board, &number).await;
                barrier.wait().await;
                let saved = hub
                    .update(hub.board, json!({"number": number, "note": note}))
                    .await;
                assert_eq!(saved["revision"], before["revision"].as_i64().unwrap() + 1);
                assert_eq!(saved["id"], before["id"]);
                assert_eq!(saved["note"], note);
                (number, saved)
            }
        };
        let (first_result, second_result) = tokio::join!(
            change(first, &format!("{case_name} first ordinary note")),
            change(second, &format!("{case_name} second ordinary note"))
        );
        for (number, saved) in [first_result, second_result] {
            let read = hub.read(hub.board, &number).await;
            assert_eq!(read["id"], saved["id"]);
            assert_eq!(read["note"], saved["note"]);
            assert_eq!(read["revision"], saved["revision"]);
        }
    }
}

#[tokio::test]
async fn ordinary_board_archived_note_edit_preserves_other_rows_and_board() {
    let pool = testkit::db().await;
    let hub = Hub::new(pool).await;
    let input = vector("accepted_diamond");
    let rows = hub.add(hub.board, input["nodes"].as_array().unwrap()).await;
    let external = hub.another_board().await;
    hub.add(external, &[input["root"].clone()]).await;
    let external_before = hub.stored_rows(external).await;

    // Обычный done здесь нужен для архива строки. Проектный зачёт появится отдельно.
    let mut archived_numbers = Vec::new();
    for label in input["archived"].as_array().unwrap() {
        let number = &row(&rows, label)["number"];
        hub.update(hub.board, json!({"number": number, "state": "done"}))
            .await;
        archived_numbers.push(number);
    }
    let reply = hub
        .call(
            hub.board,
            "plan.archive",
            json!({"numbers": archived_numbers}),
        )
        .await
        .unwrap();
    assert_eq!(reply["archived"], json!([1, 4]));

    let number = &row(&rows, &input["root"])["number"];
    let root_before = hub.read(hub.board, number).await;
    assert_eq!(root_before["archived"], true);
    let ordinary_rows = hub.stored_rows(hub.board).await;
    let root_after = hub
        .update(
            hub.board,
            json!({"number": number, "note": "Revised work note"}),
        )
        .await;
    assert_eq!(root_after["id"], root_before["id"]);
    assert_eq!(root_after["archived"], true);
    assert_eq!(root_after["state"], "done");
    assert_eq!(
        root_after["revision"],
        root_before["revision"].as_i64().unwrap() + 1
    );
    let persisted = hub.read(hub.board, number).await;
    assert_eq!(persisted["note"], "Revised work note");
    assert_eq!(persisted["revision"], root_after["revision"]);

    let after = hub.stored_rows(hub.board).await;
    assert_eq!(after.len(), rows.len());
    assert_eq!(&after[1..], &ordinary_rows[1..]);
    assert_eq!(hub.stored_rows(external).await, external_before);
}
