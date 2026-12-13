//! «Ветка отсюда» нативно: точка разреза, решение «нативно или текстом», первый ввод,
//! перепроверка перед стартом и запасной текстовый путь.

use axum::http::Method;
use canterlot_hub::{
    config::HubTimers,
    deletion,
    delivery::{
        dispatch::{self, DispatchOutcome, GateInputs},
        receipts::{ApplyOutcome, InputReceipt, apply_input_receipt},
    },
    executions,
    grpc::PROTOCOL_VERSION,
    http,
    ingest::JournalKind,
    model::ExecutionState,
    outbox::{CommandRow, claim_for_send_with_capabilities},
    session::{CAPABILITY_FORK_AT_V1, TestLease, fork_at_capability},
    testkit::{self, TestClient, TestResponse},
};
use canterlot_proto::worker::v1::{
    ControlUp, ExecutionState as FactExecutionState, ForkCut, Hello, HelloReply, InputAccepted,
    JournalOpened, JournalRecord, JournalRecords, RecordBody, StreamKind, control_down, control_up,
    hello_reply, record_body::Body, worker_control_client,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Request,
    transport::{Certificate, ClientTlsConfig, Endpoint},
};
use uuid::Uuid;

use crate::support::cases::{Snapshot, restore, run_cases};
use crate::support::task9::Fixture;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const NATIVE_MODEL: &str = "claude-test";
const NATIVE_SESSION: &str = "5f0c1a52-0000-7000-8000-000000000001";
const CUT: &str = "7c3e9d10-0000-7000-8000-000000000002";

fn claude_caps() -> Vec<String> {
    [
        "pilot_v1",
        "instructions_v1",
        "session_tools_v1",
        "claude_histories_v1",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain([format!("{CAPABILITY_FORK_AT_V1}:claude_code")])
    .collect()
}

fn caps_without_fork() -> Vec<String> {
    ["pilot_v1", "instructions_v1", "session_tools_v1"]
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// Харнесс и модель источника с точкой разреза.
struct Native {
    f: Fixture,
    id: Uuid,
    execution: Uuid,
    input: Uuid,
    _lease: Option<TestLease>,
}

impl Native {
    async fn new(pool: PgPool) -> Self {
        let f = Fixture::new(pool).await;
        let lease = f
            .state
            .registry
            .connect_for_tests(f.machine, &claude_caps());
        Self::seed(f, Some(lease)).await
    }

    /// Источник без подставленного соединения: возможности приходят настоящим `Hello`.
    async fn with_fixture(f: Fixture) -> Self {
        Self::seed(f, None).await
    }

    async fn seed(f: Fixture, lease: Option<TestLease>) -> Self {
        sqlx::query(
            "update machines set availability='available',limits_ok=true,
                    worktree_root='/data/worktrees' where id=$1",
        )
        .bind(f.machine)
        .execute(&f.pool)
        .await
        .unwrap();
        seed_harness(&f.pool, f.machine, "claude_code", true).await;
        let id = f.conversation;
        sqlx::query(
            "update conversations set harness='claude_code',title='Разбор очереди',
                    workdir='/tmp/repo',model=$2,effort='low',permission_mode='bypass'
              where id=$1",
        )
        .bind(id)
        .bind(NATIVE_MODEL)
        .execute(&f.pool)
        .await
        .unwrap();
        let execution = Uuid::now_v7();
        sqlx::query(
            "insert into executions(id,conversation_id,generation,state,native_conversation_id)
             values($1,$2,1,'stopped',$3)",
        )
        .bind(execution)
        .bind(id)
        .bind(NATIVE_SESSION)
        .execute(&f.pool)
        .await
        .unwrap();
        let input = f
            .submit_to(id, &Uuid::now_v7().to_string(), "исходное сообщение", &[])
            .await;
        assert_eq!(input.status, 201, "{:?}", input.body);
        let input_id = id_of(&input.json::<Value>()["input_id"]);
        sqlx::query("update inputs set state='accepted',feed_seq=100 where id=$1")
            .bind(input_id)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into input_fork_cuts(input_id,command_id,execution_id,harness,native_session_id,cut)
             select id,command_id,$2,'claude_code',$3,$4 from inputs where id=$1",
        )
        .bind(input_id)
        .bind(execution)
        .bind(NATIVE_SESSION)
        .bind(CUT)
        .execute(&f.pool)
        .await
        .unwrap();
        Self {
            f,
            id,
            execution,
            input: input_id,
            _lease: lease,
        }
    }

    fn body(&self, input: Uuid, text: &str) -> Value {
        json!({
            "machine_id": self.f.machine,
            "harness": "claude_code",
            "workdir": "/tmp/repo",
            "model": NATIVE_MODEL,
            "effort": "low",
            "permission_mode": "bypass",
            "start": true,
            "branch_from": {"conversation_id": self.id, "input_id": input, "text": text},
        })
    }

    async fn create(&self, body: Value) -> TestResponse {
        self.f
            .client
            .send(
                Method::POST,
                "/api/v1/conversations",
                Some(&Uuid::now_v7().to_string()),
                Some(body),
            )
            .await
    }

    async fn branched(&self, text: &str) -> (Uuid, Uuid) {
        let response = self.create(self.body(self.input, text)).await;
        assert_eq!(response.status, 201, "{:?}", response.body);
        let created = response.json::<Value>();
        (
            id_of(&created["conversation_id"]),
            id_of(&created["execution"]["execution_id"]),
        )
    }

    async fn preview(&self, input: Uuid, harness: &str, model: &str) -> Value {
        let response = self
            .f
            .client
            .send(
                Method::GET,
                &format!(
                    "/api/v1/conversations/{}/branch?at={input}&harness={harness}&model={model}",
                    self.id
                ),
                None,
                None,
            )
            .await;
        assert_eq!(response.status, 200, "{:?}", response.body);
        response.json()
    }

    async fn first_input(&self, conversation: Uuid) -> (Uuid, Vec<String>) {
        let (input, content): (Uuid, Value) = sqlx::query_as(
            "select id,content from inputs where conversation_id=$1 order by input_seq limit 1",
        )
        .bind(conversation)
        .fetch_one(&self.f.pool)
        .await
        .unwrap();
        let texts = content
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|block| block["text"].as_str().map(str::to_owned))
            .collect();
        (input, texts)
    }

    /// Ребёнок принял первый ввод и получил собственную родную сессию с точкой разреза.
    async fn accept_native_child(
        &self,
        conversation: Uuid,
        execution: Uuid,
        native: &str,
        cut: &str,
    ) {
        let (first, _) = self.first_input(conversation).await;
        sqlx::query("update executions set native_conversation_id=$2 where id=$1")
            .bind(execution)
            .bind(native)
            .execute(&self.f.pool)
            .await
            .unwrap();
        sqlx::query("update inputs set state='accepted',feed_seq=300 where id=$1")
            .bind(first)
            .execute(&self.f.pool)
            .await
            .unwrap();
        sqlx::query(
            "update commands c set execution_id=$2
               from inputs i where i.id=$1 and c.id=i.command_id",
        )
        .bind(first)
        .bind(execution)
        .execute(&self.f.pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into input_fork_cuts
               (input_id,command_id,execution_id,harness,native_session_id,cut)
             select id,command_id,$2,'claude_code',$3,$4 from inputs where id=$1
             on conflict (input_id) do update set execution_id=excluded.execution_id,
               native_session_id=excluded.native_session_id,cut=excluded.cut",
        )
        .bind(first)
        .bind(execution)
        .bind(native)
        .bind(cut)
        .execute(&self.f.pool)
        .await
        .unwrap();
    }

    async fn start_command(&self, conversation: Uuid) -> (Uuid, i32, Value) {
        sqlx::query_as(
            "select id,dispatch_attempt,payload from commands
              where kind='start_execution' and conversation_id=$1
              order by created_at,id limit 1",
        )
        .bind(conversation)
        .fetch_one(&self.f.pool)
        .await
        .unwrap()
    }

    async fn path(&self, conversation: Uuid) -> (String, String) {
        sqlx::query_as(
            "select start_path,start_reason from conversation_branches where conversation_id=$1",
        )
        .bind(conversation)
        .fetch_one(&self.f.pool)
        .await
        .unwrap()
    }

    async fn dispatch_first(&self, conversation: Uuid) -> Value {
        self.dispatch_first_full(conversation).await.2
    }

    async fn dispatch_first_full(&self, conversation: Uuid) -> (Uuid, i32, Value) {
        let execution: Uuid = sqlx::query_scalar(
            "select id from executions where conversation_id=$1 order by generation desc limit 1",
        )
        .bind(conversation)
        .fetch_one(&self.f.pool)
        .await
        .unwrap();
        for state in [ExecutionState::Starting, ExecutionState::Running] {
            executions::set_state(&self.f.pool, execution, state, None, Uuid::now_v7())
                .await
                .unwrap();
        }
        let gate = GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: claude_caps(),
        };
        let DispatchOutcome::Dispatched {
            command_id,
            attempt,
            ..
        } = dispatch::dispatch_next(&self.f.pool, conversation, gate, Uuid::now_v7())
            .await
            .unwrap()
        else {
            panic!("first input not dispatched");
        };
        let content = sqlx::query_scalar("select payload->'content' from commands where id=$1")
            .bind(command_id)
            .fetch_one(&self.f.pool)
            .await
            .unwrap();
        (command_id, attempt, content)
    }
}

