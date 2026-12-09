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

/// Показание сессии относится к подписке, а не к сессии: расход Go, снятый сессией на
/// модели без подписки, — это настоящий расход Go, и резерв реагирует на него как раньше.
/// Освобождение касается факта лимита и удержаний разговора, а не учёта подписки.
async fn subscription_reading_from_an_exempt_session_still_counts(pool: PgPool) {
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
        reserve(&pool, "opencode").await.0,
        "the real weekly usage of the subscription enters the reserve"
    );
    assert!(!pending(&pool, "limit_rule").await.is_empty());
    let mut env = env;
    env.tick(now).await;
    assert!(has_weekly(&holds(&pool, metered).await, "opencode"));
    assert!(
        !has_limit_hold(&holds(&pool, exempt).await, "opencode"),
        "the exempt conversation itself is not held"
    );
}

/// Сверка снимает удержание и паузу, пока планировщик держит строку пробуждения:
/// под очередью ждать `scheduled_jobs` нельзя, занятое задание само увидит снятие.
async fn reconcile_does_not_wait_for_a_claimed_wake(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = opencode_conversation(&env, GO, true, true).await;
    let now = start();
    env.limit_reached(
        id,
        "opencode",
        Window::FiveHour,
        Some(now + TimeDelta::hours(1)),
        now,
    )
    .await;
    assert!(has_quota(&holds(&pool, id).await));
    let wake: Uuid = sqlx::query_scalar(
        "select id from scheduled_jobs where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    // Планировщик захватил задание и держит его строку до конца обработчика.
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("select id from scheduled_jobs where id=$1 for update")
        .bind(wake)
        .execute(&mut *holder)
        .await
        .unwrap();
    let switched = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        conversations::change_settings(
            &pool,
            env.owner,
            id,
            "switch-with-a-claimed-wake",
            SettingsPatch {
                model: Some(API.into()),
                ..Default::default()
            },
            Uuid::now_v7(),
        ),
    )
    .await;
    holder.rollback().await.unwrap();
    switched
        .expect("reconciliation must not wait for a claimed wake row")
        .unwrap();
    assert!(
        !has_quota(&holds(&pool, id).await),
        "the Go hold is released without waiting for the job"
    );
    let state: String = sqlx::query_scalar("select state from scheduled_jobs where id=$1")
        .bind(wake)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "pending", "the claimed job stays with the scheduler");
}

