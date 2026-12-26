//! Подписка Kimi: машина предлагает её, пока в каталоге Pi есть модели `kimi-coding/*`.
//! Показания принимаются от такой машины, а отчёт, будильник, история и опрос берут
//! подписки из реестра.

use std::sync::Arc;

use axum::http::Method;
use canterlot_hub::{
    config::{HubTimers, LimitsConfig, SessionToolsConfig},
    limits::{self, DataConfidence, Observation, ObservationSource, Window},
    machine_info,
    session_tools::{self, Caller, ToolContext, routing, settle::SettleConfig},
    testkit,
};
use canterlot_proto::worker::v1::{
    ControlUp, HarnessInfo, LimitObservation, LimitWindow, LimitsReport, MachineReport, ModelInfo,
    control_down, control_up,
};
use chrono::{TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::{cases::run_cases, task3 as ingest_support, task7 as support};

const KIMI: &str = "kimi-coding/k3";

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
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

/// Отчёт машины: Claude и Pi с названными моделями под своей учётной записью.
async fn report_catalog(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    pi_models: &[&str],
) {
    machine_info::apply_report(
        pool,
        owner,
        machine,
        &catalog_report(account, pi_models),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
}

fn catalog_report(account: &str, pi_models: &[&str]) -> MachineReport {
    MachineReport {
        harnesses: vec![
            harness("claude_code", "claude", "", &["opus"]),
            harness("pi", "pi", account, pi_models),
        ],
        ..Default::default()
    }
}

async fn second_machine(pool: &PgPool, owner: Uuid) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'second')")
        .bind(id)
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn offered(pool: &PgPool, owner: Uuid) -> Vec<(String, String)> {
    limits::offered_accounts(&mut pool.acquire().await.unwrap(), owner)
        .await
        .unwrap()
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(p, a)| ((*p).to_owned(), (*a).to_owned()))
        .collect()
}

