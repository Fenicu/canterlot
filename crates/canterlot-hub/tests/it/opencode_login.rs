//! Вход OpenCode из приложения: HTTP владельца, срок попытки, стирание ссылки и кода,
//! эпизоды потери входа и продолжение упавших сессий.

use axum::http::Method;
use canterlot_hub::scheduler::{ClaimedJob, JobKind};
use canterlot_hub::{
    http::{self, AppState},
    notify::{self, PushSettings},
    opencode_login::{self, LoginView},
    session,
    session_tools::continuations,
    testkit::{self, TestClient},
};
use canterlot_proto::worker::v1::{
    HarnessInfo, MachineReport, OpenCodeLoginState, ProviderAuthRequirement, RunEnd, control_down,
    record_body::Body, *,
};
use chrono::{TimeDelta, Utc};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::task3::{Run, accepted};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const CAPABILITY: &str = session::CAPABILITY_OPENCODE_LOGIN_V1;

fn code(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body).expect("json")["error"]["code"]
        .as_str()
        .expect("code")
        .to_owned()
}

struct Fixture {
    pool: PgPool,
    state: AppState,
    client: TestClient,
    owner: Uuid,
    machine: Uuid,
    lease: Option<session::TestLease>,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let pool = testkit::db().await;
        let (deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let owner = deps.installation.owner_id;
        let machine = Uuid::now_v7();
        sqlx::query("insert into machines(id,owner_id,name,availability) values($1,$2,'opencode-box','available')")
            .bind(machine)
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        let registry = deps.registry.clone();
        let state = AppState::new(deps);
        let client = TestClient::in_process(http::router(state.clone())).as_owner();
        let lease = Some(registry.connect_for_tests(machine, &[CAPABILITY.to_owned()]));
        Self {
            pool,
            state,
            client,
            owner,
            machine,
            lease,
            _dir: dir,
        }
    }

    fn path(&self) -> String {
        format!("/api/v1/machines/{}/harnesses/opencode/login", self.machine)
    }

    /// Запрос воркера из потока управления: без него состояние нечем ответить.
    fn request_id(&mut self) -> Uuid {
        let message = self
            .lease
            .as_mut()
            .expect("live worker")
            .commands()
            .try_recv()
            .expect("login request reaches the worker");
        let Some(control_down::Msg::RequestOpencodeLogin(request)) = message.msg else {
            panic!("not a login request");
        };
        Uuid::parse_str(&request.request_id).unwrap()
    }

    async fn send(&self, method: Method, path: &str) -> (u16, Value) {
        let response = self.client.send(method, path, None, None).await;
        let body = if response.body.is_empty() {
            Value::Null
        } else {
            response.json()
        };
        (response.status.as_u16(), body)
    }

    async fn get(&self) -> LoginView {
        let (status, body) = self.send(Method::GET, &self.path()).await;
        assert_eq!(status, 200, "{body}");
        serde_json::from_value(body).unwrap()
    }

    async fn start(&self) -> (u16, Value) {
        self.send(Method::POST, &self.path()).await
    }

