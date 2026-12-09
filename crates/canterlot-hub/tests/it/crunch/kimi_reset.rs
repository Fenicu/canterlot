//! Конец паузы Pi + Kimi: факт лимита от Pi не несёт времени сброса, поэтому конец
//! удержания берётся из сохранённых показаний подписки `kimi`, которую предлагает машина.

use super::*;
use crate::support::cases::{Snapshot, restore, run_cases};

/// Разговор Pi на машине, которая предлагает Kimi и модель без подписки. У разговора уже
/// идёт ход, как у сессии, которую остановил лимит.
async fn pi_conversation(env: &Env, model: &str, crunch: bool) -> Uuid {
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account,models)
         values($1,'pi','pi','Pi','owner',$2)
         on conflict (machine_id,harness) do update set models=excluded.models",
    )
    .bind(env.claude)
    .bind(json!([
        {"id": "kimi-coding/k3", "title": "Kimi"},
        {"id": "home-gemma/27b", "title": "Gemma"}
    ]))
    .execute(&env.pool)
    .await
    .unwrap();
    let id = env.conversation(crunch, true).await;
    sqlx::query("update conversations set harness='pi', model=$2 where id=$1")
        .bind(id)
        .bind(model)
        .execute(&env.pool)
        .await
        .unwrap();
    id
}

fn held(effect: LimitReachedEffect) -> DateTime<Utc> {
    match effect {
        LimitReachedEffect::Held { wake_at, .. } => wake_at,
        other => panic!("expected a hold, got {other:?}"),
    }
}

async fn wakes_of(pool: &PgPool, id: Uuid) -> Vec<Job> {
    jobs(pool, "wake")
        .await
        .into_iter()
        .filter(|job| job.conversation_id == Some(id))
        .collect()
}

/// Показание Kimi под чужой учётной записью: к этой машине оно не относится.
async fn observe_other_account(
    env: &Env,
    account: &str,
    resets_at: DateTime<Utc>,
    at: DateTime<Utc>,
) {
    let mut tx = env.pool.begin().await.unwrap();
    limits::record_observation_in_tx(
        &mut tx,
        env.owner,
        &Observation {
            provider: "kimi".into(),
            account: account.into(),
            window: Window::FiveHour,
            used_permille: 1000,
            resets_at: Some(resets_at),
            observed_at: at,
            source: ObservationSource::Session,
            data_confidence: DataConfidence::Exact,
            machine_id: env.claude,
            execution_id: None,
        },
        at,
        &env.config,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// Исчерпанное пятичасовое окно Kimi с будущим сбросом: пауза кончается им.
async fn five_hour_reset_from_stored_kimi_reading(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = pi_conversation(&env, "kimi-coding/k3", true).await;
    let now = start();
    let reset = now + TimeDelta::hours(3);
    env.observe("kimi", Window::FiveHour, 1000, Some(reset), now - secs(60))
        .await;
    let wake_at = held(
        env.limit_reached(id, "pi", Window::FiveHour, None, now)
            .await,
    );
    assert_eq!(wake_at, reset, "the pause ends at the Kimi window reset");
    assert!(
        holds(&pool, id)
            .await
            .contains(&quota_hold("pi", "five_hour", reset))
    );
    let wakes = wakes_of(&pool, id).await;
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].run_at, reset + secs(20));
    let held = events_of(&pool, id, "crunch_held").await;
    assert_eq!(held.len(), 1);
    assert_eq!(
        held[0]["wake_at"],
        reset.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    );
    // Событие факта и карточка называют тот же срок, что и удержание.
    let facts = events_of(&pool, id, "limit_reached").await;
    assert_eq!(facts.len(), 1);
    assert_eq!(
        facts[0]["resets_at"],
        reset.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    );
    assert!(resume_pending(&pool, id).await);
}

/// Исчерпано только месячное окно: берётся самый поздний сброс исчерпанных окон.
async fn monthly_exhausted_reset_wins(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = pi_conversation(&env, "kimi-coding/k3", true).await;
    let now = start();
    let monthly = now + TimeDelta::days(10);
    env.observe("kimi", Window::Monthly, 1000, Some(monthly), now - secs(60))
        .await;
    env.observe(
        "kimi",
        Window::FiveHour,
        400,
        Some(now + TimeDelta::hours(1)),
        now - secs(60),
    )
    .await;
    let wake_at = held(
        env.limit_reached(id, "pi", Window::FiveHour, None, now)
            .await,
    );
    assert_eq!(wake_at, monthly);
    assert!(
        holds(&pool, id)
            .await
            .contains(&quota_hold("pi", "five_hour", monthly))
    );
}

