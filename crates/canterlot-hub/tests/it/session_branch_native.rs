//! «Ветка отсюда» нативно: точка разреза, решение «нативно или текстом», первый ввод,
//! перепроверка перед стартом и запасной текстовый путь.

use axum::http::Method;
use canterlot_hub::{
    delivery::{
        dispatch::{self, DispatchOutcome, GateInputs},
        receipts::{InputReceipt, apply_input_receipt},
    },
    executions,
    model::ExecutionState,
    outbox::{CommandRow, claim_for_send_with_capabilities},
    session::{CAPABILITY_FORK_AT_V1, TestLease},
    testkit::{self, TestResponse},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::cases::{Snapshot, restore, run_cases};
use crate::support::task9::Fixture;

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
            _lease: Some(lease),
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
        let DispatchOutcome::Dispatched { command_id, .. } =
            dispatch::dispatch_next(&self.f.pool, conversation, gate, Uuid::now_v7())
                .await
                .unwrap()
        else {
            panic!("first input not dispatched");
        };
        sqlx::query_scalar("select payload->'content' from commands where id=$1")
            .bind(command_id)
            .fetch_one(&self.f.pool)
            .await
            .unwrap()
    }
}

async fn seed_harness(pool: &PgPool, machine: Uuid, harness: &str, images: bool) {
    sqlx::query(
        "insert into machine_harnesses
           (machine_id,harness,provider,title,images,settings_midsession,permission_modes,
            models,settings_midsession_effort)
         values($1,$2,$2,$2,$3,true,'[\"bypass\"]'::jsonb,
                jsonb_build_array(jsonb_build_object(
                  'id',$4,'title',$4,'efforts',jsonb_build_array('low','high'),
                  'images',$3)),true)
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
    // Модель без картинок в каталоге.
    sqlx::query(
        "update machine_harnesses set models=jsonb_build_array(jsonb_build_object(
           'id',$2,'title',$2,'efforts',jsonb_build_array('low'),'images',false))
          where machine_id=$1 and harness='claude_code'",
    )
    .bind(n.f.machine)
    .bind(NATIVE_MODEL)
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

async fn dispatch_revalidates_on_the_executing_connection(pool: PgPool) {
    let n = Native::new(pool).await;
    let (branch, _) = n.branched("продолжай").await;
    let (command, _, _) = n.start_command(branch).await;
    let row: CommandRow = sqlx::query_as("select * from commands where id=$1")
        .bind(command)
        .fetch_one(&n.f.pool)
        .await
        .unwrap();
    // Первая очередь: возможность ещё есть, рецепт остаётся.
    let first = claim_for_send_with_capabilities(&n.f.pool, &row, &claude_caps())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.row.payload["fork_recipe"]["cut"], CUT);
    // Повторная выдача на соединении без возможности: ветка становится текстовой.
    let second = claim_for_send_with_capabilities(&n.f.pool, &row, &caps_without_fork())
        .await
        .unwrap()
        .unwrap();
    assert!(
        second.row.payload.get("fork_recipe").is_none(),
        "{}",
        second.row.payload
    );
    assert_eq!(n.path(branch).await.0, "text");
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
            .is_some_and(|text| text.contains("fork_failed")),
        "{note:?}"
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

#[tokio::test]
async fn native_branch_table() {
    let pool = testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        native_start_path,
        every_condition_must_hold,
        a_rewind_after_the_message_fences_it,
        a_steered_input_has_no_cut,
        a_prefix_inside_the_cut_is_text,
        compaction_and_media_close_the_native_path,
        native_first_input_carries_only_words_and_attachments,
        a_text_branch_still_carries_the_preface,
        an_attachment_only_edit_reaches_a_native_branch,
        a_native_branch_of_a_native_branch,
        a_recreated_start_keeps_the_recipe_until_acceptance,
        dispatch_revalidates_on_the_executing_connection,
        fork_failed_before_transmission_recreates_as_text,
        fork_failed_after_transmission_is_not_recreated,
        first_input_rejection_falls_back_to_text,
    );
}
