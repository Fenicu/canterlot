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
    Review(ReviewEvidence),
}

#[derive(Clone, Copy)]
enum ReviewEvidence {
    AssignedKimi,
    ExplicitOwnKimi,
    DelayedJournal,
    OtherAccount,
    ForeignBinding,
    StaleReading,
    ConflictingWindow,
    StaleProof,
    ReplacedWake,
    OneShot,
    CancelledOneShot,
    DisabledCrunch,
    Timeline(Timeline),
}

#[derive(Clone, Copy)]
enum Timeline {
    Corroboration,
    SharedEpisode,
    MonthlyRecovery,
    NonExhaustedMonthly,
    MonthlyRoundTrip,
    MonthlyExpiry,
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
    old_inputs: i64,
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
    let now = if matches!(evidence, Evidence::Review(ReviewEvidence::Timeline(_))) {
        start() - secs(60)
    } else {
        start()
    };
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
        "insert into executions(id,conversation_id,generation,state,created_at)
         values($1,$2,1,'running',$3)",
    )
    .bind(execution)
    .bind(chat)
    .bind(now - secs(45))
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
                                                 five_hour_resets_at,five_hour_observed_at,updated_at)
                     values('kimi','owner',1000,$1,$2,$2)",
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
        Evidence::Review(case) => {
            seed_review_evidence(&pool, owner, machine, chat, execution, now, wake_at, case).await;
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
    let old_inputs = inputs(&pool, chat).await;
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
        old_inputs,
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
        assert_eq!(count, self.old_inputs);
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

async fn seed_review_evidence(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    chat: Uuid,
    execution: Uuid,
    now: DateTime<Utc>,
    wake_at: DateTime<Utc>,
    case: ReviewEvidence,
) {
    use ReviewEvidence::*;
    match case {
        AssignedKimi | ExplicitOwnKimi | DelayedJournal | ForeignBinding | Timeline(_) => {
            seed_assigned_refusal(pool, owner, machine, chat, execution, now, wake_at, case).await;
            if let Timeline(timeline) = case {
                seed_review_timeline(pool, owner, machine, chat, now, wake_at, timeline).await;
            }
        }
        OtherAccount => {
            sqlx::raw_sql(
                "update machine_harnesses set account='work' where harness='pi';
                 update provider_limits set account='work' where provider='pi';
                 update queue_state set hold_reasons=jsonb_set(hold_reasons,'{0,account}','\"work\"')
                  where hold_reasons->0->>'provider'='pi';
                 update scheduled_jobs set payload=payload || '{\"account\":\"work\",\"hold_key\":\"quota:pi@work:five_hour\"}'
                  where kind='wake';
                 update quota_hold_epochs set reason_key='quota:pi@work:five_hour';
                 update quota_wake_epochs set reason_key='quota:pi@work:five_hour';",
            )
            .execute(pool).await.unwrap();
        }
        StaleReading => {
            sqlx::query("update limit_snapshots set observed_at=$1,received_at=$1")
                .bind(now - secs(3600))
                .execute(pool)
                .await
                .unwrap();
            sqlx::query("update provider_limits set updated_at=$1,five_hour_observed_at=$1 where provider='kimi'")
                .bind(now - secs(3600)).execute(pool).await.unwrap();
        }
        ConflictingWindow => {
            // Два исчерпанных окна в истории. Более поздний срок противоречит
            // сроку отказа, поэтому снимки не доказывают выбранную проекцию.
            sqlx::query(
                "insert into limit_snapshots(provider,account,window_kind,used_permille,resets_at,
                                             observed_at,received_at,source,machine_id)
                 values('kimi','owner','monthly',1000,$1,$2,$2,'poll',$3)",
            )
            .bind(wake_at + TimeDelta::days(1))
            .bind(now - secs(60))
            .bind(machine)
            .execute(pool)
            .await
            .unwrap();
        }
        StaleProof | ReplacedWake => {
            let job = Uuid::now_v7();
            let no_proof = matches!(case, StaleProof);
            let deadline =
                (!no_proof).then(|| wake_at.to_rfc3339_opts(SecondsFormat::Millis, true));
            sqlx::query("update quota_hold_epochs set generation=2 where conversation_id=$1")
                .bind(chat)
                .execute(pool)
                .await
                .unwrap();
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
                         "resets_at":deadline}),
            )
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(
                "insert into quota_wake_epochs(job_id,owner_id,conversation_id,reason_key,
                                               hold_generation,created_at)
                 values($1,$2,$3,'quota:pi:five_hour',2,$4)",
            )
            .bind(job)
            .bind(owner)
            .bind(chat)
            .bind(now)
            .execute(pool)
            .await
            .unwrap();
        }
        OneShot | CancelledOneShot | DisabledCrunch => {
            // Срок одноразового продолжения появился после исходного отказа.
            let reset = wake_at.to_rfc3339_opts(SecondsFormat::Millis, true);
            sqlx::query("update quota_episodes set resets_at=$1 where subscription='kimi'")
                .bind(wake_at)
                .execute(pool)
                .await
                .unwrap();
            let cancelled = !matches!(case, OneShot);
            let result = if matches!(case, DisabledCrunch) {
                Some(json!({"reason":"crunch_disabled"}))
            } else {
                None
            };
            if cancelled {
                sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
                    .bind(chat)
                    .bind(json!([{"reason":"limit_reached","provider":"kimi",
                                             "window":"five_hour","resets_at":reset}]))
                    .execute(pool)
                    .await
                    .unwrap();
            } else {
                sqlx::query("update queue_state set pause_reasons='[]',hold_reasons=$2 where conversation_id=$1")
                    .bind(chat).bind(json!([quota_hold("kimi","five_hour",wake_at)]))
                    .execute(pool).await.unwrap();
                sqlx::query(
                    "update conversations set resume_pending=true,resume_pending_until=$2 where id=$1",
                ).bind(chat).bind(now + TimeDelta::days(7)).execute(pool).await.unwrap();
            }
            sqlx::query(
                "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload,state,result,
                                            created_at)
                 values($1,'wake',$2,$3,$4,$5,$6,$7,$8)",
            )
            .bind(Uuid::now_v7()).bind(owner).bind(chat).bind(wake_at + secs(20))
            .bind(json!({"provider":"kimi","window":"five_hour","hold_key":"quota:kimi:five_hour",
                         "resets_at":reset,"one_shot":!matches!(case, DisabledCrunch)}))
            .bind(if cancelled { "cancelled" } else { "pending" }).bind(result).bind(now + secs(30))
            .execute(pool).await.unwrap();
            if !cancelled {
                sqlx::query(
                    "insert into quota_hold_epochs(owner_id,conversation_id,reason_key,generation,updated_at)
                     values($1,$2,'quota:kimi:five_hour',1,$3)",
                )
                .bind(owner).bind(chat).bind(now + secs(30)).execute(pool).await.unwrap();
                sqlx::query(
                    "insert into quota_wake_epochs(job_id,owner_id,conversation_id,reason_key,
                                                   hold_generation,created_at)
                     select id,owner_id,conversation_id,'quota:kimi:five_hour',1,created_at
                     from scheduled_jobs where conversation_id=$1 and kind='wake'",
                )
                .bind(chat)
                .execute(pool)
                .await
                .unwrap();
            }
        }
    }
}