/// Ни одно окно не исчерпано: конец паузы — сброс окна самого факта.
async fn fact_window_reset_without_exhaustion(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = pi_conversation(&env, "kimi-coding/k3", true).await;
    let now = start();
    let reset = now + TimeDelta::hours(2);
    env.observe("kimi", Window::FiveHour, 990, Some(reset), now - secs(60))
        .await;
    let wake_at = held(
        env.limit_reached(id, "pi", Window::FiveHour, None, now)
            .await,
    );
    assert_eq!(wake_at, reset);
}

/// Показаний учётной записи нет: остаётся прежний запасной срок.
async fn no_readings_keeps_the_unknown_reset_retry(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = pi_conversation(&env, "kimi-coding/k3", true).await;
    let now = start();
    let wake_at = held(
        env.limit_reached(id, "pi", Window::FiveHour, None, now)
            .await,
    );
    assert_eq!(wake_at, now + secs(1800));
}

/// Показания есть только у чужой учётной записи: к сессии они не применяются.
async fn other_account_readings_keep_the_unknown_reset_retry(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = pi_conversation(&env, "kimi-coding/k3", true).await;
    let now = start();
    observe_other_account(&env, "b-acct", now + TimeDelta::hours(3), now - secs(60)).await;
    let wake_at = held(
        env.limit_reached(id, "pi", Window::FiveHour, None, now)
            .await,
    );
    assert_eq!(wake_at, now + secs(1800));
}

/// Сброс в прошлом не годится: остаётся прежний запасной срок.
async fn past_reset_keeps_the_unknown_reset_retry(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = pi_conversation(&env, "kimi-coding/k3", true).await;
    let now = start();
    env.observe(
        "kimi",
        Window::FiveHour,
        1000,
        Some(now - TimeDelta::hours(1)),
        now - TimeDelta::hours(2),
    )
    .await;
    let wake_at = held(
        env.limit_reached(id, "pi", Window::FiveHour, None, now)
            .await,
    );
    assert_eq!(wake_at, now + secs(1800));
}

/// Модель Pi без подписки: «кранч» не ждёт сброса Kimi. Факт записывается, а сессия
/// получает свою короткую паузу с пробуждением; пробуждение снимает её по часам, без
/// показаний подписки.
async fn exempt_model_takes_its_own_short_pause_and_resumes(pool: PgPool) {
    let mut env = Env::new(&pool).await;
    let id = pi_conversation(&env, "home-gemma/27b", true).await;
    let now = start();
    // Исчерпанное окно Kimi не должно стать сроком паузы: подписка харнесса не участвует.
    env.observe(
        "kimi",
        Window::FiveHour,
        1000,
        Some(now + TimeDelta::hours(3)),
        now - secs(60),
    )
    .await;
    let effect = env
        .limit_reached(id, "pi", Window::FiveHour, None, now)
        .await;
    let retry = now + TimeDelta::from_std(env.config.unknown_reset_retry).unwrap();
    assert_eq!(held(effect), retry);
    let (pauses, holds_now, _) = queue(&pool, id).await;
    assert!(pauses.is_empty(), "not a plain pause: {pauses:?}");
    assert!(matches!(
        holds_now.as_slice(),
        [HoldReason::QuotaExhausted {
            provider,
            window,
            wake_at,
            unmetered: true,
            ..
        }] if provider == "pi" && window == "five_hour" && *wake_at == retry
    ));
    assert!(resume_pending(&pool, id).await);
    let wakes = wakes_of(&pool, id).await;
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].state, "pending");
    assert_eq!(wakes[0].payload["unmetered"], true);
    assert_eq!(events_of(&pool, id, "crunch_held").await.len(), 1);
    // Факт лимита записывается как всегда.
    let facts = events_of(&pool, id, "limit_reached").await;
    assert_eq!(facts.len(), 1);
    assert!(facts[0]["resets_at"].is_null());
    // Пробуждение снимает свою паузу по часам, не дожидаясь показаний Kimi.
    env.triggered();
    let report = env.tick(retry + secs(30)).await;
    assert_eq!(report.fired, 1);
    assert!(!has_quota(&holds(&pool, id).await));
    assert_eq!(
        wake_texts(&pool, id).await,
        vec![env.config.default_resume_text.clone()]
    );
    assert!(!resume_pending(&pool, id).await);
    assert!(env.take_polls().is_empty(), "no subscription poll");
    assert_eq!(events_of(&pool, id, "crunch_woken").await.len(), 1);
}

