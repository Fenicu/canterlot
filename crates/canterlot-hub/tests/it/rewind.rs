//! «Откатить сюда»: откат разговора к сообщению владельца. Сессия продолжается в новой
//! родной сессии CLI, историю до сообщения хаб отдаёт ей текстом.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::http::Method;
use canterlot_hub::{
    blocks::{self, ExecutionRef, checksum},
    compactions,
    config::SessionToolsConfig,
    deletion,
    delivery::{
        dispatch::{self, DispatchOutcome, GateInputs},
        receipts::{InputReceipt, apply_input_receipt, apply_run_finished},
    },
    events::{self, NewEvent, Scope},
    executions, goals,
    ingest::{Ingest, JournalKind},
    model::ExecutionState,
    outbox,
    session::TestLease,
    session_tools::{self, Caller, ToolContext, settle::SettleConfig},
    side,
    testkit::{self, TestResponse},
    todos,
};
use canterlot_proto::worker::v1::{
    BlockDelta, BlockFinal, BlockStarted, CompactionEvent, ExecutionState as ExecutionStateFact,
    GoalChanged, GoalState as ProtoGoalState, JournalOpened, JournalRecord, JournalRecords,
    RecordBody, TodoItem, TodoStatus, TodoUpdated, record_body::Body,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::cases::{Snapshot, restore, run_cases};
use crate::support::locks::{assert_free, pid, relabel_before_the_lock, waiting_behind};
use crate::support::task9::{Fixture, error_code};

const CAPS: [&str; 7] = [
    "pilot_v1",
    "instructions_v1",
    "session_tools_v1",
    "side_chat_v1",
    "send_now_v1",
    "compact_v1",
    "goals_v1",
];
const PREFACE: &str = "Разговор откатили к одному из сообщений владельца";

/// Записанные события разговора этих видов соответствуют опубликованной схеме.
async fn assert_events_match_schema(pool: &PgPool, conversation: Uuid, kinds: &[&str]) {
    let schema: Value =
        serde_json::from_str(include_str!("../../../../docs/api/events.schema.json")).unwrap();
    for kind in kinds {
        let mut one = schema["$defs"][kind]["properties"]["payload"].clone();
        one["$defs"] = schema["$defs"].clone();
        let validator = jsonschema::validator_for(&one).unwrap();
        let payloads: Vec<Value> =
            sqlx::query_scalar("select payload from events where scope=$1 and kind=$2")
                .bind(format!("conversation:{conversation}"))
                .bind(kind)
                .fetch_all(pool)
                .await
                .unwrap();
        assert!(!payloads.is_empty(), "no {kind} events");
        for payload in payloads {
            assert!(validator.is_valid(&payload), "{kind}: {payload}");
        }
    }
}

/// Ход разговора: ввод, его команда и ответ агента.
#[derive(Clone, Copy)]
struct Turn {
    input: Uuid,
    command: Uuid,
    answer: Uuid,
}

struct Rig {
    f: Fixture,
    id: Uuid,
    _lease: TestLease,
}

fn uuid(value: &Value) -> Uuid {
    value
        .as_str()
        .unwrap_or_else(|| panic!("not an id: {value}"))
        .parse()
        .unwrap()
}

fn reason(response: &TestResponse) -> String {
    response.json::<Value>()["error"]["details"]["reason"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn texts(content: &Value) -> String {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

impl Rig {
    async fn new(pool: PgPool) -> Self {
        let f = Fixture::new(pool).await;
        let lease = f
            .state
            .registry
            .connect_for_tests(f.machine, &CAPS.map(str::to_owned));
        sqlx::query("update machines set availability='available' where id=$1")
            .bind(f.machine)
            .execute(&f.pool)
            .await
            .unwrap();
        let id = f.conversation;
        sqlx::query(
            "update conversations set title='Откат',title_source='user',model='synthetic-small',
               effort='low',permission_mode='bypass' where id=$1",
        )
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
        Self {
            f,
            id,
            _lease: lease,
        }
    }

    /// Сессия с живым исполнением и родной сессией `native`.
    async fn started(pool: PgPool) -> (Self, Uuid) {
        let rig = Self::new(pool).await;
        let execution = executions::start(&rig.f.pool, rig.f.owner, rig.id, Uuid::now_v7())
            .await
            .unwrap()
            .execution_id;
        rig.run(execution, "native-1").await;
        (rig, execution)
    }

    fn pool(&self) -> &PgPool {
        &self.f.pool
    }

    async fn set_state(&self, execution: Uuid, state: ExecutionState, outcome: Option<&str>) {
        executions::set_state(self.pool(), execution, state, outcome, Uuid::now_v7())
            .await
            .unwrap();
    }

    async fn run(&self, execution: Uuid, native: &str) {
        self.set_state(execution, ExecutionState::Starting, None)
            .await;
        self.set_state(execution, ExecutionState::Running, None)
            .await;
        sqlx::query("update executions set native_conversation_id=$2 where id=$1")
            .bind(execution)
            .bind(native)
            .execute(self.pool())
            .await
            .unwrap();
    }

    /// Воркер остановил процесс по команде.
    async fn stopped(&self, execution: Uuid) {
        self.set_state(execution, ExecutionState::Stopping, None)
            .await;
        self.set_state(execution, ExecutionState::Stopped, Some("user_stop"))
            .await;
    }

    /// Последнее исполнение: номер, поколение, состояние, исход.
    async fn latest(&self) -> (Uuid, i64, String, Option<String>) {
        sqlx::query_as(
            "select id,generation,state,outcome from executions where conversation_id=$1
             order by generation desc limit 1",
        )
        .bind(self.id)
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    /// Родная сессия, которую получила команда старта последнего исполнения.
    async fn start_native(&self) -> Value {
        sqlx::query_scalar(
            "select payload->'native_conversation_id' from commands
             where conversation_id=$1 and kind='start_execution'
             order by execution_generation desc limit 1",
        )
        .bind(self.id)
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    async fn say_to(&self, conversation: Uuid, text: &str) -> Uuid {
        let response = self
            .f
            .submit_to(conversation, &Uuid::now_v7().to_string(), text, &[])
            .await;
        assert_eq!(response.status, 201, "{:?}", response.body);
        uuid(&response.json::<Value>()["input_id"])
    }

    async fn say(&self, text: &str) -> Uuid {
        self.say_to(self.id, text).await
    }

    async fn dispatch(&self) -> DispatchOutcome {
        let gate = GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: CAPS.map(str::to_owned).to_vec(),
        };
        dispatch::dispatch_next(self.pool(), self.id, gate, Uuid::now_v7())
            .await
            .unwrap()
    }

    /// Выдача головы очереди: команда и попытка.
    async fn dispatched(&self) -> (Uuid, i32) {
        match self.dispatch().await {
            DispatchOutcome::Dispatched {
                command_id,
                attempt,
                ..
            } => (command_id, attempt),
            other => panic!("not dispatched: {other:?}"),
        }
    }

    async fn receipt(&self, command: Uuid, attempt: i32, receipt: InputReceipt) {
        apply_input_receipt(self.pool(), command, attempt, receipt, Uuid::now_v7())
            .await
            .unwrap();
    }

    async fn finish(&self, execution: Uuid, command: Uuid) {
        apply_run_finished(self.pool(), execution, command, Uuid::now_v7())
            .await
            .unwrap();
    }

    fn execution_ref(&self, execution: Uuid) -> ExecutionRef {
        ExecutionRef {
            execution_id: execution,
            conversation_id: self.id,
            machine_id: self.f.machine,
        }
    }

    /// Блок агента путём приёма журнала: место в ленте даёт событие, как у настоящего.
    async fn block(
        &self,
        execution: Uuid,
        command: Option<Uuid>,
        parent: Option<Uuid>,
        kind: &str,
        text: &str,
    ) -> Uuid {
        let id = Uuid::now_v7();
        let run = self.execution_ref(execution);
        let mut conn = self.pool().begin().await.unwrap();
        blocks::start_block(
            &mut conn,
            &run,
            &BlockStarted {
                block_id: id.to_string(),
                kind: kind.into(),
                agent: if parent.is_some() { "helper" } else { "main" }.into(),
                model: "synthetic-small".into(),
                input_command_id: command.map(|c| c.to_string()).unwrap_or_default(),
                parent_block_id: parent.map(|c| c.to_string()).unwrap_or_default(),
                tool_name: if kind == "tool_call" { "Bash" } else { "" }.into(),
                ..Default::default()
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        blocks::finalize(
            &mut conn,
            &run,
            &BlockFinal {
                block_id: id.to_string(),
                rev: 1,
                text: text.into(),
                checksum: checksum(text),
                ..Default::default()
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
        id
    }

    /// Полный ход: сообщение, выдача, приём, ответ и конец хода.
    async fn turn(&self, execution: Uuid, text: &str, answer: &str) -> Turn {
        let input = self.say(text).await;
        let (command, attempt) = self.dispatched().await;
        self.receipt(command, attempt, InputReceipt::Accepted).await;
        let answer = self
            .block(execution, Some(command), None, "text", answer)
            .await;
        self.finish(execution, command).await;
        Turn {
            input,
            command,
            answer,
        }
    }

    async fn preview_of(&self, conversation: Uuid, input: Uuid) -> TestResponse {
        self.f
            .client
            .send(
                Method::GET,
                &format!("/api/v1/conversations/{conversation}/rewind?at={input}"),
                None,
                None,
            )
            .await
    }

    async fn preview(&self, input: Uuid) -> Value {
        let response = self.preview_of(self.id, input).await;
        assert_eq!(response.status, 200, "{:?}", response.body);
        response.json()
    }

    async fn post_rewind(&self, key: &str, input: Uuid, head: &Value) -> TestResponse {
        self.f
            .client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{}/rewinds", self.id),
                Some(key),
                Some(json!({"input_id": input, "expected_head_seq": head})),
            )
            .await
    }

    async fn rewind(&self, input: Uuid) -> Value {
        let head = self.preview(input).await["head_seq"].clone();
        let response = self
            .post_rewind(&Uuid::now_v7().to_string(), input, &head)
            .await;
        assert_eq!(response.status, 201, "{:?}", response.body);
        response.json()
    }

    async fn rewinds(&self) -> i64 {
        sqlx::query_scalar("select count(*) from conversation_rewinds where conversation_id=$1")
            .bind(self.id)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }

    /// Отказ и предпросмотра, и создания с одной причиной.
    async fn refused(&self, input: Uuid, why: &str) {
        let before = self.rewinds().await;
        let preview = self.preview(input).await;
        assert_eq!(preview["available"], false, "{preview}");
        assert_eq!(preview["unavailable_reason"], why, "{preview}");
        let response = self
            .post_rewind(&Uuid::now_v7().to_string(), input, &preview["head_seq"])
            .await;
        assert_eq!(response.status, 409, "{:?}", response.body);
        assert_eq!(error_code(&response), "invalid_state");
        assert_eq!(reason(&response), why);
        assert_eq!(self.rewinds().await, before, "отказ ничего не пишет");
    }

    async fn undo(&self, rewind: &Value) -> TestResponse {
        self.f
            .client
            .send(
                Method::POST,
                &format!(
                    "/api/v1/conversations/{}/rewinds/{}/undo",
                    self.id,
                    uuid(&rewind["id"])
                ),
                Some(&Uuid::now_v7().to_string()),
                None,
            )
            .await
    }

    async fn state_of(&self, rewind: &Value) -> (String, Option<Uuid>) {
        sqlx::query_as("select state,seeded_execution_id from conversation_rewinds where id=$1")
            .bind(uuid(&rewind["id"]))
            .fetch_one(self.pool())
            .await
            .unwrap()
    }

    async fn payload(&self, command: Uuid) -> Value {
        sqlx::query_scalar("select payload from commands where id=$1")
            .bind(command)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }

    async fn preface(&self, command: Uuid) -> Option<String> {
        self.payload(command).await["rewind_preface"]
            .as_str()
            .map(str::to_owned)
    }

    async fn queue(&self) -> (Value, Value) {
        sqlx::query_as(
            "select pause_reasons,hold_reasons from queue_state where conversation_id=$1",
        )
        .bind(self.id)
        .fetch_one(self.pool())
        .await
        .unwrap()
    }

    async fn stops(&self, execution: Uuid) -> Vec<Value> {
        sqlx::query_scalar(
            "select payload from commands where execution_id=$1 and kind='stop_execution'
             order by created_at,id",
        )
        .bind(execution)
        .fetch_all(self.pool())
        .await
        .unwrap()
    }

    /// Откат живой сессии доведён до новой работающей родной сессии `native`.
    async fn restarted(&self, old: Uuid, native: &str) -> Uuid {
        self.stopped(old).await;
        let (execution, _, state, _) = self.latest().await;
        assert_ne!(execution, old);
        assert_eq!(state, "created");
        assert_eq!(self.start_native().await, Value::Null);
        self.run(execution, native).await;
        execution
    }

    async fn snapshot(&self) -> Value {
        let response = self
            .f
            .client
            .send(
                Method::GET,
                &format!("/api/v1/conversations/{}/snapshot", self.id),
                None,
                None,
            )
            .await;
        assert_eq!(response.status, 200, "{:?}", response.body);
        response.json::<Value>()["data"].clone()
    }

    async fn todo(&self, execution: Uuid, generation: u64, revision: u64, text: &str) {
        self.write_todo(execution, generation, revision, "", text)
            .await;
    }

    async fn todo_lane(&self, execution: Uuid, generation: u64, lane: Uuid, text: &str) {
        self.write_todo(execution, generation, 1, &lane.to_string(), text)
            .await;
    }

    async fn write_todo(
        &self,
        execution: Uuid,
        generation: u64,
        revision: u64,
        lane: &str,
        text: &str,
    ) {
        let mut conn = self.pool().begin().await.unwrap();
        todos::apply(
            &mut conn,
            &self.execution_ref(execution),
            &TodoUpdated {
                execution_id: execution.to_string(),
                generation,
                revision,
                lane_block_id: lane.into(),
                items: vec![TodoItem {
                    text: text.into(),
                    status: TodoStatus::InProgress as i32,
                }],
                omitted: 0,
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }

    async fn write_goal(&self, execution: Uuid, generation: u64, objective: &str) {
        let mut conn = self.pool().begin().await.unwrap();
        goals::apply(
            &mut conn,
            &self.execution_ref(execution),
            &GoalChanged {
                execution_id: execution.to_string(),
                generation,
                goal: Some(ProtoGoalState {
                    objective: objective.into(),
                    status: "active".into(),
                    tokens_used: 0,
                    time_used_seconds: 0,
                    token_budget: None,
                    turns_used: None,
                    updated_at_ms: 1,
                }),
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }

    async fn history(&self, query: &str) -> Vec<Value> {
        let response = self
            .f
            .client
            .send(
                Method::GET,
                &format!("/api/v1/conversations/{}/history{query}", self.id),
                None,
                None,
            )
            .await;
        assert_eq!(response.status, 200, "{:?}", response.body);
        response.json::<Value>()["items"]
            .as_array()
            .unwrap()
            .clone()
    }

    /// Отметка отката на записях ленты по их номерам.
    async fn marks(&self, query: &str) -> std::collections::HashMap<Uuid, Value> {
        self.history(query)
            .await
            .iter()
            .map(|item| (uuid(&item["id"]), item["rewound_by"].clone()))
            .collect()
    }

    fn tools(&self) -> ToolContext {
        ToolContext {
            memory: Default::default(),
            pool: self.f.pool.clone(),
            config: Arc::new(SessionToolsConfig::default()),
            limits: Default::default(),
            settle: SettleConfig {
                idle_quiet: Duration::from_secs(5),
                idle_background_max: Duration::from_secs(15 * 60),
                nudge_enabled: true,
            },
            alarms_enabled: true,
            nudge_enabled: true,
            routing_enabled: true,
            routing_stale: Duration::from_secs(1800),
            routing_queue_horizon: Duration::from_secs(6 * 3600),
            spawn_queue: Default::default(),
            guards: Default::default(),
            dispatcher: None,
            cloud: None,
            registry: canterlot_hub::session::Registry::new(Default::default()),
            shutdown: tokio_util::sync::CancellationToken::new(),
        }
    }

    async fn tool(&self, tool: &str, args: Value) -> Result<Value, session_tools::ToolError> {
        let caller = Caller {
            owner_id: self.f.owner,
            conversation_id: self.id,
            execution_id: Uuid::now_v7(),
            machine_id: self.f.machine,
            call_id: Uuid::now_v7(),
        };
        session_tools::call(&self.tools(), &caller, tool, args).await
    }
}

/// Два хода: «первое» остаётся, «второе» откатывается.
async fn two_turns(pool: PgPool) -> (Rig, Uuid, Turn, Turn) {
    let (rig, execution) = Rig::started(pool).await;
    let first = rig
        .turn(execution, "первое поручение", "первый ответ")
        .await;
    let second = rig
        .turn(execution, "ошибочное поручение", "ошибочный ответ")
        .await;
    (rig, execution, first, second)
}

async fn idle_live_session_restarts_fresh_and_is_seeded(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    let created = rig.rewind(second.input).await;
    assert_eq!(created["state"], "pending");
    assert_eq!(created["input_id"], json!(second.input));
    assert_eq!(created["cut_input_id"], json!(second.input));
    assert_eq!(created["restore_text"], "ошибочное поручение");
    let excerpt = created["excerpt"].as_str().unwrap();
    assert!(excerpt.contains("первое поручение") && excerpt.contains("первый ответ"));
    assert!(!excerpt.contains("ошибочн"), "{excerpt}");

    assert_eq!(
        rig.stops(old).await,
        vec![json!({"force": false, "reason": "rewound"})]
    );
    let (pauses, holds) = rig.queue().await;
    assert_eq!(pauses, json!([]), "остановка отката — не UserStop");
    assert!(holds.to_string().contains("rewind_retiring"), "{holds}");

    let execution = rig.restarted(old, "native-2").await;
    let outcome: String = sqlx::query_scalar("select outcome from executions where id=$1")
        .bind(old)
        .fetch_one(rig.pool())
        .await
        .unwrap();
    assert_eq!(outcome, "rewound");
    let (pauses, holds) = rig.queue().await;
    assert_eq!(pauses, json!([]));
    assert!(!holds.to_string().contains("rewind_retiring"), "{holds}");

    let input = rig.say("новое поручение").await;
    let (command, attempt) = rig.dispatched().await;
    let preface = rig.preface(command).await.expect("preface");
    assert!(preface.starts_with(PREFACE), "{preface}");
    assert!(preface.contains("первый ответ"));
    assert!(!preface.contains("ошибочн"));
    assert_eq!(rig.state_of(&created).await, ("dispatched".into(), None));
    let content: Value = sqlx::query_scalar("select content from inputs where id=$1")
        .bind(input)
        .fetch_one(rig.pool())
        .await
        .unwrap();
    assert_eq!(
        texts(&content),
        "новое поручение",
        "в ленте только слова владельца"
    );

    rig.receipt(command, attempt, InputReceipt::Accepted).await;
    assert_eq!(
        rig.state_of(&created).await,
        ("seeded".into(), Some(execution))
    );
    rig.finish(execution, command).await;
    rig.say("ещё одно").await;
    let (command, _) = rig.dispatched().await;
    assert_eq!(rig.preface(command).await, None);

    // Следующий запуск продолжает засеянную родную сессию.
    sqlx::query("update inputs set state='cancelled' where state='dispatched'")
        .execute(rig.pool())
        .await
        .unwrap();
    rig.stopped(execution).await;
    executions::start(rig.pool(), rig.f.owner, rig.id, Uuid::now_v7())
        .await
        .unwrap();
    assert_eq!(rig.start_native().await, "native-2");
    let kinds: Vec<String> = sqlx::query_scalar(
        "select kind from events where scope=$1 and kind in ('session_rewound','rewind_updated')
         order by scope_seq",
    )
    .bind(format!("conversation:{}", rig.id))
    .fetch_all(rig.pool())
    .await
    .unwrap();
    assert_eq!(
        kinds,
        ["session_rewound", "rewind_updated", "rewind_updated"]
    );
    assert_events_match_schema(rig.pool(), rig.id, &["session_rewound", "rewind_updated"]).await;
}

async fn without_a_live_execution_the_fresh_one_starts_at_once(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.stopped(old).await;
    rig.rewind(second.input).await;
    let (execution, generation, state, _) = rig.latest().await;
    assert_ne!(execution, old);
    assert_eq!((generation, state.as_str()), (2, "created"));
    assert_eq!(rig.start_native().await, Value::Null);
    assert!(rig.stops(old).await.is_empty());
}

async fn a_user_stopped_session_restarts_fresh(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    let stop = rig
        .f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{}/stop", rig.id),
            Some("stop"),
            Some(json!({})),
        )
        .await;
    assert_eq!(stop.status, 200, "{:?}", stop.body);
    rig.stopped(old).await;
    assert!(rig.queue().await.0.to_string().contains("user_stop"));
    rig.rewind(second.input).await;
    assert!(!rig.queue().await.0.to_string().contains("user_stop"));
    let (execution, generation, _, _) = rig.latest().await;
    assert_ne!(execution, old);
    assert_eq!(generation, 2);
    assert_eq!(rig.start_native().await, Value::Null);
}

async fn a_manual_stop_while_retiring_wins_over_the_restart(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.rewind(second.input).await;
    canterlot_hub::delivery::control::request_stop_execution(
        rig.pool(),
        rig.f.owner,
        rig.id,
        false,
        "owner-stop",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    rig.stopped(old).await;
    assert_eq!(rig.latest().await.0, old, "владелец остановил сессию");
    executions::start(rig.pool(), rig.f.owner, rig.id, Uuid::now_v7())
        .await
        .unwrap();
    assert_eq!(rig.start_native().await, Value::Null);
}

async fn the_retiring_execution_gets_no_work(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    sqlx::query("update conversations set harness='claude_code' where id=$1")
        .bind(rig.id)
        .execute(rig.pool())
        .await
        .unwrap();
    rig.rewind(second.input).await;
    let input = rig.say("пока старый гаснет").await;
    canterlot_hub::delivery::control::continue_queue(
        rig.pool(),
        rig.f.owner,
        rig.id,
        "continue",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let outcome = rig.dispatch().await;
    assert!(
        format!("{outcome:?}").contains("RewindRetiring"),
        "{outcome:?}"
    );
    for (path, body) in [
        ("compact".to_owned(), None),
        (
            "goal".to_owned(),
            Some(json!({"action":"set","objective":"доделать"})),
        ),
        (format!("inputs/{input}/send-now"), None),
    ] {
        let response = rig
            .f
            .client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{}/{path}", rig.id),
                Some(&Uuid::now_v7().to_string()),
                body,
            )
            .await;
        assert_eq!(
            reason(&response),
            "rewind_retiring",
            "{path}: {response:?}",
            response = response.body
        );
    }
    let sent: i64 = sqlx::query_scalar(
        "select count(*) from commands where execution_id=$1
         and kind in ('compact_session','goal_command','steer_input')",
    )
    .bind(old)
    .fetch_one(rig.pool())
    .await
    .unwrap();
    assert_eq!(sent, 0);
    let secret = canterlot_hub::secrets::open(
        rig.pool(),
        rig.f.owner,
        rig.id,
        "TOKEN",
        "проверка",
        Uuid::now_v7(),
    )
    .await;
    assert!(
        secret.is_err(),
        "новый секрет, пока старое исполнение гаснет"
    );
}

async fn unsent_work_for_the_old_execution_is_dropped(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    sqlx::query("update conversations set harness='claude_code' where id=$1")
        .bind(rig.id)
        .execute(rig.pool())
        .await
        .unwrap();
    let response = rig
        .f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{}/goal", rig.id),
            Some("goal"),
            Some(json!({"action":"set","objective":"доделать"})),
        )
        .await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    rig.rewind(second.input).await;
    let open: i64 = sqlx::query_scalar(
        "select count(*) from commands where execution_id=$1 and kind='goal_command'
         and delivery_state<>'completed'",
    )
    .bind(old)
    .fetch_one(rig.pool())
    .await
    .unwrap();
    assert_eq!(open, 0, "неотправленная цель старому исполнению не уходит");
}

async fn a_failed_carrier_keeps_the_preface_for_the_next_one(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    let created = rig.rewind(second.input).await;
    let execution = rig.restarted(old, "native-2").await;
    rig.say("отклонённое").await;
    let (command, attempt) = rig.dispatched().await;
    assert!(rig.preface(command).await.is_some());
    rig.receipt(
        command,
        attempt,
        InputReceipt::RejectedBeforeTransmission {
            reason: "attachment_unavailable".into(),
        },
    )
    .await;
    assert_eq!(rig.state_of(&created).await.0, "dispatched");

    let unconfirmed = rig.say("потерявшееся").await;
    let (command, attempt) = rig.dispatched().await;
    assert!(rig.preface(command).await.is_some());
    rig.receipt(command, attempt, InputReceipt::AcceptanceUndetermined)
        .await;
    assert_eq!(rig.state_of(&created).await.0, "dispatched");

    let response = rig
        .f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{}/inputs", rig.id),
            Some("retry"),
            Some(json!({"content":[{"type":"text","text":"потерявшееся"}],"retry_of":unconfirmed})),
        )
        .await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    let (command, attempt) = rig.dispatched().await;
    assert!(
        rig.preface(command).await.is_some(),
        "повтор тоже с историей"
    );
    rig.receipt(command, attempt, InputReceipt::Accepted).await;
    assert_eq!(
        rig.state_of(&created).await,
        ("seeded".into(), Some(execution))
    );
}

async fn a_restart_before_seeding_is_fresh_again(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.rewind(second.input).await;
    let execution = rig.restarted(old, "native-2").await;
    rig.say("без квитанции").await;
    let (command, attempt) = rig.dispatched().await;
    rig.receipt(command, attempt, InputReceipt::AcceptanceUndetermined)
        .await;
    rig.stopped(execution).await;
    executions::start(rig.pool(), rig.f.owner, rig.id, Uuid::now_v7())
        .await
        .unwrap();
    assert_eq!(rig.start_native().await, Value::Null);
    // Позднее доказательство приёма погибшим исполнением новое не засевает.
    let third = rig.latest().await.0;
    rig.receipt(command, attempt, InputReceipt::Accepted).await;
    rig.run(third, "native-3").await;
    canterlot_hub::delivery::control::continue_queue(
        rig.pool(),
        rig.f.owner,
        rig.id,
        "after",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    rig.say("дальше").await;
    sqlx::query("update queue_state set run_slot='free',run_slot_input_id=null,run_slot_attempt=null where conversation_id=$1")
        .bind(rig.id)
        .execute(rig.pool())
        .await
        .unwrap();
    let (command, _) = rig.dispatched().await;
    assert!(rig.preface(command).await.is_some());
}

/// Служебная заметка, не дошедшая до агента до отката, к свежей сессии не едет: она из
/// откаченной части.
async fn notes_from_before_the_rewind_are_not_reattached(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    let note = |text: &str| {
        let request = canterlot_hub::delivery::SubmitInput {
            owner_id: rig.f.owner,
            conversation_id: rig.id,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![canterlot_hub::delivery::ContentBlock::Text { text: text.into() }],
            received_at: chrono::Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: Some(json!({"kind":"event","event":{"kind":"note"}})),
        };
        let pool = rig.pool().clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            canterlot_hub::delivery::submit::submit_service_note_in_tx(&mut tx, &request)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
    };
    note("заметка до отката").await;
    rig.rewind(second.input).await;
    rig.restarted(old, "native-2").await;
    note("заметка после отката").await;
    rig.say("дальше").await;
    let (command, _) = rig.dispatched().await;
    let content = texts(&rig.payload(command).await["content"]);
    assert!(content.contains("заметка после отката"), "{content}");
    assert!(!content.contains("заметка до отката"), "{content}");
}

async fn an_oversized_input_gets_a_trimmed_excerpt(pool: PgPool) {
    let (rig, old) = Rig::started(pool).await;
    let long = format!("{}КОНЕЦ ИСТОРИИ", "строка истории\n".repeat(2_000));
    rig.turn(old, "начало", &long).await;
    let second = rig.turn(old, "лишнее", "лишний ответ").await;
    let created = rig.rewind(second.input).await;
    assert_eq!(created["truncated"], true);
    assert!(created["excerpt_bytes"].as_i64().unwrap() > 40 * 1024);
    rig.restarted(old, "native-2").await;
    let huge = "я".repeat(120_000);
    rig.say(&huge).await;
    let (command, _) = rig.dispatched().await;
    let preface = rig.preface(command).await.unwrap();
    let total = preface.len() + huge.len();
    assert!(
        total <= canterlot_proto::limits::MAX_INPUT_TEXT_BYTES,
        "{total}"
    );
    assert!(preface.starts_with(PREFACE));
    assert!(preface.contains("КОНЕЦ ИСТОРИИ"), "обрезается начало");
    assert!(preface.len() < 25 * 1024);
    let (command, attempt) = (command, 1);
    rig.receipt(command, attempt, InputReceipt::Accepted).await;
    let detail: Value = rig
        .f
        .client
        .send(
            Method::GET,
            &format!(
                "/api/v1/conversations/{}/rewinds/{}",
                rig.id,
                uuid(&created["id"])
            ),
            None,
            None,
        )
        .await
        .json();
    let sent = detail["excerpt"].as_str().unwrap();
    assert!(preface.contains(sent), "показано отправленное");
    assert!(sent.contains("КОНЕЦ ИСТОРИИ"));
    assert_eq!(detail["excerpt_bytes"], sent.len() as i64);
    assert!(detail["excerpt_bytes"].as_i64().unwrap() < 25 * 1024);
    assert_eq!(detail["truncated"], true);
}

async fn undo_before_the_first_dispatch_resumes_the_old_session(pool: PgPool) {
    let (rig, old, first, second) = two_turns(pool).await;
    let created = rig.rewind(second.input).await;
    let fresh = rig.restarted(old, "native-2").await;
    let response = rig.undo(&created).await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    assert_eq!(response.json::<Value>()["state"], "undone");
    assert_eq!(rig.undo(&created).await.status, 200, "повтор отмены");
    assert_eq!(
        rig.stops(fresh).await,
        vec![json!({"force": false, "reason": "rewind_undone"})]
    );
    // Пока свежее исполнение гаснет, ввод ему не уходит: у него нет истории.
    rig.say("после отмены").await;
    let outcome = rig.dispatch().await;
    assert!(
        format!("{outcome:?}").contains("RewindRetiring"),
        "{outcome:?}"
    );
    rig.stopped(fresh).await;
    let (execution, generation, state, _) = rig.latest().await;
    assert_eq!((generation, state.as_str()), (3, "created"));
    assert_eq!(rig.start_native().await, "native-1");
    rig.run(execution, "native-1").await;
    let (command, _) = rig.dispatched().await;
    assert_eq!(rig.preface(command).await, None);
    let marks = rig.marks("").await;
    for id in [first.input, second.input, second.answer] {
        assert_eq!(marks[&id], Value::Null);
    }
}

async fn undo_after_dispatch_is_refused(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    let created = rig.rewind(second.input).await;
    rig.restarted(old, "native-2").await;
    rig.say("уже ушло").await;
    rig.dispatched().await;
    let response = rig.undo(&created).await;
    assert_eq!(response.status, 409, "{:?}", response.body);
    assert_eq!(reason(&response), "rewind_dispatched");
}

async fn the_same_key_returns_the_same_rewind(pool: PgPool) {
    let (rig, _, _, second) = two_turns(pool).await;
    let head = rig.preview(second.input).await["head_seq"].clone();
    let first = rig.post_rewind("once", second.input, &head).await;
    assert_eq!(first.status, 201, "{:?}", first.body);
    let again = rig.post_rewind("once", second.input, &head).await;
    assert_eq!(again.status, 201, "{:?}", again.body);
    assert_eq!(first.json::<Value>()["id"], again.json::<Value>()["id"]);
    let rows: i64 =
        sqlx::query_scalar("select count(*) from conversation_rewinds where conversation_id=$1")
            .bind(rig.id)
            .fetch_one(rig.pool())
            .await
            .unwrap();
    assert_eq!(rows, 1);
    let detail = rig
        .f
        .client
        .send(
            Method::GET,
            &format!(
                "/api/v1/conversations/{}/rewinds/{}",
                rig.id,
                uuid(&first.json::<Value>()["id"])
            ),
            None,
            None,
        )
        .await;
    assert_eq!(detail.status, 200, "{:?}", detail.body);
    assert_eq!(
        detail.json::<Value>()["restore_text"],
        "ошибочное поручение"
    );
    assert!(
        detail.json::<Value>()["excerpt"]
            .as_str()
            .unwrap()
            .contains("первый ответ")
    );
}

async fn the_preview_names_what_will_be_hidden(pool: PgPool) {
    let (rig, old) = Rig::started(pool).await;
    rig.turn(old, "первое", "ответ один").await;
    let second = rig.turn(old, "второе", "ответ два").await;
    let third = rig.turn(old, "третье", "ответ три").await;
    for (command, git) in [
        (
            second.command,
            Some(
                json!({"available":true,"head_before":"","head_after":"","dirty":false,
                "truncated":false,
                "commits":[{"sha":"a1","subject":"Первый коммит"}],
                "files":[{"path":"src/a.rs","status":"M"}]}),
            ),
        ),
        (
            third.command,
            Some(
                json!({"available":true,"head_before":"","head_after":"","dirty":false,
                "truncated":false,
                "commits":[{"sha":"a1","subject":"Первый коммит"},{"sha":"b2","subject":"Второй"}],
                "files":[{"path":"src/a.rs","status":"M"},{"path":"src/b.rs","status":"A"}]}),
            ),
        ),
    ] {
        sqlx::query("insert into runs(input_command_id,execution_id,conversation_id,git) values($1,$2,$3,$4)")
            .bind(command)
            .bind(old)
            .bind(rig.id)
            .bind(git)
            .execute(rig.pool())
            .await
            .unwrap();
    }
    let preview = rig.preview(second.input).await;
    assert_eq!(preview["available"], true, "{preview}");
    assert_eq!(preview["unavailable_reason"], Value::Null);
    assert_eq!(preview["cut_input_id"], json!(second.input));
    assert_eq!(preview["snapped"], false);
    assert_eq!(preview["restore_text"], "второе");
    assert_eq!(preview["restore_attachments"], json!([]));
    assert_eq!(preview["hidden_items"], 4);
    assert_eq!(
        preview["git"],
        json!({"commits":[{"sha":"a1","subject":"Первый коммит"},{"sha":"b2","subject":"Второй"}],
               "files_count":2,"partial":false})
    );
    assert!(preview["excerpt_bytes"].as_i64().unwrap() > 0);
    assert_eq!(preview["truncated"], false);

    let created = rig.rewind(second.input).await;
    assert_eq!(created["git_summary"]["files_count"], 2);
    rig.restarted(old, "native-2").await;
    rig.say("дальше").await;
    let (command, _) = rig.dispatched().await;
    let preface = rig.preface(command).await.unwrap();
    assert!(
        preface.contains("a1") && preface.contains("Второй"),
        "{preface}"
    );
}

/// OpenCode и Pi подписывают основного агента `orchestrator`: его ответы — тоже история.
async fn the_history_keeps_the_answers_of_every_harness(pool: PgPool) {
    let (rig, _, _, second) = two_turns(pool).await;
    sqlx::query("update blocks set agent='orchestrator' where conversation_id=$1")
        .bind(rig.id)
        .execute(rig.pool())
        .await
        .unwrap();
    assert_eq!(rig.preview(second.input).await["hidden_items"], 2);
    let excerpt = rig.rewind(second.input).await["excerpt"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(excerpt.contains("первый ответ"), "{excerpt}");
}

async fn a_run_without_git_facts_makes_the_summary_partial(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    sqlx::query("insert into runs(input_command_id,execution_id,conversation_id) values($1,$2,$3)")
        .bind(second.command)
        .bind(old)
        .bind(rig.id)
        .execute(rig.pool())
        .await
        .unwrap();
    assert_eq!(rig.preview(second.input).await["git"]["partial"], true);
}

async fn attachments_return_only_when_they_belong_here(pool: PgPool) {
    let (rig, old) = Rig::started(pool).await;
    rig.turn(old, "первое", "ответ").await;
    let own = rig.f.ready("свой.txt", "text/plain", b"own").await;
    let response = rig
        .f
        .submit_to(rig.id, "with-files", "смотри файл", &[own])
        .await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    let input = uuid(&response.json::<Value>()["input_id"]);
    let (command, attempt) = rig.dispatched().await;
    rig.receipt(command, attempt, InputReceipt::Accepted).await;
    rig.finish(old, command).await;
    // Пересланное из другой сессии вложение называется, но не прикладывается.
    let elsewhere = rig.f.conversation().await;
    let foreign = rig
        .f
        .ready_in(elsewhere, "чужой.txt", "text/plain", b"foreign")
        .await;
    sqlx::query("update inputs set content=content || $2 where id=$1")
        .bind(input)
        .bind(
            json!([{"type":"attachment","attachment_id":foreign,"name":"чужой.txt",
            "mime":"text/plain","size":7,"sha256":"0".repeat(64),"image":false}]),
        )
        .execute(rig.pool())
        .await
        .unwrap();
    let preview = rig.preview(input).await;
    let restore: Vec<(Value, Value)> = preview["restore_attachments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| (a["name"].clone(), a["owned"].clone()))
        .collect();
    assert_eq!(
        restore,
        vec![
            (json!("свой.txt"), json!(true)),
            (json!("чужой.txt"), json!(false))
        ]
    );
}

async fn one_unresolved_rewind_and_a_stale_head(pool: PgPool) {
    let (rig, _, first, second) = two_turns(pool).await;
    let head = rig.preview(second.input).await["head_seq"].clone();
    let mut conn = rig.pool().acquire().await.unwrap();
    events::append(
        &mut conn,
        NewEvent {
            scope: Scope::Conversation { id: rig.id },
            kind: "queue_resumed",
            conversation_id: Some(rig.id),
            execution_id: None,
            payload: json!({"pause_reasons": []}),
            correlation_id: Uuid::now_v7(),
        },
    )
    .await
    .unwrap();
    drop(conn);
    let stale = rig.post_rewind("stale", second.input, &head).await;
    assert_eq!(stale.status, 409, "{:?}", stale.body);
    assert_eq!(reason(&stale), "rewind_stale");
    rig.rewind(second.input).await;
    rig.refused(first.input, "rewind_unresolved").await;
    rig.refused(second.input, "input_rewound").await;
}

async fn only_a_delivered_owner_message_can_be_rewound(pool: PgPool) {
    let (rig, old) = Rig::started(pool).await;
    rig.turn(old, "первое", "ответ").await;
    // Задание расписания: путь планировщика, а не композера.
    let scheduled = canterlot_hub::db::in_tx(rig.pool(), {
        let (owner, id) = (rig.f.owner, rig.id);
        move |conn| {
            Box::pin(async move {
                canterlot_hub::conversations::submit_message_in_tx(
                    conn,
                    &canterlot_hub::conversations::SubmitMessage {
                        owner_id: owner,
                        conversation_id: id,
                        key: format!("scheduled-input:{}", Uuid::now_v7()),
                        content: vec![canterlot_hub::delivery::ContentBlock::Text {
                            text: "ежедневный отчёт".into(),
                        }],
                        attachment_ids: Vec::new(),
                        retry_of: None,
                        received_at: chrono::Utc::now(),
                    },
                    Uuid::now_v7(),
                )
                .await
            })
        }
    })
    .await
    .unwrap()
    .input_id;
    let (command, attempt) = rig.dispatched().await;
    rig.receipt(command, attempt, InputReceipt::Accepted).await;
    rig.finish(old, command).await;
    rig.refused(scheduled, "not_owner_input").await;

    let queued = rig.say("ещё не ушло").await;
    rig.refused(queued, "not_delivered").await;
    let (command, attempt) = rig.dispatched().await;
    rig.receipt(
        command,
        attempt,
        InputReceipt::ExplicitRejection {
            reason: "no".into(),
        },
    )
    .await;
    rig.refused(queued, "not_delivered").await;

    let other = rig.preview_of(rig.id, Uuid::now_v7()).await;
    assert_eq!(other.status, 404, "{:?}", other.body);
}

async fn session_preconditions_refuse(pool: PgPool) {
    let (rig, old, first, second) = two_turns(pool).await;

    let running = rig.say("идёт ход").await;
    rig.refused(second.input, "queue_not_empty").await;
    let (command, attempt) = rig.dispatched().await;
    rig.receipt(command, attempt, InputReceipt::Accepted).await;
    rig.refused(second.input, "turn_running").await;
    rig.refused(running, "turn_running").await;
    rig.finish(old, command).await;

    sqlx::query("insert into secret_requests(id,conversation_id,owner_id,machine_id,name,purpose,state) values($1,$2,$3,$4,'KEY','x','open')")
        .bind(Uuid::now_v7())
        .bind(rig.id)
        .bind(rig.f.owner)
        .bind(rig.f.machine)
        .execute(rig.pool())
        .await
        .unwrap();
    rig.refused(second.input, "secret_request_open").await;
    sqlx::query("delete from secret_requests where conversation_id=$1")
        .bind(rig.id)
        .execute(rig.pool())
        .await
        .unwrap();

    sqlx::query(
        "insert into background_tasks(conversation_id,execution_id,task_id,generation,
           source_revision,kind,description,state,started_at)
         values($1,$2,'bg',1,1,'bash','сборка','running',clock_timestamp())",
    )
    .bind(rig.id)
    .bind(old)
    .execute(rig.pool())
    .await
    .unwrap();
    rig.refused(second.input, "background_work").await;
    sqlx::query("delete from background_tasks where conversation_id=$1")
        .bind(rig.id)
        .execute(rig.pool())
        .await
        .unwrap();

    let compact = rig
        .f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{}/compact", rig.id),
            Some("compact"),
            None,
        )
        .await;
    assert_eq!(compact.status, 200, "{:?}", compact.body);
    rig.refused(second.input, "compaction_open").await;
    sqlx::query("update commands set delivery_state='completed' where conversation_id=$1 and kind='compact_session'")
        .bind(rig.id)
        .execute(rig.pool())
        .await
        .unwrap();

    sqlx::query(r#"update queue_state set pause_reasons=jsonb_build_array(jsonb_build_object('reason','unconfirmed_delivery','input_id',$2::text)) where conversation_id=$1"#)
        .bind(rig.id)
        .bind(first.input.to_string())
        .execute(rig.pool())
        .await
        .unwrap();
    rig.refused(second.input, "unconfirmed_delivery").await;
    sqlx::query("update queue_state set pause_reasons='[]' where conversation_id=$1")
        .bind(rig.id)
        .execute(rig.pool())
        .await
        .unwrap();

    rig.set_state(old, ExecutionState::OwnerLost, None).await;
    rig.refused(second.input, "not_startable").await;
    sqlx::query("update executions set state='stopped' where id=$1")
        .bind(old)
        .execute(rig.pool())
        .await
        .unwrap();
    sqlx::query("update conversations set worktree=$2 where id=$1")
        .bind(rig.id)
        .bind(json!({"source_workdir":"/tmp/w","path":"/tmp/w","branch":"b","base":"HEAD","state":"removed"}))
        .execute(rig.pool())
        .await
        .unwrap();
    rig.refused(second.input, "not_startable").await;
}

async fn a_side_chat_cannot_be_rewound(pool: PgPool) {
    let (rig, _, _, _) = two_turns(pool).await;
    let created = rig
        .f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{}/side", rig.id),
            None,
            None,
        )
        .await;
    assert_eq!(created.status, 201, "{:?}", created.body);
    let side = uuid(&created.json::<Value>()["conversation_id"]);
    let input = rig.say_to(side, "вопрос").await;
    let preview = rig.preview_of(side, input).await;
    assert_eq!(preview.status, 200, "{:?}", preview.body);
    assert_eq!(preview.json::<Value>()["unavailable_reason"], "side_chat");
}

async fn a_steered_message_cuts_at_its_turn(pool: PgPool) {
    let (rig, old) = Rig::started(pool).await;
    sqlx::query("update conversations set harness='claude_code' where id=$1")
        .bind(rig.id)
        .execute(rig.pool())
        .await
        .unwrap();
    rig.turn(old, "первое", "ответ").await;
    let opening = rig.say("открывает ход").await;
    let (command, attempt) = rig.dispatched().await;
    rig.receipt(command, attempt, InputReceipt::Accepted).await;
    let steered = rig.say("и вот что ещё").await;
    let response = rig
        .f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{}/inputs/{steered}/send-now", rig.id),
            Some("steer"),
            None,
        )
        .await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    let steer = uuid(&response.json::<Value>()["requested"]["steer_command_id"]);
    rig.receipt(steer, 0, InputReceipt::TransmissionStarted)
        .await;
    rig.receipt(steer, 0, InputReceipt::Accepted).await;
    rig.block(old, Some(command), None, "text", "ответ на оба")
        .await;
    rig.finish(old, command).await;

    let preview = rig.preview(steered).await;
    assert_eq!(preview["available"], true, "{preview}");
    assert_eq!(preview["snapped"], true);
    assert_eq!(preview["cut_input_id"], json!(opening));
    assert_eq!(preview["restore_text"], "открывает ход\n\nи вот что ещё");

    // Ход, открытый не владельцем, разрезать по вливанию нельзя.
    sqlx::query("update inputs set owner_authored=false,origin=$2 where id=$1")
        .bind(opening)
        .bind(json!({"kind":"message","from":Uuid::now_v7(),"title":"Другая"}))
        .execute(rig.pool())
        .await
        .unwrap();
    rig.refused(steered, "steer_into_foreign_turn").await;
}

async fn history_marks_rewound_items_everywhere(pool: PgPool) {
    let (rig, old) = Rig::started(pool).await;
    let first = rig.turn(old, "первое", "ответ один").await;
    let second_input = rig.say("второе").await;
    let (command, attempt) = rig.dispatched().await;
    rig.receipt(command, attempt, InputReceipt::Accepted).await;
    let call = rig
        .block(old, Some(command), None, "tool_call", "запуск субагента")
        .await;
    let child = rig
        .block(old, None, Some(call), "text", "из субагента")
        .await;
    rig.finish(old, command).await;
    let created = rig.rewind(second_input).await;
    let rewind = created["id"].clone();
    let marker = uuid(&rewind);
    // Поздняя запись старого исполнения после отметки и поздний ребёнок без хода.
    let late = rig
        .block(old, Some(first.command), None, "text", "поздно")
        .await;
    let late_child = rig.block(old, None, Some(call), "text", "ещё позже").await;
    let execution = rig.restarted(old, "native-2").await;
    let after = rig.turn(execution, "заново", "новый ответ").await;

    let check = |marks: &std::collections::HashMap<Uuid, Value>, page: &str| {
        for (id, value) in marks {
            let hidden = [second_input, call, child, late, late_child].contains(id);
            let expected = if hidden { rewind.clone() } else { Value::Null };
            assert_eq!(value, &expected, "{page}: {id}");
        }
    };
    let tail = rig.marks("").await;
    assert_eq!(tail[&marker], Value::Null);
    assert_eq!(tail[&after.input], Value::Null);
    assert_eq!(tail[&second_input], rewind);
    check(&tail, "tail");
    let items = rig.history("").await;
    let row = items.iter().find(|i| i["id"] == rewind).unwrap();
    assert_eq!(row["kind"], "rewind");
    assert_eq!(row["state"], "seeded");
    assert_eq!(row["input_id"], json!(second_input));
    assert_eq!(row["restore_text_bytes"], "второе".len() as i64);
    assert!(row.get("excerpt").is_none(), "история не едет в ленте");

    let marker_seq: i64 = created["created_seq"].as_str().unwrap().parse().unwrap();
    let before = rig.marks(&format!("?before={marker_seq}&limit=3")).await;
    assert!(before.contains_key(&child));
    check(&before, "before");
    let forward = rig.marks("?after=0&limit=200").await;
    check(&forward, "after");
    check(&rig.marks(&format!("?around={marker_seq}")).await, "around");

    let lane = rig
        .f
        .client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{}/lanes/{call}", rig.id),
            None,
            None,
        )
        .await;
    assert_eq!(lane.status, 200, "{:?}", lane.body);
    let lane: Value = lane.json();
    assert_eq!(lane["root"]["rewound_by"], rewind);
    for item in lane["items"].as_array().unwrap() {
        assert_eq!(item["rewound_by"], rewind, "{item}");
    }

    for (block, expected) in [(late, rewind.clone()), (after.answer, Value::Null)] {
        for kind in ["block_started", "block_final"] {
            let payload: Value = sqlx::query_scalar(
                "select payload from events where scope=$1 and kind=$2 and payload->>'block_id'=$3",
            )
            .bind(format!("conversation:{}", rig.id))
            .bind(kind)
            .bind(block.to_string())
            .fetch_one(rig.pool())
            .await
            .unwrap();
            assert_eq!(payload["rewound_by"], expected, "{kind} {payload}");
        }
    }

    assert_events_match_schema(rig.pool(), rig.id, &["block_started", "block_final"]).await;

    let owner = rig
        .f
        .client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{}/inputs", rig.id),
            None,
            None,
        )
        .await;
    let rows: Vec<(Value, Value)> = owner.json::<Value>()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row["preview"].clone(), row["rewound_by"].clone()))
        .collect();
    assert_eq!(
        rows,
        vec![
            (json!("первое"), Value::Null),
            (json!("второе"), rewind.clone()),
            (json!("заново"), Value::Null),
        ]
    );
}

async fn the_read_model_names_the_hidden_count_and_active_rewind(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    assert_eq!(rig.snapshot().await["detail"]["active_rewind"], Value::Null);

    let created = rig.rewind(second.input).await;
    let rewind = created["id"].clone();
    assert_eq!(created["hidden_items"], 2);
    assert_eq!(
        rig.snapshot().await["detail"]["active_rewind"],
        json!({"id": rewind, "state": "pending"})
    );
    let event: Value = sqlx::query_scalar(
        "select payload from events where conversation_id=$1 and kind='session_rewound'",
    )
    .bind(rig.id)
    .fetch_one(rig.pool())
    .await
    .unwrap();
    assert_eq!(event["hidden_items"], 2);

    let execution = rig.restarted(old, "native-2").await;
    rig.say("новое поручение").await;
    let (command, attempt) = rig.dispatched().await;
    assert_eq!(
        rig.snapshot().await["detail"]["active_rewind"],
        json!({"id": rewind, "state": "dispatched"})
    );
    rig.receipt(command, attempt, InputReceipt::Accepted).await;
    assert_eq!(rig.snapshot().await["detail"]["active_rewind"], Value::Null);
    rig.finish(execution, command).await;
    rig.turn(execution, "следующее", "новый ответ").await;

    // Счёт снят при создании: новые страницы и ходы его не увеличивают.
    let detail = rig
        .f
        .client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{}/rewinds/{}", rig.id, uuid(&rewind)),
            None,
            None,
        )
        .await;
    assert_eq!(detail.status, 200, "{:?}", detail.body);
    assert_eq!(detail.json::<Value>()["hidden_items"], 2);
    let marker = rig
        .history("")
        .await
        .into_iter()
        .find(|item| item["id"] == rewind)
        .unwrap();
    assert_eq!(marker["hidden_items"], 2);
}

async fn undo_clears_the_active_rewind(pool: PgPool) {
    let (rig, _, _, second) = two_turns(pool).await;
    let created = rig.rewind(second.input).await;
    assert!(rig.snapshot().await["detail"]["active_rewind"].is_object());
    assert_eq!(rig.undo(&created).await.status, 200);
    assert_eq!(rig.snapshot().await["detail"]["active_rewind"], Value::Null);
}

async fn todos_and_goals_carry_the_generation_fence_mark(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.claude().await;
    rig.todo(old, 1, 1, "прежний план").await;
    rig.write_goal(old, 1, "прежняя цель").await;
    let before = rig.snapshot().await;
    assert_eq!(before["todos"][0]["rewound_by"], Value::Null);
    assert_eq!(before["goal"]["rewound_by"], Value::Null);

    let created = rig.rewind(second.input).await;
    let rewind = created["id"].clone();
    let fenced = rig.snapshot().await;
    assert_eq!(fenced["todos"][0]["rewound_by"], rewind);
    assert_eq!(fenced["goal"]["rewound_by"], rewind);
    rig.todo(old, 1, 2, "поздний план").await;
    rig.write_goal(old, 1, "поздняя цель").await;
    for kind in ["todo_updated", "goal_changed"] {
        let payload: Value = sqlx::query_scalar(
            "select payload from events where scope=$1 and kind=$2 order by scope_seq desc limit 1",
        )
        .bind(format!("conversation:{}", rig.id))
        .bind(kind)
        .fetch_one(rig.pool())
        .await
        .unwrap();
        let goal = payload["goal"].clone();
        assert_eq!(
            if kind == "goal_changed" {
                &goal["rewound_by"]
            } else {
                &payload["rewound_by"]
            },
            &rewind,
            "{kind}: {payload}"
        );
    }

    let fresh = rig.restarted(old, "native-2").await;
    rig.todo(fresh, 2, 1, "новый план").await;
    rig.write_goal(fresh, 2, "новая цель").await;
    let current = rig.snapshot().await;
    assert_eq!(current["todos"][0]["rewound_by"], Value::Null);
    assert_eq!(current["goal"]["rewound_by"], Value::Null);
    assert_events_match_schema(
        rig.pool(),
        rig.id,
        &["session_rewound", "todo_updated", "goal_changed"],
    )
    .await;
}

async fn undo_removes_the_todo_and_goal_marks(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.claude().await;
    rig.todo(old, 1, 1, "прежний план").await;
    rig.write_goal(old, 1, "прежняя цель").await;
    let created = rig.rewind(second.input).await;
    assert_eq!(
        rig.snapshot().await["todos"][0]["rewound_by"],
        created["id"]
    );
    assert_eq!(rig.undo(&created).await.status, 200);
    let restored = rig.snapshot().await;
    assert_eq!(restored["todos"][0]["rewound_by"], Value::Null);
    assert_eq!(restored["goal"]["rewound_by"], Value::Null);
    rig.todo(old, 1, 2, "снова текущий").await;
    let payload: Value = sqlx::query_scalar(
        "select payload from events where scope=$1 and kind='todo_updated' order by scope_seq desc limit 1",
    )
    .bind(format!("conversation:{}", rig.id))
    .fetch_one(rig.pool())
    .await
    .unwrap();
    assert_eq!(payload["rewound_by"], Value::Null);
}

async fn the_oldest_covering_rewind_keeps_the_todo_mark(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.claude().await;
    rig.todo(old, 1, 1, "план до первого отката").await;
    let earlier = rig.rewind(second.input).await;
    let fresh = rig.restarted(old, "native-2").await;
    let third = rig.turn(fresh, "третье", "ответ три").await;
    // Отдельная дорожка, чтобы свежий список не заменил прежний.
    rig.todo_lane(fresh, 2, Uuid::from_u128(2), "план после первого отката")
        .await;
    let later = rig.rewind(third.input).await;
    let mark = |snapshot: &Value, text: &str| {
        snapshot["todos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|list| list["items"][0]["text"] == text)
            .unwrap_or_else(|| panic!("no list {text}: {snapshot}"))["rewound_by"]
            .clone()
    };
    let pending = rig.snapshot().await;
    assert_eq!(mark(&pending, "план до первого отката"), earlier["id"]);
    assert_eq!(mark(&pending, "план после первого отката"), later["id"]);
    assert_eq!(rig.undo(&later).await.status, 200);
    let restored = rig.snapshot().await;
    assert_eq!(mark(&restored, "план до первого отката"), earlier["id"]);
    assert_eq!(mark(&restored, "план после первого отката"), Value::Null);
}

async fn the_newest_rewind_covers_and_an_undone_one_unmarks(pool: PgPool) {
    let (rig, old, first, second) = two_turns(pool).await;
    let earlier = rig.rewind(second.input).await;
    let execution = rig.restarted(old, "native-2").await;
    let third = rig.turn(execution, "третье", "ответ три").await;
    let later = rig.rewind(first.input).await;
    let marks = rig.marks("").await;
    for id in [first.input, second.input, third.input, uuid(&earlier["id"])] {
        assert_eq!(marks[&id], later["id"], "{id}");
    }
    assert!(!later["excerpt"].as_str().unwrap().contains("поручение"));
    assert_eq!(rig.undo(&later).await.status, 200);
    let marks = rig.marks("").await;
    assert_eq!(marks[&first.input], Value::Null);
    assert_eq!(marks[&third.input], Value::Null);
    assert_eq!(marks[&second.input], earlier["id"]);
}

async fn a_second_rewind_excludes_the_first_rewound_part(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.rewind(second.input).await;
    let execution = rig.restarted(old, "native-2").await;
    rig.turn(execution, "заново", "новый ответ").await;
    let fourth = rig.turn(execution, "четвёртое", "ответ четыре").await;
    let created = rig.rewind(fourth.input).await;
    let excerpt = created["excerpt"].as_str().unwrap();
    assert!(excerpt.contains("первый ответ") && excerpt.contains("новый ответ"));
    assert!(!excerpt.contains("ошибочн"), "{excerpt}");
}

async fn agents_cannot_read_rewound_content(pool: PgPool) {
    let (rig, old) = Rig::started(pool).await;
    let first = rig.turn(old, "первое про фиалку", "фиалка видна").await;
    let second = rig
        .turn(old, "второе про крокодила", "крокодил спрятан")
        .await;
    for (command, at) in [(first.command, 1), (second.command, 2)] {
        sqlx::query(
            "insert into runs(input_command_id,execution_id,conversation_id,started_at,tests)
             values($1,$2,$3,to_timestamp($4),'[]')",
        )
        .bind(command)
        .bind(old)
        .bind(rig.id)
        .bind(at as f64)
        .execute(rig.pool())
        .await
        .unwrap();
    }
    rig.rewind(second.input).await;

    let inspect = rig
        .tool(
            "sessions.inspect",
            json!({"session_id": rig.id, "messages": 20}),
        )
        .await
        .unwrap();
    let seen = inspect["messages"].to_string();
    assert!(seen.contains("фиалка видна"), "{seen}");
    assert!(!seen.contains("крокодил"), "{seen}");
    let started = inspect["last_run"]["started_at"].as_str().unwrap();
    assert!(
        started.starts_with("1970-01-01T00:00:01"),
        "последний ход — не откаченный: {started}"
    );
    let direct = rig
        .tool(
            "sessions.inspect",
            json!({"session_id": rig.id, "block_id": second.answer}),
        )
        .await;
    assert!(direct.is_err(), "{direct:?}");

    let found = rig
        .tool("history.search", json!({"query": "крокодил"}))
        .await
        .unwrap();
    assert!(!found.to_string().contains("спрятан"), "{found}");
    assert!(found["hits"].as_array().unwrap().is_empty(), "{found}");
    let kept = rig
        .tool("history.search", json!({"query": "фиалка"}))
        .await
        .unwrap();
    assert!(!kept["hits"].as_array().unwrap().is_empty(), "{kept}");

    let owner = rig
        .f
        .client
        .send(
            Method::POST,
            "/api/v1/search",
            None,
            Some(json!({"q": "крокодил"})),
        )
        .await;
    assert_eq!(owner.status, 200, "{:?}", owner.body);
    let hits = owner.json::<Value>()["hits"].as_array().unwrap().clone();
    assert_eq!(hits.len(), 2, "{hits:?}");
    assert!(
        hits.iter().all(|hit| hit["rewound_by"].is_string()),
        "{hits:?}"
    );
}

async fn branches_skip_the_rewound_part(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.rewind(second.input).await;
    let execution = rig.restarted(old, "native-2").await;
    let third = rig.turn(execution, "третье", "ответ три").await;
    let preview = |input: Uuid| {
        let path = format!("/api/v1/conversations/{}/branch?at={input}", rig.id);
        let client = &rig.f.client;
        async move { client.send(Method::GET, &path, None, None).await }
    };
    let branch = preview(third.input).await;
    assert_eq!(branch.status, 200, "{:?}", branch.body);
    let excerpt = branch.json::<Value>()["excerpt"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(excerpt.contains("первый ответ"), "{excerpt}");
    assert!(!excerpt.contains("ошибочн"), "{excerpt}");
    let anchor = preview(second.input).await;
    assert_eq!(anchor.status, 409, "{:?}", anchor.body);
    assert_eq!(reason(&anchor), "branch_input_rewound");
}

async fn side_chats_wait_for_the_seeding(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    let created = rig.rewind(second.input).await;
    let response = rig
        .f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{}/side", rig.id),
            None,
            None,
        )
        .await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    let side_id = uuid(&response.json::<Value>()["conversation_id"]);
    rig.say_to(side_id, "что делает сессия?").await;
    let starts = || async {
        sqlx::query_scalar::<_, Value>(
            "select payload from commands where conversation_id=$1 and kind='start_execution'",
        )
        .bind(side_id)
        .fetch_all(rig.pool())
        .await
        .unwrap()
    };
    assert!(starts().await.is_empty(), "старт копии ждёт");
    side::sweep(rig.pool(), chrono::Utc::now()).await.unwrap();
    assert!(starts().await.is_empty(), "обход тоже ждёт");
    let manual = executions::start(rig.pool(), rig.f.owner, side_id, Uuid::now_v7()).await;
    assert!(manual.is_err(), "ручной старт копии ждёт: {manual:?}");

    let execution = rig.restarted(old, "native-2").await;
    side::sweep(rig.pool(), chrono::Utc::now()).await.unwrap();
    assert!(starts().await.is_empty(), "новая сессия ещё без истории");
    rig.turn(execution, "заново", "новый ответ").await;
    assert_eq!(rig.state_of(&created).await.0, "seeded");
    side::sweep(rig.pool(), chrono::Utc::now()).await.unwrap();
    let started = starts().await;
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["fork_from_native"], "native-2");
}

async fn the_side_preface_skips_the_rewound_part(pool: PgPool) {
    let (rig, old) = Rig::started(pool).await;
    rig.turn(old, "первое", "ответ один").await;
    let response = rig
        .f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{}/side", rig.id),
            None,
            None,
        )
        .await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    let side_id = uuid(&response.json::<Value>()["conversation_id"]);
    sqlx::query("update conversations set side_boundary='{\"seq\":0}' where id=$1")
        .bind(side_id)
        .execute(rig.pool())
        .await
        .unwrap();
    let second = rig
        .turn(old, "ошибочное поручение", "ошибочный ответ")
        .await;
    rig.rewind(second.input).await;
    let mut conn = rig.pool().acquire().await.unwrap();
    let preface = side::compose_preface(&mut conn, side_id)
        .await
        .unwrap()
        .unwrap();
    assert!(preface.contains("ответ один"), "{preface}");
    assert!(!preface.contains("ошибочн"), "{preface}");
}

#[tokio::test]
async fn rewind_restart_table() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        idle_live_session_restarts_fresh_and_is_seeded,
        without_a_live_execution_the_fresh_one_starts_at_once,
        a_user_stopped_session_restarts_fresh,
        a_manual_stop_while_retiring_wins_over_the_restart,
        the_retiring_execution_gets_no_work,
        unsent_work_for_the_old_execution_is_dropped,
        a_failed_carrier_keeps_the_preface_for_the_next_one,
        a_restart_before_seeding_is_fresh_again,
        notes_from_before_the_rewind_are_not_reattached,
        an_oversized_input_gets_a_trimmed_excerpt,
        undo_before_the_first_dispatch_resumes_the_old_session,
        undo_after_dispatch_is_refused,
    );
}

#[tokio::test]
async fn rewind_api_table() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        the_same_key_returns_the_same_rewind,
        the_preview_names_what_will_be_hidden,
        the_history_keeps_the_answers_of_every_harness,
        a_run_without_git_facts_makes_the_summary_partial,
        attachments_return_only_when_they_belong_here,
        one_unresolved_rewind_and_a_stale_head,
        only_a_delivered_owner_message_can_be_rewound,
        session_preconditions_refuse,
        a_side_chat_cannot_be_rewound,
        a_steered_message_cuts_at_its_turn,
    );
}

