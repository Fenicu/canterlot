use std::time::Duration;

use axum::http::{Method, StatusCode};
use canterlot_hub::{
    executions::{self, StartedExecution},
    http,
    model::ExecutionState,
    session_tools::{self, Caller, ToolContext, plan},
    testkit::{self, TestClient, TestResponse},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

pub(super) struct Board {
    pool: PgPool,
    context: ToolContext,
    parent: Caller,
    pub child: Uuid,
    client: TestClient,
    _directory: tempfile::TempDir,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ChildWork {
    pub commands: Vec<(Uuid, String)>,
    pub cleanup_jobs: Vec<(Uuid, String)>,
}

impl Board {
    pub async fn new(pool: PgPool) -> Self {
        let (deps, directory) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let owner = deps.installation.owner_id;
        let machine = Uuid::now_v7();
        sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic')")
            .bind(machine)
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        let parent = testkit::seed_conversation(&pool, owner, machine).await;
        let child = testkit::seed_conversation(&pool, owner, machine).await;
        sqlx::query("update conversations set parent_conversation_id=$2,spawn_depth=1 where id=$1")
            .bind(child)
            .bind(parent)
            .execute(&pool)
            .await
            .unwrap();
        let execution = executions::start(&pool, owner, parent, Uuid::now_v7())
            .await
            .unwrap();
        let context = ToolContext {
            pool: pool.clone(),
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
            registry: deps.registry.clone(),
            shutdown: Default::default(),
        };
        Self {
            pool,
            parent: Caller {
                owner_id: owner,
                conversation_id: parent,
                execution_id: execution.execution_id,
                machine_id: machine,
                call_id: Uuid::now_v7(),
            },
            child,
            client: TestClient::in_process(http::router(http::AppState::new(deps))).as_owner(),
            context,
            _directory: directory,
        }
    }

    pub async fn call(&self, tool: &str, args: Value) -> Value {
        let caller = Caller {
            call_id: Uuid::now_v7(),
            ..self.parent
        };
        session_tools::call(&self.context, &caller, tool, args)
            .await
            .unwrap_or_else(|error| panic!("{tool}: {error:?}"))
    }

    pub async fn add(&self, title: &str) -> Value {
        let answer = self
            .call("plan.add", json!({"tasks": [{"title": title}]}))
            .await;
        let [task] = answer["tasks"].as_array().unwrap().as_slice() else {
            panic!("expected one added task: {answer}");
        };
        assert_eq!(task["title"], title);
        assert_eq!(task["state"], "waiting");
        task.clone()
    }

    pub async fn list(&self) -> Vec<Value> {
        let response = self
            .client
            .send(
                Method::GET,
                &format!("/api/v1/plan?orchestrator={}", self.parent.conversation_id),
                None,
                None,
            )
            .await;
        assert_eq!(response.status, StatusCode::OK, "{:?}", response.body);
        response.json::<Value>()["tasks"]
            .as_array()
            .unwrap()
            .clone()
    }

    pub async fn task(&self, number: i32) -> Value {
        let owner_view = self
            .list()
            .await
            .into_iter()
            .find(|task| task["number"] == number)
            .unwrap_or_else(|| panic!("owner board has no task {number}"));
        let tool_view = self.call("plan.list", json!({"number": number})).await;
        assert_eq!(tool_view["tasks"], json!([owner_view]));
        owner_view
    }

    /// Для этой проверки граница запуска уже пройдена. Связь фиксирует тот же
    /// оператор хаба, который вызывается при выдаче делегированной сессии.
    pub async fn link(&self, number: i32) {
        let mut tx = self.pool.begin().await.unwrap();
        let task = plan::resolve_for_spawn_in_tx(
            &mut tx,
            self.parent.owner_id,
            self.parent.conversation_id,
            number,
        )
        .await
        .unwrap();
        let result = plan::link_child_in_tx(
            &mut tx,
            self.parent.conversation_id,
            self.child,
            task,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        assert_eq!(result, plan::LinkOutcome::Linked { number });
        tx.commit().await.unwrap();
    }

    pub async fn accept(&self, key: &str, body: Value) -> TestResponse {
        self.client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{}/accept", self.child),
                Some(key),
                Some(body),
            )
            .await
    }

    pub async fn start_child(&self) -> StartedExecution {
        let execution =
            executions::start(&self.pool, self.parent.owner_id, self.child, Uuid::now_v7())
                .await
                .unwrap();
        for state in [ExecutionState::Starting, ExecutionState::Running] {
            executions::set_state(
                &self.pool,
                execution.execution_id,
                state,
                None,
                Uuid::now_v7(),
            )
            .await
            .unwrap();
        }
        execution
    }

    pub async fn settle_accept(&self, execution: &StartedExecution) {
        executions::set_state(
            &self.pool,
            execution.execution_id,
            ExecutionState::Stopped,
            Some("machine_rebooted"),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        // Запустить обработчик ровно в сохранённый срок задания.
        let due = sqlx::query_scalar(
            "select run_at from scheduled_jobs where conversation_id=$1
             and kind='session_task' and state='pending' and payload->>'action'='cleanup'",
        )
        .bind(self.child)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        canterlot_hub::scheduler::Scheduler::new(
            self.pool.clone(),
            canterlot_hub::dispatcher::Dispatcher::channel().0,
            Default::default(),
        )
        .tick(due)
        .await
        .unwrap();
    }

    pub async fn accepted(&self) -> bool {
        sqlx::query_scalar(
            "select accepted_at is not null and archived_at is not null
             from conversations where id=$1",
        )
        .bind(self.child)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    pub async fn child_work(&self) -> ChildWork {
        let commands =
            sqlx::query_as("select id,kind from commands where conversation_id=$1 order by id")
                .bind(self.child)
                .fetch_all(&self.pool)
                .await
                .unwrap();
        let cleanup_jobs = sqlx::query_as(
            "select id,state from scheduled_jobs where conversation_id=$1
             and kind='session_task' and payload->>'action'='cleanup' order by id",
        )
        .bind(self.child)
        .fetch_all(&self.pool)
        .await
        .unwrap();
        ChildWork {
            commands,
            cleanup_jobs,
        }
    }

    pub async fn task_events(&self, task: &Value) -> Vec<Value> {
        sqlx::query_scalar(
            "select payload->'task' from events where kind='plan_task_changed'
             and payload->'task'->>'id'=$1 order by scope_seq",
        )
        .bind(task["id"].as_str().unwrap())
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }
}
