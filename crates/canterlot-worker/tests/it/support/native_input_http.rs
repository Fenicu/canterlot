//! Выбор и создание чата владельцем на том же хабе, где зарегистрирован воркер.
use super::*;
use canterlot_hub::testkit::{Method, TestClient};
use serde_json::{Value, json};

pub(super) fn owner_client(hub: &TestHub) -> TestClient {
    let mut app = hub.app().clone();
    app.release = ReleaseGates::tests_with_native_input_and_catalog();
    TestClient::in_process(canterlot_hub::http::router(app)).as_owner()
}

pub(super) async fn create(
    hub: &TestHub,
    pool: &PgPool,
    request: &testkit::NativeStartRequest<'_>,
    label: &str,
    free: bool,
) -> (Uuid, Uuid, Uuid, Uuid, StartDelivery) {
    let client = owner_client(hub);
    let response = client
        .send(Method::GET, "/api/v1/go-accounts", None, None)
        .await;
    assert_eq!(response.status.as_u16(), 200);
    let inventory: Value = response.json();
    assert_eq!(inventory["native_start_available"], true);
    let machine = request.scope.machine.to_string();
    let mut choices = inventory["native_choices"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| {
            row["machine_id"] == machine
                && row["label"] == label
                && row["harness"] == request.harness
                && row["model"] == request.model
                && row["effort"] == request.effort
        });
    let choice = choices
        .next()
        .expect("exact worker subscription and launch options");
    assert!(choices.next().is_none());
    assert_eq!(
        choice["status"],
        if free { "known_free" } else { "measured" }
    );
    let body = json!({
        "machine_id": choice["machine_id"], "label": choice["label"],
        "revision": choice["revision"].as_str().unwrap(), "harness": choice["harness"],
        "model": choice["model"], "effort": choice["effort"],
        "permission_mode": request.permission_mode, "workdir": request.workdir,
    });
    let key = Uuid::now_v7().to_string();
    let post = || {
        client.send(
            Method::POST,
            "/api/v1/conversations/go-native",
            Some(&key),
            Some(body.clone()),
        )
    };
    // Первый ответ потерян для клиента. Идентификатор берём только из повтора.
    let first = post().await;
    let replay = post().await;
    assert_eq!(first.status.as_u16(), 201);
    assert_eq!(replay.status.as_u16(), 201);
    assert_eq!(first.body, replay.body);
    let created: Value = replay.json();
    let conversation: Uuid = serde_json::from_value(created["conversation_id"].clone()).unwrap();
    assert_eq!(
        created,
        json!({"conversation_id": conversation, "started": false})
    );
    let saved: Value = sqlx::query_scalar(
        "select response->'receipt' from idempotency_keys where owner_id=$1 and key=$2",
    )
    .bind(request.scope.owner)
    .bind(key)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(saved, created);

    // Команда и операция назначены хабом. Проверяем их независимо от резерва.
    let rows: Vec<(Uuid, Uuid, Uuid, Uuid)> = sqlx::query_as(
        "select c.id, e.id, cmd.id, ev.correlation_id
           from conversations c
           left join executions e on e.conversation_id=c.id
           left join commands cmd on cmd.conversation_id=c.id and cmd.execution_id=e.id
           left join events ev on ev.conversation_id=c.id and ev.kind='conversation_created'
          where c.owner_id=$1",
    )
    .bind(request.scope.owner)
    .fetch_all(pool)
    .await
    .unwrap();
    let [(id, execution, command, operation)] = rows.as_slice() else {
        panic!("one new conversation, execution, command and creation event expected");
    };
    assert_eq!(*id, conversation);
    (
        conversation,
        *execution,
        *command,
        *operation,
        StartDelivery::Enqueued,
    )
}