async fn seed_assigned_refusal(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    chat: Uuid,
    execution: Uuid,
    now: DateTime<Utc>,
    wake_at: DateTime<Utc>,
    case: ReviewEvidence,
) {
    use ReviewEvidence::*;
    let (pair, group, model, revision) = match case {
        ForeignBinding => ("claude", "synthetic", "synthetic/paid", Some(1_i64)),
        ExplicitOwnKimi => ("kimi", "kimi-coding", "kimi-coding/k3", Some(1)),
        _ => ("kimi", "kimi-coding", "kimi-coding/k3", None),
    };
    let dispatched = if matches!(case, Timeline(_)) {
        let issued = now - secs(640);
        sqlx::query("update executions set created_at=$2,updated_at=$2 where id=$1")
            .bind(execution)
            .bind(issued - secs(10))
            .execute(pool)
            .await
            .unwrap();
        issued
    } else {
        now - secs(30)
    };
    if let Some(revision) = revision {
        sqlx::query("insert into quota_owner_state(owner_id,binding_revision) values($1,$2)")
            .bind(owner)
            .bind(revision)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into quota_binding_overrides
               (owner_id,machine_id,harness,group_kind,provider_group,target_kind,
                target_subscription,target_account,revision,created_at,updated_at)
             values($1,$2,'pi','prefix',$3,'pair',$4,'owner',$5,$6,$6)",
        )
        .bind(owner)
        .bind(machine)
        .bind(group)
        .bind(pair)
        .bind(revision)
        .bind(now - secs(120))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into quota_binding_generations
               (owner_id,machine_id,harness,group_kind,provider_group,generation,updated_at)
             values($1,$2,'pi','prefix',$3,$4,$5)",
        )
        .bind(owner)
        .bind(machine)
        .bind(group)
        .bind(revision)
        .bind(now - secs(120))
        .execute(pool)
        .await
        .unwrap();
    }
    if matches!(case, ForeignBinding) {
        sqlx::query("update conversations set model=$2 where id=$1")
            .bind(chat)
            .bind(model)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("update machine_harnesses set models=$2 where machine_id=$1 and harness='pi'")
            .bind(machine)
            .bind(json!([{"id":model,"title":"Synthetic"}]))
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into machine_harnesses(machine_id,harness,provider,title,account,models)
             values($1,'claude_code','claude','Synthetic Claude','owner',$2)",
        )
        .bind(machine)
        .bind(json!([{"id":"synthetic-claude","title":"Synthetic Claude"}]))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("insert into provider_limits(provider,account) values('claude','owner')")
            .execute(pool)
            .await
            .unwrap();
    }
    if matches!(case, DelayedJournal) {
        // Отказ в now-20, затем единственный опрос в now-10, журнал в now.
        sqlx::query("update limit_snapshots set observed_at=$1, received_at=$1")
            .bind(now - secs(10))
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "update provider_limits set updated_at=$1,five_hour_observed_at=$1
              where provider='kimi'",
        )
        .bind(now - secs(10))
        .execute(pool)
        .await
        .unwrap();
    }
    let reset = (!matches!(case, ForeignBinding)).then_some(wake_at);

    let command = Uuid::now_v7();
    let job: Uuid = sqlx::query_scalar(
        "select id from scheduled_jobs where conversation_id=$1 and kind='wake'",
    )
    .bind(chat)
    .fetch_one(pool)
    .await
    .unwrap();
    let key = format!("quota:{pair}:five_hour");
    let generation = revision.unwrap_or_default();
    sqlx::query(
        "insert into commands (id,machine_id,conversation_id,execution_id,
                               execution_generation,kind,payload,delivery_state,
                               dispatch_attempt,created_at)
         values($1,$2,$3,$4,1,'deliver_input','{}','completed',1,$5)",
    )
    .bind(command)
    .bind(machine)
    .bind(chat)
    .bind(execution)
    .bind(dispatched)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,
                            content,state,command_id,received_at,committed_at,agent_confirmed_at)
         values($1,$2,$3,1,'legacy-input','[]','accepted',$4,$5,$5,$5)",
    )
    .bind(Uuid::now_v7())
    .bind(chat)
    .bind(owner)
    .bind(command)
    .bind(dispatched)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "update queue_state set next_input_seq=2, hold_reasons=$2 where conversation_id=$1",
    )
    .bind(chat)
    .bind(json!([quota_hold(pair, "five_hour", wake_at)]))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into quota_dispatch_assignments
            (command_id,dispatch_attempt,owner_id,conversation_id,machine_id,execution_id,
             execution_generation,harness,group_kind,provider_group,physical_account,
             sent_model,model_evidence,binding_generation,override_revision,target_kind,
             subscription,account,created_at)
         values($1,1,$2,$3,$4,$5,1,'pi','prefix',$6,'owner',$7,'confirmed',$8,$9,
                'pair',$10,'owner',$11)",
    )
    .bind(command)
    .bind(owner)
    .bind(chat)
    .bind(machine)
    .bind(execution)
    .bind(group)
    .bind(model)
    .bind(generation)
    .bind(revision)
    .bind(pair)
    .bind(dispatched)
    .execute(pool)
    .await
    .unwrap();
    let episode: Uuid = sqlx::query_scalar(
        "insert into quota_episodes
            (id,owner_id,subscription,account,kind,window_kind,resets_at,opened_at,last_refusal_at)
         values($1,$2,$3,'owner','quota','five_hour',$4,$5,$5)
         on conflict (owner_id,subscription,account,kind,window_kind) where state='active'
         do update set last_refusal_at=excluded.last_refusal_at
         where quota_episodes.resets_at is not distinct from excluded.resets_at
         returning id",
    )
    .bind(Uuid::now_v7())
    .bind(owner)
    .bind(pair)
    .bind(reset)
    .bind(now)
    .fetch_one(pool)
    .await
    .unwrap();
    let wire = reset.map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true));
    sqlx::query("update events set payload=$2 where conversation_id=$1 and kind='limit_reached'")
        .bind(chat)
        .bind(json!({"provider":pair,"window":"five_hour","resets_at":wire}))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("update scheduled_jobs set payload=$2,created_at=$3,updated_at=$3 where id=$1")
        .bind(job)
        .bind(json!({"provider":pair,"window":"five_hour","hold_key":key,"resets_at":wire}))
        .bind(now)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("update quota_hold_epochs set reason_key=$2 where conversation_id=$1")
        .bind(chat)
        .bind(&key)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("update quota_wake_epochs set reason_key=$2 where job_id=$1")
        .bind(job)
        .bind(&key)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into quota_wake_rechecks (job_id,owner_id,conversation_id,subscription,
                 account,episode_kind,window_kind,episode_id,binding_machine_id,binding_harness,
                 binding_group_kind,binding_provider_group,binding_physical_account,
                 binding_generation,override_revision,created_at)
         values($1,$2,$3,$4,'owner','quota','five_hour',$5,$6,'pi','prefix',$7,
                'owner',$8,$9,$10)",
    )
    .bind(job)
    .bind(owner)
    .bind(chat)
    .bind(pair)
    .bind(episode)
    .bind(machine)
    .bind(group)
    .bind(generation)
    .bind(revision)
    .bind(now)
    .execute(pool)
    .await
    .unwrap();
}