async fn observe(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    window: Window,
    used: u16,
) {
    let when = Utc::now() - TimeDelta::minutes(1);
    let mut tx = pool.begin().await.unwrap();
    limits::record_observation_in_tx(
        &mut tx,
        owner,
        &Observation {
            provider: "kimi".into(),
            account: account.into(),
            window,
            used_permille: used,
            resets_at: Some(when + TimeDelta::hours(3)),
            observed_at: when,
            source: ObservationSource::Poll,
            data_confidence: DataConfidence::Exact,
            machine_id: machine,
            execution_id: None,
        },
        Utc::now(),
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn shown_kimi(pool: &PgPool, owner: Uuid) -> Vec<String> {
    limits::shown(&mut pool.acquire().await.unwrap(), owner)
        .await
        .unwrap()
        .into_iter()
        .filter(|row| row.provider == "kimi")
        .map(|row| row.account)
        .collect()
}

async fn kimi_events(pool: &PgPool, owner: Uuid) -> i64 {
    sqlx::query_scalar(
        "select count(*) from events where kind='limits_changed' and payload->>'provider'='kimi'
           and position($1::text in scope)>0",
    )
    .bind(owner)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn offering_follows_the_catalog_models(pool: PgPool) {
    let seed = testkit::seed(&pool).await;
    let other = second_machine(&pool, seed.owner_id).await;
    report_catalog(&pool, seed.owner_id, seed.machine_id, "a-pi", &[KIMI]).await;
    report_catalog(&pool, seed.owner_id, other, "b-pi", &[KIMI, "mock/gemma"]).await;
    let both = pairs(&[
        ("claude", "owner"),
        ("kimi", "a-pi"),
        ("kimi", "b-pi"),
        ("pi", "a-pi"),
        ("pi", "b-pi"),
    ]);
    assert_eq!(offered(&pool, seed.owner_id).await, both);

    observe(
        &pool,
        seed.owner_id,
        seed.machine_id,
        "a-pi",
        Window::FiveHour,
        100,
    )
    .await;
    observe(&pool, seed.owner_id, other, "b-pi", Window::Monthly, 200).await;
    assert_eq!(shown_kimi(&pool, seed.owner_id).await, ["a-pi", "b-pi"]);

    report_catalog(
        &pool,
        seed.owner_id,
        seed.machine_id,
        "a-pi",
        &["mock/gemma"],
    )
    .await;
    assert_eq!(
        offered(&pool, seed.owner_id).await,
        pairs(&[
            ("claude", "owner"),
            ("kimi", "b-pi"),
            ("pi", "a-pi"),
            ("pi", "b-pi"),
        ])
    );
    assert_eq!(shown_kimi(&pool, seed.owner_id).await, ["b-pi"]);

    let before = kimi_events(&pool, seed.owner_id).await;
    report_catalog(&pool, seed.owner_id, seed.machine_id, "a-pi", &[KIMI]).await;
    assert_eq!(offered(&pool, seed.owner_id).await, both);
    assert_eq!(shown_kimi(&pool, seed.owner_id).await, ["a-pi", "b-pi"]);
    assert_eq!(
        kimi_events(&pool, seed.owner_id).await,
        before + 1,
        "the returned offering gets its stored window as an event"
    );
}

fn context(pool: &PgPool) -> ToolContext {
    ToolContext {
        memory: Default::default(),
        pool: pool.clone(),
        config: Arc::new(SessionToolsConfig::default()),
        limits: Default::default(),
        settle: SettleConfig {
            idle_quiet: std::time::Duration::from_secs(5),
            idle_background_max: std::time::Duration::from_secs(15 * 60),
            nudge_enabled: true,
        },
        alarms_enabled: true,
        nudge_enabled: true,
        routing_enabled: true,
        routing_stale: std::time::Duration::from_secs(1800),
        routing_queue_horizon: std::time::Duration::from_secs(6 * 3600),
        spawn_queue: Default::default(),
        guards: Default::default(),
        dispatcher: None,
        cloud: None,
        registry: canterlot_hub::session::Registry::new(Default::default()),
        shutdown: tokio_util::sync::CancellationToken::new(),
    }
}

fn caller(seed: &testkit::Seed) -> Caller {
    Caller {
        owner_id: seed.owner_id,
        conversation_id: seed.conversation_id,
        execution_id: Uuid::now_v7(),
        machine_id: seed.machine_id,
        call_id: Uuid::now_v7(),
    }
}

async fn report_routing_and_alarm_use_the_machine_account(pool: PgPool) {
    let seed = testkit::seed(&pool).await;
    report_catalog(&pool, seed.owner_id, seed.machine_id, "c-pi", &[KIMI]).await;
    observe(
        &pool,
        seed.owner_id,
        seed.machine_id,
        "c-pi",
        Window::Monthly,
        970,
    )
    .await;

    let report = session_tools::call(&context(&pool), &caller(&seed), "limits.report", json!({}))
        .await
        .unwrap();
    let text = report["text"].as_str().unwrap();
    assert!(
        text.starts_with("Kimi API budget: monthly window 97% used"),
        "{text}"
    );

    let quota = routing::load_quota_read(
        &mut pool.acquire().await.unwrap(),
        seed.owner_id,
        Utc::now(),
    )
    .await
    .unwrap();
    let kimi =
        quota.pair_view(&canterlot_hub::quota_identity::QuotaPair::new("kimi", "c-pi").unwrap());
    assert_eq!(kimi.account.as_deref(), Some("c-pi"));
    assert_eq!(kimi.monthly.as_ref().unwrap().used_percent, 97.0);

    let arm = |provider: &str, window: &str, key: &str| {
        let when = json!({"kind": "limit_reset", "provider": provider, "window": window,
            "below_percent": 5});
        let pool = pool.clone();
        let caller = caller(&seed);
        let key = key.to_owned();
        async move {
            session_tools::call(
                &context(&pool),
                &caller,
                "alarms.set",
                json!({"when": when, "key": key}),
            )
            .await
        }
    };
    arm("kimi", "five_hour", "k").await.unwrap();
    let account: String = sqlx::query_scalar(
        "select condition->>'account' from alarms where condition->>'provider'='kimi'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(account, "c-pi");
    // Окна, которого у подписки нет, и подписки вне реестра будильник не ждёт.
    for (provider, window) in [("kimi", "weekly"), ("pi", "weekly"), ("nobody", "weekly")] {
        assert!(
            arm(provider, window, "bad").await.is_err(),
            "{provider} {window}"
        );
    }
}

/// Показание из отчёта машины: хранится и публикуется, только если машина предлагает Kimi.
async fn a_report_is_accepted_only_from_a_machine_that_offers_kimi(pool: PgPool) {
    let hub = testkit::spawn_test_hub(pool.clone(), HubTimers::default()).await;
    let owner = hub.installation.owner_id;
    for (account, model, expected) in [("d-pi", KIMI, 1_i64), ("e-pi", "mock/gemma", 0)] {
        let seed = ingest_support::installed_wire_seed(&pool, &hub).await;
        let machine = seed.machine_id;
        let events_before = kimi_events(&pool, owner).await;
        let mut client = ingest_support::connect_with(
            &hub,
            &seed,
            Uuid::now_v7(),
            &["pilot_v1"],
            Utc::now().timestamp_millis() as u64,
        )
        .await;
        client
            .confirm_catalog(catalog_report(account, &[model]))
            .await;
        let observation = |provider: &str, window: LimitWindow, account: &str| LimitObservation {
            provider: provider.into(),
            window: window as i32,
            used_permille: 250,
            resets_at_ms: (Utc::now() + TimeDelta::hours(2)).timestamp_millis() as u64,
            observed_machine_ms: Utc::now().timestamp_millis() as u64,
            account: account.into(),
            ..Default::default()
        };
        client
            .tx
            .send(ControlUp {
                msg: Some(control_up::Msg::LimitsReport(LimitsReport {
                    observations: vec![
                        observation("kimi", LimitWindow::FiveHour, account),
                        // Недельного окна у Kimi нет: такое показание не хранится.
                        observation("kimi", LimitWindow::Weekly, account),
                        observation("claude", LimitWindow::Weekly, "owner"),
                    ],
                    ..Default::default()
                })),
            })
            .await
            .unwrap();
        // Показание Claude того же отчёта — сигнал, что отчёт разобран.
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                let seen: i64 = sqlx::query_scalar(
                    "select count(*) from limit_snapshots where provider='claude' and machine_id=$1",
                )
                .bind(machine)
                .fetch_one(&pool)
                .await
                .unwrap();
                if seen > 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let stored: Vec<String> = sqlx::query_scalar(
            "select window_kind from limit_snapshots where provider='kimi' and machine_id=$1",
        )
        .bind(machine)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(stored.len() as i64, expected, "{model}: {stored:?}");
        assert_eq!(
            kimi_events(&pool, owner).await - events_before,
            expected,
            "{model}"
        );
    }
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
}

#[tokio::test]
async fn kimi_cases() {
    let pool = canterlot_hub::testkit::db().await;
    run_cases!(
        pool.clone();
        offering_follows_the_catalog_models,
        report_routing_and_alarm_use_the_machine_account,
        a_report_is_accepted_only_from_a_machine_that_offers_kimi,
    );
}

#[tokio::test]
async fn history_and_refresh_take_subscriptions_from_the_registry() {
    let pool = canterlot_hub::testkit::db().await;
    let f = support::Fixture::new(pool.clone()).await;
    report_catalog(&pool, f.seed.owner_id, f.seed.machine_id, "a-pi", &[KIMI]).await;
    sqlx::query("update machines set availability='available' where id=$1")
        .bind(f.seed.machine_id)
        .execute(&pool)
        .await
        .unwrap();
    let mut session =
        testkit::fake_session(&f.state.registry, f.seed.machine_id, &["pilot_v1"], true);

    let get = |query: &'static str| f.client.send(Method::GET, query, None, None);
    let response = get("/api/v1/limits/history?provider=kimi").await;
    assert_eq!(response.status.as_u16(), 200);
    // История недельная: у подписки без недели кривой нет.
    assert_eq!(response.json::<Value>()["series"], json!([]));
    let providers: Vec<Value> = get("/api/v1/limits/history").await.json::<Value>()["series"]
        .as_array()
        .unwrap()
        .iter()
        .map(|series| series["provider"].clone())
        .collect();
    assert_eq!(providers, ["claude", "pi"]);
    assert_eq!(
        get("/api/v1/limits/history?provider=nobody")
            .await
            .status
            .as_u16(),
        400
    );

    let response = f
        .client
        .send(Method::POST, "/api/v1/limits/refresh", None, None)
        .await;
    assert_eq!(response.status.as_u16(), 202);
    assert_eq!(
        response.json::<Value>()["requested"],
        json!(["claude", "kimi"])
    );
    let mut polled = Vec::new();
    while let Ok(message) = session.commands.try_recv() {
        if let Some(control_down::Msg::PollLimits(poll)) = message.msg {
            polled.push((poll.provider, poll.account));
        }
    }
    assert_eq!(polled, pairs(&[("claude", "owner"), ("kimi", "a-pi")]));
}

#[sqlx::test(migrations = false)]
async fn kimi_receipts_upgrade_preserves_limits_and_rejects_downgrade(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use canterlot_hub::db::{MIGRATOR, SchemaNewer, schema_newer_than};
    use chrono::DateTime;
    use sqlx::migrate::{MigrateError, Migrator};

    const KIMI_RECEIPTS: i64 = 232;
    let through = |version| Migrator {
        migrations: MIGRATOR
            .iter()
            .filter(|migration| migration.version <= version)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..Migrator::DEFAULT
    };
    let previous = MIGRATOR
        .iter()
        .filter(|migration| migration.version < KIMI_RECEIPTS)
        .map(|migration| migration.version)
        .max()
        .expect("predecessor of Kimi receipt migration");
    let old = through(previous);
    old.run(&pool).await?;

    let seed = testkit::seed(&pool).await;
    let at = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let reset = at + TimeDelta::days(1);
    sqlx::query(
        "insert into provider_limits
           (provider,account,five_hour_used_permille,five_hour_resets_at,five_hour_observed_at,
            monthly_used_permille,monthly_resets_at,monthly_observed_at,data_confidence,updated_at)
         values ('kimi','owner',300,$1,$2,750,$1,$2,'exact',$2),
                ('claude','owner',100,$1,$2,null,null,null,'exact',$2)",
    )
    .bind(reset)
    .bind(at)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into limit_snapshots
           (provider,account,window_kind,used_permille,resets_at,observed_at,received_at,source,machine_id)
         values ('kimi','owner','five_hour',300,$1,$2,$2,'poll',$3),
                ('kimi','owner','monthly',750,$1,$2,$2,'poll',$3)",
    )
    .bind(reset)
    .bind(at)
    .bind(seed.machine_id)
    .execute(&pool)
    .await?;
    let before: Vec<Value> =
        sqlx::query_scalar("select to_jsonb(p) from provider_limits p order by provider,account")
            .fetch_all(&pool)
            .await?;
    let history_sql = "select to_jsonb(s) from limit_snapshots s order by id";
    let history: Vec<Value> = sqlx::query_scalar(history_sql).fetch_all(&pool).await?;

    through(KIMI_RECEIPTS).run(&pool).await?;
    let after: Vec<Value> = sqlx::query_scalar(
        "select to_jsonb(p) - 'kimi_five_hour_exact_poll_written_at'
                            - 'kimi_monthly_exact_poll_written_at'
                            - 'kimi_exhaustion_selection_changed_at'
           from provider_limits p order by provider,account",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(before, after);
    assert_eq!(
        sqlx::query_scalar::<_, Value>(history_sql)
            .fetch_all(&pool)
            .await?,
        history
    );
    let read_proofs = async |provider: &'static str| {
        sqlx::query_as::<_, (Option<DateTime<Utc>>, Option<DateTime<Utc>>)>(
            "select kimi_five_hour_exact_poll_written_at,kimi_monthly_exact_poll_written_at
               from provider_limits where provider=$1 and account='owner'",
        )
        .bind(provider)
        .fetch_one(&pool)
        .await
    };
    assert_eq!(read_proofs("kimi").await?, (None, None));
    assert_eq!(read_proofs("claude").await?, (None, None));
    let selection_count: i64 = sqlx::query_scalar(
        "select count(*) from provider_limits where kimi_exhaustion_selection_changed_at is not null",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(selection_count, 0);
    assert_eq!(
        schema_newer_than(&pool, &old).await?,
        Some(SchemaNewer {
            from: KIMI_RECEIPTS,
            to: previous
        })
    );
    assert!(matches!(
        old.run(&pool).await,
        Err(MigrateError::VersionMissing(KIMI_RECEIPTS))
    ));

    let publish =
        async |provider: &'static str, window, source, confidence, used_permille, offset| {
            let mut tx = pool.begin().await?;
            let observed_at = at + TimeDelta::seconds(offset);
            limits::record_observation_in_tx(
                &mut tx,
                seed.owner_id,
                &Observation {
                    provider: provider.into(),
                    account: "owner".into(),
                    window,
                    used_permille,
                    resets_at: Some(reset),
                    observed_at,
                    source,
                    data_confidence: confidence,
                    machine_id: seed.machine_id,
                    execution_id: None,
                },
                observed_at,
                &LimitsConfig::default(),
                Uuid::now_v7(),
            )
            .await?;
            tx.commit().await
        };
    let exact = DataConfidence::Exact;
    let estimated = DataConfidence::Estimated;
    let poll = ObservationSource::Poll;
    let session = ObservationSource::Session;
    publish("kimi", Window::FiveHour, poll, exact, 410, 10).await?;
    let five_hour = read_proofs("kimi")
        .await?
        .0
        .expect("exact five-hour receipt");
    assert_eq!(read_proofs("kimi").await?, (Some(five_hour), None));
    publish("kimi", Window::Monthly, poll, estimated, 410, 20).await?;
    assert_eq!(read_proofs("kimi").await?, (Some(five_hour), None));
    publish("kimi", Window::Monthly, poll, exact, 410, 30).await?;
    let monthly = read_proofs("kimi").await?.1.expect("exact monthly receipt");
    assert!(five_hour < monthly);
    assert_eq!(read_proofs("kimi").await?, (Some(five_hour), Some(monthly)));
    publish("kimi", Window::FiveHour, session, exact, 410, 40).await?;
    assert_eq!(read_proofs("kimi").await?, (None, Some(monthly)));
    publish("kimi", Window::FiveHour, poll, exact, 1000, 50).await?;

    let selection_changed = async || {
        sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
            "select kimi_exhaustion_selection_changed_at from provider_limits
               where provider='kimi' and account='owner'",
        )
        .fetch_one(&pool)
        .await
    };
    let before_absence = selection_changed()
        .await?
        .expect("exhausted five-hour window");
    let mut tx = pool.begin().await?;
    assert!(
        limits::record_absence_in_tx(
            &mut tx,
            seed.owner_id,
            "kimi",
            "owner",
            Window::FiveHour,
            at + TimeDelta::seconds(60),
            Uuid::now_v7(),
        )
        .await?
    );
    tx.commit().await?;
    assert_eq!(read_proofs("kimi").await?, (None, Some(monthly)));
    assert!(
        selection_changed()
            .await?
            .is_some_and(|at| at > before_absence)
    );

    publish("claude", Window::FiveHour, poll, exact, 410, 10).await?;
    assert_eq!(read_proofs("claude").await?, (None, None));
    let claude: (i32, DateTime<Utc>, DateTime<Utc>, String) = sqlx::query_as(
        "select five_hour_used_permille,five_hour_resets_at,five_hour_observed_at,data_confidence
           from provider_limits where provider='claude' and account='owner'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        claude,
        (410, reset, at + TimeDelta::seconds(10), "exact".into())
    );
    Ok(())
}