    async fn events(&self) -> Vec<Value> {
        sqlx::query_scalar(
            "select payload from events where kind='harness_login_changed'
              and payload->>'machine_id'=$1 order by scope_seq",
        )
        .bind(self.machine.to_string())
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn start_requires_a_recent_sign_in() -> TestResult {
    let mut fx = Fixture::new().await;
    sqlx::query("update owner_sessions set authenticated_at=now()-interval '11 minutes'")
        .execute(&fx.pool)
        .await?;
    let (status, body) = fx.start().await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(
        code(serde_json::to_string(&body)?.as_bytes()),
        "reauth_required"
    );
    assert!(
        fx.lease.as_mut().unwrap().commands().try_recv().is_err(),
        "nothing reaches the worker"
    );
    Ok(())
}

#[tokio::test]
async fn the_resume_switch_is_its_own_call() -> TestResult {
    let mut fx = Fixture::new().await;
    let (status, body) = fx.start().await;
    assert_eq!(status, 200, "{body}");
    let _ = fx.request_id();
    // POST не переключает: переключатель — отдельный PATCH.
    let response = fx
        .client
        .send(
            Method::PATCH,
            &fx.path(),
            None,
            Some(serde_json::json!({"resume": false})),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        200,
        "{:?}",
        response.json::<Value>()
    );
    let view: LoginView = response.json();
    assert_eq!(view.state.as_deref(), Some("pending"));
    assert!(!view.resume);
    let (status, body) = fx.start().await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["resume"], false, "POST returns the owner's choice");
    // Без тела PATCH ничего не меняет и отвечает отказом разбора.
    let response = fx.client.send(Method::PATCH, &fx.path(), None, None).await;
    assert_eq!(response.status.as_u16(), 400);
    Ok(())
}

#[tokio::test]
async fn a_pending_attempt_shows_the_link_and_complete_erases_it() -> TestResult {
    let mut fx = Fixture::new().await;
    let (status, body) = fx.start().await;
    assert_eq!(status, 200, "{body}");
    let view: LoginView = serde_json::from_value(body)?;
    assert_eq!(view.state.as_deref(), Some("pending"));
    assert!(view.supported);
    let request_id = fx.request_id();
    let pending = OpenCodeLoginState {
        request_id: request_id.to_string(),
        state: "pending".into(),
        url: "https://opencode.ai/auth/device?user_code=AB12".into(),
        user_code: "AB12".into(),
        expires_at_ms: (Utc::now().timestamp_millis() + 600_000) as u64,
        ..Default::default()
    };
    opencode_login::apply_state(&fx.pool, fx.machine, &pending, Utc::now()).await?;
    let view = fx.get().await;
    assert_eq!(view.state.as_deref(), Some("pending"));
    assert_eq!(
        view.url.as_deref(),
        Some("https://opencode.ai/auth/device?user_code=AB12")
    );
    assert_eq!(view.user_code.as_deref(), Some("AB12"));

    let complete = OpenCodeLoginState {
        request_id: request_id.to_string(),
        state: "complete".into(),
        account_label: "owner@example.test".into(),
        ..Default::default()
    };
    opencode_login::apply_state(&fx.pool, fx.machine, &complete, Utc::now()).await?;
    // Первый итог окончателен даже при запоздалой отмене или отказе.
    for (state, reason) in [("cancelled", "cancelled"), ("failed", "not_ready")] {
        let late = OpenCodeLoginState {
            request_id: request_id.to_string(),
            state: state.into(),
            reason: reason.into(),
            ..Default::default()
        };
        opencode_login::apply_state(&fx.pool, fx.machine, &late, Utc::now()).await?;
    }
    let view = fx.get().await;
    assert_eq!(view.state.as_deref(), Some("complete"));
    assert_eq!(view.url, None);
    assert_eq!(view.user_code, None);
    assert_eq!(view.account_label.as_deref(), Some("owner@example.test"));

    // Ссылка и код стёрты и из уже записанных событий.
    let events = fx.events().await;
    assert!(events.iter().all(|event| event["url"].is_null()));
    assert!(events.iter().all(|event| event["user_code"].is_null()));
    assert_eq!(events.last().unwrap()["state"], "complete");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_concurrent_starts_make_one_attempt() -> TestResult {
    let fx = Fixture::new().await;
    // Два POST приходят одновременно: запрос воркера должен уйти только один, а строка
    // попытки и её событие остаться в единственном числе.
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let start = |barrier: std::sync::Arc<tokio::sync::Barrier>| {
        let pool = fx.pool.clone();
        let machine = fx.machine;
        tokio::spawn(async move {
            barrier.wait().await;
            opencode_login::start_or_current(&pool, machine, Utc::now()).await
        })
    };
    let (first, second) = tokio::join!(start(barrier.clone()), start(barrier));
    let (first, second) = (first??, second??);
    let started: Vec<Uuid> = [first.1, second.1].into_iter().flatten().collect();
    assert_eq!(started.len(), 1, "one start, one request: {started:?}");
    let stored: Uuid =
        sqlx::query_scalar("select request_id from machine_login_attempts where machine_id=$1")
            .bind(fx.machine)
            .fetch_one(&fx.pool)
            .await?;
    assert_eq!(stored, started[0], "the shown attempt is the one started");
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from events where kind='harness_login_changed'
           and payload->>'machine_id'=$1 and payload->>'state'='pending'",
    )
    .bind(fx.machine.to_string())
    .fetch_one(&fx.pool)
    .await?;
    assert_eq!(pending, 1, "one start, one event");
    Ok(())
}

#[tokio::test]
async fn the_hub_rechecks_the_login_url() -> TestResult {
    let mut fx = Fixture::new().await;
    let (status, _) = fx.start().await;
    assert_eq!(status, 200);
    let request_id = fx.request_id();
    let reply = OpenCodeLoginState {
        request_id: request_id.to_string(),
        state: "pending".into(),
        url: "http://evil.example.test/auth?user_code=AB12".into(),
        user_code: "AB12".into(),
        ..Default::default()
    };
    opencode_login::apply_state(&fx.pool, fx.machine, &reply, Utc::now()).await?;
    let view = fx.get().await;
    assert_eq!(view.state.as_deref(), Some("failed"));
    assert_eq!(view.reason.as_deref(), Some("unexpected_flow"));
    assert_eq!(view.url, None);
    assert!(fx.events().await.iter().all(|event| event["url"].is_null()));
    Ok(())
}

#[tokio::test]
async fn pending_expires_on_the_hub_clock_and_fails_when_the_machine_drops() -> TestResult {
    let mut fx = Fixture::new().await;
    let (status, _) = fx.start().await;
    assert_eq!(status, 200);
    let request_id = fx.request_id();
    let reply = OpenCodeLoginState {
        request_id: request_id.to_string(),
        state: "pending".into(),
        url: "https://opencode.ai/auth/device?user_code=ZZ9".into(),
        user_code: "ZZ9".into(),
        expires_at_ms: 1,
        ..Default::default()
    };
    opencode_login::apply_state(&fx.pool, fx.machine, &reply, Utc::now()).await?;
    // Срок по часам хаба: воркер назвал давно прошедшее время.
    opencode_login::expire_due(&fx.pool, &fx.state.registry, Utc::now()).await;
    let view = fx.get().await;
    assert_eq!(view.state.as_deref(), Some("expired"));
    assert_eq!(view.reason.as_deref(), Some("expired"));

    // Новая попытка и обрыв сеанса машины.
    let (status, _) = fx.start().await;
    assert_eq!(status, 200);
    let _ = fx.request_id();
    fx.lease = None;
    opencode_login::expire_due(&fx.pool, &fx.state.registry, Utc::now()).await;
    let view = fx.get().await;
    assert_eq!(view.state.as_deref(), Some("failed"));
    assert_eq!(view.reason.as_deref(), Some("machine_offline"));
    Ok(())
}

#[tokio::test]
async fn deleting_a_machine_scrubs_the_login_link_from_events() -> TestResult {
    let mut fx = Fixture::new().await;
    let (status, _) = fx.start().await;
    assert_eq!(status, 200);
    let request_id = fx.request_id();
    opencode_login::apply_state(
        &fx.pool,
        fx.machine,
        &OpenCodeLoginState {
            request_id: request_id.to_string(),
            state: "pending".into(),
            url: "https://opencode.ai/auth/device?user_code=AB12".into(),
            user_code: "AB12".into(),
            expires_at_ms: (Utc::now().timestamp_millis() + 600_000) as u64,
            ..Default::default()
        },
        Utc::now(),
    )
    .await?;
    assert!(
        fx.events()
            .await
            .iter()
            .any(|event| !event["url"].is_null())
    );
    sqlx::query("update machines set pending_enrollment=true where id=$1")
        .bind(fx.machine)
        .execute(&fx.pool)
        .await?;
    canterlot_hub::enroll::revoke_pending(&fx.pool, fx.owner, fx.machine).await?;
    let events: Vec<Value> = sqlx::query_scalar(
        "select payload from events where kind='harness_login_changed'
           and payload->>'machine_id'=$1 order by scope_seq",
    )
    .bind(fx.machine.to_string())
    .fetch_all(&fx.pool)
    .await?;
    assert!(!events.is_empty(), "the events outlive the machine row");
    assert!(events.iter().all(|event| event["url"].is_null()));
    assert!(events.iter().all(|event| event["user_code"].is_null()));
    Ok(())
}

#[tokio::test]
async fn the_card_shows_auth_required_from_the_worker_mark() -> TestResult {
    let fx = Fixture::new().await;
    notify::configure(
        &fx.pool,
        Some(&PushSettings {
            waiting: true,
            turn_finished: true,
            failures: true,
            timezone: "UTC".into(),
        }),
    )
    .await?;
    let report = |marks: Vec<ProviderAuthRequirement>| MachineReport {
        worker_version: "test".into(),
        allowed_roots: vec!["/tmp".into()],
        harnesses: vec![HarnessInfo {
            harness: "opencode".into(),
            provider: "opencode".into(),
            title: "OpenCode".into(),
            permission_modes: vec!["ask".into()],
            models: vec![ModelInfo {
                id: "opencode-go/pro".into(),
                title: "Pro".into(),
                ..Default::default()
            }],
            auth_required: marks,
            ..Default::default()
        }],
        ..Default::default()
    };
    let mark = || ProviderAuthRequirement {
        provider: "opencode-go".into(),
        reason: String::new(),
    };
    for (marks, auth) in [
        (Vec::new(), "ok"),
        (vec![mark()], "required"),
        (Vec::new(), "ok"),
        (vec![mark()], "required"),
    ] {
        canterlot_hub::machine_info::apply_report_with_capabilities(
            &fx.pool,
            fx.owner,
            fx.machine,
            &report(marks),
            &[CAPABILITY.to_owned()],
            Uuid::now_v7(),
        )
        .await?;
        let (status, body) = fx
            .send(Method::GET, &format!("/api/v1/machines/{}", fx.machine))
            .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["harnesses"][0]["auth"], auth, "{body}");
    }
    // Пометка открывает эпизод один раз, а после снятия новая пометка — новый.
    let mut pushes: i64 = sqlx::query_scalar("select count(*) from owner_pushes where kind=$1")
        .bind(notify::KIND_CREDENTIAL_AUTH)
        .fetch_one(&fx.pool)
        .await?;
    assert_eq!(pushes, 2, "one push per episode");
    // Один вход Console гасит оба провайдера: две пометки — всё ещё один эпизод и пуш.
    for marks in [
        Vec::new(),
        vec![
            mark(),
            ProviderAuthRequirement {
                provider: "opencode".into(),
                reason: String::new(),
            },
        ],
    ] {
        canterlot_hub::machine_info::apply_report_with_capabilities(
            &fx.pool,
            fx.owner,
            fx.machine,
            &report(marks),
            &[CAPABILITY.to_owned()],
            Uuid::now_v7(),
        )
        .await?;
    }
    pushes = sqlx::query_scalar("select count(*) from owner_pushes where kind=$1")
        .bind(notify::KIND_CREDENTIAL_AUTH)
        .fetch_one(&fx.pool)
        .await?;
    assert_eq!(pushes, 3, "both OpenCode providers share one episode");
    Ok(())
}