async fn review_case(pool: PgPool, case: ReviewEvidence) -> Upgrade {
    let stop = match case {
        ReviewEvidence::OtherAccount | ReviewEvidence::ForeignBinding => LegacyStop::Fallback,
        ReviewEvidence::OneShot
        | ReviewEvidence::CancelledOneShot
        | ReviewEvidence::DisabledCrunch => LegacyStop::UntaggedPause,
        _ => LegacyStop::Confirmed,
    };
    upgrade_with_evidence(pool, stop, Evidence::Review(case), 225).await
}

impl Upgrade {
    async fn assert_explicit_recovery(&self) {
        self.assert_manual_stop().await;
        let due = self.wake_at + secs(60);
        self.poll(due).await;
        assert_eq!(
            self.post("/auto-resume", "review-auto-resume").await.status,
            409
        );
        self.scheduler.tick(due).await.unwrap();
        assert_eq!(inputs(&self.pool, self.chat).await, self.old_inputs);
        assert!(wake_texts(&self.pool, self.chat).await.is_empty());
        self.continue_queue().await;
        assert!(queue(&self.pool, self.chat).await.0.is_empty());
    }

    async fn assert_proven_review_timer(&self) {
        let early = self.wake_at - secs(1);
        self.scheduler.tick(early).await.unwrap();
        let (pause, hold, wakes, count) = self.state("before review deadline").await;
        assert!(pause.is_empty() && has_quota(&hold));
        assert_eq!(wakes.iter().filter(|j| j.state == "pending").count(), 1);
        assert_eq!(count, self.old_inputs);
        let due = self.wake_at + secs(60);
        self.poll(due).await;
        self.scheduler.tick(due).await.unwrap();
        let (pause, hold, _, count) = self.state("confirmed review wake").await;
        assert!(pause.is_empty() && !has_quota(&hold));
        assert_eq!(count, self.old_inputs + 1);
        assert_eq!(
            wake_texts(&self.pool, self.chat).await,
            [LimitsConfig::default().default_resume_text]
        );
    }
}

