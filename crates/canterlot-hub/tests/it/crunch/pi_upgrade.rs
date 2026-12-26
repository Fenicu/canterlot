//! Состояния Pi из схемы 0213 проходят через мигратор, прежде чем хаб продолжит работу.

use super::*;
use axum::http::Method;
use canterlot_hub::{
    db::MIGRATOR,
    http::{self, AppState},
    testkit::TestClient,
};
use chrono::SecondsFormat;

#[derive(Clone, Copy)]
enum LegacyStop {
    Fallback,
    UntaggedPause,
    Confirmed,
}

#[derive(Clone, Copy)]
enum Evidence {
    Original,
    PrunedFallback,
    MissingExecution,
    LaterReading,
    OtherMachine,
    OtherChannel,
    ChangedBinding,
    OverwrittenProjection,
    PauseControls,
}

struct Upgrade {
    pool: PgPool,
    owner: Uuid,
    machine: Uuid,
    chat: Uuid,
    reserve_chat: Uuid,
    now: DateTime<Utc>,
    wake_at: DateTime<Utc>,
    reserve_reset: DateTime<Utc>,
    scheduler: Scheduler,
    client: TestClient,
    _dir: tempfile::TempDir,
}

async fn insert_chat(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    harness: &str,
    model: &str,
) -> Uuid {
    let chat = Uuid::now_v7();
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,model,effort,workdir)
         values($1,$2,$3,$4,$5,'high','/tmp/synthetic')",
    )
    .bind(chat)
    .bind(owner)
    .bind(machine)
    .bind(harness)
    .bind(model)
    .execute(pool)
    .await
    .unwrap();
    chat
}

async fn upgrade(pool: PgPool, stop: LegacyStop) -> Upgrade {
    upgrade_with_evidence(pool, stop, Evidence::Original, 213).await
}