/// Принятая квитанция смены на модель без подписки снимает удержание и паузу, и её
/// собственная копия очереди не возвращает их обратно.
async fn accepted_switch_releases_holds_and_pauses_for_good(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = opencode_conversation(&env, GO, true, true).await;
    let now = start();
    let reset = now + TimeDelta::hours(2);
    // Смена уже ждёт ввода; очередь пока чиста.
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
    env.submit(id, "switch-input").await;
    assert!(matches!(
        dispatch_next(&pool, id, gate(), Uuid::now_v7())
            .await
            .unwrap(),
        DispatchOutcome::Dispatched { .. }
    ));
    let command: Uuid = sqlx::query_scalar(
        "select command_id from inputs where conversation_id=$1 and state='dispatched'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    // Пока ввод в пути, ход прежней модели сообщил лимит: удержание и пауза пары.
    sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
        .bind(id)
        .bind(sqlx::types::Json(vec![PauseReason::LimitReached {
            provider: Some("opencode".into()),
            account: "owner".into(),
            window: Some("weekly".into()),
            resets_at: Some(reset),
            unmetered: false,
            model: None,
        }]))
        .execute(&pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let execution = live_execution(&pool, id).await;
    limits::on_limit_reached_in_tx(
        &mut tx,
        env.owner,
        &ExecutionRef {
            execution_id: execution,
            conversation_id: id,
            machine_id: env.claude,
        },
        &LimitReached {
            execution_id: execution.to_string(),
            provider: "opencode".into(),
            window: proto_window(Window::FiveHour),
            resets_at_ms: reset.timestamp_millis() as u64,
            input_command_id: String::new(),
            account: String::new(),
            ..Default::default()
        },
        &env.config,
        now,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(has_quota(&holds(&pool, id).await), "a hold is present");
    // Квитанция подтверждает смену: сверка снимает и удержание, и паузу.
    let outcome =
        receipts::apply_input_receipt(&pool, command, 1, InputReceipt::Accepted, Uuid::now_v7())
            .await
            .unwrap();
    assert!(matches!(outcome, receipts::ApplyOutcome::Applied { .. }));
    assert_eq!(
        sqlx::query_scalar::<_, String>("select model from conversations where id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap(),
        API
    );
    let (pauses, holds_now, _) = queue(&pool, id).await;
    assert!(
        !has_quota(&holds_now),
        "the hold stays released: {holds_now:?}"
    );
    assert!(
        pauses.is_empty(),
        "the limit pause of the pair stays released: {pauses:?}"
    );
    assert!(!resume_pending(&pool, id).await);
    assert!(pending(&pool, "wake").await.is_empty());
    // Следующая выдача не возвращает снятое: модель осталась без подписки.
    env.submit(id, "after-switch").await;
    let _ = dispatch_next(&pool, id, gate(), Uuid::now_v7()).await;
    let (pauses, holds_now, _) = queue(&pool, id).await;
    assert!(!has_quota(&holds_now), "{holds_now:?}");
    assert!(pauses.is_empty(), "{pauses:?}");
}

/// Удержание, пробуждение и `resume_pending`, поставленные до правила, следующая же
/// выдача снимает: модель разговора уже без подписки.
async fn stored_hold_and_wake_on_an_exempt_conversation_do_not_block(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = opencode_conversation(&env, API, true, true).await;
    let now = start();
    place_go_hold(&env, id, "owner", now).await;
    assert!(has_quota(&holds(&pool, id).await));
    assert!(resume_pending(&pool, id).await);
    env.submit(id, "held-input").await;
    assert!(
        matches!(
            dispatch_next(&pool, id, gate(), Uuid::now_v7())
                .await
                .unwrap(),
            DispatchOutcome::Dispatched { .. }
        ),
        "the stored hold does not keep the exempt input"
    );
    assert!(!has_quota(&holds(&pool, id).await));
    assert!(!resume_pending(&pool, id).await);
    assert!(pending(&pool, "wake").await.is_empty());
}

/// Удержание и пауза прежней учётной записи тоже снимаются: сверка смотрит на
/// провайдера, а не на нынешнюю метку харнесса.
async fn reconciliation_releases_a_hold_of_an_earlier_account(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = opencode_conversation(&env, GO, true, true).await;
    let now = start();
    place_go_hold(&env, id, "b-opencode", now).await;
    sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
        .bind(id)
        .bind(sqlx::types::Json(vec![PauseReason::LimitReached {
            provider: Some("opencode".into()),
            account: "b-opencode".into(),
            window: Some("weekly".into()),
            resets_at: None,
            unmetered: false,
            model: None,
        }]))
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
        "the hold of the earlier account is released: {holds_now:?}"
    );
    assert!(pauses.is_empty(), "its pause is released too: {pauses:?}");
    assert!(pending(&pool, "wake").await.is_empty());
}

/// Подтверждённый id остаётся доказанным, даже когда фильтр каталога убрал модель из
/// карточки машины: освобождение не зависит от списка `models`.
async fn confirmed_model_hidden_by_the_catalog_filter_stays_exempt(pool: PgPool) {
    let mut env = Env::new(&pool).await;
    let id = opencode_conversation(&env, API, true, true).await;
    // Карточка машины показывает только Go: API-модель скрыта фильтром каталога.
    sqlx::query("update machine_harnesses set models=$3 where machine_id=$1 and harness=$2")
        .bind(env.claude)
        .bind("opencode")
        .bind(json!([{"id": GO, "title": "Go", "efforts": ["low", "high"]}]))
        .execute(&pool)
        .await
        .unwrap();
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
        "the hidden but confirmed id is not held by Go"
    );
    env.submit(id, "hidden-input").await;
    assert!(
        matches!(
            dispatch_next(&pool, id, gate(), Uuid::now_v7())
                .await
                .unwrap(),
            DispatchOutcome::Dispatched { .. }
        ),
        "the hidden but confirmed id goes out while Go is in reserve"
    );
}

/// Смена, отброшенная повторной проверкой, не считается следующей доставкой: решение
/// освобождения принимается по подтверждённой модели.
async fn revalidation_drops_the_pending_model_before_the_exemption_decision(pool: PgPool) {
    let mut env = Env::new(&pool).await;
    let id = opencode_conversation(&env, GO, true, true).await;
    // У API-модели глубина только `low`; действующая у разговора — `high`, поэтому
    // повторная проверка снимет ожидающую модель.
    sqlx::query("update machine_harnesses set models=$3 where machine_id=$1 and harness=$2")
        .bind(env.claude)
        .bind("opencode")
        .bind(json!([
            {"id": GO, "title": "Go", "efforts": ["low", "high"]},
            {"id": API, "title": "API", "efforts": ["low"]},
        ]))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update conversations set effort='high',pending_settings=$2 where id=$1")
        .bind(id)
        .bind(json!({"model": API}))
        .execute(&pool)
        .await
        .unwrap();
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
    env.submit(id, "stale-pending").await;
    let outcome = dispatch_next(&pool, id, gate(), Uuid::now_v7())
        .await
        .unwrap();
    assert!(
        matches!(outcome, DispatchOutcome::Blocked(ref reasons) if reasons.iter().any(|r| matches!(r, BlockReason::Held(_)))),
        "the dropped switch is judged by the confirmed Go model: {outcome:?}"
    );
    let pending: Value =
        sqlx::query_scalar("select pending_settings from conversations where id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(pending.get("model").is_none(), "{pending}");
}

/// Факт лимита при ожидающей смене с Go на модель без подписки судится по модели хода:
/// это удержание Go, и ввод со сменой оно не держит.
async fn limit_fact_with_a_pending_switch_away_from_the_subscription(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = opencode_conversation(&env, GO, true, true).await;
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
    let now = start();
    let reset = now + TimeDelta::hours(2);
    env.limit_reached(id, "opencode", Window::FiveHour, Some(reset), now)
        .await;
    let holds_now = holds(&pool, id).await;
    assert!(
        has_quota(&holds_now),
        "the Go fact keeps the harness hold: {holds_now:?}"
    );
    assert!(
        !holds_now.iter().any(|hold| matches!(
            hold,
            HoldReason::QuotaExhausted {
                unmetered: true,
                ..
            }
        )),
        "the pending exempt model does not make it an own pause"
    );
    assert!(resume_pending(&pool, id).await);
    env.submit(id, "switch-input").await;
    assert!(
        matches!(
            dispatch_next(&pool, id, gate(), Uuid::now_v7())
                .await
                .unwrap(),
            DispatchOutcome::Dispatched { .. }
        ),
        "the input carrying the switch goes out"
    );
    assert!(!has_quota(&holds(&pool, id).await));
}

/// Обратно: факт на модели без подписки при ожидающей смене на Go — своя короткая
/// пауза сессии, и ввод со сменой она не держит.
async fn limit_fact_with_a_pending_switch_to_the_subscription(pool: PgPool) {
    let env = Env::new(&pool).await;
    let id = opencode_conversation(&env, API, true, true).await;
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
    let now = start();
    let reset = now + TimeDelta::hours(2);
    let effect = env
        .limit_reached(id, "opencode", Window::FiveHour, Some(reset), now)
        .await;
    assert!(
        matches!(effect, LimitReachedEffect::Held { .. }),
        "{effect:?}"
    );
    let holds_now = holds(&pool, id).await;
    assert!(
        holds_now.iter().any(|hold| matches!(
            hold,
            HoldReason::QuotaExhausted {
                unmetered: true,
                ..
            }
        )),
        "the fact of the exempt model is its own pause: {holds_now:?}"
    );
    env.submit(id, "switch-input").await;
    assert!(
        matches!(
            dispatch_next(&pool, id, gate(), Uuid::now_v7())
                .await
                .unwrap(),
            DispatchOutcome::Dispatched { .. }
        ),
        "the input carrying the switch to Go is not held by the own pause"
    );
    assert!(!has_quota(&holds(&pool, id).await));
}

/// Отказ воркера от смены оставляет подтверждённую модель, и правило Go снова решает.
async fn rejected_switch_keeps_the_confirmed_model_rule(pool: PgPool) {
    let mut env = Env::new(&pool).await;
    let id = opencode_conversation(&env, GO, true, true).await;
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
    assert!(has_weekly(&holds(&pool, id).await, "opencode"));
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
    assert!(
        !has_weekly(&holds(&pool, id).await, "opencode"),
        "the pending switch releases the reserve"
    );
    env.submit(id, "switch-input").await;
    assert!(matches!(
        dispatch_next(&pool, id, gate(), Uuid::now_v7())
            .await
            .unwrap(),
        DispatchOutcome::Dispatched { .. }
    ));
    let command: Uuid = sqlx::query_scalar(
        "select command_id from inputs where conversation_id=$1 and state='dispatched'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    receipts::apply_input_receipt(
        &pool,
        command,
        1,
        InputReceipt::ExplicitRejection {
            reason: "settings_unavailable".into(),
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("select model from conversations where id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap(),
        GO,
        "the rejected switch leaves the confirmed model"
    );
    env.submit(id, "after-rejection").await;
    let outcome = dispatch_next(&pool, id, gate(), Uuid::now_v7())
        .await
        .unwrap();
    assert!(
        matches!(outcome, DispatchOutcome::Blocked(ref reasons) if reasons.iter().any(|r| matches!(r, BlockReason::Held(_)))),
        "the confirmed Go model is held by its reserve again: {outcome:?}"
    );
}

/// Недельное правило и смена метки учётной записи не возвращают удержание разговору
/// на модели без подписки.
async fn weekly_rule_and_relabel_leave_an_exempt_conversation_alone(pool: PgPool) {
    let mut env = Env::new(&pool).await;
    let exempt = opencode_conversation(&env, API, true, true).await;
    let metered = opencode_conversation(&env, GO, true, true).await;
    let now = start();
    let reset = now + TimeDelta::days(2);
    // Удержание, оставшееся от прежней модели, правило снимает.
    place_go_hold(&env, exempt, "owner", now).await;
    env.observe("opencode", Window::Weekly, 960, Some(reset), now)
        .await;
    env.tick(now).await;
    assert!(
        !has_weekly(&holds(&pool, exempt).await, "opencode"),
        "the weekly rule leaves the exempt conversation alone"
    );
    assert!(has_weekly(&holds(&pool, metered).await, "opencode"));
    // Смена метки учётной записи тоже не возвращает резерв разговору без подписки.
    let mut tx = pool.begin().await.unwrap();
    crunch::release_relabelled_in_tx(
        &mut tx,
        env.owner,
        env.claude,
        "opencode",
        "opencode",
        "owner",
        "b-opencode",
        now,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(
        !has_weekly(&holds(&pool, exempt).await, "opencode"),
        "the relabel does not put the reserve back on the exempt conversation"
    );
}

/// Удержание пары под чужой меткой: так его записал отчёт до смены учётной записи.
async fn place_go_hold(env: &Env, id: Uuid, account: &str, now: DateTime<Utc>) {
    let wake_at = now + TimeDelta::hours(1);
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(id)
        .bind(sqlx::types::Json(vec![HoldReason::QuotaExhausted {
            provider: "opencode".into(),
            account: account.into(),
            window: "five_hour".into(),
            wake_at,
            unmetered: false,
        }]))
        .execute(&env.pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload)
         values($1,'wake',$2,$3,$4,$5)",
    )
    .bind(Uuid::now_v7())
    .bind(env.owner)
    .bind(id)
    .bind(wake_at)
    .bind(sqlx::types::Json(json!({
        "provider": "opencode",
        "account": account,
        "window": "five_hour",
        "hold_key": "quota:opencode:five_hour",
        "resets_at": wake_at,
    })))
    .execute(&env.pool)
    .await
    .unwrap();
    sqlx::query("update conversations set resume_pending=true where id=$1")
        .bind(id)
        .execute(&env.pool)
        .await
        .unwrap();
}

async fn live_execution(pool: &PgPool, id: Uuid) -> Uuid {
    sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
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
        subscription_reading_from_an_exempt_session_still_counts,
        reconcile_does_not_wait_for_a_claimed_wake,
        accepted_switch_releases_holds_and_pauses_for_good,
        stored_hold_and_wake_on_an_exempt_conversation_do_not_block,
        reconciliation_releases_a_hold_of_an_earlier_account,
        confirmed_model_hidden_by_the_catalog_filter_stays_exempt,
        revalidation_drops_the_pending_model_before_the_exemption_decision,
        limit_fact_with_a_pending_switch_away_from_the_subscription,
        limit_fact_with_a_pending_switch_to_the_subscription,
        rejected_switch_keeps_the_confirmed_model_rule,
        weekly_rule_and_relabel_leave_an_exempt_conversation_alone,
    );
}