#[sqlx::test(migrations = false)]
async fn review_delayed_journal_cannot_borrow_intervening_kimi_poll(pool: PgPool) {
    review_case(pool, ReviewEvidence::DelayedJournal)
        .await
        .assert_explicit_recovery()
        .await;
}

#[sqlx::test(migrations = false)]
async fn review_non_default_account_requires_continue(pool: PgPool) {
    review_case(pool, ReviewEvidence::OtherAccount)
        .await
        .assert_explicit_recovery()
        .await;
}

#[sqlx::test(migrations = false)]
async fn review_foreign_explicit_binding_requires_continue(pool: PgPool) {
    review_case(pool, ReviewEvidence::ForeignBinding)
        .await
        .assert_explicit_recovery()
        .await;
}

#[sqlx::test(migrations = false)]
async fn review_stale_reading_cannot_prove_deadline(pool: PgPool) {
    review_case(pool, ReviewEvidence::StaleReading)
        .await
        .assert_explicit_recovery()
        .await;
}

#[sqlx::test(migrations = false)]
async fn review_conflicting_window_cannot_prove_deadline(pool: PgPool) {
    review_case(pool, ReviewEvidence::ConflictingWindow)
        .await
        .assert_explicit_recovery()
        .await;
}

#[sqlx::test(migrations = false)]
async fn review_stale_generation_cannot_prove_replacement(pool: PgPool) {
    review_case(pool, ReviewEvidence::StaleProof)
        .await
        .assert_explicit_recovery()
        .await;
}