#[tokio::test]
async fn rewind_reading_table() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        history_marks_rewound_items_everywhere,
        the_read_model_names_the_hidden_count_and_active_rewind,
        undo_clears_the_active_rewind,
        todos_and_goals_carry_the_generation_fence_mark,
        undo_removes_the_todo_and_goal_marks,
        the_oldest_covering_rewind_keeps_the_todo_mark,
        the_newest_rewind_covers_and_an_undone_one_unmarks,
        a_second_rewind_excludes_the_first_rewound_part,
        agents_cannot_read_rewound_content,
        branches_skip_the_rewound_part,
        side_chats_wait_for_the_seeding,
        the_side_preface_skips_the_rewound_part,
    );
}

impl Rig {
    async fn claude(&self) {
        sqlx::query("update conversations set harness='claude_code' where id=$1")
            .bind(self.id)
            .execute(self.pool())
            .await
            .unwrap();
    }

    async fn control(&self, path: &str, body: Option<Value>) -> TestResponse {
        self.f
            .client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{}/{path}", self.id),
                Some(&Uuid::now_v7().to_string()),
                body,
            )
            .await
    }

    async fn goal(&self) -> TestResponse {
        self.control("goal", Some(json!({"action":"set","objective":"доделать"})))
            .await
    }
}

