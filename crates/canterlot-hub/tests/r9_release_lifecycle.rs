//! Жизненный цикл выпусков: черновик, согласованная редакция, работа, готовность,
//! публикация, закрытие и отмена. Решения владельца идут только через карточку запроса.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use canterlot_hub::{
    activity::Thresholds,
    config::ActivityConfig,
    crunch::JobOutcome,
    events::{self, Scope},
    executions, http,
    releases::{self, Binding, PublicationIdentity},
    scheduler::{ClaimedJob, JobKind},
    session_tools::{self, Caller, ToolContext, ToolError, ToolErrorCode},
    testkit::{self, TestClient},
};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

struct Fx {
    pool: PgPool,
    context: ToolContext,
    client: TestClient,
    owner: Uuid,
    machine: Uuid,
    conversation: Uuid,
    _dir: tempfile::TempDir,
}

impl Fx {
    async fn new(pool: PgPool) -> Self {
        let (deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let owner = deps.installation.owner_id;
        let registry = deps.registry.clone();
        let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
        let machine = Uuid::now_v7();
        sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic')")
            .bind(machine)
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        let conversation = new_conversation(&pool, owner, machine).await;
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
            routing_queue_horizon: Duration::from_secs(6 * 60 * 60),
            spawn_queue: Default::default(),
            guards: Default::default(),
            dispatcher: None,
            cloud: None,
            registry,
            shutdown: Default::default(),
        };
        Self {
            pool,
            context,
            client,
            owner,
            machine,
            conversation,
            _dir: dir,
        }
    }

    fn caller(&self, conversation: Uuid) -> Caller {
        Caller {
            owner_id: self.owner,
            conversation_id: conversation,
            execution_id: Uuid::now_v7(),
            machine_id: self.machine,
            call_id: Uuid::now_v7(),
        }
    }

    async fn call_as(
        &self,
        conversation: Uuid,
        tool: &str,
        args: Value,
    ) -> Result<Value, ToolError> {
        session_tools::call(&self.context, &self.caller(conversation), tool, args).await
    }

    async fn call(&self, tool: &str, args: Value) -> Result<Value, ToolError> {
        self.call_as(self.conversation, tool, args).await
    }

    async fn ok_as(&self, conversation: Uuid, tool: &str, args: Value) -> Value {
        self.call_as(conversation, tool, args)
            .await
            .unwrap_or_else(|error| panic!("{tool}: {error:?}"))
    }

    async fn ok(&self, tool: &str, args: Value) -> Value {
        self.ok_as(self.conversation, tool, args).await
    }

    async fn sibling(&self) -> Uuid {
        new_conversation(&self.pool, self.owner, self.machine).await
    }

    async fn bind(&self, conversation: Uuid, project: Uuid, repository: Uuid) {
        releases::bind(
            &self.pool,
            self.owner,
            &Binding {
                conversation,
                project,
                repository,
                domain: "work".into(),
                machine: self.machine,
                workdir: "/tmp/w".into(),
            },
        )
        .await
        .unwrap();
    }

    async fn add_task(&self, conversation: Uuid, title: &str) -> Value {
        self.ok_as(conversation, "plan.add", json!({"tasks":[{"title":title}]}))
            .await["tasks"][0]
            .clone()
    }

    async fn run_job(&self, conversation: Uuid, request_id: Uuid) {
        let job = ClaimedJob {
            id: Uuid::now_v7(),
            kind: JobKind::SessionTask,
            owner_id: self.owner,
            conversation_id: Some(conversation),
            run_at: Utc::now(),
            payload: json!({"action": "release_change", "request_id": request_id}),
            attempts: 0,
        };
        let mut conn = self.pool.acquire().await.unwrap();
        let thresholds = Thresholds::from(&ActivityConfig::default());
        let outcome = session_tools::jobs::run_in_tx(
            &mut conn,
            &job,
            Utc::now(),
            Uuid::now_v7(),
            None,
            &Default::default(),
            &thresholds,
            None,
            None,
            &Default::default(),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert!(
            matches!(outcome, JobOutcome::Done(_)),
            "release job outcome: {outcome:?}"
        );
    }

    async fn decide(
        &self,
        conversation: Uuid,
        request_id: Uuid,
        key: &str,
        allow: bool,
    ) -> testkit::TestResponse {
        self.client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{conversation}/requests/{request_id}/decision"),
                Some(key),
                Some(json!({"kind":"permission","behavior": if allow {"allow"} else {"deny"}, "message": null})),
            )
            .await
    }

    async fn snapshot(&self, conversation: Uuid) -> Value {
        let response = self
            .client
            .send(
                Method::GET,
                &format!("/api/v1/conversations/{conversation}/snapshot"),
                None,
                None,
            )
            .await;
        assert_eq!(response.status, StatusCode::OK, "{:?}", response.body);
        response.json()
    }

    async fn history(&self, conversation: Uuid, release: &Value, limit: Option<i64>) -> Vec<Value> {
        let mut args = json!({"release_id": release["id"]});
        if let Some(limit) = limit {
            args["history_limit"] = json!(limit);
        }
        self.ok_as(conversation, "release.get", args).await["history"]
            .as_array()
            .unwrap()
            .clone()
    }

    async fn freeze(&self, conversation: Uuid, release: &Value) -> Value {
        let revision = release["revision"].as_i64().unwrap();
        let pending = self
            .ok_as(
                conversation,
                "release.stage",
                json!({
                    "idempotency_key": format!("freeze-{}-{revision}", release["id"]),
                    "release_id": release["id"],
                    "base_revision": revision,
                    "stage": "agreed",
                    "reason": "Состав согласован"
                }),
            )
            .await;
        let request = uuid(&pending["request_id"]);
        let response = self
            .decide(
                conversation,
                request,
                &format!("owner-decision-{request}"),
                true,
            )
            .await;
        assert_eq!(response.status, StatusCode::OK, "{:?}", response.body);
        self.run_job(conversation, request).await;
        self.ok_as(
            conversation,
            "release.get",
            json!({"release_id":release["id"]}),
        )
        .await
    }

