use axum::http::Method;
use canterlot_hub::{
    conversations::{self, SubmitMessage},
    deletion,
    delivery::{
        dispatch::{self, DispatchOutcome, GateInputs},
        submit::{self, ContentBlock, SubmitInput},
    },
    executions,
    http::{self, AppState},
    model::ExecutionState,
    session::{CAPABILITY_SIDE_CHAT_V1, Registry, TestLease},
    session_tools::accept,
    side,
    testkit::{self, TestClient},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::locks::{assert_free, pid, relabel_before_the_lock, waiting_behind};

struct Fixture {
    pool: PgPool,
    client: TestClient,
    owner: Uuid,
    machine: Uuid,
    registry: Registry,
    leases: Vec<TestLease>,
    _dir: tempfile::TempDir,
}

async fn fixture(pool: PgPool) -> Fixture {
    let (deps, dir) = testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let registry = deps.registry.clone();
    let owner = deps.installation.owner_id;
    let machine = Uuid::now_v7();
    sqlx::query(
        "insert into machines(id,owner_id,name,availability) values($1,$2,'Машина','available')",
    )
    .bind(machine)
    .bind(owner)
    .execute(&pool)
    .await
    .unwrap();
    testkit::seed_catalog(&pool, machine).await;
    use sha2::Digest;
    sqlx::query("insert into machine_credentials(machine_id,token_sha256) values($1,$2)")
        .bind(machine)
        .bind(sha2::Sha256::digest(machine.as_bytes()).as_slice())
        .execute(&pool)
        .await
        .unwrap();
    testkit::seed_test_session(&pool, owner).await;
    let client = TestClient::in_process(http::router(AppState::new(deps))).as_owner();
    let mut f = Fixture {
        pool,
        client,
        owner,
        machine,
        registry,
        leases: Vec::new(),
        _dir: dir,
    };
    f.caps(&["pilot_v1", "instructions_v1", CAPABILITY_SIDE_CHAT_V1]);
    f
}

impl Fixture {
    fn caps(&mut self, capabilities: &[&str]) {
        self.leases.clear();
        let caps: Vec<String> = capabilities.iter().map(|c| (*c).to_owned()).collect();
        self.leases
            .push(self.registry.connect_for_tests(self.machine, &caps));
    }

    async fn parent(&self, harness: &str) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "insert into conversations(id,owner_id,machine_id,harness,workdir,title,model,effort,
                                        permission_mode,instruction_profile)
             values($1,$2,$3,$4,'/tmp/w','Родитель','synthetic-small','low','bypass','clean')",
        )
        .bind(id)
        .bind(self.owner)
        .bind(self.machine)
        .bind(harness)
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query("insert into queue_state(conversation_id,hold_reasons) values($1,'[]')")
            .bind(id)
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query("insert into conversation_derived(conversation_id,activity_evidence) values($1,'{\"kind\":\"idle\",\"last_turn_at\":null,\"background_work\":null}')")
            .bind(id)
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into executions(id,conversation_id,generation,state,native_conversation_id)
             values($1,$2,1,'stopped','parent-native')",
        )
        .bind(Uuid::now_v7())
        .bind(id)
        .execute(&self.pool)
        .await
        .unwrap();
        // Форкается только записанная беседа: ход с принятым вводом.
        testkit::seed_recorded_turn(&self.pool, id).await;
        id
    }

    async fn create_side(&self, parent: Uuid) -> (u16, Uuid) {
        let response = self
            .client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{parent}/side"),
                None,
                None,
            )
            .await;
        let status = response.status.as_u16();
        let body: Value = response.json();
        (
            status,
            body["conversation_id"].as_str().unwrap().parse().unwrap(),
        )
    }

    async fn side(&self, parent: Uuid) -> Uuid {
        let (status, id) = self.create_side(parent).await;
        assert!(status == 201 || status == 200);
        id
    }

    async fn start_payload(&self, conversation: Uuid) -> Value {
        sqlx::query_scalar(
            "select payload from commands where conversation_id=$1 and kind='start_execution'
             order by execution_generation desc limit 1",
        )
        .bind(conversation)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn finish(&self, execution: Uuid) {
        for state in [
            ExecutionState::Starting,
            ExecutionState::Running,
            ExecutionState::Stopping,
        ] {
            executions::set_state(&self.pool, execution, state, None, Uuid::now_v7())
                .await
                .unwrap();
        }
        executions::set_state(
            &self.pool,
            execution,
            ExecutionState::Stopped,
            Some("normal_exit"),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }
}

fn assert_side_preset(payload: &Value, harness: &str) {
    assert_eq!(payload["instructions"]["mode"], "preset", "{harness}");
    assert_eq!(payload["instructions"]["title"], "Боковой чат", "{harness}");
    assert!(
        payload["instructions"]["text"]
            .as_str()
            .is_some_and(|text| text.contains(side::SIDE_INSTRUCTION)),
        "{harness}: {}",
        payload["instructions"]["text"]
    );
}

#[tokio::test]
async fn side_endpoint_creates_returns_existing_and_deletes() {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("claude_code").await;
    let (status, side_id) = f.create_side(parent).await;
    assert_eq!(status, 201);
    let (again, same) = f.create_side(parent).await;
    assert_eq!(again, 200);
    assert_eq!(same, side_id);
    let row: (String, String, Option<Uuid>, i32, Option<Uuid>, String) = sqlx::query_as(
        "select machine_id::text,permission_mode,parent_conversation_id,spawn_depth,side_of,workdir
           from conversations where id=$1",
    )
    .bind(side_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(row.0, f.machine.to_string());
    assert_eq!(row.1, "read_only");
    assert_eq!(row.2, None);
    assert_eq!(row.3, 0);
    assert_eq!(row.4, Some(parent));
    assert_eq!(row.5, "/tmp/w");

    let response = f
        .client
        .send(
            Method::DELETE,
            &format!("/api/v1/conversations/{parent}/side"),
            None,
            None,
        )
        .await;
    assert_eq!(response.status.as_u16(), 204);
    let exists: bool = sqlx::query_scalar("select exists(select 1 from conversations where id=$1)")
        .bind(side_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(!exists);
    let (status, _) = f.create_side(parent).await;
    assert_eq!(status, 201, "после удаления копия создаётся заново");
}

#[tokio::test]
async fn side_start_payload_forks_from_parent_and_repeats_instruction() {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("claude_code").await;
    let side_id = f.side(parent).await;
    executions::start(&f.pool, f.owner, side_id, Uuid::now_v7())
        .await
        .unwrap();
    let payload: Value = sqlx::query_scalar(
        "select payload from commands where conversation_id=$1 and kind='start_execution'
         order by created_at desc limit 1",
    )
    .bind(side_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(payload["fork_from_native"], "parent-native");
    assert_eq!(payload["canterlot_mcp"], "side");
    assert_eq!(payload["isolate_mcp"], true);
    assert_eq!(payload["permission_mode"], "read_only");
    assert!(!payload.to_string().contains("delegate_mcp_servers"));
    assert_eq!(payload["instructions"]["mode"], "preset");
    assert!(
        payload["instructions"]["text"]
            .as_str()
            .unwrap()
            .contains(side::SIDE_INSTRUCTION)
    );
    let boundary: Value = sqlx::query_scalar("select side_boundary from conversations where id=$1")
        .bind(side_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(boundary.get("seq").is_some());
}

#[tokio::test]
async fn side_every_execution_start_carries_the_side_preset() {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    for harness in ["claude_code", "codex", "opencode", "pi"] {
        let parent = f.parent(harness).await;
        let side_id = f.side(parent).await;
        let first = executions::start(&f.pool, f.owner, side_id, Uuid::now_v7())
            .await
            .unwrap();
        assert_side_preset(&f.start_payload(side_id).await, harness);
        f.finish(first.execution_id).await;
        executions::start(&f.pool, f.owner, side_id, Uuid::now_v7())
            .await
            .unwrap();
        assert_side_preset(&f.start_payload(side_id).await, harness);
    }
}

/// Беседу без хода CLI не записал: форк берётся от последней записанной.
#[tokio::test]
async fn side_forks_the_last_recorded_native_session() {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("claude_code").await;
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state,native_conversation_id)
         values($1,$2,2,'stopped','unrecorded-native')",
    )
    .bind(Uuid::now_v7())
    .bind(parent)
    .execute(&f.pool)
    .await
    .unwrap();
    let side_id = f.side(parent).await;
    executions::start(&f.pool, f.owner, side_id, Uuid::now_v7())
        .await
        .unwrap();
    assert_eq!(
        f.start_payload(side_id).await["fork_from_native"],
        "parent-native"
    );
}

#[tokio::test]
async fn side_running_input_does_not_change_instructions() {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("claude_code").await;
    let side_id = f.side(parent).await;
    let execution = executions::start(&f.pool, f.owner, side_id, Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(&f.pool, execution.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    let input = submit::submit_input(
        &f.pool,
        SubmitInput {
            owner_id: f.owner,
            conversation_id: side_id,
            idempotency_key: "side-input".into(),
            content: vec![ContentBlock::Text {
                text: "вопрос".into(),
            }],
            received_at: chrono::Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap();
    let gate = GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into()],
    };
    let outcome = dispatch::dispatch_next(&f.pool, side_id, gate, Uuid::now_v7())
        .await
        .unwrap();
    assert!(
        matches!(outcome, DispatchOutcome::Dispatched { .. }),
        "{outcome:?}"
    );
    let payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
        .bind(input.command_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(
        payload.get("settings").is_none(),
        "ввод в боковой чат не должен нести смену инструкций: {payload}"
    );
}

#[tokio::test]
async fn side_endpoint_refuses_pi_mid_turn_and_releases_on_idle() {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("pi").await;
    sqlx::query(
        "update conversation_derived set activity_state='working' where conversation_id=$1",
    )
    .bind(parent)
    .execute(&f.pool)
    .await
    .unwrap();
    let response = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{parent}/side"),
            None,
            None,
        )
        .await;
    assert_eq!(response.status.as_u16(), 409);
    assert_eq!(
        response.json::<Value>()["error"]["details"]["reason"],
        "side_parent_busy"
    );
    sqlx::query("update conversation_derived set activity_state='idle' where conversation_id=$1")
        .bind(parent)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(f.create_side(parent).await.0, 201);
}

#[tokio::test]
async fn side_input_holds_while_pi_parent_is_busy_and_releases_on_idle() {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("pi").await;
    let side_id = f.side(parent).await;
    sqlx::query(
        "update conversation_derived set activity_state='working' where conversation_id=$1",
    )
    .bind(parent)
    .execute(&f.pool)
    .await
    .unwrap();
    let response = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{side_id}/inputs"),
            Some("side-hold"),
            Some(json!({"content":[{"type":"text","text":"вопрос"}]})),
        )
        .await;
    assert_eq!(response.status.as_u16(), 201);
    let holds: Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(side_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert!(holds.to_string().contains("side_parent_busy"));
    let live: bool = sqlx::query_scalar(
        "select exists(select 1 from executions where conversation_id=$1 and state not in ('stopped','failed'))",
    )
    .bind(side_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(!live, "копия не стартует при активном родителе");

    sqlx::query("update conversation_derived set activity_state='idle' where conversation_id=$1")
        .bind(parent)
        .execute(&f.pool)
        .await
        .unwrap();
    side::sweep(&f.pool, chrono::Utc::now()).await.unwrap();
    let live: bool = sqlx::query_scalar(
        "select exists(select 1 from executions where conversation_id=$1 and state not in ('stopped','failed'))",
    )
    .bind(side_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(live, "ввод отпускает копию, когда родитель освободился");
}

const QUEUE: &str =
    "select conversation_id from queue_state where conversation_id=$1 for update nowait";
const ROW: &str = "select id from conversations where id=$1 for no key update nowait";

impl Fixture {
    /// Приём доступен только делегированной сессии.
    async fn delegated(&self, conversation: Uuid) {
        sqlx::query("update conversations set spawn_depth=1 where id=$1")
            .bind(conversation)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn begin(&self) -> sqlx::Transaction<'static, sqlx::Postgres> {
        self.pool.begin().await.unwrap()
    }

    async fn say(&self, conversation: Uuid, key: &str) -> Result<(), String> {
        conversations::submit_message(
            &self.pool,
            SubmitMessage {
                owner_id: self.owner,
                conversation_id: conversation,
                key: key.into(),
                content: vec![ContentBlock::Text {
                    text: "вопрос".into(),
                }],
                attachment_ids: Vec::new(),
                retry_of: None,
                received_at: chrono::Utc::now(),
            },
            Uuid::now_v7(),
        )
        .await
        .map(|_| ())
        .map_err(|error| format!("{error:?}"))
    }

    /// Транзакция, которая держит строку подписки провайдера, как разбор лимитов: дальше он
    /// берёт очереди разговоров этой подписки.
    async fn limits_transaction(
        &self,
        harness: &str,
    ) -> sqlx::Transaction<'static, sqlx::Postgres> {
        let provider = canterlot_proto::harness::provider_of(harness).unwrap();
        sqlx::query(
            "insert into provider_limits(provider,account) values($1,'owner') on conflict do nothing",
        )
        .bind(provider)
        .execute(&self.pool)
        .await
        .unwrap();
        let mut tx = self.begin().await;
        sqlx::query(
            "select provider from provider_limits where provider=$1 and account='owner' for update",
        )
        .bind(provider)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx
    }
}

/// Что идёт навстречу старту копии.
#[derive(Clone, Copy, Debug)]
enum Against {
    Removal,
    Trash,
    HardDeletion,
    Accept,
}

impl Fixture {
    async fn run_against(&self, against: Against, parent: Uuid) -> Result<(), String> {
        let (pool, owner, correlation) = (&self.pool, self.owner, Uuid::now_v7());
        match against {
            Against::Removal => side::remove(pool, owner, parent, correlation)
                .await
                .map(|_| ())
                .map_err(|error| format!("{error:?}")),
            Against::Trash => deletion::trash(pool, owner, parent, "trash", correlation)
                .await
                .map_err(|error| format!("{error:?}")),
            Against::HardDeletion => {
                deletion::delete_retained(pool, None, owner, parent, correlation)
                    .await
                    .map_err(|error| format!("{error:?}"))
            }
            Against::Accept => {
                accept::accept_for_owner(pool, owner, parent, false, "accept", correlation)
                    .await
                    .map(|_| ())
                    .map_err(|error| format!("{error:?}"))
            }
        }
    }
}

/// Старт копии держит её очередь и потом пишет в её строку. Встречный путь идёт настоящим
/// кодом с обеих сторон: посторонняя транзакция держит строку копии, пока оба не встанут.
async fn a_copy_start_does_not_deadlock_with(against: Against) {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("claude_code").await;
    f.delegated(parent).await;
    let side_id = f.side(parent).await;
    let mut blocker = f.begin().await;
    sqlx::query("select id from conversations where id=$1 for no key update")
        .bind(side_id)
        .execute(&mut *blocker)
        .await
        .unwrap();
    let holder = pid(&mut blocker).await;
    let other = f.run_against(against, parent);
    let start = async {
        waiting_behind(&f.pool, holder, 1).await;
        executions::start(&f.pool, f.owner, side_id, Uuid::now_v7()).await
    };
    let release = async {
        waiting_behind(&f.pool, holder, 2).await;
        blocker.commit().await.unwrap();
    };
    let (other, started, ()) = tokio::join!(other, start, release);
    assert!(other.is_ok(), "{against:?}: {other:?}");
    assert!(
        matches!(
            started,
            Ok(_) | Err(executions::ExecutionError::ConversationNotFound)
        ),
        "{against:?}: {started:?}"
    );
}

#[tokio::test]
async fn side_chat_removal_and_start_share_one_lock_order() {
    a_copy_start_does_not_deadlock_with(Against::Removal).await;
}

#[tokio::test]
async fn parent_trash_and_side_start_share_one_lock_order() {
    a_copy_start_does_not_deadlock_with(Against::Trash).await;
}

#[tokio::test]
async fn parent_deletion_and_side_start_share_one_lock_order() {
    a_copy_start_does_not_deadlock_with(Against::HardDeletion).await;
}

#[tokio::test]
async fn parent_accept_and_side_start_share_one_lock_order() {
    a_copy_start_does_not_deadlock_with(Against::Accept).await;
}

/// Удаление копии берёт замок владельца раньше строк, как остальные пути с этим замком, а
/// заведение копии берёт его тоже: поэтому удалению не нужна строка родителя.
#[tokio::test]
async fn side_chat_removal_and_creation_take_the_owner_lock_first() {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("claude_code").await;
    let side_id = f.side(parent).await;
    let owner_lock = || async {
        let mut tx = f.begin().await;
        sqlx::query(
            "select pg_advisory_xact_lock(hashtextextended('canterlot:attributes:'||$1::text,0))",
        )
        .bind(f.owner)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx
    };

    let mut attributes = owner_lock().await;
    let holder = pid(&mut attributes).await;
    let removal = async { side::remove(&f.pool, f.owner, parent, Uuid::now_v7()).await };
    let probe = async {
        waiting_behind(&f.pool, holder, 1).await;
        assert_free(&mut attributes, ROW, parent).await;
        assert_free(&mut attributes, ROW, side_id).await;
        assert_free(&mut attributes, QUEUE, side_id).await;
        attributes.commit().await.unwrap();
    };
    let (removed, ()) = tokio::join!(removal, probe);
    assert!(removed.unwrap());

    let mut attributes = owner_lock().await;
    let holder = pid(&mut attributes).await;
    let creation =
        async { side::create(&f.pool, f.owner, parent, Uuid::now_v7(), &f.registry).await };
    let probe = async {
        // Заведение копии ждёт именно замок владельца.
        waiting_behind(&f.pool, holder, 1).await;
        attributes.commit().await.unwrap();
    };
    let (created, ()) = tokio::join!(creation, probe);
    assert!(created.unwrap().created);
}

/// Окончательное удаление берёт очередь родителя раньше, чем убирает копию и объявляет об
/// этом в списке: всякий, кто держит очередь, потом пишет в тот же список.
#[tokio::test]
async fn parent_deletion_takes_its_queue_before_announcing_the_copy() {
    const COUNTER: &str = "select scope from scope_counters where scope=$1 for update nowait";
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("claude_code").await;
    f.side(parent).await;
    let list = format!("owner:{}:conversations", f.owner);
    sqlx::query("insert into scope_counters(scope,last_seq) values($1,0) on conflict do nothing")
        .bind(&list)
        .execute(&f.pool)
        .await
        .unwrap();
    let mut writer = f.begin().await;
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(parent)
        .execute(&mut *writer)
        .await
        .unwrap();
    let holder = pid(&mut writer).await;
    let delete = deletion::delete_retained(&f.pool, None, f.owner, parent, Uuid::now_v7());
    let probe = async {
        waiting_behind(&f.pool, holder, 1).await;
        assert_free(&mut writer, COUNTER, list.clone()).await;
        writer.commit().await.unwrap();
    };
    let (deleted, ()) = tokio::join!(delete, probe);
    deleted.unwrap();
}

/// Приём берёт курсоры копии раньше очереди родителя. Иначе приём пачки копии, держащий
/// курсор и ждущий строку провайдера, замыкается с разбором лимитов, ждущим очередь родителя.
#[tokio::test]
async fn parent_accept_takes_the_copy_journals_before_its_queue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("claude_code").await;
    f.delegated(parent).await;
    let side_id = f.side(parent).await;
    let (execution, journal) = (Uuid::now_v7(), Uuid::now_v7());
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'stopped')",
    )
    .bind(execution)
    .bind(side_id)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into journal_cursors(machine_id,journal_id,kind,committed_seq,execution_id)
         values($1,$2,'sj',0,$3)",
    )
    .bind(f.machine)
    .bind(journal)
    .bind(execution)
    .execute(&f.pool)
    .await
    .unwrap();
    let mut batch = f.begin().await;
    sqlx::query("select journal_id from journal_cursors where journal_id=$1 for update")
        .bind(journal)
        .execute(&mut *batch)
        .await
        .unwrap();
    let holder = pid(&mut batch).await;
    let accepted =
        accept::accept_for_owner(&f.pool, f.owner, parent, false, "accept", Uuid::now_v7());
    let probe = async {
        waiting_behind(&f.pool, holder, 1).await;
        assert_free(&mut batch, QUEUE, parent).await;
        batch.commit().await.unwrap();
    };
    let (accepted, ()) = tokio::join!(accepted, probe);
    accepted.unwrap();
}

/// Вопрос в боковой чат поднимает копию в той же транзакции: строка провайдера берётся
/// раньше очереди копии.
#[tokio::test]
async fn side_input_takes_the_provider_row_before_the_queue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("claude_code").await;
    let side_id = f.side(parent).await;
    let mut limits = f.limits_transaction("claude_code").await;
    let holder = pid(&mut limits).await;
    let said = f.say(side_id, "side-provider");
    let probe = async {
        waiting_behind(&f.pool, holder, 1).await;
        assert_free(&mut limits, QUEUE, side_id).await;
        limits.commit().await.unwrap();
    };
    let (said, ()) = tokio::join!(said, probe);
    said.unwrap();
    assert_eq!(
        f.start_payload(side_id).await["fork_from_native"],
        "parent-native"
    );
}

/// То же при отпускании придержанного вопроса: родитель освободился, копия стартует.
#[tokio::test]
async fn releasing_a_held_copy_takes_the_provider_row_before_the_queue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("pi").await;
    let side_id = f.side(parent).await;
    let activity = |state: &'static str| {
        sqlx::query("update conversation_derived set activity_state=$2 where conversation_id=$1")
            .bind(parent)
            .bind(state)
            .execute(&f.pool)
    };
    activity("working").await.unwrap();
    f.say(side_id, "side-held").await.unwrap();
    activity("idle").await.unwrap();
    let mut limits = f.limits_transaction("pi").await;
    let holder = pid(&mut limits).await;
    let sweep = side::sweep(&f.pool, chrono::Utc::now());
    let probe = async {
        waiting_behind(&f.pool, holder, 1).await;
        assert_free(&mut limits, QUEUE, side_id).await;
        limits.commit().await.unwrap();
    };
    let (swept, ()) = tokio::join!(sweep, probe);
    swept.unwrap();
    assert!(f.start_payload(side_id).await["fork_from_native"].is_string());
}