/// Команда последнего вида разговора.
async fn command_of_kind(pool: &PgPool, conversation: Uuid, kind: &str) -> Uuid {
    sqlx::query_scalar(
        "select id from commands where conversation_id=$1 and kind=$2
         order by created_at desc,id desc limit 1",
    )
    .bind(conversation)
    .bind(kind)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Захват команды отправкой, как это делает outbox перед передачей воркеру.
async fn claim(pool: &PgPool, command: Uuid) -> Option<outbox::Claim> {
    let row: outbox::CommandRow = sqlx::query_as("select * from commands where id=$1")
        .bind(command)
        .fetch_one(pool)
        .await
        .unwrap();
    outbox::claim_for_send(pool, &row).await.unwrap()
}

async fn delivery_state(pool: &PgPool, command: Uuid) -> String {
    sqlx::query_scalar("select delivery_state from commands where id=$1")
        .bind(command)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn a_command_in_transport_refuses_the_rewind(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.claude().await;
    assert_eq!(rig.goal().await.status, 200);
    let goal = command_of_kind(rig.pool(), rig.id, "goal_command").await;
    assert!(claim(rig.pool(), goal).await.is_some());
    rig.refused(second.input, "command_in_flight").await;

    // Машина сохранила команду: она всё ещё может начать ход.
    sqlx::query("update commands set delivery_state='stored_on_machine' where id=$1")
        .bind(goal)
        .execute(rig.pool())
        .await
        .unwrap();
    rig.refused(second.input, "command_in_flight").await;

    // Снимок цели не называет команду: он мог прийти и до того, как агент её получил.
    let mut conn = rig.pool().acquire().await.unwrap();
    goals::apply(
        &mut conn,
        &rig.execution_ref(old),
        &GoalChanged {
            execution_id: old.to_string(),
            generation: 1,
            goal: None,
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    drop(conn);
    assert_eq!(delivery_state(rig.pool(), goal).await, "stored_on_machine");
    rig.refused(second.input, "command_in_flight").await;

    // Процесс остановлен: начать ход команде уже не в ком.
    rig.stopped(old).await;
    rig.rewind(second.input).await;
}

async fn model_work_is_not_handed_to_a_fenced_execution(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.claude().await;
    rig.rewind(second.input).await;
    // Команда, поставленная мимо проверок: захват отправки сверяет забор сам.
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,
           kind,payload,delivery_state)
         values($1,$2,$3,$4,1,'goal_command','{\"action\":\"clear\"}','pending')",
    )
    .bind(command)
    .bind(rig.f.machine)
    .bind(rig.id)
    .bind(old)
    .execute(rig.pool())
    .await
    .unwrap();
    assert!(claim(rig.pool(), command).await.is_none());
    assert_eq!(delivery_state(rig.pool(), command).await, "completed");
}

async fn the_unseeded_fresh_session_takes_no_model_work(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.claude().await;
    rig.rewind(second.input).await;
    let execution = rig.restarted(old, "native-2").await;
    for response in [rig.goal().await, rig.control("compact", None).await] {
        assert_eq!(reason(&response), "rewind_unseeded", "{:?}", response.body);
    }
    let sent: i64 = sqlx::query_scalar(
        "select count(*) from commands where execution_id=$1
         and kind in ('goal_command','compact_session')",
    )
    .bind(execution)
    .fetch_one(rig.pool())
    .await
    .unwrap();
    assert_eq!(sent, 0);
    rig.turn(execution, "заново", "новый ответ").await;
    assert_eq!(rig.goal().await.status, 200, "после засева цель доступна");
}

#[tokio::test]
async fn rewind_commands_table() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        a_command_in_transport_refuses_the_rewind,
        model_work_is_not_handed_to_a_fenced_execution,
        the_unseeded_fresh_session_takes_no_model_work,
    );
}

