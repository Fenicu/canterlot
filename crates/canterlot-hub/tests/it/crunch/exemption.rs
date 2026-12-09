//! Модель вне подписки харнесса не держится лимитом этой подписки: допуск, резерв, «кранч»,
//! ожидание сброса и возобновление к ней не применяются. Пустой, голый или пропавший из
//! каталога id — «неизвестно», и действует обычное правило харнесса.

use super::*;
use crate::support::cases::{Snapshot, restore, run_cases};

const GO: &str = "opencode-go/deepseek-v4.1-flash";
const API: &str = "anthropic/claude-opus-4-8";
const BARE: &str = "gemma-27b";

/// Каталог OpenCode со смешанными провайдерами и разговор на выбранной модели.
async fn opencode_conversation(env: &Env, model: &str, crunch: bool, live: bool) -> Uuid {
    sqlx::query(
        "insert into machine_harnesses
            (machine_id,harness,provider,title,account,models,permission_modes,settings_midsession)
         values($1,'opencode','opencode','OpenCode','owner',$2,'[\"bypass\"]'::jsonb,true)
         on conflict (machine_id,harness) do update set
            models=excluded.models, permission_modes=excluded.permission_modes,
            settings_midsession=true",
    )
    .bind(env.claude)
    .bind(json!([
        {"id": GO, "title": "Go", "efforts": ["low", "high"]},
        {"id": API, "title": "API", "efforts": ["low", "high"]},
        {"id": BARE, "title": "Bare", "efforts": ["low", "high"]},
    ]))
    .execute(&env.pool)
    .await
    .unwrap();
    sqlx::query("update machines set capabilities='{\"pilot_v1\"}' where id=$1")
        .bind(env.claude)
        .execute(&env.pool)
        .await
        .unwrap();
    let id = env.conversation(crunch, live).await;
    sqlx::query("update conversations set harness='opencode',model=$2,effort='low' where id=$1")
        .bind(id)
        .bind(model)
        .execute(&env.pool)
        .await
        .unwrap();
    id
}

fn has_limit_hold(holds: &[HoldReason], provider: &str) -> bool {
    holds.iter().any(|hold| {
        matches!(
            hold,
            HoldReason::QuotaExhausted { provider: p, .. }
                | HoldReason::WeeklyReserve { provider: p, .. }
            if p == provider
        )
    })
}

/// OpenCode на `anthropic/*` не держится резервом Go, пока метered-сессии того же провайдера
/// стоят в «кранче».
async fn opencode_api_model_ignores_the_go_reserve(pool: PgPool) {
    let mut env = Env::new(&pool).await;
    let metered = opencode_conversation(&env, GO, true, true).await;
    let exempt = opencode_conversation(&env, API, true, true).await;
    let now = start();
    let reset = now + TimeDelta::days(2);
    env.observe("opencode", Window::Weekly, 960, Some(reset), now)
        .await;
    env.tick(now).await;
    assert!(
        has_weekly(&holds(&pool, metered).await, "opencode"),
        "the metered session enters the reserve"
    );
    assert!(
        !has_limit_hold(&holds(&pool, exempt).await, "opencode"),
        "the API-key session is not held by Go"
    );
    env.submit(exempt, "api-input").await;
    assert!(
        matches!(
            dispatch_next(&pool, exempt, gate(), Uuid::now_v7())
                .await
                .unwrap(),
            DispatchOutcome::Dispatched { .. }
        ),
        "the API-key session goes out while Go is in crunch"
    );
}

/// Новый разговор на модели без подписки не получает резерв харнесса при создании.
async fn new_opencode_api_session_starts_without_the_go_hold(pool: PgPool) {
    let mut env = Env::new(&pool).await;
    opencode_conversation(&env, API, false, false).await;
    let now = start();
    env.observe(
        "opencode",
        Window::Weekly,
        960,
        Some(now + TimeDelta::days(2)),
        now,
    )
    .await;
    env.tick(now).await;
    for (key, model) in [("create-api", API), ("create-go", GO)] {
        let mut request = new_conversation(&env, true);
        request.harness = "opencode".into();
        request.model = model.into();
        let created = conversations::create(
            &pool,
            key,
            request,
            &env.config,
            Uuid::now_v7(),
            &env.registry,
        )
        .await
        .unwrap();
        let held = has_weekly(&holds(&pool, created.conversation_id).await, "opencode");
        assert_eq!(held, model == GO, "{key}");
    }
}

