//! Обычная доска без включения в выпуск. Номер и даже заголовок могут совпасть,
//! поэтому сверяем идентификаторы из ответов хаба, а не только таблицу переноса.

#[path = "r1_release_identity/drafts.rs"]
mod drafts;
#[path = "r1_release_identity/linked.rs"]
mod linked;

use std::time::Duration;

use canterlot_hub::{
    deletion,
    session::Registry,
    session_tools::{self, Caller, ToolContext, ToolError, ToolErrorCode},
    testkit,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

fn context(pool: &PgPool) -> ToolContext {
    ToolContext {
        pool: pool.clone(),
        config: Default::default(),
        memory: Default::default(),
        limits: Default::default(),
        settle: Default::default(),
        alarms_enabled: true,
        nudge_enabled: true,
        routing_enabled: true,
        routing_stale: Duration::from_secs(1800),
        routing_queue_horizon: Duration::from_secs(6 * 3600),
        spawn_queue: Default::default(),
        guards: Default::default(),
        dispatcher: None,
        cloud: None,
        registry: Registry::new(Default::default()),
        shutdown: Default::default(),
    }
}

struct Board<'a> {
    context: &'a ToolContext,
    caller: Caller,
}

impl<'a> Board<'a> {
    async fn new(context: &'a ToolContext) -> Self {
        let seed = testkit::seed(&context.pool).await;
        Self {
            context,
            caller: Caller {
                owner_id: seed.owner_id,
                conversation_id: seed.conversation_id,
                machine_id: seed.machine_id,
                execution_id: Uuid::now_v7(),
                call_id: Uuid::now_v7(),
            },
        }
    }

    async fn sibling(&self) -> Self {
        let conversation_id = testkit::seed_conversation(
            &self.context.pool,
            self.caller.owner_id,
            self.caller.machine_id,
        )
        .await;
        Self {
            context: self.context,
            caller: Caller {
                conversation_id,
                execution_id: Uuid::now_v7(),
                ..self.caller
            },
        }
    }

    async fn call(&self, tool: &str, args: Value) -> Result<Value, ToolError> {
        let caller = Caller {
            call_id: Uuid::now_v7(),
            ..self.caller
        };
        session_tools::call(self.context, &caller, tool, args).await
    }

    async fn add(&self, count: usize) -> Value {
        let tasks = vec![json!({"title": "2.4 · Импорт"}); count];
        let added = self
            .call("plan.add", json!({"tasks": tasks}))
            .await
            .unwrap();
        assert_eq!(added["tasks"].as_array().unwrap().len(), count);
        added
    }

    async fn list(&self) -> Value {
        self.call("plan.list", json!({})).await.unwrap()
    }

