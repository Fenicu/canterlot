//! Проверяем решение хаба, а не запуск установки. У приёмника на временном сокете
//! считаем отдельно доставки и разные принятые заявки; ни одна не меняет систему.

#[path = "it/support/updater.rs"]
pub mod updater;

use std::sync::Arc;

use axum::http::Method;
use canterlot_hub::{
    config::{DeploymentKind, UpdatesConfig},
    http::{self, AppState},
    idempotency,
    testkit::{self, TestClient, TestResponse},
    updates::{ApplyOutcome, Checker, updater_client::Client},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use updater::FakeUpdater;

const VIEW: &str = "/api/v1/hub-release";
const APPLY: &str = "/api/v1/hub-release/apply";
const CURRENT: &str = env!("CARGO_PKG_VERSION");

async fn offer(pool: &PgPool, increment: u32) -> String {
    let (series, patch) = CURRENT.rsplit_once('.').unwrap();
    let target = format!("{series}.{}", patch.parse::<u32>().unwrap() + increment);
    sqlx::query(
        "insert into release_check(id, version, tag, published_at, notes, checked_at)
         values (1, $1, $2, now(), 'test release', now())
         on conflict (id) do update set version = excluded.version, tag = excluded.tag",
    )
    .bind(&target)
    .bind(format!("v{target}"))
    .execute(pool)
    .await
    .unwrap();
    target
}

struct Hub {
    owner: TestClient,
    _dir: tempfile::TempDir,
}

impl Hub {
    // Новый роутер не наследует кеш статуса предыдущего процесса.
    async fn open(pool: &PgPool, receiver: &FakeUpdater) -> Self {
        let (mut deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        deps.release_check = Arc::new(
            Checker::new(
                pool.clone(),
                &UpdatesConfig::default(),
                DeploymentKind::Compose,
            )
            .with_api_base("http://127.0.0.1:0".into())
            .with_updater_socket(receiver.socket()),
        );
        Self {
            owner: TestClient::in_process(http::router(AppState::new(deps))).as_owner(),
            _dir: dir,
        }
    }

    async fn apply(&self, key: &str, version: &str) -> TestResponse {
        self.owner
            .send(
                Method::POST,
                APPLY,
                Some(key),
                Some(json!({"version": version})),
            )
            .await
    }

    async fn status(&self, receiver: &FakeUpdater) -> Value {
        let before = receiver.apply_requests();
        let response = self.owner.send(Method::GET, VIEW, None, None).await;
        assert_eq!(response.status, 200, "{:?}", response.body);
        let view = response.json::<Value>();
        assert_eq!(view["current"], CURRENT);
        assert_eq!(view["updater"]["available"], true);
        assert_eq!(receiver.apply_requests(), before, "status sent apply");
        view
    }
}

async fn receipt(pool: &PgPool, key: &str) -> Option<Value> {
    sqlx::query_scalar(
        "select response from idempotency_keys where owner_id = (select owner_id from installation)
         and key = $1 and operation = 'post_hub_release_apply'",
    )
    .bind(key)
    .fetch_optional(pool)
    .await
    .unwrap()
}

// Одинаковые цель и время у разных прогонов намеренны. Даже успешный результат
// обновлялки не меняет фактическую версию отвечающего хаба.
fn finished(receiver: &FakeUpdater, target: &str, id: &str, request: Option<&str>) {
    let mut run = updater::run("done", true);
    run["id"] = json!(id);
    run["from"] = json!(CURRENT);
    run["target"] = json!(target);
    run["request_id"] = json!(request);
    let mut status = updater::status(run);
    status["installed_version"] = json!(target);
    receiver.set_status(status);
}

async fn read_run(pool: &PgPool, receiver: &FakeUpdater, expected: &str) {
    let before = receiver.status_requests();
    let hub = Hub::open(pool, receiver).await;
    for _ in 0..2 {
        let view = hub.status(receiver).await;
        assert_eq!(view["updater"]["run"]["id"], expected);
        assert_eq!(view["updater"]["run"]["outcome"], "done");
    }
    assert!(receiver.status_requests() > before);
}

#[tokio::test]
async fn confirmed_key_replays_original_after_current_and_offer_change() {
    let pool = testkit::db().await;
    let receiver = FakeUpdater::start().await;
    let target = offer(&pool, 1).await;
    let hub = Hub::open(&pool, &receiver).await;
    assert_eq!(hub.status(&receiver).await["latest"]["version"], target);
    let first = hub.apply("original", &target).await;
    assert_eq!(first.status, 202, "{:?}", first.body);
    let id = first.json::<Value>()["run_id"].clone();
    assert_eq!(id, "run-1");
    let stored = receipt(&pool, "original").await.unwrap();
    assert_eq!(stored["run_id"], id);
    let duplicate = hub.apply("original", &target).await;
    assert_eq!(duplicate.status, 202, "{:?}", duplicate.body);
    assert_eq!(duplicate.json::<Value>()["run_id"], id);
    assert_eq!(receiver.apply_requests().len(), 1);
    drop(hub);

    finished(&receiver, &target, "unrelated", Some("another-request"));
    read_run(&pool, &receiver, "unrelated").await;
    let newer = offer(&pool, 2).await;
    let reopened = Hub::open(&pool, &receiver).await;
    let conflict = reopened.apply("original", &newer).await;
    assert_eq!(conflict.status, 409);
    assert_eq!(
        conflict.json::<Value>()["error"]["code"],
        "idempotency_conflict"
    );
    let replay = reopened.apply("original", &target).await;
    assert_eq!(replay.status, 202, "{:?}", replay.body);
    assert_eq!(replay.json::<Value>()["run_id"], id);
    assert_eq!(receipt(&pool, "original").await, Some(stored));
    assert_eq!(receiver.apply_requests().len(), 1);
    assert_eq!(receiver.run_count(), 1);
}

#[tokio::test]
async fn failed_run_binding_prevents_delivery_to_legacy_apply() {
    let pool = testkit::db().await;
    let receiver = FakeUpdater::start().await;
    let target = offer(&pool, 1).await;
    let hub = Hub::open(&pool, &receiver).await;
    assert_eq!(hub.status(&receiver).await["latest"]["version"], target);

    // Счётчики переживут откат. Сначала отказываем в записи самого ключа,
    // затем независимо — только в сохранении номера прогона. Ответ не обрываем.
    sqlx::raw_sql(
        "create sequence rejected_key;
         create sequence rejected_run;
         create function reject_binding() returns trigger language plpgsql as $$
         begin
           if new.key = 'reject-key' then
             perform nextval('rejected_key');
             raise exception 'key write failed';
           elsif new.key = 'reject-run' and new.response->>'run_id' is not null then
             perform nextval('rejected_run');
             raise exception 'run binding failed';
           end if;
           return new;
         end $$;
         create trigger reject_binding before insert or update on idempotency_keys
           for each row execute function reject_binding();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let denied = hub.apply("reject-key", &target).await;
    assert!(denied.status.is_server_error(), "{:?}", denied.body);
    assert!(
        sqlx::query_scalar::<_, bool>("select is_called from rejected_key")
            .fetch_one(&pool)
            .await
            .unwrap()
    );
    assert!(receipt(&pool, "reject-key").await.is_none());
    assert!(receiver.apply_requests().is_empty());

    let reply = hub.apply("reject-run", &target).await;
    let stored = receipt(&pool, "reject-run").await;
    assert!(
        sqlx::query_scalar::<_, bool>("select is_called from rejected_run")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "run binding fault was not reached"
    );
    assert!(stored.as_ref().is_none_or(|row| row["run_id"].is_null()));
    assert_eq!(
        (
            receiver.apply_requests().len(),
            receiver.run_count(),
            reply.status.is_success()
        ),
        (0, 0, false),
        "effect-capable legacy apply without a saved run: HTTP {} {:?}, stored {stored:?}",
        reply.status,
        reply.body
    );
}

async fn lose_response(pool: &PgPool, receiver: &FakeUpdater, target: &str) -> String {
    let hub = Hub::open(pool, receiver).await;
    assert_eq!(hub.status(receiver).await["latest"]["version"], target);
    assert!(receiver.apply_requests().is_empty());
    receiver.drop_response(true);
    let reply = hub.apply("lost", target).await;
    receiver.drop_response(false);
    let requests = receiver.apply_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(receiver.run_count(), 1);
    assert_eq!(requests[0]["version"], target);
    assert_eq!(requests[0]["hub_version"], CURRENT);
    let request = requests[0]["request_id"].as_str().unwrap();
    assert!(!request.is_empty());
    let stored = receipt(pool, "lost").await.unwrap();
    assert_eq!(stored["request_id"], request);
    assert_eq!(stored["version"], target);
    if reply.status == 202 {
        assert_eq!(stored["run_id"], "run-1");
        assert_eq!(reply.json::<Value>()["run_id"], stored["run_id"]);
    } else {
        assert_eq!(reply.status, 409, "{:?}", reply.body);
        assert_eq!(reply.json::<Value>()["error"]["code"], "unavailable");
    }
    request.to_owned()
}

#[tokio::test]
async fn witnessed_request_survives_lost_reply_and_replacement_of_current_run() {
    let pool = testkit::db().await;
    let receiver = FakeUpdater::start().await;
    let target = offer(&pool, 1).await;
    let request = lose_response(&pool, &receiver, &target).await;
    // В отличие от отказа running, есть прямое свидетельство приёма именно этой
    // заявки. На следующем чтении такой записи в текущем прогоне уже не будет.
    finished(&receiver, &target, "run-1", Some(&request));
    read_run(&pool, &receiver, "run-1").await;
    finished(&receiver, &target, "run-other", Some("another-request"));
    read_run(&pool, &receiver, "run-other").await;
    let newer = offer(&pool, 2).await;
    let reopened = Hub::open(&pool, &receiver).await;
    let conflict = reopened.apply("lost", &newer).await;
    assert_eq!(conflict.status, 409);
    assert_eq!(
        conflict.json::<Value>()["error"]["code"],
        "idempotency_conflict"
    );
    let replay = reopened.apply("lost", &target).await;
    let stored = receipt(&pool, "lost").await.unwrap();
    assert_eq!(receiver.apply_requests().len(), 1);
    assert_eq!(receiver.run_count(), 1);
    assert_eq!(replay.status, 202, "{:?}, stored {stored:?}", replay.body);
    assert_eq!(replay.json::<Value>()["run_id"], "run-1");
    assert_eq!(stored["run_id"], "run-1");
}

#[tokio::test]
async fn legacy_status_without_a_link_cannot_authorize_a_replacement() {
    let pool = testkit::db().await;
    let original = FakeUpdater::start().await;
    let target = offer(&pool, 1).await;
    let legacy = FakeUpdater::start().await;
    let initial = Hub::open(&pool, &original).await;
    assert_eq!(initial.status(&original).await["latest"]["version"], target);
    drop(initial);
    // Снимок 1.78.1 до записи ответа: первые 16 байт SHA-256 от байтов UUID,
    // двоеточия и ключа. Новая регистрация могла бы уже содержать полную связь.
    let hash = idempotency::request_hash("post_hub_release_apply", &json!({"version": target}));
    let request: String = sqlx::query_scalar(
        "insert into idempotency_keys(owner_id, key, operation, request_hash, response)
         select owner_id, 'lost', 'post_hub_release_apply', $1, jsonb_build_object(
           'version', $2::text, 'request_id',
           encode(substr(sha256(uuid_send(owner_id) || convert_to(':lost', 'UTF8')), 1, 16), 'hex'))
         from installation returning response->>'request_id'",
    )
    .bind(hash)
    .bind(&target)
    .fetch_one(&pool)
    .await
    .unwrap();
    let accepted = Client::new(original.socket())
        .apply(&target, CURRENT, &request)
        .await;
    assert_eq!(
        accepted,
        Ok(ApplyOutcome::Started {
            run_id: "run-1".into()
        })
    );
    assert_eq!(original.apply_requests().len(), 1);
    // Перезапущенная старая сторона потеряла индекс заявок. Сохранилась лишь
    // чужая запись той же версии. Повторный POST здесь уже не безвреден.
    finished(&legacy, &target, "unrelated", None);
    read_run(&pool, &legacy, "unrelated").await;
    let pending = receipt(&pool, "lost").await.unwrap();
    assert_eq!(pending["request_id"], request);
    assert!(pending["run_id"].is_null());
    let reopened = Hub::open(&pool, &legacy).await;
    let replay = reopened.apply("lost", &target).await;
    let stored = receipt(&pool, "lost").await.unwrap();
    assert_eq!(original.run_count(), 1);
    assert_eq!(
        (
            legacy.apply_requests().len(),
            legacy.run_count(),
            replay.status.as_u16()
        ),
        (0, 0, 409),
        "unknown legacy request was resubmitted: HTTP {} {:?}, stored {stored:?}",
        replay.status,
        replay.body
    );
    let error = replay.json::<Value>()["error"]["code"].clone();
    assert_ne!(error, "idempotency_conflict");
    assert_ne!(error, "not_latest");
    assert_eq!(stored["request_id"], request);
    assert!(stored["run_id"].is_null());
}
