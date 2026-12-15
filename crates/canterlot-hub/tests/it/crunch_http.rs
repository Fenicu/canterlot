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
use serde_json::{Value, json};
use std::time::Duration;
use support::Fixture;
use uuid::Uuid;

async fn fixture_anchor(f: &Fixture) -> DateTime<Utc> {
    let at: DateTime<Utc> = sqlx::query_scalar("select created_at from conversations where id=$1")
        .bind(f.seed.conversation_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    DateTime::from_timestamp_millis(at.timestamp_millis()).unwrap()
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

async fn set_queue_reasons(pool: &sqlx::PgPool, conversation: Uuid, holds: Value, pauses: Value) {
    sqlx::query(
        "update queue_state set hold_reasons=$2, pause_reasons=$3 where conversation_id=$1",
    )
    .bind(conversation)
    .bind(holds)
    .bind(pauses)
    .execute(pool)
    .await
    .unwrap();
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
    let now = fixture_anchor(&f).await;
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

async fn legacy_active_reserve(
    f: &Fixture,
    reset: DateTime<Utc>,
    now: DateTime<Utc>,
) -> DateTime<Utc> {
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('claude','owner',960,$1,$2,true,$1,$2)
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=excluded.updated_at",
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
    let now = fixture_anchor(&f).await;
    let reset = now + TimeDelta::days(2);
    legacy_active_reserve(&f, reset, now).await;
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
    let now = fixture_anchor(&f).await;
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
    let now = fixture_anchor(&f).await;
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
    let past = now - TimeDelta::minutes(1);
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
    let now = fixture_anchor(&f).await;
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
    let now = fixture_anchor(&f).await;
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
        now,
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

#[tokio::test]
async fn reserve_view_hides_non_actionable_states_and_rejects_text_only_full_holds() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let now = fixture_anchor(&f).await;
    let reset = now + TimeDelta::days(2);
    let wake_at = now + TimeDelta::hours(1);
    let wire_reset = wire(reset);
    enter_reserve(&f, reset, now).await;
    let ready = reserve_view(&f).await;
    assert_eq!(ready["state"], "ready");
    let proof = ready["proof"].clone();

    let weekly_hold = json!([{
        "reason": "weekly_reserve",
        "provider": "claude",
        "account": "owner",
        "resets_at": wire_reset,
    }]);
    let quota_hold = json!({
        "reason": "quota_exhausted",
        "provider": "claude",
        "account": "owner",
        "window": "five_hour",
        "wake_at": wire(wake_at),
    });
    let mut both_holds = weekly_hold.clone();
    both_holds.as_array_mut().unwrap().push(quota_hold);
    let path = f.path("/spend-reserve");

    // Численное полное исчерпание не даёт готового доказательства и не тратит резерв.
    sqlx::query(
        "update provider_limits set weekly_used_permille=1000
          where provider='claude' and account='owner'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let full_view = reserve_view(&f).await;
    assert_eq!(full_view["state"], "not_held");
    assert!(full_view["proof"].is_null());
    let full = f
        .client
        .send(
            Method::POST,
            &path,
            Some("spend-numeric-full"),
            Some(proof.clone()),
        )
        .await;
    assert_eq!(full.status, 409);
    assert_eq!(full.json::<Value>()["error"]["code"], "invalid_state");
    let grants: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants where conversation_id=$1 and revoked_at is null",
    )
    .bind(f.seed.conversation_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(grants, 0);
    sqlx::query(
        "update provider_limits set weekly_used_permille=960
          where provider='claude' and account='owner'",
    )
    .execute(&pool)
    .await
    .unwrap();

    // Текстовое удержание лимита той же пары закрывает ручной расход без чисел.
    set_queue_reasons(&pool, f.seed.conversation_id, both_holds.clone(), json!([])).await;
    let held_view = reserve_view(&f).await;
    assert_eq!(held_view["state"], "not_held");
    assert!(held_view["proof"].is_null());
    let held = f
        .client
        .send(
            Method::POST,
            &path,
            Some("spend-local-hold"),
            Some(proof.clone()),
        )
        .await;
    assert_eq!(held.status, 409);
    assert_eq!(held.json::<Value>()["error"]["code"], "invalid_state");

    // Локальная пауза той же пары (например, текстовый факт Pi) тоже не обходится.
    let matching_pause = json!([{
        "reason": "limit_reached",
        "provider": "claude",
        "account": "owner",
        "window": "five_hour",
        "resets_at": wire(wake_at),
        "unmetered": false,
    }]);
    set_queue_reasons(
        &pool,
        f.seed.conversation_id,
        weekly_hold.clone(),
        matching_pause,
    )
    .await;
    assert_eq!(reserve_view(&f).await["state"], "not_held");
    let paused = f
        .client
        .send(
            Method::POST,
            &path,
            Some("spend-local-pause"),
            Some(proof.clone()),
        )
        .await;
    assert_eq!(paused.status, 409);
    assert_eq!(paused.json::<Value>()["error"]["code"], "invalid_state");

    // Чужое удержание у соседа и чужая пара/разрешение не инвалидируют этот расход.
    let sibling = testkit::seed_conversation(&pool, f.seed.owner_id, f.seed.machine_id).await;
    sqlx::query("update conversations set model='synthetic-small' where id=$1")
        .bind(sibling)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "update queue_state set hold_reasons=$2, pause_reasons='[]' where conversation_id=$1",
    )
    .bind(sibling)
    .bind(both_holds.clone())
    .execute(&pool)
    .await
    .unwrap();
    set_queue_reasons(
        &pool,
        f.seed.conversation_id,
        weekly_hold.clone(),
        json!([{
            "reason": "limit_reached",
            "provider": "codex",
            "account": "owner",
            "window": "five_hour",
            "resets_at": wire(wake_at),
            "unmetered": false,
        }]),
    )
    .await;
    let codex_episode = Uuid::now_v7();
    sqlx::query(
        "insert into quota_episodes(id,owner_id,subscription,account,kind,window_kind,
                                    resets_at,config_generation,state,opened_at)
         values($1,$2,'codex','owner','weekly_reserve','weekly',$3,0,'active',$4)",
    )
    .bind(codex_episode)
    .bind(f.seed.owner_id)
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    let codex_grant = Uuid::now_v7();
    sqlx::query(
        "insert into quota_reserve_grants
           (id,owner_id,conversation_id,subscription,account,window_kind,episode_id,
            binding_machine_id,binding_harness,binding_group_kind,binding_provider_group,
            binding_physical_account,binding_generation,override_revision,config_generation,
            conversation_generation,hold_generation,granted_at,expires_at)
         values($1,$2,$3,'codex','owner','weekly',$4,$5,'synthetic','native','',
                'owner',0,null,0,0,0,$6,$7)",
    )
    .bind(codex_grant)
    .bind(f.seed.owner_id)
    .bind(f.seed.conversation_id)
    .bind(codex_episode)
    .bind(f.seed.machine_id)
    .bind(now)
    .bind(reset)
    .execute(&pool)
    .await
    .unwrap();
    let unaffected = reserve_view(&f).await;
    assert_eq!(unaffected["state"], "ready");
    assert_eq!(unaffected["proof"]["episode_id"], proof["episode_id"]);
    let spent = f
        .client
        .send(
            Method::POST,
            &path,
            Some("spend-unaffected"),
            Some(proof.clone()),
        )
        .await;
    assert_eq!(spent.status, 200);
    assert_eq!(spent.json::<Value>(), "continued");
    let revoked: Option<DateTime<Utc>> =
        sqlx::query_scalar("select revoked_at from quota_reserve_grants where id=$1")
            .bind(codex_grant)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        revoked.is_none(),
        "unrelated pair grant must stay untouched"
    );
}

#[tokio::test]
async fn reserve_view_rejects_inactive_expired_and_mismatched_episode_and_prepare_rotates() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let now = fixture_anchor(&f).await;
    let reset = now + TimeDelta::days(2);
    let past = now - TimeDelta::minutes(1);
    enter_reserve(&f, reset, now).await;
    let ready = reserve_view(&f).await;
    assert_eq!(ready["state"], "ready");
    let old_episode = ready["proof"]["episode_id"].as_str().unwrap().to_owned();
    let old_proof = ready["proof"].clone();
    let path = f.path("/spend-reserve");

    // Неактивный резерв не действие.
    sqlx::query(
        "update provider_limits set weekly_reserve_active=false
          where provider='claude' and account='owner'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let view = reserve_view(&f).await;
    assert_eq!(view["state"], "not_held");
    assert!(view["proof"].is_null());
    let rejected = f
        .client
        .send(
            Method::POST,
            &path,
            Some("spend-inactive"),
            Some(old_proof.clone()),
        )
        .await;
    assert_eq!(rejected.status, 409);
    assert_eq!(rejected.json::<Value>()["error"]["code"], "invalid_state");
    sqlx::query(
        "update provider_limits set weekly_reserve_active=true
          where provider='claude' and account='owner'",
    )
    .execute(&pool)
    .await
    .unwrap();

    // Истёкший срок окна не даёт готового доказательства.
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
    let view = reserve_view(&f).await;
    assert_eq!(view["state"], "not_held");
    assert!(view["proof"].is_null());
    let rejected = f
        .client
        .send(
            Method::POST,
            &path,
            Some("spend-expired-view"),
            Some(old_proof.clone()),
        )
        .await;
    assert_eq!(rejected.status, 409);
    assert_eq!(rejected.json::<Value>()["error"]["code"], "invalid_state");
    sqlx::query(
        "update provider_limits
            set weekly_resets_at=$1, weekly_reserve_resets_at=$1
          where provider='claude' and account='owner'",
    )
    .bind(reset)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "update quota_episodes set resets_at=$1
          where owner_id=$2 and kind='weekly_reserve' and state='active'",
    )
    .bind(reset)
    .bind(f.seed.owner_id)
    .execute(&pool)
    .await
    .unwrap();

    // Новое наблюдённое окно расходится с действующим эпизодом: только явная подготовка.
    let new_reset = reset + TimeDelta::days(7);
    sqlx::query(
        "update provider_limits
            set weekly_resets_at=$1, weekly_observed_at=$2
          where provider='claude' and account='owner'",
    )
    .bind(new_reset)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    let view = reserve_view(&f).await;
    assert_eq!(view["state"], "prepare_required");
    assert!(view["proof"].is_null());
    let rejected = f
        .client
        .send(
            Method::POST,
            &path,
            Some("spend-mismatch"),
            Some(old_proof.clone()),
        )
        .await;
    assert_eq!(rejected.status, 409);
    assert_eq!(rejected.json::<Value>()["error"]["code"], "invalid_state");
    let grants: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants where conversation_id=$1 and revoked_at is null",
    )
    .bind(f.seed.conversation_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(grants, 0);
    let prepare_path = f.path("/spend-reserve/prepare");
    let prepared = f
        .client
        .send(Method::POST, &prepare_path, Some("prepare-window"), None)
        .await;
    assert_eq!(prepared.status, 200);
    let prepared_view: Value = prepared.json();
    assert_eq!(prepared_view["state"], "ready");
    let new_episode = prepared_view["proof"]["episode_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(new_episode, old_episode);
    let grants: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants where conversation_id=$1 and revoked_at is null",
    )
    .bind(f.seed.conversation_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(grants, 0, "preparation must not grant reserve");
    let replay = f
        .client
        .send(Method::POST, &prepare_path, Some("prepare-window"), None)
        .await;
    assert_eq!(replay.status, 200);
    assert_eq!(replay.body, prepared.body);
    assert_eq!(reserve_view(&f).await["state"], "ready");

    // Точный повтор удачного расхода остаётся прежним и после истечения окна.
    let proof = reserve_view(&f).await["proof"].clone();
    let spent = f
        .client
        .send(
            Method::POST,
            &path,
            Some("spend-replay-expire"),
            Some(proof.clone()),
        )
        .await;
    assert_eq!(spent.status, 200);
    assert_eq!(spent.json::<Value>(), "continued");
    sqlx::query(
        "update provider_limits
            set weekly_reserve_active=false, weekly_resets_at=$1, weekly_reserve_resets_at=$1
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
    let replay = f
        .client
        .send(
            Method::POST,
            &path,
            Some("spend-replay-expire"),
            Some(proof.clone()),
        )
        .await;
    assert_eq!(replay.status, 200);
    assert_eq!(replay.body, spent.body);
    let stale = f
        .client
        .send(Method::POST, &path, Some("spend-after-expire"), Some(proof))
        .await;
    assert_eq!(stale.status, 409);
    assert_eq!(stale.json::<Value>()["error"]["code"], "invalid_state");
}

#[tokio::test]
async fn fable_full_window_does_not_hide_other_model_reserve_proof() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let fable = testkit::seed_conversation(&pool, f.seed.owner_id, f.seed.machine_id).await;
    sqlx::query("update conversations set model='claude-opus-4-8' where id=$1")
        .bind(f.seed.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update conversations set model='claude-fable-5' where id=$1")
        .bind(fable)
        .execute(&pool)
        .await
        .unwrap();
    let now = fixture_anchor(&f).await;
    let reset = now + TimeDelta::days(2);
    enter_reserve(&f, reset, now).await;

    let fable_path = format!("/api/v1/conversations/{fable}/spend-reserve");
    let fable_view = f.get(&fable_path).await;
    assert_eq!(fable_view["state"], "ready");
    let fable_proof = fable_view["proof"].clone();
    let opus_view = reserve_view(&f).await;
    assert_eq!(opus_view["state"], "ready");
    let opus_proof = opus_view["proof"].clone();

    // Полно только окно Fable: оно не относится к Opus на той же паре.
    sqlx::query(
        "update provider_limits
            set weekly_fable_used_permille=1000, weekly_fable_resets_at=$1,
                weekly_fable_observed_at=$2
          where provider='claude' and account='owner'",
    )
    .bind(reset)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();

    let opus_view = reserve_view(&f).await;
    assert_eq!(opus_view["state"], "ready");
    assert_eq!(opus_view["proof"], opus_proof);
    let spent = spend_with(
        &f,
        &f.path("/spend-reserve"),
        Some("spend-opus-while-fable-full"),
        Some(opus_proof),
    )
    .await;
    assert_eq!(spent.0, 200);
    assert_eq!(spent.1, serde_json::json!("continued"));

    let fable_view = f.get(&fable_path).await;
    assert_eq!(fable_view["state"], "not_held");
    assert!(fable_view["proof"].is_null());
    let refused = spend_with(
        &f,
        &fable_path,
        Some("spend-fable-while-full"),
        Some(fable_proof),
    )
    .await;
    assert_eq!(refused.0, 409);
    assert_eq!(refused.1["error"]["code"], "invalid_state");
    let grants: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants where conversation_id=$1 and revoked_at is null",
    )
    .bind(fable)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(grants, 0);
}