async fn upgrade_with_evidence(
    pool: PgPool,
    stop: LegacyStop,
    evidence: Evidence,
    prior: i64,
) -> Upgrade {
    MIGRATOR.run_to(213, &pool).await.unwrap();
    let owner = Uuid::now_v7();
    let machine = Uuid::now_v7();
    let execution = Uuid::now_v7();
    let now = start();
    let wake_at = now + secs(1800);
    let reserve_reset = now + TimeDelta::days(3);
    sqlx::query("insert into owners(id) values($1)")
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into installation(installation_id,restore_generation,owner_id) values($1,$2,$3)",
    )
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .bind(owner)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic')")
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account,models)
         values($1,'pi','pi','Pi','owner',$2),($1,'synthetic-codex','codex','Codex','owner',$3)",
    )
    .bind(machine)
    .bind(json!([{"id":"kimi-coding/k3","title":"Kimi"}]))
    .bind(json!([{"id":"synthetic-small","title":"Synthetic"}]))
    .execute(&pool)
    .await
    .unwrap();
    let chat = insert_chat(&pool, owner, machine, "pi", "kimi-coding/k3").await;
    let reserve_chat =
        insert_chat(&pool, owner, machine, "synthetic-codex", "synthetic-small").await;
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
    )
    .bind(execution)
    .bind(chat)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_reserve_active,weekly_reserve_resets_at,
                                     weekly_resets_at,weekly_used_permille,weekly_observed_at)
         values('codex','owner',true,$1,$1,980,$2)",
    )
    .bind(reserve_reset).bind(now).execute(&pool).await.unwrap();
    sqlx::query("insert into queue_state(conversation_id,hold_reasons) values($1,$2)")
        .bind(reserve_chat)
        .bind(json!([weekly_hold("codex", Some(reserve_reset))]))
        .execute(&pool)
        .await
        .unwrap();

    let confirmed = matches!(stop, LegacyStop::Confirmed);
    let resets_at = confirmed.then_some(wake_at.to_rfc3339_opts(SecondsFormat::Millis, true));
    let provider = match stop {
        LegacyStop::UntaggedPause => {
            // Отказ назначенного хода в 1.79 сохранял пару Kimi в паузе и эпизоде.
            sqlx::query(
                "insert into quota_episodes(id,owner_id,subscription,account,kind,window_kind,
                                            opened_at,last_refusal_at)
                 values($1,$2,'kimi','owner','quota','five_hour',$3,$3)",
            )
            .bind(Uuid::now_v7())
            .bind(owner)
            .bind(now)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("insert into queue_state(conversation_id,pause_reasons) values($1,$2)")
                .bind(chat)
                .bind(json!([{"reason":"limit_reached","provider":"kimi","window":"five_hour"}]))
                .execute(&pool)
                .await
                .unwrap();
            "kimi"
        }
        LegacyStop::Fallback | LegacyStop::Confirmed => {
            // Старый путь без назначения сохранял имя провайдера факта, но использовал
            // показание Kimi, если оно уже было. Эпоха фиксирует причину, а не срок.
            sqlx::query("insert into provider_limits(provider,account) values('pi','owner')")
                .execute(&pool)
                .await
                .unwrap();
            if confirmed {
                let observed = now - secs(60);
                sqlx::query(
                    "insert into provider_limits(provider,account,five_hour_used_permille,
                                                 five_hour_resets_at,five_hour_observed_at)
                     values('kimi','owner',1000,$1,$2)",
                )
                .bind(wake_at)
                .bind(observed)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query(
                    "insert into limit_snapshots(provider,account,window_kind,used_permille,
                                                 resets_at,observed_at,received_at,source,machine_id)
                     values('kimi','owner','five_hour',1000,$1,$2,$2,'poll',$3)",
                )
                .bind(wake_at).bind(observed).bind(machine).execute(&pool).await.unwrap();
            }
            sqlx::query(
                "update conversations set crunch_enabled=true,resume_pending=true,
                                          resume_pending_until=$2 where id=$1",
            )
            .bind(chat)
            .bind(now + TimeDelta::days(14))
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("insert into queue_state(conversation_id,hold_reasons) values($1,$2)")
                .bind(chat)
                .bind(json!([quota_hold("pi", "five_hour", wake_at)]))
                .execute(&pool)
                .await
                .unwrap();
            let job = Uuid::now_v7();
            sqlx::query(
                "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload)
                 values($1,'wake',$2,$3,$4,$5)",
            )
            .bind(job)
            .bind(owner)
            .bind(chat)
            .bind(wake_at + secs(20))
            .bind(
                json!({"provider":"pi","window":"five_hour","hold_key":"quota:pi:five_hour",
                         "resets_at":resets_at}),
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "insert into quota_hold_epochs(owner_id,conversation_id,reason_key,generation,updated_at)
                 values($1,$2,'quota:pi:five_hour',1,$3)",
            )
            .bind(owner).bind(chat).bind(now).execute(&pool).await.unwrap();
            sqlx::query(
                "insert into quota_wake_epochs(job_id,owner_id,conversation_id,reason_key,
                                               hold_generation,created_at)
                 values($1,$2,$3,'quota:pi:five_hour',1,$4)",
            )
            .bind(job)
            .bind(owner)
            .bind(chat)
            .bind(now)
            .execute(&pool)
            .await
            .unwrap();
            "pi"
        }
    };
    sqlx::query("insert into scope_counters(scope,last_seq) values($1,1)")
        .bind(format!("conversation:{chat}"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into events(scope,scope_seq,id,kind,conversation_id,execution_id,payload,
                            correlation_id,committed_at)
         values($1,1,$2,'limit_reached',$3,$4,$5,$6,$7)",
    )
    .bind(format!("conversation:{chat}"))
    .bind(Uuid::now_v7())
    .bind(chat)
    .bind(execution)
    .bind(json!({"provider":provider,"window":"five_hour","resets_at":resets_at}))
    .bind(Uuid::now_v7())
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();

    let old = (queue(&pool, chat).await, jobs(&pool, "wake").await);
    eprintln!("0213 queue and wakes: {old:?}");
    assert_eq!(old.0.2, RunSlot::Free);
    assert_eq!(old.1.len(), usize::from(provider == "pi"));
    if let Some(job) = old.1.first() {
        assert_eq!(job.state, "pending");
        assert_eq!(job.payload["resets_at"], json!(resets_at));
        assert_eq!(old.0.1, [quota_hold("pi", "five_hour", wake_at)]);
        assert!(resume_pending(&pool, chat).await);
    } else {
        assert!(matches!(
            old.0.0.as_slice(),
            [PauseReason::LimitReached {
                resets_at: None,
                ..
            }]
        ));
    }
    match evidence {
        Evidence::Original => {}
        Evidence::PrunedFallback => {
            sqlx::query("delete from events where conversation_id=$1")
                .bind(chat)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                r#"update queue_state set hold_reasons=hold_reasons || $2,
                                         pause_reasons='[{"reason":"user_stop"}]'
                   where conversation_id=$1"#,
            )
            .bind(chat)
            .bind(json!([weekly_hold("codex", Some(reserve_reset))]))
            .execute(&pool)
            .await
            .unwrap();
        }
        Evidence::MissingExecution => {
            // В 0213 у события нет внешнего ключа на исполнение.
            sqlx::query("delete from executions where id=$1")
                .bind(execution)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("update machines set capabilities=array['pilot_v1'] where id=$1")
                .bind(machine)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "update machine_harnesses set models=$2 where machine_id=$1 and harness='pi'",
            )
            .bind(machine)
            .bind(json!([
                {"id":"kimi-coding/k3","title":"Synthetic Kimi","efforts":["high"]},
                {"id":"opencode-go/synthetic","title":"Synthetic Go","efforts":["high"]}
            ]))
            .execute(&pool)
            .await
            .unwrap();
        }
        Evidence::LaterReading => {
            // Даже часы воркера до отказа не доказывают, что показание уже пришло.
            sqlx::query("update limit_snapshots set received_at=$1")
                .bind(now + secs(30))
                .execute(&pool)
                .await
                .unwrap();
        }
        Evidence::OtherMachine => {
            let other = Uuid::now_v7();
            sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic-other')")
                .bind(other)
                .bind(owner)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("update limit_snapshots set machine_id=$1")
                .bind(other)
                .execute(&pool)
                .await
                .unwrap();
        }
        Evidence::OtherChannel => {
            sqlx::query("update limit_snapshots set source='session', execution_id=$1")
                .bind(execution)
                .execute(&pool)
                .await
                .unwrap();
        }
        Evidence::ChangedBinding => {
            sqlx::query(
                "insert into quota_binding_generations
                    (owner_id,machine_id,harness,group_kind,provider_group,generation,updated_at)
                 values($1,$2,'pi','prefix','kimi-coding',1,$3)",
            )
            .bind(owner)
            .bind(machine)
            .bind(now + secs(10))
            .execute(&pool)
            .await
            .unwrap();
        }
        Evidence::OverwrittenProjection => {
            sqlx::query(
                "update provider_limits
                    set five_hour_used_permille=120, five_hour_observed_at=$1,
                        five_hour_resets_at=$2 where provider='kimi' and account='owner'",
            )
            .bind(now + secs(30))
            .bind(wake_at + TimeDelta::hours(5))
            .execute(&pool)
            .await
            .unwrap();
        }
        Evidence::PauseControls => {
            sqlx::query("delete from events where conversation_id=$1")
                .bind(chat)
                .execute(&pool)
                .await
                .unwrap();
            for harness in ["pi", "synthetic-codex"] {
                let unrelated =
                    insert_chat(&pool, owner, machine, harness, "synthetic-small").await;
                sqlx::query("insert into queue_state(conversation_id,pause_reasons) values($1,$2)")
                    .bind(unrelated)
                    .bind(json!([
                        {"reason":"process_exited"},
                        {"reason":"limit_reached","provider":"pi","window":"weekly","unmetered":true},
                        {"reason":"limit_reached","provider":"pi","window":"weekly","model":"synthetic/free"},
                        {"reason":"limit_reached","provider":"opencode","account":"synthetic-pair","window":"weekly"}
                    ]))
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        }
    }
    if prior != 213 {
        MIGRATOR.run_to(prior, &pool).await.unwrap();
        assert_eq!(
            canterlot_hub::db::applied_versions(&pool)
                .await
                .unwrap()
                .last(),
            Some(&prior)
        );
    }
    if matches!(evidence, Evidence::PrunedFallback)
        && let Some(migration) = MIGRATOR.iter().find(|m| m.version == 230)
    {
        let before = queue(&pool, chat).await;
        let mut tx = pool.begin().await.unwrap();
        sqlx::raw_sql(migration.sql.clone())
            .execute(&mut *tx)
            .await
            .unwrap();
        let marker: bool = sqlx::query_scalar(
            "select exists(select 1 from go_pi_manual_pauses where conversation_id=$1)",
        )
        .bind(chat)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert!(marker);
        tx.rollback().await.unwrap();
        assert_eq!(queue(&pool, chat).await, before);
        assert!(resume_pending(&pool, chat).await);
        assert_eq!(jobs(&pool, "wake").await[0].state, "pending");
        MIGRATOR.run_to(230, &pool).await.unwrap();
    } else {
        MIGRATOR.run(&pool).await.unwrap();
    }

    let (deps, dir) = testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    assert_eq!(deps.installation.owner_id, owner);
    let scheduler = Scheduler::new(pool.clone(), Dispatcher::channel().0, Default::default())
        .with_limits(deps.registry.clone(), patient_config());
    let client = TestClient::in_process(http::router(AppState::new(deps))).as_owner();
    let fixture = Upgrade {
        pool,
        owner,
        machine,
        chat,
        reserve_chat,
        now,
        wake_at,
        reserve_reset,
        scheduler,
        client,
        _dir: dir,
    };
    fixture.state("after migration").await;
    fixture
}

