use std::sync::Arc;

use axum::http::{Method, StatusCode};
use canterlot_hub::{
    http::{self, AppState},
    session_tools::{self, Caller, ToolContext, ToolError},
    testkit::{self, TestClient, TestResponse},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

pub(super) struct Hub {
    pub pool: PgPool,
    client: TestClient,
    context: ToolContext,
    owner: Uuid,
    machine: Uuid,
    _installation: tempfile::TempDir,
}

impl Hub {
    pub async fn new(pool: PgPool) -> Self {
        let (deps, installation) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let owner = deps.installation.owner_id;
        let machine = Uuid::now_v7();
        sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic')")
            .bind(machine)
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        let context = ToolContext {
            pool: pool.clone(),
            config: Arc::new(deps.session_tools.clone()),
            memory: Arc::new(deps.memory.clone()),
            limits: Arc::new(deps.limits.clone()),
            settle: Default::default(),
            alarms_enabled: true,
            nudge_enabled: deps.nudge_enabled,
            routing_enabled: deps.routing_enabled,
            routing_stale: deps.routing_stale,
            routing_queue_horizon: deps.routing_queue_horizon,
            spawn_queue: Arc::new(deps.spawn_queue.clone()),
            guards: Arc::new(deps.guards.clone()),
            dispatcher: None,
            cloud: None,
            registry: deps.registry.clone(),
            shutdown: deps.shutdown.clone(),
        };
        let client = TestClient::in_process(http::router(AppState::new(deps))).as_owner();
        Self {
            pool,
            client,
            context,
            owner,
            machine,
            _installation: installation,
        }
    }

    pub async fn conversation(&self, project: &str) -> Caller {
        let conversation_id =
            testkit::seed_conversation(&self.pool, self.owner, self.machine).await;
        sqlx::query(
            "update conversations set memory_project=$2,title='Synthetic planning chat',
             permission_mode='owner' where id=$1",
        )
        .bind(conversation_id)
        .bind(project)
        .execute(&self.pool)
        .await
        .unwrap();
        let execution_id = Uuid::now_v7();
        sqlx::query(
            "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'stopped')",
        )
        .bind(execution_id)
        .bind(conversation_id)
        .execute(&self.pool)
        .await
        .unwrap();
        Caller {
            owner_id: self.owner,
            conversation_id,
            execution_id,
            machine_id: self.machine,
            call_id: Uuid::now_v7(),
        }
    }

    pub async fn call(
        &self,
        from: Caller,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, ToolError> {
        let caller = Caller {
            call_id: Uuid::now_v7(),
            ..from
        };
        session_tools::call(&self.context, &caller, tool, arguments).await
    }

    pub async fn note(&self, author: Caller, subject: &str, body: &str) -> Value {
        let written = self
            .call(
                author,
                "memory.write",
                json!({"kind":"decision", "level":"project", "subject":subject, "body":body}),
            )
            .await
            .unwrap();
        let saved = self
            .call(author, "memory.get", json!({"id": written["id"]}))
            .await
            .unwrap();
        assert_eq!(saved["id"], written["id"]);
        assert_eq!(saved["version"], 1);
        assert_eq!(saved["level"], "project");
        assert_eq!(saved["subject"], subject);
        assert_eq!(saved["body"], body);
        saved
    }

    pub async fn message(&self, author: Caller, text: &str) -> Uuid {
        let block = Uuid::now_v7();
        sqlx::query(
            "insert into blocks(block_id,execution_id,conversation_id,kind,state,rev,created_seq,
                                content,agent,model)
             values($1,$2,$3,'text','final',1,1,$4,'main','synthetic')",
        )
        .bind(block)
        .bind(author.execution_id)
        .bind(author.conversation_id)
        .bind(text)
        .execute(&self.pool)
        .await
        .unwrap();
        block
    }

    pub async fn http(&self, method: Method, path: &str, expected: StatusCode) -> TestResponse {
        let key = (method == Method::DELETE).then(|| Uuid::now_v7().to_string());
        let response = self.client.send(method, path, key.as_deref(), None).await;
        assert_eq!(
            response.status,
            expected,
            "{path}: {}",
            String::from_utf8_lossy(&response.body)
        );
        response
    }

    pub async fn deliveries(&self) -> Value {
        sqlx::query_scalar(
            "select jsonb_build_object(
                'inputs', (select jsonb_agg(to_jsonb(i) order by i.id) from inputs i),
                'commands', (select jsonb_agg(to_jsonb(c) order by c.id) from commands c),
                'scheduled_jobs', (select jsonb_agg(to_jsonb(j) order by j.id) from scheduled_jobs j),
                'subscriptions', (select jsonb_agg(to_jsonb(s) order by s.subscriber_id,s.target_id)
                                  from session_subscriptions s)
             )",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
}