/// «Продолжить при сбросе» на модели без подписки: одноразовое удержание снимается по
/// часам, показания подписки харнесса ему не нужны.
async fn resume_at_reset_works_on_an_exempt_model(pool: PgPool) {
    let mut env = Env::new(&pool).await;
    let id = pi_conversation(&env, "home-gemma/27b", false).await;
    let now = start();
    let reset = now + TimeDelta::hours(2);
    env.observe("kimi", Window::FiveHour, 1000, Some(reset), now - secs(60))
        .await;
    let effect = env
        .limit_reached(id, "pi", Window::FiveHour, Some(reset), now)
        .await;
    assert_eq!(effect, LimitReachedEffect::Paused);
    let (pauses, hold_now, _) = queue(&pool, id).await;
    assert!(matches!(
        pauses.as_slice(),
        [PauseReason::LimitReached {
            unmetered: true,
            ..
        }]
    ));
    assert!(!has_quota(&hold_now));
    let armed = crunch::resume_at_reset(
        &pool,
        env.owner,
        id,
        "auto-exempt",
        &env.config,
        now,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(matches!(armed, crunch::ResumeAtResetOutcome::Armed));
    let hold_now = holds(&pool, id).await;
    assert!(matches!(
        hold_now.as_slice(),
        [HoldReason::QuotaExhausted {
            unmetered: true,
            wake_at,
            ..
        }] if *wake_at == reset
    ));
    let wakes = wakes_of(&pool, id).await;
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].payload["one_shot"], true);
    assert!(resume_pending(&pool, id).await);
    let report = env.tick(reset + secs(30)).await;
    assert_eq!(report.fired, 1);
    assert!(!has_quota(&holds(&pool, id).await));
    assert_eq!(
        wake_texts(&pool, id).await,
        vec![env.config.default_resume_text.clone()]
    );
    assert!(env.take_polls().is_empty(), "no subscription poll");
}

/// Pi с пустым или голым id — «неизвестно»: действует обычное правило харнесса.
async fn pi_unknown_model_keeps_the_harness_rule(pool: PgPool) {
    let env = Env::new(&pool).await;
    for (model, name) in [("", "empty"), ("gemma-27b", "bare")] {
        let id = pi_conversation(&env, model, true).await;
        let now = start();
        let effect = env
            .limit_reached(id, "pi", Window::FiveHour, Some(now + secs(600)), now)
            .await;
        assert!(
            matches!(effect, LimitReachedEffect::Held { .. }),
            "{name}: unknown model keeps the harness hold, got {effect:?}"
        );
        let hold_now = holds(&pool, id).await;
        assert!(
            hold_now.iter().any(|hold| matches!(
                hold,
                HoldReason::QuotaExhausted {
                    unmetered: false,
                    ..
                }
            )),
            "{name}: {hold_now:?}"
        );
    }
}

/// Без «кранча» пауза тоже кончается сбросом Kimi, и событие называет тот же срок.
async fn non_crunch_pause_uses_the_kimi_reset(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = pi_conversation(&env, "kimi-coding/k3", false).await;
    let now = start();
    let reset = now + TimeDelta::hours(3);
    env.observe("kimi", Window::FiveHour, 1000, Some(reset), now - secs(60))
        .await;
    let effect = env
        .limit_reached(id, "pi", Window::FiveHour, None, now)
        .await;
    assert_eq!(effect, LimitReachedEffect::Paused);
    let (pauses, holds, _) = queue(&pool, id).await;
    assert_eq!(
        pauses,
        vec![PauseReason::LimitReached {
            provider: Some("pi".into()),
            account: "owner".into(),
            window: Some("five_hour".into()),
            resets_at: Some(reset),
            unmetered: false,
            model: None,
        }]
    );
    assert!(!has_quota(&holds));
    let facts = events_of(&pool, id, "limit_reached").await;
    assert_eq!(facts.len(), 1);
    assert_eq!(
        facts[0]["resets_at"],
        reset.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    );
}