/// Первая пачка нового исполнения копии ещё не зафиксирована, когда удаление читает курсоры,
/// и фиксируется, пока оно ждёт очередь. Хвост той пачки берёт появившийся курсор и ждёт
/// очередь копии: держа её, удаление не должно ждать курсор.
async fn a_journal_attached_after_the_scan_does_not_deadlock_with(against: Against) {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("claude_code").await;
    f.delegated(parent).await;
    let side_id = f.side(parent).await;
    let execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'stopped')",
    )
    .bind(execution)
    .bind(side_id)
    .execute(&f.pool)
    .await
    .unwrap();
    // Очередь, на которой удаление встаёт после просмотра курсоров.
    let first_queue = match against {
        Against::Removal => side_id,
        _ => parent,
    };
    let mut first = f.begin().await;
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(first_queue)
        .execute(&mut *first)
        .await
        .unwrap();
    let holder = pid(&mut first).await;
    let other = f.run_against(against, parent);
    let probe = async {
        waiting_behind(&f.pool, holder, 1).await;
        let journal = Uuid::now_v7();
        sqlx::query(
            "insert into journal_cursors(machine_id,journal_id,kind,committed_seq,execution_id)
             values($1,$2,'sj',1,$3)",
        )
        .bind(f.machine)
        .bind(journal)
        .bind(execution)
        .execute(&f.pool)
        .await
        .unwrap();
        let mut tail = f.begin().await;
        sqlx::query("select journal_id from journal_cursors where journal_id=$1 for update")
            .bind(journal)
            .execute(&mut *tail)
            .await
            .unwrap();
        let tail_pid = pid(&mut tail).await;
        first.commit().await.unwrap();
        // Удаление дошло до курсора и встало за хвостом; очереди копии оно не держит.
        waiting_behind(&f.pool, tail_pid, 1).await;
        assert_free(&mut tail, QUEUE, side_id).await;
        tail.commit().await.unwrap();
    };
    let (other, ()) = tokio::join!(other, probe);
    assert!(other.is_ok(), "{against:?}: {other:?}");
    let left: bool = sqlx::query_scalar("select exists(select 1 from conversations where id=$1)")
        .bind(side_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(!left, "{against:?}: the copy is removed");
}