    async fn goto_ready(&self, conversation: Uuid, release: &Value) -> Value {
        let mut current = self.freeze(conversation, release).await;
        assert_eq!(current["state"], "agreed");
        let revision = current["revision"].as_i64().unwrap();
        current = self
            .ok_as(
                conversation,
                "release.stage",
                json!({
                    "idempotency_key": format!("start-work-{}", release["id"]),
                    "release_id": current["id"],
                    "base_revision": revision,
                    "stage": "in_progress"
                }),
            )
            .await;
        assert_eq!(current["state"], "in_progress");
        let readiness = self
            .ok_as(
                conversation,
                "release.readiness",
                json!({"release_id": current["id"]}),
            )
            .await;
        if !readiness["ready"].as_bool().unwrap() {
            for member in current["tasks"].as_array().unwrap() {
                if member["task_id"].is_null() {
                    let position = current["tasks"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .position(|row| row == member)
                        .unwrap();
                    self.ok_as(
                        conversation,
                        "release.evidence",
                        json!({
                            "idempotency_key": format!("readiness-{}-{revision}-{position}", release["id"]),
                            "release_id": current["id"],
                            "base_revision": revision,
                            "kind": "readiness",
                            "member_position": position,
                            "note": "Проверено вручную"
                        }),
                    )
                    .await;
                }
            }
        }
        current = self
            .ok_as(
                conversation,
                "release.stage",
                json!({
                    "idempotency_key": format!("mark-ready-{}", release["id"]),
                    "release_id": current["id"],
                    "base_revision": revision,
                    "stage": "ready"
                }),
            )
            .await;
        assert_eq!(current["state"], "ready");
        current
    }

    async fn publish_manual(&self, conversation: Uuid, release: &Value, build: &str) -> Value {
        let revision = release["revision"].as_i64().unwrap();
        self.ok_as(
            conversation,
            "release.evidence",
            json!({
                "idempotency_key": format!("publication-{}-{revision}-{build}", release["id"]),
                "release_id": release["id"],
                "base_revision": revision,
                "kind": "publication",
                "build_id": build,
                "note": "Ручная отметка публикации"
            }),
        )
        .await;
        self.ok_as(
            conversation,
            "release.stage",
            json!({
                "idempotency_key": format!("publish-{}-{revision}-{build}", release["id"]),
                "release_id": release["id"],
                "base_revision": revision,
                "stage": "published",
                "build_id": build
            }),
        )
        .await
    }
}

async fn new_conversation(pool: &PgPool, owner: Uuid, machine: Uuid) -> Uuid {
    let conversation = testkit::seed_conversation(pool, owner, machine).await;
    sqlx::query(
        "update conversations set permission_mode='ask', memory_domain='work', workdir='/tmp/w'
         where id=$1",
    )
    .bind(conversation)
    .execute(pool)
    .await
    .unwrap();
    executions::start(pool, owner, conversation, Uuid::now_v7())
        .await
        .unwrap();
    conversation
}

fn uuid(value: &Value) -> Uuid {
    serde_json::from_value(value.clone())
        .unwrap_or_else(|error| panic!("invalid uuid in {value}: {error}"))
}

fn manual(key: &str, version: &str) -> Value {
    json!({
        "idempotency_key": key,
        "version": version,
        "goal": "Выпустить импорт без потерь",
        "tasks": [{
            "title": "Импорт",
            "acceptance": "Есть пример выгрузки"
        }]
    })
}

fn linked(project: Uuid, task: &Value, key: &str, title: &str) -> Value {
    json!({
        "idempotency_key": key,
        "project_id": project,
        "version": key,
        "goal": "Выпустить связанный набор",
        "tasks": [{
            "title": title,
            "acceptance": "Критерий связанной задачи",
            "task_id": task["id"],
            "revision": task["revision"]
        }]
    })
}

fn pending_request(value: &Value) -> Uuid {
    assert_eq!(value["status"], "pending_approval", "{value}");
    uuid(&value["request_id"])
}

async fn fill_release_history(pool: &PgPool, owner: Uuid, release_id: Uuid, from: i64, to: i64) {
    for seq in from..=to {
        sqlx::query(
            "insert into release_history
             (release_id,seq,owner_id,memory_domain,project_id,kind,revision,state,actor_kind,payload)
             values($1,$2,$3,'work',null,'stage_changed',1,'draft','agent',$4)",
        )
        .bind(release_id)
        .bind(seq)
        .bind(owner)
        .bind(json!({"n": seq}))
        .execute(pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn manual_release_lifecycle_owner_decisions_replay_and_reload() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let setup_commands: Vec<(Uuid, String)> =
        sqlx::query_as("select id,kind from commands where conversation_id=$1 order by id")
            .bind(fx.conversation)
            .fetch_all(&fx.pool)
            .await
            .unwrap();
    assert_eq!(setup_commands.len(), 1);
    assert_eq!(setup_commands[0].1, "start_execution");
    let created = fx.ok("release.create", manual("create-1", "1.0")).await;
    assert_eq!(created["state"], "draft");
    assert_eq!(created["revision"], 1);
    assert_eq!(created["agreed_revision"], Value::Null);
    assert_eq!(created["tasks"][0]["acceptance"], "Есть пример выгрузки");
    let created_history = created["history"].as_array().unwrap();
    assert_eq!(created_history.len(), 1);
    assert_eq!(created_history[0]["kind"], "created");
    assert_eq!(created_history[0]["actor"], "agent");

    let edited = fx
        .ok(
            "release.update",
            json!({
                "idempotency_key": "edit-1",
                "release_id": created["id"],
                "base_revision": 1,
                "version": "1.1",
                "goal": "Выпустить импорт с проверкой повтора",
                "tasks": [{
                    "title": "Импорт и повтор",
                    "acceptance": "Проверен повторный импорт"
                }],
                "reason": "Уточнили критерий"
            }),
        )
        .await;
    assert_eq!(edited["state"], "draft");
    assert_eq!(edited["revision"], 2);
    assert_eq!(edited["version"], "1.1");
    assert_eq!(edited["tasks"][0]["title"], "Импорт и повтор");
    assert_eq!(
        fx.ok("release.get", json!({"release_id":created["id"]}))
            .await,
        edited
    );
    assert_eq!(
        fx.ok(
            "release.update",
            json!({
                "idempotency_key": "edit-1",
                "release_id": created["id"],
                "base_revision": 1,
                "version": "1.1",
                "goal": "Выпустить импорт с проверкой повтора",
                "tasks": [{
                    "title": "Импорт и повтор",
                    "acceptance": "Проверен повторный импорт"
                }],
                "reason": "Уточнили критерий"
            }),
        )
        .await,
        edited
    );
    assert_eq!(
        fx.ok("release.create", manual("create-1", "1.0")).await,
        created,
        "creation replay returns the original outcome even after edits"
    );
    assert_eq!(
        fx.call(
            "release.update",
            json!({
                "idempotency_key": "edit-1",
                "release_id": created["id"],
                "base_revision": 1,
                "version": "1.1",
                "goal": "Другое намерение"
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseConflict
    );
    assert_eq!(
        fx.call(
            "release.update",
            json!({
                "idempotency_key": "edit-stale",
                "release_id": created["id"],
                "base_revision": 1,
                "version": "1.2"
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseConflict
    );

    let frozen = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "freeze-2",
                "release_id": created["id"],
                "base_revision": 2,
                "stage": "agreed",
                "reason": "Согласовать редакцию"
            }),
        )
        .await;
    let request = pending_request(&frozen);
    let frozen_replay = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "freeze-2",
                "release_id": created["id"],
                "base_revision": 2,
                "stage": "agreed",
                "reason": "Согласовать редакцию"
            }),
        )
        .await;
    assert_eq!(frozen_replay, frozen);
    let waiting = fx
        .ok("release.get", json!({"release_id":created["id"]}))
        .await;
    for field in [
        "id",
        "project_id",
        "version",
        "goal",
        "state",
        "revision",
        "agreed_revision",
        "tasks",
        "publication",
    ] {
        assert_eq!(
            waiting[field], edited[field],
            "a waiting owner decision does not change {field}"
        );
    }
    assert_eq!(
        waiting["history"].as_array().unwrap().last().unwrap()["kind"],
        "change_proposed"
    );

    let snapshot = fx.snapshot(fx.conversation).await;
    let card = snapshot["data"]["open_requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == json!(request))
        .unwrap_or_else(|| panic!("release card missing in snapshot: {snapshot}"));
    assert_eq!(card["kind"], "release_change");
    assert_eq!(card["request_payload"]["release_id"], created["id"]);
    assert_eq!(card["request_payload"]["operation"], "freeze");
    assert_eq!(card["request_payload"]["base_revision"], 2);
    assert_eq!(card["request_payload"]["after"]["version"], "1.1");
    assert_eq!(
        card["request_payload"]["after"]["goal"],
        "Выпустить импорт с проверкой повтора"
    );
    assert_eq!(
        card["request_payload"]["after"]["tasks"][0]["acceptance"],
        "Проверен повторный импорт"
    );
    assert!(card["request_payload"]["content_hash"].is_string());

    let first = fx
        .decide(fx.conversation, request, "decision-allow", true)
        .await;
    assert_eq!(first.status, StatusCode::OK, "{:?}", first.body);
    let first_body = first.json::<Value>();
    assert_eq!(first_body["state"], "decision_saved");
    let replay = fx
        .decide(fx.conversation, request, "decision-allow", true)
        .await;
    assert_eq!(replay.status, StatusCode::OK, "{:?}", replay.body);
    assert_eq!(replay.json::<Value>(), first_body);
    let conflict = fx
        .client
        .send(
            Method::POST,
            &format!(
                "/api/v1/conversations/{}/requests/{request}/decision",
                fx.conversation
            ),
            Some("decision-allow"),
            Some(json!({"kind":"permission","behavior":"deny","message":null})),
        )
        .await;
    assert_eq!(conflict.status, StatusCode::CONFLICT);
    assert_eq!(
        conflict.json::<Value>()["error"]["code"],
        "idempotency_conflict"
    );
    let late = fx
        .decide(fx.conversation, request, "decision-other", false)
        .await;
    assert_eq!(late.status, StatusCode::CONFLICT);
    assert_eq!(late.json::<Value>()["error"]["code"], "decision_conflict");

    fx.run_job(fx.conversation, request).await;
    let agreed = fx
        .ok("release.get", json!({"release_id":created["id"]}))
        .await;
    assert_eq!(agreed["state"], "agreed");
    assert_eq!(agreed["revision"], 2);
    assert_eq!(agreed["agreed_revision"], 2);
    let history = fx.history(fx.conversation, &created, Some(1)).await;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0]["kind"], "frozen");
    assert_eq!(history[0]["actor"], "owner");
    assert_eq!(history[0]["request_id"], json!(request));
    let after = fx.snapshot(fx.conversation).await;
    assert!(
        after["data"]["open_requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"] != json!(request)),
        "reload does not show the decided card as open: {after}"
    );

    let started = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "start-2",
                "release_id": created["id"],
                "base_revision": 2,
                "stage": "in_progress"
            }),
        )
        .await;
    assert_eq!(started["state"], "in_progress");
    let readiness = fx
        .ok("release.readiness", json!({"release_id":created["id"]}))
        .await;
    assert_eq!(readiness["ready"], false);
    assert_eq!(readiness["deploy_allowed"], false);
    assert_eq!(readiness["reasons"][0]["code"], "manual_evidence_missing");
    assert_eq!(readiness["counts"]["missing"], 1);
    let evidence = fx
        .ok(
            "release.evidence",
            json!({
                "idempotency_key": "manual-evidence",
                "release_id": created["id"],
                "base_revision": 2,
                "kind": "readiness",
                "member_position": 0,
                "note": "Стенд проверен"
            }),
        )
        .await;
    assert_eq!(evidence["evidence"]["source"], "manual");
    assert_eq!(evidence["evidence"]["verified"], false);
    assert_eq!(evidence["evidence"]["project_id"], Value::Null);
    let readiness = fx
        .ok("release.readiness", json!({"release_id":created["id"]}))
        .await;
    assert_eq!(readiness["ready"], true);
    assert_eq!(readiness["deploy_allowed"], false);
    assert_eq!(readiness["members"][0]["source"], "manual");
    assert_eq!(readiness["members"][0]["code"], "manual_evidence");
    let ready = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "ready-2",
                "release_id": created["id"],
                "base_revision": 2,
                "stage": "ready"
            }),
        )
        .await;
    assert_eq!(ready["state"], "ready");
    assert_eq!(
        fx.call(
            "release.evidence",
            json!({
                "idempotency_key": "fake-trusted",
                "release_id": created["id"],
                "base_revision": 2,
                "kind": "publication",
                "build_id": "build-1",
                "verified": true
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::InvalidArguments
    );
    let publication_evidence = fx
        .ok(
            "release.evidence",
            json!({
                "idempotency_key": "pub-evidence-2",
                "release_id": created["id"],
                "base_revision": 2,
                "kind": "publication",
                "build_id": "build-1",
                "note": "Отмечено вручную"
            }),
        )
        .await;
    assert_eq!(publication_evidence["evidence"]["source"], "manual");
    assert_eq!(publication_evidence["evidence"]["verified"], false);
    assert_eq!(publication_evidence["evidence"]["build_id"], "build-1");
    assert_eq!(
        fx.call(
            "release.stage",
            json!({
                "idempotency_key": "publish-missing-build",
                "release_id": created["id"],
                "base_revision": 2,
                "stage": "published"
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::InvalidArguments
    );
    assert_eq!(
        fx.call(
            "release.stage",
            json!({
                "idempotency_key": "publish-other-build",
                "release_id": created["id"],
                "base_revision": 2,
                "stage": "published",
                "build_id": "build-other"
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseConflict
    );
    let published = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "publish-2",
                "release_id": created["id"],
                "base_revision": 2,
                "stage": "published",
                "build_id": "build-1"
            }),
        )
        .await;
    assert_eq!(published["state"], "published");
    assert_eq!(published["publication"]["source"], "manual");
    assert_eq!(published["publication"]["verified"], false);
    assert_eq!(published["publication"]["build_id"], "build-1");
    assert_eq!(published["publication"]["revision"], 2);
    let publish_commands: Vec<(Uuid, String)> =
        sqlx::query_as("select id,kind from commands where conversation_id=$1 order by id")
            .bind(fx.conversation)
            .fetch_all(&fx.pool)
            .await
            .unwrap();
    assert_eq!(
        publish_commands, setup_commands,
        "recording a publication does not run a deploy"
    );
    let boards: i64 = sqlx::query_scalar("select count(*) from plan_boards")
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(boards, 0);

    let closed = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "close-2",
                "release_id": created["id"],
                "base_revision": 2,
                "stage": "closed"
            }),
        )
        .await;
    assert_eq!(closed["state"], "closed");
    assert_eq!(
        fx.call(
            "release.stage",
            json!({
                "idempotency_key": "reopen-2",
                "release_id": created["id"],
                "base_revision": 2,
                "stage": "in_progress"
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseConflict
    );
    assert_eq!(
        fx.call(
            "release.update",
            json!({
                "idempotency_key": "edit-closed",
                "release_id": created["id"],
                "base_revision": 2,
                "goal": "Поздно"
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseConflict
    );
    for limit in [0, 100] {
        assert_eq!(
            fx.call(
                "release.get",
                json!({"release_id": created["id"], "history_limit": limit}),
            )
            .await
            .unwrap_err()
            .code,
            ToolErrorCode::InvalidArguments
        );
    }
    let last = fx.history(fx.conversation, &created, Some(1)).await;
    assert_eq!(last[0]["kind"], "closed");
    assert_eq!(last[0]["state"], "closed");
    let final_commands: Vec<(Uuid, String)> =
        sqlx::query_as("select id,kind from commands where conversation_id=$1 order by id")
            .bind(fx.conversation)
            .fetch_all(&fx.pool)
            .await
            .unwrap();
    assert_eq!(final_commands, setup_commands);
}

#[tokio::test]
async fn linked_readiness_recalculates_and_history_survives_adoption_and_deletion() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let project = Uuid::now_v7();
    let repository = Uuid::now_v7();
    let other = fx.sibling().await;
    let survivor = fx.sibling().await;
    let stranger = fx.sibling().await;
    fx.bind(fx.conversation, project, repository).await;
    fx.bind(other, project, repository).await;
    fx.bind(survivor, project, repository).await;
    fx.bind(stranger, Uuid::now_v7(), Uuid::now_v7()).await;

    let original_task = fx.add_task(fx.conversation, "Связанная работа").await;
    let original_id = uuid(&original_task["id"]);
    let original_revision = original_task["revision"].as_i64().unwrap();
    fx.ok_as(
        fx.conversation,
        "plan.update",
        json!({"number": 1, "note": "board-only-secret-note"}),
    )
    .await;
    let task = fx
        .ok_as(fx.conversation, "plan.list", json!({"number":1}))
        .await["tasks"][0]
        .clone();
    assert_eq!(uuid(&task["id"]), original_id);
    assert!(task["revision"].as_i64().unwrap() > original_revision);
    let created = fx
        .ok(
            "release.create",
            linked(project, &task, "linked-1", "Обещание выпуска"),
        )
        .await;
    assert_eq!(created["project_id"], json!(project));
    assert_eq!(created["tasks"][0]["task_id"], task["id"]);
    assert_eq!(
        fx.call_as(
            stranger,
            "release.get",
            json!({"release_id": created["id"]})
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseNotFound
    );
    assert_eq!(
        fx.call_as(
            stranger,
            "release.readiness",
            json!({"release_id": created["id"]})
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseNotFound
    );
    assert_eq!(
        fx.call_as(
            stranger,
            "release.stage",
            json!({
                "idempotency_key": "stranger-stage",
                "release_id": created["id"],
                "base_revision": 1,
                "stage": "cancelled"
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseNotFound
    );
    assert_eq!(
        fx.call(
            "release.create",
            linked(project, &task, "second-controller", "Второй выпуск"),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseConflict,
        "at most one active controlling release per task"
    );

    let agreed = fx.freeze(fx.conversation, &created).await;
    assert_eq!(agreed["state"], "agreed");
    let started = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "start-linked",
                "release_id": created["id"],
                "base_revision": 1,
                "stage": "in_progress"
            }),
        )
        .await;
    assert_eq!(started["state"], "in_progress");

    let readiness = fx
        .ok("release.readiness", json!({"release_id": created["id"]}))
        .await;
    assert_eq!(readiness["ready"], false);
    let reason = &readiness["reasons"][0];
    assert_eq!(reason["code"], "task_waiting");
    fx.ok_as(
        fx.conversation,
        "plan.update",
        json!({"number": 1, "state": "blocked", "blocker": "Ждёт решения"}),
    )
    .await;
    let blocked = fx
        .ok("release.readiness", json!({"release_id": created["id"]}))
        .await;
    assert_eq!(blocked["reasons"][0]["code"], "task_blocked");
    assert_eq!(blocked["counts"]["blocked"], 1);
    assert_eq!(blocked["members"][0]["status"], "blocked");
    fx.ok_as(
        fx.conversation,
        "plan.update",
        json!({"number": 1, "state": "done", "blocker": null}),
    )
    .await;
    let done = fx
        .ok("release.readiness", json!({"release_id": created["id"]}))
        .await;
    assert_eq!(done["ready"], true);
    assert_eq!(done["members"][0]["code"], "task_done");
    assert_eq!(done["members"][0]["source"], "plan_task");
    let ready = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "ready-linked",
                "release_id": created["id"],
                "base_revision": 1,
                "stage": "ready"
            }),
        )
        .await;
    assert_eq!(ready["state"], "ready");
    let published = fx
        .publish_manual(fx.conversation, &ready, "build-linked-1")
        .await;
    assert_eq!(published["state"], "published");
    assert_eq!(published["publication"]["verified"], false);
    let before_task_edit = fx
        .ok("release.get", json!({"release_id":created["id"]}))
        .await;
    let history_before = fx.history(fx.conversation, &created, None).await;
    fx.ok_as(
        fx.conversation,
        "plan.update",
        json!({"number": 1, "state": "in_progress", "note": "edited-after-publication"}),
    )
    .await;
    assert_eq!(
        fx.ok("release.get", json!({"release_id":created["id"]}))
            .await,
        before_task_edit,
        "task edits do not rewrite the promise or publication evidence"
    );
    assert_eq!(
        fx.history(fx.conversation, &created, None).await,
        history_before
    );
    let regressed = fx
        .ok("release.readiness", json!({"release_id": created["id"]}))
        .await;
    assert_eq!(regressed["ready"], false);
    assert_eq!(regressed["members"][0]["code"], "task_in_progress");

    sqlx::query("update executions set state='stopped' where conversation_id=$1")
        .bind(fx.conversation)
        .execute(&fx.pool)
        .await
        .unwrap();
    let adopted = fx
        .ok_as(
            other,
            "plan.adopt",
            json!({"from_session_id": fx.conversation}),
        )
        .await;
    assert_eq!(adopted["moved"], json!([{"from": 1, "to": 1}]));
    let moved = fx.ok_as(other, "plan.list", json!({"number":1})).await["tasks"][0].clone();
    assert_eq!(moved["id"], task["id"]);
    assert_eq!(
        fx.ok_as(other, "release.get", json!({"release_id":created["id"]}))
            .await,
        published
    );
    let after_adopt = fx
        .ok_as(
            other,
            "release.readiness",
            json!({"release_id":created["id"]}),
        )
        .await;
    assert_eq!(after_adopt["reasons"][0]["code"], "task_in_progress");
    fx.ok_as(other, "plan.update", json!({"number": 1, "state": "done"}))
        .await;
    let after_adopt = fx
        .ok_as(
            other,
            "release.readiness",
            json!({"release_id":created["id"]}),
        )
        .await;
    assert_eq!(after_adopt["ready"], true);

    // Закрытый выпуск больше не управляет задачей: второй выпуск может её занять.
    let closed = fx
        .ok_as(
            other,
            "release.stage",
            json!({
                "idempotency_key": "close-linked",
                "release_id": created["id"],
                "base_revision": 1,
                "stage": "closed"
            }),
        )
        .await;
    assert_eq!(closed["state"], "closed");
    fx.ok_as(
        other,
        "plan.update",
        json!({"number": 1, "state": "in_progress"}),
    )
    .await;
    let moved = fx.ok_as(other, "plan.list", json!({"number":1})).await["tasks"][0].clone();
    let replacement = fx
        .ok_as(
            other,
            "release.create",
            linked(project, &moved, "replacement", "Новый выпуск"),
        )
        .await;
    assert_eq!(replacement["tasks"][0]["task_id"], task["id"]);
    let old_history = format!("{:?}", fx.history(other, &created, None).await);
    assert!(old_history.contains(&task["id"].to_string()));
    assert!(!old_history.contains("board-only-secret-note"));
    assert!(!old_history.contains("edited-after-publication"));
    assert!(!old_history.contains("Связанная работа"));

    // Удаление разговора с доской сохраняет историю и делает задачу отсутствующей.
    let deletion = testkit::scratch_dir().unwrap();
    let (_, blobs) = testkit::test_blob_store(deletion.path());
    sqlx::query("update executions set state='stopped' where conversation_id=$1")
        .bind(other)
        .execute(&fx.pool)
        .await
        .unwrap();
    canterlot_hub::deletion::delete(
        &fx.pool,
        blobs.as_ref(),
        fx.owner,
        other,
        &format!("delete-{other}"),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let missing = fx
        .ok_as(
            survivor,
            "release.readiness",
            json!({"release_id": replacement["id"]}),
        )
        .await;
    assert_eq!(missing["ready"], false);
    assert_eq!(missing["reasons"][0]["code"], "task_missing");
    assert_eq!(missing["members"][0]["status"], "missing");
    assert_eq!(
        fx.ok_as(
            survivor,
            "release.get",
            json!({"release_id": created["id"]})
        )
        .await
        .get("id"),
        created.get("id")
    );
    let after_delete = format!("{:?}", fx.history(survivor, &created, None).await);
    assert!(after_delete.contains(&task["id"].to_string()));
    assert!(!after_delete.contains("board-only-secret-note"));
}

#[tokio::test]
async fn scope_edit_is_draft_only_and_terminal_tasks_are_released() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let project = Uuid::now_v7();
    let repository = Uuid::now_v7();
    fx.bind(fx.conversation, project, repository).await;
    let task = fx.add_task(fx.conversation, "Задача").await;
    let release = fx
        .ok(
            "release.create",
            linked(project, &task, "scope", "Обещание"),
        )
        .await;

    // Снять связь с задачей в черновике и вернуть её только по актуальной ревизии.
    fx.ok_as(
        fx.conversation,
        "plan.update",
        json!({"number": 1, "title": "Задача обновлена"}),
    )
    .await;
    let task = fx
        .ok_as(fx.conversation, "plan.list", json!({"number":1}))
        .await["tasks"][0]
        .clone();
    let current = fx
        .ok("release.get", json!({"release_id": release["id"]}))
        .await;
    let updated = fx
        .ok(
            "release.update",
            json!({
                "idempotency_key": "scope-manual",
                "release_id": release["id"],
                "base_revision": current["revision"],
                "tasks": [{"title": "Ручной шаг", "acceptance": "Проверен вручную"}]
            }),
        )
        .await;
    assert_eq!(updated["revision"], 2);
    assert_eq!(updated["tasks"][0]["task_id"], Value::Null);
    let second = fx
        .ok(
            "release.create",
            linked(project, &task, "scope-other", "Другой"),
        )
        .await;
    assert_eq!(second["tasks"][0]["task_id"], task["id"]);
    assert_eq!(
        fx.call(
            "release.update",
            json!({
                "idempotency_key": "scope-link-other",
                "release_id": release["id"],
                "base_revision": 2,
                "tasks": [{
                    "title": "Вернуть",
                    "acceptance": "Критерий",
                    "task_id": task["id"],
                    "revision": task["revision"]
                }]
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseConflict
    );
    fx.ok(
        "release.stage",
        json!({
            "idempotency_key": "cancel-second",
            "release_id": second["id"],
            "base_revision": 1,
            "stage": "cancelled"
        }),
    )
    .await;
    let relinked = fx
        .ok(
            "release.update",
            json!({
                "idempotency_key": "scope-link",
                "release_id": release["id"],
                "base_revision": 2,
                "tasks": [{
                    "title": "Вернуть",
                    "acceptance": "Критерий",
                    "task_id": task["id"],
                    "revision": task["revision"]
                }]
            }),
        )
        .await;
    assert_eq!(relinked["tasks"][0]["task_id"], task["id"]);
    assert_eq!(
        fx.call(
            "release.update",
            json!({
                "idempotency_key": "scope-stale-rev",
                "release_id": release["id"],
                "base_revision": 3,
                "tasks": [{
                    "title": "Вернуть",
                    "acceptance": "Критерий",
                    "task_id": task["id"],
                    "revision": task["revision"].as_i64().unwrap() - 1
                }]
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseConflict
    );
}

#[tokio::test]
async fn late_owner_decision_does_not_change_a_new_draft_revision() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let created = fx.ok("release.create", manual("late-create", "1.0")).await;
    let pending = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "late-freeze",
                "release_id": created["id"],
                "base_revision": 1,
                "stage": "agreed"
            }),
        )
        .await;
    let request = pending_request(&pending);
    let decided = fx
        .decide(fx.conversation, request, "late-allow", true)
        .await;
    assert_eq!(decided.status, StatusCode::OK, "{:?}", decided.body);

    // Новая редакция черновика появляется до применения сохранённого решения.
    let edited = fx
        .ok(
            "release.update",
            json!({
                "idempotency_key": "late-edit",
                "release_id": created["id"],
                "base_revision": 1,
                "goal": "Новая редакция"
            }),
        )
        .await;
    assert_eq!(edited["revision"], 2);
    assert_eq!(edited["state"], "draft");
    fx.run_job(fx.conversation, request).await;
    let current = fx
        .ok("release.get", json!({"release_id":created["id"]}))
        .await;
    assert_eq!(current["revision"], 2);
    assert_eq!(current["state"], "draft");
    assert_eq!(current["goal"], "Новая редакция");
    assert_eq!(current["agreed_revision"], Value::Null);
    let state: String = sqlx::query_scalar("select state from requests where id=$1")
        .bind(request)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(state, "setting_changed");
    let history = fx.history(fx.conversation, &created, Some(2)).await;
    assert_eq!(history[1]["kind"], "change_stale");
    assert_eq!(history[1]["payload"]["reason"], "release_changed");
}

#[tokio::test]
async fn owner_refusal_and_authority_loss_leave_promise_unchanged() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let project = Uuid::now_v7();
    let repository = Uuid::now_v7();
    let other = fx.sibling().await;
    fx.bind(fx.conversation, project, repository).await;
    let task = fx.add_task(fx.conversation, "Работа").await;
    let release = fx
        .ok(
            "release.create",
            linked(project, &task, "refuse", "Обещание"),
        )
        .await;
    let pending = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "freeze-refuse",
                "release_id": release["id"],
                "base_revision": 1,
                "stage": "agreed"
            }),
        )
        .await;
    let request = pending_request(&pending);
    let denied = fx.decide(fx.conversation, request, "deny-key", false).await;
    assert_eq!(denied.status, StatusCode::OK, "{:?}", denied.body);
    let denied_body = denied.json::<Value>();
    let replay = fx.decide(fx.conversation, request, "deny-key", false).await;
    assert_eq!(replay.status, StatusCode::OK);
    assert_eq!(replay.json::<Value>(), denied_body);
    fx.run_job(fx.conversation, request).await;
    let unchanged = fx
        .ok("release.get", json!({"release_id":release["id"]}))
        .await;
    assert_eq!(unchanged["state"], "draft");
    assert_eq!(unchanged["revision"], 1);
    let state: String = sqlx::query_scalar("select state from requests where id=$1")
        .bind(request)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(state, "declined");
    let history = fx.history(fx.conversation, &release, Some(1)).await;
    assert_eq!(history[0]["kind"], "change_refused");
    assert_eq!(history[0]["payload"]["request_id"], json!(request));
    let late = fx
        .decide(fx.conversation, request, "deny-new-key", true)
        .await;
    assert_eq!(late.status, StatusCode::CONFLICT);
    assert_eq!(late.json::<Value>()["error"]["code"], "decision_conflict");

    // Второй разговор проекта может продолжить выпуск, но отзыв допуска
    // первого разговора не даёт применить уже сохранённое им решение.
    fx.bind(other, project, repository).await;
    let pending = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "freeze-authority",
                "release_id": release["id"],
                "base_revision": 1,
                "stage": "agreed"
            }),
        )
        .await;
    let request = pending_request(&pending);
    let decided = fx
        .decide(fx.conversation, request, "authority-allow", true)
        .await;
    assert_eq!(decided.status, StatusCode::OK, "{:?}", decided.body);
    releases::revoke(&fx.pool, fx.owner, fx.conversation, project)
        .await
        .unwrap();
    fx.run_job(fx.conversation, request).await;
    let still = fx
        .ok_as(other, "release.get", json!({"release_id":release["id"]}))
        .await;
    assert_eq!(still["state"], "draft");
    assert_eq!(still["revision"], 1);
    let result: (String, Option<String>) = sqlx::query_as(
        "select state, (select payload->>'reason' from events where kind='request_closed'
          and payload->>'request_id'=$2 order by scope_seq desc limit 1)
         from requests where id=$1",
    )
    .bind(request)
    .bind(request.to_string())
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert_eq!(result.0, "decision_not_applied");
    assert_eq!(result.1.as_deref(), Some("release_authority_lost"));
    let history = fx.history(other, &release, Some(1)).await;
    assert_eq!(history[0]["kind"], "change_stale");
    assert_eq!(history[0]["payload"]["reason"], "release_authority_lost");
}

#[tokio::test]
async fn change_after_freeze_requires_exact_diff_and_new_evidence() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let created = fx
        .ok("release.create", manual("change-create", "1.0"))
        .await;
    let agreed = fx.freeze(fx.conversation, &created).await;
    assert_eq!(agreed["state"], "agreed");
    let started = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "change-start",
                "release_id": created["id"],
                "base_revision": 1,
                "stage": "in_progress"
            }),
        )
        .await;
    assert_eq!(started["state"], "in_progress");
    fx.ok(
        "release.evidence",
        json!({
            "idempotency_key": "rev1-readiness",
            "release_id": created["id"],
            "base_revision": 1,
            "kind": "readiness",
            "member_position": 0,
            "note": "Старое свидетельство"
        }),
    )
    .await;
    let ready = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "rev1-ready",
                "release_id": created["id"],
                "base_revision": 1,
                "stage": "ready"
            }),
        )
        .await;
    assert_eq!(ready["state"], "ready");
    fx.ok(
        "release.evidence",
        json!({
            "idempotency_key": "rev1-publication",
            "release_id": created["id"],
            "base_revision": 1,
            "kind": "publication",
            "build_id": "build-old"
        }),
    )
    .await;

    let proposed = fx
        .ok(
            "release.update",
            json!({
                "idempotency_key": "change-propose",
                "release_id": created["id"],
                "base_revision": 1,
                "version": "2.0",
                "goal": "Новая цель выпуска",
                "tasks": [{
                    "title": "Новый импорт",
                    "acceptance": "Проверено на стенде"
                }],
                "reason": "Поменялись критерии"
            }),
        )
        .await;
    let request = pending_request(&proposed);
    let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
        .bind(request)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(payload["operation"], "change");
    assert_eq!(payload["before"]["version"], "1.0");
    assert_eq!(payload["after"]["version"], "2.0");
    assert_eq!(payload["diff"]["version"]["before"], "1.0");
    assert_eq!(payload["diff"]["version"]["after"], "2.0");
    assert_eq!(
        payload["diff"]["goal"]["before"],
        "Выпустить импорт без потерь"
    );
    assert_eq!(payload["diff"]["goal"]["after"], "Новая цель выпуска");
    let changes = payload["diff"]["tasks"].as_array().unwrap();
    assert!(changes.iter().any(|change| {
        change["change"] == "removed" && change["before"]["title"] == "Импорт"
    }));
    assert!(changes.iter().any(|change| {
        change["change"] == "added" && change["after"]["title"] == "Новый импорт"
    }));
    assert_eq!(
        payload["after"]["tasks"][0]["acceptance"],
        "Проверено на стенде"
    );
    let snapshot = fx.snapshot(fx.conversation).await;
    let card = snapshot["data"]["open_requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == json!(request))
        .unwrap();
    assert_eq!(card["kind"], "release_change");
    assert_eq!(
        card["request_payload"]["before"]["goal"],
        "Выпустить импорт без потерь"
    );
    assert_eq!(
        card["request_payload"]["after"]["goal"],
        "Новая цель выпуска"
    );

    let response = fx
        .decide(fx.conversation, request, "change-allow", true)
        .await;
    assert_eq!(response.status, StatusCode::OK, "{:?}", response.body);
    fx.run_job(fx.conversation, request).await;
    let changed = fx
        .ok("release.get", json!({"release_id":created["id"]}))
        .await;
    assert_eq!(changed["state"], "agreed");
    assert_eq!(changed["revision"], 2);
    assert_eq!(changed["agreed_revision"], 2);
    assert_eq!(changed["version"], "2.0");
    assert_eq!(changed["goal"], "Новая цель выпуска");
    assert_eq!(changed["tasks"][0]["title"], "Новый импорт");
    assert_eq!(changed["publication"], Value::Null);
    let history = fx.history(fx.conversation, &created, Some(2)).await;
    assert_eq!(history[0]["kind"], "change_proposed");
    assert_eq!(history[1]["kind"], "change_approved");
    assert_eq!(history[1]["actor"], "owner");
    assert_eq!(history[1]["revision"], 2);
    assert_eq!(history[1]["payload"]["snapshot"]["version"], "2.0");

    // Старые свидетельства не переносятся на новую редакцию.
    let readiness = fx
        .ok("release.readiness", json!({"release_id":created["id"]}))
        .await;
    assert_eq!(readiness["ready"], false);
    assert_eq!(readiness["reasons"][0]["code"], "manual_evidence_missing");
    assert!(readiness["members"][0]["evidence"].is_null());
    fx.ok(
        "release.stage",
        json!({
            "idempotency_key": "change-start-2",
            "release_id": created["id"],
            "base_revision": 2,
            "stage": "in_progress"
        }),
    )
    .await;
    assert_eq!(
        fx.call(
            "release.stage",
            json!({
                "idempotency_key": "change-ready-2",
                "release_id": created["id"],
                "base_revision": 2,
                "stage": "ready"
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseConflict
    );
    fx.ok(
        "release.evidence",
        json!({
            "idempotency_key": "rev2-readiness",
            "release_id": created["id"],
            "base_revision": 2,
            "kind": "readiness",
            "member_position": 0,
            "note": "Новое свидетельство"
        }),
    )
    .await;
    let ready2 = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "change-ready-2-ok",
                "release_id": created["id"],
                "base_revision": 2,
                "stage": "ready"
            }),
        )
        .await;
    assert_eq!(ready2["state"], "ready");
    assert_eq!(
        fx.call(
            "release.stage",
            json!({
                "idempotency_key": "change-publish-old-evidence",
                "release_id": created["id"],
                "base_revision": 2,
                "stage": "published",
                "build_id": "build-old"
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseConflict
    );
}

#[tokio::test]
async fn trusted_publication_is_bound_and_manual_claim_cannot_verify() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let project = Uuid::now_v7();
    let repository = Uuid::now_v7();
    fx.bind(fx.conversation, project, repository).await;
    let task = fx.add_task(fx.conversation, "Работа").await;
    let release = fx
        .ok(
            "release.create",
            linked(project, &task, "trusted", "Обещание"),
        )
        .await;
    let agreed = fx.freeze(fx.conversation, &release).await;
    assert_eq!(agreed["state"], "agreed");
    let started = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "trusted-start",
                "release_id": release["id"],
                "base_revision": 1,
                "stage": "in_progress"
            }),
        )
        .await;
    assert_eq!(started["state"], "in_progress");
    fx.ok_as(
        fx.conversation,
        "plan.update",
        json!({"number": 1, "state": "done"}),
    )
    .await;
    let ready = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "trusted-ready",
                "release_id": release["id"],
                "base_revision": 1,
                "stage": "ready"
            }),
        )
        .await;
    assert_eq!(ready["state"], "ready");
    assert_eq!(ready["revision"], 1);

    let bad_identity = PublicationIdentity {
        project_id: Some(project),
        release_id: uuid(&release["id"]),
        revision: 2,
        build_id: "build-trusted".into(),
    };
    assert!(
        releases::ingest_trusted_publication(
            &fx.pool,
            fx.owner,
            "work",
            &bad_identity,
            Uuid::now_v7(),
        )
        .await
        .is_err(),
        "a publication fact for another revision must not bind"
    );
    let wrong_project = PublicationIdentity {
        project_id: Some(Uuid::now_v7()),
        ..bad_identity.clone()
    };
    assert!(
        releases::ingest_trusted_publication(
            &fx.pool,
            fx.owner,
            "work",
            &wrong_project,
            Uuid::now_v7(),
        )
        .await
        .is_err()
    );
    let still = fx
        .ok("release.get", json!({"release_id":release["id"]}))
        .await;
    assert_eq!(still["state"], "ready");
    assert_eq!(still["publication"], Value::Null);

    let identity = PublicationIdentity {
        project_id: Some(project),
        release_id: uuid(&release["id"]),
        revision: 1,
        build_id: "build-trusted".into(),
    };
    let first =
        releases::ingest_trusted_publication(&fx.pool, fx.owner, "work", &identity, Uuid::now_v7())
            .await
            .unwrap();
    assert_eq!(first["source"], "trusted");
    assert_eq!(first["verified"], true);
    assert_eq!(first["build_id"], "build-trusted");
    assert_eq!(first["project_id"], json!(project));
    assert_eq!(first["release_id"], release["id"]);
    assert_eq!(first["revision"], 1);
    let replay =
        releases::ingest_trusted_publication(&fx.pool, fx.owner, "work", &identity, Uuid::now_v7())
            .await
            .unwrap();
    assert_eq!(replay["id"], first["id"]);
    let published = fx
        .ok("release.get", json!({"release_id":release["id"]}))
        .await;
    assert_eq!(published["state"], "published");
    assert_eq!(published["publication"]["source"], "trusted");
    assert_eq!(published["publication"]["verified"], true);
    assert_eq!(published["publication"]["build_id"], "build-trusted");
    let history = fx.history(fx.conversation, &release, Some(1)).await;
    assert_eq!(history[0]["kind"], "published");
    assert_eq!(history[0]["actor"], "system");
    assert_eq!(history[0]["payload"]["verified"], true);

    let trusted_same = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "trusted-noop-same",
                "release_id": release["id"],
                "base_revision": 1,
                "stage": "published",
                "build_id": "build-trusted"
            }),
        )
        .await;
    assert_eq!(trusted_same, published);
    assert_eq!(trusted_same["publication"]["source"], "trusted");
    assert_eq!(
        fx.call(
            "release.stage",
            json!({
                "idempotency_key": "trusted-noop-other",
                "release_id": release["id"],
                "base_revision": 1,
                "stage": "published",
                "build_id": "build-other"
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseConflict
    );
    assert_eq!(
        fx.call(
            "release.stage",
            json!({
                "idempotency_key": "trusted-noop-missing",
                "release_id": release["id"],
                "base_revision": 1,
                "stage": "published"
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::InvalidArguments
    );
    let another = PublicationIdentity {
        build_id: "build-other".into(),
        ..identity
    };
    assert!(
        releases::ingest_trusted_publication(&fx.pool, fx.owner, "work", &another, Uuid::now_v7(),)
            .await
            .is_err()
    );
    assert_eq!(
        fx.ok("release.get", json!({"release_id":release["id"]}))
            .await,
        published
    );

    // Запоздалое подтверждение для старой редакции не переписывает новую.
    let second = fx
        .ok("release.create", manual("delayed-create", "2.0"))
        .await;
    let ready2 = fx.goto_ready(fx.conversation, &second).await;
    let changed = fx
        .ok(
            "release.update",
            json!({
                "idempotency_key": "delayed-propose",
                "release_id": second["id"],
                "base_revision": ready2["revision"],
                "goal": "Следующая редакция"
            }),
        )
        .await;
    let request = pending_request(&changed);
    let allow = fx
        .decide(fx.conversation, request, "delayed-allow", true)
        .await;
    assert_eq!(allow.status, StatusCode::OK, "{:?}", allow.body);
    fx.run_job(fx.conversation, request).await;
    let new_revision = fx
        .ok("release.get", json!({"release_id":second["id"]}))
        .await;
    assert_eq!(new_revision["revision"], 2);
    assert_eq!(new_revision["state"], "agreed");
    let delayed = PublicationIdentity {
        project_id: None,
        release_id: uuid(&second["id"]),
        revision: 1,
        build_id: "build-delayed".into(),
    };
    assert!(
        releases::ingest_trusted_publication(&fx.pool, fx.owner, "work", &delayed, Uuid::now_v7(),)
            .await
            .is_err()
    );
    let after = fx
        .ok("release.get", json!({"release_id":second["id"]}))
        .await;
    assert_eq!(after, new_revision);
    assert_eq!(after["publication"], Value::Null);
}

#[tokio::test]
async fn task_edit_and_first_publication_serialize_under_journal_lock() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let project = Uuid::now_v7();
    let repository = Uuid::now_v7();
    fx.bind(fx.conversation, project, repository).await;
    let task = fx.add_task(fx.conversation, "Работа").await;
    let release = fx
        .ok(
            "release.create",
            linked(project, &task, "serialize", "Обещание"),
        )
        .await;
    let agreed = fx.freeze(fx.conversation, &release).await;
    assert_eq!(agreed["state"], "agreed");
    let started = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "serialize-start",
                "release_id": release["id"],
                "base_revision": 1,
                "stage": "in_progress"
            }),
        )
        .await;
    assert_eq!(started["state"], "in_progress");
    fx.ok_as(
        fx.conversation,
        "plan.update",
        json!({"number": 1, "state": "done"}),
    )
    .await;
    let ready = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "serialize-ready",
                "release_id": release["id"],
                "base_revision": 1,
                "stage": "ready"
            }),
        )
        .await;
    assert_eq!(ready["state"], "ready");
    fx.ok(
        "release.evidence",
        json!({
            "idempotency_key": "serialize-pub",
            "release_id": release["id"],
            "base_revision": 1,
            "kind": "publication",
            "build_id": "build-serialize"
        }),
    )
    .await;

    let mut tx = canterlot_hub::db::begin(&fx.pool).await.unwrap();
    events::lock_scope(&mut tx, &Scope::Conversations { owner_id: fx.owner })
        .await
        .unwrap();
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "update plan_tasks set state='blocked', revision=revision+1, updated_at=clock_timestamp()
         where id=$1",
    )
    .bind(uuid(&task["id"]))
    .execute(&mut *tx)
    .await
    .unwrap();
    let publish_args = json!({
        "idempotency_key": "serialize-publish",
        "release_id": release["id"],
        "base_revision": 1,
        "stage": "published",
        "build_id": "build-serialize"
    });
    let conflict = async {
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let blocked: bool = sqlx::query_scalar(
                    "select exists(select 1 from pg_stat_activity
                     where datname=current_database() and $1=any(pg_blocking_pids(pid)))",
                )
                .bind(pid)
                .fetch_one(&fx.pool)
                .await
                .unwrap();
                if blocked {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("publication must wait for the task edit lock");
        tx.commit().await.unwrap();
    };
    let ((), result) = tokio::join!(conflict, fx.call("release.stage", publish_args));
    assert_eq!(result.unwrap_err().code, ToolErrorCode::ReleaseConflict);
    let still = fx
        .ok("release.get", json!({"release_id":release["id"]}))
        .await;
    assert_eq!(still["state"], "ready");
    assert_eq!(still["publication"], Value::Null);
    let history = fx.history(fx.conversation, &release, Some(1)).await;
    assert_ne!(history[0]["kind"], "published");
}