#[sqlx::test(migrations = false)]
async fn review_preserves_current_proven_generation(pool: PgPool) {
    let f = review_case(pool, ReviewEvidence::ReplacedWake).await;
    assert_eq!(
        jobs(&f.pool, "wake")
            .await
            .iter()
            .filter(|j| j.state == "pending")
            .count(),
        1,
        "only the proven current wake may survive"
    );
    f.assert_proven_review_timer().await;
}

#[sqlx::test(migrations = false)]
async fn review_assigned_native_kimi_wakes(pool: PgPool) {
    review_case(pool, ReviewEvidence::AssignedKimi)
        .await
        .assert_proven_review_timer()
        .await;
}

#[sqlx::test(migrations = false)]
async fn review_explicit_own_kimi_wakes(pool: PgPool) {
    review_case(pool, ReviewEvidence::ExplicitOwnKimi)
        .await
        .assert_proven_review_timer()
        .await;
}

#[sqlx::test(migrations = false)]
async fn review_legacy_one_shot_cannot_borrow_later_reset(pool: PgPool) {
    review_case(pool, ReviewEvidence::OneShot)
        .await
        .assert_explicit_recovery()
        .await;
}

#[sqlx::test(migrations = false)]
async fn review_cancelled_one_shot_keeps_manual_stop(pool: PgPool) {
    review_case(pool, ReviewEvidence::CancelledOneShot)
        .await
        .assert_explicit_recovery()
        .await;
}

#[sqlx::test(migrations = false)]
async fn review_disabled_crunch_keeps_manual_stop(pool: PgPool) {
    review_case(pool, ReviewEvidence::DisabledCrunch)
        .await
        .assert_explicit_recovery()
        .await;
}

