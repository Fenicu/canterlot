//! `GET /api/v1/model-usage` через HTTP: только сеанс владельца, строгий
//! необязательный диапазон `from`/`to`, точные десятичные строки счётчиков,
//! расход чужого владельца недоступен и параметром не выбирается.

use axum::http::Method;
use canterlot_hub::{
    http::{self, AppState},
    testkit::{self, TestClient, TestResponse},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

struct App {
    owner: Uuid,
    router: axum::Router,
    client: TestClient,
    _dir: tempfile::TempDir,
}

impl App {
    async fn new(pool: &PgPool) -> Self {
        let (deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let owner = deps.installation.owner_id;
        let router = http::router(AppState::new(deps));
        let client = TestClient::in_process(router.clone()).as_owner();
        Self {
            owner,
            router,
            client,
            _dir: dir,
        }
    }

    async fn get(&self, path: &str) -> TestResponse {
        self.client.send(Method::GET, path, None, None).await
    }
}

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

fn code(response: &TestResponse) -> String {
    response.json::<Value>()["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("error code in {:?}", response.body))
        .to_owned()
}

/// Машина, разговор и один ход с расходом для владельца `owner`.
async fn seed_usage(
    pool: &PgPool,
    owner: Uuid,
    started: DateTime<Utc>,
    rows: &[(&str, i64, i64, i64, i64)],
) {
    let machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic')")
        .bind(machine)
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
    let conversation = testkit::seed_conversation(pool, owner, machine).await;
    let execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state,outcome)
         values($1,$2,1,'stopped','user_stop')",
    )
    .bind(execution)
    .bind(conversation)
    .execute(pool)
    .await
    .unwrap();
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,execution_id,
            execution_generation,kind,payload,delivery_state)
         values($1,$2,$3,$4,1,'deliver_input','{}','completed')",
    )
    .bind(command)
    .bind(machine)
    .bind(conversation)
    .bind(execution)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into runs(input_command_id,execution_id,conversation_id,started_at,finished_at)
         values($1,$2,$3,$4,$4)",
    )
    .bind(command)
    .bind(execution)
    .bind(conversation)
    .bind(started)
    .execute(pool)
    .await
    .unwrap();
    for (model, input, output, cache_read, cache_write) in rows {
        sqlx::query(
            "insert into run_model_usage(input_command_id,model,agent,input_tokens,
                output_tokens,cache_read_tokens,cache_write_tokens)
             values($1,$2,'main',$3,$4,$5,$6)",
        )
        .bind(command)
        .bind(model)
        .bind(input)
        .bind(output)
        .bind(cache_read)
        .bind(cache_write)
        .execute(pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn anonymous_is_rejected_and_owner_sees_only_own_exact_rows() {
    let pool = testkit::db().await;
    let app = App::new(&pool).await;
    seed_usage(
        &pool,
        app.owner,
        at("2026-01-01T10:00:30Z"),
        &[
            ("prov/model-a", 250, 20, 40, 10),
            ("prov/model-b", 75, 100, 0, 0),
        ],
    )
    .await;
    // Большой счётчик: строка обязана остаться десятичной и точной после JSON.
    seed_usage(
        &pool,
        app.owner,
        at("2026-01-01T11:00:00Z"),
        &[("prov/model-b", 9_007_199_254_740_993, 1, 0, 0)],
    )
    .await;
    let other = Uuid::now_v7();
    sqlx::query("insert into owners(id) values($1)")
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    seed_usage(
        &pool,
        other,
        at("2026-01-01T10:00:00Z"),
        &[("prov/model-a", 999, 999, 0, 0)],
    )
    .await;
    // Недатированный архив владельца виден только в итоге без диапазона.
    sqlx::query(
        "insert into model_usage_archive(owner_id,minute,model,input_tokens,output_tokens,
            cache_read_tokens,cache_write_tokens)
         values($1,null,'prov/model-a',5,6,0,0)",
    )
    .bind(app.owner)
    .execute(&pool)
    .await
    .unwrap();

    let anonymous = TestClient::in_process(app.router.clone());
    let read = anonymous
        .send(Method::GET, "/api/v1/model-usage", None, None)
        .await;
    assert_eq!(read.status, 401);
    assert_eq!(code(&read), "unauthenticated");

    let read = app.get("/api/v1/model-usage").await;
    assert_eq!(read.status, 200, "{:?}", read.body);
    assert_eq!(read.headers["cache-control"], "no-store");
    assert_eq!(
        read.json::<Value>(),
        json!({
            "models": [
                {"model":"prov/model-a","input_tokens":"255","output_tokens":"26",
                 "cache_read_tokens":"40","cache_write_tokens":"10"},
                {"model":"prov/model-b","input_tokens":"9007199254741068","output_tokens":"101",
                 "cache_read_tokens":"0","cache_write_tokens":"0"},
            ],
            "has_undated_usage": true,
        })
    );

    // Диапазон: начало включительно, конец исключительно; недатированный архив
    // в него не входит, но флаг наличия остаётся.
    let read = app
        .get("/api/v1/model-usage?from=2026-01-01T10:00:00Z&to=2026-01-01T11:00:00Z")
        .await;
    assert_eq!(read.status, 200, "{:?}", read.body);
    assert_eq!(
        read.json::<Value>(),
        json!({
            "models": [
                {"model":"prov/model-a","input_tokens":"250","output_tokens":"20",
                 "cache_read_tokens":"40","cache_write_tokens":"10"},
                {"model":"prov/model-b","input_tokens":"75","output_tokens":"100",
                 "cache_read_tokens":"0","cache_write_tokens":"0"},
            ],
            "has_undated_usage": true,
        })
    );

    // Ход ровно на границе конца в диапазон не попадает — уже проверено выше
    // исключением второго хода на 11:00; ход на 10:00:30 внутри.
    let read = app
        .get("/api/v1/model-usage?from=2026-01-01T10:01:00Z&to=2026-01-01T11:00:00Z")
        .await;
    assert_eq!(read.status, 200, "{:?}", read.body);
    assert_eq!(read.json::<Value>()["models"], json!([]));
    assert_eq!(read.json::<Value>()["has_undated_usage"], true);
}

