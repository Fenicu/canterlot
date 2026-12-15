use crate::support::task7 as support;

use axum::http::Method;
use canterlot_hub::{
    activity,
    blocks::ExecutionRef,
    config::LimitsConfig,
    conversations, crunch,
    dispatcher::Dispatcher,
    limits::{self, DataConfidence, Observation, ObservationSource, Window},
    scheduler::Scheduler,
    session::Registry,
    testkit,
};
use canterlot_proto::worker::v1::{LimitReached, LimitWindow};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde_json::Value;
use std::time::Duration;
use support::Fixture;
use uuid::Uuid;

fn start() -> DateTime<Utc> {
    DateTime::from_timestamp_millis(Utc::now().timestamp_millis()).unwrap()
}
fn wire(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

async fn enter_reserve(f: &Fixture, weekly_reset: DateTime<Utc>, now: DateTime<Utc>) {
    let mut tx = f.pool.begin().await.unwrap();
    limits::record_observation_in_tx(
        &mut tx,
        f.seed.owner_id,
        &Observation {
            provider: "claude".into(),
            account: "owner".into(),
            window: Window::Weekly,
            used_permille: 960,
            resets_at: Some(weekly_reset),
            observed_at: now,
            source: ObservationSource::Session,
            data_confidence: DataConfidence::Exact,
            machine_id: f.seed.machine_id,
            execution_id: None,
        },
        now,
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let scheduler = Scheduler::new(f.pool.clone(), Dispatcher::channel().0, Default::default())
        .with_limits(Registry::new(Default::default()), LimitsConfig::default());
    scheduler.tick(now).await.unwrap();
}

async fn live(f: &Fixture, id: Uuid) -> Uuid {
    let execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
    )
    .bind(execution)
    .bind(id)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("update queue_state set hold_reasons='[]' where conversation_id=$1")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
    execution
}

pub(crate) async fn reserve_view(f: &Fixture) -> Value {
    f.get(&f.path("/spend-reserve")).await
}

pub(crate) async fn reserve_proof(f: &Fixture) -> Value {
    reserve_view(f).await["proof"].clone()
}

async fn spend_with(
    f: &Fixture,
    path: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (u16, Value) {
    let response = f.client.send(Method::POST, path, key, body).await;
    (
        response.status.as_u16(),
        serde_json::from_slice(&response.body).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn spend_reserve_endpoint_requires_shown_proof_and_is_idempotent() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let other = testkit::seed_conversation(&pool, f.seed.owner_id, f.seed.machine_id).await;
    let now = start();
    let weekly_reset = now + TimeDelta::days(2);
    enter_reserve(&f, weekly_reset, now).await;

    let view = reserve_view(&f).await;
    assert_eq!(view["state"], "ready");
    assert_eq!(view["details"]["subscription"], "claude");
    assert_eq!(view["details"]["account"], "owner");
    assert_eq!(view["details"]["effective_model"], "synthetic-small");
    assert_eq!(view["details"]["reserve_remaining_pct"], 5);
    assert_eq!(view["details"]["weekly_remaining_pct"], 4.0);
    assert_eq!(view["details"]["weekly_resets_at"], wire(weekly_reset));
    let proof = view["proof"].clone();
    assert_eq!(proof["conversation_id"], f.seed.conversation_id.to_string());

    // Старый клиент без доказательства и с пустым телом отвергается без побочных эффектов.
    let path = f.path("/spend-reserve");
    let bodyless = f
        .client
        .send(Method::POST, &path, Some("spend-bodyless"), None)
        .await;
    assert_eq!(bodyless.status, 400);
    assert_eq!(bodyless.json::<Value>()["error"]["code"], "invalid_request");
    let empty = f
        .client
        .send(
            Method::POST,
            &path,
            Some("spend-empty"),
            Some(Value::Object(Default::default())),
        )
        .await;
    assert_eq!(empty.status, 400);
    assert_eq!(empty.json::<Value>()["error"]["code"], "invalid_request");
    let no_key = f
        .client
        .send(Method::POST, &path, None, Some(proof.clone()))
        .await;
    assert_eq!(no_key.status, 400);
    let untouched = f.get(&f.path("")).await;
    assert_eq!(untouched["crunch"]["reserve_override_until"], Value::Null);
    assert!(
        untouched["holds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["reason"] == "weekly_reserve")
    );

    let first = f
        .client
        .send(Method::POST, &path, Some("spend-a"), Some(proof.clone()))
        .await;
    assert_eq!(first.status, 200);
    assert_eq!(first.json::<Value>(), "continued");
    let replay = f
        .client
        .send(Method::POST, &path, Some("spend-a"), Some(proof.clone()))
        .await;
    assert_eq!(replay.status, 200);
    assert_eq!(replay.body, first.body);
    let keys: i64 = sqlx::query_scalar("select count(*) from idempotency_keys where key='spend-a'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(keys, 1);
    let events: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='crunch_changed'",
    )
    .bind(f.seed.conversation_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(events, 1, "replay must not apply the spend twice");
    // Другой ключ с тем же старым доказательством после снятого удержания — устаревшее действие.
    let stale = f
        .client
        .send(Method::POST, &path, Some("spend-b"), Some(proof.clone()))
        .await;
    assert_eq!(stale.status, 409);
    assert_eq!(stale.json::<Value>()["error"]["code"], "invalid_state");
    let conflict = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{other}/spend-reserve"),
            Some("spend-a"),
            Some(proof.clone()),
        )
        .await;
    assert_eq!(conflict.status, 409);
    assert_eq!(
        conflict.json::<Value>()["error"]["code"],
        "idempotency_conflict"
    );
    let foreign = testkit::seed(&pool).await;
    let missing = f
        .client
        .send(
            Method::POST,
            &format!(
                "/api/v1/conversations/{}/spend-reserve",
                foreign.conversation_id
            ),
            Some("spend-foreign"),
            Some(proof.clone()),
        )
        .await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.json::<Value>()["error"]["code"], "not_found");
    let unknown = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{}/spend-reserve", Uuid::now_v7()),
            Some("spend-unknown"),
            Some(proof),
        )
        .await;
    assert_eq!(unknown.status, 404);
    let (a, b) = (unknown.json::<Value>(), missing.json::<Value>());
    assert_eq!(a["error"]["code"], b["error"]["code"]);
    assert_eq!(a["error"]["message"], b["error"]["message"]);
    let detail = f.get(&f.path("")).await;
    assert_eq!(
        detail["crunch"]["reserve_override_until"],
        wire(weekly_reset)
    );
    assert!(
        detail["holds"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h["reason"] != "weekly_reserve")
    );
    let other_detail = f.get(&format!("/api/v1/conversations/{other}")).await;
    assert!(
        other_detail["holds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["reason"] == "weekly_reserve")
    );
    let after = reserve_view(&f).await;
    assert_eq!(after["state"], "not_held");
    assert_eq!(after["proof"], Value::Null);
}

async fn legacy_active_reserve(f: &Fixture, reset: DateTime<Utc>) -> DateTime<Utc> {
    let now = start();
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('claude','owner',960,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=clock_timestamp()",
    )
    .bind(reset)
    .bind(now)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(f.seed.conversation_id)
        .bind(serde_json::json!([{
            "reason": "weekly_reserve",
            "provider": "claude",
            "account": "owner",
            "resets_at": wire(reset)
        }]))
        .execute(&f.pool)
        .await
        .unwrap();
    now
}

#[tokio::test]
async fn reserve_get_is_read_only_and_legacy_preparation_spends_nothing() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let reset = start() + TimeDelta::days(2);
    legacy_active_reserve(&f, reset).await;
    let view = reserve_view(&f).await;
    assert_eq!(view["state"], "prepare_required");
    assert_eq!(view["proof"], Value::Null);
    assert_eq!(view["details"]["subscription"], "claude");
    assert_eq!(view["details"]["weekly_resets_at"], wire(reset));
    let episodes: i64 = sqlx::query_scalar("select count(*) from quota_episodes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(episodes, 0, "GET must not create an episode");
    let path = f.path("/spend-reserve/prepare");
    let no_key = f.client.send(Method::POST, &path, None, None).await;
    assert_eq!(no_key.status, 400);
    let prepared = f
        .client
        .send(Method::POST, &path, Some("prepare-a"), None)
        .await;
    assert_eq!(prepared.status, 200);
    let view: Value = prepared.json();
    assert_eq!(view["state"], "ready");
    assert!(view["proof"]["episode_id"].is_string());
    let grants: i64 = sqlx::query_scalar("select count(*) from quota_reserve_grants")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(grants, 0, "preparation must not grant reserve");
    let override_until: Option<DateTime<Utc>> =
        sqlx::query_scalar("select reserve_override_until from conversations where id=$1")
            .bind(f.seed.conversation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(override_until.is_none());
    let replay = f
        .client
        .send(Method::POST, &path, Some("prepare-a"), None)
        .await;
    assert_eq!(replay.status, 200);
    assert_eq!(replay.body, prepared.body);
    let outcome = f
        .client
        .send(
            Method::POST,
            &f.path("/spend-reserve"),
            Some("spend-prepared"),
            Some(view["proof"].clone()),
        )
        .await;
    assert_eq!(outcome.status, 200);
    assert_eq!(outcome.json::<Value>(), "continued");
    let active_grants: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants where conversation_id=$1 and revoked_at is null",
    )
    .bind(f.seed.conversation_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(active_grants, 1);
}

#[tokio::test]
async fn stale_displayed_proof_is_rejected_after_threshold_model_and_aba_changes() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let sibling = testkit::seed_conversation(&pool, f.seed.owner_id, f.seed.machine_id).await;
    sqlx::query("update conversations set model='synthetic-small' where id=$1")
        .bind(sibling)
        .execute(&pool)
        .await
        .unwrap();
    let now = start();
    let reset = now + TimeDelta::days(2);
    enter_reserve(&f, reset, now).await;

    let old_proof = reserve_proof(&f).await;
    let saved = f
        .client
        .send(
            Method::PUT,
            "/api/v1/limit-settings",
            Some("threshold-stale"),
            Some(serde_json::json!({"settings":{"warn_remaining_pct":20,"danger_remaining_pct":5,"reserve_remaining_pct":4}})),
        )
        .await;
    assert_eq!(saved.status, 200);
    let stale = f
        .client
        .send(
            Method::POST,
            &f.path("/spend-reserve"),
            Some("spend-old-threshold"),
            Some(old_proof.clone()),
        )
        .await;
    assert_eq!(stale.status, 409);
    assert_eq!(stale.json::<Value>()["error"]["code"], "invalid_state");
    let grants: i64 = sqlx::query_scalar("select count(*) from quota_reserve_grants")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(grants, 0);
    let fresh_proof = reserve_proof(&f).await;
    assert_ne!(
        old_proof["hold_generation"], fresh_proof["hold_generation"],
        "threshold change rotates the shown proof"
    );

    // Смена модели и возврат A→B→A оставляют показанное доказательство устаревшим.
    let before_aba = reserve_proof(&f).await;
    for model in ["synthetic-large", "synthetic-small"] {
        conversations::change_settings(
            &pool,
            f.seed.owner_id,
            f.seed.conversation_id,
            model,
            conversations::SettingsPatch {
                model: Some(model.into()),
                ..Default::default()
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }
    let aba = f
        .client
        .send(
            Method::POST,
            &f.path("/spend-reserve"),
            Some("spend-aba"),
            Some(before_aba.clone()),
        )
        .await;
    assert_eq!(aba.status, 409);
    assert_eq!(aba.json::<Value>()["error"]["code"], "invalid_state");
    let after_aba = reserve_proof(&f).await;
    assert_ne!(
        before_aba["conversation_generation"],
        after_aba["conversation_generation"]
    );
    let success = f
        .client
        .send(
            Method::POST,
            &f.path("/spend-reserve"),
            Some("spend-fresh"),
            Some(after_aba),
        )
        .await;
    assert_eq!(success.status, 200);
    assert_eq!(success.json::<Value>(), "continued");
    assert!(
        reserve_view(&f).await["proof"].is_null(),
        "spent hold is no longer offered"
    );
}

#[tokio::test]
async fn reserve_spend_rejects_wrong_target_full_quota_expiry_and_expired_episode() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let other = testkit::seed_conversation(&pool, f.seed.owner_id, f.seed.machine_id).await;
    let now = start();
    let reset = now + TimeDelta::days(2);
    enter_reserve(&f, reset, now).await;
    let proof = reserve_proof(&f).await;

    let wrong = spend_with(
        &f,
        &format!("/api/v1/conversations/{other}/spend-reserve"),
        Some("spend-wrong-id"),
        Some(proof.clone()),
    )
    .await;
    assert_eq!(wrong.0, 409);
    assert_eq!(wrong.1["error"]["code"], "invalid_state");
    let foreign = testkit::seed(&pool).await;
    let foreign_response = spend_with(
        &f,
        &format!(
            "/api/v1/conversations/{}/spend-reserve",
            foreign.conversation_id
        ),
        Some("spend-foreign-owner"),
        Some(proof.clone()),
    )
    .await;
    assert_eq!(foreign_response.0, 404);
    assert_eq!(foreign_response.1["error"]["code"], "not_found");

    // Полное исчерпание недельной квоты не обходится ручным расходом резерва.
    sqlx::query(
        "update provider_limits set weekly_used_permille=1000
          where provider='claude' and account='owner'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let full = spend_with(
        &f,
        &f.path("/spend-reserve"),
        Some("spend-full"),
        Some(proof.clone()),
    )
    .await;
    assert_eq!(full.0, 409);
    assert_eq!(full.1["error"]["code"], "invalid_state");
    let grants: i64 = sqlx::query_scalar("select count(*) from quota_reserve_grants")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(grants, 0);

    sqlx::query(
        "update provider_limits set weekly_used_permille=960 where provider='claude' and account='owner'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let past = Utc::now() - TimeDelta::minutes(1);
    sqlx::query(
        "update provider_limits
            set weekly_resets_at=$1, weekly_reserve_resets_at=$1
          where provider='claude' and account='owner'",
    )
    .bind(past)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "update quota_episodes set resets_at=$1
          where owner_id=$2 and kind='weekly_reserve' and state='active'",
    )
    .bind(past)
    .bind(f.seed.owner_id)
    .execute(&pool)
    .await
    .unwrap();
    let expired = spend_with(
        &f,
        &f.path("/spend-reserve"),
        Some("spend-expired"),
        Some(proof),
    )
    .await;
    assert_eq!(expired.0, 409);
    assert_eq!(expired.1["error"]["code"], "invalid_state");
    let grants: i64 = sqlx::query_scalar("select count(*) from quota_reserve_grants")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(grants, 0);
    let override_until: Option<DateTime<Utc>> =
        sqlx::query_scalar("select reserve_override_until from conversations where id=$1")
            .bind(f.seed.conversation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(override_until.is_none());
}

#[tokio::test]
async fn reserve_lost_response_replays_and_siblings_keep_their_own_proof() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let sibling = testkit::seed_conversation(&pool, f.seed.owner_id, f.seed.machine_id).await;
    sqlx::query("update conversations set model='synthetic-small' where id=$1")
        .bind(sibling)
        .execute(&pool)
        .await
        .unwrap();
    let now = start();
    let reset = now + TimeDelta::days(2);
    enter_reserve(&f, reset, now).await;
    let proof = reserve_proof(&f).await;
    let sibling_proof = {
        let mut conn = pool.acquire().await.unwrap();
        let proof = crunch::reserve_hold_proof_in_tx(&mut conn, f.seed.owner_id, sibling)
            .await
            .unwrap()
            .expect("sibling proof");
        serde_json::to_value(proof).unwrap()
    };
    assert_eq!(proof["episode_id"], sibling_proof["episode_id"]);
    let first = f
        .client
        .send(
            Method::POST,
            &f.path("/spend-reserve"),
            Some("spend-lost"),
            Some(proof.clone()),
        )
        .await;
    assert_eq!(first.status, 200);
    assert_eq!(first.json::<Value>(), "continued");
    let mut replay_proof = proof.clone();
    replay_proof["pending"] = serde_json::Value::Bool(!proof["pending"].as_bool().unwrap_or(false));
    let replay = f
        .client
        .send(
            Method::POST,
            &f.path("/spend-reserve"),
            Some("spend-lost"),
            Some(replay_proof),
        )
        .await;
    assert_eq!(replay.status, 200);
    assert_eq!(
        replay.body, first.body,
        "pending is informational for the key"
    );
    let mut changed = proof.clone();
    changed["episode_id"] = serde_json::json!(Uuid::now_v7());
    let conflict = f
        .client
        .send(
            Method::POST,
            &f.path("/spend-reserve"),
            Some("spend-lost"),
            Some(changed),
        )
        .await;
    assert_eq!(conflict.status, 409);
    assert_eq!(
        conflict.json::<Value>()["error"]["code"],
        "idempotency_conflict"
    );
    let grants: i64 =
        sqlx::query_scalar("select count(*) from quota_reserve_grants where revoked_at is null")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(grants, 1);
    let events: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='crunch_changed'",
    )
    .bind(f.seed.conversation_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(events, 1);
    // Соседняя сессия сохраняет своё удержание и доказательство общего эпизода.
    let sibling_view = f
        .get(&format!("/api/v1/conversations/{sibling}/spend-reserve"))
        .await;
    assert_eq!(sibling_view["state"], "ready");
    assert_eq!(sibling_view["proof"]["episode_id"], proof["episode_id"]);
    let sibling_spent = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{sibling}/spend-reserve"),
            Some("spend-sibling"),
            Some(sibling_proof),
        )
        .await;
    assert_eq!(sibling_spent.status, 200);
    assert_eq!(sibling_spent.json::<Value>(), "continued");
    let grants: i64 =
        sqlx::query_scalar("select count(*) from quota_reserve_grants where revoked_at is null")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(grants, 2);
}

#[tokio::test]
async fn limits_endpoint_exposes_reserve_state_and_holds() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let id = f.seed.conversation_id;
    sqlx::query("update conversations set crunch_enabled=true where id=$1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let execution = live(&f, id).await;
    let now = start();
    let weekly_reset = now + TimeDelta::days(2);
    enter_reserve(&f, weekly_reset, now).await;
    let reset = now + TimeDelta::hours(1);
    let mut tx = pool.begin().await.unwrap();
    limits::on_limit_reached_in_tx(
        &mut tx,
        f.seed.owner_id,
        &ExecutionRef {
            execution_id: execution,
            conversation_id: id,
            machine_id: f.seed.machine_id,
        },
        &LimitReached {
            execution_id: execution.to_string(),
            provider: "claude".into(),
            window: LimitWindow::FiveHour as i32,
            resets_at_ms: reset.timestamp_millis() as u64,
            input_command_id: String::new(),
            account: String::new(),
            ..Default::default()
        },
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    activity::refresh(
        &pool,
        id,
        Utc::now(),
        &activity::Thresholds {
            stalled_generating: Duration::from_secs(300),
            stalled_tool: Duration::from_secs(1800),
            hung_generating: Duration::from_secs(600),
            hung_rescue: canterlot_hub::config::HungRescue::Auto,
            idle_quiet: Duration::from_secs(5),
            idle_background_max: std::time::Duration::from_secs(15 * 60),
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let current = f.get("/api/v1/limits").await;
    let claude = current
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider"] == "claude")
        .unwrap();
    assert_eq!(claude["weekly_reserve_active"], true);
    assert_eq!(claude["weekly_reserve_resets_at"], wire(weekly_reset));
    assert_eq!(claude["weekly"]["used_permille"], 960);
    let list = f.get("/api/v1/conversations").await;
    let item = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == id.to_string())
        .unwrap();
    let holds = item["queue"]["hold_reasons"].as_array().unwrap();
    assert!(holds.contains(&serde_json::json!({"reason":"weekly_reserve","provider":"claude","resets_at":wire(weekly_reset)})));
    assert!(holds.contains(&serde_json::json!({"reason":"quota_exhausted","provider":"claude","window":"five_hour","wake_at":wire(reset)})));
    assert_eq!(item["activity"]["state"], "quota_paused");
    let detail = f.get(&f.path("")).await;
    assert_eq!(detail["crunch"]["resume_pending"], true);
    let reasons: Vec<&str> = detail["holds"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["reason"].as_str())
        .collect();
    assert!(reasons.contains(&"weekly_reserve"), "{reasons:?}");
    assert!(reasons.contains(&"quota_exhausted"), "{reasons:?}");
    let snapshot = f.get("/api/v1/snapshot/conversations").await;
    let limits = snapshot["data"]["limits"].as_array().unwrap();
    assert_eq!(limits[0]["weekly_reserve_resets_at"], wire(weekly_reset));
}