// ---------------------------------------------------------------- продолжение

async fn failed_run(run: &mut Run, pool: &PgPool) -> (Uuid, Uuid) {
    let input = run.input(pool).await;
    let command: Uuid = sqlx::query_scalar("select command_id from inputs where id=$1")
        .bind(input.input_id)
        .fetch_one(pool)
        .await
        .unwrap();
    let ms = Utc::now().timestamp_millis();
    run.send(vec![accepted(command, ms)]).await;
    run.send(vec![Body::RunFinished(RunFinished {
        adopted: false,
        execution_id: run.execution.execution_id.to_string(),
        input_command_id: command.to_string(),
        duration_ms: 1000,
        machine_time_ms: ms as u64,
        context_tokens: 10,
        context_window_tokens: 1000,
        usage: Vec::new(),
        git: None,
        end: RunEnd::Failed as i32,
        error_category: "authentication_failed".into(),
        resolved_fork_cut: None,
    })])
    .await;
    (input.input_id, command)
}

/// Ещё один ход того же исполнения: модель, исход и категория задаются явно.
async fn turn(
    run: &mut Run,
    pool: &PgPool,
    model: &str,
    end: RunEnd,
    category: &str,
) -> (Uuid, Uuid) {
    sqlx::query("update executions set model_requested=$2 where id=$1")
        .bind(run.execution.execution_id)
        .bind(model)
        .execute(pool)
        .await
        .unwrap();
    let input = run.input(pool).await;
    let command: Uuid = sqlx::query_scalar("select command_id from inputs where id=$1")
        .bind(input.input_id)
        .fetch_one(pool)
        .await
        .unwrap();
    let ms = Utc::now().timestamp_millis();
    run.send(vec![accepted(command, ms)]).await;
    run.send(vec![Body::RunFinished(RunFinished {
        adopted: false,
        execution_id: run.execution.execution_id.to_string(),
        input_command_id: command.to_string(),
        duration_ms: 1000,
        machine_time_ms: ms as u64,
        context_tokens: 10,
        context_window_tokens: 1000,
        usage: Vec::new(),
        git: None,
        end: end as i32,
        error_category: category.into(),
        resolved_fork_cut: None,
    })])
    .await;
    (input.input_id, command)
}