#[tokio::test]
async fn strict_query_rejects_unknown_duplicate_half_and_bad_ranges() {
    let pool = testkit::db().await;
    let app = App::new(&pool).await;
    seed_usage(
        &pool,
        app.owner,
        at("2026-01-01T10:00:00Z"),
        &[("prov/model-a", 1, 1, 0, 0)],
    )
    .await;

    for path in [
        "/api/v1/model-usage?owner_id=00000000-0000-0000-0000-000000000000",
        "/api/v1/model-usage?from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00Z&owner_id=x",
        "/api/v1/model-usage?cost=1&from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00Z",
        "/api/v1/model-usage?from=2026-01-01T00:00:00Z&from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00Z",
        "/api/v1/model-usage?from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00Z&to=2026-01-02T00:00:00Z",
        "/api/v1/model-usage?from=2026-01-01T00:00:00Z",
        "/api/v1/model-usage?to=2026-01-02T00:00:00Z",
        "/api/v1/model-usage?from=&to=2026-01-02T00:00:00Z",
        "/api/v1/model-usage?from=2026-01-01&to=2026-01-02T00:00:00Z",
        "/api/v1/model-usage?from=2026-01-01%2000%3A00%3A00Z&to=2026-01-02T00:00:00Z",
        "/api/v1/model-usage?from=2026-01-01T00:00Z&to=2026-01-02T00:00:00Z",
        "/api/v1/model-usage?from=2026-01-01T00:00:00&to=2026-01-02T00:00:00Z",
        // Не минутные границы: секунды и ненулевая дробь.
        "/api/v1/model-usage?from=2026-01-01T00:00:30Z&to=2026-01-02T00:00:00Z",
        "/api/v1/model-usage?from=2026-01-01T00:00:00.500Z&to=2026-01-02T00:00:00Z",
        "/api/v1/model-usage?from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00.001Z",
        // Длинная ненулевая дробь за точностью chrono на любой границе.
        "/api/v1/model-usage?from=2026-01-01T00:00:00.0000000001Z&to=2026-01-02T00:00:00Z",
        "/api/v1/model-usage?from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00.0000000001Z",
        // Пустой и обратный интервалы, длиннее 32 дней.
        "/api/v1/model-usage?from=2026-01-01T00:00:00Z&to=2026-01-01T00:00:00Z",
        "/api/v1/model-usage?from=2026-01-02T00:00:00Z&to=2026-01-01T00:00:00Z",
        "/api/v1/model-usage?from=2026-01-01T00:00:00Z&to=2026-02-02T00:01:00Z",
    ] {
        let read = app.get(path).await;
        assert_eq!(read.status, 400, "{path}: {:?}", read.body);
        assert_eq!(code(&read), "invalid_request", "{path}");
        assert_eq!(read.headers["cache-control"], "no-store", "{path}");
    }

    // Допустимые формы: закодированные значения, нулевая дробь, пояс с минутами,
    // ровно 32 дня.
    for path in [
        "/api/v1/model-usage?from=2026-01-01T00%3A00%3A00Z&to=2026-01-02T00%3A00%3A00Z",
        "/api/v1/model-usage?from=2026-01-01T00:00:00.000Z&to=2026-01-02T00:00:00Z",
        "/api/v1/model-usage?from=2026-01-01T03:00:00%2B03:00&to=2026-01-02T00:00:00Z",
        "/api/v1/model-usage?from=2026-01-01T00:00:00.0000000000Z&to=2026-01-02T00:00:00Z",
        "/api/v1/model-usage?from=2026-01-01T00:00:00Z&to=2026-02-02T00:00:00Z",
    ] {
        let read = app.get(path).await;
        assert_eq!(read.status, 200, "{path}: {:?}", read.body);
    }
}