impl Rig {
    async fn side(&self) -> Uuid {
        let response = self
            .f
            .client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{}/side", self.id),
                None,
                None,
            )
            .await;
        assert_eq!(response.status, 201, "{:?}", response.body);
        uuid(&response.json::<Value>()["conversation_id"])
    }

    async fn feed_seq(&self, input: Uuid) -> i64 {
        sqlx::query_scalar("select feed_seq from inputs where id=$1")
            .bind(input)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }
}

async fn holds_of(pool: &PgPool, conversation: Uuid) -> String {
    sqlx::query_scalar("select hold_reasons::text from queue_state where conversation_id=$1")
        .bind(conversation)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Номер серверного процесса транзакции: по нему проба отличает ожидание запроса под
/// проверкой от любого другого ожидания в той же базе.
async fn backend_pid(tx: &mut sqlx::Transaction<'static, sqlx::Postgres>) -> i32 {
    sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut **tx)
        .await
        .unwrap()
}

/// Ждёт сигнала: другая сторона либо закончила, либо встала на замок, который держит
/// транзакция `holder` (её `backend_pid`). Чужое ожидание в базе (фоновая работа хаба,
/// другой замок) сигналом не считается: иначе случай, который ждёт «не встанет», видит
/// «встало» раньше, чем запрос дошёл до конца.
async fn finished_or_blocked(pool: &PgPool, done: &AtomicBool, holder: i32) {
    for _ in 0..200_000 {
        if done.load(Ordering::SeqCst) {
            return;
        }
        let blocked: bool = sqlx::query_scalar(
            "select exists(select 1 from pg_stat_activity
              where datname=current_database() and wait_event_type='Lock'
                and pid<>$1 and $1 = any(pg_blocking_pids(pid)))",
        )
        .bind(holder)
        .fetch_one(pool)
        .await
        .unwrap();
        if blocked {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("neither finished nor blocked");
}

/// Транзакция, которая держит замки отката и уже записала его строку, но не зафиксирована.
async fn uncommitted_rewind(
    rig: &Rig,
    from_seq: i64,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = rig.pool().begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(rig.id)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("select id from conversations where id=$1 for no key update")
        .bind(rig.id)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "insert into conversation_rewinds
           (id,conversation_id,input_id,cut_input_id,from_seq,fence_generation,excerpt,
            restore_text,state,created_seq)
         select $1,$2,$3,$3,$4,max(generation),'','','pending',1000000
           from executions where conversation_id=$2",
    )
    .bind(Uuid::now_v7())
    .bind(rig.id)
    .bind(Uuid::now_v7())
    .bind(from_seq)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx
}