/// Ожидающая смена на Go: следующий ввод судится по Go, а не по прежней бесплатной модели.
async fn pending_switch_to_go_is_admitted_under_go(pool: PgPool) {
    let mut env = Env::new(&pool).await;
    let id = opencode_conversation(&env, API, true, true).await;
    let now = start();
    env.observe(
        "opencode",
        Window::Weekly,
        960,
        Some(now + TimeDelta::days(2)),
        now,
    )
    .await;
    env.tick(now).await;
    assert!(
        !has_limit_hold(&holds(&pool, id).await, "opencode"),
        "the API-key session is not held yet"
    );
    conversations::change_settings(
        &pool,
        env.owner,
        id,
        "switch-to-go",
        SettingsPatch {
            model: Some(GO.into()),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    env.submit(id, "go-input").await;
    let outcome = dispatch_next(&pool, id, gate(), Uuid::now_v7())
        .await
        .unwrap();
    assert!(
        matches!(outcome, DispatchOutcome::Blocked(ref reasons) if reasons.iter().any(|r| matches!(r, BlockReason::Held(_)))),
        "the pending Go switch is held by the Go reserve: {outcome:?}"
    );
}

/// Ожидающая смена с Go на модель без подписки снимает удержание Go и паузу, отправляет
/// уведомления и выпускает ввод со сменой; остановка владельцем остаётся.
async fn pending_switch_away_from_go_releases_the_hold_and_the_input_goes_out(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = opencode_conversation(&env, GO, true, true).await;
    let now = start();
    let reset = now + TimeDelta::hours(2);
    env.limit_reached(id, "opencode", Window::FiveHour, Some(reset), now)
        .await;
    assert!(has_quota(&holds(&pool, id).await));
    assert!(resume_pending(&pool, id).await);
    assert_eq!(pending(&pool, "wake").await.len(), 1);
    // Независимая причина удержания не должна сниматься сверкой.
    sqlx::query("update queue_state set pause_reasons='[{\"reason\":\"user_stop\"}]'::jsonb where conversation_id=$1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    conversations::change_settings(
        &pool,
        env.owner,
        id,
        "switch-to-api",
        SettingsPatch {
            model: Some(API.into()),
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let (pauses, holds_now, _) = queue(&pool, id).await;
    assert!(
        !has_quota(&holds_now),
        "the Go crunch hold is released: {holds_now:?}"
    );
    assert_eq!(
        pauses,
        vec![PauseReason::UserStop],
        "the owner stop survives reconciliation"
    );
    assert!(
        pending(&pool, "wake").await.is_empty(),
        "the Go wake no longer waits"
    );
    assert!(!resume_pending(&pool, id).await);
    env.submit(id, "switched-input").await;
    // Ответ после остановки владельцем возможен только новой командой; для проверки
    // самого выпуска ввода убираем остановку, как это сделал бы владелец.
    sqlx::query("update queue_state set pause_reasons='[]'::jsonb where conversation_id=$1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        dispatch_next(&pool, id, gate(), Uuid::now_v7())
            .await
            .unwrap(),
        DispatchOutcome::Dispatched { .. }
    ));
}

/// Пустой и голый id — «неизвестно»: правило харнесса действует как раньше.
async fn unknown_model_keeps_the_harness_rule(pool: PgPool) {
    let env = Env::new(&pool).await;
    for (model, name) in [("", "empty"), (BARE, "bare"), ("missing/model", "gone")] {
        let id = opencode_conversation(&env, model, true, true).await;
        let now = start();
        let effect = env
            .limit_reached(id, "opencode", Window::FiveHour, Some(now + secs(600)), now)
            .await;
        assert!(
            matches!(effect, LimitReachedEffect::Held { .. }),
            "{name}: unknown model keeps the crunch hold, got {effect:?}"
        );
    }
}

/// Показание лимита от сессии на модели без подписки не двигает резерв Go и не держит
/// другие разговоры Go.
async fn exempt_session_reading_does_not_enter_the_go_reserve(pool: PgPool) {
    let env = Env::new(&pool).await;
    let exempt = opencode_conversation(&env, API, true, true).await;
    let metered = opencode_conversation(&env, GO, true, true).await;
    let execution: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(exempt)
    .fetch_one(&pool)
    .await
    .unwrap();
    let now = start();
    let mut tx = pool.begin().await.unwrap();
    limits::record_observation_in_tx(
        &mut tx,
        env.owner,
        &Observation {
            provider: "opencode".into(),
            account: "owner".into(),
            window: Window::Weekly,
            used_permille: 1000,
            resets_at: Some(now + TimeDelta::days(2)),
            observed_at: now,
            source: ObservationSource::Session,
            data_confidence: DataConfidence::Exact,
            machine_id: env.claude,
            execution_id: Some(execution),
        },
        now,
        &env.config,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(
        !reserve(&pool, "opencode").await.0,
        "an exempt session does not enter the Go reserve"
    );
    assert!(pending(&pool, "limit_rule").await.is_empty());
    assert!(!has_limit_hold(&holds(&pool, metered).await, "opencode"));
}

#[tokio::test]
async fn limits_exemption_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        opencode_api_model_ignores_the_go_reserve,
        new_opencode_api_session_starts_without_the_go_hold,
        pending_switch_to_go_is_admitted_under_go,
        pending_switch_away_from_go_releases_the_hold_and_the_input_goes_out,
        unknown_model_keeps_the_harness_rule,
        exempt_session_reading_does_not_enter_the_go_reserve,
    );
}