    async fn task(&self, number: i32) -> Value {
        let result = self
            .call("plan.list", json!({"number": number}))
            .await
            .unwrap();
        let tasks = result["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["number"], number);
        assert_eq!(
            tasks[0]["orchestrator_id"],
            json!(self.caller.conversation_id)
        );
        tasks[0].clone()
    }

    async fn adopt(&self, from: Uuid) -> Result<Value, ToolError> {
        self.call("plan.adopt", json!({"from_session_id": from}))
            .await
    }
}

fn id(task: &Value) -> Uuid {
    serde_json::from_value(task["id"].clone()).unwrap()
}

#[tokio::test]
async fn adopted_task_keeps_its_id_after_source_deletion() {
    let pool = canterlot_hub::testkit::db().await;
    let context = context(&pool);
    let source = Board::new(&context).await;
    let target = source.sibling().await;
    let from = source.caller.conversation_id;
    let added = source.add(2).await;
    let moving = id(&added["tasks"][0]);
    let closed = id(&added["tasks"][1]);
    let resident = id(&target.add(1).await["tasks"][0]);
    assert_ne!(moving, resident);
    assert_ne!(moving, closed);
    assert_ne!(resident, closed);
    assert_eq!(id(&source.task(1).await), moving);
    assert_eq!(id(&target.task(1).await), resident);
    source
        .call("plan.update", json!({"number": 2, "state": "done"}))
        .await
        .unwrap();

    // Новый номер у получателя совпадает с номером закрытой задачи у источника.
    let result = target.adopt(from).await.unwrap();
    assert_eq!(result["moved"], json!([{"from": 1, "to": 2}]));
    assert_eq!(source.list().await["tasks"], json!([]));
    let history = source.task(2).await;
    assert_eq!(id(&history), closed);
    assert_eq!(history["state"], "done");
    let transferred = target.task(2).await;
    assert_eq!(id(&transferred), moving);
    assert_eq!(transferred["state"], "waiting");
    let stale = source
        .call("plan.update", json!({"number": 1, "state": "cancelled"}))
        .await
        .unwrap_err();
    assert_eq!(stale.code, ToolErrorCode::PlanTaskNotFound);

    let directory = testkit::scratch_dir().unwrap();
    let (_, blobs) = testkit::test_blob_store(directory.path());
    deletion::delete(
        &pool,
        blobs.as_ref(),
        source.caller.owner_id,
        from,
        "delete-source",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let remains: bool =
        sqlx::query_scalar("select exists(select 1 from conversations where id=$1)")
            .bind(from)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!remains, "source must be physically deleted");
    assert_eq!(target.task(2).await, transferred);

    let updated = target
        .call("plan.update", json!({"number": 2, "blocker": "Ждём ответ"}))
        .await
        .unwrap();
    assert_eq!(id(&updated["task"]), moving);
    let list = target.list().await;
    let tasks = list["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0]["number"], 1);
    assert_eq!(id(&tasks[0]), resident);
    assert_eq!(tasks[0]["state"], "waiting");
    assert_eq!(tasks[1]["number"], 2);
    assert_eq!(id(&tasks[1]), moving);
    assert_eq!(tasks[1]["state"], "blocked");
    assert_eq!(id(&target.task(2).await), moving);
}

#[tokio::test]
async fn adoption_requires_both_owner_and_domain_even_with_matching_tasks() {
    let pool = canterlot_hub::testkit::db().await;
    let context = context(&pool);
    let source = Board::new(&context).await;
    let other_owner = Board::new(&context).await;
    let other_domain = source.sibling().await;
    sqlx::query("update conversations set memory_domain='personal' where id=$1")
        .bind(other_domain.caller.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
    let moving = id(&source.add(1).await["tasks"][0]);
    let before = source.list().await;
    for denied in [other_owner, other_domain] {
        let own = id(&denied.add(1).await["tasks"][0]);
        assert_eq!(id(&denied.task(1).await), own);
        let original = denied.list().await;
        let error = denied
            .adopt(source.caller.conversation_id)
            .await
            .unwrap_err();
        assert_eq!(error.code, ToolErrorCode::SessionNotFound);
        assert_eq!(error, denied.adopt(Uuid::now_v7()).await.unwrap_err());
        assert_eq!(denied.list().await, original);
        assert_eq!(source.list().await, before);
    }
    let allowed = source.sibling().await;
    allowed.adopt(source.caller.conversation_id).await.unwrap();
    assert_eq!(id(&allowed.task(1).await), moving);
}

#[tokio::test]
async fn adoption_rolls_back_archiving_at_201_open_tasks_and_moves_all_at_200() {
    let pool = canterlot_hub::testkit::db().await;
    let context = context(&pool);
    let source = Board::new(&context).await;
    let target = source.sibling().await;
    let incoming = source.add(2).await;
    for _ in 0..10 {
        target.add(20).await;
    }
    target
        .call("plan.update", json!({"number": 1, "state": "done"}))
        .await
        .unwrap();
    let before = target.list().await;
    assert_eq!(before["tasks"].as_array().unwrap().len(), 199);
    let original = source.list().await;
    let error = target
        .adopt(source.caller.conversation_id)
        .await
        .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::PlanFull);
    assert_eq!(source.list().await, original);
    assert_eq!(target.list().await, before);
    assert_eq!(target.task(1).await["archived"], false);

    // После закрытия второй строки обе помещаются без повторного использования номеров.
    target
        .call("plan.update", json!({"number": 2, "state": "done"}))
        .await
        .unwrap();
    let result = target.adopt(source.caller.conversation_id).await.unwrap();
    assert_eq!(
        result["moved"],
        json!([{"from": 1, "to": 201}, {"from": 2, "to": 202}])
    );
    assert_eq!(source.list().await["tasks"], json!([]));
    assert_eq!(target.list().await["tasks"].as_array().unwrap().len(), 200);
    for number in [1, 2] {
        assert_eq!(target.task(number).await["archived"], true);
    }
    assert_eq!(id(&target.task(201).await), id(&incoming["tasks"][0]));
    assert_eq!(id(&target.task(202).await), id(&incoming["tasks"][1]));
}
