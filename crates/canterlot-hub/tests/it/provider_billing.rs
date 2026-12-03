//! Оплата подписок: день месяца на провайдера, ближайшая дата оплаты и напоминания пушем
//! за три дня и в сам день, по одному на дату оплаты.

use axum::http::Method;
use canterlot_hub::{
    billing::{self, Stage},
    notify::{self, PushSettings},
};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::{cases::run_cases, task7::Fixture};

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).unwrap()
}

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .unwrap()
        .with_timezone(&Utc)
}

#[test]
fn next_payment_follows_the_month() {
    // Обычный день впереди в этом месяце.
    assert_eq!(
        billing::next_payment(date(2026, 11, 29), 30),
        date(2026, 11, 30)
    );
    // Сегодня и есть день оплаты.
    assert_eq!(
        billing::next_payment(date(2026, 12, 5), 5),
        date(2026, 12, 5)
    );
    // День прошёл — следующий месяц.
    assert_eq!(
        billing::next_payment(date(2026, 12, 6), 5),
        date(2027, 1, 5)
    );
    // 31-е в месяце из 30 дней — последний день месяца.
    assert_eq!(
        billing::next_payment(date(2026, 11, 29), 31),
        date(2026, 11, 30)
    );
    assert_eq!(
        billing::next_payment(date(2026, 11, 30), 31),
        date(2026, 11, 30)
    );
    assert_eq!(
        billing::next_payment(date(2026, 12, 1), 31),
        date(2026, 12, 31)
    );
    // Февраль: обычный и високосный год.
    assert_eq!(
        billing::next_payment(date(2027, 2, 1), 30),
        date(2027, 2, 28)
    );
    assert_eq!(
        billing::next_payment(date(2028, 2, 1), 31),
        date(2028, 2, 29)
    );
    assert_eq!(
        billing::next_payment(date(2027, 2, 28), 29),
        date(2027, 2, 28)
    );
    assert_eq!(
        billing::next_payment(date(2027, 1, 31), 30),
        date(2027, 2, 28)
    );
    // Переход через год.
    assert_eq!(
        billing::next_payment(date(2026, 12, 20), 3),
        date(2027, 1, 3)
    );
    assert_eq!(
        billing::next_payment(date(2026, 12, 31), 31),
        date(2026, 12, 31)
    );
}

#[test]
fn reminder_text_is_plain_russian() {
    assert_eq!(
        billing::reminder_body("claude", Stage::Before, date(2026, 12, 5)),
        Some("Через 3 дня оплата Claude Max (5 декабря)".to_owned())
    );
    assert_eq!(
        billing::reminder_body("opencode", Stage::Due, date(2027, 1, 31)),
        Some("Сегодня оплата OpenCode Go".to_owned())
    );
    assert_eq!(
        billing::reminder_body("codex", Stage::Before, date(2027, 5, 1)),
        Some("Через 3 дня оплата ChatGPT (1 мая)".to_owned())
    );
    assert_eq!(
        billing::reminder_body("kimi", Stage::Before, date(2026, 12, 5)),
        Some("Через 3 дня оплата Kimi (5 декабря)".to_owned())
    );
    assert_eq!(
        billing::reminder_body("kimi", Stage::Due, date(2026, 12, 5)),
        Some("Сегодня оплата Kimi".to_owned())
    );
    assert_eq!(
        billing::reminder_body("gemini", Stage::Due, date(2027, 5, 1)),
        None
    );
}

async fn enable_pushes(pool: &PgPool, timezone: &str) {
    notify::configure(
        pool,
        Some(&PushSettings {
            waiting: true,
            turn_finished: true,
            failures: true,
            timezone: timezone.into(),
        }),
    )
    .await
    .unwrap();
}