async fn seed_review_timeline(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    chat: Uuid,
    now: DateTime<Utc>,
    wake_at: DateTime<Utc>,
    timeline: Timeline,
) {
    let before_turn = now - secs(700);
    let later_poll = now - secs(40);
    sqlx::query(
        "with synthetic_owner as (update owners set created_at=$2 where id=$1),
              synthetic_machine as (update machines set created_at=$2 where id=$3)
         update conversations set created_at=$2 where owner_id=$1",
    )
    .bind(owner)
    .bind(now - secs(800))
    .bind(machine)
    .execute(pool)
    .await
    .unwrap();
    let five_hour_usage = if matches!(timeline, Timeline::Corroboration | Timeline::SharedEpisode) {
        1000
    } else {
        900
    };
    sqlx::query("update limit_snapshots set observed_at=$1,received_at=$1,used_permille=$2")
        .bind(before_turn)
        .bind(five_hour_usage)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "update provider_limits set updated_at=$1,five_hour_observed_at=$1,five_hour_used_permille=$2
          where provider='kimi' and account='owner'",
    )
    .bind(before_turn).bind(five_hour_usage).execute(pool).await.unwrap();

    let mut readings = Vec::new();
    match timeline {
        Timeline::Corroboration => {
            // Повтор через 660 секунд уже не подавляется интервалом снимков 1.79.
            readings.push(("five_hour", 1000, wake_at, later_poll));
        }
        Timeline::SharedEpisode => {
            seed_shared_kimi_refusal(pool, owner, machine, chat, now + secs(20), wake_at).await;
        }
        Timeline::MonthlyRecovery | Timeline::NonExhaustedMonthly | Timeline::MonthlyRoundTrip => {
            let monthly_reset = wake_at + TimeDelta::days(1);
            let initial = if matches!(timeline, Timeline::MonthlyRecovery) {
                1000
            } else {
                100
            };
            readings.push(("monthly", initial, monthly_reset, before_turn));
            if matches!(timeline, Timeline::MonthlyRoundTrip) {
                readings.push(("monthly", 1000, monthly_reset, now - secs(80)));
            }
            readings.push(("monthly", 120, monthly_reset, later_poll));
        }
        Timeline::MonthlyExpiry => {
            readings.push(("monthly", 1000, now - secs(120), before_turn));
        }
    }
    for (window, used, reset, observed) in readings {
        sqlx::query(
            "insert into limit_snapshots(provider,account,window_kind,used_permille,resets_at,
                                         observed_at,received_at,source,machine_id)
             values('kimi','owner',$1,$2,$3,$4,$4,'poll',$5)",
        )
        .bind(window)
        .bind(used)
        .bind(reset)
        .bind(observed)
        .bind(machine)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "update provider_limits set updated_at=$4,
                     monthly_used_permille=case when $1='monthly' then $2 else monthly_used_permille end,
                     monthly_resets_at=case when $1='monthly' then $3 else monthly_resets_at end,
                     monthly_observed_at=case when $1='monthly' then $4 else monthly_observed_at end,
                     five_hour_observed_at=case when $1='five_hour' then $4 else five_hour_observed_at end
              where provider='kimi' and account='owner'",
        )
        .bind(window).bind(used).bind(reset).bind(observed)
        .execute(pool).await.unwrap();
    }
}