#[tokio::test]
async fn replay_requires_current_release_visibility() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let project = Uuid::now_v7();
    fx.bind(fx.conversation, project, Uuid::now_v7()).await;
    let mut create = manual("vis-create", "1.0");
    create["project_id"] = json!(project);
    let created = fx.ok("release.create", create).await;
    let base = created["revision"].as_i64().unwrap();
    let edit = json!({
        "idempotency_key": "vis-edit",
        "release_id": created["id"],
        "base_revision": base,
        "version": "1.1"
    });
    let edited = fx.ok("release.update", edit.clone()).await;
    assert_eq!(edited["revision"], 2);
    assert_eq!(
        fx.call(
            "release.update",
            json!({
                "idempotency_key": "vis-edit",
                "release_id": created["id"],
                "base_revision": 2,
                "version": "other"
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseConflict
    );
    let evidence = json!({
        "idempotency_key": "vis-evidence",
        "release_id": created["id"],
        "base_revision": 2,
        "kind": "readiness",
        "member_position": 0,
        "note": "Проверено"
    });
    let recorded = fx.ok("release.evidence", evidence.clone()).await;
    assert_eq!(recorded["evidence"]["source"], "manual");
    let freeze = json!({
        "idempotency_key": "vis-freeze",
        "release_id": created["id"],
        "base_revision": 2,
        "stage": "agreed"
    });
    let pending = fx.ok("release.stage", freeze.clone()).await;
    assert_eq!(pending["status"], "pending_approval");

    let mut create_replay = manual("vis-create", "1.0");
    create_replay["project_id"] = json!(project);
    releases::revoke(&fx.pool, fx.owner, fx.conversation, project)
        .await
        .unwrap();
    for (tool, args) in [
        ("release.create", create_replay),
        ("release.update", edit),
        ("release.evidence", evidence),
        ("release.stage", freeze),
    ] {
        assert_eq!(
            fx.call(tool, args).await.unwrap_err().code,
            ToolErrorCode::ReleaseNotFound,
            "{tool}: cached result must not be returned without current visibility"
        );
    }
}

#[tokio::test]
async fn history_finalization_boundary_keeps_decisions_and_membership() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let project = Uuid::now_v7();
    let repository = Uuid::now_v7();
    fx.bind(fx.conversation, project, repository).await;
    let task = fx.add_task(fx.conversation, "Работа").await;
    let release = fx
        .ok(
            "release.create",
            linked(project, &task, "boundary", "Обещание"),
        )
        .await;
    let release_id = uuid(&release["id"]);
    // 199 записей: предложение занимает 200-й слот, решение — ограниченный запас.
    fill_release_history(&fx.pool, fx.owner, release_id, 2, 199).await;
    let pending = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "boundary-freeze",
                "release_id": release["id"],
                "base_revision": 1,
                "stage": "agreed"
            }),
        )
        .await;
    let request = pending_request(&pending);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select max(seq) from release_history where release_id=$1")
            .bind(release_id)
            .fetch_one(&fx.pool)
            .await
            .unwrap(),
        200
    );
    let allowed = fx
        .decide(fx.conversation, request, "boundary-allow", true)
        .await;
    assert_eq!(allowed.status, StatusCode::OK, "{:?}", allowed.body);
    fx.run_job(fx.conversation, request).await;
    let agreed = fx
        .ok("release.get", json!({"release_id":release["id"]}))
        .await;
    assert_eq!(agreed["state"], "agreed");
    assert_eq!(agreed["revision"], 1);
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "select kind from release_history where release_id=$1 order by seq desc limit 1",
        )
        .bind(release_id)
        .fetch_one(&fx.pool)
        .await
        .unwrap(),
        "frozen"
    );
    let cancelled = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "boundary-cancel",
                "release_id": release["id"],
                "base_revision": 1,
                "stage": "cancelled"
            }),
        )
        .await;
    assert_eq!(cancelled["state"], "cancelled");
    let controlling: i64 = sqlx::query_scalar(
        "select count(*) from release_members where release_id=$1 and controlling",
    )
    .bind(release_id)
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert_eq!(controlling, 0);
    let advanced: i64 =
        sqlx::query_scalar("select max(seq) from release_history where release_id=$1")
            .bind(release_id)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert_eq!(advanced, 202);
    assert!(advanced <= 204, "finalization history must stay bounded");
    let freed = fx
        .ok(
            "release.create",
            linked(project, &task, "boundary-freed", "Освобождён"),
        )
        .await;
    assert_eq!(freed["tasks"][0]["task_id"], task["id"]);

    // Отказ на 200-м слоте тоже получает запись истории.
    let refused = fx
        .ok("release.create", manual("boundary-refuse", "2.0"))
        .await;
    let refused_id = uuid(&refused["id"]);
    fill_release_history(&fx.pool, fx.owner, refused_id, 2, 199).await;
    let pending = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "refuse-freeze",
                "release_id": refused["id"],
                "base_revision": 1,
                "stage": "agreed"
            }),
        )
        .await;
    let request = pending_request(&pending);
    let denied = fx
        .decide(fx.conversation, request, "boundary-deny", false)
        .await;
    assert_eq!(denied.status, StatusCode::OK, "{:?}", denied.body);
    fx.run_job(fx.conversation, request).await;
    let state: String = sqlx::query_scalar("select state from requests where id=$1")
        .bind(request)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(state, "declined");
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "select kind from release_history where release_id=$1 order by seq desc limit 1",
        )
        .bind(refused_id)
        .fetch_one(&fx.pool)
        .await
        .unwrap(),
        "change_refused"
    );

    // Закрытие на полном 200-м журнале тоже финализируется одной записью.
    let closed_release = fx
        .ok("release.create", manual("boundary-close", "3.0"))
        .await;
    let closed_id = uuid(&closed_release["id"]);
    fill_release_history(&fx.pool, fx.owner, closed_id, 2, 200).await;
    sqlx::query(
        "update releases set state='published', agreed_revision=1, published_build_id='build-boundary'
         where id=$1",
    )
    .bind(closed_id)
    .execute(&fx.pool)
    .await
    .unwrap();
    let closed = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "boundary-close-stage",
                "release_id": closed_release["id"],
                "base_revision": 1,
                "stage": "closed"
            }),
        )
        .await;
    assert_eq!(closed["state"], "closed");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select max(seq) from release_history where release_id=$1")
            .bind(closed_id)
            .fetch_one(&fx.pool)
            .await
            .unwrap(),
        201
    );
}

