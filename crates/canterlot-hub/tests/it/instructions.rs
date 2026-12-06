//! Владельческие маршруты записи инструкций: только владелец, живой воркер с
//! `instructions_write_v1`, конфликт отпечатка с текущим значением и рабочий
//! каталог из разговора для проектных файлов.

use axum::http::Method;
use canterlot_hub::{
    http::{self, AppState},
    session::{CAPABILITY_INSTRUCTIONS_WRITE_V1, CAPABILITY_OWNER_INSTRUCTIONS_V1, Registry},
    testkit::{self, TestClient},
};
use canterlot_proto::worker::v1::{
    OwnerWriteResult, ProjectFile, ProjectInstructionsOp, ProjectInstructionsReply, control_down,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

struct Fx {
    client: TestClient,
    registry: Registry,
    machine: Uuid,
    conversation: Uuid,
    _dir: tempfile::TempDir,
}

impl Fx {
    async fn new(pool: PgPool) -> Self {
        let (deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let registry = deps.registry.clone();
        let owner = deps.installation.owner_id;
        let machine = Uuid::now_v7();
        sqlx::query("insert into machines(id,owner_id,name,availability) values($1,$2,'Машина','available')")
            .bind(machine)
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        let conversation = testkit::seed_conversation(&pool, owner, machine).await;
        sqlx::query("update conversations set workdir=$1 where id=$2")
            .bind("/srv/project")
            .bind(conversation)
            .execute(&pool)
            .await
            .unwrap();
        let client = TestClient::in_process(http::router(AppState::new(deps))).as_owner();
        Self {
            client,
            registry,
            machine,
            conversation,
            _dir: dir,
        }
    }
}

fn live(fx: &Fx, capabilities: &[&str]) -> testkit::FakeSession {
    testkit::fake_session(&fx.registry, fx.machine, capabilities, true)
}

fn owner_write(fx: &Fx, session: testkit::FakeSession, reply: OwnerWriteResult) {
    let registry = fx.registry.clone();
    let machine = fx.machine;
    tokio::spawn(async move {
        let mut session = session;
        let Some(control_down::Msg::WriteOwner(request)) =
            session.commands.recv().await.unwrap().msg
        else {
            panic!("expected WriteOwner");
        };
        registry.finish_owner_write(
            machine,
            OwnerWriteResult {
                request_id: request.request_id,
                ..reply
            },
        );
    });
}

#[tokio::test]
async fn owner_write_route_rejects_an_anonymous_request() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let anonymous = f
        .client
        .clone()
        .without_header("Cookie")
        .without_header("Origin")
        .without_header("X-Canterlot-Client");
    let response = anonymous
        .send(
            Method::PUT,
            &format!("/api/v1/machines/{}/owner-instructions/file", f.machine),
            None,
            Some(json!({"kind":"codex_global","base_digest":"absent","content":"x"})),
        )
        .await;
    assert!(
        matches!(response.status.as_u16(), 401 | 403),
        "{}",
        response.status
    );
}

#[tokio::test]
async fn owner_write_conflict_returns_the_current_digest() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let session = live(
        &f,
        &[
            CAPABILITY_OWNER_INSTRUCTIONS_V1,
            CAPABILITY_INSTRUCTIONS_WRITE_V1,
        ],
    );
    owner_write(
        &f,
        session,
        OwnerWriteResult {
            kind: "codex_global".into(),
            code: "changed_on_disk".into(),
            current_digest: "abc123".into(),
            ..Default::default()
        },
    );
    let response = f
        .client
        .send(
            Method::PUT,
            &format!("/api/v1/machines/{}/owner-instructions/file", f.machine),
            None,
            Some(json!({"kind":"codex_global","base_digest":"old","content":"x"})),
        )
        .await;
    assert_eq!(response.status.as_u16(), 409);
    let body: Value = response.json();
    assert_eq!(body["error"]["code"], "changed_on_disk");
    assert_eq!(body["error"]["details"]["current_digest"], "abc123");
}

#[tokio::test]
async fn owner_write_needs_a_live_worker_and_the_capability() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let path = format!("/api/v1/machines/{}/owner-instructions/file", f.machine);
    let body = || Some(json!({"kind":"codex_global","base_digest":"absent","content":"x"}));
    let offline = f.client.send(Method::PUT, &path, None, body()).await;
    assert_eq!(offline.status.as_u16(), 409);
    assert_eq!(offline.json::<Value>()["error"]["code"], "machine_offline");

    let _session = live(&f, &[CAPABILITY_OWNER_INSTRUCTIONS_V1]);
    let missing = f.client.send(Method::PUT, &path, None, body()).await;
    assert_eq!(missing.status.as_u16(), 409);
    assert_eq!(
        missing.json::<Value>()["error"]["code"],
        "capability_missing"
    );
}

#[tokio::test]
async fn project_list_uses_the_conversation_machine_and_workdir() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let session = live(&f, &[CAPABILITY_INSTRUCTIONS_WRITE_V1]);
    let registry = f.registry.clone();
    let machine = f.machine;
    tokio::spawn(async move {
        let mut session = session;
        let Some(control_down::Msg::ProjectInstructions(request)) =
            session.commands.recv().await.unwrap().msg
        else {
            panic!("expected ProjectInstructions");
        };
        assert_eq!(request.workdir, "/srv/project");
        assert_eq!(request.op(), ProjectInstructionsOp::List);
        registry.finish_project_instructions(
            machine,
            ProjectInstructionsReply {
                request_id: request.request_id,
                op: request.op,
                root: "/srv/project".into(),
                files: vec![ProjectFile {
                    file_id: "a".repeat(64),
                    path: "AGENTS.md".into(),
                    present: true,
                    digest: "d".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
    });
    let response = f
        .client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{}/instructions", f.conversation),
            None,
            None,
        )
        .await;
    assert_eq!(response.status.as_u16(), 200);
    let body: Value = response.json();
    assert_eq!(body["root"], "/srv/project");
    assert_eq!(body["files"][0]["path"], "AGENTS.md");
    assert_eq!(body["files"][0]["present"], true);
}

#[tokio::test]
async fn project_write_conflict_is_passed_through() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fx::new(pool).await;
    let session = live(&f, &[CAPABILITY_INSTRUCTIONS_WRITE_V1]);
    let registry = f.registry.clone();
    let machine = f.machine;
    tokio::spawn(async move {
        let mut session = session;
        let Some(control_down::Msg::ProjectInstructions(request)) =
            session.commands.recv().await.unwrap().msg
        else {
            panic!("expected ProjectInstructions");
        };
        assert_eq!(request.op(), ProjectInstructionsOp::Write);
        registry.finish_project_instructions(
            machine,
            ProjectInstructionsReply {
                request_id: request.request_id,
                op: request.op,
                code: "changed_on_disk".into(),
                current_digest: "now".into(),
                ..Default::default()
            },
        );
    });
    let response = f
        .client
        .send(
            Method::PUT,
            &format!(
                "/api/v1/conversations/{}/instructions/{}",
                f.conversation,
                "b".repeat(64)
            ),
            None,
            Some(json!({"base_digest":"old","content":"x"})),
        )
        .await;
    assert_eq!(response.status.as_u16(), 409);
    let body: Value = response.json();
    assert_eq!(body["error"]["code"], "changed_on_disk");
    assert_eq!(body["error"]["details"]["current_digest"], "now");
}
