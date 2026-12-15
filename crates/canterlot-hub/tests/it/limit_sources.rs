use crate::support::locks::{finishes_without_waiting, pid, waiting_behind};
use crate::support::task7 as support;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use axum::http::{Method, StatusCode};
use canterlot_hub::{
    blocks::ExecutionRef,
    config::LimitsConfig,
    conversations::{self, SettingsError, SettingsPatch},
    crunch,
    delivery::{
        ContentBlock, SubmitInput,
        dispatch::{DispatchOutcome, GateInputs, dispatch_next},
        receipts::{self, ApplyOutcome, InputReceipt},
        submit_input,
    },
    executions, limits, machine_info,
    model::{ExecutionState, InputState},
    outbox,
    quota_identity::BindingKey,
    quota_store::{self, WakeEpochCheck},
};
use canterlot_proto::worker::v1::{
    HarnessInfo, LimitReached, LimitWindow, MachineReport, ModelInfo,
};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use support::Fixture;
use uuid::Uuid;

fn harness(name: &str, provider: &str, account: &str, models: &[&str]) -> HarnessInfo {
    HarnessInfo {
        harness: name.into(),
        provider: provider.into(),
        title: name.into(),
        account: account.into(),
        models: models
            .iter()
            .map(|id| ModelInfo {
                id: (*id).into(),
                efforts: vec!["low".into(), "high".into()],
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

async fn report(pool: &PgPool, owner: Uuid, machine: Uuid, harnesses: Vec<HarnessInfo>) {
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

fn standard_harnesses() -> Vec<HarnessInfo> {
    vec![
        harness("codex", "codex", "work", &["gpt-6.1-sol"]),
        harness(
            "pi",
            "pi",
            "work",
            &["kimi-coding/k3", "openai-codex/gpt-6.1-sol", "bare-model"],
        ),
        harness(
            "opencode",
            "opencode",
            "work",
            &["opencode-go/glm", "opencode/glm"],
        ),
        harness("claude_code", "claude", "owner", &["opus"]),
    ]
}

async fn send_json(
    f: &Fixture,
    method: Method,
    path: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let response = f.client.send(method, path, key, body).await;
    let value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    (response.status, value)
}

fn key_body(machine: Uuid, harness: &str, prefix: Option<&str>) -> Value {
    match prefix {
        Some(prefix) => json!({
            "machine_id": machine,
            "harness": harness,
            "group": {"kind": "prefix", "prefix": prefix},
        }),
        None => json!({
            "machine_id": machine,
            "harness": harness,
            "group": {"kind": "native"},
        }),
    }
}

fn pair_action(subscription: &str, account: &str) -> Value {
    json!({"kind": "pair", "subscription": subscription, "account": account})
}

async fn persisted_anchor(pool: &PgPool, conversation: Uuid) -> DateTime<Utc> {
    let at: DateTime<Utc> = sqlx::query_scalar("select created_at from conversations where id=$1")
        .bind(conversation)
        .fetch_one(pool)
        .await
        .unwrap();
    DateTime::from_timestamp_millis(at.timestamp_millis()).unwrap()
}

#[tokio::test]
async fn view_lists_real_sources_consumers_options_conflicts_and_legacy() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    report(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        standard_harnesses(),
    )
    .await;
    let (status, view) = send_json(&f, Method::GET, "/api/v1/limit-sources", None, None).await;
    assert_eq!(status, 200);
    assert_eq!(view["revision"], 0);
    assert!(
        view["notice"]
            .as_str()
            .unwrap()
            .contains("не меняет способ оплаты")
    );
    assert_eq!(view["machines"][0]["id"], f.seed.machine_id.to_string());
    assert_eq!(view["machines"][0]["name"], "test");

    let sources = view["sources"].as_array().unwrap();
    let codex = sources
        .iter()
        .find(|s| s["subscription"] == "codex" && s["account"] == "work")
        .expect("codex source");
    assert_eq!(codex["subscription_label"], "ChatGPT");
    assert_eq!(codex["readings"], "missing");
    assert!(
        codex["summary"]
            .as_str()
            .unwrap()
            .contains("показаний пока нет")
    );
    assert_eq!(codex["machines"][0]["name"], "test");
    assert!(
        sources
            .iter()
            .any(|s| s["subscription"] == "kimi" && s["account"] == "work")
    );
    assert!(
        sources
            .iter()
            .any(|s| s["subscription"] == "opencode" && s["account"] == "work")
    );

    let consumers = view["consumers"].as_array().unwrap();
    let pi_codex = consumers
        .iter()
        .find(|c| c["harness"] == "pi" && c["group"]["prefix"] == "openai-codex")
        .expect("pi openai-codex consumer");
    assert_eq!(pi_codex["physical"]["provider"], "pi");
    assert_eq!(pi_codex["physical"]["account"], "work");
    assert_eq!(pi_codex["models"][0]["model"], "openai-codex/gpt-6.1-sol");
    let resolution = &pi_codex["models"][0]["resolution"];
    assert_eq!(resolution["kind"], "subscription");
    assert_eq!(resolution["subscription"], "codex");
    assert_eq!(resolution["account"], "work");
    assert_eq!(resolution["origin"]["kind"], "auto");
    assert_eq!(resolution["readings"], "missing");
    assert!(
        resolution["summary"]
            .as_str()
            .unwrap()
            .contains("показаний пока нет")
    );
    assert_eq!(pi_codex["allows_outside"], true);
    assert!(
        pi_codex["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["kind"] == "outside")
    );

    let native_codex = consumers
        .iter()
        .find(|c| c["harness"] == "codex" && c["group"]["kind"] == "native")
        .expect("native codex consumer");
    assert_eq!(native_codex["allows_outside"], false);
    let options = native_codex["options"].as_array().unwrap();
    assert_eq!(options.len(), 1);
    assert_eq!(options[0]["subscription"], "codex");
    assert_eq!(options[0]["account"], "work");
    assert_eq!(
        native_codex["models"][0]["resolution"]["subscription"],
        "codex"
    );

    let pi_kimi = consumers
        .iter()
        .find(|c| c["harness"] == "pi" && c["group"]["prefix"] == "kimi-coding")
        .expect("pi kimi consumer");
    assert_eq!(pi_kimi["allows_outside"], false, "native source is locked");
    assert_eq!(pi_kimi["options"].as_array().unwrap().len(), 1);
    assert_eq!(pi_kimi["options"][0]["subscription"], "kimi");

    let legacy = view["legacy"].as_array().unwrap();
    let bare = legacy
        .iter()
        .find(|l| l["model"] == "bare-model")
        .expect("legacy model");
    assert_eq!(bare["resolution"]["kind"], "legacy");
    assert_eq!(bare["resolution"]["reason"]["code"], "legacy_model_id");
}

#[tokio::test]
async fn preview_save_reset_replay_and_stale_conflict_do_not_mutate_on_preview() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    report(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        standard_harnesses(),
    )
    .await;
    let key = key_body(f.seed.machine_id, "pi", Some("openai-codex"));
    let action = pair_action("kimi", "work");
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    let preview_id = preview["preview_id"].as_str().unwrap().to_owned();
    assert_eq!(preview_id.len(), 64);
    assert_eq!(preview["changed"], true);
    assert!(preview["reason"].as_str().unwrap().contains("Kimi@work"));
    assert!(
        preview["notice"]
            .as_str()
            .unwrap()
            .contains("не разрешает запуск")
    );
    assert_eq!(
        preview["current"]["models"][0]["resolution"]["subscription"],
        "codex"
    );
    assert_eq!(
        preview["proposed"]["models"][0]["resolution"]["subscription"],
        "kimi"
    );
    let overrides: i64 = sqlx::query_scalar("select count(*) from quota_binding_overrides")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(overrides, 0, "preview must not write");
    let revision: i64 = sqlx::query_scalar(
        "select coalesce((select binding_revision from quota_owner_state where owner_id=$1), 0)",
    )
    .bind(f.seed.owner_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(revision, 0);

    let put_body = json!({
        "revision": 0,
        "preview_id": preview_id,
        "key": key,
        "action": action,
    });
    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-a"),
        Some(put_body.clone()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved["revision"], 1);
    let rule = saved["rules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["harness"] == "pi" && r["group"]["prefix"] == "openai-codex")
        .expect("saved rule");
    assert_eq!(rule["target"]["subscription"], "kimi");
    assert_eq!(rule["revision"], 1);
    assert_eq!(rule["orphaned"], false);
    assert_eq!(rule["reset_allowed"], true);
    let consumer = saved["consumers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["harness"] == "pi" && c["group"]["prefix"] == "openai-codex")
        .unwrap();
    assert_eq!(
        consumer["models"][0]["resolution"]["origin"]["kind"],
        "manual"
    );
    assert_eq!(consumer["models"][0]["resolution"]["subscription"], "kimi");
    let generation: i64 = sqlx::query_scalar(
        "select generation from quota_binding_generations
          where owner_id=$1 and machine_id=$2 and harness='pi'
            and group_kind='prefix' and provider_group='openai-codex'",
    )
    .bind(f.seed.owner_id)
    .bind(f.seed.machine_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(generation, 1);

    let (status, replay) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-a"),
        Some(put_body.clone()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(replay, saved, "replay returns the stored view");
    let generation_after: i64 = sqlx::query_scalar(
        "select generation from quota_binding_generations
          where owner_id=$1 and machine_id=$2 and harness='pi'
            and group_kind='prefix' and provider_group='openai-codex'",
    )
    .bind(f.seed.owner_id)
    .bind(f.seed.machine_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(generation_after, 1, "replay must not reconcile twice");
    let (status, conflict) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-a"),
        Some(json!({
            "revision": 0,
            "preview_id": preview_id,
            "key": key,
            "action": {"kind": "outside"},
        })),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(conflict["error"]["code"], "idempotency_conflict");

    let (status, stale) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-stale"),
        Some(put_body),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(stale["error"]["code"], "limit_sources_conflict");
    assert_eq!(stale["error"]["details"]["current_revision"], 1);

    let (status, preview_reset) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 1, "key": key, "action": {"kind": "auto"}})),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(preview_reset["proposed"]["rule"], Value::Null);
    let (status, reset) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-reset"),
        Some(json!({
            "revision": 1,
            "preview_id": preview_reset["preview_id"],
            "key": key,
            "action": {"kind": "auto"},
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(reset["revision"], 2);
    assert!(reset["rules"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn catalog_and_remote_target_drift_reject_stale_preview_and_hide_foreign_machine() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    report(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        standard_harnesses(),
    )
    .await;
    let remote = Uuid::now_v7();
    sqlx::query("insert into machines(id, owner_id, name) values($1,$2,'remote')")
        .bind(remote)
        .bind(f.seed.owner_id)
        .execute(&pool)
        .await
        .unwrap();
    report(
        &pool,
        f.seed.owner_id,
        remote,
        vec![harness("codex", "codex", "remote-acc", &["gpt-6.1-sol"])],
    )
    .await;
    let key = key_body(f.seed.machine_id, "pi", Some("openai-codex"));
    let action = pair_action("codex", "remote-acc");
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    let preview_id = preview["preview_id"].as_str().unwrap().to_owned();

    // Удалённая машина перестала предлагать выбранную пару: старая вкладка не должна
    // молча применить другое правило.
    report(
        &pool,
        f.seed.owner_id,
        remote,
        vec![harness("codex", "codex", "other-acc", &["gpt-6.1-sol"])],
    )
    .await;
    let (status, conflict) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-drift"),
        Some(json!({
            "revision": 0,
            "preview_id": preview_id,
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(conflict["error"]["code"], "limit_sources_conflict");
    let (status, invalid) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 422);
    assert_eq!(invalid["error"]["code"], "limit_sources_invalid");
    assert_eq!(invalid["error"]["details"]["detail"], "target_not_offered");
    let overrides: i64 = sqlx::query_scalar("select count(*) from quota_binding_overrides")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(overrides, 0);

    // Чужая машина не принимается и для сброса, даже если правило с её id лежит в строке владельца.
    let foreign_owner = Uuid::now_v7();
    let foreign_machine = Uuid::now_v7();
    sqlx::query("insert into owners(id) values($1)")
        .bind(foreign_owner)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("insert into machines(id, owner_id, name) values($1,$2,'foreign')")
        .bind(foreign_machine)
        .bind(foreign_owner)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into quota_binding_overrides
           (owner_id,machine_id,harness,group_kind,provider_group,target_kind,revision)
         values($1,$2,'codex','native','','outside',1)",
    )
    .bind(f.seed.owner_id)
    .bind(foreign_machine)
    .execute(&pool)
    .await
    .unwrap();
    let (status, foreign_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({
            "revision": 0,
            "key": key_body(foreign_machine, "codex", None),
            "action": {"kind": "auto"},
        })),
    )
    .await;
    assert_eq!(status, 422);
    assert_eq!(
        foreign_preview["error"]["details"]["detail"],
        "foreign_machine"
    );
}

#[tokio::test]
async fn orphaned_rule_is_visible_with_reset_and_preview_reports_waiting_impacts() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    report(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        standard_harnesses(),
    )
    .await;
    let conversation = f.seed.conversation_id;
    sqlx::query(
        "update conversations
            set harness='pi', model='openai-codex/gpt-6.1-sol', effort='high'
          where id=$1",
    )
    .bind(conversation)
    .execute(&pool)
    .await
    .unwrap();
    let anchor = persisted_anchor(&pool, conversation).await;
    let reset =
        DateTime::from_timestamp_millis((anchor + TimeDelta::days(2)).timestamp_millis()).unwrap();
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(conversation)
        .bind(json!([{
            "reason": "weekly_reserve",
            "provider": "codex",
            "account": "work",
            "resets_at": reset.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        }]))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update conversations set reserve_override_until=$2 where id=$1")
        .bind(conversation)
        .bind(reset)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('codex','work',970,$1,$2,true,$1,$2)
         on conflict(provider,account) do update set
           weekly_used_permille=970,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=excluded.updated_at",
    )
    .bind(reset)
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();

    let key = key_body(f.seed.machine_id, "pi", Some("openai-codex"));
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({
            "revision": 0,
            "key": key,
            "action": pair_action("kimi", "work"),
        })),
    )
    .await;
    assert_eq!(status, 200);
    let impacts = preview["impacts"].as_array().unwrap();
    assert_eq!(impacts.len(), 1);
    let impact = &impacts[0];
    assert_eq!(impact["conversation_id"], conversation.to_string());
    assert_eq!(impact["effect"], "holds_removed");
    assert_eq!(impact["reserve_revoked"], true);
    assert!(
        impact["current"]["waiting"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line.as_str().unwrap().contains("ChatGPT@work"))
    );
    assert!(impact["proposed"]["waiting"].as_array().unwrap().is_empty());
    let reason = impact["reason"].as_str().unwrap();
    assert!(reason.contains("Снимутся ожидания"));
    assert!(reason.contains("Разрешение тратить резерв будет отозвано"));
    // Предпросмотр ничего не меняет.
    let holds: sqlx::types::Json<Vec<serde_json::Value>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(holds.0.len(), 1);
    let override_until: Option<DateTime<Utc>> =
        sqlx::query_scalar("select reserve_override_until from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(override_until, Some(reset));
    let overrides: i64 = sqlx::query_scalar("select count(*) from quota_binding_overrides")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(overrides, 0);

    // Сохранение реально пересчитывает ожидающий ход и снимает старую привязку.
    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-impact"),
        Some(json!({
            "revision": 0,
            "preview_id": preview["preview_id"],
            "key": key,
            "action": pair_action("kimi", "work"),
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert!(!saved["rules"].as_array().unwrap().is_empty());
    let holds: sqlx::types::Json<Vec<serde_json::Value>> =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(holds.0.is_empty());
    let override_until: Option<DateTime<Utc>> =
        sqlx::query_scalar("select reserve_override_until from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(override_until.is_none());

    // Удаляем группу из каталога: правило остаётся видимым осиротевшим и сбрасывается.
    report(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        vec![
            harness("codex", "codex", "work", &["gpt-6.1-sol"]),
            harness("pi", "pi", "work", &["kimi-coding/k3"]),
        ],
    )
    .await;
    let (status, view) = send_json(&f, Method::GET, "/api/v1/limit-sources", None, None).await;
    assert_eq!(status, 200);
    let orphan = view["rules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["harness"] == "pi" && r["group"]["prefix"] == "openai-codex")
        .expect("orphaned rule");
    assert_eq!(orphan["availability"], "orphaned_key");
    assert_eq!(orphan["orphaned"], true);
    assert_eq!(orphan["reset_allowed"], true);
    let (status, reset_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({
            "revision": view["revision"],
            "key": key,
            "action": {"kind": "auto"},
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        reset_preview["reason"]
            .as_str()
            .unwrap()
            .contains("осиротевшее")
    );
    let (status, reset) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-orphan-reset"),
        Some(json!({
            "revision": view["revision"],
            "preview_id": reset_preview["preview_id"],
            "key": key,
            "action": {"kind": "auto"},
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert!(reset["rules"].as_array().unwrap().is_empty());

    // Прямая проверка сброса через существующий помощник остаётся рабочей для
    // осиротевшего ключа владельца.
    let key = BindingKey::new(
        f.seed.machine_id,
        "pi",
        canterlot_hub::quota_identity::ProviderGroup::Prefix("gone".into()),
    )
    .unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "insert into quota_binding_overrides
           (owner_id,machine_id,harness,group_kind,provider_group,target_kind,revision)
         values($1,$2,'pi','prefix','gone','outside',1)",
    )
    .bind(f.seed.owner_id)
    .bind(f.seed.machine_id)
    .execute(&mut *tx)
    .await
    .unwrap();
    let current_revision: i64 =
        sqlx::query_scalar("select binding_revision from quota_owner_state where owner_id=$1")
            .bind(f.seed.owner_id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    let reset = quota_store::reset_override_in_tx(&mut tx, f.seed.owner_id, &key, current_revision)
        .await
        .unwrap();
    assert!(reset.current.is_none());
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn preview_binds_material_waiting_work_and_ignores_unrelated_churn() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    report(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        standard_harnesses(),
    )
    .await;
    let conv = f.seed.conversation_id;
    sqlx::query(
        "update conversations
            set harness='pi', model='openai-codex/gpt-6.1-sol', effort='high'
          where id=$1",
    )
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
    let key = key_body(f.seed.machine_id, "pi", Some("openai-codex"));
    let action = pair_action("kimi", "work");
    let (status, first) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(first["changed"], true);
    assert!(first["impacts"].as_array().unwrap().is_empty());
    let first_id = first["preview_id"].as_str().unwrap().to_owned();

    // Новый ожидающий разговор в той же группе меняет эффект после предпросмотра.
    let second =
        canterlot_hub::testkit::seed_conversation(&pool, f.seed.owner_id, f.seed.machine_id).await;
    sqlx::query(
        "update conversations
            set harness='pi', model='openai-codex/gpt-6.1-sol', effort='high'
          where id=$1",
    )
    .bind(second)
    .execute(&pool)
    .await
    .unwrap();
    let input_b = support::input(&pool, f.seed.owner_id, second, "queued-b").await;
    let (status, stale) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-material-1"),
        Some(json!({"revision": 0, "preview_id": first_id, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(stale["error"]["code"], "limit_sources_conflict");

    let (status, second_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    let impacts = second_preview["impacts"].as_array().unwrap();
    assert_eq!(impacts.len(), 1);
    assert_eq!(impacts[0]["conversation_id"], second.to_string());
    assert_eq!(impacts[0]["queued_inputs"], 1);
    let second_id = second_preview["preview_id"].as_str().unwrap().to_owned();
    assert_ne!(second_id, first_id);

    // Замена одного ожидающего ввода другим при том же количестве — дрейф.
    let input_c = support::input(&pool, f.seed.owner_id, second, "queued-c").await;
    sqlx::query("delete from inputs where id=$1")
        .bind(input_b.input_id)
        .execute(&pool)
        .await
        .unwrap();
    let (status, stale) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-material-2"),
        Some(json!({"revision": 0, "preview_id": second_id, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(stale["error"]["code"], "limit_sources_conflict");
    let overrides: i64 = sqlx::query_scalar("select count(*) from quota_binding_overrides")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(overrides, 0);
    let revision: i64 = sqlx::query_scalar(
        "select coalesce((select binding_revision from quota_owner_state where owner_id=$1), 0)",
    )
    .bind(f.seed.owner_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(revision, 0);

    // Заголовок и постороннее показание без смены действий не инвалидируют предпросмотр.
    let (status, third_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    let third_id = third_preview["preview_id"].as_str().unwrap().to_owned();
    let anchor = persisted_anchor(&pool, second).await;
    sqlx::query("update conversations set title='renamed after preview' where id=$1")
        .bind(second)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,five_hour_used_permille,
                                     five_hour_observed_at,weekly_reserve_active,updated_at)
         values('codex','work',123,321,$1,false,$1)
         on conflict(provider,account) do update set
           five_hour_used_permille=321, five_hour_observed_at=$1, updated_at=$1",
    )
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-material-3"),
        Some(json!({"revision": 0, "preview_id": third_id, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved["revision"], 1);

    // Исчезновение ожидающей работы тоже меняет эффект.
    let (status, reset_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 1, "key": key, "action": {"kind": "auto"}})),
    )
    .await;
    assert_eq!(status, 200);
    let reset_id = reset_preview["preview_id"].as_str().unwrap().to_owned();
    sqlx::query("delete from inputs where id=$1")
        .bind(input_c.input_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "update queue_state set hold_reasons='[]', pause_reasons='[]' where conversation_id=$1",
    )
    .bind(second)
    .execute(&pool)
    .await
    .unwrap();
    let (status, stale) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-material-reset-old"),
        Some(json!({
            "revision": 1,
            "preview_id": reset_id,
            "key": key,
            "action": {"kind": "auto"},
        })),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(stale["error"]["code"], "limit_sources_conflict");
    let rules: i64 = sqlx::query_scalar("select count(*) from quota_binding_overrides")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rules, 1);
    let (status, fresh_reset) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 1, "key": key, "action": {"kind": "auto"}})),
    )
    .await;
    assert_eq!(status, 200);
    let (status, reset) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-material-reset-new"),
        Some(json!({
            "revision": 1,
            "preview_id": fresh_reset["preview_id"],
            "key": key,
            "action": {"kind": "auto"},
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(reset["revision"], 2);
}

#[tokio::test]
async fn identical_manual_assignment_is_noop_and_auto_to_manual_same_pair_is_change() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    report(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        standard_harnesses(),
    )
    .await;
    let conv = f.seed.conversation_id;
    sqlx::query(
        "update conversations
            set harness='pi', model='openai-codex/gpt-6.1-sol', effort='high'
          where id=$1",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    let key = key_body(f.seed.machine_id, "pi", Some("openai-codex"));
    let action = pair_action("codex", "work");
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        preview["changed"], true,
        "auto to manual same pair is a change"
    );
    assert_eq!(
        preview["current"]["models"][0]["resolution"]["origin"]["kind"],
        "auto"
    );
    assert_eq!(
        preview["proposed"]["models"][0]["resolution"]["origin"]["kind"],
        "manual"
    );
    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-auto-manual"),
        Some(json!({
            "revision": 0,
            "preview_id": preview["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved["revision"], 1);

    let anchor = persisted_anchor(&pool, conv).await;
    let episode = Uuid::now_v7();
    let reset = anchor + TimeDelta::days(2);
    sqlx::query(
        "insert into quota_episodes(id,owner_id,subscription,account,kind,window_kind,
                                    resets_at,config_generation,state,opened_at)
         values($1,$2,'codex','work','weekly_reserve','weekly',$3,0,'active',$4)",
    )
    .bind(episode)
    .bind(f.seed.owner_id)
    .bind(reset)
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    let grant = Uuid::now_v7();
    sqlx::query(
        "insert into quota_reserve_grants
           (id,owner_id,conversation_id,subscription,account,window_kind,episode_id,
            binding_machine_id,binding_harness,binding_group_kind,binding_provider_group,
            binding_physical_account,binding_generation,override_revision,config_generation,
            conversation_generation,hold_generation,granted_at,expires_at)
         values($1,$2,$3,'codex','work','weekly',$4,$5,'pi','prefix','openai-codex',
                'work',1,1,0,0,0,$6,$7)",
    )
    .bind(grant)
    .bind(f.seed.owner_id)
    .bind(conv)
    .bind(episode)
    .bind(f.seed.machine_id)
    .bind(anchor)
    .bind(reset)
    .execute(&pool)
    .await
    .unwrap();
    let wake = Uuid::now_v7();
    sqlx::query(
        "insert into scheduled_jobs
           (id,kind,owner_id,conversation_id,run_at,state,payload,created_at,updated_at)
         values($1,'wake',$2,$3,$4,'pending',$5,$6,$6)",
    )
    .bind(wake)
    .bind(f.seed.owner_id)
    .bind(conv)
    .bind(reset)
    .bind(json!({
        "provider": "codex",
        "account": "work",
        "window": "weekly",
        "hold_key": "weekly:codex@work",
        "verified": true,
        "resets_at": reset.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    }))
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    let generation_before: i64 = sqlx::query_scalar(
        "select generation from quota_binding_generations
          where owner_id=$1 and machine_id=$2 and harness='pi'
            and group_kind='prefix' and provider_group='openai-codex'",
    )
    .bind(f.seed.owner_id)
    .bind(f.seed.machine_id)
    .fetch_one(&pool)
    .await
    .unwrap();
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
    if let Some(impact) = noop_preview["impacts"].as_array().unwrap().first() {
        assert_eq!(impact["effect"], "unchanged");
        assert_eq!(impact["reserve_revoked"], false);
        assert_eq!(impact["wakes_cancelled"], 0);
    }
    let (status, noop) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-noop"),
        Some(json!({
            "revision": 1,
            "preview_id": noop_preview["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        noop["revision"], 1,
        "identical manual target must not advance revision"
    );
    let rule = noop["rules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|rule| rule["harness"] == "pi" && rule["group"]["prefix"] == "openai-codex")
        .expect("rule kept");
    assert_eq!(rule["revision"], 1);
    let revoked: Option<DateTime<Utc>> =
        sqlx::query_scalar("select revoked_at from quota_reserve_grants where id=$1")
            .bind(grant)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(revoked.is_none(), "no-op must not revoke grant");
    let wake_state: String = sqlx::query_scalar("select state from scheduled_jobs where id=$1")
        .bind(wake)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(wake_state, "pending", "no-op must not cancel timer");
    let generation_after: i64 = sqlx::query_scalar(
        "select generation from quota_binding_generations
          where owner_id=$1 and machine_id=$2 and harness='pi'
            and group_kind='prefix' and provider_group='openai-codex'",
    )
    .bind(f.seed.owner_id)
    .bind(f.seed.machine_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(generation_after, generation_before);
}

#[tokio::test]
async fn preview_projects_active_reserve_and_reports_reattached_timer() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    report(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        standard_harnesses(),
    )
    .await;
    let conv = f.seed.conversation_id;
    sqlx::query(
        "update conversations
            set harness='pi', model='openai-codex/gpt-6.1-sol', effort='high'
          where id=$1",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    let anchor = persisted_anchor(&pool, conv).await;
    let reset = anchor + TimeDelta::days(2);
    let wake_at = anchor + TimeDelta::hours(2);
    let key = key_body(f.seed.machine_id, "pi", Some("openai-codex"));
    let action = pair_action("codex", "work");
    sqlx::query(
        "update queue_state set hold_reasons=$2, pause_reasons=$3 where conversation_id=$1",
    )
    .bind(conv)
    .bind(json!([{
        "reason": "quota_exhausted",
        "provider": "codex",
        "account": "work",
        "window": "five_hour",
        "wake_at": wake_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    }]))
    .bind(json!([{"reason": "user_stop"}]))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into quota_hold_epochs(owner_id,conversation_id,reason_key,generation,updated_at)
         values($1,$2,'quota:codex@work:five_hour',1,$3)",
    )
    .bind(f.seed.owner_id)
    .bind(conv)
    .bind(anchor)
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
    .bind(conv)
    .bind(wake_at)
    .bind(json!({
        "provider": "codex",
        "account": "work",
        "window": "five_hour",
        "hold_key": "quota:codex@work:five_hour",
        "resets_at": wake_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    }))
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    let impact = &preview["impacts"][0];
    assert_eq!(impact["wakes_cancelled"], 0);
    assert_eq!(impact["proposed"]["other_waiting"], true);
    assert!(
        impact["reason"]
            .as_str()
            .unwrap()
            .contains("пересозданы: 1")
    );
    assert!(
        impact["proposed"]["waiting"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line.as_str().unwrap().contains("ChatGPT@work"))
    );
    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-reattach"),
        Some(json!({
            "revision": 0,
            "preview_id": preview["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved["revision"], 1);
    let old_state: String = sqlx::query_scalar("select state from scheduled_jobs where id=$1")
        .bind(old_wake)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(old_state, "cancelled");
    let new_pending: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'='quota:codex@work:five_hour'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        new_pending, 1,
        "matching timer is reattached, not permanently gone"
    );
    let holds: Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conv)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(holds.as_array().unwrap().iter().any(|hold| {
        hold["reason"] == "quota_exhausted"
            && hold["provider"] == "codex"
            && hold["window"] == "five_hour"
    }));

    // Активный недельный резерв на новой цели создаёт удержание даже без прежней очереди.
    sqlx::query(
        "update queue_state set hold_reasons='[]', pause_reasons='[]' where conversation_id=$1",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('claude','owner',970,$1,$2,true,$1,$2)
         on conflict(provider,account) do update set
           weekly_used_permille=970,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,updated_at=$2",
    )
    .bind(reset)
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    let (status, reserve_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 1, "key": key, "action": pair_action("claude", "owner")})),
    )
    .await;
    assert_eq!(status, 200);
    let impact = reserve_preview["impacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|impact| impact["conversation_id"] == conv.to_string())
        .expect("new waiting impact from active reserve");
    assert_eq!(impact["effect"], "hold_added");
    assert!(
        impact["proposed"]["waiting"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line.as_str().unwrap().contains("owner"))
    );
    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-active-reserve"),
        Some(json!({
            "revision": 1,
            "preview_id": reserve_preview["preview_id"],
            "key": key,
            "action": pair_action("claude", "owner"),
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved["revision"], 2);
    let holds: Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conv)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(holds.as_array().unwrap().iter().any(|hold| {
        hold["reason"] == "weekly_reserve"
            && hold["provider"] == "claude"
            && hold
                .get("account")
                .and_then(Value::as_str)
                .unwrap_or("owner")
                == "owner"
    }));
}

#[tokio::test]
async fn transaction_barriers_reject_join_and_queue_drift_without_writes() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    report(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        standard_harnesses(),
    )
    .await;
    let conv = f.seed.conversation_id;
    sqlx::query(
        "update conversations
            set harness='pi', model='kimi-coding/k3', effort='high'
          where id=$1",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    let _input = support::input(&pool, f.seed.owner_id, conv, "outside-group").await;
    let key = key_body(f.seed.machine_id, "pi", Some("openai-codex"));
    let action = pair_action("kimi", "work");
    let anchor = persisted_anchor(&pool, conv).await;
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_reserve_active,updated_at)
         values('codex','work',100,false,$1)
         on conflict(provider,account) do update set weekly_reserve_active=false, updated_at=$1",
    )
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    assert!(preview["impacts"].as_array().unwrap().is_empty());
    let preview_id = preview["preview_id"].as_str().unwrap().to_owned();

    let mut barrier = pool.begin().await.unwrap();
    sqlx::query(
        "select provider from provider_limits where provider='codex' and account='work' for update",
    )
    .fetch_one(&mut *barrier)
    .await
    .unwrap();
    let barrier_pid = pid(&mut barrier).await;
    let client = f.client.clone();
    let put_key = key.clone();
    let put_action = action.clone();
    let put = tokio::spawn(async move {
        let body = json!({
            "revision": 0,
            "preview_id": preview_id,
            "key": put_key,
            "action": put_action,
        });
        let response = client
            .send(
                Method::PUT,
                "/api/v1/limit-sources",
                Some("race-join"),
                Some(body),
            )
            .await;
        (
            response.status.as_u16(),
            serde_json::from_slice::<Value>(&response.body).unwrap_or(Value::Null),
        )
    });
    waiting_behind(&pool, barrier_pid, 1).await;
    sqlx::query(
        "update conversations
            set harness='pi', model='openai-codex/gpt-6.1-sol'
          where id=$1",
    )
    .bind(conv)
    .execute(&mut *barrier)
    .await
    .unwrap();
    barrier.commit().await.unwrap();
    let (status, conflict) = put.await.unwrap();
    assert_eq!(status, 409);
    assert_eq!(conflict["error"]["code"], "limit_sources_conflict");
    let overrides: i64 = sqlx::query_scalar("select count(*) from quota_binding_overrides")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(overrides, 0);
    let revision: i64 = sqlx::query_scalar(
        "select coalesce((select binding_revision from quota_owner_state where owner_id=$1), 0)",
    )
    .bind(f.seed.owner_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(revision, 0);
    let queued: i64 = sqlx::query_scalar(
        "select count(*) from inputs where conversation_id=$1 and state='queued'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(queued, 1);

    // Повтор с новым ключом и свежим предпросмотром применяет привязку и пересчитывает группу.
    let (status, fresh) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(fresh["impacts"].as_array().unwrap().len(), 1);
    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("race-join-fresh"),
        Some(json!({
            "revision": 0,
            "preview_id": fresh["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved["revision"], 1);

    // Очередь меняется, пока запись ждёт замок очереди после раннего снимка.
    let second =
        canterlot_hub::testkit::seed_conversation(&pool, f.seed.owner_id, f.seed.machine_id).await;
    sqlx::query(
        "update conversations
            set harness='pi', model='openai-codex/gpt-6.1-sol', effort='high'
          where id=$1",
    )
    .bind(second)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "update queue_state set hold_reasons='[]', pause_reasons='[]' where conversation_id=$1",
    )
    .bind(second)
    .execute(&pool)
    .await
    .unwrap();
    let _second_input = support::input(&pool, f.seed.owner_id, second, "queue-barrier").await;
    let (status, queue_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 1, "key": key, "action": {"kind": "auto"}})),
    )
    .await;
    assert_eq!(status, 200);
    let queue_preview_id = queue_preview["preview_id"].as_str().unwrap().to_owned();
    let mut barrier = pool.begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(second)
        .fetch_one(&mut *barrier)
        .await
        .unwrap();
    let barrier_pid = pid(&mut barrier).await;
    let client = f.client.clone();
    let put_key = key.clone();
    let put = tokio::spawn(async move {
        let body = json!({
            "revision": 1,
            "preview_id": queue_preview_id,
            "key": put_key,
            "action": {"kind": "auto"},
        });
        let response = client
            .send(
                Method::PUT,
                "/api/v1/limit-sources",
                Some("race-queue"),
                Some(body),
            )
            .await;
        (
            response.status.as_u16(),
            serde_json::from_slice::<Value>(&response.body).unwrap_or(Value::Null),
        )
    });
    waiting_behind(&pool, barrier_pid, 1).await;
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(second)
        .bind(json!([{
            "reason": "weekly_reserve",
            "provider": "kimi",
            "account": "work",
            "resets_at": (anchor + TimeDelta::days(3)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        }]))
        .execute(&mut *barrier)
        .await
        .unwrap();
    barrier.commit().await.unwrap();
    let (status, conflict) = put.await.unwrap();
    assert_eq!(status, 409);
    assert_eq!(conflict["error"]["code"], "limit_sources_conflict");
    let revision: i64 =
        sqlx::query_scalar("select binding_revision from quota_owner_state where owner_id=$1")
            .bind(f.seed.owner_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        revision, 1,
        "queue drift leaves the committed rule untouched"
    );
    let hold: Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(second)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(hold[0]["reason"], "weekly_reserve");
}

fn assigned_gate() -> GateInputs {
    GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into(), "instructions_v1".into()],
    }
}

async fn command_row(pool: &PgPool, command_id: Uuid) -> outbox::CommandRow {
    sqlx::query_as::<_, outbox::CommandRow>(
        "select id, machine_id, conversation_id, execution_id, execution_generation,
                kind, payload, dispatch_attempt
           from commands where id=$1",
    )
    .bind(command_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn live_assigned_command(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    conversation: Uuid,
    anchor: DateTime<Utc>,
) -> (Uuid, Uuid, i64) {
    let execution = executions::start(pool, owner, conversation, Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, execution.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    sqlx::query(
        "update queue_state set hold_reasons='[]', pause_reasons='[]' where conversation_id=$1",
    )
    .bind(conversation)
    .execute(pool)
    .await
    .unwrap();
    let _input = submit_input(
        pool,
        SubmitInput {
            owner_id: owner,
            conversation_id: conversation,
            idempotency_key: format!("assigned-turn-{conversation}"),
            content: vec![ContentBlock::Text {
                text: "synthetic turn".into(),
            }],
            received_at: anchor,
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap();
    let DispatchOutcome::Dispatched { command_id, .. } =
        dispatch_next(pool, conversation, assigned_gate(), Uuid::now_v7())
            .await
            .unwrap()
    else {
        panic!("assigned input must dispatch");
    };
    let claimed = outbox::claim_for_send(pool, &command_row(pool, command_id).await)
        .await
        .unwrap()
        .expect("first claim");
    assert!(claimed.newly_claimed);
    let _ = machine;
    (command_id, execution.execution_id, execution.generation)
}

#[allow(clippy::too_many_arguments)]
async fn assigned_limit_fact(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    conversation: Uuid,
    execution_id: Uuid,
    command_id: Uuid,
    provider: &str,
    account: &str,
    reset: DateTime<Utc>,
    now: DateTime<Utc>,
) -> limits::LimitReachedEffect {
    let mut tx = pool.begin().await.unwrap();
    let effect = limits::on_limit_reached_in_tx(
        &mut tx,
        owner,
        &ExecutionRef {
            execution_id,
            conversation_id: conversation,
            machine_id: machine,
        },
        &LimitReached {
            execution_id: execution_id.to_string(),
            provider: provider.into(),
            window: LimitWindow::FiveHour as i32,
            resets_at_ms: reset.timestamp_millis() as u64,
            input_command_id: command_id.to_string(),
            account: account.into(),
            model: String::new(),
        },
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    effect
}

#[tokio::test]
async fn preview_and_put_keep_current_typed_quota_hold_and_reattach_timer() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    report(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        standard_harnesses(),
    )
    .await;
    let conv = f.seed.conversation_id;
    let owner = f.seed.owner_id;
    let machine = f.seed.machine_id;
    let anchor = persisted_anchor(&pool, conv).await;
    sqlx::query(
        "update conversations
            set harness='pi', model='openai-codex/gpt-6.1-sol', effort='high', crunch_enabled=true
          where id=$1",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    let (command_id, execution_id, _) =
        live_assigned_command(&pool, owner, machine, conv, anchor).await;
    let reset = anchor + TimeDelta::hours(2);
    let effect = assigned_limit_fact(
        &pool,
        owner,
        machine,
        conv,
        execution_id,
        command_id,
        "pi",
        "work",
        reset,
        anchor,
    )
    .await;
    assert!(matches!(effect, limits::LimitReachedEffect::Held { .. }));
    let (old_job, old_payload, old_run_at): (Uuid, Value, DateTime<Utc>) = sqlx::query_as(
        "select id,payload,run_at from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'='quota:codex@work:five_hour'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    let state_before: (i64, String) = sqlx::query_as(
        "select hold_generation,effective_key from quota_conversation_state
          where conversation_id=$1 and owner_id=$2",
    )
    .bind(conv)
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    let wake_epoch_rows: i64 = sqlx::query_scalar(
        "select count(*) from quota_wake_epochs where job_id=$1 and owner_id=$2",
    )
    .bind(old_job)
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(wake_epoch_rows, 1, "typed wake epoch must exist");
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        quota_store::wake_epoch_matches_current_in_tx(
            &mut conn,
            owner,
            conv,
            old_job,
            "quota:codex@work:five_hour",
        )
        .await
        .unwrap(),
        WakeEpochCheck::Current,
        "precondition: the pending typed wake is current"
    );
    drop(conn);
    let resume_before: bool =
        sqlx::query_scalar("select resume_pending from conversations where id=$1")
            .bind(conv)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(resume_before);

    let key = key_body(machine, "pi", Some("openai-codex"));
    let action = pair_action("codex", "work");
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(preview["changed"], true);
    let impact = &preview["impacts"][0];
    assert_eq!(impact["conversation_id"], conv.to_string());
    assert_eq!(impact["effect"], "target_changed");
    assert_eq!(impact["reserve_revoked"], false);
    assert_eq!(
        impact["wakes_cancelled"], 0,
        "the timer is reattached, not lost"
    );
    let waiting = impact["proposed"]["waiting"].as_array().unwrap();
    assert!(
        waiting
            .iter()
            .any(|line| line.as_str().unwrap().contains("ChatGPT@work")),
        "still-held exhaustion must remain in proposed waiting: {waiting:?}"
    );
    let reason = impact["reason"].as_str().unwrap();
    assert!(reason.contains("пересозданы: 1"), "{reason}");
    assert!(reason.contains("автопродолжение"), "{reason}");
    assert!(!reason.contains("Снимутся ожидания"), "{reason}");
    // Предпросмотр ничего не меняет.
    let still_pending: String = sqlx::query_scalar("select state from scheduled_jobs where id=$1")
        .bind(old_job)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(still_pending, "pending");
    let resume_after_preview: bool =
        sqlx::query_scalar("select resume_pending from conversations where id=$1")
            .bind(conv)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(resume_after_preview);
    let state_after_preview: (i64, String) = sqlx::query_as(
        "select hold_generation,effective_key from quota_conversation_state
          where conversation_id=$1 and owner_id=$2",
    )
    .bind(conv)
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state_after_preview, state_before);

    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-current-wake"),
        Some(json!({
            "revision": 0,
            "preview_id": preview["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved["revision"], 1);
    let old_state: String = sqlx::query_scalar("select state from scheduled_jobs where id=$1")
        .bind(old_job)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(old_state, "cancelled");
    let pending: Vec<(Uuid, DateTime<Utc>, Value)> = sqlx::query_as(
        "select id,run_at,payload from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'='quota:codex@work:five_hour'",
    )
    .bind(conv)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        pending.len(),
        1,
        "exactly one valid timer for retained hold"
    );
    assert_ne!(pending[0].0, old_job);
    assert_eq!(pending[0].1, old_run_at);
    assert_eq!(pending[0].2, old_payload);
    let holds: Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conv)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(holds.as_array().unwrap().iter().any(|hold| {
        hold["reason"] == "quota_exhausted"
            && hold["provider"] == "codex"
            && hold["account"] == "work"
            && hold["window"] == "five_hour"
    }));
    let resume_after: bool =
        sqlx::query_scalar("select resume_pending from conversations where id=$1")
            .bind(conv)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!resume_after, "resume_pending cleared as preview promised");
    let wake_inputs: i64 = sqlx::query_scalar(
        "select count(*) from inputs where conversation_id=$1 and idempotency_key like 'wake:%'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(wake_inputs, 0, "no premature wake dispatch");
    let state_after: (i64, String) = sqlx::query_as(
        "select hold_generation,effective_key from quota_conversation_state
          where conversation_id=$1 and owner_id=$2",
    )
    .bind(conv)
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state_after.0, state_before.0 + 1);
}

#[tokio::test]
async fn preview_and_put_keep_matching_unmetered_outside_hold_and_timer() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    report(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        vec![
            harness("codex", "codex", "work", &["gpt-6.1-sol"]),
            harness(
                "pi",
                "pi",
                "work",
                &["kimi-coding/k3", "openai-codex/gpt-6.1-sol", "openai/gpt-x"],
            ),
            harness(
                "opencode",
                "opencode",
                "work",
                &["opencode-go/glm", "opencode/glm"],
            ),
            harness("claude_code", "claude", "owner", &["opus"]),
        ],
    )
    .await;
    let conv = f.seed.conversation_id;
    let owner = f.seed.owner_id;
    let machine = f.seed.machine_id;
    let anchor = persisted_anchor(&pool, conv).await;
    sqlx::query(
        "update conversations
            set harness='pi', model='openai/gpt-x', effort='high', crunch_enabled=true
          where id=$1",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    let (command_id, execution_id, _) =
        live_assigned_command(&pool, owner, machine, conv, anchor).await;
    let reset = anchor + TimeDelta::hours(2);
    let effect = assigned_limit_fact(
        &pool,
        owner,
        machine,
        conv,
        execution_id,
        command_id,
        "pi",
        "work",
        reset,
        anchor,
    )
    .await;
    assert!(matches!(effect, limits::LimitReachedEffect::Held { .. }));
    let old_job: Uuid = sqlx::query_scalar(
        "select id from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'='quota:pi@work:five_hour'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        quota_store::wake_epoch_matches_current_in_tx(
            &mut conn,
            owner,
            conv,
            old_job,
            "quota:pi@work:five_hour",
        )
        .await
        .unwrap(),
        WakeEpochCheck::Current
    );
    drop(conn);
    let key = key_body(machine, "pi", Some("openai"));
    let action = json!({"kind": "outside"});
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    let impact = &preview["impacts"][0];
    assert_eq!(impact["conversation_id"], conv.to_string());
    assert_eq!(impact["wakes_cancelled"], 0);
    let waiting = impact["proposed"]["waiting"].as_array().unwrap();
    assert!(
        waiting
            .iter()
            .any(|line| line.as_str().unwrap().contains("pi@work")),
        "unmetered local hold remains held: {waiting:?}"
    );
    assert!(
        !impact["reason"]
            .as_str()
            .unwrap()
            .contains("Снимутся ожидания")
    );
    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-outside-current-wake"),
        Some(json!({
            "revision": 0,
            "preview_id": preview["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved["revision"], 1);
    let old_state: String = sqlx::query_scalar("select state from scheduled_jobs where id=$1")
        .bind(old_job)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(old_state, "cancelled");
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'='quota:pi@work:five_hour'
            and payload->>'unmetered'='true'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending, 1);
    let holds: Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conv)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(holds.as_array().unwrap().iter().any(|hold| {
        hold["reason"] == "quota_exhausted"
            && hold["provider"] == "pi"
            && hold["account"] == "work"
            && hold["unmetered"] == true
    }));
}

#[tokio::test]
async fn preview_and_put_remove_legacy_untyped_hold_without_reattaching_timer() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    report(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        standard_harnesses(),
    )
    .await;
    let conv = f.seed.conversation_id;
    let anchor = persisted_anchor(&pool, conv).await;
    sqlx::query(
        "update conversations
            set harness='pi', model='openai-codex/gpt-6.1-sol', effort='high'
          where id=$1",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    let wake_at = anchor + TimeDelta::hours(2);
    sqlx::query(
        "update queue_state set hold_reasons=$2, pause_reasons='[]' where conversation_id=$1",
    )
    .bind(conv)
    .bind(json!([{
        "reason": "quota_exhausted",
        "provider": "codex",
        "account": "work",
        "window": "five_hour",
        "wake_at": wake_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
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
    .bind(conv)
    .bind(wake_at)
    .bind(json!({
        "provider": "codex",
        "account": "work",
        "window": "five_hour",
        "hold_key": "quota:codex@work:five_hour",
        "resets_at": wake_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    }))
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    let key = key_body(f.seed.machine_id, "pi", Some("openai-codex"));
    let action = pair_action("codex", "work");
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    let impact = &preview["impacts"][0];
    assert_eq!(impact["effect"], "holds_removed");
    assert_eq!(impact["wakes_cancelled"], 1);
    assert!(impact["proposed"]["waiting"].as_array().unwrap().is_empty());
    let (status, _) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-legacy-remove"),
        Some(json!({
            "revision": 0,
            "preview_id": preview["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200);
    let holds: Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conv)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(holds.as_array().unwrap().is_empty());
    let pending: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending, 0);
}

#[tokio::test]
async fn binding_put_ignores_unrelated_same_harness_conversation_locks_and_stored_drift() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    report(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        standard_harnesses(),
    )
    .await;
    let conv = f.seed.conversation_id;
    let anchor = persisted_anchor(&pool, conv).await;
    sqlx::query(
        "update conversations
            set harness='pi', model='openai-codex/gpt-6.1-sol', effort='high'
          where id=$1",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    let other =
        canterlot_hub::testkit::seed_conversation(&pool, f.seed.owner_id, f.seed.machine_id).await;
    sqlx::query(
        "update conversations
            set harness='pi', model='kimi-coding/k3', effort='high'
          where id=$1",
    )
    .bind(other)
    .execute(&pool)
    .await
    .unwrap();
    let other_hold = json!([{
        "reason": "weekly_reserve",
        "provider": "claude",
        "account": "owner",
        "resets_at": (anchor + TimeDelta::days(2)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    }]);
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(other)
        .bind(other_hold.clone())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into quota_conversation_state
           (conversation_id,owner_id,hold_generation,effective_key,updated_at)
         values($1,$2,5,'stale-unrelated-signature',$3)",
    )
    .bind(other)
    .bind(f.seed.owner_id)
    .bind(anchor)
    .execute(&pool)
    .await
    .unwrap();
    let key = key_body(f.seed.machine_id, "pi", Some("openai-codex"));
    let action = pair_action("claude", "owner");
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    let preview_id = preview["preview_id"].as_str().unwrap().to_owned();

    let mut barrier = pool.begin().await.unwrap();
    sqlx::query("select id from conversations where id=$1 for no key update")
        .bind(other)
        .fetch_one(&mut *barrier)
        .await
        .unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(other)
        .fetch_one(&mut *barrier)
        .await
        .unwrap();
    let barrier_pid = pid(&mut barrier).await;
    let done = Arc::new(AtomicBool::new(false));
    let done_task = done.clone();
    let client = f.client.clone();
    let put_key = key.clone();
    let put_action = action.clone();
    let put = tokio::spawn(async move {
        let response = client
            .send(
                Method::PUT,
                "/api/v1/limit-sources",
                Some("bind-no-unrelated-wait"),
                Some(json!({
                    "revision": 0,
                    "preview_id": preview_id,
                    "key": put_key,
                    "action": put_action,
                })),
            )
            .await;
        done_task.store(true, Ordering::SeqCst);
        (
            response.status.as_u16(),
            serde_json::from_slice::<Value>(&response.body).unwrap_or(Value::Null),
        )
    });
    finishes_without_waiting(&pool, barrier_pid, &done).await;
    let (status, saved) = put.await.unwrap();
    barrier.rollback().await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(saved["revision"], 1);
    let other_state: (i64, String) = sqlx::query_as(
        "select hold_generation,effective_key from quota_conversation_state
          where conversation_id=$1",
    )
    .bind(other)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(other_state, (5, "stale-unrelated-signature".to_owned()));
    let other_holds_now: Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(other)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(other_holds_now, other_hold);
}

#[tokio::test]
async fn binding_put_does_not_create_missing_provider_rows_and_uses_pair_advisory() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    report(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        standard_harnesses(),
    )
    .await;
    let conv = f.seed.conversation_id;
    sqlx::query(
        "update conversations
            set harness='pi', model='openai-codex/gpt-6.1-sol', effort='high'
          where id=$1",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    let before: i64 = sqlx::query_scalar("select count(*) from provider_limits")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(before, 0);
    let key = key_body(f.seed.machine_id, "pi", Some("openai-codex"));
    let outside = json!({"kind": "outside"});
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": outside})),
    )
    .await;
    assert_eq!(status, 200);
    let (status, _) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("bind-outside-no-rows"),
        Some(json!({
            "revision": 0,
            "preview_id": preview["preview_id"],
            "key": key,
            "action": outside,
        })),
    )
    .await;
    assert_eq!(status, 200);
    let after: i64 = sqlx::query_scalar("select count(*) from provider_limits")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        after, before,
        "binding settings must not create placeholder provider rows, including physical Pi"
    );

    let (status, second_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 1, "key": key, "action": pair_action("claude", "owner")})),
    )
    .await;
    assert_eq!(status, 200);
    let preview_id = second_preview["preview_id"].as_str().unwrap().to_owned();
    let mut barrier = pool.begin().await.unwrap();
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended(
            'canterlot:limit-pair:' || $1::text || ':claude:owner', 0))",
    )
    .bind(f.seed.owner_id)
    .execute(&mut *barrier)
    .await
    .unwrap();
    let barrier_pid = pid(&mut barrier).await;
    let client = f.client.clone();
    let put_key = key.clone();
    let put = tokio::spawn(async move {
        let response = client
            .send(
                Method::PUT,
                "/api/v1/limit-sources",
                Some("bind-missing-row-advisory"),
                Some(json!({
                    "revision": 1,
                    "preview_id": preview_id,
                    "key": put_key,
                    "action": pair_action("claude", "owner"),
                })),
            )
            .await;
        (
            response.status.as_u16(),
            serde_json::from_slice::<Value>(&response.body).unwrap_or(Value::Null),
        )
    });
    waiting_behind(&pool, barrier_pid, 1).await;
    barrier.commit().await.unwrap();
    let (status, saved) = put.await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(saved["revision"], 2);
    let count_after_advisory: i64 = sqlx::query_scalar("select count(*) from provider_limits")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count_after_advisory, 0);
}

#[tokio::test]
async fn binding_put_rechecks_absent_pair_row_and_rejects_first_observation_drift() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    report(
        &pool,
        f.seed.owner_id,
        f.seed.machine_id,
        standard_harnesses(),
    )
    .await;
    let conv = f.seed.conversation_id;
    let anchor = persisted_anchor(&pool, conv).await;
    sqlx::query(
        "update conversations
            set harness='pi', model='openai-codex/gpt-6.1-sol', effort='high'
          where id=$1",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    let key = key_body(f.seed.machine_id, "pi", Some("openai-codex"));
    let action = pair_action("codex", "work");
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    let preview_id = preview["preview_id"].as_str().unwrap().to_owned();
    let mut barrier = pool.begin().await.unwrap();
    let reset = anchor + TimeDelta::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('codex','work',960,$1,$2,true,$1,$2)",
    )
    .bind(reset)
    .bind(anchor)
    .execute(&mut *barrier)
    .await
    .unwrap();
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended(
            'canterlot:limit-pair:' || $1::text || ':codex:work', 0))",
    )
    .bind(f.seed.owner_id)
    .execute(&mut *barrier)
    .await
    .unwrap();
    let barrier_pid = pid(&mut barrier).await;
    let client = f.client.clone();
    let put_key = key.clone();
    let put_action = action.clone();
    let put = tokio::spawn(async move {
        let response = client
            .send(
                Method::PUT,
                "/api/v1/limit-sources",
                Some("bind-first-observation-race"),
                Some(json!({
                    "revision": 0,
                    "preview_id": preview_id,
                    "key": put_key,
                    "action": put_action,
                })),
            )
            .await;
        (
            response.status.as_u16(),
            serde_json::from_slice::<Value>(&response.body).unwrap_or(Value::Null),
        )
    });
    waiting_behind(&pool, barrier_pid, 1).await;
    barrier.commit().await.unwrap();
    let (status, conflict) = put.await.unwrap();
    assert_eq!(status, 409);
    assert_eq!(conflict["error"]["code"], "limit_sources_conflict");
    let overrides: i64 = sqlx::query_scalar("select count(*) from quota_binding_overrides")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(overrides, 0);
    let revision: i64 = sqlx::query_scalar(
        "select coalesce((select binding_revision from quota_owner_state where owner_id=$1), 0)",
    )
    .bind(f.seed.owner_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(revision, 0);
    let rows: i64 = sqlx::query_scalar(
        "select count(*) from provider_limits where provider='codex' and account='work'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 1, "only the fixture observation row exists");
}

fn pi_harnesses_with_openai() -> Vec<HarnessInfo> {
    let mut harnesses = standard_harnesses();
    harnesses[1] = harness(
        "pi",
        "pi",
        "work",
        &[
            "kimi-coding/k3",
            "openai-codex/gpt-6.1-sol",
            "openai/gpt-6.1",
            "bare-model",
        ],
    );
    harnesses
}

async fn set_pi_conversation_model(pool: &PgPool, conversation: Uuid, model: &str) {
    sqlx::query(
        "update conversations
            set harness='pi', model=$2, effort='high', crunch_enabled=true
          where id=$1",
    )
    .bind(conversation)
    .bind(model)
    .execute(pool)
    .await
    .unwrap();
}

async fn clear_queue_reasons(pool: &PgPool, conversation: Uuid) {
    sqlx::query(
        "update queue_state set hold_reasons='[]', pause_reasons='[]' where conversation_id=$1",
    )
    .bind(conversation)
    .execute(pool)
    .await
    .unwrap();
}

async fn add_active_weekly_reserve(
    pool: &PgPool,
    provider: &str,
    account: &str,
    anchor: DateTime<Utc>,
) -> DateTime<Utc> {
    let reset = anchor + TimeDelta::days(2);
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values($1,$2,960,$3,$4,true,$3,$4)
         on conflict(provider,account) do update set
           weekly_used_permille=960,
           weekly_resets_at=excluded.weekly_resets_at,
           weekly_observed_at=excluded.weekly_observed_at,
           weekly_reserve_active=true,
           weekly_reserve_resets_at=excluded.weekly_reserve_resets_at,
           weekly_low_count=0, weekly_low_at=null,
           updated_at=excluded.updated_at",
    )
    .bind(provider)
    .bind(account)
    .bind(reset)
    .bind(anchor)
    .execute(pool)
    .await
    .unwrap();
    reset
}

async fn run_weekly_rule_at(
    pool: &PgPool,
    owner: Uuid,
    provider: &str,
    account: &str,
    at: DateTime<Utc>,
) {
    let mut tx = pool.begin().await.unwrap();
    crunch::apply_weekly_rule_in_tx(
        &mut tx,
        owner,
        provider,
        account,
        &LimitsConfig::default(),
        at,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn start_running_execution(pool: &PgPool, owner: Uuid, conversation: Uuid) -> Uuid {
    let execution = executions::start(pool, owner, conversation, Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, execution.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    execution.execution_id
}

async fn submit_anchored_input(
    pool: &PgPool,
    owner: Uuid,
    conversation: Uuid,
    key: &str,
    anchor: DateTime<Utc>,
) -> Uuid {
    submit_input(
        pool,
        SubmitInput {
            owner_id: owner,
            conversation_id: conversation,
            idempotency_key: key.into(),
            content: vec![ContentBlock::Text {
                text: "synthetic input".into(),
            }],
            received_at: anchor,
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap()
    .input_id
}

async fn queue_has_weekly(
    pool: &PgPool,
    conversation: Uuid,
    provider: &str,
    account: &str,
) -> bool {
    let holds: Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(pool)
            .await
            .unwrap();
    holds.as_array().unwrap().iter().any(|hold| {
        hold["reason"] == "weekly_reserve"
            && hold["provider"] == provider
            && hold["account"] == account
    })
}

async fn hold_owner_state(pool: &PgPool, owner: Uuid) -> (Transaction<'static, Postgres>, i32) {
    sqlx::query("insert into quota_owner_state(owner_id) values($1) on conflict do nothing")
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("select binding_revision from quota_owner_state where owner_id=$1 for update")
        .bind(owner)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let pid = pid(&mut tx).await;
    (tx, pid)
}

async fn wait_backend_waiting_for_lock(pool: &PgPool, backend: i32) {
    for _ in 0..200_000 {
        let waiting: bool = sqlx::query_scalar(
            "select coalesce((select wait_event_type = 'Lock'
                                from pg_stat_activity where pid=$1), false)",
        )
        .bind(backend)
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("backend {backend} never waited for a lock");
}

async fn enable_pi_midsession(pool: &PgPool, machine: Uuid) {
    sqlx::query(
        "update machine_harnesses
            set settings_midsession=true, settings_midsession_effort=true,
                permission_modes='[\"bypass\"]'::jsonb
          where machine_id=$1 and harness='pi'",
    )
    .bind(machine)
    .execute(pool)
    .await
    .unwrap();
}

#[derive(sqlx::FromRow)]
struct AttemptState {
    delivery_state: String,
    claimed_at: Option<DateTime<Utc>>,
    input_state: String,
    slot: String,
    slot_input: Option<Uuid>,
    slot_attempt: Option<i32>,
}

#[derive(sqlx::FromRow)]
struct RejectedAttemptState {
    delivery_state: String,
    result: Option<Value>,
    claimed_at: Option<DateTime<Utc>>,
    input_state: String,
    slot: String,
}

#[tokio::test]
async fn preview_binds_unclaimed_dispatch_attempt_until_claim_and_release() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let owner = f.seed.owner_id;
    let machine = f.seed.machine_id;
    report(&pool, owner, machine, standard_harnesses()).await;
    let conv = f.seed.conversation_id;
    set_pi_conversation_model(&pool, conv, "openai-codex/gpt-6.1-sol").await;
    clear_queue_reasons(&pool, conv).await;
    let anchor = persisted_anchor(&pool, conv).await;
    let _execution = start_running_execution(&pool, owner, conv).await;
    let key = key_body(machine, "pi", Some("openai-codex"));
    let action = pair_action("kimi", "work");

    let (status, idle_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(idle_preview["changed"], true);
    assert!(idle_preview["impacts"].as_array().unwrap().is_empty());
    let idle_preview_id = idle_preview["preview_id"].as_str().unwrap().to_owned();

    let input_id = submit_anchored_input(&pool, owner, conv, "unclaimed-attempt", anchor).await;
    let DispatchOutcome::Dispatched {
        input_id: dispatched_input,
        command_id,
        attempt,
        ..
    } = dispatch_next(&pool, conv, assigned_gate(), Uuid::now_v7())
        .await
        .unwrap()
    else {
        panic!("unclaimed input must dispatch");
    };
    assert_eq!(dispatched_input, input_id);
    assert_eq!(attempt, 1);
    let state: AttemptState = sqlx::query_as(
        "select c.delivery_state, c.dispatch_claimed_at as claimed_at, i.state as input_state,
                q.run_slot as slot, q.run_slot_input_id as slot_input,
                q.run_slot_attempt as slot_attempt
           from commands c join inputs i on i.command_id=c.id
           join queue_state q on q.conversation_id=i.conversation_id
          where c.id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state.delivery_state, "pending");
    assert!(state.claimed_at.is_none());
    assert_eq!(state.input_state, "dispatched");
    assert_eq!(state.slot, "dispatching");
    assert_eq!(state.slot_input, Some(input_id));
    assert_eq!(state.slot_attempt, Some(1));

    let (status, stale) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("unclaimed-old-preview"),
        Some(json!({
            "revision": 0,
            "preview_id": idle_preview_id,
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(stale["error"]["code"], "limit_sources_conflict");
    let overrides: i64 = sqlx::query_scalar("select count(*) from quota_binding_overrides")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(overrides, 0);
    let revision: i64 = sqlx::query_scalar(
        "select coalesce((select binding_revision from quota_owner_state where owner_id=$1), 0)",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(revision, 0);

    let (status, fresh) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    assert_ne!(fresh["preview_id"], idle_preview_id);
    let impacts = fresh["impacts"].as_array().unwrap();
    assert_eq!(impacts.len(), 1);
    assert_eq!(impacts[0]["conversation_id"], conv.to_string());
    assert_eq!(impacts[0]["queued_inputs"], 1);
    assert_eq!(impacts[0]["effect"], "target_changed");
    let reason = impacts[0]["reason"].as_str().unwrap();
    assert!(reason.contains("Ждут передачи воркеру: 1"), "{reason}");
    assert!(
        impacts[0]["current"]["waiting"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line == "Ждут передачи воркеру: 1")
    );
    assert!(
        impacts[0]["current"]["target"]
            .as_str()
            .unwrap()
            .contains("ChatGPT@work")
    );
    assert!(
        impacts[0]["proposed"]["target"]
            .as_str()
            .unwrap()
            .contains("Kimi@work")
    );
    let fresh_id = fresh["preview_id"].as_str().unwrap().to_owned();
    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("unclaimed-save"),
        Some(json!({
            "revision": 0,
            "preview_id": fresh_id,
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved["revision"], 1);
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(assignments, 0, "save must not stamp the pending attempt");
    let state: AttemptState = sqlx::query_as(
        "select c.delivery_state, c.dispatch_claimed_at as claimed_at, i.state as input_state,
                q.run_slot as slot, q.run_slot_input_id as slot_input,
                q.run_slot_attempt as slot_attempt
           from commands c join inputs i on i.command_id=c.id
           join queue_state q on q.conversation_id=i.conversation_id
          where c.id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state.delivery_state, "pending");
    assert!(state.claimed_at.is_none());
    assert_eq!(state.input_state, "dispatched");
    assert_eq!(state.slot, "dispatching");
    assert_eq!(state.slot_input, Some(input_id));
    assert_eq!(state.slot_attempt, Some(1));

    // Предпросмотр снятия правила до захвата: после реального захвата старый
    // идентификатор обязан стать негодным, а захваченная попытка больше не «ждёт».
    let (status, reset_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 1, "key": key, "action": {"kind": "auto"}})),
    )
    .await;
    assert_eq!(status, 200);
    let reset_impacts = reset_preview["impacts"].as_array().unwrap();
    assert_eq!(reset_impacts.len(), 1);
    assert_eq!(reset_impacts[0]["queued_inputs"], 1);
    let reset_preview_id = reset_preview["preview_id"].as_str().unwrap().to_owned();
    let claimed = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await
        .unwrap()
        .expect("real first claim");
    assert!(claimed.newly_claimed);
    let assignment: (String, String, i32) = sqlx::query_as(
        "select subscription, account, dispatch_attempt
           from quota_dispatch_assignments where command_id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(assignment, ("kimi".to_owned(), "work".to_owned(), 1));
    let (status, conflict) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("unclaimed-claim-before-save"),
        Some(json!({
            "revision": 1,
            "preview_id": reset_preview_id,
            "key": key,
            "action": {"kind": "auto"},
        })),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(conflict["error"]["code"], "limit_sources_conflict");
    let revision: i64 =
        sqlx::query_scalar("select binding_revision from quota_owner_state where owner_id=$1")
            .bind(owner)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        revision, 1,
        "claim-before-save leaves committed rule untouched"
    );
    let (status, after_claim) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 1, "key": key, "action": {"kind": "auto"}})),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        after_claim["impacts"].as_array().unwrap().is_empty(),
        "claimed delivery must not be presented as unclaimed: {after_claim}"
    );

    // Освобождение захвата возвращает ту же попытку в ожидание; сохранение
    // учитывает её один раз, а точный повтор не пересчитывает заново.
    outbox::test_release_claim(&pool, &command_row(&pool, command_id).await).await;
    let (status, released_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 1, "key": key, "action": {"kind": "auto"}})),
    )
    .await;
    assert_eq!(status, 200);
    let released_impacts = released_preview["impacts"].as_array().unwrap();
    assert_eq!(released_impacts.len(), 1);
    assert_eq!(released_impacts[0]["queued_inputs"], 1);
    let released_body = json!({
        "revision": 1,
        "preview_id": released_preview["preview_id"],
        "key": key,
        "action": {"kind": "auto"},
    });
    let (status, saved_auto) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("unclaimed-release-save"),
        Some(released_body.clone()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved_auto["revision"], 2);
    let generation: i64 = sqlx::query_scalar(
        "select generation from quota_binding_generations
          where owner_id=$1 and machine_id=$2 and harness='pi'
            and group_kind='prefix' and provider_group='openai-codex'",
    )
    .bind(owner)
    .bind(machine)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(generation, 2);
    let (status, replay) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("unclaimed-release-save"),
        Some(released_body),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(replay, saved_auto, "exact replay returns stored view");
    let generation_after: i64 = sqlx::query_scalar(
        "select generation from quota_binding_generations
          where owner_id=$1 and machine_id=$2 and harness='pi'
            and group_kind='prefix' and provider_group='openai-codex'",
    )
    .bind(owner)
    .bind(machine)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(generation_after, 2, "replay must not reconcile twice");

    // Смена попытки (возврат в очередь и новая выдача) меняет материал предпросмотра.
    let (status, changed_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 2, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(changed_preview["impacts"].as_array().unwrap().len(), 1);
    let changed_preview_id = changed_preview["preview_id"].as_str().unwrap().to_owned();
    let receipt = receipts::apply_input_receipt(
        &pool,
        command_id,
        1,
        InputReceipt::DispatchBlocked {
            reason: "rewound".into(),
            hold: None,
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(
        receipt,
        ApplyOutcome::Applied {
            input_state: InputState::Queued
        }
    );
    let DispatchOutcome::Dispatched {
        command_id: changed_command,
        input_id: changed_input,
        attempt: changed_attempt,
        ..
    } = dispatch_next(&pool, conv, assigned_gate(), Uuid::now_v7())
        .await
        .unwrap()
    else {
        panic!("requeued input must dispatch as a new attempt");
    };
    assert_eq!(changed_command, command_id);
    assert_eq!(changed_input, input_id);
    assert_eq!(changed_attempt, 2);
    let (status, stale_changed) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("unclaimed-changed-attempt-old"),
        Some(json!({
            "revision": 2,
            "preview_id": changed_preview_id,
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(stale_changed["error"]["code"], "limit_sources_conflict");
    let (status, attempt_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 2, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    let attempt_impacts = attempt_preview["impacts"].as_array().unwrap();
    assert_eq!(attempt_impacts.len(), 1);
    assert_eq!(attempt_impacts[0]["queued_inputs"], 1);
    assert_ne!(
        attempt_preview["preview_id"].as_str().unwrap(),
        changed_preview_id.as_str()
    );
    let (status, saved_attempt) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("unclaimed-changed-attempt-new"),
        Some(json!({
            "revision": 2,
            "preview_id": attempt_preview["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved_attempt["revision"], 3);
}

#[tokio::test]
async fn binding_put_late_row_and_join_are_rejected_without_unchecked_scope() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let owner = f.seed.owner_id;
    let machine = f.seed.machine_id;
    report(&pool, owner, machine, pi_harnesses_with_openai()).await;
    enable_pi_midsession(&pool, machine).await;
    let conv = f.seed.conversation_id;
    set_pi_conversation_model(&pool, conv, "openai/gpt-6.1").await;
    clear_queue_reasons(&pool, conv).await;
    let anchor = persisted_anchor(&pool, conv).await;
    let _reset = add_active_weekly_reserve(&pool, "opencode", "work", anchor).await;
    let key = key_body(machine, "pi", Some("openai-codex"));
    let action = pair_action("opencode", "work");
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    let preview_id = preview["preview_id"].as_str().unwrap().to_owned();
    let (barrier, barrier_pid) = hold_owner_state(&pool, owner).await;
    let client = f.client.clone();
    let put_key = key.clone();
    let put_action = action.clone();
    let put = tokio::spawn(async move {
        let response = client
            .send(
                Method::PUT,
                "/api/v1/limit-sources",
                Some("late-row-join-race"),
                Some(json!({
                    "revision": 0,
                    "preview_id": preview_id,
                    "key": put_key,
                    "action": put_action,
                })),
            )
            .await;
        (
            response.status.as_u16(),
            serde_json::from_slice::<Value>(&response.body).unwrap_or(Value::Null),
        )
    });
    waiting_behind(&pool, barrier_pid, 1).await;

    let mut observation_tx = pool.begin().await.unwrap();
    limits::record_observation_in_tx(
        &mut observation_tx,
        owner,
        &limits::Observation {
            provider: "codex".into(),
            account: "work".into(),
            window: limits::Window::FiveHour,
            used_permille: 25,
            resets_at: Some(anchor + TimeDelta::hours(3)),
            observed_at: anchor,
            source: limits::ObservationSource::Poll,
            data_confidence: limits::DataConfidence::Exact,
            machine_id: machine,
            execution_id: None,
        },
        anchor,
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    observation_tx.commit().await.unwrap();

    let join_error = match conversations::change_settings(
        &pool,
        owner,
        conv,
        "late-row-join-settings",
        SettingsPatch {
            model: Some("openai-codex/gpt-6.1-sol".into()),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await
    {
        Ok(_) => panic!("joining the group under the binding writer must retry"),
        Err(error) => error,
    };
    let join_error = match join_error {
        SettingsError::Db(error) => error,
        other => panic!("expected retryable database busy, got {other}"),
    };
    assert!(
        canterlot_hub::dberr::describe(&join_error).is_unavailable(),
        "join must fail retryably: {join_error:?}"
    );
    let (model, pending_model): (String, Option<String>) =
        sqlx::query_as("select model, pending_settings->>'model' from conversations where id=$1")
            .bind(conv)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(model, "openai/gpt-6.1");
    assert!(
        pending_model.is_none(),
        "busy join must roll back pending settings"
    );
    let settings_events: i64 = sqlx::query_scalar(
        "select count(*) from events
          where conversation_id=$1 and kind='conversation_settings_changed'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(settings_events, 0);

    barrier.commit().await.unwrap();
    let (status, conflict) = put.await.unwrap();
    assert_eq!(status, 409);
    assert_eq!(conflict["error"]["code"], "limit_sources_conflict");
    let overrides: i64 = sqlx::query_scalar("select count(*) from quota_binding_overrides")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(overrides, 0);
    let revision: i64 = sqlx::query_scalar(
        "select coalesce((select binding_revision from quota_owner_state where owner_id=$1), 0)",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(revision, 0);

    let (status, retry_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("late-row-join-retry"),
        Some(json!({
            "revision": 0,
            "preview_id": retry_preview["preview_id"],
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved["revision"], 1);
    conversations::change_settings(
        &pool,
        owner,
        conv,
        "late-row-join-settings-retry",
        SettingsPatch {
            model: Some("openai-codex/gpt-6.1-sol".into()),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(
        queue_has_weekly(&pool, conv, "opencode", "work").await,
        "retried join must install the bindings' active-reserve hold"
    );
}

#[tokio::test]
async fn binding_put_late_pair_row_conflicts_with_waiting_weekly_report() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let owner = f.seed.owner_id;
    let machine = f.seed.machine_id;
    report(&pool, owner, machine, pi_harnesses_with_openai()).await;
    let conv = f.seed.conversation_id;
    set_pi_conversation_model(&pool, conv, "openai-codex/gpt-6.1-sol").await;
    clear_queue_reasons(&pool, conv).await;
    let anchor = persisted_anchor(&pool, conv).await;
    let _input = submit_anchored_input(&pool, owner, conv, "late-row-candidate", anchor).await;
    let before_rows: i64 = sqlx::query_scalar("select count(*) from provider_limits")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(before_rows, 0);
    let key = key_body(machine, "pi", Some("openai-codex"));
    let action = pair_action("codex", "work");
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    let preview_id = preview["preview_id"].as_str().unwrap().to_owned();
    let (barrier, barrier_pid) = hold_owner_state(&pool, owner).await;
    let client = f.client.clone();
    let put_key = key.clone();
    let put_action = action.clone();
    let put = tokio::spawn(async move {
        let response = client
            .send(
                Method::PUT,
                "/api/v1/limit-sources",
                Some("late-row-report-race"),
                Some(json!({
                    "revision": 0,
                    "preview_id": preview_id,
                    "key": put_key,
                    "action": put_action,
                })),
            )
            .await;
        (
            response.status.as_u16(),
            serde_json::from_slice::<Value>(&response.body).unwrap_or(Value::Null),
        )
    });
    waiting_behind(&pool, barrier_pid, 1).await;

    let mut observation_tx = pool.begin().await.unwrap();
    limits::record_observation_in_tx(
        &mut observation_tx,
        owner,
        &limits::Observation {
            provider: "codex".into(),
            account: "work".into(),
            window: limits::Window::FiveHour,
            used_permille: 10,
            resets_at: Some(anchor + TimeDelta::hours(2)),
            observed_at: anchor,
            source: limits::ObservationSource::Poll,
            data_confidence: limits::DataConfidence::Exact,
            machine_id: machine,
            execution_id: None,
        },
        anchor,
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    observation_tx.commit().await.unwrap();

    let pool_report = pool.clone();
    let (row_locked_tx, row_locked_rx) = tokio::sync::oneshot::channel();
    let report_task = tokio::spawn(async move {
        let mut tx = pool_report.begin().await?;
        let backend: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *tx)
            .await?;
        sqlx::query(
            "select provider from provider_limits where provider='codex' and account='work' for update",
        )
        .fetch_one(&mut *tx)
        .await?;
        let _ = row_locked_tx.send(backend);
        limits::record_observation_in_tx(
            &mut tx,
            owner,
            &limits::Observation {
                provider: "codex".into(),
                account: "work".into(),
                window: limits::Window::Weekly,
                used_permille: 960,
                resets_at: Some(anchor + TimeDelta::days(3)),
                observed_at: anchor,
                source: limits::ObservationSource::Poll,
                data_confidence: limits::DataConfidence::Exact,
                machine_id: machine,
                execution_id: None,
            },
            anchor,
            &LimitsConfig::default(),
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
        Ok::<(), sqlx::Error>(())
    });
    let report_pid = row_locked_rx.await.unwrap();
    wait_backend_waiting_for_lock(&pool, report_pid).await;

    barrier.commit().await.unwrap();
    let (status, conflict) = put.await.unwrap();
    assert_eq!(status, 409);
    assert_eq!(conflict["error"]["code"], "limit_sources_conflict");
    let report_result = report_task.await.unwrap();
    assert!(
        report_result.is_ok(),
        "weekly report must finish after the binding writer releases: {report_result:?}"
    );
    let overrides: i64 = sqlx::query_scalar("select count(*) from quota_binding_overrides")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(overrides, 0);
    let revision: i64 = sqlx::query_scalar(
        "select coalesce((select binding_revision from quota_owner_state where owner_id=$1), 0)",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(revision, 0);
    let queued: i64 = sqlx::query_scalar(
        "select count(*) from inputs where conversation_id=$1 and state='queued'",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(queued, 1);
    assert!(!queue_has_weekly(&pool, conv, "codex", "work").await);
}

#[tokio::test]
async fn settings_rejection_fallback_revalidates_binding_after_guard() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let owner = f.seed.owner_id;
    let machine = f.seed.machine_id;
    let model_a = "openai-codex/gpt-6.1-sol";
    let model_out = "openai/gpt-6.1";
    report(&pool, owner, machine, pi_harnesses_with_openai()).await;
    enable_pi_midsession(&pool, machine).await;
    let moving = f.seed.conversation_id;
    set_pi_conversation_model(&pool, moving, model_a).await;
    clear_queue_reasons(&pool, moving).await;
    let anchor = persisted_anchor(&pool, moving).await;
    let _execution = start_running_execution(&pool, owner, moving).await;
    let sibling = canterlot_hub::testkit::seed_conversation(&pool, owner, machine).await;
    set_pi_conversation_model(&pool, sibling, model_a).await;
    clear_queue_reasons(&pool, sibling).await;
    let _reset = add_active_weekly_reserve(&pool, "codex", "work", anchor).await;
    run_weekly_rule_at(&pool, owner, "codex", "work", anchor).await;
    assert!(queue_has_weekly(&pool, moving, "codex", "work").await);
    assert!(queue_has_weekly(&pool, sibling, "codex", "work").await);
    conversations::change_settings(
        &pool,
        owner,
        moving,
        "fallback-select-outside",
        SettingsPatch {
            model: Some(model_out.into()),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(!queue_has_weekly(&pool, moving, "codex", "work").await);
    let input_id = submit_anchored_input(&pool, owner, moving, "fallback-input", anchor).await;
    let DispatchOutcome::Dispatched {
        command_id,
        attempt,
        ..
    } = dispatch_next(&pool, moving, assigned_gate(), Uuid::now_v7())
        .await
        .unwrap()
    else {
        panic!("fallback input must dispatch");
    };
    assert_eq!(attempt, 1);
    let payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(payload["settings"]["model"], model_out);

    let gate = crunch::arm_reconcile_guard_stall(moving);
    let pool_receipt = pool.clone();
    let receipt_task = tokio::spawn(async move {
        receipts::apply_input_receipt(
            &pool_receipt,
            command_id,
            1,
            InputReceipt::RejectedBeforeTransmission {
                reason: "settings_unavailable".into(),
            },
            Uuid::now_v7(),
        )
        .await
    });
    gate.entered.notified().await;
    let key = key_body(machine, "pi", Some("openai-codex"));
    let outside = json!({"kind": "outside"});
    let (status, preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": outside})),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        preview["impacts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|impact| impact["conversation_id"] != moving.to_string())
    );
    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("fallback-put-outside"),
        Some(json!({
            "revision": 0,
            "preview_id": preview["preview_id"],
            "key": key,
            "action": outside,
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved["revision"], 1);
    gate.release.notify_one();
    let outcome = receipt_task.await.unwrap().unwrap();
    assert_eq!(
        outcome,
        ApplyOutcome::Applied {
            input_state: InputState::Rejected
        }
    );
    let (model, pending_model): (String, Option<String>) =
        sqlx::query_as("select model, pending_settings->>'model' from conversations where id=$1")
            .bind(moving)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(model, model_a);
    assert!(pending_model.is_none(), "rejected pending model is dropped");
    assert!(
        !queue_has_weekly(&pool, moving, "codex", "work").await,
        "stale resolved fallback must not install a hold after the writer committed"
    );
    assert!(!queue_has_weekly(&pool, sibling, "codex", "work").await);
    let rejected: Option<Value> = sqlx::query_scalar(
        "select payload from events
          where scope=$1 and kind='conversation_settings_changed'
            and payload ? 'rejected'
          order by scope_seq desc limit 1",
    )
    .bind(format!("conversation:{moving}"))
    .fetch_optional(&pool)
    .await
    .unwrap();
    let rejected = rejected.expect("settings rejection event");
    assert_eq!(rejected["rejected"]["reason"], "settings_unavailable");
    assert_eq!(rejected["rejected"]["keys"], json!(["model"]));
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(input_state, "rejected");
}

#[tokio::test]
async fn outside_settings_edit_revalidates_join_and_installs_required_hold() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let owner = f.seed.owner_id;
    let machine = f.seed.machine_id;
    let model_a = "openai-codex/gpt-6.1-sol";
    let model_out = "openai/gpt-6.1";
    report(&pool, owner, machine, pi_harnesses_with_openai()).await;
    enable_pi_midsession(&pool, machine).await;
    let conv = f.seed.conversation_id;
    set_pi_conversation_model(&pool, conv, model_out).await;
    clear_queue_reasons(&pool, conv).await;
    let anchor = persisted_anchor(&pool, conv).await;
    let _reset = add_active_weekly_reserve(&pool, "codex", "work", anchor).await;
    let key = key_body(machine, "pi", Some("openai-codex"));
    let outside = json!({"kind": "outside"});
    let (status, outside_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key, "action": outside})),
    )
    .await;
    assert_eq!(status, 200);
    let (status, outside_saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("outside-before-join-edit"),
        Some(json!({
            "revision": 0,
            "preview_id": outside_preview["preview_id"],
            "key": key,
            "action": outside,
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(outside_saved["revision"], 1);
    let action = pair_action("codex", "work");
    let (status, pair_preview) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 1, "key": key, "action": action})),
    )
    .await;
    assert_eq!(status, 200);
    let pair_preview_id = pair_preview["preview_id"].as_str().unwrap().to_owned();

    let gate = crunch::arm_reconcile_guard_stall(conv);
    let pool_settings = pool.clone();
    let edit = tokio::spawn(async move {
        conversations::change_settings(
            &pool_settings,
            owner,
            conv,
            "outside-join-settings-edit",
            SettingsPatch {
                model: Some(model_a.into()),
                ..Default::default()
            },
            Uuid::now_v7(),
        )
        .await
    });
    gate.entered.notified().await;
    let (status, saved) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("outside-bind-active-pair"),
        Some(json!({
            "revision": 1,
            "preview_id": pair_preview_id,
            "key": key,
            "action": action,
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved["revision"], 2);
    gate.release.notify_one();
    edit.await.unwrap().unwrap();
    let pending_model: Option<String> =
        sqlx::query_scalar("select pending_settings->>'model' from conversations where id=$1")
            .bind(conv)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pending_model.as_deref(), Some(model_a));
    assert!(
        queue_has_weekly(&pool, conv, "codex", "work").await,
        "settings edit joining a just-bound active reserve pair must install its hold"
    );
}

#[tokio::test]
async fn preview_scopes_pending_attempt_by_claim_eligibility_after_model_change() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let owner = f.seed.owner_id;
    let machine = f.seed.machine_id;
    let model_a = "openai-codex/gpt-6.1-sol";
    let model_b = "opencode-go/glm";
    let mut harnesses = standard_harnesses();
    harnesses[1] = harness("pi", "pi", "work", &[model_a, model_b]);
    report(&pool, owner, machine, harnesses).await;
    enable_pi_midsession(&pool, machine).await;
    let conv = f.seed.conversation_id;
    set_pi_conversation_model(&pool, conv, model_a).await;
    clear_queue_reasons(&pool, conv).await;
    let anchor = persisted_anchor(&pool, conv).await;
    let _execution = start_running_execution(&pool, owner, conv).await;
    let _reset = add_active_weekly_reserve(&pool, "opencode", "work", anchor).await;

    let input_id = submit_anchored_input(&pool, owner, conv, "eligibility-input", anchor).await;
    let DispatchOutcome::Dispatched {
        command_id,
        attempt,
        ..
    } = dispatch_next(&pool, conv, assigned_gate(), Uuid::now_v7())
        .await
        .unwrap()
    else {
        panic!("frozen A input must dispatch");
    };
    assert_eq!(attempt, 1);
    conversations::change_settings(
        &pool,
        owner,
        conv,
        "eligibility-select-b",
        SettingsPatch {
            model: Some(model_b.into()),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(
        queue_has_weekly(&pool, conv, "opencode", "work").await,
        "effective model B must receive its active-reserve hold"
    );

    let key_a = key_body(machine, "pi", Some("openai-codex"));
    let action_a = json!({"kind": "outside"});
    let (status, preview_a) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 0, "key": key_a, "action": action_a})),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        preview_a["impacts"].as_array().unwrap().is_empty(),
        "frozen A is not claimable and must not pull unlocked B work into A preview: {preview_a}"
    );
    let (status, saved_a) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("eligibility-save-a"),
        Some(json!({
            "revision": 0,
            "preview_id": preview_a["preview_id"],
            "key": key_a,
            "action": action_a,
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved_a["revision"], 1);
    assert!(
        queue_has_weekly(&pool, conv, "opencode", "work").await,
        "A binding save must not touch B hold"
    );
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(assignments, 0);

    let key_b = key_body(machine, "pi", Some("opencode-go"));
    let action_b = pair_action("codex", "work");
    let (status, preview_b) = send_json(
        &f,
        Method::POST,
        "/api/v1/limit-sources/preview",
        None,
        Some(json!({"revision": 1, "key": key_b, "action": action_b})),
    )
    .await;
    assert_eq!(status, 200);
    let impacts_b = preview_b["impacts"].as_array().unwrap();
    assert_eq!(impacts_b.len(), 1);
    assert_eq!(impacts_b[0]["conversation_id"], conv.to_string());
    assert_eq!(impacts_b[0]["queued_inputs"], 1);
    assert_eq!(impacts_b[0]["effect"], "holds_removed");
    let waiting_b = impacts_b[0]["current"]["waiting"].as_array().unwrap();
    assert!(
        waiting_b
            .iter()
            .any(|line| line == "Ждут передачи воркеру: 1"),
        "{waiting_b:?}"
    );
    assert!(
        waiting_b
            .iter()
            .any(|line| line.as_str().unwrap().contains("OpenCode Go@work")),
        "{waiting_b:?}"
    );
    let reason_b = impacts_b[0]["reason"].as_str().unwrap();
    assert!(reason_b.contains("Снимутся ожидания"), "{reason_b}");
    assert!(
        reason_b.contains("Будут возвращены в очередь и выданы заново"),
        "{reason_b}"
    );
    assert!(
        impacts_b[0]["current"]["target"]
            .as_str()
            .unwrap()
            .contains("OpenCode Go@work"),
        "{preview_b}"
    );
    assert!(
        impacts_b[0]["proposed"]["target"]
            .as_str()
            .unwrap()
            .contains("ChatGPT@work"),
        "{preview_b}"
    );
    let (status, saved_b) = send_json(
        &f,
        Method::PUT,
        "/api/v1/limit-sources",
        Some("eligibility-save-b"),
        Some(json!({
            "revision": 1,
            "preview_id": preview_b["preview_id"],
            "key": key_b,
            "action": action_b,
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved_b["revision"], 2);
    assert!(
        !queue_has_weekly(&pool, conv, "opencode", "work").await,
        "saved B binding must remove the predicted B reserve hold"
    );
    let queued: i64 =
        sqlx::query_scalar("select count(*) from inputs where id=$1 and state='dispatched'")
            .bind(input_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(queued, 1, "saving must keep the unclaimed attempt intact");

    let stale_claim = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await
        .unwrap();
    assert!(
        stale_claim.is_none(),
        "frozen A must be rejected as delivery_changed before stamping"
    );
    let rejected: RejectedAttemptState = sqlx::query_as(
        "select c.delivery_state, c.result, c.dispatch_claimed_at as claimed_at,
                i.state as input_state, q.run_slot as slot
           from commands c join inputs i on i.command_id=c.id
           join queue_state q on q.conversation_id=i.conversation_id
          where c.id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rejected.delivery_state, "held");
    assert_eq!(rejected.result.unwrap()["reason"], "delivery_changed");
    assert!(rejected.claimed_at.is_none());
    assert_eq!(rejected.input_state, "queued");
    assert_eq!(rejected.slot, "free");
    let assignments: i64 =
        sqlx::query_scalar("select count(*) from quota_dispatch_assignments where command_id=$1")
            .bind(command_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(assignments, 0);

    let DispatchOutcome::Dispatched {
        command_id: next_command,
        input_id: next_input,
        attempt: next_attempt,
        ..
    } = dispatch_next(&pool, conv, assigned_gate(), Uuid::now_v7())
        .await
        .unwrap()
    else {
        panic!("requeued input must dispatch B as a new attempt");
    };
    assert_eq!(next_command, command_id);
    assert_eq!(next_input, input_id);
    assert_eq!(next_attempt, 2);
    let payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
        .bind(command_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(payload["settings"]["model"], model_b);
    let claim = outbox::claim_for_send(&pool, &command_row(&pool, command_id).await)
        .await
        .unwrap()
        .expect("new B attempt must claim");
    assert!(claim.newly_claimed);
    let assignment: (i32, String, String, String) = sqlx::query_as(
        "select dispatch_attempt, sent_model, subscription, account
           from quota_dispatch_assignments where command_id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        assignment,
        (2, model_b.to_owned(), "codex".to_owned(), "work".to_owned())
    );
}