impl Upgrade {
    async fn poll(&self, at: DateTime<Utc>) {
        let mut tx = self.pool.begin().await.unwrap();
        limits::record_observation_in_tx(
            &mut tx,
            self.owner,
            &Observation {
                provider: "kimi".into(),
                account: "owner".into(),
                window: Window::FiveHour,
                used_permille: 120,
                resets_at: Some(at + TimeDelta::hours(5)),
                observed_at: at,
                source: ObservationSource::Poll,
                data_confidence: DataConfidence::Exact,
                machine_id: self.machine,
                execution_id: None,
            },
            at,
            &patient_config(),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    async fn post(&self, suffix: &str, key: &str) -> testkit::TestResponse {
        self.client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{}{suffix}", self.chat),
                Some(key),
                None,
            )
            .await
    }

    async fn state(&self, phase: &str) -> (Vec<PauseReason>, Vec<HoldReason>, Vec<Job>, i64) {
        let (pause, hold, _) = queue(&self.pool, self.chat).await;
        let wakes = jobs(&self.pool, "wake").await;
        let count = inputs(&self.pool, self.chat).await;
        let pending = resume_pending(&self.pool, self.chat).await;
        eprintln!(
            "{phase}: pause={pause:?} hold={hold:?} pending={pending} wakes={wakes:?} inputs={count}"
        );
        assert_eq!(
            holds(&self.pool, self.reserve_chat).await,
            [weekly_hold("codex", Some(self.reserve_reset))],
            "{phase}: independent weekly reserve"
        );
        assert_eq!(inputs(&self.pool, self.reserve_chat).await, 0);
        (pause, hold, wakes, count)
    }

    async fn continue_queue(&self) {
        let response = self.post("/queue/continue", "deliberate-continue").await;
        assert_eq!(response.status, 200);
    }
}

#[sqlx::test(migrations = false)]
async fn fallback_wake_requires_continue_after_upgrade(pool: PgPool) {
    let f = upgrade(pool, LegacyStop::Fallback).await;
    let due = f.wake_at + secs(60);
    f.poll(due).await;
    f.state("after healthy poll").await;
    f.scheduler.tick(due).await.unwrap();
    let (pause, _, _, before_continue) = f.state("after due wake").await;
    f.continue_queue().await;
    let (remaining, holds, _, after_continue) = f.state("after Continue").await;
    assert_eq!(
        before_continue, 0,
        "legacy fallback queued an automatic input before Continue"
    );
    assert!(matches!(
        pause.as_slice(),
        [PauseReason::LimitReached { .. }]
    ));
    assert!(remaining.is_empty() && !has_quota(&holds));
    assert_eq!(after_continue, 0);
}

#[sqlx::test(migrations = false)]
async fn untagged_pause_rejects_one_shot_after_upgrade(pool: PgPool) {
    let f = upgrade(pool, LegacyStop::UntaggedPause).await;
    f.poll(f.now + secs(30)).await;
    f.state("after healthy poll").await;
    let response = f.post("/auto-resume", "attempt-auto-resume").await;
    eprintln!(
        "POST /auto-resume: {} {:?}",
        response.status,
        response.json::<Value>()
    );
    let (_, _, armed, _) = f.state("after auto-resume attempt").await;
    let due = armed
        .iter()
        .map(|job| job.run_at)
        .max()
        .unwrap_or(f.wake_at)
        + secs(60);
    f.poll(due).await;
    f.scheduler.tick(due).await.unwrap();
    let (pause, _, _, before_continue) = f.state("after due wake").await;
    f.continue_queue().await;
    let (remaining, holds, _, after_continue) = f.state("after Continue").await;

    assert_eq!(
        response.status, 409,
        "legacy untagged Pi refusal accepted one-shot after a later poll; inputs before Continue={before_continue}"
    );
    assert!(armed.iter().all(|job| job.payload["one_shot"] != true));
    assert_eq!(before_continue, 0);
    assert!(matches!(
        pause.as_slice(),
        [PauseReason::LimitReached { .. }]
    ));
    assert!(remaining.is_empty() && !has_quota(&holds));
    assert_eq!(after_continue, 0);
}

#[sqlx::test(migrations = false)]
async fn continue_clears_upgraded_fallback_hold_without_waiting_for_wake(pool: PgPool) {
    let f = upgrade(pool, LegacyStop::Fallback).await;
    f.continue_queue().await;
    let (pause, holds, _, count) = f.state("after Continue before wake deadline").await;
    assert!(pause.is_empty());
    assert_eq!(count, 0);
    assert!(
        !has_quota(&holds),
        "Continue left the unconfirmed legacy quota hold in place"
    );
}

#[sqlx::test(migrations = false)]
async fn confirmed_kimi_wake_and_foreign_weekly_reserve_survive_upgrade(pool: PgPool) {
    let f = upgrade(pool, LegacyStop::Confirmed).await;
    let early = f.wake_at - secs(1);
    f.scheduler.tick(early).await.unwrap();
    let (_, holds, _, count) = f.state("before confirmed deadline").await;
    assert!(has_quota(&holds));
    assert_eq!(count, 0);
    let due = f.wake_at + secs(60);
    f.poll(due).await;
    f.scheduler.tick(due).await.unwrap();
    let (pause, holds, wakes, count) = f.state("after confirmed reset").await;
    assert!(pause.is_empty() && !has_quota(&holds));
    assert_eq!(count, 1);
    assert_eq!(
        wake_texts(&f.pool, f.chat).await,
        [LimitsConfig::default().default_resume_text]
    );
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].state, "fired");
}