async fn seed_harness(pool: &PgPool, machine: Uuid, harness: &str, images: bool) {
    // Настоящий отчёт машины заполняет признак картинок у харнесса, а у модели оставляет
    // пусто: решение «нативно или текстом» обязано смотреть на признак харнесса.
    sqlx::query(
        "insert into machine_harnesses
           (machine_id,harness,provider,title,images,settings_midsession,permission_modes,
            models,settings_midsession_effort)
         values($1,$2,$2,$2,$3,true,'[\"bypass\"]'::jsonb,
                jsonb_build_array(jsonb_build_object(
                  'id',$4,'title',$4,'efforts',jsonb_build_array('low','high'),
                  'images',null)),true)
         on conflict (machine_id,harness) do nothing",
    )
    .bind(machine)
    .bind(harness)
    .bind(images)
    .bind(NATIVE_MODEL)
    .execute(pool)
    .await
    .unwrap();
}

fn id_of(value: &Value) -> Uuid {
    value.as_str().unwrap().parse().unwrap()
}

async fn native_start_path(pool: PgPool) {
    let n = Native::new(pool).await;
    let preview = n.preview(n.input, "claude_code", NATIVE_MODEL).await;
    assert_eq!(preview["start_path"], "native");
    assert_eq!(preview["start_reason"], Value::Null);

    let (branch, execution) = n.branched("продолжай").await;
    assert_eq!(n.path(branch).await, ("native".into(), String::new()));
    let recipe: Value = sqlx::query_scalar("select fork_recipe from executions where id=$1")
        .bind(execution)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(recipe["native_session_id"], NATIVE_SESSION);
    assert_eq!(recipe["cut"], CUT);
    let (_, _, start) = n.start_command(branch).await;
    assert_eq!(start["fork_recipe"]["cut"], CUT);
}

/// Согласованная на рукопожатии возможность доходит до старта воркера флагом:
/// по нему воркер считает точки разреза и может отдать `fork_failed`.
async fn the_start_command_carries_the_negotiated_fork_flag(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, _) = n.branched("продолжай").await;
    let (command, _, _) = n.start_command(branch).await;
    let row: CommandRow = sqlx::query_as("select * from commands where id=$1")
        .bind(command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    let proto = canterlot_hub::outbox::to_proto_for_session(&row, &n.f.state.registry).unwrap();
    let Some(canterlot_proto::worker::v1::command::Kind::StartExecution(start)) = proto.kind else {
        panic!("not a start command: {proto:?}");
    };
    assert!(
        start.fork_at,
        "the negotiated claude_code capability must reach the worker"
    );
}

async fn every_condition_must_hold(pool: PgPool) {
    let mut n = Native::new(pool).await;
    for (harness, model, reason) in [
        ("codex", NATIVE_MODEL, "harness_differs"),
        ("opencode", NATIVE_MODEL, "harness_unsupported"),
        ("claude_code", "unknown-model", "model_unknown"),
    ] {
        let preview = n.preview(n.input, harness, model).await;
        assert_eq!(preview["start_path"], "text", "{harness}/{model}");
        assert_eq!(preview["start_reason"], reason, "{harness}/{model}");
    }

    // Старый воркер без возможности.
    drop(n._lease.take());
    let _old = n.f.state.registry.connect_for_tests(n.f.machine, &[]);
    let preview = n.preview(n.input, "claude_code", NATIVE_MODEL).await;
    assert_eq!(preview["start_path"], "text");
    assert_eq!(preview["start_reason"], "capability_missing");
}

async fn a_rewind_after_the_message_fences_it(pool: PgPool) {
    let n = Native::new(pool).await;
    sqlx::query(
        "insert into conversation_rewinds
           (id,conversation_id,input_id,cut_input_id,from_seq,fence_generation,excerpt,
            restore_text,state,created_seq)
         values($1,$2,$3,$3,150,1,'','', 'pending',200)",
    )
    .bind(Uuid::now_v7())
    .bind(n.id)
    .bind(n.input)
    .execute(&n.f.pool)
    .await
    .unwrap();
    let preview = n.preview(n.input, "claude_code", NATIVE_MODEL).await;
    assert_eq!(preview["start_path"], "text");
    assert_eq!(preview["start_reason"], "execution_rewound");
}

async fn a_steered_input_has_no_cut(pool: PgPool) {
    let n = Native::new(pool).await;
    let steered =
        n.f.submit_to(n.id, &Uuid::now_v7().to_string(), "и ещё это", &[])
            .await;
    let steered = id_of(&steered.json::<Value>()["input_id"]);
    sqlx::query("update inputs set state='accepted',feed_seq=150 where id=$1")
        .bind(steered)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let preview = n.preview(steered, "claude_code", NATIVE_MODEL).await;
    assert_eq!(preview["start_path"], "text");
    assert_eq!(preview["start_reason"], "no_cut_point");
}

async fn a_prefix_inside_the_cut_is_text(pool: PgPool) {
    let n = Native::new(pool).await;
    // Текстовая ветка: точки у неё нет, поэтому её первый ввод несёт историю внутри себя.
    sqlx::query("delete from input_fork_cuts where input_id=$1")
        .bind(n.input)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let response = n.create(n.body(n.input, "ветка")).await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    let branch = id_of(&response.json::<Value>()["conversation_id"]);
    assert_eq!(n.path(branch).await.0, "text");
    let (first, _) = n.first_input(branch).await;
    // Точка появилась (например, воркер принял первый ввод нативно), но история уже внутри
    // самого ввода: ветка от него остаётся текстовой.
    sqlx::query("update inputs set state='accepted',feed_seq=350 where id=$1")
        .bind(first)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let execution: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into input_fork_cuts(input_id,command_id,execution_id,harness,native_session_id,cut)
         select id,command_id,$2,'claude_code',$3,$4 from inputs where id=$1",
    )
    .bind(first)
    .bind(execution)
    .bind(NATIVE_SESSION)
    .bind(CUT)
    .execute(&n.f.pool)
    .await
    .unwrap();
    let response = n
        .f
        .client
        .send(
            Method::GET,
            &format!(
                "/api/v1/conversations/{branch}/branch?at={first}&harness=claude_code&model={NATIVE_MODEL}"
            ),
            None,
            None,
        )
        .await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    let preview = response.json::<Value>();
    assert_eq!(preview["start_path"], "text");
    assert_eq!(preview["start_reason"], "prefix_inside_cut");
}

async fn compaction_and_media_close_the_native_path(pool: PgPool) {
    let n = Native::new(pool).await;
    sqlx::query(
        "insert into compactions(id,conversation_id,execution_id,trigger,ok,created_seq)
         values($1,$2,$3,'auto',true,200)",
    )
    .bind(Uuid::now_v7())
    .bind(n.id)
    .bind(n.execution)
    .execute(&n.f.pool)
    .await
    .unwrap();
    let preview = n.preview(n.input, "claude_code", NATIVE_MODEL).await;
    assert_eq!(preview["start_path"], "text");
    assert_eq!(preview["start_reason"], "compaction_boundary");

    sqlx::query("delete from compactions where conversation_id=$1")
        .bind(n.id)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let image =
        n.f.ready_in(n.id, "shot.png", "image/png", b"\x89PNG\r\n\x1a\n")
            .await;
    n.f.submit_to(n.id, &Uuid::now_v7().to_string(), "картинка", &[image])
        .await;
    sqlx::query("update inputs set state='accepted',feed_seq=50 where id=(select id from inputs where conversation_id=$1 and feed_seq is null limit 1)")
        .bind(n.id)
        .execute(&n.f.pool)
        .await
        .unwrap();
    // Модель без картинок: признак стоит у харнесса, у модели он пуст, как в настоящем
    // отчёте машины.
    sqlx::query(
        "update machine_harnesses set images=false where machine_id=$1 and harness='claude_code'",
    )
    .bind(n.f.machine)
    .execute(&n.f.pool)
    .await
    .unwrap();
    let preview = n.preview(n.input, "claude_code", NATIVE_MODEL).await;
    assert_eq!(preview["start_path"], "text");
    assert_eq!(preview["start_reason"], "media_incompatible");
}

async fn native_first_input_carries_only_words_and_attachments(pool: PgPool) {
    let n = Native::new(pool).await;
    let file =
        n.f.ready_in(n.id, "notes.txt", "text/plain", b"notes")
            .await;
    let mut body = n.body(n.input, "продолжай");
    body["branch_from"]["attachment_ids"] = json!([file]);
    let response = n.create(body).await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    let branch = id_of(&response.json::<Value>()["conversation_id"]);
    let content = n.dispatch_first(branch).await;
    let blocks = content.as_array().unwrap();
    assert!(
        blocks.iter().all(|block| block["type"] != "text"
            || !block["text"].as_str().unwrap().starts_with("Это ветка")),
        "{content}"
    );
    assert!(
        blocks.iter().any(|block| block["text"] == "продолжай"),
        "{content}"
    );
    assert!(
        blocks
            .iter()
            .any(|block| block["type"] == "attachment" && block["name"] == "notes.txt"),
        "{content}"
    );
}