#[tokio::test]
async fn reorder_diff_shows_positions_and_matches_duplicates() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let mut create = manual("reorder", "1.0");
    create["tasks"] = json!([
        {"title":"A", "acceptance":"a1"},
        {"title":"B", "acceptance":"b2"},
        {"title":"D", "acceptance":"x"},
        {"title":"D", "acceptance":"y"}
    ]);
    let release = fx.ok("release.create", create).await;
    let agreed = fx.freeze(fx.conversation, &release).await;
    assert_eq!(agreed["state"], "agreed");
    fx.ok(
        "release.evidence",
        json!({
            "idempotency_key": "reorder-evidence",
            "release_id": release["id"],
            "base_revision": 1,
            "kind": "readiness",
            "member_position": 0,
            "note": "Старое свидетельство"
        }),
    )
    .await;
    let proposed = fx
        .ok(
            "release.update",
            json!({
                "idempotency_key": "reorder-propose",
                "release_id": release["id"],
                "base_revision": 1,
                "tasks": [
                    {"title":"D", "acceptance":"y"},
                    {"title":"D", "acceptance":"x"},
                    {"title":"B", "acceptance":"b2"},
                    {"title":"A", "acceptance":"a1"}
                ]
            }),
        )
        .await;
    let request = pending_request(&proposed);
    let payload: Value = sqlx::query_scalar("select request_payload from requests where id=$1")
        .bind(request)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    let changes = payload["diff"]["tasks"].as_array().unwrap();
    assert_eq!(changes.len(), 4);
    let check = |title: &str, acceptance: &str, before: i64, after: i64| {
        let found = changes
            .iter()
            .find(|change| {
                change["change"] == "moved"
                    && change["after"]["title"] == title
                    && change["after"]["acceptance"] == acceptance
            })
            .unwrap_or_else(|| panic!("missing moved {title}/{acceptance}: {changes:?}"));
        assert_eq!(found["before_position"], before);
        assert_eq!(found["after_position"], after);
    };
    check("D", "y", 3, 0);
    check("D", "x", 2, 1);
    check("B", "b2", 1, 2);
    check("A", "a1", 0, 3);
    let allowed = fx
        .decide(fx.conversation, request, "reorder-allow", true)
        .await;
    assert_eq!(allowed.status, StatusCode::OK, "{:?}", allowed.body);
    fx.run_job(fx.conversation, request).await;
    let reordered = fx
        .ok("release.get", json!({"release_id":release["id"]}))
        .await;
    assert_eq!(reordered["revision"], 2);
    assert_eq!(reordered["state"], "agreed");
    assert_eq!(reordered["tasks"][0]["title"], "D");
    assert_eq!(reordered["tasks"][0]["acceptance"], "y");
    let readiness = fx
        .ok("release.readiness", json!({"release_id":release["id"]}))
        .await;
    assert_eq!(readiness["ready"], false);
    assert_eq!(readiness["reasons"][0]["code"], "manual_evidence_missing");
    assert_eq!(readiness["members"][0]["position"], 0);
}

