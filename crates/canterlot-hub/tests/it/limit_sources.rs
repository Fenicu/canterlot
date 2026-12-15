use crate::support::task7 as support;

use crate::support::locks::{pid, waiting_behind};
use axum::http::{Method, StatusCode};
use canterlot_hub::{machine_info, quota_identity::BindingKey, quota_store};
use canterlot_proto::worker::v1::{HarnessInfo, MachineReport, ModelInfo};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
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