async fn seed_shared_kimi_refusal(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    first_chat: Uuid,
    refused_at: DateTime<Utc>,
    wake_at: DateTime<Utc>,
) {
    let chat = insert_chat(pool, owner, machine, "pi", "kimi-coding/k3").await;
    let execution = Uuid::now_v7();
    let job = Uuid::now_v7();
    // Второй отказ записывает новое пробуждение с той же парой и эпизодом.
    sqlx::query(
        "with execution as (
           insert into executions(id,conversation_id,generation,state,created_at)
           values($1,$2,1,'running',$5::timestamptz-interval '650 seconds')
         ), intent as (
           update conversations set crunch_enabled=true,resume_pending=true,
                                    created_at=$5::timestamptz-interval '660 seconds',
                                    resume_pending_until=$5::timestamptz+interval '14 days'
            where id=$2
         ), queue as (
           insert into queue_state(conversation_id,hold_reasons) values($2,$6)
         ), scope as (
           insert into scope_counters(scope,last_seq) values('conversation:'||($2::uuid)::text,1)
         ), event as (
           insert into events(scope,scope_seq,id,kind,conversation_id,execution_id,payload,
                              correlation_id,committed_at)
           select 'conversation:'||($2::uuid)::text,1,gen_random_uuid(),'limit_reached',$2,$1,payload,
                  gen_random_uuid(),$5
             from events where conversation_id=$3 and kind='limit_reached'
         ), wake as (
           insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload,created_at)
           select $4,'wake',owner_id,$2,run_at,payload,$5
             from scheduled_jobs where conversation_id=$3 and kind='wake'
           returning id
         ), hold_epoch as (
           insert into quota_hold_epochs(owner_id,conversation_id,reason_key,generation,updated_at)
           values($7,$2,'quota:kimi:five_hour',1,$5)
         )
         insert into quota_wake_epochs(job_id,owner_id,conversation_id,reason_key,hold_generation,created_at)
         select id,$7,$2,'quota:kimi:five_hour',1,$5 from wake",
    )
    .bind(execution).bind(chat).bind(first_chat).bind(job).bind(refused_at)
    .bind(json!([quota_hold("kimi","five_hour",wake_at)])).bind(owner)
    .execute(pool).await.unwrap();
    seed_assigned_refusal(
        pool,
        owner,
        machine,
        chat,
        execution,
        refused_at,
        wake_at,
        ReviewEvidence::Timeline(Timeline::SharedEpisode),
    )
    .await;
}

#[sqlx::test(migrations = false)]
async fn review_identical_intervening_poll_preserves_pre_dispatch_proof(pool: PgPool) {
    review_case(pool, ReviewEvidence::Timeline(Timeline::Corroboration))
        .await
        .assert_proven_review_timer()
        .await;
}

#[sqlx::test(migrations = false)]
async fn review_later_refusal_preserves_both_shared_episode_wakes(pool: PgPool) {
    let f = review_case(pool, ReviewEvidence::Timeline(Timeline::SharedEpisode)).await;
    let refs: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "select conversation_id,episode_id from quota_wake_rechecks order by conversation_id",
    )
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0].1, refs[1].1);
    let (_, _, wakes, _) = f.state("two independent refusal wakes").await;
    assert_eq!(
        wakes.iter().filter(|j| j.state == "pending").count(),
        2,
        "both proven wakes of the shared episode must survive"
    );
    let due = f.wake_at + secs(60);
    f.poll(due).await;
    f.scheduler.tick(due).await.unwrap();
    f.state("both wakes reached the confirmed reset").await;
    for (chat, _) in refs {
        let (pause, hold, _) = queue(&f.pool, chat).await;
        assert!(pause.is_empty() && !has_quota(&hold));
        assert_eq!(inputs(&f.pool, chat).await, 2);
        assert_eq!(
            wake_texts(&f.pool, chat).await,
            [LimitsConfig::default().default_resume_text]
        );
    }
}

#[sqlx::test(migrations = false)]
async fn review_monthly_recovery_cannot_authorize_five_hour_fallback(pool: PgPool) {
    review_case(pool, ReviewEvidence::Timeline(Timeline::MonthlyRecovery))
        .await
        .assert_explicit_recovery()
        .await;
}

#[sqlx::test(migrations = false)]
async fn review_irrelevant_monthly_change_keeps_proven_five_hour_timer(pool: PgPool) {
    review_case(
        pool,
        ReviewEvidence::Timeline(Timeline::NonExhaustedMonthly),
    )
    .await
    .assert_proven_review_timer()
    .await;
}

#[sqlx::test(migrations = false)]
async fn review_round_trip_in_window_selection_requires_continue(pool: PgPool) {
    review_case(pool, ReviewEvidence::Timeline(Timeline::MonthlyRoundTrip))
        .await
        .assert_explicit_recovery()
        .await;
}

#[sqlx::test(migrations = false)]
async fn review_conflicting_window_expiry_requires_continue(pool: PgPool) {
    review_case(pool, ReviewEvidence::Timeline(Timeline::MonthlyExpiry))
        .await
        .assert_explicit_recovery()
        .await;
}
