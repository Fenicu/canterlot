//! «Ветка отсюда»: новая сессия с историей строго до сообщения владельца и рабочей
//! копией на коммите его хода.

use std::sync::atomic::{AtomicI64, Ordering};

use axum::http::Method;
use canterlot_hub::{
    delivery::{
        dispatch::{self, DispatchOutcome, GateInputs},
        receipts::{InputReceipt, apply_input_receipt, apply_run_finished},
    },
    executions,
    model::ExecutionState,
    testkit::TestResponse,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::cases::{Snapshot, restore, run_cases};
use crate::support::task9::{Fixture, error_code};

const PREFACE: &str = "Это ветка разговора из сессии «Разбор очереди».";
const SEPARATOR: &str = "Сообщение, с которого начинается ветка:";
const EXCERPT_LIMIT: usize = 48 * 1024;
const COMMIT: &str = "1111111111111111111111111111111111111111";
const LATER_COMMIT: &str = "2222222222222222222222222222222222222222";

/// Место в ленте исходной сессии: общий счётчик случаев, порядок важен, а не значения.
static SEQ: AtomicI64 = AtomicI64::new(1_000);

fn next_seq() -> i64 {
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Исходная сессия: своя машина с рабочими копиями и разговор в репозитории.
struct Source {
    f: Fixture,
    id: Uuid,
    execution: Uuid,
    _lease: canterlot_hub::session::TestLease,
}

impl Source {
    async fn new(pool: PgPool) -> Self {
        let f = Fixture::new(pool).await;
        let lease = f.state.registry.connect_for_tests(
            f.machine,
            &["pilot_v1", "instructions_v1", "session_tools_v1"].map(str::to_owned),
        );
        sqlx::query(
            "update machines set availability='available',limits_ok=true,
               worktree_root='/data/worktrees' where id=$1",
        )
        .bind(f.machine)
        .execute(&f.pool)
        .await
        .unwrap();
        let id = f.conversation;
        sqlx::query(
            "update conversations set title='Разбор очереди',title_source='user',
               workdir='/tmp/repo',model='synthetic-small',effort='high',permission_mode='bypass'
             where id=$1",
        )
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
        let execution = Uuid::now_v7();
        sqlx::query(
            "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'stopped')",
        )
        .bind(execution)
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
        Self {
            f,
            id,
            execution,
            _lease: lease,
        }
    }

    async fn submitted(&self, text: &str, attachments: &[Uuid]) -> Uuid {
        let response = self
            .f
            .submit_to(self.id, &Uuid::now_v7().to_string(), text, attachments)
            .await;
        assert_eq!(response.status, 201, "{:?}", response.body);
        id(&response.json::<Value>()["input_id"])
    }

    /// Доставленный ввод владельца на своём месте ленты.
    async fn said_with(&self, text: &str, attachments: &[Uuid]) -> Uuid {
        let input = self.submitted(text, attachments).await;
        sqlx::query("update inputs set state='accepted',feed_seq=$2 where id=$1")
            .bind(input)
            .bind(next_seq())
            .execute(&self.f.pool)
            .await
            .unwrap();
        input
    }

    async fn said(&self, text: &str) -> Uuid {
        self.said_with(text, &[]).await
    }

    /// Доставленный ввод не от владельца: тот же ввод, но с `origin` хаба.
    async fn heard(&self, text: &str, origin: Value) -> Uuid {
        let input = self.said(text).await;
        sqlx::query("update inputs set origin=$2 where id=$1")
            .bind(input)
            .bind(origin)
            .execute(&self.f.pool)
            .await
            .unwrap();
        input
    }

    async fn block(&self, kind: &str, tool: Option<&str>, summary: Option<&str>, content: &str) {
        self.agent_block("main", None, kind, tool, summary, content)
            .await;
    }

    async fn agent_block(
        &self,
        agent: &str,
        parent: Option<Uuid>,
        kind: &str,
        tool: Option<&str>,
        summary: Option<&str>,
        content: &str,
    ) {
        sqlx::query(
            "insert into blocks(block_id,execution_id,conversation_id,kind,state,rev,content,
                                agent,parent_block_id,tool_name,summary,created_seq)
             values($1,$2,$3,$4,'final',1,$5,$6,$7,$8,$9,$10)",
        )
        .bind(Uuid::now_v7())
        .bind(self.execution)
        .bind(self.id)
        .bind(kind)
        .bind(content)
        .bind(agent)
        .bind(parent)
        .bind(tool)
        .bind(summary)
        .bind(next_seq())
        .execute(&self.f.pool)
        .await
        .unwrap();
    }

    async fn answered(&self, text: &str) {
        self.block("text", None, None, text).await;
    }

    async fn command_of(&self, input: Uuid) -> Uuid {
        sqlx::query_scalar("select command_id from inputs where id=$1")
            .bind(input)
            .fetch_one(&self.f.pool)
            .await
            .unwrap()
    }

    /// Ход, ответивший на ввод, с фактами git.
    async fn run(&self, input: Uuid, git: Option<Value>) {
        let command = self.command_of(input).await;
        sqlx::query(
            "insert into runs(input_command_id,execution_id,conversation_id,git)
             values($1,$2,$3,$4)",
        )
        .bind(command)
        .bind(self.execution)
        .bind(self.id)
        .bind(git)
        .execute(&self.f.pool)
        .await
        .unwrap();
    }

    /// Рабочая копия исходной сессии, как у делегата или прежней ветки.
    async fn in_worktree(&self, state: &str, branch_kept: Option<bool>) {
        sqlx::query("update conversations set workdir=$2,worktree=$3 where id=$1")
            .bind(self.id)
            .bind(format!("/data/worktrees/{}", self.id))
            .bind(json!({
                "source_workdir": "/tmp/repo",
                "path": format!("/data/worktrees/{}", self.id),
                "branch": "canterlot/0000aaaa",
                "base": "HEAD",
                "state": state,
                "detail": null,
                "branch_kept": branch_kept,
            }))
            .execute(&self.f.pool)
            .await
            .unwrap();
    }

    async fn preview_of(&self, conversation: Uuid, input: Uuid) -> TestResponse {
        self.f
            .client
            .send(
                Method::GET,
                &format!("/api/v1/conversations/{conversation}/branch?at={input}"),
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

    fn body(&self, from: Uuid, input: Uuid, text: &str) -> Value {
        json!({
            "machine_id": self.f.machine,
            "harness": "synthetic",
            "workdir": "/tmp/repo",
            "model": "synthetic-large",
            "effort": "high",
            "permission_mode": "bypass",
            "start": true,
            "branch_from": {"conversation_id": from, "input_id": input, "text": text},
        })
    }

    async fn create(&self, key: &str, body: Value) -> TestResponse {
        self.f
            .client
            .send(Method::POST, "/api/v1/conversations", Some(key), Some(body))
            .await
    }

    async fn branched(&self, from: Uuid, input: Uuid, text: &str) -> Uuid {
        let response = self
            .create(&Uuid::now_v7().to_string(), self.body(from, input, text))
            .await;
        assert_eq!(response.status, 201, "{:?}", response.body);
        id(&response.json::<Value>()["conversation_id"])
    }

    async fn history(&self, conversation: Uuid) -> Vec<Value> {
        let response = self
            .f
            .client
            .send(
                Method::GET,
                &format!("/api/v1/conversations/{conversation}/history"),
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

    /// Блоки первого ввода ветки: предисловие с историей и слова владельца.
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

    async fn deliver(&self, input: Uuid) {
        sqlx::query("update inputs set state='accepted',feed_seq=$2 where id=$1")
            .bind(input)
            .bind(1_000_000_000_i64 + next_seq())
            .execute(&self.f.pool)
            .await
            .unwrap();
    }

    async fn conversations(&self) -> i64 {
        self.f.count("select count(*) from conversations").await
    }
}

/// Полезная нагрузка `session_branched` по опубликованной схеме событий.
fn assert_matches_event_schema(payload: &Value) {
    let schema: Value =
        serde_json::from_str(include_str!("../../../../docs/api/events.schema.json")).unwrap();
    let mut one = schema["$defs"]["session_branched"]["properties"]["payload"].clone();
    one["$defs"] = schema["$defs"].clone();
    let validator = jsonschema::validator_for(&one).unwrap();
    assert!(validator.is_valid(payload), "{payload}");
}

fn id(value: &Value) -> Uuid {
    value.as_str().unwrap().parse().unwrap()
}

fn git(before: &str) -> Value {
    json!({"available": true, "head_before": before, "head_after": LATER_COMMIT})
}

fn reason(response: &TestResponse) -> String {
    response.json::<Value>()["error"]["details"]["reason"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

async fn preview_keeps_history_strictly_before_the_message(pool: PgPool) {
    let s = Source::new(pool).await;
    let first = s.said("Посмотри на очередь доставки").await;
    s.run(first, Some(git(LATER_COMMIT))).await;
    s.block("reasoning", None, None, "тайные размышления").await;
    s.block(
        "tool_call",
        Some("Read"),
        Some("src/queue.rs"),
        r#"{"file_path":"src/queue.rs"}"#,
    )
    .await;
    s.block(
        "tool_result",
        Some("Read"),
        None,
        "огромный вывод инструмента",
    )
    .await;
    s.block(
        "tool_call",
        Some("Bash"),
        None,
        "{\"command\":\n\"cargo test\"}",
    )
    .await;
    s.agent_block(
        "Explore",
        Some(Uuid::now_v7()),
        "text",
        None,
        None,
        "речь субагента",
    )
    .await;
    s.answered("Очередь теряет порядок при повторе.").await;
    let second = s.said("Исправь порядок").await;
    s.run(second, Some(git(COMMIT))).await;
    s.answered("Исправил.").await;
    s.said("А теперь тесты").await;

    let preview = s.preview(second).await;
    let excerpt = preview["excerpt"].as_str().unwrap();
    let expected = [
        "Посмотри на очередь доставки",
        "`Read` src/queue.rs",
        "`Bash` {\"command\": \"cargo test\"}",
        "Очередь теряет порядок при повторе.",
    ];
    let mut at = 0;
    for part in expected {
        let found = excerpt[at..]
            .find(part)
            .unwrap_or_else(|| panic!("{part} missing or out of order in {excerpt}"));
        at += found + part.len();
    }
    for absent in [
        "тайные размышления",
        "огромный вывод инструмента",
        "речь субагента",
        "Исправь порядок",
        "Исправил.",
        "А теперь тесты",
    ] {
        assert!(!excerpt.contains(absent), "{absent} leaked into {excerpt}");
    }
    assert_eq!(preview["excerpt_bytes"], excerpt.len());
    assert_eq!(preview["truncated"], false);
    assert_eq!(
        preview["message"],
        json!({"text": "Исправь порядок", "attachment_ids": [], "attachments": []})
    );
    assert_eq!(preview["conversation_id"], json!(s.id));
    assert_eq!(preview["input_id"], json!(second));
    assert_eq!(preview["title"], "Разбор очереди");
    assert_eq!(preview["machine_id"], json!(s.f.machine));
    assert_eq!(preview["harness"], "synthetic");
    assert_eq!(preview["model"], "synthetic-small");
    assert_eq!(preview["effort"], "high");
    assert_eq!(preview["permission_mode"], "bypass");
    assert_eq!(preview["workdir"], "/tmp/repo");
    assert_eq!(
        preview["base"],
        json!({"commit": COMMIT, "source": "message", "branch": null})
    );
}

/// OpenCode и Pi подписывают основного агента `orchestrator`: его ответы и вызовы — тоже
/// история.
async fn the_history_keeps_the_orchestrator_of_opencode_and_pi(pool: PgPool) {
    let s = Source::new(pool).await;
    s.said("вопрос").await;
    s.agent_block(
        "orchestrator",
        None,
        "text",
        None,
        None,
        "ответ оркестратора",
    )
    .await;
    s.agent_block(
        "orchestrator",
        None,
        "tool_call",
        Some("bash"),
        Some("ls оркестратора"),
        "{}",
    )
    .await;
    s.agent_block("explore", None, "text", None, None, "реплика потомка")
        .await;
    let target = s.said("следующее").await;
    let excerpt = s.preview(target).await["excerpt"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(excerpt.contains("ответ оркестратора"), "{excerpt}");
    assert!(excerpt.contains("ls оркестратора"), "{excerpt}");
    assert!(!excerpt.contains("реплика потомка"), "{excerpt}");
}

async fn the_history_names_what_other_sessions_said(pool: PgPool) {
    let s = Source::new(pool).await;
    let sender = Uuid::now_v7();
    let from = |kind: &str, title: &str| {
        json!({"kind": kind, "from": sender, "title": title, "harness": "synthetic",
               "model": "synthetic-small", "chain_depth": 1})
    };
    s.heard(
        "[canterlot] You were started by session \"Главная\" (id x). It is an agent.\n\nПочини очередь",
        from("spawn", "Главная"),
    )
    .await;
    s.answered("Берусь.").await;
    s.heard(
        "[canterlot] Message from session \"Соседняя\" (id x). This is another agent.\n\nНе трогай миграции",
        from("message", "Соседняя"),
    )
    .await;
    s.heard(
        "[canterlot] Session \"Помощник\" (id x) is now idle.\nFinal answer:\nтесты зелёные",
        from("event", "Помощник"),
    )
    .await;
    s.heard(
        "[canterlot] Message from a session that was deleted.\n\nслова удалённой",
        json!({"kind": "message", "chain_depth": 1, "sender_deleted": true}),
    )
    .await;
    // Без отправителя это сам хаб: будильник, толчок, заметка.
    s.heard("заметка хаба", json!({"kind": "event", "chain_depth": 0}))
        .await;
    s.heard("будильник", json!({"kind": "alarm", "chain_depth": 0}))
        .await;
    let note = s.heard("служебная строка", from("event", "Помощник")).await;
    sqlx::query("update inputs set service_note=true where id=$1")
        .bind(note)
        .execute(&s.f.pool)
        .await
        .unwrap();
    let rejected = s.heard("отклонённое", from("message", "Соседняя")).await;
    sqlx::query("update inputs set state='rejected' where id=$1")
        .bind(rejected)
        .execute(&s.f.pool)
        .await
        .unwrap();
    let target = s.said("дальше").await;

    let preview = s.preview(target).await;
    let excerpt = preview["excerpt"].as_str().unwrap();
    let expected = [
        "**Сессия «Главная»:**\nПочини очередь",
        "Берусь.",
        "**Сессия «Соседняя»:**\nНе трогай миграции",
        "**Сессия «Помощник»:**\n[canterlot] Session \"Помощник\"",
        "тесты зелёные",
        "**Удалённая сессия:**\nслова удалённой",
    ];
    let mut at = 0;
    for part in expected {
        let found = excerpt[at..]
            .find(part)
            .unwrap_or_else(|| panic!("{part} missing or out of order in {excerpt}"));
        at += found + part.len();
    }
    for absent in [
        "You were started by",
        "заметка хаба",
        "будильник",
        "служебная строка",
        "отклонённое",
        "**Владелец:**",
    ] {
        assert!(!excerpt.contains(absent), "{absent} leaked into {excerpt}");
    }
}

async fn preview_keeps_the_latest_part_of_a_long_history(pool: PgPool) {
    let s = Source::new(pool).await;
    s.said("самое первое сообщение").await;
    for number in 0..40 {
        s.answered(&format!(
            "ответ номер {number}.\n```\n{}\n```",
            "ю".repeat(2_000)
        ))
        .await;
    }
    let target = s.said("дальше").await;

    let preview = s.preview(target).await;
    let excerpt = preview["excerpt"].as_str().unwrap();
    assert!(excerpt.len() <= EXCERPT_LIMIT, "{}", excerpt.len());
    assert!(excerpt.len() > EXCERPT_LIMIT - 8 * 1024);
    assert_eq!(preview["truncated"], true);
    assert_eq!(preview["excerpt_bytes"], excerpt.len());
    let first_line = excerpt.lines().next().unwrap();
    assert!(
        first_line.starts_with("_Начало истории опущено") && first_line.contains("КБ"),
        "{first_line}"
    );
    assert!(excerpt.contains("ответ номер 39."));
    assert!(!excerpt.contains("самое первое сообщение"));
    assert!(!excerpt.contains("ответ номер 0."));
    // Обрез внутри блока кода не оставляет непарной ограды.
    let fences = excerpt
        .lines()
        .filter(|line| line.starts_with("```"))
        .count();
    assert_eq!(fences % 2, 0, "unbalanced code fences");
}

async fn base_falls_back_to_the_current_head(pool: PgPool) {
    let s = Source::new(pool).await;
    s.said("первое").await;
    let no_run = s.said("без хода").await;
    let no_git = s.said("ход без фактов").await;
    s.run(no_git, None).await;
    // Без хода и без фактов git каталог считается git: ветка по-прежнему получает копию.
    let current = json!({"commit": null, "source": "current_head", "branch": null});
    for input in [no_run, no_git] {
        assert_eq!(s.preview(input).await["base"], current);
    }
    let not_a_repo = s.said("каталог не под git").await;
    s.run(
        not_a_repo,
        Some(json!({"available": false, "head_before": ""})),
    )
    .await;
    // Факты git пришли и говорят, что прочитать репозиторий не вышло: каталог не под git.
    assert_eq!(
        s.preview(not_a_repo).await["base"],
        json!({"commit": null, "source": "no_git", "branch": null})
    );

    s.in_worktree("active", None).await;
    let preview = s.preview(no_run).await;
    assert_eq!(preview["workdir"], "/tmp/repo");
    assert_eq!(
        preview["base"],
        json!({"commit": null, "source": "current_head", "branch": "canterlot/0000aaaa"})
    );

    // Копию убрали вместе с веткой: остаётся последний известный HEAD сессии.
    s.in_worktree("removed", Some(false)).await;
    let preview = s.preview(no_run).await;
    assert_eq!(
        preview["base"],
        json!({"commit": null, "source": "current_head", "branch": null})
    );
    let last = s.said("последний ход").await;
    s.run(last, Some(git(COMMIT))).await;
    assert_eq!(
        s.preview(no_run).await["base"],
        json!({"commit": LATER_COMMIT, "source": "current_head", "branch": null})
    );
}

async fn a_worktree_that_was_never_a_repository_branches_in_place(pool: PgPool) {
    let s = Source::new(pool).await;
    let target = s.said("сообщение в домашнем каталоге").await;
    s.in_worktree("removed", Some(false)).await;
    sqlx::query(
        "update conversations
            set worktree=worktree||jsonb_build_object('detail','worktree_not_git')
          where id=$1",
    )
    .bind(s.id)
    .execute(&s.f.pool)
    .await
    .unwrap();

    let preview = s.preview(target).await;
    // Рабочая копия не появилась: ветка вернётся в исходный каталог, а не в путь копии.
    assert_eq!(preview["workdir"], "/tmp/repo");
    assert_eq!(
        preview["base"],
        json!({"commit": null, "source": "no_git", "branch": null})
    );
}

async fn session_sharing_a_worktree_branches_from_its_repository(pool: PgPool) {
    let s = Source::new(pool).await;
    let target = s.said("в чужой копии").await;
    let owner_of_copy = s.f.conversation().await;
    sqlx::query(
        "update conversations set workdir='/data/worktrees/shared',worktree=$2 where id=$1",
    )
    .bind(owner_of_copy)
    .bind(
        json!({"source_workdir": "/tmp/repo", "path": "/data/worktrees/shared",
                      "branch": "canterlot/0000bbbb", "base": "HEAD", "state": "active"}),
    )
    .execute(&s.f.pool)
    .await
    .unwrap();
    sqlx::query("update conversations set workdir='/data/worktrees/shared' where id=$1")
        .bind(s.id)
        .execute(&s.f.pool)
        .await
        .unwrap();

    let preview = s.preview(target).await;
    assert_eq!(preview["workdir"], "/tmp/repo");
    assert_eq!(preview["base"]["branch"], "canterlot/0000bbbb");
}

async fn a_message_sent_into_a_running_turn_takes_that_turns_commit(pool: PgPool) {
    let s = Source::new(pool).await;
    let running = s.said("долгая работа").await;
    s.run(running, Some(git(COMMIT))).await;
    s.answered("начал").await;
    let steered = s.said("и ещё вот это").await;
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,kind,delivery_state,payload,target_command_id)
         values($1,$2,$3,'steer_input','completed',$4,$5)",
    )
    .bind(Uuid::now_v7())
    .bind(s.f.machine)
    .bind(s.id)
    .bind(json!({"expected_running_command_id": s.command_of(running).await.to_string()}))
    .bind(s.command_of(steered).await)
    .execute(&s.f.pool)
    .await
    .unwrap();

    let preview = s.preview(steered).await;
    assert_eq!(preview["base"]["commit"], COMMIT);
    assert_eq!(preview["base"]["source"], "message");
    let excerpt = preview["excerpt"].as_str().unwrap();
    assert!(excerpt.contains("долгая работа") && excerpt.contains("начал"));
    assert!(!excerpt.contains("и ещё вот это"));
}

async fn only_a_delivered_owner_message_can_be_branched(pool: PgPool) {
    let s = Source::new(pool).await;
    let delivered = s.said("от владельца").await;
    let from_agent = s.said("от другой сессии").await;
    sqlx::query("update inputs set origin=$2 where id=$1")
        .bind(from_agent)
        .bind(json!({"kind": "message", "from": Uuid::now_v7()}))
        .execute(&s.f.pool)
        .await
        .unwrap();
    let note = s.said("служебная строка").await;
    sqlx::query("update inputs set service_note=true where id=$1")
        .bind(note)
        .execute(&s.f.pool)
        .await
        .unwrap();
    let queued = s.submitted("ещё в очереди", &[]).await;
    let rejected_before = s.said("агент это не получил").await;
    sqlx::query("update inputs set state='rejected' where id=$1")
        .bind(rejected_before)
        .execute(&s.f.pool)
        .await
        .unwrap();
    let other = s.f.conversation().await;

    for (conversation, input, status, code, why) in [
        (s.id, Uuid::now_v7(), 404, "not_found", ""),
        (other, delivered, 404, "not_found", ""),
        (Uuid::now_v7(), delivered, 404, "not_found", ""),
        (
            s.id,
            from_agent,
            409,
            "invalid_state",
            "branch_not_owner_input",
        ),
        (s.id, note, 409, "invalid_state", "branch_not_owner_input"),
        (
            s.id,
            queued,
            409,
            "invalid_state",
            "branch_input_not_delivered",
        ),
    ] {
        let response = s.preview_of(conversation, input).await;
        assert_eq!(response.status.as_u16(), status, "{:?}", response.body);
        assert_eq!(error_code(&response), code);
        assert_eq!(reason(&response), why);
    }
    let missing =
        s.f.client
            .send(
                Method::GET,
                &format!("/api/v1/conversations/{}/branch", s.id),
                None,
                None,
            )
            .await;
    assert_eq!(missing.status, 400, "{:?}", missing.body);

    let target = s.said("после отказов").await;
    let excerpt = s.preview(target).await["excerpt"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(excerpt.contains("от владельца"));
    // Ввод другой сессии в историю входит, хотя ветку с него начать нельзя.
    assert!(excerpt.contains("**Другая сессия:**\nот другой сессии"));
    // Служебные, отклонённые и не доставленные вводы в историю не входят.
    for absent in ["служебная строка", "ещё в очереди", "агент это не получил"]
    {
        assert!(!excerpt.contains(absent), "{absent} leaked into {excerpt}");
    }

    sqlx::query("update conversations set side_of=$2,side_kind='chat' where id=$1")
        .bind(s.id)
        .bind(other)
        .execute(&s.f.pool)
        .await
        .unwrap();
    let response = s.preview_of(s.id, delivered).await;
    assert_eq!(response.status, 409, "{:?}", response.body);
    assert_eq!(reason(&response), "branch_side_chat");
    let before = s.conversations().await;
    let response = s.create("side", s.body(s.id, delivered, "ветка")).await;
    assert_eq!(response.status, 409, "{:?}", response.body);
    assert_eq!(reason(&response), "branch_side_chat");
    assert_eq!(s.conversations().await, before);
}

async fn create_branches_into_a_new_worktree_with_the_history(pool: PgPool) {
    let s = Source::new(pool).await;
    let first = s.said("Посмотри на очередь").await;
    s.run(first, None).await;
    s.answered("Посмотрел.").await;
    let second = s.said("Исправь порядок").await;
    s.run(second, Some(git(COMMIT))).await;
    s.answered("Исправил.").await;
    let source_before = s.history(s.id).await;

    let mut body = s.body(s.id, second, "Исправь порядок и добавь тест");
    body["branch_from"]["excerpt"] = json!("подделанная история");
    let response = s.create("branch", body.clone()).await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    let created = response.json::<Value>();
    let branch = id(&created["conversation_id"]);
    let execution = id(&created["execution"]["execution_id"]);

    let (workdir, title, model, parent, depth, worktree): (
        String,
        String,
        String,
        Option<Uuid>,
        i32,
        Value,
    ) = sqlx::query_as(
        "select workdir,title,model,parent_conversation_id,spawn_depth,worktree
         from conversations where id=$1",
    )
    .bind(branch)
    .fetch_one(&s.f.pool)
    .await
    .unwrap();
    assert_eq!(workdir, format!("/data/worktrees/{branch}"));
    assert_ne!(workdir, "/tmp/repo");
    assert_eq!(title, "Исправь порядок и добавь тест");
    assert_eq!(model, "synthetic-large");
    assert_eq!((parent, depth), (None, 0));
    assert_eq!(worktree["source_workdir"], "/tmp/repo");
    assert_eq!(worktree["base"], COMMIT);
    assert_eq!(worktree["state"], "active");
    let start: Value = sqlx::query_scalar(
        "select payload from commands where kind='start_execution' and execution_id=$1",
    )
    .bind(execution)
    .fetch_one(&s.f.pool)
    .await
    .unwrap();
    assert_eq!(start["worktree"]["base"], COMMIT);
    assert_eq!(start["worktree"]["source_workdir"], "/tmp/repo");
    assert_eq!(start["workdir"], workdir);

    let (input, texts) = s.first_input(branch).await;
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(texts[0].starts_with(PREFACE), "{}", texts[0]);
    assert!(texts[0].contains("Посмотри на очередь") && texts[0].contains("Посмотрел."));
    assert!(texts[0].trim_end().ends_with(SEPARATOR), "{}", texts[0]);
    assert!(!texts[0].contains("подделанная история"));
    assert!(!texts[0].contains("Исправил."));
    assert!(!texts[0].contains("Исправь порядок"));
    assert_eq!(texts[1], "Исправь порядок и добавь тест");
    let origin: Option<Value> = sqlx::query_scalar("select origin from inputs where id=$1")
        .bind(input)
        .fetch_one(&s.f.pool)
        .await
        .unwrap();
    assert_eq!(origin, None, "the branch message is the owner's own");

    let (source, source_input, base, base_source): (Uuid, Uuid, Option<String>, String) =
        sqlx::query_as(
            "select source_conversation_id,source_input_id,base_commit,base_source
             from conversation_branches where conversation_id=$1",
        )
        .bind(branch)
        .fetch_one(&s.f.pool)
        .await
        .unwrap();
    assert_eq!((source, source_input), (s.id, second));
    assert_eq!(base.as_deref(), Some(COMMIT));
    assert_eq!(base_source, "message");

    let items = s.history(branch).await;
    assert_eq!(items.len(), 1, "the queued message is not in the feed yet");
    let item = &items[0];
    assert_eq!(item["kind"], "branch");
    assert_eq!(item["source_conversation_id"], json!(s.id));
    assert_eq!(item["source_input_id"], json!(second));
    assert_eq!(item["source_title"], "Разбор очереди");
    assert_eq!(item["input_id"], json!(input));
    assert_eq!(item["base_commit"], COMMIT);
    assert_eq!(item["base_source"], "message");
    assert!(item["id"].is_string() && item["created_at"].is_string());
    let event: Value =
        sqlx::query_scalar("select payload from events where kind='session_branched' and scope=$1")
            .bind(format!("conversation:{branch}"))
            .fetch_one(&s.f.pool)
            .await
            .unwrap();
    assert_eq!(event["id"], item["id"]);
    assert_eq!(event["input_id"], json!(input));
    assert_matches_event_schema(&event);

    s.deliver(input).await;
    let kinds: Vec<String> = s
        .history(branch)
        .await
        .iter()
        .map(|item| item["kind"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(kinds, ["branch", "input"]);
    let own =
        s.f.client
            .send(
                Method::GET,
                &format!("/api/v1/conversations/{branch}/inputs"),
                None,
                None,
            )
            .await
            .json::<Value>();
    assert_eq!(own["items"][0]["preview"], "Исправь порядок и добавь тест");
    assert_eq!(s.history(s.id).await, source_before, "source is untouched");

    let before = s.conversations().await;
    let replay = s.create("branch", body).await;
    assert_eq!(replay.status, 201, "{:?}", replay.body);
    assert_eq!(id(&replay.json::<Value>()["conversation_id"]), branch);
    assert_eq!(s.conversations().await, before);
}

async fn a_non_git_source_branches_in_the_same_directory(pool: PgPool) {
    let s = Source::new(pool).await;
    let target = s.said("правка в каталоге без git").await;
    s.run(
        target,
        Some(json!({"available": false, "head_before": "", "head_after": ""})),
    )
    .await;

    let preview = s.preview(target).await;
    assert_eq!(preview["workdir"], "/tmp/repo");
    assert_eq!(
        preview["base"],
        json!({"commit": null, "source": "no_git", "branch": null})
    );

    let response = s
        .create("no-git", s.body(s.id, target, "продолжай здесь"))
        .await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    let branch = id(&response.json::<Value>()["conversation_id"]);
    let execution = id(&response.json::<Value>()["execution"]["execution_id"]);
    let (workdir, worktree): (String, Option<Value>) =
        sqlx::query_as("select workdir,worktree from conversations where id=$1")
            .bind(branch)
            .fetch_one(&s.f.pool)
            .await
            .unwrap();
    assert_eq!(workdir, "/tmp/repo");
    assert_eq!(worktree, None, "no worktree for a directory outside git");
    let start: Value = sqlx::query_scalar(
        "select payload from commands where kind='start_execution' and execution_id=$1",
    )
    .bind(execution)
    .fetch_one(&s.f.pool)
    .await
    .unwrap();
    assert_eq!(start["workdir"], "/tmp/repo");
    assert!(
        start.get("worktree").is_none(),
        "the worker is not asked for a worktree: {start}"
    );
    let (base, base_source): (Option<String>, String) = sqlx::query_as(
        "select base_commit,base_source from conversation_branches where conversation_id=$1",
    )
    .bind(branch)
    .fetch_one(&s.f.pool)
    .await
    .unwrap();
    assert_eq!(base, None);
    assert_eq!(base_source, "no_git");
    let items = s.history(branch).await;
    assert_eq!(items[0]["base_commit"], Value::Null);
    assert_eq!(items[0]["base_source"], "no_git");
}

async fn create_without_a_recorded_commit_starts_at_the_source_head(pool: PgPool) {
    let s = Source::new(pool).await;
    let target = s.said("без фактов git").await;
    for (worktree, base) in [(false, "HEAD"), (true, "canterlot/0000aaaa")] {
        if worktree {
            s.in_worktree("active", None).await;
        }
        let branch = s.branched(s.id, target, "ветка").await;
        let stored: Value = sqlx::query_scalar("select worktree from conversations where id=$1")
            .bind(branch)
            .fetch_one(&s.f.pool)
            .await
            .unwrap();
        assert_eq!(stored["base"], base);
        assert_eq!(stored["source_workdir"], "/tmp/repo");
        let items = s.history(branch).await;
        assert_eq!(items[0]["base_commit"], Value::Null);
        assert_eq!(items[0]["base_source"], "current_head");
    }
}

async fn create_refuses_and_leaves_nothing_behind(pool: PgPool) {
    let s = Source::new(pool).await;
    let target = s.said("сообщение").await;
    let before = s.conversations().await;
    let base = s.body(s.id, target, "ветка");
    let with = |change: &dyn Fn(&mut Value)| {
        let mut body = base.clone();
        change(&mut body);
        body
    };
    for (body, status, code, field) in [
        (
            with(&|b| b["workdir"] = json!("/tmp/elsewhere")),
            400,
            "invalid_request",
            "workdir",
        ),
        (
            with(&|b| b["machine_id"] = json!(Uuid::now_v7())),
            400,
            "invalid_request",
            "machine_id",
        ),
        (
            with(&|b| {
                b["harness"] = json!("claude_code");
                b["resume_native_id"] = json!(Uuid::now_v7());
            }),
            400,
            "invalid_request",
            "resume_native_id",
        ),
        (
            with(&|b| b["branch_from"]["text"] = json!("")),
            400,
            "invalid_request",
            "content",
        ),
        (
            with(&|b| b["branch_from"]["input_id"] = json!(Uuid::now_v7())),
            404,
            "not_found",
            "",
        ),
        (
            with(&|b| b["model"] = json!("unknown-model")),
            422,
            "model_unknown",
            "",
        ),
    ] {
        let response = s.create(&Uuid::now_v7().to_string(), body).await;
        assert_eq!(response.status.as_u16(), status, "{:?}", response.body);
        assert_eq!(error_code(&response), code);
        assert_eq!(
            response.json::<Value>()["error"]["details"]["field"]
                .as_str()
                .unwrap_or_default(),
            field
        );
    }
    sqlx::query("update machines set worktree_root=null where id=$1")
        .bind(s.f.machine)
        .execute(&s.f.pool)
        .await
        .unwrap();
    let response = s.create("no-root", base.clone()).await;
    assert_eq!(error_code(&response), "capability_missing");
    assert_eq!(s.conversations().await, before);
    assert_eq!(
        s.f.count("select count(*) from conversation_branches")
            .await,
        0
    );
}

async fn attachments_of_the_message_travel_to_the_branch(pool: PgPool) {
    let s = Source::new(pool).await;
    let file =
        s.f.ready_in(s.id, "notes.txt", "text/plain", b"attached notes")
            .await;
    s.said_with("файл из прошлого", &[file]).await;
    let target = s.said_with("разбери файл", &[file]).await;

    let preview = s.preview(target).await;
    assert_eq!(preview["message"]["attachment_ids"], json!([file]));
    assert_eq!(preview["message"]["attachments"][0]["name"], "notes.txt");
    assert!(preview["excerpt"].as_str().unwrap().contains("notes.txt"));

    let mut body = s.body(s.id, target, "");
    body["branch_from"]["attachment_ids"] = json!([file]);
    let response = s.create("with-file", body).await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    let branch = id(&response.json::<Value>()["conversation_id"]);
    let (input, texts) = s.first_input(branch).await;
    assert_eq!(texts.len(), 2);
    assert_eq!(texts[1], "");
    s.deliver(input).await;
    let again = s.preview_of(branch, input).await.json::<Value>();
    assert_eq!(again["message"]["text"], "");
    let linked: Vec<Uuid> =
        sqlx::query_scalar("select attachment_id from input_attachments where input_id=$1")
            .bind(input)
            .fetch_all(&s.f.pool)
            .await
            .unwrap();
    assert_eq!(linked, [file]);
    // Без слов сессия называется по исходной, а не по предисловию.
    let title: String = sqlx::query_scalar("select title from conversations where id=$1")
        .bind(branch)
        .fetch_one(&s.f.pool)
        .await
        .unwrap();
    assert_eq!(title, "Разбор очереди");
}

async fn a_branch_of_a_branch_keeps_the_inherited_history(pool: PgPool) {
    let s = Source::new(pool).await;
    s.said("первый вопрос").await;
    s.answered("первый ответ").await;
    let target = s.said("второй вопрос").await;
    let branch = s.branched(s.id, target, "переформулированный вопрос").await;
    let (first, _) = s.first_input(branch).await;
    s.deliver(first).await;

    let response = s.preview_of(branch, first).await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    let preview = response.json::<Value>();
    assert_eq!(preview["message"]["text"], "переформулированный вопрос");
    let excerpt = preview["excerpt"].as_str().unwrap();
    assert!(excerpt.contains("первый вопрос") && excerpt.contains("первый ответ"));
    assert!(!excerpt.contains("переформулированный вопрос"));
    assert!(!excerpt.contains(SEPARATOR));
    assert_eq!(preview["workdir"], "/tmp/repo");

    let later = s.submitted("unused", &[]).await;
    sqlx::query("update inputs set conversation_id=$2,state='accepted',feed_seq=$3 where id=$1")
        .bind(later)
        .bind(branch)
        .bind(2_000_000_000_i64 + next_seq())
        .execute(&s.f.pool)
        .await
        .unwrap();
    let preview = s.preview_of(branch, later).await.json::<Value>();
    let excerpt = preview["excerpt"].as_str().unwrap();
    assert!(excerpt.contains("первый ответ") && excerpt.contains("переформулированный вопрос"));
    assert!(!excerpt.contains(PREFACE) && !excerpt.contains(SEPARATOR));
}

/// История ветки берётся из записи о ветвлении, а не из первого ввода: откат на этот ввод
/// скрывает его, а унаследованное остаётся.
async fn a_rewound_first_message_keeps_the_inherited_history(pool: PgPool) {
    let s = Source::new(pool).await;
    s.said("первый вопрос").await;
    s.answered("первый ответ").await;
    let target = s.said("второй вопрос").await;
    let branch = s.branched(s.id, target, "ошибочная формулировка").await;
    let (first, _) = s.first_input(branch).await;
    let execution: Uuid = sqlx::query_scalar("select id from executions where conversation_id=$1")
        .bind(branch)
        .fetch_one(&s.f.pool)
        .await
        .unwrap();
    sqlx::query(
        "update conversations set worktree=jsonb_set(worktree,'{state}','\"active\"') where id=$1",
    )
    .bind(branch)
    .execute(&s.f.pool)
    .await
    .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(&s.f.pool, execution, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    let gate = GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into(), "instructions_v1".into()],
    };
    let DispatchOutcome::Dispatched {
        command_id,
        attempt,
        ..
    } = dispatch::dispatch_next(&s.f.pool, branch, gate, Uuid::now_v7())
        .await
        .unwrap()
    else {
        panic!("first input not dispatched");
    };
    apply_input_receipt(
        &s.f.pool,
        command_id,
        attempt,
        InputReceipt::Accepted,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    apply_run_finished(&s.f.pool, execution, command_id, Uuid::now_v7())
        .await
        .unwrap();

    let head =
        s.f.client
            .send(
                Method::GET,
                &format!("/api/v1/conversations/{branch}/rewind?at={first}"),
                None,
                None,
            )
            .await;
    assert_eq!(head.status, 200, "{:?}", head.body);
    let head = head.json::<Value>();
    assert_eq!(head["restore_text"], "ошибочная формулировка");
    let response =
        s.f.client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{branch}/rewinds"),
                Some("rewind-branch"),
                Some(json!({"input_id": first, "expected_head_seq": head["head_seq"]})),
            )
            .await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    let excerpt = response.json::<Value>()["excerpt"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(excerpt.contains("первый вопрос") && excerpt.contains("первый ответ"));
    assert!(!excerpt.contains("ошибочная"), "{excerpt}");
    assert!(!excerpt.contains(PREFACE), "{excerpt}");

    // Ветка от ветки после отката: унаследованное впереди, откаченного нет.
    let later = s.submitted("unused", &[]).await;
    sqlx::query("update inputs set conversation_id=$2,state='accepted',feed_seq=$3 where id=$1")
        .bind(later)
        .bind(branch)
        .bind(2_000_000_000_i64 + next_seq())
        .execute(&s.f.pool)
        .await
        .unwrap();
    let preview = s.preview_of(branch, later).await.json::<Value>();
    let excerpt = preview["excerpt"].as_str().unwrap();
    assert!(excerpt.contains("первый ответ"), "{excerpt}");
    assert!(!excerpt.contains("ошибочная"), "{excerpt}");
}

async fn an_edited_first_message_stays_in_the_history(pool: PgPool) {
    let s = Source::new(pool).await;
    let target = s.said("сообщение").await;
    let branch = s.branched(s.id, target, "ветка").await;
    let (first, _) = s.first_input(branch).await;
    sqlx::query("update inputs set content=$2 where id=$1")
        .bind(first)
        .bind(json!([{"type": "text", "text": "переписано целиком"}]))
        .execute(&s.f.pool)
        .await
        .unwrap();
    s.deliver(first).await;

    let preview = s.preview_of(branch, first).await.json::<Value>();
    assert_eq!(preview["message"]["text"], "переписано целиком");
}

/// Прежняя правка свела первый ввод ветки в один блок: унаследованное берётся из записи о
/// ветвлении, а не из этого ввода.
async fn a_legacy_edited_first_message_keeps_the_inherited_history(pool: PgPool) {
    let s = Source::new(pool).await;
    s.said("первый вопрос").await;
    s.answered("первый ответ").await;
    let target = s.said("сообщение").await;
    let branch = s.branched(s.id, target, "ветка").await;
    let (first, texts) = s.first_input(branch).await;
    // Правка, переписавшая и предисловие: оно повторяет унаследованное в тексте ввода.
    sqlx::query("update inputs set content=$2 where id=$1")
        .bind(first)
        .bind(json!([{"type": "text", "text": format!("{}переписано целиком", texts[0])}]))
        .execute(&s.f.pool)
        .await
        .unwrap();
    s.deliver(first).await;
    let later = s.submitted("unused", &[]).await;
    sqlx::query("update inputs set conversation_id=$2,state='accepted',feed_seq=$3 where id=$1")
        .bind(later)
        .bind(branch)
        .bind(2_000_000_000_i64 + next_seq())
        .execute(&s.f.pool)
        .await
        .unwrap();
    let excerpt = s.preview_of(branch, later).await.json::<Value>()["excerpt"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(excerpt.contains("переписано целиком"), "{excerpt}");
    assert!(
        !excerpt.contains(PREFACE) && !excerpt.contains(SEPARATOR),
        "{excerpt}"
    );
    assert_eq!(excerpt.matches("первый ответ").count(), 1, "{excerpt}");

    // Откат с первого ввода возвращает в поле ввода слова без предисловия.
    let draft =
        s.f.client
            .send(
                Method::GET,
                &format!("/api/v1/conversations/{branch}/rewind?at={first}"),
                None,
                None,
            )
            .await;
    assert_eq!(draft.status, 200, "{:?}", draft.body);
    assert_eq!(draft.json::<Value>()["restore_text"], "переписано целиком");

    // Слова подводки в самом сообщении: срезается только поставленное хабом.
    let quoted = format!("разбери строку\n\n---\n\n{SEPARATOR}\nи что после неё");
    sqlx::query("update inputs set content=$2 where id=$1")
        .bind(first)
        .bind(json!([{"type": "text", "text": format!("{}{quoted}", texts[0])}]))
        .execute(&s.f.pool)
        .await
        .unwrap();
    let draft =
        s.f.client
            .send(
                Method::GET,
                &format!("/api/v1/conversations/{branch}/rewind?at={first}"),
                None,
                None,
            )
            .await;
    assert_eq!(draft.json::<Value>()["restore_text"], quoted);

    // Правка в один блок без предисловия: унаследованное всё равно в истории.
    sqlx::query("update inputs set content=$2 where id=$1")
        .bind(first)
        .bind(json!([{"type": "text", "text": "только новые слова"}]))
        .execute(&s.f.pool)
        .await
        .unwrap();
    let excerpt = s.preview_of(branch, later).await.json::<Value>()["excerpt"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(excerpt.contains("первый ответ"), "{excerpt}");
    assert!(excerpt.contains("только новые слова"), "{excerpt}");
}

async fn editing_the_queued_first_message_keeps_the_preface(pool: PgPool) {
    let s = Source::new(pool).await;
    s.said("первый вопрос").await;
    let target = s.said("сообщение").await;
    let branch = s.branched(s.id, target, "ветка").await;
    let (first, before) = s.first_input(branch).await;
    let edit = |text: &str, revision: i64| {
        let client = s.f.client.clone();
        let body = json!({"text": text, "attachment_ids": [], "expected_revision": revision});
        async move {
            client
                .send(
                    Method::PATCH,
                    &format!("/api/v1/conversations/{branch}/inputs/{first}"),
                    Some(&Uuid::now_v7().to_string()),
                    Some(body),
                )
                .await
        }
    };

    let response = edit("исправленная ветка", 1).await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    let (_, after) = s.first_input(branch).await;
    assert_eq!(after, [before[0].clone(), "исправленная ветка".to_owned()]);
    // Воркер читает текст из команды выдачи: предисловие должно быть и там.
    let command: Value = sqlx::query_scalar(
        "select c.payload->'content' from commands c join inputs i on i.command_id=c.id
          where i.id=$1",
    )
    .bind(first)
    .fetch_one(&s.f.pool)
    .await
    .unwrap();
    assert_eq!(command[0]["text"], json!(before[0]));
    assert_eq!(command[1]["text"], "исправленная ветка");

    // Пустое сообщение без вложений отклоняется и при наличии предисловия.
    let response = edit("", 2).await;
    assert_eq!(
        error_code(&response),
        "invalid_request",
        "{:?}",
        response.body
    );
    assert_eq!(reason(&response), "empty_content");
}

async fn the_owner_removes_the_worktree_of_a_branch_by_accepting_it(pool: PgPool) {
    let s = Source::new(pool).await;
    let target = s.said("сообщение").await;
    let mut body = s.body(s.id, target, "ветка");
    body["start"] = json!(false);
    let response = s.create("stopped", body).await;
    assert_eq!(response.status, 201, "{:?}", response.body);
    let branch = id(&response.json::<Value>()["conversation_id"]);
    let accept = |conversation: Uuid| {
        let client = s.f.client.clone();
        async move {
            client
                .send(
                    Method::POST,
                    &format!("/api/v1/conversations/{conversation}/accept"),
                    Some(&Uuid::now_v7().to_string()),
                    Some(json!({})),
                )
                .await
        }
    };
    let response = accept(branch).await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    assert_eq!(response.json::<Value>()["state"], "removing");
    let response = accept(s.id).await;
    assert_eq!(error_code(&response), "not_delegated");
}

async fn deleting_the_source_leaves_the_branch_without_a_link(pool: PgPool) {
    let s = Source::new(pool).await;
    let target = s.said("сообщение").await;
    let branch = s.branched(s.id, target, "ветка").await;
    sqlx::query("update executions set state='stopped' where conversation_id=$1")
        .bind(s.id)
        .execute(&s.f.pool)
        .await
        .unwrap();
    for path in [
        format!("/api/v1/conversations/{}", s.id),
        format!("/api/v1/conversations/{}/trash", s.id),
    ] {
        let response =
            s.f.client
                .send(
                    Method::DELETE,
                    &path,
                    Some(&Uuid::now_v7().to_string()),
                    None,
                )
                .await;
        assert_eq!(response.status, 204, "{:?}", response.body);
    }

    let items = s.history(branch).await;
    assert_eq!(items[0]["kind"], "branch");
    assert_eq!(items[0]["source_conversation_id"], Value::Null);
    assert_eq!(items[0]["source_input_id"], Value::Null);
    assert_eq!(items[0]["source_title"], "");
    let event: Value =
        sqlx::query_scalar("select payload from events where kind='session_branched' and scope=$1")
            .bind(format!("conversation:{branch}"))
            .fetch_one(&s.f.pool)
            .await
            .unwrap();
    assert_eq!(event["source_conversation_id"], Value::Null);
    assert_eq!(event["source_title"], "");
    assert_matches_event_schema(&event);
}

#[tokio::test]
async fn branch_preview_table() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        preview_keeps_history_strictly_before_the_message,
        the_history_names_what_other_sessions_said,
        the_history_keeps_the_orchestrator_of_opencode_and_pi,
        preview_keeps_the_latest_part_of_a_long_history,
        base_falls_back_to_the_current_head,
        a_worktree_that_was_never_a_repository_branches_in_place,
        session_sharing_a_worktree_branches_from_its_repository,
        a_message_sent_into_a_running_turn_takes_that_turns_commit,
        only_a_delivered_owner_message_can_be_branched,
    );
}

#[tokio::test]
async fn branch_create_table() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        create_branches_into_a_new_worktree_with_the_history,
        a_non_git_source_branches_in_the_same_directory,
        create_without_a_recorded_commit_starts_at_the_source_head,
        create_refuses_and_leaves_nothing_behind,
        attachments_of_the_message_travel_to_the_branch,
        a_branch_of_a_branch_keeps_the_inherited_history,
        a_rewound_first_message_keeps_the_inherited_history,
        an_edited_first_message_stays_in_the_history,
        a_legacy_edited_first_message_keeps_the_inherited_history,
        editing_the_queued_first_message_keeps_the_preface,
        the_owner_removes_the_worktree_of_a_branch_by_accepting_it,
        deleting_the_source_leaves_the_branch_without_a_link,
    );
}