/// Без «кранча» и без показаний срок паузы остаётся неизвестным, как раньше.
async fn non_crunch_pause_without_readings_keeps_no_reset(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = pi_conversation(&env, "kimi-coding/k3", false).await;
    let now = start();
    env.limit_reached(id, "pi", Window::FiveHour, None, now)
        .await;
    let (pauses, _, _) = queue(&pool, id).await;
    assert_eq!(
        pauses,
        vec![PauseReason::LimitReached {
            provider: Some("pi".into()),
            account: "owner".into(),
            window: Some("five_hour".into()),
            resets_at: None,
            unmetered: false,
            model: None,
        }]
    );
    let facts = events_of(&pool, id, "limit_reached").await;
    assert_eq!(facts.len(), 1);
    assert!(facts[0]["resets_at"].is_null());
}

/// Удержание Pi проверяется по показаниям Kimi: новый сброс выпускает ход, не дожидаясь часов.
async fn wake_verifies_against_kimi_readings(pool: PgPool) {
    let mut env = Env::with_config(&pool, patient_config()).await;
    let id = pi_conversation(&env, "kimi-coding/k3", true).await;
    let now = start();
    let reset = now + TimeDelta::hours(3);
    env.observe("kimi", Window::FiveHour, 1000, Some(reset), now - secs(60))
        .await;
    env.limit_reached(id, "pi", Window::FiveHour, None, now)
        .await;
    env.observe(
        "kimi",
        Window::FiveHour,
        120,
        Some(reset + TimeDelta::hours(5)),
        reset + secs(30),
    )
    .await;
    let report = env.tick(reset + secs(60)).await;
    assert_eq!((report.fired, report.retried), (1, 0));
    assert!(!has_quota(&holds(&pool, id).await));
    assert_eq!(
        wake_texts(&pool, id).await,
        vec![LimitsConfig::default().default_resume_text]
    );
}

/// Пока окно Kimi полно, удержание стоит, а повтор просит опрос Kimi, а не Pi.
async fn wake_keeps_the_hold_with_a_full_kimi_reading(pool: PgPool) {
    let mut env = Env::with_config(&pool, patient_config()).await;
    let id = pi_conversation(&env, "kimi-coding/k3", true).await;
    let now = start();
    let reset = now + TimeDelta::hours(3);
    env.observe("kimi", Window::FiveHour, 1000, Some(reset), now - secs(60))
        .await;
    env.limit_reached(id, "pi", Window::FiveHour, None, now)
        .await;
    env.observe(
        "kimi",
        Window::FiveHour,
        1000,
        Some(reset + TimeDelta::hours(5)),
        reset + secs(30),
    )
    .await;
    let report = env.tick(reset + secs(60)).await;
    assert_eq!((report.fired, report.retried), (0, 1));
    assert!(has_quota(&holds(&pool, id).await));
    assert!(wake_texts(&pool, id).await.is_empty());
    assert_eq!(env.take_polls(), vec![(env.claude, "kimi".to_owned())]);
}

/// Время сброса в самом факте сильнее сохранённых показаний.
async fn fact_reset_wins_over_stored_reading(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = pi_conversation(&env, "kimi-coding/k3", true).await;
    let now = start();
    let fact_reset = now + TimeDelta::hours(1);
    env.observe(
        "kimi",
        Window::FiveHour,
        1000,
        Some(now + TimeDelta::hours(3)),
        now - secs(60),
    )
    .await;
    let wake_at = held(
        env.limit_reached(id, "pi", Window::FiveHour, Some(fact_reset), now)
            .await,
    );
    assert_eq!(wake_at, fact_reset);
}

#[tokio::test]
async fn kimi_reset_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        five_hour_reset_from_stored_kimi_reading,
        monthly_exhausted_reset_wins,
        fact_window_reset_without_exhaustion,
        no_readings_keeps_the_unknown_reset_retry,
        other_account_readings_keep_the_unknown_reset_retry,
        past_reset_keeps_the_unknown_reset_retry,
        exempt_model_takes_its_own_short_pause_and_resumes,
        resume_at_reset_works_on_an_exempt_model,
        pi_unknown_model_keeps_the_harness_rule,
        fact_reset_wins_over_stored_reading,
        non_crunch_pause_uses_the_kimi_reset,
        non_crunch_pause_without_readings_keeps_no_reset,
        wake_verifies_against_kimi_readings,
        wake_keeps_the_hold_with_a_full_kimi_reading,
    );
}
