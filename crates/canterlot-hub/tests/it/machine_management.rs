use canterlot_hub::{
    http::{self, AppState},
    machines,
    testkit::{self, Method, TestClient, TestResponse},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

struct Api {
    client: TestClient,
    owner: Uuid,
    _dir: tempfile::TempDir,
}

impl Api {
    async fn new(pool: PgPool) -> Self {
        let (deps, dir) = testkit::test_app_deps(pool, testkit::test_http_config(), None).await;
        let owner = deps.installation.owner_id;
        let client = TestClient::in_process(http::router(AppState::new(deps))).as_owner();
        Self {
            client,
            owner,
            _dir: dir,
        }
    }

    async fn view(&self, id: Uuid) -> Value {
        let response = self
            .client
            .send(Method::GET, &format!("/api/v1/machines/{id}"), None, None)
            .await;
        assert_eq!(response.status.as_u16(), 200);
        response.json()
    }

    async fn change(&self, id: Uuid, body: Value, key: &str) -> TestResponse {
        let (method, action) = if body.get("archived").is_some() {
            (Method::PUT, "archive")
        } else {
            (Method::POST, "revoke")
        };
        self.client
            .send(
                method,
                &format!("/api/v1/machines/{id}/{action}"),
                Some(key),
                Some(body),
            )
            .await
    }
}

fn revoke(id: Uuid, state: &Value) -> Value {
    json!({"confirm_machine_id":id,"confirm_disconnect":true,"revision":state["revision"]})
}

fn archive(archived: bool, state: &Value) -> Value {
    json!({"archived":archived,"revision":state["revision"]})
}

#[tokio::test]
async fn management_requires_owner_csrf_enrollment_and_fresh_explicit_consent() {
    let pool = canterlot_hub::testkit::db().await;
    let api = Api::new(pool.clone()).await;
    let worker = machines::add(&pool, api.owner, "workstation")
        .await
        .unwrap();
    let id = worker.machine_id;
    let foreign = testkit::seed(&pool).await;
    let state = &api.view(id).await["management"];
    assert_eq!(state["access"], "active");
    let pending = Uuid::now_v7();
    sqlx::query(
        "insert into machines(id,owner_id,name,pending_enrollment) values($1,$2,'pending',true)",
    )
    .bind(pending)
    .bind(api.owner)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(api.view(pending).await["management"]["access"], "pending");

    for (method, action, body) in [
        (Method::PUT, "archive", archive(true, state)),
        (Method::POST, "revoke", revoke(id, state)),
    ] {
        let path = format!("/api/v1/machines/{id}/{action}");
        for header in ["Cookie", "X-Canterlot-Client", "Origin"] {
            let client = api.client.clone().without_header(header);
            let r = client
                .send(
                    method.clone(),
                    &path,
                    Some("not_authorized"),
                    Some(body.clone()),
                )
                .await;
            assert!(
                matches!(r.status.as_u16(), 401 | 403),
                "{action} without {header}: {}",
                r.status
            );
        }
        let no_key = api
            .client
            .send(method.clone(), &path, None, Some(body.clone()))
            .await;
        assert_eq!(no_key.status.as_u16(), 400);
        for (target, status) in [
            (foreign.machine_id, 404),
            (Uuid::now_v7(), 404),
            (pending, 409),
        ] {
            let mut request = body.clone();
            if action == "revoke" {
                request["confirm_machine_id"] = json!(target);
            }
            let response = api
                .change(target, request, &Uuid::now_v7().to_string())
                .await;
            assert_eq!(response.status.as_u16(), status);
        }
    }
    for (field, wrong) in [
        ("confirm_machine_id", json!(foreign.machine_id)),
        ("confirm_disconnect", json!(false)),
    ] {
        let mut body = revoke(id, state);
        body[field] = wrong;
        assert_eq!(
            api.change(id, body, "wrong_confirm").await.status.as_u16(),
            400
        );
    }
    sqlx::query("update owner_sessions set authenticated_at=now()-interval '1 hour' where id=$1")
        .bind(testkit::TEST_SESSION_ID)
        .execute(&pool)
        .await
        .unwrap();
    let stale = api.change(id, revoke(id, state), "stale_sign_in").await;
    assert_eq!(stale.status.as_u16(), 403);
    assert_eq!(stale.json::<Value>()["error"]["code"], "reauth_required");
    assert_eq!(&api.view(id).await["management"], state);
    assert_eq!(
        machines::verify(&pool, &worker.token).await.unwrap(),
        Some(id)
    );
    let intact: bool = sqlx::query_scalar("select not m.archived and c.revoked_at is null from machines m join machine_credentials c on c.machine_id=m.id where m.id=$1")
        .bind(foreign.machine_id).fetch_one(&pool).await.unwrap();
    assert!(intact);
}

#[tokio::test]
async fn archive_and_revoke_are_independent_preserve_history_and_fence_old_replays() {
    let pool = canterlot_hub::testkit::db().await;
    let api = Api::new(pool.clone()).await;
    let worker = machines::add(&pool, api.owner, "workstation")
        .await
        .unwrap();
    let id = worker.machine_id;
    let conversation = testkit::seed_conversation(&pool, api.owner, id).await;
    let block = Uuid::now_v7();
    sqlx::query(
        "with finished as (
            insert into executions(id,conversation_id,generation,state)
            values($1,$2,1,'stopped') returning id
         )
         insert into blocks(block_id,execution_id,conversation_id,kind,state,rev,content)
         select $3,id,$2,'text','final',1,'retained text' from finished",
    )
    .bind(Uuid::now_v7())
    .bind(conversation)
    .bind(block)
    .execute(&pool)
    .await
    .unwrap();
    let before = api.view(id).await;
    let state = &before["management"];
    assert_eq!(state["archived"], false);
    let response = api.change(id, archive(true, state), "archive_first").await;
    assert_eq!(response.status.as_u16(), 200);
    let hidden = response.json::<Value>();
    assert_eq!(hidden["archived"], true);
    assert_eq!(hidden["access"], "active");
    assert_eq!(
        machines::verify(&pool, &worker.token).await.unwrap(),
        Some(id)
    );
    let list = api
        .client
        .send(Method::GET, "/api/v1/machines", None, None)
        .await
        .json::<Value>();
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == json!(id) && m["management"] == hidden)
    );
    let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
        .await
        .unwrap();
    listener.listen("canterlot_revoke").await.unwrap();
    let request = revoke(id, &hidden);
    let revoked = api.change(id, request.clone(), "disconnect").await;
    assert_eq!(revoked.status.as_u16(), 200);
    let notice = tokio::time::timeout(std::time::Duration::from_secs(5), listener.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(notice.payload(), id.to_string());
    let disconnected = revoked.json::<Value>();
    assert_eq!(disconnected["archived"], true);
    assert_eq!(disconnected["access"], "revoked");
    assert_eq!(machines::verify(&pool, &worker.token).await.unwrap(), None);
    let show = api
        .change(id, archive(false, &disconnected), "restore")
        .await
        .json::<Value>();
    assert_eq!(show["archived"], false);
    assert_eq!(show["access"], "revoked");
    let count: i64 =
        sqlx::query_scalar("select count(*) from machine_credentials where machine_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 1);
    let after = api.view(id).await;
    assert_eq!(after["sessions"][0]["conversation_id"], json!(conversation));
    assert_eq!(before["sessions"], after["sessions"]);
    let text: String =
        sqlx::query_scalar("select content from blocks where block_id=$1 and conversation_id=$2")
            .bind(block)
            .bind(conversation)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(text, "retained text");
    assert_eq!(before["accepts_remote_work"], after["accepts_remote_work"]);
    assert_eq!(
        api.change(id, archive(true, state), "archive_first")
            .await
            .body,
        response.body
    );
    assert_eq!(api.view(id).await["management"], show);

    // Администратор явно вернул доступ. Ни повтор, ни старое подтверждение не отзывают новый токен.
    let replacement = machines::rotate_token(&pool, id, false, true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        api.change(id, request.clone(), "disconnect").await.body,
        revoked.body
    );
    assert_eq!(
        api.change(id, request, "late_confirm")
            .await
            .status
            .as_u16(),
        409
    );
    let current = &api.view(id).await["management"];
    let next = machines::rotate_token(&pool, id, false, false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(machines::verify(&pool, &replacement).await.unwrap(), None);
    assert_eq!(
        api.change(id, revoke(id, current), "after_rotation")
            .await
            .status
            .as_u16(),
        409
    );
    assert_eq!(machines::verify(&pool, &next).await.unwrap(), Some(id));
}

#[tokio::test]
async fn racing_archive_and_revoke_cannot_both_use_the_same_snapshot() {
    let pool = canterlot_hub::testkit::db().await;
    let api = Api::new(pool.clone()).await;
    let worker = machines::add(&pool, api.owner, "workstation")
        .await
        .unwrap();
    let id = worker.machine_id;
    let state = &api.view(id).await["management"];
    let (a, r) = tokio::join!(
        api.change(id, archive(true, state), "hide"),
        api.change(id, revoke(id, state), "disconnect")
    );
    let after = &api.view(id).await["management"];
    let retry = match (a.status.as_u16(), r.status.as_u16()) {
        (200, 409) => {
            assert_eq!(after["archived"], true);
            assert_eq!(after["access"], "active");
            revoke(id, after)
        }
        (409, 200) => {
            assert_eq!(after["archived"], false);
            assert_eq!(after["access"], "revoked");
            archive(true, after)
        }
        other => panic!("unexpected race outcomes: {other:?}"),
    };
    let both = api.change(id, retry, "new_revision").await.json::<Value>();
    assert_eq!(both["archived"], true);
    assert_eq!(both["access"], "revoked");
}

#[tokio::test]
async fn busy_and_managed_workers_keep_access_and_can_still_be_archived() {
    let pool = canterlot_hub::testkit::db().await;
    let api = Api::new(pool.clone()).await;
    let worker = machines::add(&pool, api.owner, "workstation")
        .await
        .unwrap();
    let id = worker.machine_id;
    let conversation = testkit::seed_conversation(&pool, api.owner, id).await;
    let current = &api.view(id).await["management"];
    // Перезапуск держит очередь до появления строки исполнения. Не ждать его под замком машины.
    let mut launch = canterlot_hub::db::begin(&pool).await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(conversation)
        .fetch_one(&mut *launch)
        .await
        .unwrap();
    let blocked = api.change(id, revoke(id, current), "launching").await;
    assert_eq!(blocked.json::<Value>()["error"]["code"], "machine_busy");
    launch.rollback().await.unwrap();

    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
    )
    .bind(Uuid::now_v7())
    .bind(conversation)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        api.change(id, revoke(id, current), "live_execution")
            .await
            .status
            .as_u16(),
        409
    );
    let hidden = api
        .change(id, archive(true, current), "hide_busy")
        .await
        .json::<Value>();
    assert_eq!(hidden["archived"], true);
    sqlx::query("update executions set state='stopped' where conversation_id=$1 and state='running' returning id")
        .bind(conversation).fetch_one(&pool).await.unwrap();
    sqlx::query(
        "insert into jobs(id,owner_id,domain,machine_id,workdir,shell,timeout_seconds)
        values($1,$2,'personal',$3,'/tmp/w','true',1800)",
    )
    .bind(Uuid::now_v7())
    .bind(api.owner)
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    let blocked = api.change(id, revoke(id, &hidden), "queued_job").await;
    assert_eq!(blocked.json::<Value>()["error"]["code"], "machine_busy");
    assert_eq!(
        machines::verify(&pool, &worker.token).await.unwrap(),
        Some(id)
    );
    let managed = machines::add_with_slot(&pool, api.owner, "built-in", machines::SLOT_AIO_WORKER)
        .await
        .unwrap();
    let carrier = machines::add(&pool, api.owner, "carrier").await.unwrap();
    machines::set_carrier(&pool, carrier.machine_id, true)
        .await
        .unwrap();
    let runner = machines::add_runner(
        &pool,
        api.owner,
        "runner",
        &machines::RunnerSpec {
            parent: carrier.machine_id,
            root_dir: "/srv/jobs".into(),
            rank: 1,
            labels: vec!["build".into()],
        },
    )
    .await
    .unwrap();
    for target in [managed, carrier, runner] {
        let id = target.machine_id;
        let state = &api.view(id).await["management"];
        assert_eq!(state["revoke_supported"], false);
        assert_eq!(
            api.change(id, revoke(id, state), &Uuid::now_v7().to_string())
                .await
                .status
                .as_u16(),
            409
        );
        assert_eq!(
            api.change(id, archive(true, state), &Uuid::now_v7().to_string())
                .await
                .status
                .as_u16(),
            200
        );
        assert_eq!(
            machines::verify(&pool, &target.token).await.unwrap(),
            Some(id)
        );
    }
}