async fn side_chats_keep_their_history_and_never_fork_the_fenced_one(pool: PgPool) {
    let (rig, old, _, _) = two_turns(pool).await;
    // Копия, которая успела поговорить до отката.
    let side_id = rig.side().await;
    let first = executions::start(rig.pool(), rig.f.owner, side_id, Uuid::now_v7())
        .await
        .unwrap()
        .execution_id;
    sqlx::query(
        "update executions set native_conversation_id='side-native',state='stopped' where id=$1",
    )
    .bind(first)
    .execute(rig.pool())
    .await
    .unwrap();
    testkit::seed_recorded_turn(rig.pool(), side_id).await;
    let third = rig.turn(old, "третье поручение", "третий ответ").await;
    rig.rewind(third.input).await;
    let execution = rig.restarted(old, "native-2").await;
    rig.turn(execution, "заново", "новый ответ").await;
    executions::start(rig.pool(), rig.f.owner, side_id, Uuid::now_v7())
        .await
        .unwrap();
    let payload: Value = sqlx::query_scalar(
        "select payload from commands where conversation_id=$1 and kind='start_execution'
         order by execution_generation desc limit 1",
    )
    .bind(side_id)
    .fetch_one(rig.pool())
    .await
    .unwrap();
    assert_eq!(payload["native_conversation_id"], "side-native");
    assert_eq!(payload["fork_from_native"], "native-2");
}

/// Старт, созданный до отката, уходит как есть: копия унаследует прежнюю историю.
async fn a_side_start_made_before_the_rewind_keeps_its_fork(pool: PgPool) {
    let (rig, _, _, second) = two_turns(pool).await;
    let side_id = rig.side().await;
    rig.say_to(side_id, "вопрос").await;
    let start = command_of_kind(rig.pool(), side_id, "start_execution").await;
    rig.rewind(second.input).await;
    let claimed = claim(rig.pool(), start)
        .await
        .expect("старт до отката не ждёт");
    assert_eq!(claimed.row.payload["fork_from_native"], "native-1");
}

/// Старт копии, переданный машине, откату не мешает: он создан раньше отката.
async fn a_copy_start_in_transport_does_not_block_the_rewind(pool: PgPool) {
    let (rig, _, _, second) = two_turns(pool).await;
    let side_id = rig.side().await;
    rig.say_to(side_id, "вопрос").await;
    let start = command_of_kind(rig.pool(), side_id, "start_execution").await;
    assert!(claim(rig.pool(), start).await.is_some());
    sqlx::query("update commands set delivery_state='stored_on_machine' where id=$1")
        .bind(start)
        .execute(rig.pool())
        .await
        .unwrap();
    rig.rewind(second.input).await;
}

