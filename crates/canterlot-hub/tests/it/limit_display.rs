use crate::support::task7 as support;

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use support::Fixture;

fn defaults() -> Value {
    json!({
        "view": "icons",
        "order": ["claude", "codex", "opencode", "kimi"],
        "hidden": [],
        "notes": {
            "payment": {"enabled": true, "days": 3},
            "login": {"enabled": true, "days": 7},
            "credits": {"enabled": false}
        },
        "names": {}
    })
}

async fn put(f: &Fixture, key: &str, body: &Value) -> (StatusCode, Value) {
    let response = f
        .client
        .send(
            Method::PUT,
            "/api/v1/limit-display",
            Some(key),
            Some(body.clone()),
        )
        .await;
    (response.status, response.json())
}

#[tokio::test]
async fn registry_is_listed_in_order() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let view: Value = f.get("/api/v1/subscriptions").await;
    let row = |id: &str, label: &str, short: &str, vendor: &str, windows: &[&str]| {
        json!({"id": id, "label": label, "short_label": short, "vendor": vendor,
               "windows": windows, "billing": true})
    };
    assert_eq!(
        view,
        json!({"subscriptions": [
            row("claude", "Claude Max", "Claude", "anthropic", &["five_hour", "weekly", "weekly_fable"]),
            row("codex", "ChatGPT", "Codex", "openai", &["five_hour", "weekly"]),
            row("opencode", "OpenCode Go", "OpenCode", "opencode", &["five_hour", "weekly", "monthly"]),
            row("kimi", "Kimi", "Kimi", "kimi", &["five_hour", "monthly"]),
        ]})
    );
    // Оплата берёт те же подписки из реестра.
    assert_eq!(
        canterlot_hub::billing::PROVIDERS.to_vec(),
        vec![
            ("claude", "Claude Max"),
            ("codex", "ChatGPT"),
            ("opencode", "OpenCode Go"),
            ("kimi", "Kimi"),
        ]
    );
}

#[tokio::test]
async fn display_settings_default_save_normalise_and_survive_threshold_reset() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let view: Value = f.get("/api/v1/limit-display").await;
    assert_eq!(view, defaults());

    let saved = json!({
        "view": "cards",
        "order": ["kimi", "claude", "codex", "opencode"],
        "hidden": ["codex"],
        "notes": {
            "payment": {"enabled": false, "days": 31},
            "login": {"enabled": true, "days": 30},
            "credits": {"enabled": true}
        },
        "names": {"claude": "Claude Ultra"}
    });
    let (status, body) = put(&f, "display-save", &saved).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, saved);
    let view: Value = f.get("/api/v1/limit-display").await;
    assert_eq!(view, saved);

    // Повторы убираются, недостающие подписки дописываются в порядке реестра.
    let mut partial = saved.clone();
    partial["order"] = json!(["opencode", "opencode"]);
    partial["hidden"] = json!(["kimi", "kimi"]);
    let (status, body) = put(&f, "display-partial", &partial).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["order"],
        json!(["opencode", "claude", "codex", "kimi"])
    );
    assert_eq!(body["hidden"], json!(["kimi"]));

    // Строка из прошлой версии реестра: неизвестный id пропадает, новый дописывается.
    sqlx::query(
        "update limit_display set order_ids=array['codex','gone','codex','claude'],
                                  hidden=array['gone','claude','claude']",
    )
    .execute(&pool)
    .await
    .unwrap();
    let view: Value = f.get("/api/v1/limit-display").await;
    assert_eq!(
        view["order"],
        json!(["codex", "claude", "opencode", "kimi"])
    );
    assert_eq!(view["hidden"], json!(["claude"]));

    // Отказы ничего не меняют.
    for (case, pointer, value, field) in [
        ("order", "/order", json!(["claude", "gemini"]), "order"),
        ("hidden", "/hidden", json!(["gemini"]), "hidden"),
        (
            "payment-low",
            "/notes/payment/days",
            json!(0),
            "notes.payment.days",
        ),
        (
            "payment-high",
            "/notes/payment/days",
            json!(32),
            "notes.payment.days",
        ),
        (
            "login-low",
            "/notes/login/days",
            json!(0),
            "notes.login.days",
        ),
        (
            "login-high",
            "/notes/login/days",
            json!(31),
            "notes.login.days",
        ),
    ] {
        let mut body = saved.clone();
        *body.pointer_mut(pointer).unwrap() = value;
        let (status, error) = put(&f, case, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{case}");
        assert_eq!(error["error"]["code"], "invalid_request", "{case}");
        assert_eq!(error["error"]["details"]["field"], field, "{case}");
    }
    let mut body = saved.clone();
    body["view"] = json!("grid");
    assert_eq!(put(&f, "view", &body).await.0, StatusCode::BAD_REQUEST);
    let after: Value = f.get("/api/v1/limit-display").await;
    assert_eq!(after, view);

    // Сброс порогов удаляет строку `limit_settings`, показ он не трогает.
    for (key, settings) in [
        (
            "thresholds-save",
            json!({"warn_remaining_pct": 30, "danger_remaining_pct": 10, "reserve_remaining_pct": 5}),
        ),
        ("thresholds-reset", Value::Null),
    ] {
        let response = f
            .client
            .send(
                Method::PUT,
                "/api/v1/limit-settings",
                Some(key),
                Some(json!({"settings": settings})),
            )
            .await;
        assert_eq!(response.status, StatusCode::OK);
    }
    let after: Value = f.get("/api/v1/limit-display").await;
    assert_eq!(after, view);
}

