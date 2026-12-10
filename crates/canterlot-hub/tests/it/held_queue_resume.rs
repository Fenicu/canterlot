//! Владелец продолжает сессию, остановленную отказом входа или подписки, своим
//! сообщением: POST /inputs сам запускает исполнение один раз и в той же транзакции.
//!
//! Агентское сообщение и расписание очередь не поднимают: первое просто ждёт,
//! второе — `Author::Other` и не считается решением владельца.

use axum::http::Method;
use canterlot_hub::{
    conversations::{self, SubmitMessage},
    delivery::{
        ContentBlock, SubmitInput,
        dispatch::{DispatchOutcome, GateInputs, dispatch_next},
        receipts::{InputReceipt, apply_input_receipt, apply_run_finished},
        submit_input,
    },
    executions,
    http::{self, AppState},
    model::ExecutionState,
    testkit::{self, TestClient},
};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::locks::{pid, waiting_behind};

const OUTCOMES: [&str; 5] = [
    "auth_required",
    "provider_go_access",
    "provider_region",
    "provider_account_disabled",
    "provider_billing",
];

struct F {
    pool: PgPool,
    client: TestClient,
    owner: Uuid,
    machine: Uuid,
}

impl F {
    async fn new() -> Self {
        let pool = canterlot_hub::testkit::db().await;
        let (deps, _dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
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
        let client = TestClient::in_process(http::router(AppState::new(deps))).as_owner();
        Self {
            pool,
            client,
            owner,
            machine,
        }
    }

    async fn conversation(&self) -> Uuid {
        testkit::seed_conversation(&self.pool, self.owner, self.machine).await
    }

    async fn terminal(&self, conversation: Uuid, outcome: &str) {
        let started = executions::start(&self.pool, self.owner, conversation, Uuid::now_v7())
            .await
            .unwrap();
        for state in [
            ExecutionState::Starting,
            ExecutionState::Running,
            ExecutionState::Stopping,
        ] {
            executions::set_state(
                &self.pool,
                started.execution_id,
                state,
                None,
                Uuid::now_v7(),
            )
            .await
            .unwrap();
        }
        executions::set_state(
            &self.pool,
            started.execution_id,
            ExecutionState::Failed,
            Some(outcome),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }

    async fn agent_input(&self, conversation: Uuid) -> Uuid {
        submit_input(
            &self.pool,
            SubmitInput {
                owner_id: self.owner,
                conversation_id: conversation,
                idempotency_key: Uuid::now_v7().to_string(),
                content: vec![ContentBlock::Text {
                    text: "итог делегата".into(),
                }],
                received_at: Utc::now(),
                correlation_id: Uuid::now_v7(),
                origin: Some(json!({
                    "kind": "message",
                    "from": Uuid::now_v7(),
                    "chain_depth": 1,
                })),
            },
        )
        .await
        .unwrap()
        .input_id
    }

    async fn owner_post(&self, conversation: Uuid, key: &str, text: &str) -> Value {
        let response = self
            .client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{conversation}/inputs"),
                Some(key),
                Some(json!({"content":[{"type":"text","text":text}]})),
            )
            .await;
        assert_eq!(
            response.status.as_u16(),
            201,
            "{}",
            String::from_utf8_lossy(&response.body)
        );
        response.json()
    }

    async fn executions(&self, conversation: Uuid) -> i64 {
        sqlx::query_scalar("select count(*) from executions where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn latest_execution(&self, conversation: Uuid) -> Uuid {
        sqlx::query_scalar(
            "select id from executions where conversation_id=$1 order by generation desc limit 1",
        )
        .bind(conversation)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn ready(&self, conversation: Uuid) {
        let execution = self.latest_execution(conversation).await;
        for state in [ExecutionState::Starting, ExecutionState::Running] {
            executions::set_state(&self.pool, execution, state, None, Uuid::now_v7())
                .await
                .unwrap();
        }
    }

    async fn dispatch(&self, conversation: Uuid) -> DispatchOutcome {
        dispatch_next(
            &self.pool,
            conversation,
            GateInputs {
                machine_available: true,
                machine_reconciled: true,
                session_capabilities: vec!["pilot_v1".into()],
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap()
    }

    /// Выдача дошла до машины и ход закончился: слот свободен, очередь идёт дальше.
    async fn deliver_and_finish(&self, outcome: DispatchOutcome) -> Uuid {
        let DispatchOutcome::Dispatched {
            input_id,
            command_id,
            execution_id,
            ..
        } = outcome
        else {
            panic!("the input is dispatched: {outcome:?}");
        };
        apply_input_receipt(
            &self.pool,
            command_id,
            1,
            InputReceipt::Accepted,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        apply_run_finished(&self.pool, execution_id, command_id, Uuid::now_v7())
            .await
            .unwrap();
        input_id
    }

    async fn pauses(&self, conversation: Uuid) -> Vec<Value> {
        let pauses: Value =
            sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
                .bind(conversation)
                .fetch_one(&self.pool)
                .await
                .unwrap();
        pauses.as_array().cloned().unwrap_or_default()
    }

    async fn input_state(&self, input: Uuid) -> String {
        sqlx::query_scalar("select state from inputs where id=$1")
            .bind(input)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

/// Пять исходов входа и подписки — единственные, после которых обычное сообщение
/// владельца само поднимает исполнение. Повтор ключа и второе сообщение не дают
/// второго старта, а оба ввода уходят по FIFO после готовности воркера.
#[tokio::test]
async fn an_owner_message_starts_the_account_stopped_session_once() {
    let f = F::new().await;
    for outcome in OUTCOMES {
        let conversation = f.conversation().await;
        f.terminal(conversation, outcome).await;
        let agent = f.agent_input(conversation).await;
        let before = f.executions(conversation).await;
        assert_eq!(before, 1, "{outcome}");

        let key = Uuid::now_v7().to_string();
        let first = f.owner_post(conversation, &key, "я здесь").await;
        assert_eq!(
            f.executions(conversation).await,
            before + 1,
            "{outcome}: exactly one new execution"
        );
        let retry = f.owner_post(conversation, &key, "я здесь").await;
        assert_eq!(retry["input_id"], first["input_id"], "{outcome}");
        assert_eq!(
            f.executions(conversation).await,
            before + 1,
            "{outcome}: the same key does not start twice"
        );
        let owner: Uuid = first["input_id"].as_str().unwrap().parse().unwrap();
        assert_eq!(f.input_state(agent).await, "queued", "{outcome}");
        assert_eq!(f.input_state(owner).await, "queued", "{outcome}");

        f.ready(conversation).await;
        assert_eq!(
            f.deliver_and_finish(f.dispatch(conversation).await).await,
            agent,
            "{outcome}: the delegate message keeps its place"
        );
        assert_eq!(
            f.deliver_and_finish(f.dispatch(conversation).await).await,
            owner,
            "{outcome}: the owner message follows"
        );
        let pauses = f.pauses(conversation).await;
        assert!(
            pauses.iter().all(|pause| pause["reason"] != "fatal_error"),
            "{outcome}: the owner's message clears the account stop: {pauses:?}"
        );
    }
}

/// Владелец не поднимает сессию вручную остановленную, потерянную, ждущую restore
/// или с другой ошибкой: для них остаются прежние действия.
#[tokio::test]
async fn an_owner_message_does_not_bypass_other_stops() {
    let f = F::new().await;
    for case in ["owner_lost", "restore_pending", "user_stop", "crashed"] {
        let conversation = f.conversation().await;
        let started = executions::start(&f.pool, f.owner, conversation, Uuid::now_v7())
            .await
            .unwrap();
        match case {
            "owner_lost" => {
                for state in [ExecutionState::Starting, ExecutionState::Running] {
                    executions::set_state(
                        &f.pool,
                        started.execution_id,
                        state,
                        None,
                        Uuid::now_v7(),
                    )
                    .await
                    .unwrap();
                }
                executions::set_state(
                    &f.pool,
                    started.execution_id,
                    ExecutionState::OwnerLost,
                    None,
                    Uuid::now_v7(),
                )
                .await
                .unwrap();
            }
            "user_stop" => {
                for state in [
                    ExecutionState::Starting,
                    ExecutionState::Running,
                    ExecutionState::Stopping,
                ] {
                    executions::set_state(
                        &f.pool,
                        started.execution_id,
                        state,
                        None,
                        Uuid::now_v7(),
                    )
                    .await
                    .unwrap();
                }
                executions::set_state(
                    &f.pool,
                    started.execution_id,
                    ExecutionState::Stopped,
                    Some("user_stop"),
                    Uuid::now_v7(),
                )
                .await
                .unwrap();
            }
            _ => {
                for state in [
                    ExecutionState::Starting,
                    ExecutionState::Running,
                    ExecutionState::Stopping,
                ] {
                    executions::set_state(
                        &f.pool,
                        started.execution_id,
                        state,
                        None,
                        Uuid::now_v7(),
                    )
                    .await
                    .unwrap();
                }
                executions::set_state(
                    &f.pool,
                    started.execution_id,
                    ExecutionState::Failed,
                    Some(if case == "restore_pending" {
                        "provider_billing"
                    } else {
                        case
                    }),
                    Uuid::now_v7(),
                )
                .await
                .unwrap();
            }
        }
        if case == "restore_pending" {
            sqlx::query(
                "update queue_state set pause_reasons=pause_reasons||'[{\"reason\":\"restore_pending\"}]'::jsonb
                 where conversation_id=$1",
            )
            .bind(conversation)
            .execute(&f.pool)
            .await
            .unwrap();
        }
        if case == "user_stop" {
            sqlx::query(
                "update queue_state set pause_reasons=pause_reasons||'[{\"reason\":\"user_stop\"}]'::jsonb
                 where conversation_id=$1",
            )
            .bind(conversation)
            .execute(&f.pool)
            .await
            .unwrap();
        }
        let agent = f.agent_input(conversation).await;
        let before = f.executions(conversation).await;
        let owner = f
            .owner_post(conversation, &Uuid::now_v7().to_string(), "я здесь")
            .await;
        assert_eq!(
            f.executions(conversation).await,
            before,
            "{case}: no new execution"
        );
        assert_eq!(f.input_state(agent).await, "queued", "{case}");
        let owner: Uuid = owner["input_id"].as_str().unwrap().parse().unwrap();
        assert_eq!(f.input_state(owner).await, "queued", "{case}");
        assert!(
            f.pauses(conversation).await.iter().any(|pause| {
                pause["reason"] == "owner_lost"
                    || pause["reason"] == "restore_pending"
                    || pause["reason"] == "user_stop"
                    || pause["reason"] == "fatal_error"
            }),
            "{case}: the stop stays visible"
        );
    }
}

/// Расписание — не владелец: его ввод не снимает паузу и не запускает исполнение.
#[tokio::test]
async fn a_routine_does_not_release_the_held_queue() {
    let f = F::new().await;
    let conversation = f.conversation().await;
    f.terminal(conversation, "provider_billing").await;
    let agent = f.agent_input(conversation).await;
    // Ровно то состояние, в которое очередь приходит после трёх одинаковых отказов.
    sqlx::query(
        "update queue_state set pause_reasons=pause_reasons||'[{\"reason\":\"repeated_failure\"}]'::jsonb
         where conversation_id=$1",
    )
    .bind(conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    let before = f.executions(conversation).await;

    let request = SubmitMessage {
        owner_id: f.owner,
        conversation_id: conversation,
        key: format!("routine:{}", Uuid::now_v7()),
        content: vec![ContentBlock::Text {
            text: "расписание".into(),
        }],
        attachment_ids: Vec::new(),
        retry_of: None,
        received_at: Utc::now(),
    };
    let mut tx = canterlot_hub::db::begin(&f.pool).await.unwrap();
    conversations::submit_message_in_tx(&mut tx, &request, Uuid::now_v7())
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(
        f.executions(conversation).await,
        before,
        "a routine does not start the session"
    );
    let pauses = f.pauses(conversation).await;
    assert!(
        pauses
            .iter()
            .any(|pause| pause["reason"] == "repeated_failure"),
        "the routine does not clear the held queue: {pauses:?}"
    );
    assert_eq!(f.input_state(agent).await, "queued");

    // Владелец — другое дело: его сообщение снимает остановку.
    f.owner_post(conversation, &Uuid::now_v7().to_string(), "продолжай")
        .await;
    let pauses = f.pauses(conversation).await;
    assert!(
        pauses
            .iter()
            .all(|pause| pause["reason"] != "repeated_failure"),
        "the owner's message releases the queue: {pauses:?}"
    );
}

/// Раннее чтение «ещё не остановлено» устарело, пока ввод ждал очередь: решение
/// принимается заново под замком очереди, и запуск происходит.
#[tokio::test]
async fn a_late_account_stop_is_seen_after_the_queue_wait() {
    let f = F::new().await;
    let conversation = f.conversation().await;
    let started = executions::start(&f.pool, f.owner, conversation, Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(&f.pool, started.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    f.agent_input(conversation).await;

    let mut tx = canterlot_hub::db::begin(&f.pool).await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(conversation)
        .execute(&mut *tx)
        .await
        .unwrap();
    let holder = pid(&mut tx).await;
    let client = f.client.clone();
    let path = format!("/api/v1/conversations/{conversation}/inputs");
    let key = Uuid::now_v7().to_string();
    let post = tokio::spawn(async move {
        client
            .send(
                Method::POST,
                &path,
                Some(&key),
                Some(json!({"content":[{"type":"text","text":"я здесь"}]})),
            )
            .await
    });
    waiting_behind(&f.pool, holder, 1).await;
    // Пока ввод ждёт очередь, исполнение терминально остановилось отказом входа.
    sqlx::query(
        "update executions set state='failed', outcome='auth_required', updated_at=now()
         where id=$1",
    )
    .bind(started.execution_id)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "update queue_state set pause_reasons='[{\"reason\":\"fatal_error\"}]'::jsonb
         where conversation_id=$1",
    )
    .bind(conversation)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let response = post.await.unwrap();
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    assert_eq!(
        f.executions(conversation).await,
        2,
        "the message starts the session after the late stop"
    );
}

/// Раннее чтение «остановлено» устарело: параллельное продолжение создало новое
/// поколение, которое упало не отказом входа. Второго запуска нет.
#[tokio::test]
async fn a_stale_account_stop_is_rechecked_after_the_queue_wait() {
    let f = F::new().await;
    let conversation = f.conversation().await;
    f.terminal(conversation, "auth_required").await;
    f.agent_input(conversation).await;

    let mut tx = canterlot_hub::db::begin(&f.pool).await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(conversation)
        .execute(&mut *tx)
        .await
        .unwrap();
    let holder = pid(&mut tx).await;
    let client = f.client.clone();
    let path = format!("/api/v1/conversations/{conversation}/inputs");
    let key = Uuid::now_v7().to_string();
    let post = tokio::spawn(async move {
        client
            .send(
                Method::POST,
                &path,
                Some(&key),
                Some(json!({"content":[{"type":"text","text":"я здесь"}]})),
            )
            .await
    });
    waiting_behind(&f.pool, holder, 1).await;
    // Пока ввод ждёт, другое действие уже создало поколение 2 и оно упало иначе.
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state,outcome,created_at,updated_at)
         values($1,$2,2,'failed','start_rejected',now(),now())",
    )
    .bind(Uuid::now_v7())
    .bind(conversation)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let response = post.await.unwrap();
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    assert_eq!(
        f.executions(conversation).await,
        2,
        "the stale account stop does not start a third execution"
    );
}

/// Необязательный запуск отказывает доменно (копия убрана): сохранённый ввод и
/// обе паузы остаются, серия не трогается.
#[tokio::test]
async fn a_refused_restart_keeps_the_input_and_mixed_pauses() {
    let f = F::new().await;
    let conversation = f.conversation().await;
    f.terminal(conversation, "provider_billing").await;
    sqlx::query(
        "update queue_state set pause_reasons=pause_reasons||'[{\"reason\":\"repeated_failure\"}]'::jsonb
         where conversation_id=$1",
    )
    .bind(conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("update conversations set worktree='{\"state\":\"removed\"}' where id=$1")
        .bind(conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    let agent = f.agent_input(conversation).await;
    let owner = f
        .owner_post(conversation, &Uuid::now_v7().to_string(), "я здесь")
        .await;
    let owner: Uuid = owner["input_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(f.executions(conversation).await, 1);
    assert_eq!(f.input_state(agent).await, "queued");
    assert_eq!(f.input_state(owner).await, "queued");
    let pauses = f.pauses(conversation).await;
    assert!(
        pauses.iter().any(|pause| pause["reason"] == "fatal_error")
            && pauses
                .iter()
                .any(|pause| pause["reason"] == "repeated_failure"),
        "a refused launch preserves both pauses: {pauses:?}"
    );
}

/// Сбой базы после первой записи запуска откатывает необязательный запуск и всю
/// транзакцию: ввод не коммитится, а клиент видит ошибку.
#[tokio::test]
async fn a_database_failure_after_the_launch_write_rolls_back_the_input() {
    let f = F::new().await;
    let conversation = f.conversation().await;
    f.terminal(conversation, "provider_billing").await;
    f.agent_input(conversation).await;
    sqlx::query(
        "create function test_fail_start() returns trigger language plpgsql as $$
         begin raise exception 'injected start failure'; end $$",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "create trigger test_fail_start before insert on commands for each row
         when (new.kind='start_execution') execute function test_fail_start()",
    )
    .execute(&f.pool)
    .await
    .unwrap();

    let response = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some(&Uuid::now_v7().to_string()),
            Some(json!({"content":[{"type":"text","text":"я здесь"}]})),
        )
        .await;
    assert!(
        response.status.as_u16() >= 500,
        "a database failure is not swallowed: {}",
        response.status
    );
    assert_eq!(
        f.executions(conversation).await,
        1,
        "the refused launch leaves no execution"
    );
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(conversation)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(inputs, 1, "only the delegate input remains");
}

/// Пометка потерянного входа OpenCode останавливает и запуск по сообщению
/// владельца; после снятия пометки то же сообщение поднимает сессию.
#[tokio::test]
async fn a_lost_opencode_login_blocks_the_owner_input_restart() {
    let f = F::new().await;
    let conversation = f.conversation().await;
    sqlx::query(
        "update conversations set harness='opencode', model='opencode/test-model' where id=$1",
    )
    .bind(conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    let started = executions::start(&f.pool, f.owner, conversation, Uuid::now_v7())
        .await
        .unwrap();
    for state in [
        ExecutionState::Starting,
        ExecutionState::Running,
        ExecutionState::Stopping,
    ] {
        executions::set_state(&f.pool, started.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    executions::set_state(
        &f.pool,
        started.execution_id,
        ExecutionState::Failed,
        Some("auth_required"),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,auth_required)
         values($1,'opencode','opencode','OpenCode','[{\"provider\":\"opencode\"}]'::jsonb)",
    )
    .bind(f.machine)
    .execute(&f.pool)
    .await
    .unwrap();
    let agent = f.agent_input(conversation).await;
    f.owner_post(conversation, &Uuid::now_v7().to_string(), "я здесь")
        .await;
    assert_eq!(
        f.executions(conversation).await,
        1,
        "the mark stops the launch"
    );
    assert_eq!(f.input_state(agent).await, "queued");
    assert!(
        f.pauses(conversation)
            .await
            .iter()
            .any(|pause| pause["reason"] == "fatal_error"),
        "the stop stays visible while the mark is present"
    );

    sqlx::query("update machine_harnesses set auth_required='[]'::jsonb where machine_id=$1 and harness='opencode'")
        .bind(f.machine)
        .execute(&f.pool)
        .await
        .unwrap();
    f.owner_post(conversation, &Uuid::now_v7().to_string(), "я снова здесь")
        .await;
    assert_eq!(
        f.executions(conversation).await,
        2,
        "after the mark is gone the owner message starts the session"
    );
}