/// Откат ещё не зафиксирован: старт копии его не видит и не ждёт. Он создан раньше отката, а
/// форк прежний и непустой.
async fn a_side_start_racing_an_uncommitted_rewind_forks_the_old_session(pool: PgPool) {
    let (rig, _, _, second) = two_turns(pool).await;
    let side_id = rig.side().await;
    let mut rewind = uncommitted_rewind(&rig, rig.feed_seq(second.input).await).await;
    let rewind_pid = backend_pid(&mut rewind).await;
    let done = AtomicBool::new(false);
    let submit = async {
        canterlot_hub::conversations::submit_message_with_device(
            rig.pool(),
            canterlot_hub::conversations::SubmitMessage {
                owner_id: rig.f.owner,
                conversation_id: side_id,
                key: "side-race".into(),
                content: vec![canterlot_hub::delivery::ContentBlock::Text {
                    text: "вопрос".into(),
                }],
                attachment_ids: Vec::new(),
                retry_of: None,
                received_at: chrono::Utc::now(),
            },
            Uuid::now_v7(),
            None,
        )
        .await
        .unwrap();
        done.store(true, Ordering::SeqCst);
    };
    let release = async {
        finished_or_blocked(rig.pool(), &done, rewind_pid).await;
        let finished = done.load(Ordering::SeqCst);
        rewind.commit().await.unwrap();
        finished
    };
    let ((), finished) = tokio::join!(submit, release);
    assert!(finished, "старт копии не ждёт откат родителя");
    let start = command_of_kind(rig.pool(), side_id, "start_execution").await;
    assert_eq!(rig.payload(start).await["fork_from_native"], "native-1");
}

/// «Ветка отсюда», начатая до фиксации отката, создана раньше него; следующая — отказывает.
async fn a_branch_racing_an_uncommitted_rewind_is_created_before_it(pool: PgPool) {
    let (rig, _, _, second) = two_turns(pool).await;
    sqlx::query("update machines set worktree_root='/data/worktrees' where id=$1")
        .bind(rig.f.machine)
        .execute(rig.pool())
        .await
        .unwrap();
    let mut rewind = uncommitted_rewind(&rig, rig.feed_seq(second.input).await).await;
    let rewind_pid = backend_pid(&mut rewind).await;
    let done = AtomicBool::new(false);
    let branch =
        |key: &'static str| {
            let (rig, input) = (&rig, second.input);
            async move {
                rig.f
                .client
                .send(
                    Method::POST,
                    "/api/v1/conversations",
                    Some(key),
                    Some(json!({"machine_id":rig.f.machine,"harness":"synthetic","workdir":"/tmp/w",
                        "model":"synthetic-small","effort":"low","permission_mode":"bypass",
                        "start":true,
                        "branch_from":{"conversation_id":rig.id,"input_id":input,"text":"иначе"}})),
                )
                .await
            }
        };
    let create = async {
        let response = branch("branch-race").await;
        done.store(true, Ordering::SeqCst);
        response
    };
    let release = async {
        finished_or_blocked(rig.pool(), &done, rewind_pid).await;
        let finished = done.load(Ordering::SeqCst);
        rewind.commit().await.unwrap();
        finished
    };
    let (response, finished) = tokio::join!(create, release);
    assert!(finished, "ветка не ждёт откат источника");
    assert_eq!(response.status, 201, "{:?}", response.body);
    let after = branch("branch-after").await;
    assert_eq!(after.status, 409, "{:?}", after.body);
    assert_eq!(reason(&after), "branch_input_rewound");
}

/// Свежая сессия засеяла откат, а своей записи не сообщила: форкать копии нечего, и без
/// форка она не запускается.
async fn a_copy_waits_while_the_parent_has_no_session_to_fork(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    let side_id = rig.side().await;
    let rewind = rig.rewind(second.input).await;
    rig.stopped(old).await;
    let (fresh, ..) = rig.latest().await;
    rig.set_state(fresh, ExecutionState::Starting, None).await;
    rig.set_state(fresh, ExecutionState::Running, None).await;
    rig.turn(fresh, "заново", "новый ответ").await;
    assert_eq!(rig.state_of(&rewind).await.0, "seeded");

    rig.say_to(side_id, "вопрос").await;
    let forks = || async {
        sqlx::query_scalar::<_, Value>(
            "select payload->'fork_from_native' from commands
             where conversation_id=$1 and kind='start_execution'",
        )
        .bind(side_id)
        .fetch_all(rig.pool())
        .await
        .unwrap()
    };
    assert_eq!(forks().await, Vec::<Value>::new());
    assert!(
        holds_of(rig.pool(), side_id)
            .await
            .contains("side_parent_busy")
    );
    side::sweep(rig.pool(), chrono::Utc::now()).await.unwrap();
    assert_eq!(forks().await, Vec::<Value>::new());

    sqlx::query("update executions set native_conversation_id='native-late' where id=$1")
        .bind(fresh)
        .execute(rig.pool())
        .await
        .unwrap();
    side::sweep(rig.pool(), chrono::Utc::now()).await.unwrap();
    assert_eq!(forks().await, vec![json!("native-late")]);
}

/// Откат фиксируется между проверкой сообщения и чтением истории: ветка либо несёт историю до
/// отката, либо отказывает, но не берёт урезанную.
async fn a_branch_never_takes_a_history_cut_after_its_check(pool: PgPool) {
    let (rig, _, first, second) = two_turns(pool).await;
    sqlx::query("update machines set worktree_root='/data/worktrees' where id=$1")
        .bind(rig.f.machine)
        .execute(rig.pool())
        .await
        .unwrap();
    // Проверка сообщения блоков не читает, а история читает: она встаёт на замке таблицы.
    let mut rewind = uncommitted_rewind(&rig, rig.feed_seq(first.input).await).await;
    let rewind_pid = backend_pid(&mut rewind).await;
    sqlx::query("lock table blocks in access exclusive mode")
        .execute(&mut *rewind)
        .await
        .unwrap();
    let done = AtomicBool::new(false);
    let create = async {
        let response = rig
            .f
            .client
            .send(
                Method::POST,
                "/api/v1/conversations",
                Some("branch-between"),
                Some(json!({"machine_id":rig.f.machine,"harness":"synthetic","workdir":"/tmp/w",
                    "model":"synthetic-small","effort":"low","permission_mode":"bypass","start":true,
                    "branch_from":{"conversation_id":rig.id,"input_id":second.input,"text":"иначе"}})),
            )
            .await;
        done.store(true, Ordering::SeqCst);
        response
    };
    let release = async {
        finished_or_blocked(rig.pool(), &done, rewind_pid).await;
        let waited = !done.load(Ordering::SeqCst);
        rewind.commit().await.unwrap();
        waited
    };
    let (response, waited) = tokio::join!(create, release);
    assert!(waited, "чтение истории должно было встать");
    assert_eq!(response.status, 409, "{:?}", response.body);
    assert_eq!(reason(&response), "branch_input_rewound");
}

#[tokio::test]
async fn rewind_concurrency_branch_history() {
    a_branch_never_takes_a_history_cut_after_its_check(canterlot_hub::testkit::db().await).await;
}

#[tokio::test]
async fn rewind_side_table() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        side_chats_keep_their_history_and_never_fork_the_fenced_one,
        a_side_start_made_before_the_rewind_keeps_its_fork,
        a_copy_start_in_transport_does_not_block_the_rewind,
        a_copy_waits_while_the_parent_has_no_session_to_fork,
    );
}

#[tokio::test]
async fn rewind_concurrency_side() {
    a_side_start_racing_an_uncommitted_rewind_forks_the_old_session(
        canterlot_hub::testkit::db().await,
    )
    .await;
}

#[tokio::test]
async fn rewind_concurrency_branch() {
    a_branch_racing_an_uncommitted_rewind_is_created_before_it(canterlot_hub::testkit::db().await)
        .await;
}

impl Rig {
    async fn title(&self) -> String {
        sqlx::query_scalar("select title from conversations where id=$1")
            .bind(self.id)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }
}

async fn the_title_taken_from_a_rewound_message_is_recomputed(pool: PgPool) {
    let (rig, old) = Rig::started(pool).await;
    sqlx::query("update conversations set title='',title_source='auto' where id=$1")
        .bind(rig.id)
        .execute(rig.pool())
        .await
        .unwrap();
    let first = rig.turn(old, "секретный замысел", "ответ").await;
    rig.turn(old, "дальше", "ещё ответ").await;
    assert_eq!(rig.title().await, "секретный замысел");
    let created = rig.rewind(first.input).await;
    assert_eq!(rig.title().await, "Новая сессия");
    assert_eq!(rig.undo(&created).await.status, 200);
    assert_eq!(rig.title().await, "секретный замысел");

    sqlx::query("update conversations set title='Своё имя',title_source='user' where id=$1")
        .bind(rig.id)
        .execute(rig.pool())
        .await
        .unwrap();
    let execution = rig.latest().await.0;
    rig.stopped(execution).await;
    rig.rewind(first.input).await;
    assert_eq!(rig.title().await, "Своё имя");
}

async fn todos_of_fenced_executions_do_not_reach_the_agent(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    sqlx::query(
        "insert into agent_todos(conversation_id,lane_block_id,generation,source_revision,revision,
           items,omitted,updated_at)
         values($1,null,1,1,1,'[{\"text\":\"крокодилья задача\",\"status\":\"in_progress\"}]',0,
                clock_timestamp()-interval '1 day')",
    )
    .bind(rig.id)
    .execute(rig.pool())
    .await
    .unwrap();
    for command in [second.command; 1] {
        sqlx::query("insert into runs(input_command_id,execution_id,conversation_id,finished_at) values($1,$2,$3,clock_timestamp())")
            .bind(command)
            .bind(old)
            .bind(rig.id)
            .execute(rig.pool())
            .await
            .unwrap();
    }
    for _ in 0..3 {
        let command = Uuid::now_v7();
        sqlx::query("insert into commands(id,machine_id,conversation_id,execution_id,kind,payload,delivery_state) values($1,$2,$3,$4,'deliver_input','{}','completed')")
            .bind(command)
            .bind(rig.f.machine)
            .bind(rig.id)
            .bind(old)
            .execute(rig.pool())
            .await
            .unwrap();
        sqlx::query("insert into runs(input_command_id,execution_id,conversation_id,finished_at) values($1,$2,$3,clock_timestamp())")
            .bind(command)
            .bind(old)
            .bind(rig.id)
            .execute(rig.pool())
            .await
            .unwrap();
    }
    rig.rewind(second.input).await;
    let side_id = rig.side().await;
    let mut conn = rig.pool().acquire().await.unwrap();
    let preface = side::compose_preface(&mut conn, side_id)
        .await
        .unwrap()
        .unwrap();
    assert!(!preface.contains("крокодилья"), "{preface}");
    let reminder = canterlot_hub::reminders::todo::take_in_tx(&mut conn, rig.id)
        .await
        .unwrap();
    assert!(reminder.is_none(), "{reminder:?}");
    // Свежая сессия записала свой список: он снова виден.
    sqlx::query("update agent_todos set generation=2,revision=2,items='[{\"text\":\"новая задача\",\"status\":\"in_progress\"}]' where conversation_id=$1")
        .bind(rig.id)
        .execute(&mut *conn)
        .await
        .unwrap();
    let preface = side::compose_preface(&mut conn, side_id)
        .await
        .unwrap()
        .unwrap();
    assert!(preface.contains("новая задача"), "{preface}");
}

impl Rig {
    /// Сессия с автоматическим названием, взятым из первого сообщения.
    async fn titled(pool: PgPool) -> (Self, Turn) {
        let (rig, old) = Rig::started(pool).await;
        sqlx::query("update conversations set title='',title_source='auto' where id=$1")
            .bind(rig.id)
            .execute(rig.pool())
            .await
            .unwrap();
        let first = rig.turn(old, "первое сообщение", "ответ").await;
        assert_eq!(rig.title().await, "первое сообщение");
        (rig, first)
    }

    async fn rename(&self, title: &str) {
        let response = self
            .f
            .client
            .send(
                Method::PATCH,
                &format!("/api/v1/conversations/{}", self.id),
                Some(&Uuid::now_v7().to_string()),
                Some(json!({"title": title})),
            )
            .await;
        assert_eq!(response.status, 200, "{:?}", response.body);
    }
}

/// Запасное название держится, только пока видимых сообщений владельца нет.
async fn the_first_message_after_a_rewind_names_the_session(pool: PgPool) {
    let (rig, first) = Rig::titled(pool).await;
    let rewind = rig.rewind(first.input).await;
    assert_eq!(rig.title().await, "Новая сессия");
    rig.say("новое начало разговора").await;
    assert_eq!(rig.title().await, "новое начало разговора");
    rig.say("и ещё одно").await;
    assert_eq!(rig.title().await, "новое начало разговора");
    assert_eq!(rig.undo(&rewind).await.status, 200);
    assert_eq!(rig.title().await, "первое сообщение");
}

/// Одно вложение названия не даёт: его даст первое сообщение с текстом.
async fn an_attachment_only_message_does_not_name_the_session(pool: PgPool) {
    let (rig, first) = Rig::titled(pool).await;
    rig.rewind(first.input).await;
    let file = rig.f.ready("файл.txt", "text/plain", b"own").await;
    let response = rig.f.submit_to(rig.id, "only-file", "", &[file]).await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    assert_eq!(rig.title().await, "Новая сессия");
    rig.say("новое начало разговора").await;
    assert_eq!(rig.title().await, "новое начало разговора");
}

async fn a_rename_wins_over_the_rewind_title(pool: PgPool) {
    let (rig, first) = Rig::titled(pool).await;
    let rewind = rig.rewind(first.input).await;
    rig.rename("Моё название").await;
    rig.say("новое начало разговора").await;
    assert_eq!(rig.title().await, "Моё название");
    assert_eq!(rig.undo(&rewind).await.status, 200);
    assert_eq!(rig.title().await, "Моё название");
}

/// Переименование, не зафиксированное к началу отмены.
async fn an_undo_waits_for_a_rename_and_keeps_it(pool: PgPool) {
    let (rig, first) = Rig::titled(pool).await;
    let rewind = rig.rewind(first.input).await;
    let mut rename = rig.pool().begin().await.unwrap();
    let rename_pid = backend_pid(&mut rename).await;
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(rig.id)
        .execute(&mut *rename)
        .await
        .unwrap();
    sqlx::query("update conversations set title='Моё название',title_source='user' where id=$1")
        .bind(rig.id)
        .execute(&mut *rename)
        .await
        .unwrap();
    let done = AtomicBool::new(false);
    let undo = async {
        let response = rig.undo(&rewind).await;
        done.store(true, Ordering::SeqCst);
        response
    };
    let release = async {
        finished_or_blocked(rig.pool(), &done, rename_pid).await;
        rename.commit().await.unwrap();
    };
    let (response, ()) = tokio::join!(undo, release);
    assert_eq!(response.status, 200, "{:?}", response.body);
    assert_eq!(rig.title().await, "Моё название");
}

/// Переход секрета держит строку разговора и потом пишет своё событие: отмена берёт строку
/// раньше своего, иначе они замыкаются.
async fn undo_takes_the_conversation_row_before_its_event(pool: PgPool) {
    let (rig, first) = Rig::titled(pool).await;
    let rewind = rig.rewind(first.input).await;
    let mut secret = rig.pool().begin().await.unwrap();
    let secret_pid = backend_pid(&mut secret).await;
    sqlx::query("select id from conversations where id=$1 for no key update")
        .bind(rig.id)
        .execute(&mut *secret)
        .await
        .unwrap();
    let done = AtomicBool::new(false);
    let undo = async {
        let response = rig.undo(&rewind).await;
        done.store(true, Ordering::SeqCst);
        response
    };
    let transition = async {
        finished_or_blocked(rig.pool(), &done, secret_pid).await;
        // Отмена повторяет транзакцию после взаимной блокировки, поэтому проверяется причина:
        // пока она ждёт строку, счётчик событий свободен.
        sqlx::query("select scope from scope_counters where scope=$1 for update nowait")
            .bind(format!("conversation:{}", rig.id))
            .fetch_one(rig.pool())
            .await
            .expect("the waiting undo holds no event counter");
        append_to(&mut secret, rig.id).await?;
        secret.commit().await
    };
    let (response, transition) = tokio::join!(undo, transition);
    transition.expect("the secret transition must not deadlock");
    assert_eq!(response.status, 200, "{:?}", response.body);
    assert_eq!(rig.title().await, "первое сообщение");
}

