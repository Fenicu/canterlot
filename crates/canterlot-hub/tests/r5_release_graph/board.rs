use std::time::Duration;

use canterlot_hub::{
    executions,
    session::Registry,
    session_tools::{self, Caller, ToolContext, ToolError},
    testkit,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

pub(super) fn vector(name: &str) -> Value {
    let inputs: Value = serde_json::from_str(include_str!("graphs.json")).unwrap();
    inputs
        .get(name)
        .unwrap_or_else(|| panic!("missing graph fixture {name}"))
        .clone()
}

pub(super) struct Hub {
    context: ToolContext,
    pub board: Caller,
}

impl Hub {
    pub async fn new(pool: PgPool) -> Self {
        let seed = testkit::seed(&pool).await;
        let board = Self::caller(&pool, seed.owner_id, seed.machine_id, seed.conversation_id).await;
        Self {
            context: ToolContext {
                pool,
                config: Default::default(),
                memory: Default::default(),
                limits: Default::default(),
                settle: Default::default(),
                alarms_enabled: true,
                nudge_enabled: true,
                routing_enabled: true,
                routing_stale: Duration::from_secs(1800),
                routing_queue_horizon: Duration::from_secs(21600),
                spawn_queue: Default::default(),
                guards: Default::default(),
                dispatcher: None,
                cloud: None,
                registry: Registry::new(Default::default()),
                shutdown: Default::default(),
            },
            board,
        }
    }

    async fn caller(
        pool: &PgPool,
        owner_id: Uuid,
        machine_id: Uuid,
        conversation_id: Uuid,
    ) -> Caller {
        let execution_id = executions::start(pool, owner_id, conversation_id, Uuid::now_v7())
            .await
            .unwrap()
            .execution_id;
        Caller {
            owner_id,
            machine_id,
            conversation_id,
            execution_id,
            call_id: Uuid::now_v7(),
        }
    }

    pub async fn another_board(&self) -> Caller {
        let Caller {
            owner_id,
            machine_id,
            ..
        } = self.board;
        let pool = &self.context.pool;
        let conversation_id = testkit::seed_conversation(pool, owner_id, machine_id).await;
        Self::caller(pool, owner_id, machine_id, conversation_id).await
    }

    pub async fn call(&self, caller: Caller, tool: &str, args: Value) -> Result<Value, ToolError> {
        let caller = Caller {
            call_id: Uuid::now_v7(),
            ..caller
        };
        session_tools::call(&self.context, &caller, tool, args).await
    }

    pub async fn add(&self, board: Caller, labels: &[Value]) -> Vec<Value> {
        let mut rows = Vec::new();
        for batch in labels.chunks(20) {
            let tasks: Vec<_> = batch.iter().map(|label| json!({"title": label})).collect();
            let reply = self
                .call(board, "plan.add", json!({"tasks": tasks}))
                .await
                .unwrap();
            let added = reply["tasks"].as_array().unwrap();
            assert_eq!(added.len(), batch.len());
            for (row, label) in added.iter().zip(batch) {
                rows.push(row.clone());
                assert_eq!(&row["title"], label);
                assert_eq!(row["number"], rows.len(), "{row}");
                assert_eq!(row["state"], "waiting");
            }
        }
        rows
    }

    pub async fn read(&self, board: Caller, number: &Value) -> Value {
        let list = self
            .call(board, "plan.list", json!({"number": number}))
            .await
            .unwrap();
        let [task] = list["tasks"].as_array().unwrap().as_slice() else {
            panic!("expected exactly one task at #{number}: {list}");
        };
        assert_eq!(&task["number"], number);
        task.clone()
    }

    pub async fn update(&self, board: Caller, args: Value) -> Value {
        let reply = self.call(board, "plan.update", args).await.unwrap();
        assert_eq!(reply["status"], "updated", "{reply}");
        reply["task"].clone()
    }

    pub async fn stored_rows(&self, board: Caller) -> Vec<Value> {
        sqlx::query_scalar("select to_jsonb(p) from plan_tasks p where orchestrator_conversation_id=$1 order by number")
            .bind(board.conversation_id)
            .fetch_all(&self.context.pool)
            .await
            .unwrap()
    }
}

pub(super) fn row<'a>(rows: &'a [Value], id: &Value) -> &'a Value {
    rows.iter()
        .find(|row| row["title"] == *id)
        .unwrap_or_else(|| panic!("missing board row for {id}"))
}