async fn login_fixture() -> (PgPool, Run) {
    let pool = testkit::db().await;
    let run = Run::new(&pool).await;
    sqlx::query("update conversations set harness='opencode',model='opencode-go/pro' where id=$1")
        .bind(run.seed.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update executions set model_requested='opencode-go/pro' where id=$1")
        .bind(run.execution.execution_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update machines set availability='available',limits_ok=true")
        .bind(run.seed.machine_id)
        .execute(&pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    opencode_login::open_episode_in_tx(
        &mut tx,
        run.seed.machine_id,
        "opencode",
        opencode_login::HARNESS,
        "opencode-go",
        "",
        Utc::now() - TimeDelta::minutes(5),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    (pool, run)
}

#[tokio::test]
async fn only_untouched_sessions_that_failed_on_sign_in_are_resumed() -> TestResult {
    let (pool, mut run) = login_fixture().await;
    let (_, command) = failed_run(&mut run, &pool).await;
    let now = Utc::now();
    assert_eq!(
        opencode_login::resumable_count(&pool, run.seed.machine_id, now).await?,
        1
    );

    // Владелец успел что-то написать после сбоя: сессия не продолжается.
    run.input(&pool).await;
    assert_eq!(
        opencode_login::resumable_count(&pool, run.seed.machine_id, now).await?,
        0
    );
    sqlx::query("delete from inputs where conversation_id=$1 and command_id<>$2")
        .bind(run.seed.conversation_id)
        .bind(command)
        .execute(&pool)
        .await?;
    sqlx::query("update queue_state set run_slot='free',run_slot_input_id=null,run_slot_attempt=null where conversation_id=$1")
        .bind(run.seed.conversation_id)
        .execute(&pool)
        .await?;

    // Остановленная владельцем — тоже нет.
    sqlx::query("update executions set owner_stop_requested=true where id=$1")
        .bind(run.execution.execution_id)
        .execute(&pool)
        .await?;
    assert_eq!(
        opencode_login::resumable_count(&pool, run.seed.machine_id, now).await?,
        0
    );
    sqlx::query("update executions set owner_stop_requested=false where id=$1")
        .bind(run.execution.execution_id)
        .execute(&pool)
        .await?;
    assert_eq!(
        opencode_login::resumable_count(&pool, run.seed.machine_id, now).await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn only_failed_turns_of_the_lost_providers_are_resumable() -> TestResult {
    let (pool, mut run) = login_fixture().await;
    let machine = run.seed.machine_id;
    let count = |pool: &PgPool| {
        let pool = pool.clone();
        async move { opencode_login::resumable_count(&pool, machine, Utc::now()).await }
    };

    turn(&mut run, &pool, "opencode-go/pro", RunEnd::Completed, "").await;
    assert_eq!(count(&pool).await?, 0, "a completed turn is not a failure");

    turn(&mut run, &pool, "opencode-go/pro", RunEnd::Interrupted, "").await;
    assert_eq!(count(&pool).await?, 0, "an interrupted turn is not resumed");

    turn(
        &mut run,
        &pool,
        "claude-code/opus",
        RunEnd::Failed,
        "authentication_failed",
    )
    .await;
    assert_eq!(
        count(&pool).await?,
        0,
        "another provider's auth failure is not this sign-in"
    );

    turn(
        &mut run,
        &pool,
        "opencode-go/pro",
        RunEnd::Failed,
        "authentication_failed",
    )
    .await;
    assert_eq!(
        count(&pool).await?,
        1,
        "the failed OpenCode turn is resumed"
    );
    Ok(())
}

#[tokio::test]
async fn a_login_resume_job_refuses_a_turn_that_did_not_fail_on_sign_in() -> TestResult {
    let (pool, mut run) = login_fixture().await;
    let (_, command) = turn(&mut run, &pool, "opencode-go/pro", RunEnd::Completed, "").await;
    allow_resume(&pool, run.seed.machine_id, true).await;
    // Задание могло встать до того, как ход переписал свой исход: проверка при срабатывании
    // не повторяет отбор вслепую.
    let payload = serde_json::json!({
        "action": "login_resume",
        "trigger_run_id": command,
        "finish": "1",
        "category": "login",
    });
    let job_id = Uuid::now_v7();
    sqlx::query(
        "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload)
         values($1,'session_task',$2,$3,now(),$4)",
    )
    .bind(job_id)
    .bind(run.seed.owner_id)
    .bind(run.seed.conversation_id)
    .bind(&payload)
    .execute(&pool)
    .await?;
    let job = ClaimedJob {
        id: job_id,
        kind: JobKind::SessionTask,
        owner_id: run.seed.owner_id,
        conversation_id: Some(run.seed.conversation_id),
        run_at: Utc::now(),
        payload,
        attempts: 0,
    };
    let mut tx = pool.begin().await.unwrap();
    let outcome =
        continuations::run_login_job_in_tx(&mut tx, &job, None, Utc::now(), Uuid::now_v7())
            .await
            .unwrap();
    tx.commit().await.unwrap();
    assert!(
        matches!(
            outcome,
            canterlot_hub::crunch::JobOutcome::Cancelled("not_auth_failure")
        ),
        "{outcome:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_login_resume_job_sends_the_continuation_input() -> TestResult {
    let (pool, mut run) = login_fixture().await;
    let (_, command) = failed_run(&mut run, &pool).await;
    let now = Utc::now();
    let mut tx = pool.begin().await.unwrap();
    opencode_login::schedule_resume_in_tx(&mut tx, run.seed.machine_id, now).await?;
    tx.commit().await.unwrap();
    allow_resume(&pool, run.seed.machine_id, true).await;
    let (job_id, payload): (Uuid, Value) = sqlx::query_as(
        "select id,payload from scheduled_jobs where conversation_id=$1 and payload->>'action'='login_resume'",
    )
    .bind(run.seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    let job = ClaimedJob {
        id: job_id,
        kind: JobKind::SessionTask,
        owner_id: run.seed.owner_id,
        conversation_id: Some(run.seed.conversation_id),
        run_at: now,
        payload,
        attempts: 0,
    };
    let mut tx = pool.begin().await.unwrap();
    let outcome =
        continuations::run_login_job_in_tx(&mut tx, &job, None, Utc::now(), Uuid::now_v7())
            .await
            .unwrap();
    tx.commit().await.unwrap();
    let canterlot_hub::crunch::JobOutcome::Done(value) = outcome else {
        panic!("login resume did not send: {outcome:?}");
    };
    let input_id: Uuid = value["input_id"].as_str().unwrap().parse().unwrap();
    let origin: Value = sqlx::query_scalar("select origin from inputs where id=$1")
        .bind(input_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(origin["kind"], "login_resume");
    assert_eq!(
        origin["event"]["session_id"],
        run.seed.conversation_id.to_string()
    );
    // Номер и текст продолжения относятся ко входу, а не к временной ошибке API.
    let text: String = sqlx::query_scalar("select content->0->>'text' from inputs where id=$1")
        .bind(input_id)
        .fetch_one(&pool)
        .await?;
    assert!(text.contains("signed in to OpenCode"), "{text}");
    let _ = command;
    Ok(())
}

#[tokio::test]
async fn a_login_resume_job_drops_when_a_manual_input_won_the_race() -> TestResult {
    let (pool, mut run) = login_fixture().await;
    let (_, command) = failed_run(&mut run, &pool).await;
    let now = Utc::now();
    let mut tx = pool.begin().await.unwrap();
    let queued = opencode_login::schedule_resume_in_tx(&mut tx, run.seed.machine_id, now).await?;
    tx.commit().await.unwrap();
    assert_eq!(queued, 1);
    allow_resume(&pool, run.seed.machine_id, true).await;
    let (job_id, payload): (Uuid, Value) = sqlx::query_as(
        "select id,payload from scheduled_jobs where conversation_id=$1 and payload->>'action'='login_resume'",
    )
    .bind(run.seed.conversation_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(payload["trigger_run_id"], command.to_string());
    let job = ClaimedJob {
        id: job_id,
        kind: JobKind::SessionTask,
        owner_id: run.seed.owner_id,
        conversation_id: Some(run.seed.conversation_id),
        run_at: now,
        payload,
        attempts: 0,
    };
    // Ручной ввод после постановки: задание не дублирует его.
    run.input(&pool).await;
    let mut tx = pool.begin().await.unwrap();
    let outcome =
        continuations::run_login_job_in_tx(&mut tx, &job, None, Utc::now(), Uuid::now_v7())
            .await
            .unwrap();
    tx.commit().await.unwrap();
    assert!(
        matches!(
            outcome,
            canterlot_hub::crunch::JobOutcome::Cancelled("newer_input")
        ),
        "{outcome:?}"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from inputs where conversation_id=$1 and origin->>'kind'='login_resume'"
        )
        .bind(run.seed.conversation_id)
        .fetch_one(&pool)
        .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn a_second_loss_starts_a_new_attempt() -> TestResult {
    let (pool, run) = login_fixture().await;
    let machine = run.seed.machine_id;
    let now = Utc::now();
    let insert_complete = |ended_at: chrono::DateTime<Utc>| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "insert into machine_login_attempts(machine_id,request_id,state,account_label,
                   resume,started_at,ended_at,updated_at)
                 values($1,$2,'complete','owner@example.test',true,$3,$4,$4)
                 on conflict(machine_id) do update set
                   request_id=excluded.request_id,state='complete',
                   account_label=excluded.account_label,resume=true,
                   started_at=excluded.started_at,ended_at=excluded.ended_at,
                   updated_at=excluded.updated_at,resume_scheduled=true",
            )
            .bind(machine)
            .bind(Uuid::now_v7())
            .bind(ended_at - TimeDelta::minutes(10))
            .bind(ended_at)
            .execute(&pool)
            .await
            .unwrap();
        }
    };

    // Вход завершился раньше открытия текущего эпизода: пометки может уже не быть, но
    // это потеря после удачного входа, значит нужна новая попытка.
    insert_complete(now - TimeDelta::minutes(10)).await;
    let (view, request) = opencode_login::start_or_current(&pool, machine, now).await?;
    assert!(request.is_some(), "the lost sign-in starts a new attempt");
    assert_eq!(view.state.as_deref(), Some("pending"));

    // Вход завершился уже внутри эпизода входа нет: возвращается он же.
    insert_complete(now).await;
    let (view, request) = opencode_login::start_or_current(&pool, machine, now).await?;
    assert!(request.is_none(), "a healthy complete attempt is returned");
    assert_eq!(view.state.as_deref(), Some("complete"));

    // Пометка `auth: required` на харнессе — второй признак потери после входа.
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,permission_modes,
           models,auth_required)
         values($1,'opencode','opencode','OpenCode','[]','[]',$2)
         on conflict(machine_id,harness) do update set auth_required=excluded.auth_required",
    )
    .bind(machine)
    .bind(serde_json::json!([{"provider": "opencode-go", "reason": ""}]))
    .execute(&pool)
    .await?;
    let (view, request) = opencode_login::start_or_current(&pool, machine, now).await?;
    assert!(request.is_some(), "a marked harness starts a new attempt");
    assert_eq!(view.state.as_deref(), Some("pending"));
    Ok(())
}

#[tokio::test]
async fn the_toggle_off_continues_nothing_until_it_is_turned_on() -> TestResult {
    let (pool, mut run) = login_fixture().await;
    let (_, _) = failed_run(&mut run, &pool).await;
    let machine = run.seed.machine_id;
    // Попытка идёт с выключенным переключателем.
    sqlx::query(
        "insert into machine_login_attempts(machine_id,request_id,state,resume)
         values($1,$2,'pending',false)",
    )
    .bind(machine)
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await?;
    let request_id: Uuid =
        sqlx::query_scalar("select request_id from machine_login_attempts where machine_id=$1")
            .bind(machine)
            .fetch_one(&pool)
            .await?;
    opencode_login::apply_state(
        &pool,
        machine,
        &OpenCodeLoginState {
            request_id: request_id.to_string(),
            state: "complete".into(),
            account_label: "owner@example.test".into(),
            ..Default::default()
        },
        Utc::now(),
    )
    .await?;
    let jobs = |pool: &PgPool| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "select count(*) from scheduled_jobs where payload->>'action'='login_resume'",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(jobs(&pool).await, 0);

    // POST только возвращает завершённую попытку и не трогает переключатель.
    let (_, request) = opencode_login::start_or_current(&pool, machine, Utc::now()).await?;
    assert!(
        request.is_none(),
        "завершённая попытка не начинается заново"
    );
    assert_eq!(jobs(&pool).await, 0);

    // Включение — свой вызов и сразу ставит продолжение.
    let view = opencode_login::set_resume(&pool, machine, true, Utc::now()).await?;
    assert!(view.resume);
    assert_eq!(jobs(&pool).await, 1);

    // Выключение снимает ещё не сработавшее задание.
    let view = opencode_login::set_resume(&pool, machine, false, Utc::now()).await?;
    assert!(!view.resume);
    assert_eq!(jobs(&pool).await, 0);

    // Включение после выключения снова ставит продолжение, повтор не дублирует.
    opencode_login::set_resume(&pool, machine, true, Utc::now()).await?;
    assert_eq!(jobs(&pool).await, 1);
    opencode_login::set_resume(&pool, machine, true, Utc::now()).await?;
    assert_eq!(jobs(&pool).await, 1);
    Ok(())
}

/// Задание перечитывает переключатель: выключенный после постановки останавливает и его.
async fn resume_job(pool: &PgPool, run: &Run) -> ClaimedJob {
    let (job_id, payload): (Uuid, Value) = sqlx::query_as(
        "select id,payload from scheduled_jobs where conversation_id=$1
           and payload->>'action'='login_resume'",
    )
    .bind(run.seed.conversation_id)
    .fetch_one(pool)
    .await
    .unwrap();
    ClaimedJob {
        id: job_id,
        kind: JobKind::SessionTask,
        owner_id: run.seed.owner_id,
        conversation_id: Some(run.seed.conversation_id),
        run_at: Utc::now(),
        payload,
        attempts: 0,
    }
}

async fn allow_resume(pool: &PgPool, machine: Uuid, resume: bool) {
    sqlx::query(
        "insert into machine_login_attempts(machine_id,request_id,state,resume,ended_at)
             values($1,$2,'complete',$3,now())
             on conflict(machine_id) do update set resume=excluded.resume",
    )
    .bind(machine)
    .bind(Uuid::now_v7())
    .bind(resume)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_turn_stopped_by_the_auth_diagnostic_is_restarted_and_continued() -> TestResult {
    let (pool, mut run) = login_fixture().await;
    failed_run(&mut run, &pool).await;
    let machine = run.seed.machine_id;
    let now = Utc::now();
    // `provider.auth` останавливает исполнение: это упавший ход, а не живой, и ручное
    // «Продолжить» начинало бы исполнение заново.
    canterlot_hub::executions::set_state(
        &pool,
        run.execution.execution_id,
        canterlot_hub::model::ExecutionState::Stopping,
        None,
        Uuid::now_v7(),
    )
    .await?;
    canterlot_hub::executions::set_state(
        &pool,
        run.execution.execution_id,
        canterlot_hub::model::ExecutionState::Failed,
        Some("auth_required"),
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        opencode_login::resumable_count(&pool, machine, now).await?,
        1
    );
    allow_resume(&pool, machine, true).await;
    let mut tx = pool.begin().await.unwrap();
    opencode_login::schedule_resume_in_tx(&mut tx, machine, now).await?;
    tx.commit().await.unwrap();
    let job = resume_job(&pool, &run).await;
    let mut tx = pool.begin().await.unwrap();
    let outcome =
        continuations::run_login_job_in_tx(&mut tx, &job, None, Utc::now(), Uuid::now_v7())
            .await
            .unwrap();
    tx.commit().await.unwrap();
    assert!(
        matches!(outcome, canterlot_hub::crunch::JobOutcome::Done(_)),
        "{outcome:?}"
    );
    let latest: i64 =
        sqlx::query_scalar("select max(generation) from executions where conversation_id=$1")
            .bind(run.seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(
        latest > run.execution.generation,
        "the stopped execution is started again"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from inputs where conversation_id=$1
               and origin->>'kind'='login_resume'",
        )
        .bind(run.seed.conversation_id)
        .fetch_one(&pool)
        .await?,
        1,
        "the continuation input goes to the new execution"
    );
    Ok(())
}

#[tokio::test]
async fn a_login_resume_job_stops_when_the_toggle_went_off() -> TestResult {
    let (pool, mut run) = login_fixture().await;
    failed_run(&mut run, &pool).await;
    let now = Utc::now();
    let mut tx = pool.begin().await.unwrap();
    opencode_login::schedule_resume_in_tx(&mut tx, run.seed.machine_id, now).await?;
    tx.commit().await.unwrap();
    allow_resume(&pool, run.seed.machine_id, false).await;
    let job = resume_job(&pool, &run).await;
    let mut tx = pool.begin().await.unwrap();
    let outcome =
        continuations::run_login_job_in_tx(&mut tx, &job, None, Utc::now(), Uuid::now_v7())
            .await
            .unwrap();
    tx.commit().await.unwrap();
    assert!(
        matches!(
            outcome,
            canterlot_hub::crunch::JobOutcome::Cancelled("resume_off")
        ),
        "{outcome:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_login_resume_job_waits_for_the_new_sign_in() -> TestResult {
    let (pool, mut run) = login_fixture().await;
    failed_run(&mut run, &pool).await;
    let now = Utc::now();
    let mut tx = pool.begin().await.unwrap();
    opencode_login::schedule_resume_in_tx(&mut tx, run.seed.machine_id, now).await?;
    tx.commit().await.unwrap();
    allow_resume(&pool, run.seed.machine_id, true).await;
    // Вход потерян снова: старая удача больше не повод продолжать.
    sqlx::query("update machine_login_attempts set state='pending' where machine_id=$1")
        .bind(run.seed.machine_id)
        .execute(&pool)
        .await?;
    let job = resume_job(&pool, &run).await;
    let mut tx = pool.begin().await.unwrap();
    let outcome =
        continuations::run_login_job_in_tx(&mut tx, &job, None, Utc::now(), Uuid::now_v7())
            .await
            .unwrap();
    tx.commit().await.unwrap();
    assert!(
        matches!(
            outcome,
            canterlot_hub::crunch::JobOutcome::Cancelled("resume_off")
        ),
        "{outcome:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_login_resume_job_ignores_the_general_continuation_setting() -> TestResult {
    let (pool, mut run) = login_fixture().await;
    failed_run(&mut run, &pool).await;
    let now = Utc::now();
    let mut tx = pool.begin().await.unwrap();
    opencode_login::schedule_resume_in_tx(&mut tx, run.seed.machine_id, now).await?;
    tx.commit().await.unwrap();
    allow_resume(&pool, run.seed.machine_id, true).await;
    // Общая настройка автоповтора выключена, но явный переключатель входа — про другое.
    sqlx::query(
        "insert into continuation_settings(owner_id,enabled) values($1,false)
         on conflict(owner_id) do update set enabled=false",
    )
    .bind(run.seed.owner_id)
    .execute(&pool)
    .await?;
    let job = resume_job(&pool, &run).await;
    let mut tx = pool.begin().await.unwrap();
    let outcome =
        continuations::run_login_job_in_tx(&mut tx, &job, None, Utc::now(), Uuid::now_v7())
            .await
            .unwrap();
    tx.commit().await.unwrap();
    assert!(
        matches!(outcome, canterlot_hub::crunch::JobOutcome::Done(_)),
        "{outcome:?}"
    );
    Ok(())
}
