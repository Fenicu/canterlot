//! CLI, обещанные образом контейнера и не установленные: хаб хранит их отдельно от харнессов,
//! отдаёт в снимке машины с причиной и не даёт начать на них сессию.

use axum::http::Method;
use canterlot_hub::{
    http::{self, AppState},
    session::{CAPABILITY_CLI_MISSING_V1, TestLease},
    testkit::{self, TestClient},
};
use canterlot_proto::worker::v1::{HarnessInfo, MachineReport, MissingCli, ModelInfo};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const ERROR: &str = "npm install: exit status: 1: npm error network request failed";

struct Fixture {
    pool: PgPool,
    client: TestClient,
    owner: Uuid,
    machine: Uuid,
    _lease: TestLease,
    _dir: tempfile::TempDir,
}

fn missing(harness: &str, title: &str, error: &str) -> MissingCli {
    MissingCli {
        harness: harness.into(),
        title: title.into(),
        error: error.into(),
    }
}

impl Fixture {
    async fn new(pool: PgPool) -> Self {
        let (deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let registry = deps.registry.clone();
        let owner = deps.installation.owner_id;
        let machine = Uuid::now_v7();
        sqlx::query(
            "insert into machines(id,owner_id,name,availability) values($1,$2,'compose','available')",
        )
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
        testkit::seed_test_session(&pool, owner).await;
        let client = TestClient::in_process(http::router(AppState::new(deps))).as_owner();
        let lease = registry.connect_for_tests(machine, &["pilot_v1".to_owned()]);
        Self {
            pool,
            client,
            owner,
            machine,
            _lease: lease,
            _dir: dir,
        }
    }

    /// Отчёт с одним установленным харнессом и перечнем не установленных.
    async fn report(&self, negotiated: &[&str], missing_clis: Vec<MissingCli>) {
        let report = MachineReport {
            worker_version: "test".into(),
            allowed_roots: vec!["/tmp".into()],
            containment: "container".into(),
            os: "linux".into(),
            max_attachment_bytes: canterlot_proto::limits::MAX_ATTACHMENT_BYTES,
            max_attachments_per_input: canterlot_proto::limits::MAX_ATTACHMENTS_PER_INPUT as u32,
            harnesses: vec![HarnessInfo {
                harness: "claude_code".into(),
                provider: "claude".into(),
                title: "Claude Code".into(),
                permission_modes: vec!["bypass".into()],
                models: vec![ModelInfo {
                    id: "model".into(),
                    title: "Модель".into(),
                    efforts: vec!["low".into()],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            missing_clis,
            ..Default::default()
        };
        let negotiated: Vec<String> = negotiated.iter().map(|c| (*c).to_owned()).collect();
        canterlot_hub::machine_info::apply_report_with_capabilities(
            &self.pool,
            self.owner,
            self.machine,
            &report,
            &negotiated,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }

    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let response = self
            .client
            .send(method, path, Some(&Uuid::now_v7().to_string()), body)
            .await;
        let value = if response.body.is_empty() {
            Value::Null
        } else {
            response.json()
        };
        (response.status.as_u16(), value)
    }

    async fn snapshot(&self) -> Value {
        let (status, body) = self
            .send(Method::GET, "/api/v1/snapshot/machines", None)
            .await;
        assert_eq!(status, 200, "{body}");
        body["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == self.machine.to_string())
            .unwrap()
            .clone()
    }

    async fn report_event(&self) -> Value {
        sqlx::query_scalar(
            "select payload from events where kind='machine_report_updated'
              order by scope_seq desc limit 1",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn machine_snapshot_carries_the_cli_that_is_not_installed() {
    let f = Fixture::new(testkit::db().await).await;
    f.report(
        &[CAPABILITY_CLI_MISSING_V1],
        vec![missing("codex", "Codex", ERROR), missing("pi", "Pi", "")],
    )
    .await;
    let expected = json!([
        {"id": "codex", "title": "Codex", "error": ERROR},
        {"id": "pi", "title": "Pi", "error": null},
    ]);
    let machine = f.snapshot().await;
    assert_eq!(machine["missing_harnesses"], expected, "{machine}");
    let ids: Vec<&str> = machine["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["claude_code"]);
    // Открытый экран узнаёт о смене из события, без перезагрузки снимка.
    assert_eq!(f.report_event().await["missing_harnesses"], expected);

    // CLI установился после перезапуска воркера: запись уходит и из снимка, и из события.
    f.report(&[CAPABILITY_CLI_MISSING_V1], vec![]).await;
    assert_eq!(f.snapshot().await["missing_harnesses"], json!([]));
    assert_eq!(f.report_event().await["missing_harnesses"], json!([]));
}

#[tokio::test]
async fn missing_cli_is_kept_only_with_the_capability_and_bounded() {
    let f = Fixture::new(testkit::db().await).await;
    f.report(&[], vec![missing("codex", "Codex", ERROR)]).await;
    assert_eq!(f.snapshot().await["missing_harnesses"], json!([]));

    let long = format!("\0{}", "я".repeat(5000));
    let mut many = vec![
        // Установленный харнесс не может быть одновременно не установленным.
        missing("claude_code", "Claude Code", ERROR),
        missing("codex", "Codex", &long),
    ];
    many.extend((0..40).map(|n| missing(&format!("cli{n}"), "CLI", "")));
    f.report(&[CAPABILITY_CLI_MISSING_V1], many).await;
    let machine = f.snapshot().await;
    let kept = machine["missing_harnesses"].as_array().unwrap();
    assert_eq!(kept.len(), 8, "{kept:?}");
    assert_eq!(kept[0]["id"], "codex");
    let error = kept[0]["error"].as_str().unwrap();
    assert_eq!(error.chars().count(), 1000);
    assert!(!error.contains('\0'));
}

#[tokio::test]
async fn session_cannot_start_on_the_cli_that_is_not_installed() {
    let f = Fixture::new(testkit::db().await).await;
    f.report(
        &[CAPABILITY_CLI_MISSING_V1],
        vec![missing("codex", "Codex", ERROR)],
    )
    .await;
    let (status, body) = f
        .send(
            Method::POST,
            "/api/v1/conversations",
            Some(
                json!({"machine_id":f.machine,"harness":"codex","workdir":"/tmp/w",
                        "model":"model","effort":"low","permission_mode":"bypass"}),
            ),
        )
        .await;
    assert_eq!(body["error"]["code"], "harness_unknown", "{status} {body}");
}