async fn a_text_branch_still_carries_the_preface(pool: PgPool) {
    let n = Native::new(pool).await;
    sqlx::query("delete from input_fork_cuts where input_id=$1")
        .bind(n.input)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let response = n.create(n.body(n.input, "ветка")).await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    let branch = id_of(&response.json::<Value>()["conversation_id"]);
    let content = n.dispatch_first(branch).await;
    let blocks = content.as_array().unwrap();
    assert!(
        blocks.iter().any(|block| block["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("Это ветка"))),
        "{content}"
    );
}

async fn an_attachment_only_edit_reaches_a_native_branch(pool: PgPool) {
    let n = Native::new(pool).await;
    let file = n.f.ready_in(n.id, "only.txt", "text/plain", b"only").await;
    let mut body = n.body(n.input, "сначала слова");
    body["branch_from"]["attachment_ids"] = json!([file]);
    let response = n.create(body).await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    let branch = id_of(&response.json::<Value>()["conversation_id"]);
    let (first, _) = n.first_input(branch).await;
    let edit =
        n.f.client
            .send(
                Method::PATCH,
                &format!("/api/v1/conversations/{branch}/inputs/{first}"),
                Some(&Uuid::now_v7().to_string()),
                Some(json!({"text": "", "attachment_ids": [file], "expected_revision": 1})),
            )
            .await;
    assert_eq!(edit.status, 200, "{:?}", edit.body);
    let content = n.dispatch_first(branch).await;
    let blocks = content.as_array().unwrap();
    assert!(
        blocks
            .iter()
            .all(|block| block["type"] != "text" || block["text"].as_str() == Some("")),
        "no preface in an attachment-only edit: {content}"
    );
    assert!(
        blocks.iter().any(|block| block["type"] == "attachment"),
        "{content}"
    );
}

async fn a_native_branch_of_a_native_branch(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, execution) = n.branched("первый шаг").await;
    let (first, _) = n.first_input(branch).await;
    // Ребёнок принял первый ввод и получил собственную родную сессию.
    sqlx::query("update executions set native_conversation_id='child-session' where id=$1")
        .bind(execution)
        .execute(&n.f.pool)
        .await
        .unwrap();
    sqlx::query("update inputs set state='accepted',feed_seq=300 where id=$1")
        .bind(first)
        .execute(&n.f.pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into input_fork_cuts(input_id,command_id,execution_id,harness,native_session_id,cut)
         select id,command_id,$2,'claude_code','child-session','child-cut' from inputs where id=$1",
    )
    .bind(first)
    .bind(execution)
    .execute(&n.f.pool)
    .await
    .unwrap();

    let response = n
        .f
        .client
        .send(
            Method::GET,
            &format!(
                "/api/v1/conversations/{branch}/branch?at={first}&harness=claude_code&model={NATIVE_MODEL}"
            ),
            None,
            None,
        )
        .await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    let preview = response.json::<Value>();
    assert_eq!(preview["start_path"], "native", "{preview}");
    assert_eq!(preview["start_reason"], Value::Null);
}

async fn a_recreated_start_keeps_the_recipe_until_acceptance(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, execution) = n.branched("продолжай").await;
    sqlx::query("update executions set state='stopped' where id=$1")
        .bind(execution)
        .execute(&n.f.pool)
        .await
        .unwrap();
    executions::start(&n.f.pool, n.f.owner, branch, Uuid::now_v7())
        .await
        .unwrap();
    let (_, _, start) = n.start_command(branch).await;
    assert_eq!(start["fork_recipe"]["cut"], CUT);
    assert_eq!(start["native_conversation_id"], Value::Null);

    // Ребёнок принял ввод: рецепт больше не предлагается, продолжается своя сессия.
    let (first, _) = n.first_input(branch).await;
    let current: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    sqlx::query(
        "update executions set state='stopped',native_conversation_id='child-session' where id=$1",
    )
    .bind(current)
    .execute(&n.f.pool)
    .await
    .unwrap();
    sqlx::query("update inputs set state='accepted',feed_seq=400 where id=$1")
        .bind(first)
        .execute(&n.f.pool)
        .await
        .unwrap();
    sqlx::query(
        "update commands c set execution_id=$2
           from inputs i where i.id=$1 and c.id=i.command_id",
    )
    .bind(first)
    .bind(current)
    .execute(&n.f.pool)
    .await
    .unwrap();
    executions::start(&n.f.pool, n.f.owner, branch, Uuid::now_v7())
        .await
        .unwrap();
    let (_, _, start) = sqlx::query_as::<_, (Uuid, i32, Value)>(
        "select id,dispatch_attempt,payload from commands
          where kind='start_execution' and conversation_id=$1
          order by created_at desc,id desc limit 1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(start["native_conversation_id"], "child-session");
    assert!(start.get("fork_recipe").is_none(), "{start}");
}

async fn a_claimed_start_keeps_its_path_until_the_worker_confirms(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, _) = n.branched("продолжай").await;
    let (command, attempt, _) = n.start_command(branch).await;
    let row: CommandRow = sqlx::query_as("select * from commands where id=$1")
        .bind(command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    // Свежий захват: команда ещё не уходила, возможность есть, рецепт остаётся.
    let first = claim_for_send_with_capabilities(&n.f.pool, &row, &claude_caps())
        .await
        .unwrap()
        .unwrap();
    assert!(first.newly_claimed);
    assert_eq!(first.row.payload["fork_recipe"]["cut"], CUT);
    assert_eq!(n.path(branch).await.0, "native");
    // Повторный захват с той же возможностью: рецепт ещё верен, команда не переиздаётся.
    let second = claim_for_send_with_capabilities(&n.f.pool, &row, &claude_caps())
        .await
        .unwrap()
        .unwrap();
    assert!(!second.newly_claimed);
    assert_eq!(second.row.payload["fork_recipe"]["cut"], CUT);
    // Возможность пропала (воркера понизили) уже после захвата: команда могла дойти до
    // живого исполнения, которое применило прежний рецепт. Путь и номер попытки не
    // меняются; отказ соединения закроет исполнение и поднимет ветку текстом заново.
    let third = claim_for_send_with_capabilities(&n.f.pool, &row, &caps_without_fork())
        .await
        .unwrap()
        .unwrap();
    assert!(!third.newly_claimed);
    assert_eq!(
        third.row.payload["fork_recipe"]["cut"], CUT,
        "{}",
        third.row.payload
    );
    assert_eq!(third.row.dispatch_attempt, attempt);
    assert_eq!(n.path(branch).await.0, "native");
    let stored: (i32, Option<Value>) =
        sqlx::query_as("select dispatch_attempt, payload->'fork_recipe' from commands where id=$1")
            .bind(command)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(stored.0, attempt);
    assert_eq!(stored.1.as_ref().unwrap()["cut"], CUT);
}

/// Свежий захват ещё не уходил воркеру: потеря возможности переписывает путь на месте,
/// без новой попытки и без нового исполнения.
async fn a_fresh_claim_without_the_capability_flips_to_text(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, _) = n.branched("продолжай").await;
    let (command, attempt, _) = n.start_command(branch).await;
    let row: CommandRow = sqlx::query_as("select * from commands where id=$1")
        .bind(command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    let claim = claim_for_send_with_capabilities(&n.f.pool, &row, &caps_without_fork())
        .await
        .unwrap()
        .unwrap();
    assert!(claim.newly_claimed);
    assert!(claim.row.payload.get("fork_recipe").is_none());
    assert_eq!(claim.row.dispatch_attempt, attempt);
    assert_eq!(
        n.path(branch).await,
        ("text".into(), "capability_missing".into())
    );
}

/// Отказ соединению после захвата нативного старта — окончательный отказ до передачи:
/// исполнение закрывается, а ветка поднимается заново уже текстом.
async fn a_claimed_start_refused_without_capability_recreates_as_text(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, branch_execution) = n.branched("продолжай").await;
    let (command, attempt, _) = n.start_command(branch).await;
    let row: CommandRow = sqlx::query_as("select * from commands where id=$1")
        .bind(command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    claim_for_send_with_capabilities(&n.f.pool, &row, &claude_caps())
        .await
        .unwrap()
        .unwrap();
    // Повторный захват возможности не нашёл, но путь не переписан: решение принимает
    // отказ команды, а не догадка хаба.
    claim_for_send_with_capabilities(&n.f.pool, &row, &caps_without_fork())
        .await
        .unwrap()
        .unwrap();
    let mut tx = n.f.pool.begin().await.unwrap();
    canterlot_hub::ingest::apply_command_rejected_in_tx(
        &mut tx,
        n.f.machine,
        command,
        attempt,
        "capability_missing",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(n.path(branch).await, ("text".into(), "fork_failed".into()));
    assert_eq!(branch_executions_and_notes(&n, branch).await, (2, 1));
    let recipe: Option<Value> = sqlx::query_scalar(
        "select payload->'fork_recipe' from commands
          where kind='start_execution' and conversation_id=$1 and execution_id<>$2",
    )
    .bind(branch)
    .bind(branch_execution)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(recipe, None);
}

/// Повторный захват не переписывает и устаревшую точку: исполнение могло уже получить
/// прежний рецепт. Новая точка останется для следующих веток.
async fn a_claimed_start_keeps_its_cut_until_the_worker_confirms(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, _) = n.branched("продолжай").await;
    let (command, attempt, _) = n.start_command(branch).await;
    let row: CommandRow = sqlx::query_as("select * from commands where id=$1")
        .bind(command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    claim_for_send_with_capabilities(&n.f.pool, &row, &claude_caps())
        .await
        .unwrap()
        .unwrap();
    // Квитанция переписала точку: прежний рецепт устарел, но команда уже захвачена.
    sqlx::query("update input_fork_cuts set cut='fresh-cut' where input_id=$1")
        .bind(n.input)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let again = claim_for_send_with_capabilities(&n.f.pool, &row, &claude_caps())
        .await
        .unwrap()
        .unwrap();
    assert!(!again.newly_claimed);
    assert_eq!(again.row.payload["fork_recipe"]["cut"], CUT);
    assert_eq!(again.row.dispatch_attempt, attempt);
    let (native, cut): (Option<String>, Option<String>) = sqlx::query_as(
        "select fork_native_session_id,fork_cut from conversation_branches where conversation_id=$1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(native.as_deref(), Some(NATIVE_SESSION));
    assert_eq!(cut.as_deref(), Some(CUT));
    let execution: Option<String> = sqlx::query_scalar(
        "select fork_recipe->>'cut' from executions where conversation_id=$1
          order by generation desc limit 1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(execution.as_deref(), Some(CUT));
}

async fn fork_failed_before_transmission_recreates_as_text(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, first_execution) = n.branched("продолжай").await;
    let (command, attempt, _) = n.start_command(branch).await;
    let mut tx = n.f.pool.begin().await.unwrap();
    canterlot_hub::ingest::apply_command_rejected_in_tx(
        &mut tx,
        n.f.machine,
        command,
        attempt,
        "fork_failed",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let (path, reason) = n.path(branch).await;
    assert_eq!((path.as_str(), reason.as_str()), ("text", "fork_failed"));
    let (generations, recipes): (i64, Option<Value>) = sqlx::query_as(
        "select (select count(*) from executions where conversation_id=$1),
                (select fork_recipe from executions where conversation_id=$1
                  order by generation desc limit 1)",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(generations, 2, "a text start is created");
    assert_eq!(recipes, None);
    let note: Option<String> = sqlx::query_scalar(
        "select content->0->>'text' from inputs where conversation_id=$1 and service_note
          order by input_seq desc limit 1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert!(
        note.as_ref()
            .is_some_and(|text| text.contains("Ветка продолжена текстом")),
        "{note:?}"
    );
    assert!(
        note.as_ref()
            .is_none_or(|text| !text.contains("fork_failed")),
        "raw code in a user-facing note: {note:?}"
    );
    let (_, _, start) = sqlx::query_as::<_, (Uuid, i32, Value)>(
        "select id,dispatch_attempt,payload from commands
          where kind='start_execution' and conversation_id=$1 and execution_id<>$2",
    )
    .bind(branch)
    .bind(first_execution)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert!(start.get("fork_recipe").is_none(), "{start}");
}

async fn fork_failed_after_transmission_is_not_recreated(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, _) = n.branched("продолжай").await;
    let (first, _) = n.first_input(branch).await;
    sqlx::query("update inputs set state='transmitting' where id=$1")
        .bind(first)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let (command, attempt, _) = n.start_command(branch).await;
    let execution: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    sqlx::query(
        "update commands c set execution_id=$2 from inputs i where i.id=$1 and c.id=i.command_id",
    )
    .bind(first)
    .bind(execution)
    .execute(&n.f.pool)
    .await
    .unwrap();
    let mut tx = n.f.pool.begin().await.unwrap();
    canterlot_hub::ingest::apply_command_rejected_in_tx(
        &mut tx,
        n.f.machine,
        command,
        attempt,
        "fork_failed",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let executions: i64 =
        sqlx::query_scalar("select count(*) from executions where conversation_id=$1")
            .bind(branch)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(executions, 1, "no second start after possible transmission");
    let notes: i64 =
        sqlx::query_scalar("select count(*) from inputs where conversation_id=$1 and service_note")
            .bind(branch)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(notes, 0);
}

async fn first_input_rejection_falls_back_to_text(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, _) = n.branched("продолжай").await;
    let (first, _) = n.first_input(branch).await;
    let execution: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(&n.f.pool, execution, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    let gate = GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: claude_caps(),
    };
    let DispatchOutcome::Dispatched {
        command_id,
        attempt,
        ..
    } = dispatch::dispatch_next(&n.f.pool, branch, gate, Uuid::now_v7())
        .await
        .unwrap()
    else {
        panic!("first input not dispatched");
    };
    apply_input_receipt(
        &n.f.pool,
        command_id,
        attempt,
        InputReceipt::RejectedBeforeTransmission {
            reason: "fork_failed".into(),
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(n.path(branch).await.0, "text");
    let state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(first)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(state, "queued", "the input is delivered again as text");
}

async fn a_rewind_seeded_input_is_prefix_inside_cut(pool: PgPool) {
    let n = Native::new(pool).await;
    // Ввод, засеявший откат, несёт историю внутри собственного хода.
    sqlx::query(
        "update commands set payload = payload || jsonb_build_object('rewind_id', $2::text)
           where id = (select command_id from inputs where id=$1)",
    )
    .bind(n.input)
    .bind(Uuid::now_v7().to_string())
    .execute(&n.f.pool)
    .await
    .unwrap();
    let preview = n.preview(n.input, "claude_code", NATIVE_MODEL).await;
    assert_eq!(preview["start_path"], "text");
    assert_eq!(preview["start_reason"], "prefix_inside_cut");
}

async fn an_image_history_uses_the_harness_flag(pool: PgPool) {
    let n = Native::new(pool).await;
    // Признак картинок стоит у харнесса, у модели он пуст: история с картинкой остаётся
    // нативной, раз харнесс их принимает.
    let image =
        n.f.ready_in(n.id, "shot.png", "image/png", b"\x89PNG\r\n\x1a\n")
            .await;
    n.f.submit_to(n.id, &Uuid::now_v7().to_string(), "картинка", &[image])
        .await;
    sqlx::query(
        "update inputs set state='accepted',feed_seq=50
          where id=(select id from inputs where conversation_id=$1 and feed_seq is null limit 1)",
    )
    .bind(n.id)
    .execute(&n.f.pool)
    .await
    .unwrap();
    let preview = n.preview(n.input, "claude_code", NATIVE_MODEL).await;
    assert_eq!(preview["start_path"], "native", "{preview}");
}

async fn a_branch_of_a_native_branch_sees_inherited_images(pool: PgPool) {
    let n = Native::new(pool).await;
    let image =
        n.f.ready_in(n.id, "shot.png", "image/png", b"\x89PNG\r\n\x1a\n")
            .await;
    n.f.submit_to(n.id, &Uuid::now_v7().to_string(), "картинка", &[image])
        .await;
    sqlx::query(
        "update inputs set state='accepted',feed_seq=50
          where id=(select id from inputs where conversation_id=$1 and feed_seq is null limit 1)",
    )
    .bind(n.id)
    .execute(&n.f.pool)
    .await
    .unwrap();
    let (branch, execution) = n.branched("шаг").await;
    n.accept_native_child(branch, execution, "child-session", "child-cut")
        .await;
    // Своих строк о картинке у ребёнка нет: она осталась в истории источника, которую
    // нативная ветка унаследовала в родной сессии.
    sqlx::query("update machine_harnesses set images=false where machine_id=$1")
        .bind(n.f.machine)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let (first, _) = n.first_input(branch).await;
    let response = n
        .f
        .client
        .send(
            Method::GET,
            &format!(
                "/api/v1/conversations/{branch}/branch?at={first}&harness=claude_code&model={NATIVE_MODEL}"
            ),
            None,
            None,
        )
        .await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    let preview = response.json::<Value>();
    assert_eq!(preview["start_path"], "text", "{preview}");
    assert_eq!(preview["start_reason"], "media_incompatible", "{preview}");
}

async fn an_accepted_child_is_not_revalidated_by_a_later_start(pool: PgPool) {
    let mut n = Native::new(pool).await;
    let (branch, execution) = n.branched("шаг").await;
    n.accept_native_child(branch, execution, "child-session", "child-cut")
        .await;
    // Источник отгорожен откатом, а соединение больше не объявляет форк: новую ветку это
    // сделало бы текстовой, но принятого ребёнка перепроверять уже нельзя.
    sqlx::query(
        "insert into conversation_rewinds
           (id,conversation_id,input_id,cut_input_id,from_seq,fence_generation,excerpt,
            restore_text,state,created_seq)
         values($1,$2,$3,$3,150,1,'','', 'pending',200)",
    )
    .bind(Uuid::now_v7())
    .bind(n.id)
    .bind(n.input)
    .execute(&n.f.pool)
    .await
    .unwrap();
    drop(n._lease.take());
    let _old = n.f.state.registry.connect_for_tests(n.f.machine, &[]);
    sqlx::query("update executions set state='stopped' where id=$1")
        .bind(execution)
        .execute(&n.f.pool)
        .await
        .unwrap();
    executions::start(&n.f.pool, n.f.owner, branch, Uuid::now_v7())
        .await
        .unwrap();
    let (_, _, start): (Uuid, i32, Value) = sqlx::query_as(
        "select id,dispatch_attempt,payload from commands
          where kind='start_execution' and conversation_id=$1
          order by created_at desc,id desc limit 1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(start["native_conversation_id"], "child-session");
    assert!(start.get("fork_recipe").is_none(), "{start}");
    assert_eq!(n.path(branch).await.0, "native");
}

async fn an_unconfirmed_first_input_refuses_a_new_start(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, execution) = n.branched("шаг").await;
    let (first, _) = n.first_input(branch).await;
    sqlx::query(
        "update commands c set execution_id=$2
           from inputs i where i.id=$1 and c.id=i.command_id",
    )
    .bind(first)
    .bind(execution)
    .execute(&n.f.pool)
    .await
    .unwrap();
    sqlx::query("update inputs set state='acceptance_unconfirmed' where id=$1")
        .bind(first)
        .execute(&n.f.pool)
        .await
        .unwrap();
    sqlx::query("update executions set state='stopped' where id=$1")
        .bind(execution)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let error = executions::start(&n.f.pool, n.f.owner, branch, Uuid::now_v7())
        .await
        .unwrap_err();
    assert!(
        matches!(error, executions::ExecutionError::BranchUnconfirmed),
        "{error:?}"
    );
    let executions: i64 =
        sqlx::query_scalar("select count(*) from executions where conversation_id=$1")
            .bind(branch)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(executions, 1, "no fresh empty session");
    let starts: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='start_execution'",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(starts, 1, "no recipe re-offer");
    assert_eq!(n.path(branch).await.0, "native");
}

async fn input_fork_failed_restarts_as_text(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, first_execution) = n.branched("продолжай").await;
    let (command, attempt, content) = n.dispatch_first_full(branch).await;
    assert!(
        content
            .as_array()
            .unwrap()
            .iter()
            .all(|block| block["type"] != "text"
                || !block["text"].as_str().unwrap().starts_with("Это ветка")),
        "native delivery has no preface: {content}"
    );
    // Воркер не смог создать форк до передачи: ввод отклонён, ветка идёт текстом.
    let outcome = apply_input_receipt(
        &n.f.pool,
        command,
        attempt,
        InputReceipt::RejectedBeforeTransmission {
            reason: "fork_failed".into(),
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        ApplyOutcome::Applied {
            input_state: canterlot_hub::model::InputState::Queued
        }
    );
    assert_eq!(n.path(branch).await.0, "text");
    let (state, stored): (String, Option<String>) =
        sqlx::query_as("select state,outcome from executions where id=$1")
            .bind(first_execution)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(state, "failed");
    assert_eq!(stored.as_deref(), Some("fork_failed"));
    let executions: i64 =
        sqlx::query_scalar("select count(*) from executions where conversation_id=$1")
            .bind(branch)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(executions, 2, "the branch is started again as text");
    let (first, _) = n.first_input(branch).await;
    let state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(first)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(state, "queued");

    let content = n.dispatch_first(branch).await;
    let blocks = content.as_array().unwrap();
    assert!(
        blocks.iter().any(|block| block["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("Это ветка"))),
        "the text delivery carries the preface: {content}"
    );
    assert!(
        blocks.iter().all(|block| !block["text"]
            .as_str()
            .is_some_and(|text| text.contains("Нативную ветку"))),
        "the owner-only note does not ride the input: {content}"
    );
    let (new_attempt, current): (i32, String) =
        sqlx::query_as("select dispatch_attempt,delivery_state from commands where id=$1")
            .bind(command)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(new_attempt, attempt + 1);
    assert_ne!(current, "completed");

    // Повтор старой квитанции ничего не меняет.
    let replay = apply_input_receipt(
        &n.f.pool,
        command,
        attempt,
        InputReceipt::RejectedBeforeTransmission {
            reason: "fork_failed".into(),
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(matches!(replay, ApplyOutcome::Ignored(_)), "{replay:?}");
    let state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(first)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(state, "dispatched");
}

async fn input_fork_failed_after_transmission_is_not_requeued(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, _) = n.branched("продолжай").await;
    let (command, attempt, _) = n.dispatch_first_full(branch).await;
    apply_input_receipt(
        &n.f.pool,
        command,
        attempt,
        InputReceipt::TransmissionStarted,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let outcome = apply_input_receipt(
        &n.f.pool,
        command,
        attempt,
        InputReceipt::ExplicitRejection {
            reason: "fork_failed".into(),
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        ApplyOutcome::Applied {
            input_state: canterlot_hub::model::InputState::Rejected
        }
    );
    let (first, _) = n.first_input(branch).await;
    let state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(first)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(state, "rejected", "a transmitted input is never requeued");
    let executions: i64 =
        sqlx::query_scalar("select count(*) from executions where conversation_id=$1")
            .bind(branch)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(executions, 1);
    let notes: i64 =
        sqlx::query_scalar("select count(*) from inputs where conversation_id=$1 and service_note")
            .bind(branch)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(notes, 0);
    assert_eq!(n.path(branch).await.0, "native");
}

async fn a_cancelled_first_input_is_not_requeued_on_fork_failure(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, first_execution) = n.branched("продолжай").await;
    let (command, attempt, _) = n.dispatch_first_full(branch).await;
    let (first, _) = n.first_input(branch).await;
    sqlx::query("update inputs set cancel_requested=true where id=$1")
        .bind(first)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let outcome = apply_input_receipt(
        &n.f.pool,
        command,
        attempt,
        InputReceipt::RejectedBeforeTransmission {
            reason: "fork_failed".into(),
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        ApplyOutcome::Applied {
            input_state: canterlot_hub::model::InputState::Cancelled
        }
    );
    assert_eq!(n.path(branch).await.0, "text");
    let state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(first)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(state, "cancelled");
    let executions: i64 =
        sqlx::query_scalar("select count(*) from executions where conversation_id=$1")
            .bind(branch)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(executions, 1, "no start waits for a cancelled input");
    let state: String = sqlx::query_scalar("select state from executions where id=$1")
        .bind(first_execution)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    assert_eq!(state, "failed");
}

async fn a_trashed_branch_falls_back_without_a_note(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, execution) = n.branched("продолжай").await;
    let (command, attempt, _) = n.start_command(branch).await;
    sqlx::query("update conversations set trashed_at=now() where id=$1")
        .bind(branch)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let mut tx = n.f.pool.begin().await.unwrap();
    canterlot_hub::ingest::apply_command_rejected_in_tx(
        &mut tx,
        n.f.machine,
        command,
        attempt,
        "fork_failed",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let notes: i64 =
        sqlx::query_scalar("select count(*) from inputs where conversation_id=$1 and service_note")
            .bind(branch)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(notes, 0, "a deleted conversation takes no note");
    let (state, stored): (String, Option<String>) =
        sqlx::query_as("select state,outcome from executions where id=$1")
            .bind(execution)
            .fetch_one(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(state, "failed");
    assert_eq!(stored.as_deref(), Some("start_rejected"));
    assert_eq!(n.path(branch).await.0, "native");
}

/// Журнал сопровождения ветки: `JournalOpened` и терминальный факт конца. Обычный
/// порядок выключения: супервизор пишет `failed/fork_failed` и ждёт подтверждения хаба.
async fn send_terminal_fork_failure(n: &Native, execution: Uuid) {
    let credential = vec![7u8; 32];
    sqlx::query(
        "insert into machine_credentials(machine_id,token_sha256) values($1,$2)
         on conflict do nothing",
    )
    .bind(n.f.machine)
    .bind(&credential)
    .execute(&n.f.pool)
    .await
    .unwrap();
    let generation: i64 = sqlx::query_scalar("select generation from executions where id=$1")
        .bind(execution)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    let generation = u64::try_from(generation).unwrap();
    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![
            JournalRecord {
                seq: 1,
                body: Some(RecordBody {
                    body: Some(Body::JournalOpened(JournalOpened {
                        execution_id: execution.to_string(),
                        generation,
                        supervisor_protocol_version: 1,
                    })),
                }),
            },
            JournalRecord {
                seq: 2,
                body: Some(RecordBody {
                    body: Some(Body::ExecutionState(FactExecutionState {
                        execution_id: execution.to_string(),
                        generation,
                        state: "failed".into(),
                        outcome: "fork_failed".into(),
                        ..Default::default()
                    })),
                }),
            },
        ],
    };
    canterlot_hub::ingest::Ingest::new(n.f.pool.clone())
        .apply_batch(n.f.machine, &credential, JournalKind::Sj, &batch)
        .await
        .unwrap();
}

async fn branch_executions_and_notes(n: &Native, branch: Uuid) -> (i64, i64) {
    sqlx::query_as(
        "select (select count(*) from executions where conversation_id=$1),
                (select count(*) from inputs where conversation_id=$1 and service_note)",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap()
}

/// Терминальный `fork_failed` без рецепта не поднимает ветку заново: исполнение
/// пробуждения уже принятого ребёнка не создавалось форком, и текстовый повтор
/// переслал бы ввод второй раз.
async fn a_terminal_fork_failure_without_a_recipe_is_not_recreated(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, first_execution) = n.branched("продолжай").await;
    sqlx::query("update executions set fork_recipe=null where id=$1")
        .bind(first_execution)
        .execute(&n.f.pool)
        .await
        .unwrap();
    send_terminal_fork_failure(&n, first_execution).await;
    assert_eq!(n.path(branch).await, ("native".into(), String::new()));
    assert_eq!(branch_executions_and_notes(&n, branch).await, (1, 0));
}

/// Терминальный `fork_failed` — последнее слово супервизора: отказ команды приходит уже
/// после подтверждения журнала и теряется, а ветка всё равно продолжается текстом.
async fn a_terminal_fork_failed_fact_restarts_the_branch_as_text(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, first_execution) = n.branched("продолжай").await;
    let (first, _) = n.first_input(branch).await;
    sqlx::query(
        "update commands c set execution_id=$2 from inputs i where i.id=$1 and c.id=i.command_id",
    )
    .bind(first)
    .bind(first_execution)
    .execute(&n.f.pool)
    .await
    .unwrap();
    send_terminal_fork_failure(&n, first_execution).await;
    assert_eq!(n.path(branch).await, ("text".into(), "fork_failed".into()));
    assert_eq!(branch_executions_and_notes(&n, branch).await, (2, 1));
    let recipe: Option<Value> = sqlx::query_scalar(
        "select payload->'fork_recipe' from commands
          where kind='start_execution' and conversation_id=$1 and execution_id<>$2",
    )
    .bind(branch)
    .bind(first_execution)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(recipe, None);

    // Поздний отказ команды уже ничего не меняет.
    let (command, attempt, _) = n.start_command(branch).await;
    let mut tx = n.f.pool.begin().await.unwrap();
    canterlot_hub::ingest::apply_command_rejected_in_tx(
        &mut tx,
        n.f.machine,
        command,
        attempt,
        "fork_failed",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(branch_executions_and_notes(&n, branch).await, (2, 1));
    assert_eq!(n.path(branch).await.0, "text");
}

/// Отказ команды пришёл раньше факта: повтор того же перехода и записи не делают.
async fn a_terminal_fork_failed_fact_after_the_rejection_changes_nothing(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, first_execution) = n.branched("продолжай").await;
    let (first, _) = n.first_input(branch).await;
    sqlx::query(
        "update commands c set execution_id=$2 from inputs i where i.id=$1 and c.id=i.command_id",
    )
    .bind(first)
    .bind(first_execution)
    .execute(&n.f.pool)
    .await
    .unwrap();
    let (command, attempt, _) = n.start_command(branch).await;
    let mut tx = n.f.pool.begin().await.unwrap();
    canterlot_hub::ingest::apply_command_rejected_in_tx(
        &mut tx,
        n.f.machine,
        command,
        attempt,
        "fork_failed",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(branch_executions_and_notes(&n, branch).await, (2, 1));

    send_terminal_fork_failure(&n, first_execution).await;
    assert_eq!(branch_executions_and_notes(&n, branch).await, (2, 1));
    assert_eq!(n.path(branch).await, ("text".into(), "fork_failed".into()));
}

fn cut_fact(
    command: Uuid,
    attempt: i32,
    execution: Uuid,
    harness: &str,
    native: &str,
    cut: &str,
) -> InputAccepted {
    InputAccepted {
        command_id: command.to_string(),
        dispatch_attempt: attempt as u32,
        machine_time_ms: 0,
        fork_cut: Some(ForkCut {
            harness: harness.into(),
            execution_id: execution.to_string(),
            native_session_id: native.into(),
            cut: cut.into(),
        }),
    }
}

/// Первый ввод принят: рецепт израсходован отдельным признаком, даже если родной сессии
/// ребёнка хаб ещё не увидел.
async fn acceptance_persists_the_consumed_recipe(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, _) = n.branched("шаг").await;
    let (command, attempt, _) = n.dispatch_first_full(branch).await;
    let outcome = apply_input_receipt(
        &n.f.pool,
        command,
        attempt,
        InputReceipt::Accepted,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        ApplyOutcome::Applied {
            input_state: canterlot_hub::model::InputState::Accepted
        }
    );
    let consumed: bool = sqlx::query_scalar(
        "select fork_consumed from conversation_branches where conversation_id=$1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert!(consumed);
}

/// Откат после того, как ребёнок принял не первый ввод ветки, а следующий: рецепт уже
/// израсходован и повторно не предлагается даже после забора исполнения.
async fn a_rewind_after_another_input_was_accepted_does_not_refork(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, execution) = n.branched("шаг").await;
    let (original, _) = n.first_input(branch).await;
    // Первый ввод отменён до передачи: рецепт ещё цел, но принял его не он.
    sqlx::query("update inputs set state='cancelled' where id=$1")
        .bind(original)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let response =
        n.f.submit_to(branch, &Uuid::now_v7().to_string(), "второй", &[])
            .await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    let second = id_of(&response.json::<Value>()["input_id"]);
    sqlx::query(
        "update commands c set execution_id=$2
           from inputs i where i.id=$1 and c.id=i.command_id",
    )
    .bind(second)
    .bind(execution)
    .execute(&n.f.pool)
    .await
    .unwrap();
    sqlx::query("update inputs set state='transmitting' where id=$1")
        .bind(second)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let (command, attempt): (Uuid, i32) = sqlx::query_as(
        "select c.id,c.dispatch_attempt from commands c join inputs i on i.command_id=c.id
          where i.id=$1",
    )
    .bind(second)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    apply_input_receipt(
        &n.f.pool,
        command,
        attempt,
        InputReceipt::Accepted,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let consumed: bool = sqlx::query_scalar(
        "select fork_consumed from conversation_branches where conversation_id=$1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert!(consumed, "any accepted ordinary input spends the recipe");
    // Забор отгораживает ребёнка: следующее исполнение — текстом, без нового форка.
    sqlx::query(
        "insert into conversation_rewinds
           (id,conversation_id,input_id,cut_input_id,from_seq,fence_generation,excerpt,
            restore_text,state,created_seq)
         values($1,$2,$3,$3,150,1,'','', 'pending',200)",
    )
    .bind(Uuid::now_v7())
    .bind(branch)
    .bind(second)
    .execute(&n.f.pool)
    .await
    .unwrap();
    sqlx::query("update executions set state='stopped' where id=$1")
        .bind(execution)
        .execute(&n.f.pool)
        .await
        .unwrap();
    executions::start(&n.f.pool, n.f.owner, branch, Uuid::now_v7())
        .await
        .unwrap();
    let (start, recipe, native): (Value, Option<Value>, Option<String>) = sqlx::query_as(
        "select c.payload, e.fork_recipe, e.native_conversation_id
           from executions e
           join commands c on c.execution_id=e.id and c.kind='start_execution'
          where e.conversation_id=$1
          order by e.generation desc, c.created_at desc limit 1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert!(
        start.get("fork_recipe").is_none(),
        "a spent recipe is not offered again: {start}"
    );
    assert_eq!(recipe, None);
    assert_eq!(native, None);
}

/// Откат принятой нативной ветки отгораживает родную сессию ребёнка: свежее исполнение
/// поднимается текстом, хотя первый ввод давно принят.
async fn a_rewind_of_an_accepted_native_branch_starts_text(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, execution) = n.branched("шаг").await;
    let (first, _) = n.first_input(branch).await;
    n.accept_native_child(branch, execution, "child-session", "child-cut")
        .await;
    sqlx::query(
        "insert into conversation_rewinds
           (id,conversation_id,input_id,cut_input_id,from_seq,fence_generation,excerpt,
            restore_text,state,created_seq)
         values($1,$2,$3,$3,150,1,'','', 'pending',200)",
    )
    .bind(Uuid::now_v7())
    .bind(branch)
    .bind(first)
    .execute(&n.f.pool)
    .await
    .unwrap();
    sqlx::query("update executions set state='stopped' where id=$1")
        .bind(execution)
        .execute(&n.f.pool)
        .await
        .unwrap();
    executions::start(&n.f.pool, n.f.owner, branch, Uuid::now_v7())
        .await
        .unwrap();
    let (start, recipe, native): (Value, Option<Value>, Option<String>) = sqlx::query_as(
        "select c.payload, e.fork_recipe, e.native_conversation_id
           from executions e
           join commands c on c.execution_id=e.id and c.kind='start_execution'
          where e.conversation_id=$1
          order by e.generation desc, c.created_at desc limit 1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert!(
        start.get("fork_recipe").is_none(),
        "the rewind start must not fork the source again: {start}"
    );
    assert_eq!(recipe, None);
    assert_eq!(native, None);
    let path = n.path(branch).await;
    assert_eq!(path.0, "native", "the branch origin is unchanged: {path:?}");
}

/// и записи тредов. Ветки при этом переживают источник.
async fn delete_source(n: &Native) {
    let key = Uuid::now_v7().to_string();
    deletion::trash(&n.f.pool, n.f.owner, n.id, &key, Uuid::now_v7())
        .await
        .unwrap();
    deletion::purge_retained(
        &n.f.pool,
        None,
        n.f.owner,
        n.id,
        chrono::Utc::now() + chrono::TimeDelta::seconds(1),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
}

/// Рецепт форка у ветки и у её последнего исполнения; `None` — рецепта нет.
async fn branch_recipe(
    n: &Native,
    branch: Uuid,
) -> (Option<String>, Option<String>, Option<Value>) {
    let (native, cut): (Option<String>, Option<String>) = sqlx::query_as(
        "select fork_native_session_id,fork_cut from conversation_branches where conversation_id=$1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    let recipe: Option<Value> = sqlx::query_scalar(
        "select fork_recipe from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    (native, cut, recipe)
}

/// Старт ещё не уходил с хаба: удаление источника переводит ветку в текст.
async fn deleting_the_source_before_the_start_is_sent_makes_the_branch_text(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, _) = n.branched("продолжай").await;
    delete_source(&n).await;
    assert_eq!(n.path(branch).await, ("text".into(), "fork_failed".into()));
    assert_eq!(branch_recipe(&n, branch).await, (None, None, None));
    let start: Option<Value> = sqlx::query_scalar(
        "select payload->'fork_recipe' from commands
          where kind='start_execution' and conversation_id=$1",
    )
    .bind(branch)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(start, None);
}

/// Захваченный, но ещё не отправленный старт уже мог уйти воркеру: путь не меняется,
/// а отказ форка разберёт обычная сверка.
async fn deleting_the_source_keeps_a_claimed_start_native(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, _) = n.branched("продолжай").await;
    sqlx::query(
        "update commands set dispatch_claimed_at=now()
          where kind='start_execution' and conversation_id=$1",
    )
    .bind(branch)
    .execute(&n.f.pool)
    .await
    .unwrap();
    delete_source(&n).await;
    assert_eq!(n.path(branch).await, ("native".into(), String::new()));
    let (native, cut, recipe) = branch_recipe(&n, branch).await;
    assert_eq!(native.as_deref(), Some(NATIVE_SESSION));
    assert_eq!(cut.as_deref(), Some(CUT));
    assert_eq!(recipe.as_ref().unwrap()["cut"], CUT);
}

/// Отданный первому вводу воркер не вернуть: ветка остаётся нативной, а не текст, и
/// пробуждение не поднимает пустую сессию.
async fn deleting_the_source_keeps_a_transmitting_start_native(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, execution) = n.branched("продолжай").await;
    let (first, _) = n.first_input(branch).await;
    sqlx::query(
        "update commands c set execution_id=$2 from inputs i where i.id=$1 and c.id=i.command_id",
    )
    .bind(first)
    .bind(execution)
    .execute(&n.f.pool)
    .await
    .unwrap();
    sqlx::query("update inputs set state='transmitting' where id=$1")
        .bind(first)
        .execute(&n.f.pool)
        .await
        .unwrap();
    delete_source(&n).await;
    assert_eq!(n.path(branch).await, ("native".into(), String::new()));
    let (native, cut, _) = branch_recipe(&n, branch).await;
    assert_eq!(native.as_deref(), Some(NATIVE_SESSION));
    assert_eq!(cut.as_deref(), Some(CUT));
    let error = executions::start(&n.f.pool, n.f.owner, branch, Uuid::now_v7())
        .await
        .unwrap_err();
    assert!(
        matches!(error, executions::ExecutionError::BranchUnconfirmed),
        "{error:?}"
    );
}

/// Приём не подтверждён: та же граница, что у передачи, — старт отказывает даже после
/// удаления источника.
async fn deleting_the_source_keeps_an_unconfirmed_start_native(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, execution) = n.branched("продолжай").await;
    let (first, _) = n.first_input(branch).await;
    sqlx::query(
        "update commands c set execution_id=$2 from inputs i where i.id=$1 and c.id=i.command_id",
    )
    .bind(first)
    .bind(execution)
    .execute(&n.f.pool)
    .await
    .unwrap();
    sqlx::query("update inputs set state='acceptance_unconfirmed' where id=$1")
        .bind(first)
        .execute(&n.f.pool)
        .await
        .unwrap();
    delete_source(&n).await;
    assert_eq!(n.path(branch).await, ("native".into(), String::new()));
    let (native, cut, _) = branch_recipe(&n, branch).await;
    assert_eq!(native.as_deref(), Some(NATIVE_SESSION));
    assert_eq!(cut.as_deref(), Some(CUT));
    let error = executions::start(&n.f.pool, n.f.owner, branch, Uuid::now_v7())
        .await
        .unwrap_err();
    assert!(
        matches!(error, executions::ExecutionError::BranchUnconfirmed),
        "{error:?}"
    );
}

/// Принятый первый ввод: ребёнок уже живёт своей сессией, снимать рецепт поздно.
async fn deleting_the_source_keeps_an_accepted_child_native(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, execution) = n.branched("продолжай").await;
    n.accept_native_child(branch, execution, "child-session", "child-cut")
        .await;
    delete_source(&n).await;
    assert_eq!(n.path(branch).await, ("native".into(), String::new()));
    let (native, cut, _) = branch_recipe(&n, branch).await;
    assert_eq!(native.as_deref(), Some(NATIVE_SESSION));
    assert_eq!(cut.as_deref(), Some(CUT));
}

async fn record_fork_cut_in_tx_checks(pool: PgPool) {
    let n = Native::new(pool).await;
    sqlx::query("delete from input_fork_cuts where input_id=$1")
        .bind(n.input)
        .execute(&n.f.pool)
        .await
        .unwrap();
    sqlx::query(
        "update commands c set execution_id=$2
           from inputs i where i.id=$1 and c.id=i.command_id",
    )
    .bind(n.input)
    .bind(n.execution)
    .execute(&n.f.pool)
    .await
    .unwrap();
    let (command, attempt): (Uuid, i32) = sqlx::query_as(
        "select c.id,c.dispatch_attempt from commands c join inputs i on i.command_id=c.id
          where i.id=$1",
    )
    .bind(n.input)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    let count = |pool: PgPool, input: Uuid| async move {
        let count: i64 =
            sqlx::query_scalar("select count(*) from input_fork_cuts where input_id=$1")
                .bind(input)
                .fetch_one(&pool)
                .await
                .unwrap();
        count
    };
    let record = |fact: InputAccepted| {
        let pool = n.f.pool.clone();
        let machine = n.f.machine;
        async move {
            let mut tx = pool.begin().await.unwrap();
            canterlot_hub::ingest::record_fork_cut_in_tx(&mut tx, machine, &fact)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
    };

    // Валидная точка и повтор: точка одна.
    record(cut_fact(
        command,
        attempt,
        n.execution,
        "claude_code",
        NATIVE_SESSION,
        CUT,
    ))
    .await;
    assert_eq!(count(n.f.pool.clone(), n.input).await, 1);
    record(cut_fact(
        command,
        attempt,
        n.execution,
        "claude_code",
        NATIVE_SESSION,
        CUT,
    ))
    .await;
    assert_eq!(count(n.f.pool.clone(), n.input).await, 1);

    let reset = || {
        let pool = n.f.pool.clone();
        let input = n.input;
        async move {
            sqlx::query("delete from input_fork_cuts where input_id=$1")
                .bind(input)
                .execute(&pool)
                .await
                .unwrap();
        }
    };

    // Чужой харнесс, попытка или исполнение точки не дают.
    reset().await;
    record(cut_fact(
        command,
        attempt,
        n.execution,
        "codex",
        NATIVE_SESSION,
        CUT,
    ))
    .await;
    assert_eq!(count(n.f.pool.clone(), n.input).await, 0);
    record(cut_fact(
        command,
        attempt + 1,
        n.execution,
        "claude_code",
        NATIVE_SESSION,
        CUT,
    ))
    .await;
    assert_eq!(count(n.f.pool.clone(), n.input).await, 0);
    record(cut_fact(
        command,
        attempt,
        Uuid::now_v7(),
        "claude_code",
        NATIVE_SESSION,
        CUT,
    ))
    .await;
    assert_eq!(count(n.f.pool.clone(), n.input).await, 0);
    // Родная сессия точки должна совпасть с сессией исполнения.
    record(cut_fact(
        command,
        attempt,
        n.execution,
        "claude_code",
        "another-session",
        CUT,
    ))
    .await;
    assert_eq!(count(n.f.pool.clone(), n.input).await, 0);

    // Вливание точки не несёт.
    let steer = Uuid::now_v7();
    sqlx::query(
        "insert into commands
           (id,machine_id,conversation_id,kind,delivery_state,dispatch_attempt,execution_id,payload)
         values($1,$2,$3,'steer_input','pending',1,$4,$5)",
    )
    .bind(steer)
    .bind(n.f.machine)
    .bind(n.id)
    .bind(n.execution)
    .bind(json!({"target_command_id": command, "target_dispatch_attempt": attempt}))
    .execute(&n.f.pool)
    .await
    .unwrap();
    record(cut_fact(
        steer,
        attempt,
        n.execution,
        "claude_code",
        NATIVE_SESSION,
        CUT,
    ))
    .await;
    assert_eq!(count(n.f.pool.clone(), n.input).await, 0);

    // Поздний приём: точка появляется только вместе с принятым вводом.
    sqlx::query("update inputs set state='acceptance_unconfirmed' where id=$1")
        .bind(n.input)
        .execute(&n.f.pool)
        .await
        .unwrap();
    record(cut_fact(
        command,
        attempt,
        n.execution,
        "claude_code",
        NATIVE_SESSION,
        CUT,
    ))
    .await;
    assert_eq!(count(n.f.pool.clone(), n.input).await, 0);
    sqlx::query("update inputs set state='accepted' where id=$1")
        .bind(n.input)
        .execute(&n.f.pool)
        .await
        .unwrap();
    record(cut_fact(
        command,
        attempt,
        n.execution,
        "claude_code",
        NATIVE_SESSION,
        CUT,
    ))
    .await;
    assert_eq!(count(n.f.pool.clone(), n.input).await, 1);

    // Испорченный идентификатор — это отсутствие точки, а не ошибка приёма.
    reset().await;
    let mut broken = cut_fact(
        command,
        attempt,
        n.execution,
        "claude_code",
        NATIVE_SESSION,
        CUT,
    );
    broken.fork_cut.as_mut().unwrap().execution_id = "not-a-uuid".into();
    record(broken).await;
    assert_eq!(count(n.f.pool.clone(), n.input).await, 0);

    // Отброшенная квитанция точку не заводит.
    sqlx::query("update inputs set state='rejected' where id=$1")
        .bind(n.input)
        .execute(&n.f.pool)
        .await
        .unwrap();
    record(cut_fact(
        command,
        attempt,
        n.execution,
        "claude_code",
        NATIVE_SESSION,
        CUT,
    ))
    .await;
    assert_eq!(count(n.f.pool.clone(), n.input).await, 0);
}

/// Настоящее рукопожатие: возможности нативного форка приходят в `Hello`, остаются в
/// реестре и доходят до решения о ветке. Подставленное соединение (`connect_for_tests`)
/// эту дорогу не проверяет: оно минует фильтр хаба.
#[tokio::test]
async fn a_real_hello_negotiates_native_fork_up_to_the_branch_decision() -> TestResult {
    let pool = testkit::db().await;
    let hub = testkit::spawn_test_hub_http(
        pool.clone(),
        HubTimers::default(),
        testkit::test_http_config(),
    )
    .await;
    let mut f = Fixture::new(pool.clone()).await;
    f.client = TestClient::in_process(http::router(hub.app().clone())).as_owner();
    let machine = f.machine;
    let n = Native::with_fixture(f).await;

    let hello = Hello {
        installation_id: hub.installation.installation_id.to_string(),
        machine_id: machine.to_string(),
        restore_generation: hub.installation.restore_generation.to_string(),
        protocol_version: PROTOCOL_VERSION,
        connection_id: Uuid::now_v7().to_string(),
        cj_journal_id: Uuid::now_v7().to_string(),
        boot_id: Uuid::now_v7().to_string(),
        stream_kind: StreamKind::Control as i32,
        optional_capabilities: claude_caps()
            .into_iter()
            .chain([fork_at_capability("codex")])
            .collect(),
        ..Default::default()
    };
    let token = canterlot_hub::machines::rotate_token(&pool, machine, false, true)
        .await?
        .unwrap();
    let endpoint = Endpoint::from_shared(format!("https://{}", hub.addr))?.tls_config(
        ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(&hub.pki.ca_pem))
            .domain_name("localhost"),
    )?;
    let (tx, rx) = mpsc::channel(8);
    tx.send(ControlUp {
        msg: Some(control_up::Msg::Hello(hello)),
    })
    .await?;
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse()?);
    let mut client = worker_control_client::WorkerControlClient::new(endpoint.connect().await?);
    let mut control = client.control(req).await?.into_inner();
    let reply = control.message().await?.expect("hello reply");
    let Some(control_down::Msg::HelloReply(HelloReply {
        result: Some(hello_reply::Result::Accepted(accepted)),
    })) = reply.msg
    else {
        panic!("hello not accepted: {reply:?}");
    };
    for harness in ["claude_code", "codex"] {
        let capability = fork_at_capability(harness);
        assert!(
            accepted.capabilities.contains(&capability),
            "the hub dropped {capability}: {:?}",
            accepted.capabilities
        );
        assert!(
            hub.registry.has_capability(machine, &capability),
            "the registry lost {capability}"
        );
    }

    // Та же согласованная возможность доходит до решения о ветке.
    let response = n.create(n.body(n.input, "продолжай")).await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    let branch = id_of(&response.json::<Value>()["conversation_id"]);
    assert_eq!(n.path(branch).await, ("native".into(), String::new()));

    drop(control);
    hub.shutdown.send(()).unwrap();
    hub.join.await??;
    Ok(())
}

#[tokio::test]
async fn native_branch_table() {
    let pool = testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        native_start_path,
        the_start_command_carries_the_negotiated_fork_flag,
        every_condition_must_hold,
        a_rewind_after_the_message_fences_it,
        a_steered_input_has_no_cut,
        a_prefix_inside_the_cut_is_text,
        a_rewind_seeded_input_is_prefix_inside_cut,
        compaction_and_media_close_the_native_path,
        an_image_history_uses_the_harness_flag,
        a_branch_of_a_native_branch_sees_inherited_images,
        native_first_input_carries_only_words_and_attachments,
        a_text_branch_still_carries_the_preface,
        an_attachment_only_edit_reaches_a_native_branch,
        a_native_branch_of_a_native_branch,
        a_recreated_start_keeps_the_recipe_until_acceptance,
        acceptance_persists_the_consumed_recipe,
        a_rewind_of_an_accepted_native_branch_starts_text,
        a_rewind_after_another_input_was_accepted_does_not_refork,
        a_claimed_start_keeps_its_path_until_the_worker_confirms,
        a_fresh_claim_without_the_capability_flips_to_text,
        a_claimed_start_refused_without_capability_recreates_as_text,
        a_claimed_start_keeps_its_cut_until_the_worker_confirms,
        an_accepted_child_is_not_revalidated_by_a_later_start,
        an_unconfirmed_first_input_refuses_a_new_start,
        fork_failed_before_transmission_recreates_as_text,
        fork_failed_after_transmission_is_not_recreated,
        a_terminal_fork_failure_without_a_recipe_is_not_recreated,
        a_terminal_fork_failed_fact_restarts_the_branch_as_text,
        a_terminal_fork_failed_fact_after_the_rejection_changes_nothing,
        first_input_rejection_falls_back_to_text,
        input_fork_failed_restarts_as_text,
        input_fork_failed_after_transmission_is_not_requeued,
        a_cancelled_first_input_is_not_requeued_on_fork_failure,
        a_trashed_branch_falls_back_without_a_note,
        deleting_the_source_before_the_start_is_sent_makes_the_branch_text,
        deleting_the_source_keeps_a_claimed_start_native,
        deleting_the_source_keeps_a_transmitting_start_native,
        deleting_the_source_keeps_an_unconfirmed_start_native,
        deleting_the_source_keeps_an_accepted_child_native,
        record_fork_cut_in_tx_checks,
        a_legacy_claude_cut_repeat_keeps_the_first_and_does_not_poison,
        a_conflicted_cut_flips_a_pending_start_to_text,
        a_claimed_start_keeps_its_recipe_after_a_cut_conflict,
    );
}

/// Старый путь `InputAccepted` у Claude/Codex не получил конфликтной семантики: повторная
/// точка не даёт ни новой строки, ни признака недостоверности, первая остаётся.
async fn a_legacy_claude_cut_repeat_keeps_the_first_and_does_not_poison(pool: PgPool) {
    let n = Native::new(pool).await;
    let (command, attempt): (Uuid, i32) = sqlx::query_as(
        "select c.id,c.dispatch_attempt from commands c join inputs i on i.command_id=c.id
          where i.id=$1",
    )
    .bind(n.input)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    sqlx::query(
        "update commands c set execution_id=$2
           from inputs i where i.id=$1 and c.id=i.command_id",
    )
    .bind(n.input)
    .bind(n.execution)
    .execute(&n.f.pool)
    .await
    .unwrap();
    let record = |fact: InputAccepted| {
        let pool = n.f.pool.clone();
        let machine = n.f.machine;
        async move {
            let mut tx = pool.begin().await.unwrap();
            canterlot_hub::ingest::record_fork_cut_in_tx(&mut tx, machine, &fact)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
    };
    let stored = |pool: PgPool, input: Uuid| async move {
        sqlx::query_as::<_, (String, bool)>(
            "select cut,conflicted from input_fork_cuts where input_id=$1",
        )
        .bind(input)
        .fetch_one(&pool)
        .await
        .unwrap()
    };

    // Другая допустимая точка того же ввода не переписывает первую и не ставит конфликт.
    record(cut_fact(
        command,
        attempt,
        n.execution,
        "claude_code",
        NATIVE_SESSION,
        "another-cut",
    ))
    .await;
    assert_eq!(stored(n.f.pool.clone(), n.input).await, (CUT.into(), false));

    // Невалидная попытка и повтор исходной точки тоже ничего не меняют.
    record(cut_fact(
        command,
        attempt + 1,
        n.execution,
        "claude_code",
        NATIVE_SESSION,
        "third-cut",
    ))
    .await;
    record(cut_fact(
        command,
        attempt,
        n.execution,
        "claude_code",
        NATIVE_SESSION,
        CUT,
    ))
    .await;
    assert_eq!(stored(n.f.pool.clone(), n.input).await, (CUT.into(), false));

    // Прежний путь не получил нового предела в 1024 байта.
    sqlx::query("delete from input_fork_cuts where input_id=$1")
        .bind(n.input)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let long = "х".repeat(2048);
    record(cut_fact(
        command,
        attempt,
        n.execution,
        "claude_code",
        NATIVE_SESSION,
        &long,
    ))
    .await;
    assert_eq!(stored(n.f.pool.clone(), n.input).await, (long, false));

    // Для решения о ветке точка по-прежнему нативная.
    let preview = n.preview(n.input, "claude_code", NATIVE_MODEL).await;
    assert_eq!(preview["start_path"], "native");
    assert_eq!(preview["start_reason"], Value::Null);
}

/// Перепроверка перед свежей выдачей видит конфликт как отсутствие точки и переводит
/// ещё не ушедший старт в текст.
async fn a_conflicted_cut_flips_a_pending_start_to_text(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, _) = n.branched("продолжай").await;
    let (command, _, _) = n.start_command(branch).await;
    let row: CommandRow = sqlx::query_as("select * from commands where id=$1")
        .bind(command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    sqlx::query("update input_fork_cuts set conflicted=true where input_id=$1")
        .bind(n.input)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let claim = claim_for_send_with_capabilities(&n.f.pool, &row, &claude_caps())
        .await
        .unwrap()
        .unwrap();
    assert!(claim.newly_claimed);
    assert!(claim.row.payload.get("fork_recipe").is_none());
    assert_eq!(n.path(branch).await, ("text".into(), "no_cut_point".into()));
}

/// Уже выданный рецепт не заменяется задним числом: конфликт точки виден только свежей
/// выдаче, а захваченный старт живёт с тем, что воркер мог уже применить.
async fn a_claimed_start_keeps_its_recipe_after_a_cut_conflict(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, _) = n.branched("продолжай").await;
    let (command, attempt, _) = n.start_command(branch).await;
    let row: CommandRow = sqlx::query_as("select * from commands where id=$1")
        .bind(command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    let first = claim_for_send_with_capabilities(&n.f.pool, &row, &claude_caps())
        .await
        .unwrap()
        .unwrap();
    assert!(first.newly_claimed);
    assert_eq!(first.row.payload["fork_recipe"]["cut"], CUT);
    sqlx::query("update input_fork_cuts set conflicted=true where input_id=$1")
        .bind(n.input)
        .execute(&n.f.pool)
        .await
        .unwrap();
    let again = claim_for_send_with_capabilities(&n.f.pool, &row, &claude_caps())
        .await
        .unwrap()
        .unwrap();
    assert!(!again.newly_claimed);
    assert_eq!(again.row.payload["fork_recipe"]["cut"], CUT);
    assert_eq!(again.row.dispatch_attempt, attempt);
    assert_eq!(n.path(branch).await.0, "native");
}