#[tokio::test]
async fn side_chat_removal_retries_on_a_journal_attached_after_the_scan() {
    a_journal_attached_after_the_scan_does_not_deadlock_with(Against::Removal).await;
}

#[tokio::test]
async fn parent_trash_retries_on_a_journal_attached_after_the_scan() {
    a_journal_attached_after_the_scan_does_not_deadlock_with(Against::Trash).await;
}

#[tokio::test]
async fn parent_accept_retries_on_a_journal_attached_after_the_scan() {
    a_journal_attached_after_the_scan_does_not_deadlock_with(Against::Accept).await;
}

#[tokio::test]
async fn side_input_never_waits_for_a_relabelled_pair_under_the_queue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("claude_code").await;
    let side_id = f.side(parent).await;
    relabel_before_the_lock(
        &f.pool,
        f.machine,
        "claude_code",
        side_id,
        f.say(side_id, "side-relabel"),
    )
    .await
    .unwrap();
    // Вопрос принят; копию, не получившую строку пары, поднимает обход.
    side::sweep(&f.pool, chrono::Utc::now()).await.unwrap();
    assert!(f.start_payload(side_id).await["fork_from_native"].is_string());
}

#[tokio::test]
async fn releasing_a_held_copy_never_waits_for_a_relabelled_pair_under_the_queue() {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("pi").await;
    let side_id = f.side(parent).await;
    let activity = |state: &'static str| {
        sqlx::query("update conversation_derived set activity_state=$2 where conversation_id=$1")
            .bind(parent)
            .bind(state)
            .execute(&f.pool)
    };
    activity("working").await.unwrap();
    f.say(side_id, "side-held").await.unwrap();
    activity("idle").await.unwrap();
    relabel_before_the_lock(&f.pool, f.machine, "pi", side_id, async {
        side::sweep(&f.pool, chrono::Utc::now())
            .await
            .map_err(|error| format!("{error:?}"))
    })
    .await
    .unwrap();
    side::sweep(&f.pool, chrono::Utc::now()).await.unwrap();
    assert!(f.start_payload(side_id).await["fork_from_native"].is_string());
}

/// Обычный запуск берёт новую пару сам: повтор всей транзакции доходит до старта.
#[tokio::test]
async fn a_resume_retries_when_the_pair_is_relabelled_before_the_lock() {
    let pool = canterlot_hub::testkit::db().await;
    let f = fixture(pool).await;
    let parent = f.parent("claude_code").await;
    relabel_before_the_lock(&f.pool, f.machine, "claude_code", parent, async {
        let response = f
            .client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{parent}/resume"),
                Some("resume-relabel"),
                Some(json!({})),
            )
            .await;
        match response.status.as_u16() {
            201 => Ok(()),
            status => Err(format!("{status} {}", response.json::<Value>())),
        }
    })
    .await
    .unwrap();
    assert!(f.start_payload(parent).await.is_object());
}
