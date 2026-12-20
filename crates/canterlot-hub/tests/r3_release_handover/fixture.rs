use std::time::Duration;

use canterlot_hub::{
    activity::{self, Thresholds},
    config::{ActivityConfig, SchedulerConfig},
    conversations::{self, SubmitMessage},
    delivery::ContentBlock,
    dispatcher::Dispatcher,
    executions,
    model::ExecutionState,
    scheduler::Scheduler,
    session::Registry,
    session_tools::{self, Caller, ToolContext, ToolError},
    testkit,
};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub struct Fixture {
    pub context: ToolContext,
    pub source: Caller,
    pub recipient: Caller,
    pub at: DateTime<Utc>,
}

impl Fixture {
    pub async fn new(pool: PgPool) -> Self {
        let seed = testkit::seed(&pool).await;
        sqlx::query("update machines set availability='available' where id=$1")
            .bind(seed.machine_id)
            .execute(&pool)
            .await
            .unwrap();
        let other = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
        let caller = |conversation_id, execution_id| Caller {
            owner_id: seed.owner_id,
            machine_id: seed.machine_id,
            conversation_id,
            execution_id,
            call_id: Uuid::now_v7(),
        };
        let source = caller(
            seed.conversation_id,
            start(&pool, seed.owner_id, seed.conversation_id).await,
        );
        let recipient = caller(other, start(&pool, seed.owner_id, other).await);
        let at = sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&pool)
            .await
            .unwrap();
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
                routing_queue_horizon: Duration::from_secs(6 * 3600),
                spawn_queue: Default::default(),
                guards: Default::default(),
                dispatcher: None,
                cloud: None,
                registry: Registry::new(Default::default()),
                shutdown: Default::default(),
            },
            source,
            recipient,
            at,
        }
    }

    pub fn pool(&self) -> &PgPool {
        &self.context.pool
    }

    pub async fn child(&self, parent: Caller) -> Uuid {
        let child =
            testkit::seed_conversation(self.pool(), parent.owner_id, parent.machine_id).await;
        sqlx::query("update conversations set parent_conversation_id=$2,spawn_depth=1 where id=$1")
            .bind(child)
            .bind(parent.conversation_id)
            .execute(self.pool())
            .await
            .unwrap();
        child
    }

    pub async fn call(&self, caller: Caller, name: &str, args: Value) -> Result<Value, ToolError> {
        let caller = Caller {
            call_id: Uuid::now_v7(),
            ..caller
        };
        session_tools::call(&self.context, &caller, name, args).await
    }

    pub async fn session_call(
        &self,
        caller: Caller,
        name: &str,
        target: Uuid,
    ) -> Result<Value, ToolError> {
        self.call(caller, name, json!({"session_id": target})).await
    }

    pub async fn refresh(&self, target: Uuid, at: DateTime<Utc>) {
        activity::refresh(
            self.pool(),
            target,
            at,
            &Thresholds::from(&ActivityConfig::default()),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }

    pub async fn pending_target(&self) -> Uuid {
        let target = self.child(self.source).await;
        conversations::submit_message(
            self.pool(),
            SubmitMessage {
                owner_id: self.source.owner_id,
                conversation_id: target,
                key: format!("fixture-{target}"),
                content: vec![ContentBlock::Text {
                    text: "Synthetic work".into(),
                }],
                attachment_ids: vec![],
                retry_of: None,
                received_at: self.at - TimeDelta::hours(1),
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        self.refresh(target, self.at - TimeDelta::hours(1)).await;
        target
    }

    pub async fn subscribe_pending(&self, subscriber: Caller, target: Uuid) {
        let reply = self
            .session_call(subscriber, "sessions.subscribe", target)
            .await
            .unwrap();
        assert_eq!(reply["subscribed"], true);
        let row = self.subscription(subscriber, target).await;
        assert!(row["last_fingerprint"].is_null(), "{row}");
        assert!(row["closed_at"].is_null(), "{row}");
    }

    pub async fn subscription(&self, subscriber: Caller, target: Uuid) -> Value {
        sqlx::query_scalar(
            "select to_jsonb(s) from session_subscriptions s where subscriber_id=$1 and target_id=$2",
        )
        .bind(subscriber.conversation_id)
        .bind(target)
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    pub async fn jobs(&self) -> Vec<(Uuid, Uuid, String)> {
        sqlx::query_as(
            "select conversation_id, (payload->>'target_id')::uuid, state from scheduled_jobs
             where kind='session_task' and payload->>'action'='event' order by 1, 2, 3",
        )
        .fetch_all(self.pool())
        .await
        .unwrap()
    }

    pub async fn deliveries(&self) -> Vec<(Uuid, Uuid, String)> {
        sqlx::query_as(
            "select conversation_id, (origin->>'from')::uuid, origin->'event'->>'state'
             from inputs where origin->'event'->>'kind'='session_result' order by 1, 2, 3",
        )
        .fetch_all(self.pool())
        .await
        .unwrap()
    }

    pub async fn dispatch_results(&self, expected: usize) {
        let scheduler = Scheduler::new(
            self.pool().clone(),
            Dispatcher::channel().0,
            SchedulerConfig::default(),
        );
        let due = self.at + TimeDelta::minutes(1);
        assert_eq!(scheduler.tick(due).await.unwrap().fired, expected);
        assert_eq!(scheduler.tick(due).await.unwrap().fired, 0);
    }
}

pub async fn start(pool: &PgPool, owner: Uuid, conversation: Uuid) -> Uuid {
    let execution = executions::start(pool, owner, conversation, Uuid::now_v7())
        .await
        .unwrap()
        .execution_id;
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, execution, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    execution
}

pub async fn stop(pool: &PgPool, execution: Uuid) {
    for (state, outcome) in [
        (ExecutionState::Stopping, None),
        (ExecutionState::Stopped, Some("user_stop")),
    ] {
        executions::set_state(pool, execution, state, outcome, Uuid::now_v7())
            .await
            .unwrap();
    }
}

pub async fn finish_input(conn: &mut PgConnection, target: Uuid) {
    // Здесь проверяется итог на хабе. Подтверждение последнего ввода задаёт стенд.
    let count = sqlx::query(
        "update inputs set state='accepted' where conversation_id=$1 and state='queued'",
    )
    .bind(target)
    .execute(conn)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(count, 1, "fixture must complete exactly one pending input");
}