/// То же для конца отгороженного исполнения: следующий запуск меняет строку разговора.
async fn a_terminal_fact_takes_the_conversation_row_before_its_events(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.rewind(second.input).await;
    sqlx::query("update conversations set pending_settings='{\"effort\":\"high\"}' where id=$1")
        .bind(rig.id)
        .execute(rig.pool())
        .await
        .unwrap();
    rig.set_state(old, ExecutionState::Stopping, None).await;
    let mut secret = rig.pool().begin().await.unwrap();
    let secret_pid = backend_pid(&mut secret).await;
    sqlx::query("select id from conversations where id=$1 for no key update")
        .bind(rig.id)
        .execute(&mut *secret)
        .await
        .unwrap();
    let done = AtomicBool::new(false);
    let stopped = async {
        let result = executions::set_state(
            rig.pool(),
            old,
            ExecutionState::Stopped,
            Some("user_stop"),
            Uuid::now_v7(),
        )
        .await;
        done.store(true, Ordering::SeqCst);
        result
    };
    let transition = async {
        finished_or_blocked(rig.pool(), &done, secret_pid).await;
        append_to(&mut secret, rig.id).await?;
        secret.commit().await
    };
    let (stopped, transition) = tokio::join!(stopped, transition);
    transition.expect("the secret transition must not deadlock");
    stopped.expect("the terminal transition must not deadlock");
    assert_eq!(rig.latest().await.1, 2);
}

async fn append_to(
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    conversation: Uuid,
) -> Result<(), sqlx::Error> {
    events::append(
        tx,
        NewEvent {
            scope: Scope::Conversation { id: conversation },
            kind: "secret_request_changed",
            conversation_id: Some(conversation),
            execution_id: None,
            payload: json!({}),
            correlation_id: Uuid::now_v7(),
        },
    )
    .await
    .map(|_| ())
}

#[tokio::test]
async fn rewind_metadata_table() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        the_title_taken_from_a_rewound_message_is_recomputed,
        todos_of_fenced_executions_do_not_reach_the_agent,
        the_first_message_after_a_rewind_names_the_session,
        an_attachment_only_message_does_not_name_the_session,
        a_rename_wins_over_the_rewind_title,
        an_undo_waits_for_a_rename_and_keeps_it,
        undo_takes_the_conversation_row_before_its_event,
        a_terminal_fact_takes_the_conversation_row_before_its_events,
    );
}

async fn note_for(rig: &Rig, text: String) -> Uuid {
    let mut tx = rig.pool().begin().await.unwrap();
    let note = canterlot_hub::delivery::submit::submit_service_note_in_tx(
        &mut tx,
        &canterlot_hub::delivery::SubmitInput {
            owner_id: rig.f.owner,
            conversation_id: rig.id,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![canterlot_hub::delivery::ContentBlock::Text { text }],
            received_at: chrono::Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: Some(json!({"kind":"event","event":{"kind":"note"}})),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    note.input_id
}

async fn notes_that_do_not_fit_beside_the_history_wait(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.rewind(second.input).await;
    let execution = rig.restarted(old, "native-2").await;
    let short = note_for(&rig, "короткая заметка".into()).await;
    let long = note_for(&rig, "д".repeat(131_000)).await;
    rig.say("дальше").await;
    let (command, attempt) = rig.dispatched().await;
    let payload = rig.payload(command).await;
    assert!(payload["rewind_preface"].is_string());
    assert!(texts(&payload["content"]).contains("короткая заметка"));
    assert!(!texts(&payload["content"]).contains("ддд"));
    let pool = rig.pool().clone();
    let attached = |id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<Uuid>>("select note_attached_to from inputs where id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert!(attached(short).await.is_some());
    assert_eq!(attached(long).await, None, "не поместившаяся ждёт");
    rig.receipt(command, attempt, InputReceipt::Accepted).await;
    rig.finish(execution, command).await;
    rig.say("ещё").await;
    let (command, _) = rig.dispatched().await;
    assert!(texts(&rig.payload(command).await["content"]).contains("ддд"));
}

/// Засев прошёл, приставки больше нет, а отложенная заметка всё ещё не должна выталкивать ввод
/// за пределы протокола: ни при выдаче, ни при «Отправить сейчас».
async fn deferred_notes_wait_for_a_later_carrier_that_fits(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    // «Отправить сейчас» есть не у всякого харнесса.
    rig.claude().await;
    rig.rewind(second.input).await;
    let execution = rig.restarted(old, "native-2").await;
    let long = note_for(&rig, "д".repeat(131_000)).await;
    rig.turn(execution, "дальше", "ответ").await;

    let large = "ж".repeat(20_000);
    rig.say(&large).await;
    let (command, attempt) = rig.dispatched().await;
    let payload = rig.payload(command).await;
    assert!(payload["rewind_preface"].is_null());
    assert!(!texts(&payload["content"]).contains("ддд"));
    rig.receipt(command, attempt, InputReceipt::Accepted).await;

    let steered = rig.say(&large).await;
    let response = rig
        .control(&format!("inputs/{steered}/send-now"), None)
        .await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    let steer = uuid(&response.json::<Value>()["requested"]["steer_command_id"]);
    assert!(!texts(&rig.payload(steer).await["content"]).contains("ддд"));
    rig.receipt(steer, 0, InputReceipt::TransmissionStarted)
        .await;
    rig.receipt(steer, 0, InputReceipt::Accepted).await;
    rig.finish(execution, command).await;

    let attached: Option<Uuid> =
        sqlx::query_scalar("select note_attached_to from inputs where id=$1")
            .bind(long)
            .fetch_one(rig.pool())
            .await
            .unwrap();
    assert_eq!(attached, None, "заметка всё ещё ждёт");
    rig.say("ок").await;
    let (command, _) = rig.dispatched().await;
    assert!(texts(&rig.payload(command).await["content"]).contains("ддд"));
}

/// Заметка, переставшая помещаться, не остаётся в тексте повторной выдачи.
async fn a_redispatched_carrier_is_rebuilt_from_scratch(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.rewind(second.input).await;
    let execution = rig.restarted(old, "native-2").await;
    rig.turn(execution, "заново", "ответ").await;
    let note = note_for(&rig, "короткая заметка".into()).await;
    rig.say("дальше").await;
    let (command, attempt) = rig.dispatched().await;
    assert!(texts(&rig.payload(command).await["content"]).contains("короткая заметка"));
    rig.receipt(
        command,
        attempt,
        // Эта причина удержания не ставит.
        InputReceipt::DispatchDeferred {
            reason: "capability_missing".into(),
        },
    )
    .await;
    sqlx::query("update inputs set content=$2 where id=$1")
        .bind(note)
        .bind(json!([{"type":"text","text":"д".repeat(140_000)}]))
        .execute(rig.pool())
        .await
        .unwrap();
    let (command, _) = rig.dispatched().await;
    assert_eq!(texts(&rig.payload(command).await["content"]), "дальше");
}

async fn an_input_that_cannot_fit_is_held_visibly_and_editable(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.rewind(second.input).await;
    rig.restarted(old, "native-2").await;
    let input = rig.say("дальше").await;
    // Приём резервирует место под приставку: переполнение подставляется в базу.
    for sql in [
        "update inputs set content=$2 where id=$1",
        "update commands set payload=jsonb_set(payload,'{content}',$2)
          where id=(select command_id from inputs where id=$1)",
    ] {
        sqlx::query(sql)
            .bind(input)
            .bind(json!([{"type":"text","text":"я".repeat(131_000)}]))
            .execute(rig.pool())
            .await
            .unwrap();
    }
    let outcome = rig.dispatch().await;
    assert!(
        matches!(outcome, DispatchOutcome::Blocked(_)),
        "{outcome:?}"
    );
    let holds = holds_of(rig.pool(), rig.id).await;
    assert!(holds.contains("rewind_preface_too_large"), "{holds}");
    assert!(holds.contains(&input.to_string()), "{holds}");
    let edit = rig
        .f
        .client
        .send(
            Method::PATCH,
            &format!("/api/v1/conversations/{}/inputs/{input}", rig.id),
            Some("shorter"),
            Some(json!({"text":"короче","expected_revision":1})),
        )
        .await;
    assert_eq!(edit.status, 200, "{:?}", edit.body);
    rig.dispatched().await;
    assert!(
        !holds_of(rig.pool(), rig.id)
            .await
            .contains("rewind_preface_too_large")
    );
}

#[tokio::test]
async fn rewind_envelope_table() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        notes_that_do_not_fit_beside_the_history_wait,
        an_input_that_cannot_fit_is_held_visibly_and_editable,
        deferred_notes_wait_for_a_later_carrier_that_fits,
        a_redispatched_carrier_is_rebuilt_from_scratch,
    );
}

async fn late_updates_of_rewound_items_are_marked(pool: PgPool) {
    let (rig, old, first, second) = two_turns(pool).await;
    let request = Uuid::now_v7();
    let compaction = Uuid::now_v7();
    let append = |kind: &'static str, payload: Value| {
        let (pool, id) = (rig.pool().clone(), rig.id);
        async move {
            let mut conn = pool.acquire().await.unwrap();
            events::append(
                &mut conn,
                NewEvent {
                    scope: Scope::Conversation { id },
                    kind,
                    conversation_id: Some(id),
                    execution_id: None,
                    payload,
                    correlation_id: Uuid::now_v7(),
                },
            )
            .await
            .unwrap()
        }
    };
    let seq = append(
        "compaction_started",
        json!({"id":compaction,"trigger":"auto"}),
    )
    .await
    .scope_seq;
    sqlx::query("insert into compactions(id,conversation_id,execution_id,trigger,created_seq) values($1,$2,$3,'auto',$4)")
        .bind(compaction)
        .bind(rig.id)
        .bind(old)
        .bind(seq)
        .execute(rig.pool())
        .await
        .unwrap();
    sqlx::query("update compactions set finished_at=clock_timestamp(),ok=true where id=$1")
        .bind(compaction)
        .execute(rig.pool())
        .await
        .unwrap();
    sqlx::query("insert into requests(id,conversation_id,execution_id,generation,kind,native_request_id,state,request_payload,created_seq) values($1,$2,$3,1,'question','n1','decision_applied','{}',$4)")
        .bind(request)
        .bind(rig.id)
        .bind(old)
        .bind(seq)
        .execute(rig.pool())
        .await
        .unwrap();
    let rewind = rig.rewind(second.input).await["id"].clone();

    for (kind, payload) in [
        ("block_media_attached", json!({"block_id":second.answer})),
        ("block_file_attached", json!({"block_id":second.answer})),
        ("request_closed", json!({"request_id":request})),
        ("request_decided", json!({"request_id":request})),
        ("compaction_finished", json!({"id":compaction})),
    ] {
        let stored = append(kind, payload).await;
        assert_eq!(stored.payload["rewound_by"], rewind, "{kind}");
    }
    let visible = append("block_media_attached", json!({"block_id":first.answer})).await;
    assert_eq!(visible.payload.get("rewound_by"), None);

    // Поздний потоковый блок старого исполнения: помечены и старт, и дельты.
    let block = Uuid::now_v7();
    let run = rig.execution_ref(old);
    let mut conn = rig.pool().begin().await.unwrap();
    blocks::start_block(
        &mut conn,
        &run,
        &BlockStarted {
            block_id: block.to_string(),
            kind: "text".into(),
            agent: "main".into(),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    blocks::apply_delta(
        &mut conn,
        &run,
        &BlockDelta {
            block_id: block.to_string(),
            base_rev: 0,
            rev: 1,
            append: "поздняя дельта".into(),
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    conn.commit().await.unwrap();
    for kind in ["block_started", "block_delta"] {
        let payload: Value = sqlx::query_scalar(
            "select payload from events where scope=$1 and kind=$2 and payload->>'block_id'=$3",
        )
        .bind(format!("conversation:{}", rig.id))
        .bind(kind)
        .bind(block.to_string())
        .fetch_one(rig.pool())
        .await
        .unwrap();
        assert_eq!(payload["rewound_by"], rewind, "{kind}");
    }
    assert_events_match_schema(rig.pool(), rig.id, &["block_delta"]).await;
}

async fn assert_event_marked(rig: &Rig, kind: &str, rewind: &Value) {
    let payload: Value = sqlx::query_scalar(
        "select payload from events where scope=$1 and kind=$2 order by scope_seq desc limit 1",
    )
    .bind(format!("conversation:{}", rig.id))
    .bind(kind)
    .fetch_one(rig.pool())
    .await
    .unwrap();
    assert_eq!(&payload["rewound_by"], rewind, "{kind}: {payload}");
}

/// Финиш сжатия без старта получает место в ленте после своего события.
async fn a_late_compaction_finish_is_marked(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    let rewind = rig.rewind(second.input).await["id"].clone();
    // Поздний старт прежнего CLI и финиш без старта.
    for (started, kind) in [(true, "compaction_started"), (false, "compaction_finished")] {
        let mut conn = rig.pool().begin().await.unwrap();
        compactions::apply_event(
            &mut conn,
            &rig.execution_ref(old),
            &CompactionEvent {
                id: Uuid::now_v7().to_string(),
                execution_id: old.to_string(),
                started,
                ok: true,
                ..Default::default()
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
        assert_event_marked(&rig, kind, &rewind).await;
    }
}

/// Предложение настройки от гаснущего исполнения, пришедшее после отката.
async fn a_late_settings_proposal_is_marked(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    let rewind = rig.rewind(second.input).await["id"].clone();
    let caller = Caller {
        owner_id: rig.f.owner,
        conversation_id: rig.id,
        execution_id: old,
        machine_id: rig.f.machine,
        call_id: Uuid::now_v7(),
    };
    session_tools::call(
        &rig.tools(),
        &caller,
        "settings.propose_whitelist",
        json!({"entries":[{"harness":"claude_code","model":"haiku"}],"reason":"x","base_revision":0}),
    )
    .await
    .unwrap();
    assert_event_marked(&rig, "request_opened", &rewind).await;
}

#[tokio::test]
async fn rewind_events_table() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        late_updates_of_rewound_items_are_marked,
        a_late_compaction_finish_is_marked,
        a_late_settings_proposal_is_marked,
    );
}

async fn a_replay_does_not_change_the_author(pool: PgPool) {
    let (rig, _) = Rig::started(pool).await;
    let message = canterlot_hub::conversations::SubmitMessage {
        owner_id: rig.f.owner,
        conversation_id: rig.id,
        key: "scheduled-input:replayed".into(),
        content: vec![canterlot_hub::delivery::ContentBlock::Text {
            text: "по расписанию".into(),
        }],
        attachment_ids: Vec::new(),
        retry_of: None,
        received_at: chrono::Utc::now(),
    };
    let mut tx = rig.pool().begin().await.unwrap();
    let input =
        canterlot_hub::conversations::submit_message_in_tx(&mut tx, &message, Uuid::now_v7())
            .await
            .unwrap()
            .input_id;
    tx.commit().await.unwrap();
    canterlot_hub::conversations::submit_message_with_device(
        rig.pool(),
        message,
        Uuid::now_v7(),
        None,
    )
    .await
    .unwrap();
    let owners: bool = sqlx::query_scalar("select owner_authored from inputs where id=$1")
        .bind(input)
        .fetch_one(rig.pool())
        .await
        .unwrap();
    assert!(!owners);
}

#[tokio::test]
async fn a_replayed_scheduled_input_keeps_its_author() {
    a_replay_does_not_change_the_author(canterlot_hub::testkit::db().await).await;
}

/// Под замком очереди откат не ждёт строку провайдера: разбор лимитов берёт её раньше
/// очереди, и ожидание в обратном порядке было бы взаимной блокировкой.
async fn a_restart_never_waits_for_the_provider_row(pool: PgPool) {
    let (rig, old, _, second) = two_turns(pool).await;
    rig.rewind(second.input).await;
    rig.set_state(old, ExecutionState::Stopping, None).await;
    let mut limits = rig.pool().begin().await.unwrap();
    sqlx::query("insert into provider_limits(provider,account) values('claude','owner') on conflict do nothing")
        .execute(rig.pool())
        .await
        .unwrap();
    sqlx::query("select provider from provider_limits where provider='claude' for update")
        .execute(&mut *limits)
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(30),
        rig.set_state(old, ExecutionState::Stopped, Some("user_stop")),
    )
    .await
    .expect("the transition must not wait for the provider row");
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(rig.id)
        .execute(&mut *limits)
        .await
        .unwrap();
    limits.commit().await.unwrap();
    assert_eq!(rig.latest().await.0, old, "запуск отложен");
    canterlot_hub::rewinds::run_deferred_restarts(rig.pool())
        .await
        .unwrap();
    let (execution, generation, state, _) = rig.latest().await;
    assert_ne!(execution, old);
    assert_eq!((generation, state.as_str()), (2, "created"));
    assert_eq!(rig.start_native().await, Value::Null);
}

#[tokio::test]
async fn rewind_restart_does_not_wait_for_the_provider() {
    a_restart_never_waits_for_the_provider_row(canterlot_hub::testkit::db().await).await;
}

/// Корзина берёт строки по возрастанию: пока она ждёт строку родителя, строку копии не
/// держит. Очередь копии к этому моменту уже у неё: очереди идут раньше строк.
#[tokio::test]
async fn parent_trash_takes_copy_rows_after_the_parent_row() {
    let (rig, execution) = Rig::started(canterlot_hub::testkit::db().await).await;
    rig.turn(execution, "первое", "ответ").await;
    let side_id = rig.side().await;
    rig.stopped(execution).await;
    let mut blocker = rig.pool().begin().await.unwrap();
    sqlx::query("select id from conversations where id=$1 for no key update")
        .bind(rig.id)
        .execute(&mut *blocker)
        .await
        .unwrap();
    let holder = pid(&mut blocker).await;
    let trash = deletion::trash(rig.pool(), rig.f.owner, rig.id, "trash", Uuid::now_v7());
    let probe = async {
        waiting_behind(rig.pool(), holder, 1).await;
        assert_free(
            &mut blocker,
            "select id from conversations where id=$1 for no key update nowait",
            side_id,
        )
        .await;
        blocker.commit().await.unwrap();
    };
    let (trashed, ()) = tokio::join!(trash, probe);
    trashed.unwrap();
}

/// Строку пары прямо сейчас создаёт другая транзакция: вставка своей ждала бы под замком
/// очереди.
#[tokio::test]
async fn a_restart_never_waits_for_a_provider_row_being_created() {
    let (rig, old, _, second) = two_turns(canterlot_hub::testkit::db().await).await;
    rig.rewind(second.input).await;
    rig.set_state(old, ExecutionState::Stopping, None).await;
    sqlx::query("delete from provider_limits")
        .execute(rig.pool())
        .await
        .unwrap();
    let mut limits = rig.pool().begin().await.unwrap();
    sqlx::query("insert into provider_limits(provider,account) values('claude','owner')")
        .execute(&mut *limits)
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(30),
        rig.set_state(old, ExecutionState::Stopped, Some("user_stop")),
    )
    .await
    .expect("the transition must not wait for the provider row");
    limits.commit().await.unwrap();
    assert_eq!(rig.latest().await.0, old, "запуск отложен");
    canterlot_hub::rewinds::run_deferred_restarts(rig.pool())
        .await
        .unwrap();
    assert_eq!(rig.latest().await.1, 2);
}

/// Отложенный запуск ждёт занятую строку провайдера, а доставка остальных разговоров идёт.
#[tokio::test]
async fn a_contended_restart_does_not_delay_other_conversations() {
    let (rig, old, _, second) = two_turns(canterlot_hub::testkit::db().await).await;
    // Своя машина с потоком данных: доставке диспетчера нужна доступность по реестру.
    let machine = Uuid::now_v7();
    sqlx::query(
        "insert into machines(id,owner_id,name,availability,capabilities)
         values($1,$2,'other','available','{pilot_v1}')",
    )
    .bind(machine)
    .bind(rig.f.owner)
    .execute(rig.pool())
    .await
    .unwrap();
    testkit::seed_catalog(rig.pool(), machine).await;
    let _session = testkit::fake_session(&rig.f.state.registry, machine, &CAPS, true);
    let other = testkit::seed_conversation(rig.pool(), rig.f.owner, machine).await;
    sqlx::query(
        "update conversations set harness='codex',model='synthetic-small',effort='low',
           permission_mode='bypass' where id=$1",
    )
    .bind(other)
    .execute(rig.pool())
    .await
    .unwrap();
    let running = executions::start(rig.pool(), rig.f.owner, other, Uuid::now_v7())
        .await
        .unwrap()
        .execution_id;
    rig.run(running, "other-native").await;
    let input = rig.say_to(other, "вопрос").await;

    rig.rewind(second.input).await;
    rig.set_state(old, ExecutionState::Stopping, None).await;
    let mut limits = rig.pool().begin().await.unwrap();
    sqlx::query("select provider from provider_limits where provider='claude' for update")
        .execute(&mut *limits)
        .await
        .unwrap();
    rig.set_state(old, ExecutionState::Stopped, Some("user_stop"))
        .await;

    let (dispatcher, triggers) = canterlot_hub::dispatcher::Dispatcher::channel();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let service = tokio::spawn(canterlot_hub::dispatcher::run(
        rig.pool().clone(),
        rig.f.state.registry.clone(),
        triggers,
        Default::default(),
        stopped,
    ));
    dispatcher.trigger(other);
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let state: String = sqlx::query_scalar("select state from inputs where id=$1")
                .bind(input)
                .fetch_one(rig.pool())
                .await
                .unwrap();
            if state != "queued" {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the other conversation is served");
    limits.commit().await.unwrap();
    stop.send(true).unwrap();
    service.await.unwrap();
}

/// Ошибка одного отложенного запуска не лишает запуска остальных.
#[tokio::test]
async fn a_failed_deferred_restart_does_not_end_the_batch() {
    let (rig, old, _, second) = two_turns(canterlot_hub::testkit::db().await).await;
    rig.rewind(second.input).await;
    rig.set_state(old, ExecutionState::Stopping, None).await;
    let mut limits = rig.pool().begin().await.unwrap();
    sqlx::query("select provider from provider_limits where provider='claude' for update")
        .execute(&mut *limits)
        .await
        .unwrap();
    rig.set_state(old, ExecutionState::Stopped, Some("user_stop"))
        .await;
    limits.commit().await.unwrap();
    let other = testkit::seed_conversation(rig.pool(), rig.f.owner, rig.f.machine).await;
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state,retired_reason,restart_due)
         values($1,$2,1,'stopped','rewound',true)",
    )
    .bind(Uuid::now_v7())
    .bind(other)
    .execute(rig.pool())
    .await
    .unwrap();
    for sql in [
        format!(
            "create function refuse_restart() returns trigger language plpgsql as $$
             begin
               if new.conversation_id = '{}' then raise exception 'refused'; end if;
               return new;
             end $$",
            rig.id
        ),
        "create trigger refuse_restart before insert on executions
           for each row execute function refuse_restart()"
            .to_owned(),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(rig.pool())
            .await
            .unwrap();
    }
    let outcome = canterlot_hub::rewinds::run_deferred_restarts(rig.pool()).await;
    assert!(outcome.is_err(), "ошибка не теряется");
    let started: bool = sqlx::query_scalar(
        "select exists(select 1 from executions where conversation_id=$1 and generation=2)",
    )
    .bind(other)
    .fetch_one(rig.pool())
    .await
    .unwrap();
    assert!(started);
}

/// Корзина и удаление держат строку родителя и ждут копии: старт копии, ввод в неё и захват
/// отправки эту строку не берут.
#[tokio::test]
async fn a_copy_start_never_waits_for_the_parent_row() {
    let (rig, execution) = Rig::started(canterlot_hub::testkit::db().await).await;
    rig.turn(execution, "первое", "ответ").await;
    let side_id = rig.side().await;
    let mut parent = rig.pool().begin().await.unwrap();
    sqlx::query("select id from conversations where id=$1 for no key update")
        .bind(rig.id)
        .execute(&mut *parent)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        rig.say_to(side_id, "вопрос").await;
        let start = command_of_kind(rig.pool(), side_id, "start_execution").await;
        assert!(claim(rig.pool(), start).await.is_some());
    })
    .await
    .expect("the copy start must not wait for the parent row");
    parent.commit().await.unwrap();
}