#[tokio::test]
async fn published_noop_requires_exact_build_and_keeps_history() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let release = fx
        .ok("release.create", manual("published-noop", "1.0"))
        .await;
    let ready = fx.goto_ready(fx.conversation, &release).await;
    let published = fx
        .publish_manual(fx.conversation, &ready, "build-one")
        .await;
    assert_eq!(published["state"], "published");
    let before = fx
        .ok("release.get", json!({"release_id":release["id"]}))
        .await;
    assert_eq!(before["publication"]["source"], "manual");
    assert_eq!(before["publication"]["verified"], false);
    assert_eq!(
        fx.call(
            "release.stage",
            json!({
                "idempotency_key": "noop-missing",
                "release_id": release["id"],
                "base_revision": 1,
                "stage": "published"
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::InvalidArguments
    );
    assert_eq!(
        fx.call(
            "release.stage",
            json!({
                "idempotency_key": "noop-other",
                "release_id": release["id"],
                "base_revision": 1,
                "stage": "published",
                "build_id": "build-other"
            }),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::ReleaseConflict
    );
    assert_eq!(
        fx.ok("release.get", json!({"release_id":release["id"]}))
            .await,
        before
    );
    let same = fx
        .ok(
            "release.stage",
            json!({
                "idempotency_key": "noop-same",
                "release_id": release["id"],
                "base_revision": 1,
                "stage": "published",
                "build_id": "build-one"
            }),
        )
        .await;
    assert_eq!(same, before);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select max(seq) from release_history where release_id=$1")
            .bind(uuid(&release["id"]))
            .fetch_one(&fx.pool)
            .await
            .unwrap(),
        before["history"].as_array().unwrap().last().unwrap()["seq"]
            .as_i64()
            .unwrap()
    );
}

#[tokio::test]
async fn history_and_output_are_bounded() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let release = fx.ok("release.create", manual("bound", "1.0")).await;
    let release_id = uuid(&release["id"]);
    for seq in 2..=201 {
        let kind = "stage_changed";
        let state = "draft";
        let payload = json!({"n": seq});
        sqlx::query(
            "insert into release_history(release_id,seq,owner_id,memory_domain,project_id,kind,revision,state,actor_kind,payload)
             values($1,$2,$3,'work',null,$4,1,$5,'agent',$6)",
        )
        .bind(release_id)
        .bind(seq as i64)
        .bind(fx.owner)
        .bind(kind)
        .bind(state)
        .bind(payload)
        .execute(&fx.pool)
        .await
        .unwrap();
    }
    let full = fx
        .call(
            "release.update",
            json!({
                "idempotency_key": "full-history",
                "release_id": release["id"],
                "base_revision": 1,
                "goal": "Не влезет в предел истории"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(full.code, ToolErrorCode::ReleaseConflict);
    let current = fx
        .ok("release.get", json!({"release_id":release["id"]}))
        .await;
    assert_eq!(current["revision"], 1);
    let history = fx.history(fx.conversation, &release, Some(50)).await;
    assert_eq!(history.len(), 50);
    assert_eq!(history.last().unwrap()["seq"], 201);
    assert_eq!(
        fx.call(
            "release.get",
            json!({"release_id": release["id"], "history_limit": 51}),
        )
        .await
        .unwrap_err()
        .code,
        ToolErrorCode::InvalidArguments
    );
    let oversized = fx
        .call(
            "release.update",
            json!({
                "idempotency_key": "oversized",
                "release_id": release["id"],
                "base_revision": 1,
                "goal": "x".repeat(4097)
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(oversized.code, ToolErrorCode::InvalidArguments);
}