async fn owner(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("insert into owners(id) values($1)")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn set(pool: &PgPool, owner_id: Uuid, provider: &str, day: Option<i32>) {
    let mut conn = pool.acquire().await.unwrap();
    billing::replace_in_tx(&mut conn, owner_id, provider, day)
        .await
        .unwrap();
}

/// Тексты напоминаний владельца по дате оплаты в порядке постановки.
async fn reminders(pool: &PgPool, owner_id: Uuid) -> Vec<(String, String)> {
    sqlx::query_as(
        "select payload->>'stage',payload->>'payment_on' from owner_pushes
          where kind='billing_reminder' and payload->>'owner_id'=$1
          order by created_at,id",
    )
    .bind(owner_id.to_string())
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn clean(pool: PgPool) {
    sqlx::query("delete from owner_pushes")
        .execute(&pool)
        .await
        .unwrap();
    enable_pushes(&pool, "UTC").await;
}

async fn three_days_before_and_on_the_day_once_each(pool: PgPool) {
    let o = owner(&pool).await;
    set(&pool, o, "claude", Some(5)).await;
    // За четыре дня — рано.
    billing::reminder_sweep(&pool, at("2026-12-01T12:00:00Z"))
        .await
        .unwrap();
    assert!(reminders(&pool, o).await.is_empty());
    // За три дня — одно напоминание, повторный проход в тот же день молчит.
    billing::reminder_sweep(&pool, at("2026-12-02T10:30:00Z"))
        .await
        .unwrap();
    billing::reminder_sweep(&pool, at("2026-12-02T23:30:00Z"))
        .await
        .unwrap();
    assert_eq!(
        reminders(&pool, o).await,
        vec![("before".to_owned(), "2026-12-05".to_owned())]
    );
    // Строки очереди уходят уборкой, отметка в настройке остаётся: пуш не повторяется
    // и после перезапуска хаба.
    sqlx::query("delete from owner_pushes")
        .execute(&pool)
        .await
        .unwrap();
    billing::reminder_sweep(&pool, at("2026-12-02T18:00:00Z"))
        .await
        .unwrap();
    billing::reminder_sweep(&pool, at("2026-12-03T12:00:00Z"))
        .await
        .unwrap();
    billing::reminder_sweep(&pool, at("2026-12-04T12:00:00Z"))
        .await
        .unwrap();
    assert!(reminders(&pool, o).await.is_empty());
    // В сам день: ночью и утром до 10:00 молчит, с 10:00 — одно напоминание.
    billing::reminder_sweep(&pool, at("2026-12-05T00:30:00Z"))
        .await
        .unwrap();
    billing::reminder_sweep(&pool, at("2026-12-05T09:59:00Z"))
        .await
        .unwrap();
    assert!(reminders(&pool, o).await.is_empty());
    billing::reminder_sweep(&pool, at("2026-12-05T10:00:00Z"))
        .await
        .unwrap();
    billing::reminder_sweep(&pool, at("2026-12-05T23:00:00Z"))
        .await
        .unwrap();
    assert_eq!(
        reminders(&pool, o).await,
        vec![("due".to_owned(), "2026-12-05".to_owned())]
    );
    // На следующий день — ничего.
    billing::reminder_sweep(&pool, at("2026-12-06T12:00:00Z"))
        .await
        .unwrap();
    assert_eq!(reminders(&pool, o).await.len(), 1);
}

async fn next_month_reminds_again(pool: PgPool) {
    let o = owner(&pool).await;
    set(&pool, o, "codex", Some(31)).await;
    // 31-е в ноябре — это 30-е: за три дня 27-го.
    billing::reminder_sweep(&pool, at("2026-11-27T12:00:00Z"))
        .await
        .unwrap();
    billing::reminder_sweep(&pool, at("2026-11-30T12:00:00Z"))
        .await
        .unwrap();
    // В декабре — 31-е, за три дня 28-го.
    billing::reminder_sweep(&pool, at("2026-12-28T12:00:00Z"))
        .await
        .unwrap();
    billing::reminder_sweep(&pool, at("2026-12-31T12:00:00Z"))
        .await
        .unwrap();
    assert_eq!(
        reminders(&pool, o).await,
        vec![
            ("before".to_owned(), "2026-11-30".to_owned()),
            ("due".to_owned(), "2026-11-30".to_owned()),
            ("before".to_owned(), "2026-12-31".to_owned()),
            ("due".to_owned(), "2026-12-31".to_owned()),
        ]
    );
}

async fn cleared_provider_gets_nothing(pool: PgPool) {
    let o = owner(&pool).await;
    set(&pool, o, "opencode", Some(5)).await;
    set(&pool, o, "opencode", None).await;
    billing::reminder_sweep(&pool, at("2026-12-02T12:00:00Z"))
        .await
        .unwrap();
    billing::reminder_sweep(&pool, at("2026-12-05T12:00:00Z"))
        .await
        .unwrap();
    assert!(reminders(&pool, o).await.is_empty());
}

async fn owner_timezone_decides_the_day(pool: PgPool) {
    enable_pushes(&pool, "Europe/Moscow").await;
    let o = owner(&pool).await;
    set(&pool, o, "claude", Some(5)).await;
    // 22:00 UTC 4 декабря — уже 5 декабря в Москве, но ночь: молчит.
    billing::reminder_sweep(&pool, at("2026-12-04T22:00:00Z"))
        .await
        .unwrap();
    // 06:59 UTC — 09:59 в Москве: ещё рано, хотя по UTC утро давно идёт.
    billing::reminder_sweep(&pool, at("2026-12-05T06:59:00Z"))
        .await
        .unwrap();
    assert!(reminders(&pool, o).await.is_empty());
    // 07:00 UTC — 10:00 в Москве: напоминание в день оплаты.
    billing::reminder_sweep(&pool, at("2026-12-05T07:00:00Z"))
        .await
        .unwrap();
    billing::reminder_sweep(&pool, at("2026-12-05T15:00:00Z"))
        .await
        .unwrap();
    assert_eq!(
        reminders(&pool, o).await,
        vec![("due".to_owned(), "2026-12-05".to_owned())]
    );
}

async fn kimi_reminder_is_queued_with_its_label(pool: PgPool) {
    let o = owner(&pool).await;
    set(&pool, o, "kimi", Some(5)).await;
    billing::reminder_sweep(&pool, at("2026-12-02T12:00:00Z"))
        .await
        .unwrap();
    billing::reminder_sweep(&pool, at("2026-12-05T12:00:00Z"))
        .await
        .unwrap();
    assert_eq!(
        reminders(&pool, o).await,
        vec![
            ("before".to_owned(), "2026-12-05".to_owned()),
            ("due".to_owned(), "2026-12-05".to_owned()),
        ]
    );
    // Текст пуша собирается из метки провайдера при отправке.
    assert_eq!(
        billing::reminder_body("kimi", Stage::Due, date(2026, 12, 5)).as_deref(),
        Some("Сегодня оплата Kimi")
    );
}

async fn pushes_off_leave_no_mark(pool: PgPool) {
    notify::configure(&pool, None).await.unwrap();
    let o = owner(&pool).await;
    set(&pool, o, "claude", Some(5)).await;
    billing::reminder_sweep(&pool, at("2026-12-02T10:00:00Z"))
        .await
        .unwrap();
    // Пуши включили в тот же день: напоминание всё же уходит.
    enable_pushes(&pool, "UTC").await;
    billing::reminder_sweep(&pool, at("2026-12-02T11:00:00Z"))
        .await
        .unwrap();
    assert_eq!(reminders(&pool, o).await.len(), 1);
}

#[tokio::test]
async fn reminder_sweep_cases() {
    let pool = canterlot_hub::testkit::db().await;
    run_cases!(pool.clone(), before = clean;
        three_days_before_and_on_the_day_once_each,
        next_month_reminds_again,
        cleared_provider_gets_nothing,
        kimi_reminder_is_queued_with_its_label,
        owner_timezone_decides_the_day,
        pushes_off_leave_no_mark,
    );
}

async fn put(f: &Fixture, key: &str, body: Value) -> (u16, Value) {
    let r = f
        .client
        .send(
            Method::PUT,
            "/api/v1/provider-billing",
            Some(key),
            Some(body),
        )
        .await;
    (r.status.as_u16(), r.json())
}

#[tokio::test]
async fn api_round_trip_and_validation() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let view: Value = f.get("/api/v1/provider-billing").await;
    assert_eq!(view["timezone"], "UTC");
    assert_eq!(
        view["providers"],
        json!([
            {"provider": "claude", "label": "Claude Max", "pay_day": null, "next_payment_on": null, "days_left": null},
            {"provider": "codex", "label": "ChatGPT", "pay_day": null, "next_payment_on": null, "days_left": null},
            {"provider": "opencode", "label": "OpenCode Go", "pay_day": null, "next_payment_on": null, "days_left": null},
            {"provider": "kimi", "label": "Kimi", "pay_day": null, "next_payment_on": null, "days_left": null},
        ])
    );

    let (status, view) = put(&f, "billing-1", json!({"provider": "claude", "pay_day": 5})).await;
    assert_eq!(status, 200);
    let claude = &view["providers"][0];
    assert_eq!(claude["pay_day"], 5);
    // Дата и счёт дней считаются от сегодняшнего дня хаба: проверяем согласованность.
    let today = NaiveDate::parse_from_str(view["today"].as_str().unwrap(), "%Y-%m-%d").unwrap();
    let next = billing::next_payment(today, 5);
    assert_eq!(claude["next_payment_on"], next.to_string());
    assert_eq!(claude["days_left"], (next - today).num_days());
    assert_eq!(view["providers"][1]["pay_day"], Value::Null);
    let again: Value = f.get("/api/v1/provider-billing").await;
    assert_eq!(again["providers"][0]["pay_day"], 5);

    for (key, body) in [
        ("billing-zero", json!({"provider": "codex", "pay_day": 0})),
        ("billing-32", json!({"provider": "codex", "pay_day": 32})),
        (
            "billing-unknown",
            json!({"provider": "gemini", "pay_day": 5}),
        ),
    ] {
        let (status, error) = put(&f, key, body).await;
        assert_eq!(status, 422, "{key}");
        assert_eq!(error["error"]["code"], "provider_billing_invalid", "{key}");
    }
    let (status, _) = put(&f, "billing-missing", json!({"provider": "codex"})).await;
    assert!(status >= 400, "без pay_day тело не принимается");

    let (status, view) = put(
        &f,
        "billing-kimi",
        json!({"provider": "kimi", "pay_day": 15}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(view["providers"][3]["pay_day"], 15);
    assert!(view["providers"][3]["next_payment_on"].is_string());

    let (status, view) = put(
        &f,
        "billing-clear",
        json!({"provider": "claude", "pay_day": null}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(view["providers"][0]["pay_day"], Value::Null);
    assert_eq!(view["providers"][0]["days_left"], Value::Null);
}