/// Удаление копии идёт встречно смерти её сопровождения на сессии без откатов.
#[tokio::test]
async fn side_removal_survives_a_terminal_journal_fact() {
    let pool = canterlot_hub::testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let side_id = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    sqlx::query("update conversations set side_of=$2,side_kind='chat' where id=$1")
        .bind(side_id)
        .bind(seed.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state,native_conversation_id)
         values($1,$2,1,'stopped','parent-native')",
    )
    .bind(Uuid::now_v7())
    .bind(seed.conversation_id)
    .execute(&pool)
    .await
    .unwrap();
    testkit::seed_recorded_turn(&pool, seed.conversation_id).await;
    let execution = executions::start(&pool, seed.owner_id, side_id, Uuid::now_v7())
        .await
        .unwrap();
    let ingest = Ingest::new(pool.clone());
    let credential = seed.credential_digest();
    let send = |kind: JournalKind, journal: Uuid, bodies: Vec<Body>| {
        let (ingest, credential) = (&ingest, &credential);
        async move {
            let batch = JournalRecords {
                journal_id: journal.to_string(),
                records: bodies
                    .into_iter()
                    .zip(1..)
                    .map(|(body, seq)| JournalRecord {
                        seq,
                        body: Some(RecordBody { body: Some(body) }),
                    })
                    .collect(),
            };
            ingest
                .apply_batch(seed.machine_id, credential, kind, &batch)
                .await
                .map_err(|error| format!("{error:?}"))
        }
    };
    let fact = |state: &str, outcome: &str| {
        Body::ExecutionState(ExecutionStateFact {
            execution_id: execution.execution_id.to_string(),
            generation: execution.generation as u64,
            state: state.into(),
            outcome: outcome.into(),
            ..Default::default()
        })
    };
    send(
        JournalKind::Sj,
        Uuid::now_v7(),
        vec![
            Body::JournalOpened(JournalOpened {
                execution_id: execution.execution_id.to_string(),
                generation: execution.generation as u64,
                supervisor_protocol_version: 1,
            }),
            fact("starting", ""),
            fact("running", ""),
            fact("stopping", ""),
        ],
    )
    .await
    .unwrap();
    // Переход держит очередь и ждёт счётчик событий копии.
    let mut blocker = pool.begin().await.unwrap();
    events::lock_scope(&mut blocker, &Scope::Conversation { id: side_id })
        .await
        .unwrap();
    let holder = pid(&mut blocker).await;
    let terminal = send(
        JournalKind::Cj,
        Uuid::now_v7(),
        vec![fact("failed", "supervisor_died")],
    );
    let removal = async {
        waiting_behind(&pool, holder, 1).await;
        side::remove(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
            .await
            .map_err(|error| format!("{error:?}"))
    };
    let release = async {
        // Удаление встало именно за переходом, а не за посторонним замком.
        waiting_behind(&pool, holder, 2).await;
        blocker.commit().await.unwrap();
    };
    // Курсор SJ переход берёт раньше очереди, и удаление встаёт за ним, а не навстречу.
    let (terminal, removed, ()) = tokio::join!(terminal, removal, release);
    terminal.expect("the terminal fact must not deadlock");
    // Удаление дождалось перехода и увидело конец исполнения: копию убирает сразу.
    assert!(removed.expect("the removal must not deadlock"));
    let left: (bool, bool) = sqlx::query_as(
        "select exists(select 1 from conversations where id=$1),
                exists(select 1 from journal_cursors where kind='sj' and not closed)",
    )
    .bind(side_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        left,
        (false, false),
        "the copy is gone and its journal closed"
    );
}

/// Откат берёт строку пары и потом очередь, а старт внутри него читает пару заново.
#[tokio::test]
async fn a_rewind_never_waits_for_a_relabelled_pair_under_the_queue() {
    let (rig, execution) = Rig::started(canterlot_hub::testkit::db().await).await;
    rig.turn(execution, "первое", "ответ").await;
    let second = rig.turn(execution, "второе", "ответ").await;
    rig.stopped(execution).await;
    relabel_before_the_lock(
        rig.pool(),
        rig.f.machine,
        "synthetic",
        rig.id,
        rig.rewind(second.input),
    )
    .await;
    assert_eq!(rig.latest().await.1, 2);
}

/// То же у отложенного запуска: он остаётся отложенным, пока новая строка занята.
#[tokio::test]
async fn a_deferred_restart_never_waits_for_a_relabelled_pair_under_the_queue() {
    let (rig, old, _, second) = two_turns(canterlot_hub::testkit::db().await).await;
    rig.rewind(second.input).await;
    rig.set_state(old, ExecutionState::Stopping, None).await;
    let mut limits = rig.pool().begin().await.unwrap();
    sqlx::query("select provider from provider_limits where provider='claude' for update")
        .execute(&mut *limits)
        .await
        .unwrap();
    rig.set_state(old, ExecutionState::Stopped, Some("user_stop"))
        .await;
    limits.commit().await.unwrap();
    relabel_before_the_lock(
        rig.pool(),
        rig.f.machine,
        "synthetic",
        rig.id,
        canterlot_hub::rewinds::run_deferred_restarts(rig.pool()),
    )
    .await
    .unwrap();
    canterlot_hub::rewinds::run_deferred_restarts(rig.pool())
        .await
        .unwrap();
    assert_eq!(rig.latest().await.1, 2);
}