#[tokio::test]
async fn owner_names_are_trimmed_validated_and_optional() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let longest = "я".repeat(40);
    let without_names = |view: &str| {
        let mut body = defaults();
        body.as_object_mut().unwrap().remove("names");
        body["view"] = json!(view);
        body
    };
    // Первое сохранение без `names`: названий ещё нет.
    let (status, saved) = put(&f, "names-first", &without_names("line")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["names"], json!({}));

    let mut body = defaults();
    body["names"] = json!({"claude": "  Claude Ultra ", "codex": longest});
    let (status, saved) = put(&f, "names-save", &body).await;
    assert_eq!(status, StatusCode::OK);
    let names = json!({"claude": "Claude Ultra", "codex": longest});
    assert_eq!(saved["names"], names);
    let view: Value = f.get("/api/v1/limit-display").await;
    assert_eq!(view["names"], names);

    for (case, value) in [
        ("unknown-id", json!({"gemini": "Gemini"})),
        ("empty", json!({"claude": ""})),
        ("blank", json!({"claude": "   "})),
        ("long", json!({"claude": "x".repeat(41)})),
        ("control", json!({"claude": "Claude\u{7}Ultra"})),
    ] {
        let mut body = defaults();
        body["names"] = value;
        let (status, error) = put(&f, case, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{case}");
        assert_eq!(error["error"]["code"], "invalid_request", "{case}");
        assert_eq!(error["error"]["details"]["field"], "names", "{case}");
    }
    let view: Value = f.get("/api/v1/limit-display").await;
    assert_eq!(view["names"], names);

    // Имя убранной из реестра подписки при чтении пропадает.
    sqlx::query("update limit_display set names = names || '{\"gone\":\"Old\"}'::jsonb")
        .execute(&pool)
        .await
        .unwrap();
    let view: Value = f.get("/api/v1/limit-display").await;
    assert_eq!(view["names"], names);

    // Прежняя PWA присылает настройки без `names`: остальное меняется, названия остаются.
    let (status, saved) = put(&f, "names-omitted", &without_names("cards")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["view"], "cards");
    assert_eq!(saved["names"], names);
    let view: Value = f.get("/api/v1/limit-display").await;
    assert_eq!(view["names"], names);

    // Пустой объект убирает названия явно.
    let (status, saved) = put(&f, "names-cleared", &defaults()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["names"], json!({}));
    let view: Value = f.get("/api/v1/limit-display").await;
    assert_eq!(view["names"], json!({}));
}
