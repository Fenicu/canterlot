//! Регрессии #310: старая модель без модели в нативной привязке и сохранение
//! проверенного старого удержания Pi/Kimi при сохранении той же пары.

use super::*;

use crate::support::task7 as support;
use axum::http::{Method, StatusCode};
use canterlot_hub::machine_info;
use canterlot_proto::worker::v1::{HarnessInfo, MachineReport, ModelInfo};

fn harness_info(name: &str, provider: &str, account: &str, models: &[&str]) -> HarnessInfo {
    HarnessInfo {
        harness: name.into(),
        provider: provider.into(),
        title: name.into(),
        account: account.into(),
        models: models
            .iter()
            .map(|id| ModelInfo {
                id: (*id).into(),
                title: (*id).into(),
                efforts: vec!["low".into(), "high".into()],
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

async fn report_harnesses(pool: &PgPool, owner: Uuid, machine: Uuid, harnesses: Vec<HarnessInfo>) {
    let report = MachineReport {
        worker_version: "test".into(),
        allowed_roots: vec!["/tmp".into()],
        containment: "process_group".into(),
        os: "linux".into(),
        max_attachment_bytes: canterlot_proto::limits::MAX_ATTACHMENT_BYTES,
        max_attachments_per_input: canterlot_proto::limits::MAX_ATTACHMENTS_PER_INPUT as u32,
        harnesses,
        ..Default::default()
    };
    machine_info::apply_report(pool, owner, machine, &report, Uuid::now_v7())
        .await
        .unwrap();
}

async fn send_json(
    f: &support::Fixture,
    method: Method,
    path: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let response = f.client.send(method, path, key, body).await;
    let value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    (response.status, value)
}

async fn persisted_anchor(pool: &PgPool, conversation: Uuid) -> DateTime<Utc> {
    let at: DateTime<Utc> = sqlx::query_scalar("select created_at from conversations where id=$1")
        .bind(conversation)
        .fetch_one(pool)
        .await
        .unwrap();
    DateTime::from_timestamp_millis(at.timestamp_millis()).unwrap()
}

fn wire(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn native_key(machine: Uuid, harness: &str) -> Value {
    json!({
        "machine_id": machine,
        "harness": harness,
        "group": {"kind": "native"},
    })
}

fn prefix_key(machine: Uuid, harness: &str, prefix: &str) -> Value {
    json!({
        "machine_id": machine,
        "harness": harness,
        "group": {"kind": "prefix", "prefix": prefix},
    })
}

fn pair_action(subscription: &str, account: &str) -> Value {
    json!({"kind": "pair", "subscription": subscription, "account": account})
}

async fn setup_native_legacy(f: &support::Fixture) -> (Uuid, DateTime<Utc>, DateTime<Utc>) {
    let conv = f.seed.conversation_id;
    sqlx::query(
        "update conversations
            set harness='synthetic', model='', effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(conv)
    .execute(&f.pool)
    .await
    .unwrap();
    report_harnesses(
        &f.pool,
        f.seed.owner_id,
        f.seed.machine_id,
        vec![harness_info(
            "synthetic",
            "claude",
            "owner",
            &["synthetic-small"],
        )],
    )
    .await;
    let anchor = persisted_anchor(&f.pool, conv).await;
    let reset = anchor + TimeDelta::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at)
         values('claude','owner',960,$1,$2,true,$1)
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1",
    )
    .bind(reset)
    .bind(anchor)
    .execute(&f.pool)
    .await
    .unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        f.seed.owner_id,
        "claude",
        "owner",
        &LimitsConfig::default(),
        anchor,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(has_weekly(&holds(&f.pool, conv).await, "claude"));
    (conv, anchor, reset)
}

/// Старый однопровайдерный разговор без модели участвует в ручной нативной
/// привязке, а A→B→A меняет поколение разговора: старое доказательство не
/// действует, новое подтверждение продолжает работу.
#[tokio::test]
async fn legacy_native_binding_rotates_proofs_and_preserves_hold() {
    let pool = canterlot_hub::testkit::db().await;
    let f = support::Fixture::new(pool.clone()).await;
    let (conv, _anchor, _reset) = setup_native_legacy(&f).await;
    let key = native_key(f.seed.machine_id, "synthetic");
    let action = pair_action("claude", "owner");

    let (status, _view) = send_json(&f, Method::GET, "/api/v1/limit-sources", None, None).await;
    assert_eq!(status, 200);
    let reserve_path = format!("/api/v1/conversations/{conv}/spend-reserve");
    let (status, ready) = send_json(&f, Method::GET, &reserve_path, None, None).await;
    assert_eq!(status, 200, "reserve GET failed: {ready}");
    assert_eq!(ready["state"], "ready");
    let old_proof = ready["proof"].clone();
    assert!(!old_proof.is_null());

    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200, "preview failed: {preview}");
    assert_eq!(preview["changed"], true);
    let impact = preview["impacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|impact| impact["conversation_id"] == conv.to_string())
        .expect("legacy native conversation must be in preview impacts");
    assert_eq!(impact["reserve_revoked"], false);
    assert!(
        !impact["proposed"]["waiting"].as_array().unwrap().is_empty(),
        "weekly hold must remain projected: {impact}"
    );
    let state_rows: i64 = sqlx::query_scalar(
        "select count(*) from quota_conversation_state where conversation_id=$1",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state_rows, 0, "preview must not write");

    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("legacy-native-manual"),
        Some(json!({
            "revision": 0,
            "preview_id": preview["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200, "manual save failed: {saved}");
    assert_eq!(saved["revision"], 1);
    let state_manual: (i64, String) = sqlx::query_as(
        "select hold_generation,effective_key from quota_conversation_state
          where conversation_id=$1",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        state_manual.0, 1,
        "auto->manual must rotate conversation identity even on first fill"
    );

    let (status, noop_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 1, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(noop_preview["changed"], false);
    let (status, noop_saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("legacy-native-noop"),
        Some(json!({
            "revision": 1,
            "preview_id": noop_preview["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(noop_saved["revision"], 1);
    let state_noop: (i64, String) = sqlx::query_as(
        "select hold_generation,effective_key from quota_conversation_state
          where conversation_id=$1",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        state_noop, state_manual,
        "explicit same-target no-op changes nothing"
    );

    let auto = json!({"kind": "auto"});
    let (status, reset_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 1, "key": key, "action": auto})),
    )
    .await;
    assert_eq!(status, 200, "reset preview failed: {reset_preview}");
    assert_eq!(reset_preview["changed"], true);
    assert!(
        reset_preview["impacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|impact| impact["conversation_id"] == conv.to_string()),
        "reset must preview the legacy native conversation"
    );
    let (status, reset_saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("legacy-native-auto"),
        Some(json!({
            "revision": 1,
            "preview_id": reset_preview["preview_id"],
            "key": key,
            "action": auto,
        })),
    )
    .await;
    assert_eq!(status, 200, "reset save failed: {reset_saved}");
    assert_eq!(reset_saved["revision"], 2);
    let state_auto: (i64, String) = sqlx::query_as(
        "select hold_generation,effective_key from quota_conversation_state
          where conversation_id=$1",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state_auto.0, 2, "reset must rotate identity again");

    let (status, ready_after) = send_json(&f, Method::GET, &reserve_path, None, None).await;
    assert_eq!(status, 200, "fresh reserve GET failed: {ready_after}");
    assert_eq!(ready_after["state"], "ready");
    let fresh_proof = ready_after["proof"].clone();
    assert_ne!(
        fresh_proof["conversation_generation"], old_proof["conversation_generation"],
        "ABA must change proof generation"
    );
    let (status, old_spend) = send_json(
        &f,
        Method::POST,
        &reserve_path,
        Some("legacy-native-old-proof"),
        Some(old_proof),
    )
    .await;
    assert_eq!(status, 409, "old proof must fail after ABA: {old_spend}");
    assert_eq!(old_spend["error"]["code"], "invalid_state");
    let active_before: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants
          where owner_id=$1 and conversation_id=$2 and revoked_at is null",
    )
    .bind(f.seed.owner_id)
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(active_before, 0, "failed old proof grants nothing");
    assert!(has_weekly(&holds(&pool, conv).await, "claude"));

    let (status, fresh_spend) = send_json(
        &f,
        Method::POST,
        &reserve_path,
        Some("legacy-native-fresh-proof"),
        Some(fresh_proof),
    )
    .await;
    assert_eq!(status, 200, "fresh proof failed: {fresh_spend}");
    assert_eq!(fresh_spend, json!("continued"));
    let active_after: i64 = sqlx::query_scalar(
        "select count(*) from quota_reserve_grants
          where owner_id=$1 and conversation_id=$2 and revoked_at is null",
    )
    .bind(f.seed.owner_id)
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(active_after, 1);
    assert!(!has_weekly(&holds(&pool, conv).await, "claude"));
}

/// Ранее подтверждённый разговор без сохранённого недельного удержания:
/// сохранение привязки показывает отзыв разрешения, отзывает только своё
/// разрешение и возвращает недельное удержание для нового подтверждения.
#[tokio::test]
async fn legacy_native_granted_binding_preview_revokes_only_relevant_grant() {
    let pool = canterlot_hub::testkit::db().await;
    let f = support::Fixture::new(pool.clone()).await;
    let conv = f.seed.conversation_id;
    sqlx::query(
        "update conversations
            set harness='synthetic', model='', effort='low', crunch_enabled=true
          where id=$1",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    report_harnesses(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        vec![
            harness_info("synthetic", "claude", "owner", &["synthetic-small"]),
            harness_info("pi", "pi", "owner", &["kimi-coding/k3"]),
        ],
    )
    .await;
    let anchor = persisted_anchor(&pool, conv).await;
    let reset = anchor + TimeDelta::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at)
         values('claude','owner',960,$1,$2,true,$1)
         on conflict(provider,account) do update set
           weekly_used_permille=960,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1",
    )
    .bind(reset)
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    let mut tx = pool.begin().await.unwrap();
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        f.seed.owner_id,
        "claude",
        "owner",
        &LimitsConfig::default(),
        anchor,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let reserve_path = format!("/api/v1/conversations/{conv}/spend-reserve");
    let (status, ready) = send_json(&f, Method::GET, &reserve_path, None, None).await;
    assert_eq!(status, 200);
    let original_proof = ready["proof"].clone();
    let (status, spent) = send_json(
        &f,
        Method::POST,
        &reserve_path,
        Some("legacy-b-initial-spend"),
        Some(original_proof.clone()),
    )
    .await;
    assert_eq!(status, 200, "initial spend failed: {spent}");
    assert_eq!(spent, json!("continued"));
    let relevant_grant: Uuid = sqlx::query_scalar(
        "select id from quota_reserve_grants
          where owner_id=$1 and conversation_id=$2 and subscription='claude'
            and revoked_at is null",
    )
    .bind(f.seed.owner_id)
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!has_weekly(&holds(&pool, conv).await, "claude"));

    let codex_episode = Uuid::now_v7();
    sqlx::query(
        "insert into quota_episodes(id,owner_id,subscription,account,kind,window_kind,
                                    resets_at,config_generation,state,opened_at)
         values($1,$2,'codex','owner','weekly_reserve','weekly',$3,0,'active',$4)",
    )
    .bind(codex_episode)
    .bind(f.seed.owner_id)
    .bind(reset)
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    let unrelated_grant = Uuid::now_v7();
    sqlx::query(
        "insert into quota_reserve_grants
           (id,owner_id,conversation_id,subscription,account,window_kind,episode_id,
            binding_machine_id,binding_harness,binding_group_kind,binding_provider_group,
            binding_physical_account,binding_generation,override_revision,config_generation,
            conversation_generation,hold_generation,granted_at,expires_at)
         values($1,$2,$3,'codex','owner','weekly',$4,$5,'synthetic-codex','native','',
                'owner',0,null,0,0,0,$6,$7)",
    )
    .bind(unrelated_grant)
    .bind(f.seed.owner_id)
    .bind(conv)
    .bind(codex_episode)
    .bind(f.seed.machine_id)
    .bind(anchor)
    .bind(reset)
    .execute(&pool)
    .await
    .unwrap();

    let sibling = testkit::seed_conversation(&pool, f.seed.owner_id, f.seed.machine_id).await;
    sqlx::query(
        "update conversations set harness='pi', model='kimi-coding/k3', effort='high'
          where id=$1",
    )
    .bind(sibling)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "update queue_state set hold_reasons=$2, pause_reasons='[]' where conversation_id=$1",
    )
    .bind(sibling)
    .bind(json!([{
        "reason": "quota_exhausted",
        "provider": "pi",
        "account": "owner",
        "window": "five_hour",
        "wake_at": wire(reset),
    }]))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into quota_conversation_state
           (conversation_id,owner_id,hold_generation,effective_key,updated_at)
         values($1,$2,5,'sibling-stable',$3)",
    )
    .bind(sibling)
    .bind(f.seed.owner_id)
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into quota_hold_epochs(owner_id,conversation_id,reason_key,generation,updated_at)
         values($1,$2,'quota:pi:five_hour',2,$3)",
    )
    .bind(f.seed.owner_id)
    .bind(sibling)
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    let sibling_wake = Uuid::now_v7();
    sqlx::query(
        "insert into scheduled_jobs
           (id,kind,owner_id,conversation_id,run_at,state,payload,created_at,updated_at)
         values($1,'wake',$2,$3,$4,'pending',$5,$6,$6)",
    )
    .bind(sibling_wake)
    .bind(f.seed.owner_id)
    .bind(sibling)
    .bind(reset)
    .bind(json!({
        "provider": "pi",
        "window": "five_hour",
        "hold_key": "quota:pi:five_hour",
        "resets_at": wire(reset),
    }))
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();

    let key = native_key(f.seed.machine_id, "synthetic");
    let action = pair_action("claude", "owner");
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200, "preview failed: {preview}");
    assert_eq!(preview["changed"], true);
    let impact = preview["impacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|impact| impact["conversation_id"] == conv.to_string())
        .expect("granted legacy native conversation must be previewed");
    assert_eq!(impact["reserve_revoked"], true);
    assert!(
        !impact["proposed"]["waiting"].as_array().unwrap().is_empty(),
        "restored weekly hold must be shown: {impact}"
    );
    let relevant_before: Option<DateTime<Utc>> =
        sqlx::query_scalar("select revoked_at from quota_reserve_grants where id=$1")
            .bind(relevant_grant)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(relevant_before.is_none());
    assert!(!has_weekly(&holds(&pool, conv).await, "claude"));

    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("legacy-native-grant-reset"),
        Some(json!({
            "revision": 0,
            "preview_id": preview["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200, "save failed: {saved}");
    assert_eq!(saved["revision"], 1);
    let relevant_revoked: Option<DateTime<Utc>> =
        sqlx::query_scalar("select revoked_at from quota_reserve_grants where id=$1")
            .bind(relevant_grant)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(relevant_revoked.is_some(), "relevant grant must be revoked");
    let unrelated_revoked: Option<DateTime<Utc>> =
        sqlx::query_scalar("select revoked_at from quota_reserve_grants where id=$1")
            .bind(unrelated_grant)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        unrelated_revoked.is_none(),
        "unrelated binding grant must stay active"
    );
    assert!(
        has_weekly(&holds(&pool, conv).await, "claude"),
        "active weekly hold must be restored"
    );
    let override_until: Option<DateTime<Utc>> =
        sqlx::query_scalar("select reserve_override_until from conversations where id=$1")
            .bind(conv)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(override_until.is_none());
    let sibling_state: (i64, String) = sqlx::query_as(
        "select hold_generation,effective_key from quota_conversation_state
          where conversation_id=$1",
    )
    .bind(sibling)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(sibling_state, (5, "sibling-stable".to_owned()));
    let sibling_epoch: i64 = sqlx::query_scalar(
        "select generation from quota_hold_epochs
          where conversation_id=$1 and reason_key='quota:pi:five_hour'",
    )
    .bind(sibling)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(sibling_epoch, 2);
    let sibling_wake_state: String =
        sqlx::query_scalar("select state from scheduled_jobs where id=$1")
            .bind(sibling_wake)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(sibling_wake_state, "pending");

    let (status, stale) = send_json(
        &f,
        Method::POST,
        &reserve_path,
        Some("legacy-native-old-confirmation"),
        Some(original_proof),
    )
    .await;
    assert_eq!(status, 409, "old confirmation must fail: {stale}");
    assert_eq!(stale["error"]["code"], "invalid_state");
    let (status, fresh_view) = send_json(&f, Method::GET, &reserve_path, None, None).await;
    assert_eq!(status, 200, "fresh confirmation GET failed: {fresh_view}");
    assert_eq!(fresh_view["state"], "ready");
    let (status, fresh_spend) = send_json(
        &f,
        Method::POST,
        &reserve_path,
        Some("legacy-native-new-confirmation"),
        Some(fresh_view["proof"].clone()),
    )
    .await;
    assert_eq!(status, 200, "new confirmation failed: {fresh_spend}");
    assert_eq!(fresh_spend, json!("continued"));
    assert!(!has_weekly(&holds(&pool, conv).await, "claude"));
    let unrelated_still: Option<DateTime<Utc>> =
        sqlx::query_scalar("select revoked_at from quota_reserve_grants where id=$1")
            .bind(unrelated_grant)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(unrelated_still.is_none());
}

/// Многопровайдерный харнесс без модели не становится нативной целью и не
/// затрагивается сохранением чужого нативного ключа.
#[tokio::test]
async fn multi_provider_model_less_legacy_stays_out_of_native_binding_reconcile() {
    let pool = canterlot_hub::testkit::db().await;
    let f = support::Fixture::new(pool.clone()).await;
    let conv = f.seed.conversation_id;
    sqlx::query(
        "update conversations
            set harness='pi', model='', effort='high', crunch_enabled=true
          where id=$1",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    report_harnesses(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        vec![
            harness_info("synthetic", "claude", "owner", &["synthetic-small"]),
            harness_info("pi", "pi", "owner", &["kimi-coding/k3"]),
        ],
    )
    .await;
    let anchor = persisted_anchor(&pool, conv).await;
    let reset = anchor + TimeDelta::days(2);
    sqlx::query(
        "update queue_state set hold_reasons=$2, pause_reasons='[]' where conversation_id=$1",
    )
    .bind(conv)
    .bind(json!([{
        "reason": "weekly_reserve",
        "provider": "kimi",
        "account": "owner",
        "resets_at": wire(reset),
    }]))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into quota_conversation_state
           (conversation_id,owner_id,hold_generation,effective_key,updated_at)
         values($1,$2,3,'multi-legacy-stable',$3)",
    )
    .bind(conv)
    .bind(f.seed.owner_id)
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into quota_hold_epochs(owner_id,conversation_id,reason_key,generation,updated_at)
         values($1,$2,'weekly:kimi',1,$3)",
    )
    .bind(f.seed.owner_id)
    .bind(conv)
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    let key = prefix_key(f.seed.machine_id, "pi", "kimi-coding");
    let action = pair_action("kimi", "owner");
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200, "preview failed: {preview}");
    assert!(
        preview["impacts"].as_array().unwrap().is_empty(),
        "model-less multi-provider chat must not be a binding impact: {preview}"
    );
    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("multi-legacy-save"),
        Some(json!({
            "revision": 0,
            "preview_id": preview["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200, "save failed: {saved}");
    let state: (i64, String) = sqlx::query_as(
        "select hold_generation,effective_key from quota_conversation_state
          where conversation_id=$1",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state, (3, "multi-legacy-stable".to_owned()));
    let epoch: i64 = sqlx::query_scalar(
        "select generation from quota_hold_epochs
          where conversation_id=$1 and reason_key='weekly:kimi'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(epoch, 1);
    assert!(has_weekly(&holds(&pool, conv).await, "kimi"));
}

struct Runtime {
    f: support::Fixture,
    receivers: HashMap<Uuid, mpsc::Receiver<ControlDown>>,
    received: Vec<(Uuid, ControlDown)>,
    _leases: Vec<FakeLease>,
    scheduler: Scheduler,
}

impl Runtime {
    async fn new(pool: PgPool) -> Self {
        let f = support::Fixture::new(pool.clone()).await;
        sqlx::query("update machines set availability='available' where id=$1")
            .bind(f.seed.machine_id)
            .execute(&pool)
            .await
            .unwrap();
        let registry = Registry::new(timers());
        let FakeSession { commands, lease } = testkit::fake_session(
            &registry,
            f.seed.machine_id,
            &["pilot_v1", "instructions_v1"],
            true,
        );
        let mut receivers = HashMap::new();
        receivers.insert(f.seed.machine_id, commands);
        let (dispatcher, _triggers) = Dispatcher::channel();
        let scheduler = Scheduler::new(pool.clone(), dispatcher, Default::default())
            .with_limits(registry, LimitsConfig::default());
        Self {
            f,
            receivers,
            received: Vec::new(),
            _leases: vec![lease],
            scheduler,
        }
    }

    fn drain(&mut self) {
        for (machine, rx) in &mut self.receivers {
            while let Ok(message) = rx.try_recv() {
                self.received.push((*machine, message));
            }
        }
    }

    async fn tick(&mut self, now: DateTime<Utc>) -> TickReport {
        let report = self.scheduler.tick(now).await.unwrap();
        self.drain();
        report
    }

    fn take_polls(&mut self) -> Vec<(Uuid, String)> {
        self.drain();
        let mut polls = Vec::new();
        self.received.retain(|(machine, message)| {
            if let Some(control_down::Msg::PollLimits(p)) = &message.msg {
                polls.push((*machine, p.provider.clone()));
                false
            } else {
                true
            }
        });
        polls
    }
}

async fn report_pi(pool: &PgPool, owner: Uuid, machine: Uuid) {
    report_harnesses(
        pool,
        owner,
        machine,
        vec![harness_info(
            "pi",
            "pi",
            "owner",
            &["kimi-coding/k3", "openai-codex/gpt-6.1-sol", "openai/gpt-x"],
        )],
    )
    .await;
}

struct MigratedKimi {
    conv: Uuid,
    reset: DateTime<Utc>,
    anchor: DateTime<Utc>,
    old_job: Uuid,
    old_run_at: DateTime<Utc>,
    old_payload: Value,
}

/// Состояние до 0191: настоящий старый факт Pi/Kimi с полным показанием Kimi,
/// будущим сбросом и ожидающим таймером; таблицы эпох и состояния пусты, как
/// после обновления со схемы 188 (проба 0191 создаёт их пустыми).
async fn migrated_kimi_hold(rt: &mut Runtime, keep_epochs: bool) -> MigratedKimi {
    let owner = rt.f.seed.owner_id;
    let machine = rt.f.seed.machine_id;
    let pool = rt.f.pool.clone();
    report_pi(&pool, owner, machine).await;
    let conv = testkit::seed_conversation(&pool, owner, machine).await;
    sqlx::query(
        "update conversations
            set harness='pi', model='kimi-coding/k3', effort='high', crunch_enabled=true
          where id=$1",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    let execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state)
         values($1,$2,1,'running')",
    )
    .bind(execution)
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "update queue_state set hold_reasons='[]', pause_reasons='[]' where conversation_id=$1",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    let anchor = persisted_anchor(&pool, conv).await;
    let reset = anchor + TimeDelta::hours(3);
    let observed_at = anchor - TimeDelta::seconds(60);
    let mut tx = pool.begin().await.unwrap();
    limits::record_observation_in_tx(
        &mut tx,
        owner,
        &Observation {
            provider: "kimi".into(),
            account: "owner".into(),
            window: Window::FiveHour,
            used_permille: 1000,
            resets_at: Some(reset),
            observed_at,
            source: ObservationSource::Session,
            data_confidence: DataConfidence::Exact,
            machine_id: machine,
            execution_id: None,
        },
        observed_at,
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let effect = limits::on_limit_reached_in_tx(
        &mut tx,
        owner,
        &ExecutionRef {
            execution_id: execution,
            conversation_id: conv,
            machine_id: machine,
        },
        &LimitReached {
            execution_id: execution.to_string(),
            provider: "pi".into(),
            window: LimitWindow::FiveHour as i32,
            resets_at_ms: 0,
            input_command_id: String::new(),
            account: "owner".into(),
            model: String::new(),
        },
        &LimitsConfig::default(),
        anchor,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(
        matches!(effect, LimitReachedEffect::Held { wake_at, .. } if wake_at == reset),
        "expected old Pi/Kimi hold at Kimi reset, got {effect:?}"
    );
    let (old_job, old_run_at, old_payload): (Uuid, DateTime<Utc>, Value) = sqlx::query_as(
        "select id,run_at,payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
          order by created_at desc,id desc limit 1",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(old_payload["provider"], "pi");
    assert_eq!(
        old_payload
            .get("account")
            .and_then(Value::as_str)
            .unwrap_or("owner"),
        "owner"
    );
    assert_eq!(old_payload["window"], "five_hour");
    assert_eq!(old_payload["hold_key"], "quota:pi:five_hour");
    assert_eq!(old_payload["resets_at"], wire(reset));
    assert_eq!(
        holds(&pool, conv).await,
        vec![quota_hold("pi", "five_hour", reset)]
    );
    if !keep_epochs {
        sqlx::query("delete from quota_wake_epochs where conversation_id=$1")
            .bind(conv)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("delete from quota_hold_epochs where conversation_id=$1")
            .bind(conv)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("delete from quota_conversation_state where conversation_id=$1")
            .bind(conv)
            .execute(&pool)
            .await
            .unwrap();
    }
    MigratedKimi {
        conv,
        reset,
        anchor,
        old_job,
        old_run_at,
        old_payload,
    }
}

async fn save_pi_kimi_same_pair(rt: &Runtime, idempotency: &str) -> (Value, Value) {
    let key = prefix_key(rt.f.seed.machine_id, "pi", "kimi-coding");
    let action = pair_action("kimi", "owner");
    let (status, preview) = send_json(
        &rt.f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200, "preview failed: {preview}");
    let (status, saved) = send_json(
        &rt.f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some(idempotency),
        Some(json!({
            "revision": 0,
            "preview_id": preview["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200, "save failed: {saved}");
    (preview, saved)
}

async fn observe_kimi(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    used: u16,
    reset: DateTime<Utc>,
    at: DateTime<Utc>,
) {
    let mut tx = pool.begin().await.unwrap();
    limits::record_observation_in_tx(
        &mut tx,
        owner,
        &Observation {
            provider: "kimi".into(),
            account: "owner".into(),
            window: Window::FiveHour,
            used_permille: used,
            resets_at: Some(reset),
            observed_at: at,
            source: ObservationSource::Session,
            data_confidence: DataConfidence::Exact,
            machine_id: machine,
            execution_id: None,
        },
        at,
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// Старое проверенное удержание Pi/Kimi и его таймер сохраняются на сохранении
/// той же пары kimi/owner: полное показание Kimi удерживает очередь и просит
/// опрос Kimi, а подтверждённый сброс проводит один таймер один раз.
#[tokio::test]
async fn same_pair_pi_kimi_binding_preserves_migrated_hold_and_verifying_timer() {
    let pool = canterlot_hub::testkit::db().await;
    let mut rt = Runtime::new(pool.clone()).await;
    let old = migrated_kimi_hold(&mut rt, false).await;
    let owner = rt.f.seed.owner_id;
    let machine = rt.f.seed.machine_id;
    let conv = old.conv;
    let reset = old.reset;

    let (preview, saved) = save_pi_kimi_same_pair(&rt, "pi-kimi-same-pair").await;
    assert_eq!(preview["changed"], true);
    let impact = preview["impacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|impact| impact["conversation_id"] == conv.to_string())
        .expect("migrated Pi/Kimi conversation must be previewed");
    assert_eq!(impact["reserve_revoked"], false);
    assert_eq!(impact["wakes_cancelled"], 0);
    assert!(!impact["proposed"]["waiting"].as_array().unwrap().is_empty());
    assert_eq!(saved["revision"], 1);

    let old_state: String = sqlx::query_scalar("select state from scheduled_jobs where id=$1")
        .bind(old.old_job)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(old_state, "cancelled");
    let pending: Vec<(Uuid, DateTime<Utc>, Value)> = sqlx::query_as(
        "select id,run_at,payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
          order by id",
    )
    .bind(conv)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(pending.len(), 1, "exactly one verifying timer remains");
    let (new_job, new_run_at, new_payload) = &pending[0];
    assert_ne!(*new_job, old.old_job);
    assert_eq!(*new_run_at, old.old_run_at);
    assert_eq!(new_payload["provider"], "pi");
    assert_eq!(
        new_payload
            .get("account")
            .and_then(Value::as_str)
            .unwrap_or("owner"),
        "owner"
    );
    assert_eq!(new_payload["window"], "five_hour");
    assert_eq!(new_payload["hold_key"], "quota:pi:five_hour");
    assert_eq!(new_payload["resets_at"], wire(reset));
    assert_eq!(
        new_payload.get("resets_at"),
        old.old_payload.get("resets_at"),
        "future reset must be preserved"
    );
    let holds_now = holds(&pool, conv).await;
    assert_eq!(holds_now, vec![quota_hold("pi", "five_hour", reset)]);
    assert!(
        !holds_now
            .iter()
            .any(|hold| matches!(hold, HoldReason::WeeklyReserve { .. })),
        "Kimi must not get an invented weekly window"
    );
    let episodes: i64 = sqlx::query_scalar("select count(*) from quota_episodes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        episodes, 0,
        "no global weekly episode invented for one hold"
    );
    let hold_epoch: i64 = sqlx::query_scalar(
        "select generation from quota_hold_epochs
          where conversation_id=$1 and reason_key='quota:pi:five_hour'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(hold_epoch, 1);
    let state_gen: i64 = sqlx::query_scalar(
        "select hold_generation from quota_conversation_state where conversation_id=$1",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state_gen, 1);
    let epoch: (String, i64, i64) = sqlx::query_as(
        "select reason_key,conversation_generation,hold_generation
           from quota_wake_epochs where job_id=$1",
    )
    .bind(*new_job)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(epoch, ("quota:pi:five_hour".to_owned(), 1, 1));
    assert!(!resume_pending(&pool, conv).await);

    observe_kimi(
        &pool,
        owner,
        machine,
        1000,
        reset + TimeDelta::hours(5),
        reset + TimeDelta::seconds(30),
    )
    .await;
    let retry_at = reset + TimeDelta::seconds(60);
    let report = rt.tick(retry_at).await;
    assert_eq!((report.fired, report.retried), (0, 1));
    assert_eq!(rt.take_polls(), vec![(machine, "kimi".to_owned())]);
    assert_eq!(
        holds(&pool, conv).await,
        vec![quota_hold("pi", "five_hour", reset)]
    );
    let pending_after_retry: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending_after_retry, 1);
    assert!(wake_texts(&pool, conv).await.is_empty());

    let release_at: DateTime<Utc> =
        sqlx::query_scalar("select run_at from scheduled_jobs where id=$1")
            .bind(*new_job)
            .fetch_one(&pool)
            .await
            .unwrap();
    let release_at = release_at.max(retry_at + TimeDelta::seconds(1));
    observe_kimi(
        &pool,
        owner,
        machine,
        100,
        reset + TimeDelta::hours(5),
        release_at,
    )
    .await;
    let released = rt.tick(release_at).await;
    assert_eq!(released.fired, 1);
    assert!(!has_quota(&holds(&pool, conv).await));
    assert!(wake_texts(&pool, conv).await.is_empty());
    let pending_after_release: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending_after_release, 0);
    assert_eq!(
        events_of(&pool, conv, "crunch_woken").await.len(),
        1,
        "legitimate timer resolves exactly once"
    );
    let again = rt.tick(release_at + TimeDelta::seconds(60)).await;
    assert_eq!(again.fired, 0);
    assert_eq!(events_of(&pool, conv, "crunch_woken").await.len(), 1);
}

/// Владелец в очереди не получает преждевременной выдачи или штампа, пока
/// полное показание Kimi и проверка таймера держат старое удержание; после
/// подтверждённого сброса работа продолжается.
#[tokio::test]
async fn binding_save_keeps_queued_input_held_and_unstamped_through_verification() {
    let pool = canterlot_hub::testkit::db().await;
    let mut rt = Runtime::new(pool.clone()).await;
    let old = migrated_kimi_hold(&mut rt, false).await;
    let owner = rt.f.seed.owner_id;
    let machine = rt.f.seed.machine_id;
    let conv = old.conv;
    let reset = old.reset;
    let _ = save_pi_kimi_same_pair(&rt, "pi-kimi-queued").await;
    let job: Uuid = sqlx::query_scalar(
        "select id from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    submit_input(
        &pool,
        SubmitInput {
            owner_id: owner,
            conversation_id: conv,
            idempotency_key: "queued-owner-during-migration".into(),
            content: text("owner work"),
            received_at: old.anchor,
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap();
    let outcome = dispatch_next(&pool, conv, gate(), Uuid::now_v7())
        .await
        .unwrap();
    assert!(
        matches!(
            outcome,
            DispatchOutcome::Blocked(ref reasons)
                if reasons.iter().any(|reason| matches!(
                    reason,
                    BlockReason::Held(holds) if holds.iter().any(|hold| matches!(
                        hold,
                        HoldReason::QuotaExhausted {
                            provider,
                            account,
                            window,
                            unmetered: false,
                            ..
                        } if provider == "pi" && account == "owner" && window == "five_hour"
                    ))
                ))
        ),
        "old Pi/Kimi hold must block admission before reset: {outcome:?}"
    );
    let queued_command: (String, i32, Option<DateTime<Utc>>) = sqlx::query_as(
        "select c.delivery_state,c.dispatch_attempt,c.dispatch_claimed_at
           from inputs i join commands c on c.id=i.command_id
          where i.conversation_id=$1 and i.idempotency_key='queued-owner-during-migration'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(queued_command.0, "held");
    assert_eq!(queued_command.1, 0);
    assert!(queued_command.2.is_none(), "no early dispatch or stamp");
    let queued_state: String = sqlx::query_scalar(
        "select state from inputs where conversation_id=$1 and idempotency_key='queued-owner-during-migration'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(queued_state, "queued");

    observe_kimi(
        &pool,
        owner,
        machine,
        1000,
        reset + TimeDelta::hours(5),
        reset + TimeDelta::seconds(30),
    )
    .await;
    let retry_at = reset + TimeDelta::seconds(60);
    let report = rt.tick(retry_at).await;
    assert_eq!((report.fired, report.retried), (0, 1));
    let blocked_again = dispatch_next(&pool, conv, gate(), Uuid::now_v7())
        .await
        .unwrap();
    assert!(matches!(blocked_again, DispatchOutcome::Blocked(_)));
    let still_queued: (String, i32, Option<DateTime<Utc>>) = sqlx::query_as(
        "select c.delivery_state,c.dispatch_attempt,c.dispatch_claimed_at
           from inputs i join commands c on c.id=i.command_id
          where i.conversation_id=$1 and i.idempotency_key='queued-owner-during-migration'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(still_queued.0, "held");
    assert_eq!(still_queued.1, 0);
    assert!(
        still_queued.2.is_none(),
        "still unstamped after full reading"
    );
    assert_eq!(
        holds(&pool, conv).await,
        vec![quota_hold("pi", "five_hour", reset)]
    );

    let release_at: DateTime<Utc> =
        sqlx::query_scalar("select run_at from scheduled_jobs where id=$1")
            .bind(job)
            .fetch_one(&pool)
            .await
            .unwrap();
    let release_at = release_at.max(retry_at + TimeDelta::seconds(1));
    observe_kimi(
        &pool,
        owner,
        machine,
        100,
        reset + TimeDelta::hours(5),
        release_at,
    )
    .await;
    let released = rt.tick(release_at).await;
    assert_eq!(released.fired, 1);
    assert!(!has_quota(&holds(&pool, conv).await));
    assert!(wake_texts(&pool, conv).await.is_empty());
    let dispatched = dispatch_next(&pool, conv, gate(), Uuid::now_v7())
        .await
        .unwrap();
    assert!(
        matches!(dispatched, DispatchOutcome::Dispatched { .. }),
        "queued owner work continues after verified reset: {dispatched:?}"
    );
}

/// Непроверенный старый Pi→Codex не удерживается, а испорченная/чужая нагрузка
/// таймера старого Pi/Kimi не считается доказанным удержанием.
#[tokio::test]
async fn untyped_pi_codex_and_unrelated_legacy_timer_are_not_preserved() {
    let pool = canterlot_hub::testkit::db().await;
    let f = support::Fixture::new(pool.clone()).await;
    report_harnesses(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        vec![
            harness_info("codex", "codex", "work", &["gpt-6.1-sol"]),
            harness_info(
                "pi",
                "pi",
                "work",
                &["kimi-coding/k3", "openai-codex/gpt-6.1-sol"],
            ),
        ],
    )
    .await;
    let kimi_machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'kimi-machine')")
        .bind(kimi_machine)
        .bind(f.seed.owner_id)
        .execute(&pool)
        .await
        .unwrap();
    report_harnesses(
        &pool,
        f.seed.owner_id,
        kimi_machine,
        vec![harness_info("pi", "pi", "owner", &["kimi-coding/k3"])],
    )
    .await;
    let anchor = persisted_anchor(&pool, f.seed.conversation_id).await;
    let conv_codex = f.seed.conversation_id;
    sqlx::query(
        "update conversations
            set harness='pi', model='openai-codex/gpt-6.1-sol', effort='high'
          where id=$1",
    )
    .bind(conv_codex)
    .execute(&pool)
    .await
    .unwrap();
    let wake_at = anchor + TimeDelta::hours(2);
    sqlx::query(
        "update queue_state set hold_reasons=$2, pause_reasons='[]' where conversation_id=$1",
    )
    .bind(conv_codex)
    .bind(json!([{
        "reason": "quota_exhausted",
        "provider": "codex",
        "account": "work",
        "window": "five_hour",
        "wake_at": wire(wake_at),
    }]))
    .execute(&pool)
    .await
    .unwrap();
    let old_wake = Uuid::now_v7();
    sqlx::query(
        "insert into scheduled_jobs
           (id,kind,owner_id,conversation_id,run_at,state,payload,created_at,updated_at)
         values($1,'wake',$2,$3,$4,'pending',$5,$6,$6)",
    )
    .bind(old_wake)
    .bind(f.seed.owner_id)
    .bind(conv_codex)
    .bind(wake_at)
    .bind(json!({
        "provider": "codex",
        "account": "work",
        "window": "five_hour",
        "hold_key": "quota:codex@work:five_hour",
        "resets_at": wire(wake_at),
    }))
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    let key = prefix_key(f.seed.machine_id, "pi", "openai-codex");
    let action = pair_action("codex", "work");
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200, "preview failed: {preview}");
    let impact = preview["impacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|impact| impact["conversation_id"] == conv_codex.to_string())
        .expect("untyped Pi->Codex conversation must be projected");
    assert_eq!(impact["effect"], "holds_removed");
    assert_eq!(impact["wakes_cancelled"], 1);
    assert!(impact["proposed"]["waiting"].as_array().unwrap().is_empty());
    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("pi-codex-untyped-remove"),
        Some(json!({
            "revision": 0,
            "preview_id": preview["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200, "save failed: {saved}");
    assert!(holds(&pool, conv_codex).await.is_empty());
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(conv_codex)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending, 0);

    let conv_kimi = testkit::seed_conversation(&pool, f.seed.owner_id, kimi_machine).await;
    sqlx::query(
        "update conversations
            set harness='pi', model='kimi-coding/k3', effort='high', crunch_enabled=true
          where id=$1",
    )
    .bind(conv_kimi)
    .execute(&pool)
    .await
    .unwrap();
    let reset = anchor + TimeDelta::hours(3);
    sqlx::query(
        "update queue_state set hold_reasons=$2, pause_reasons='[]' where conversation_id=$1",
    )
    .bind(conv_kimi)
    .bind(json!([{
        "reason": "quota_exhausted",
        "provider": "pi",
        "account": "owner",
        "window": "five_hour",
        "wake_at": wire(reset),
    }]))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into scheduled_jobs
           (id,kind,owner_id,conversation_id,run_at,state,payload,created_at,updated_at)
         values($1,'wake',$2,$3,$4,'pending',$5,$6,$6)",
    )
    .bind(Uuid::now_v7())
    .bind(f.seed.owner_id)
    .bind(conv_kimi)
    .bind(reset)
    .bind(json!({
        "provider": "pi",
        "window": "five_hour",
        "hold_key": "quota:codex@work:five_hour",
        "resets_at": wire(reset),
    }))
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    let key = prefix_key(kimi_machine, "pi", "kimi-coding");
    let action = pair_action("kimi", "owner");
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 1, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200, "preview failed: {preview}");
    let impact = preview["impacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|impact| impact["conversation_id"] == conv_kimi.to_string())
        .expect("unrelated timer conversation must be projected");
    assert_eq!(impact["effect"], "holds_removed");
    assert_eq!(impact["wakes_cancelled"], 1);
    assert!(impact["proposed"]["waiting"].as_array().unwrap().is_empty());
    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("pi-kimi-invalid-timer"),
        Some(json!({
            "revision": 1,
            "preview_id": preview["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200, "save failed: {saved}");
    assert!(holds(&pool, conv_kimi).await.is_empty());
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(conv_kimi)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending, 0);
}

/// Типизированное (с эпохами) удержание Pi/Kimi на той же паре сохраняет
/// удержание и один пересозданный таймер, не трогая чужой таймер соседа.
#[tokio::test]
async fn typed_pi_kimi_binding_reattaches_once_without_touching_other_timer() {
    let pool = canterlot_hub::testkit::db().await;
    let mut rt = Runtime::new(pool.clone()).await;
    let old = migrated_kimi_hold(&mut rt, true).await;
    let owner = rt.f.seed.owner_id;
    let machine = rt.f.seed.machine_id;
    let conv = old.conv;
    let reset = old.reset;
    let wake_epoch_before: i64 =
        sqlx::query_scalar("select count(*) from quota_wake_epochs where job_id=$1")
            .bind(old.old_job)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(wake_epoch_before, 1, "typed wake must have an epoch row");

    let sibling = testkit::seed_conversation(&pool, owner, machine).await;
    sqlx::query(
        "update conversations
            set harness='pi', model='openai-codex/gpt-6.1-sol', effort='high'
          where id=$1",
    )
    .bind(sibling)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "update queue_state set hold_reasons=$2, pause_reasons='[]' where conversation_id=$1",
    )
    .bind(sibling)
    .bind(json!([{
        "reason": "quota_exhausted",
        "provider": "codex",
        "account": "owner",
        "window": "five_hour",
        "wake_at": wire(reset),
    }]))
    .execute(&pool)
    .await
    .unwrap();
    let sibling_job = Uuid::now_v7();
    sqlx::query(
        "insert into scheduled_jobs
           (id,kind,owner_id,conversation_id,run_at,state,payload,created_at,updated_at)
         values($1,'wake',$2,$3,$4,'pending',$5,$6,$6)",
    )
    .bind(sibling_job)
    .bind(owner)
    .bind(sibling)
    .bind(reset)
    .bind(json!({
        "provider": "codex",
        "window": "five_hour",
        "hold_key": "quota:codex:five_hour",
        "resets_at": wire(reset),
    }))
    .bind(old.anchor)
    .execute(&pool)
    .await
    .unwrap();

    let (preview, _) = save_pi_kimi_same_pair(&rt, "pi-kimi-typed").await;
    assert_eq!(preview["changed"], true);
    let old_state: String = sqlx::query_scalar("select state from scheduled_jobs where id=$1")
        .bind(old.old_job)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(old_state, "cancelled");
    let pending: Vec<(Uuid, DateTime<Utc>, Value)> = sqlx::query_as(
        "select id,run_at,payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(conv)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(pending.len(), 1);
    assert_ne!(pending[0].0, old.old_job);
    assert_eq!(pending[0].1, old.old_run_at);
    assert_eq!(pending[0].2["provider"], "pi");
    assert_eq!(
        holds(&pool, conv).await,
        vec![quota_hold("pi", "five_hour", reset)]
    );
    let sibling_row: (String, DateTime<Utc>, Value) =
        sqlx::query_as("select state,run_at,payload from scheduled_jobs where id=$1")
            .bind(sibling_job)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(sibling_row.0, "pending");
    assert_eq!(sibling_row.1, reset);
    assert_eq!(sibling_row.2["provider"], "codex");
    let sibling_holds = holds(&pool, sibling).await;
    assert!(matches!(
        sibling_holds.as_slice(),
        [HoldReason::QuotaExhausted { provider, window, .. }]
            if provider == "codex" && window == "five_hour"
    ));
}