impl Upgrade {
    async fn assert_manual_stop(&self) {
        let marker: Vec<(String, String, String)> = sqlx::query_as(
            "select account,window_kind,model from go_pi_manual_pauses where conversation_id=$1",
        )
        .bind(self.chat)
        .fetch_all(&self.pool)
        .await
        .unwrap();
        assert_eq!(
            marker,
            [("owner".into(), "five_hour".into(), String::new())],
            "legacy refusal lacks its canonical manual marker"
        );
        let (pauses, holds, wakes, count) = self.state("manual stop").await;
        assert!(pauses.contains(&PauseReason::LimitReached {
            provider: Some("pi".into()),
            account: "owner".into(),
            window: Some("five_hour".into()),
            resets_at: None,
            unmetered: false,
            model: None,
        }));
        assert!(!has_quota(&holds));
        assert!(wakes.iter().all(|job| job.state == "cancelled"));
        assert!(!resume_pending(&self.pool, self.chat).await);
        assert_eq!(count, 0);
    }
}

#[sqlx::test(migrations = false)]
async fn pruned_fallback_fences_its_wake_and_preserves_same_chat_reasons(pool: PgPool) {
    let f = upgrade_with_evidence(pool, LegacyStop::Fallback, Evidence::PrunedFallback, 225).await;
    f.assert_manual_stop().await;
    let (pause, hold, _, _) = f.state("separate queue reasons").await;
    assert!(pause.contains(&PauseReason::UserStop));
    assert_eq!(hold, [weekly_hold("codex", Some(f.reserve_reset))]);
    let fence: (i64, i64, i64) = sqlx::query_as(
        "select c.resume_intent_generation, h.generation, w.hold_generation
           from conversations c join quota_hold_epochs h on h.conversation_id=c.id
           join quota_wake_epochs w on w.conversation_id=c.id and w.reason_key=h.reason_key
          where c.id=$1 and h.reason_key='quota:pi:five_hour'",
    )
    .bind(f.chat)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(fence, (1, 2, 1));
    let before_upgrade = sqlx::migrate::Migrator {
        migrations: MIGRATOR
            .iter()
            .filter(|m| m.version <= 225)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    let downgrade = canterlot_hub::db::schema_newer_than(&f.pool, &before_upgrade)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((downgrade.from, downgrade.to), (230, 225));
}

#[sqlx::test(migrations = false)]
async fn untagged_refusal_survives_deleted_execution(pool: PgPool) {
    let f = upgrade_with_evidence(
        pool,
        LegacyStop::UntaggedPause,
        Evidence::MissingExecution,
        221,
    )
    .await;
    f.assert_manual_stop().await;
    f.poll(f.now + secs(90)).await;
    let settings = conversations::change_settings(
        &f.pool,
        f.owner,
        f.chat,
        "select-synthetic-go",
        SettingsPatch {
            model: Some("opencode-go/synthetic".into()),
            effort: None,
            permission_mode: None,
            instruction_profile: None,
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(settings.pending["model"], "opencode-go/synthetic");
    f.assert_manual_stop().await;
    assert_eq!(f.post("/auto-resume", "after-later-poll").await.status, 409);
    f.continue_queue().await;
    assert!(queue(&f.pool, f.chat).await.0.is_empty());
}

#[sqlx::test(migrations = false)]
async fn later_received_poll_cannot_prove_legacy_deadline(pool: PgPool) {
    let f = upgrade_with_evidence(pool, LegacyStop::Confirmed, Evidence::LaterReading, 213).await;
    f.assert_manual_stop().await;
}

#[sqlx::test(migrations = false)]
async fn another_machine_cannot_prove_legacy_deadline(pool: PgPool) {
    let f = upgrade_with_evidence(pool, LegacyStop::Confirmed, Evidence::OtherMachine, 213).await;
    f.assert_manual_stop().await;
}

#[sqlx::test(migrations = false)]
async fn session_reading_cannot_prove_legacy_deadline(pool: PgPool) {
    let f = upgrade_with_evidence(pool, LegacyStop::Confirmed, Evidence::OtherChannel, 213).await;
    f.assert_manual_stop().await;
}

#[sqlx::test(migrations = false)]
async fn changed_binding_cannot_prove_legacy_deadline(pool: PgPool) {
    let f = upgrade_with_evidence(pool, LegacyStop::Confirmed, Evidence::ChangedBinding, 213).await;
    f.assert_manual_stop().await;
}

#[sqlx::test(migrations = false)]
async fn overwritten_projection_preserves_proven_timer(pool: PgPool) {
    let f = upgrade_with_evidence(
        pool,
        LegacyStop::Confirmed,
        Evidence::OverwrittenProjection,
        225,
    )
    .await;
    let (pause, hold, wakes, count) = f.state("proven timer").await;
    assert!(pause.is_empty());
    assert_eq!(hold, [quota_hold("pi", "five_hour", f.wake_at)]);
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].state, "pending");
    assert_eq!(count, 0);
}

#[sqlx::test(migrations = false)]
async fn pruned_refusal_leaves_other_stop_types_untouched(pool: PgPool) {
    let f = upgrade_with_evidence(
        pool,
        LegacyStop::UntaggedPause,
        Evidence::PauseControls,
        225,
    )
    .await;
    let controls: Vec<Value> = sqlx::query_scalar(
        "select q.pause_reasons from queue_state q join conversations c on c.id=q.conversation_id
          where c.model='synthetic-small' and c.id<>$1",
    )
    .bind(f.reserve_chat)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        controls,
        vec![
            json!([
                {"reason":"process_exited"},
                {"reason":"limit_reached","provider":"pi","window":"weekly","unmetered":true},
                {"reason":"limit_reached","provider":"pi","window":"weekly","model":"synthetic/free"},
                {"reason":"limit_reached","provider":"opencode","account":"synthetic-pair","window":"weekly"}
            ]);
            2
        ]
    );
    f.assert_manual_stop().await;
}
