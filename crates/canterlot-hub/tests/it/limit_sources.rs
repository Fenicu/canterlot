use crate::support::task7 as support;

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
    let reset =
        DateTime::from_timestamp_millis((Utc::now() + TimeDelta::days(2)).timestamp_millis())
            .unwrap();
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
         values('codex','work',970,$1,$2,true,$1,clock_timestamp())
         on conflict(provider,account) do update set
           weekly_used_permille=970,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=clock_timestamp()",
    )
    .bind(reset)
    .bind(Utc::now())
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
