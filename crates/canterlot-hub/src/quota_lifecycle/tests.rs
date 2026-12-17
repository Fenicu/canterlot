use super::*;

use canterlot_proto::worker::v1::{
    GoUsagePollFailure, GoUsagePollFailureCode, GoUsagePollResult, GoUsagePollSuccess,
    GoUsagePollWindow, GoUsageWindowStatus,
};
use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;
use std::time::Duration as StdDuration;

use crate::config::LimitsConfig;
use crate::free_tier;
use crate::go_usage::{
    self, AuthenticatedConnection, PollReplyTrust, PollSource, PollStart, PollStartRequest,
    RecordedPollReply,
};
use crate::limits::{DataConfidence, Observation, ObservationSource};
use crate::quota_turns::{self, TurnBilling, TurnRegistration, TurnState};
use crate::session_tools::go_selection;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const MACHINE_PROFILE: Uuid = Uuid::from_u128(0x4210_0000_0000_7000_8000_0000_0000_0001);
const MACHINE_REVISION: Uuid = Uuid::from_u128(0x4210_0000_0000_7000_8000_0000_0000_0002);
const MACHINE_CONNECTION: Uuid = Uuid::from_u128(0x4210_0000_0000_7000_8000_0000_0000_0003);
const MACHINE_RESTORE: Uuid = Uuid::from_u128(0x4210_0000_0000_7000_8000_0000_0000_0004);

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-17T12:00:00Z")
        .expect("fixed UTC start")
        .with_timezone(&Utc)
        + Duration::seconds(seconds)
}

fn source(machine: Uuid) -> PollSource {
    PollSource {
        machine_id: machine,
        profile_id: MACHINE_PROFILE,
        binding_revision: MACHINE_REVISION,
    }
}

fn connection(machine: Uuid) -> AuthenticatedConnection {
    AuthenticatedConnection {
        machine_id: machine,
        connection_id: MACHINE_CONNECTION,
    }
}

fn wire_window(status: WindowStatus, percent: u32, reset: DateTime<Utc>) -> GoUsagePollWindow {
    GoUsagePollWindow {
        status: match status {
            WindowStatus::Ok => GoUsageWindowStatus::Ok as i32,
            WindowStatus::RateLimited => GoUsageWindowStatus::RateLimited as i32,
        },
        percent: Some(percent),
        resets_at_seconds: u64::try_from(reset.timestamp()).expect("positive reset second"),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    }
}

async fn seed_machine(pool: &PgPool, harness: &str, account: &str) -> (Uuid, Uuid) {
    let owner = Uuid::now_v7();
    let machine = Uuid::now_v7();
    sqlx::query("insert into owners(id) values($1)")
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("insert into machines(id, owner_id, name) values($1,$2,'quota-test')")
        .bind(machine)
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,account)
         values($1,$2,$2,$2,$3) on conflict do nothing",
    )
    .bind(machine)
    .bind(harness)
    .bind(account)
    .execute(pool)
    .await
    .unwrap();
    (owner, machine)
}

async fn publish_first_snapshot(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
) -> TestResult {
    let mut tx = crate::db::begin(pool).await?;
    go_usage::set_poll_source_in_tx(&mut tx, owner, account, source(machine), at(0)).await?;
    go_usage::request_poll_in_tx(&mut tx, owner, account, at(0)).await?;
    tx.commit().await?;
    let mut tx = crate::db::begin(pool).await?;
    let started = match go_usage::start_poll_in_tx(
        &mut tx,
        &PollStartRequest {
            owner_id: owner,
            account: account.to_owned(),
            connection: connection(machine),
            restore_generation: MACHINE_RESTORE,
            reply_deadline: at(60),
        },
        at(0),
    )
    .await?
    {
        PollStart::Started(started) => started,
        other => panic!("expected started poll, got {other:?}"),
    };
    tx.commit().await?;
    let fetched = at(2);
    let reply = GoUsagePollResult {
        account: started.request.account.clone(),
        profile_id: started.request.profile_id.to_string(),
        binding_revision: started.request.binding_revision.to_string(),
        attempt: started.request.attempt,
        restore_generation: started.request.restore_generation.to_string(),
        connection_id: started.request.connection_id.to_string(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(fetched.timestamp_millis()).unwrap(),
            rolling: Some(wire_window(
                WindowStatus::Ok,
                30,
                fetched + Duration::hours(4),
            )),
            weekly: Some(wire_window(
                WindowStatus::Ok,
                40,
                fetched + Duration::days(6),
            )),
            monthly: Some(wire_window(
                WindowStatus::Ok,
                20,
                fetched + Duration::days(20),
            )),
        }),
        failure: None,
    };
    let mut tx = crate::db::begin(pool).await?;
    let outcome = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: owner,
            connection: connection(machine),
            restore_generation: MACHINE_RESTORE,
            hub_received_at: at(6),
            next_due_at: at(300),
        },
        &reply,
    )
    .await?;
    assert!(matches!(outcome, RecordedPollReply::Published { .. }));
    tx.commit().await?;
    Ok(())
}

async fn mark_named_pair(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
    now: DateTime<Utc>,
) -> TestResult {
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, converted_at, confirmation_id, updated_at)
         values($1,'opencode',$2,'named',$3,$4,$3)",
    )
    .bind(owner)
    .bind(account)
    .bind(now)
    .bind(Uuid::now_v7())
    .execute(pool)
    .await?;
    Ok(())
}

async fn seed_command(pool: &PgPool, owner: Uuid, machine: Uuid, harness: &str) -> (Uuid, Uuid) {
    let conversation = Uuid::now_v7();
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,model,workdir,title)
         values($1,$2,$3,$4,'opencode-go/deepseek-v4.1-flash','/tmp/w','quota')",
    )
    .bind(conversation)
    .bind(owner)
    .bind(machine)
    .bind(harness)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state)
         values($1,$2,$3,'deliver_input','{}'::jsonb,'pending')",
    )
    .bind(command)
    .bind(machine)
    .bind(conversation)
    .execute(pool)
    .await
    .unwrap();
    (conversation, command)
}

#[allow(clippy::too_many_arguments)]
async fn register_paid(
    pool: &PgPool,
    owner: Uuid,
    conversation: Uuid,
    command: Uuid,
    machine: Uuid,
    harness: &str,
    account: &str,
    now: DateTime<Utc>,
) -> TestResult {
    let mut tx = crate::db::begin(pool).await?;
    quota_turns::register_turn_assignment_in_tx(
        &mut tx,
        &TurnRegistration {
            turn_id: command,
            owner_id: owner,
            conversation_id: conversation,
            harness: harness.to_owned(),
            pair: QuotaPair::new(GO_SUBSCRIPTION, account)?,
            billing: TurnBilling::Paid,
        },
        now,
    )
    .await?;
    tx.commit().await?;
    let _ = machine;
    Ok(())
}

#[tokio::test]
async fn converted_pair_filters_old_channel_and_carries_confirmed_free_block() -> TestResult {
    let pool = crate::testkit::db().await;
    let (owner, machine) = seed_machine(&pool, "opencode", "a").await;
    let pair = QuotaPair::new(GO_SUBSCRIPTION, "a")?;
    let now = at(10);

    // Старый путь до перевода пишет и читает прежнюю область и проекцию.
    let legacy_reset = at(13 * 3600);
    let mut tx = crate::db::begin(&pool).await?;
    free_tier::record_in_tx(
        &mut tx,
        machine,
        "opencode",
        "opencode/free-model",
        Some(legacy_reset),
        at(1),
    )
    .await?;
    tx.commit().await?;
    let legacy_active = {
        let mut conn = pool.acquire().await?;
        let rows = free_tier::active_in_tx(&mut conn, machine, now).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].account, free_tier::LEGACY_ACCOUNT);
        rows
    };
    assert_eq!(legacy_active[0].resets_at, legacy_reset);

    let mut tx = crate::db::begin(&pool).await?;
    let recorded = crate::limits::record_observation_in_tx(
        &mut tx,
        owner,
        &Observation {
            provider: GO_SUBSCRIPTION.into(),
            account: "a".into(),
            window: Window::FiveHour,
            used_permille: 800,
            resets_at: Some(at(4 * 3600)),
            observed_at: at(-60),
            source: ObservationSource::Session,
            data_confidence: DataConfidence::Exact,
            machine_id: machine,
            execution_id: None,
        },
        at(0),
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await?;
    assert!(!recorded.stale);
    tx.commit().await?;

    // Без первого успешного прямого опроса перевод не происходит.
    let confirmation = ConversionConfirmation {
        confirmation_id: Uuid::now_v7(),
        polling_machine_id: machine,
        legacy_scopes: vec![LegacyFreeScope {
            machine_id: machine,
            harness: "opencode".into(),
        }],
    };
    let mut tx = crate::db::begin(&pool).await?;
    assert!(matches!(
        confirm_legacy_pair_conversion_in_tx(&mut tx, owner, &pair, &confirmation, now).await,
        Err(QuotaLifecycleError::NoSuccessfulPoll)
    ));
    tx.rollback().await?;

    // Старый платный hold пары не снимается переводом.
    let conversation = Uuid::now_v7();
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,model,workdir,title)
         values($1,$2,$3,'opencode','opencode-go/deepseek-v4.1-flash','/tmp/w','held')",
    )
    .bind(conversation)
    .bind(owner)
    .bind(machine)
    .execute(&pool)
    .await?;
    sqlx::query("insert into queue_state(conversation_id,hold_reasons) values($1,$2::jsonb)")
        .bind(conversation)
        .bind(
            serde_json::json!([{
                "reason": "quota_exhausted",
                "provider": "opencode",
                "account": "a",
                "window": "five_hour",
                "wake_at": at(1000).to_rfc3339(),
                "unmetered": false
            }])
            .to_string(),
        )
        .execute(&pool)
        .await?;

    let polling_machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'quota-poller')")
        .bind(polling_machine)
        .bind(owner)
        .execute(&pool)
        .await?;
    publish_first_snapshot(&pool, owner, polling_machine, "a").await?;
    let confirmation = ConversionConfirmation {
        confirmation_id: confirmation.confirmation_id,
        polling_machine_id: polling_machine,
        legacy_scopes: confirmation.legacy_scopes.clone(),
    };
    let mut tx = crate::db::begin(&pool).await?;
    let outcome =
        confirm_legacy_pair_conversion_in_tx(&mut tx, owner, &pair, &confirmation, at(10)).await?;
    assert_eq!(
        outcome,
        ConversionOutcome::Confirmed {
            copied_free_blocks: 1
        }
    );
    tx.commit().await?;

    // Повтор того же подтверждения идемпотентен; чужая ревизия и вторая пара на ту же
    // старую область отклоняются.
    let mut tx = crate::db::begin(&pool).await?;
    assert_eq!(
        confirm_legacy_pair_conversion_in_tx(&mut tx, owner, &pair, &confirmation, at(11)).await?,
        ConversionOutcome::Replayed
    );
    let mut other = confirmation.clone();
    other.confirmation_id = Uuid::now_v7();
    assert!(matches!(
        confirm_legacy_pair_conversion_in_tx(&mut tx, owner, &pair, &other, at(11)).await,
        Err(QuotaLifecycleError::Conflict(_))
    ));
    tx.rollback().await?;
    let pair_b = QuotaPair::new(GO_SUBSCRIPTION, "b")?;
    let mut tx_b = crate::db::begin(&pool).await?;
    assert!(matches!(
        confirm_legacy_pair_conversion_in_tx(&mut tx_b, owner, &pair_b, &confirmation, at(11))
            .await,
        Err(QuotaLifecycleError::NoSuccessfulPoll)
    ));
    tx_b.rollback().await?;

    let mode = {
        let mut conn = pool.acquire().await?;
        pair_source_mode_in_tx(&mut conn, owner, GO_SUBSCRIPTION, "a").await?
    };
    assert_eq!(mode, PairSourceMode::Named);
    let named_rows = {
        let mut conn = pool.acquire().await?;
        free_tier::active_scoped_in_tx(&mut conn, machine, "a", now).await?
    };
    assert_eq!(named_rows.len(), 1);
    assert_eq!(named_rows[0].resets_at, legacy_reset);
    // Старая область и другой аккаунт не размножены.
    let legacy_still = {
        let mut conn = pool.acquire().await?;
        free_tier::active_in_tx(&mut conn, machine, now).await?
    };
    assert_eq!(legacy_still.len(), 1);
    assert_eq!(legacy_still[0].account, free_tier::LEGACY_ACCOUNT);
    let other_rows = {
        let mut conn = pool.acquire().await?;
        free_tier::active_scoped_in_tx(&mut conn, machine, "b", now).await?
    };
    assert!(other_rows.is_empty());

    let hold_after: serde_json::Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert_eq!(hold_after[0]["provider"], GO_SUBSCRIPTION);
    assert_eq!(hold_after[0]["account"], "a");

    // После перевода старый канал не меняет проекцию, историю и отсутствие окна.
    let projection_before: (Option<i32>, Option<DateTime<Utc>>) = sqlx::query_as(
        "select five_hour_used_permille, five_hour_resets_at
           from provider_limits where provider='opencode' and account='a'",
    )
    .fetch_one(&pool)
    .await?;
    let history_before: i64 = sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider='opencode' and account='a'",
    )
    .fetch_one(&pool)
    .await?;
    let mut tx = crate::db::begin(&pool).await?;
    let ignored = crate::limits::record_observation_in_tx(
        &mut tx,
        owner,
        &Observation {
            provider: GO_SUBSCRIPTION.into(),
            account: "a".into(),
            window: Window::FiveHour,
            used_permille: 100,
            resets_at: Some(at(5 * 3600)),
            observed_at: at(20),
            source: ObservationSource::Poll,
            data_confidence: DataConfidence::Exact,
            machine_id: machine,
            execution_id: None,
        },
        at(20),
        &LimitsConfig::default(),
        Uuid::now_v7(),
    )
    .await?;
    assert!(ignored.stale);
    assert!(
        !crate::limits::record_absence_in_tx(
            &mut tx,
            owner,
            GO_SUBSCRIPTION,
            "a",
            Window::FiveHour,
            at(20),
            Uuid::now_v7(),
        )
        .await?
    );
    tx.commit().await?;
    let projection_after: (Option<i32>, Option<DateTime<Utc>>) = sqlx::query_as(
        "select five_hour_used_permille, five_hour_resets_at
           from provider_limits where provider='opencode' and account='a'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(projection_after, projection_before);
    let history_after: i64 = sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider='opencode' and account='a'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(history_after, history_before);
    Ok(())
}

#[tokio::test]
async fn free_block_carryover_keeps_longer_named_and_ambiguous_legacy_closes_path() -> TestResult {
    let pool = crate::testkit::db().await;
    let (owner, machine) = seed_machine(&pool, "opencode", "a").await;
    let now = at(100);
    let legacy_reset = at(13 * 3600);
    let longer = at(20 * 3600);
    let mut tx = crate::db::begin(&pool).await?;
    free_tier::record_in_tx(
        &mut tx,
        machine,
        "opencode",
        "opencode/free-model",
        Some(legacy_reset),
        at(0),
    )
    .await?;
    free_tier::record_scoped_in_tx(
        &mut tx,
        machine,
        "opencode",
        "opencode/free-model",
        "a",
        Some(longer),
        at(0),
    )
    .await?;
    tx.commit().await?;

    // Без подтверждённой старой области именованный путь закрыт, но не догадкой.
    let mut conn = pool.acquire().await?;
    let ambiguous = named_pair_free_block_facts_in_tx(
        &mut conn,
        owner,
        machine,
        "opencode",
        GO_SUBSCRIPTION,
        "a",
        now,
    )
    .await?;
    assert!(ambiguous.blocked && ambiguous.ambiguous_legacy);
    assert_eq!(ambiguous.resets_at, Some(longer));
    let scoped_b = named_pair_free_block_facts_in_tx(
        &mut conn,
        owner,
        machine,
        "opencode",
        GO_SUBSCRIPTION,
        "b",
        now,
    )
    .await?;
    assert!(scoped_b.blocked && scoped_b.ambiguous_legacy);

    let copied = {
        let mut tx = crate::db::begin(&pool).await?;
        let copied = free_tier::carry_over_legacy_to_account_in_tx(
            &mut tx,
            machine,
            "opencode",
            GO_SUBSCRIPTION,
            "a",
            now,
        )
        .await?;
        tx.commit().await?;
        copied
    };
    assert_eq!(copied, 1);
    let rows = free_tier::active_scoped_in_tx(&mut conn, machine, "a", now).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].resets_at, longer);
    let c_rows = free_tier::active_scoped_in_tx(&mut conn, machine, "c", now).await?;
    assert!(c_rows.is_empty());
    // Истечение старого запрета не трогает именованный.
    let later = at(14 * 3600);
    let legacy_later = free_tier::active_in_tx(&mut conn, machine, later).await?;
    assert!(legacy_later.is_empty());
    let named_later = free_tier::active_scoped_in_tx(&mut conn, machine, "a", later).await?;
    assert_eq!(named_later.len(), 1);

    // Закрепление старой области за a снимает неоднозначность у b, но не закрывает b.
    let mut tx = crate::db::begin(&pool).await?;
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, converted_at, confirmation_id, updated_at)
         values($1,'opencode','a','named',$2,$3,$2)",
    )
    .bind(owner)
    .bind(now)
    .bind(Uuid::now_v7())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "insert into quota_pair_legacy_scopes
           (owner_id, provider, account, machine_id, harness, created_at)
         values($1,'opencode','a',$2,'opencode',$3)",
    )
    .bind(owner)
    .bind(machine)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let a_after = named_pair_free_block_facts_in_tx(
        &mut conn,
        owner,
        machine,
        "opencode",
        GO_SUBSCRIPTION,
        "a",
        now,
    )
    .await?;
    assert!(a_after.blocked && !a_after.ambiguous_legacy);
    let b_after = named_pair_free_block_facts_in_tx(
        &mut conn,
        owner,
        machine,
        "opencode",
        GO_SUBSCRIPTION,
        "b",
        now,
    )
    .await?;
    assert!(!b_after.blocked && !b_after.ambiguous_legacy);
    Ok(())
}

#[tokio::test]
async fn recovery_requires_poll_after_refusal_new_window_and_no_later_refusal() -> TestResult {
    let pool = crate::testkit::db().await;
    let (owner, machine) = seed_machine(&pool, "opencode", "owner").await;
    let account = "a";
    setup_fresh_pair(&pool, owner, machine, account).await?;
    let old_reset = at(100);
    sqlx::query(
        "insert into quota_episodes
           (id,owner_id,subscription,account,kind,window_kind,resets_at,config_generation,
            state,opened_at,last_refusal_at)
         values($1,$2,'opencode',$3,'quota','weekly',$4,0,'active',$5,$6)",
    )
    .bind(Uuid::now_v7())
    .bind(owner)
    .bind(account)
    .bind(old_reset)
    .bind(at(0))
    .bind(at(10))
    .execute(&pool)
    .await?;

    // Первый снимок до отказа и старого срока не доказывает сброс.
    {
        let mut conn = pool.acquire().await?;
        assert_eq!(
            check_named_go_reset_in_tx(
                &mut conn,
                owner,
                GO_SUBSCRIPTION,
                account,
                Window::Weekly,
                old_reset,
                at(50),
            )
            .await?,
            NamedResetCheck::NotReset
        );
    }
    // Снимок после отказа и срока, новое окно, все три окна ok — подтверждение.
    publish_poll_snapshot(
        &pool,
        &PollSnapshotSpec {
            owner,
            machine,
            account,
            set_source: None,
            started_at: at(1100),
            deadline: at(1200),
            fetched_at: at(1101),
            received_at: at(1102),
            next_due_at: at(1102),
            resets: [at(5_000), at(9_000), at(20_000)],
            percents: [10, 15, 20],
            statuses: [WindowStatus::Ok; 3],
        },
    )
    .await?;
    {
        let mut conn = pool.acquire().await?;
        assert_eq!(
            check_named_go_reset_in_tx(
                &mut conn,
                owner,
                GO_SUBSCRIPTION,
                account,
                Window::Weekly,
                old_reset,
                at(1200),
            )
            .await?,
            NamedResetCheck::Verified
        );
    }
    // Более поздний отказ перекрывает даже удачный снимок.
    sqlx::query(
        "update quota_episodes set last_refusal_at=$2
          where owner_id=$1 and subscription='opencode' and account=$3 and state='active'",
    )
    .bind(owner)
    .bind(at(1150))
    .bind(account)
    .execute(&pool)
    .await?;
    {
        let mut conn = pool.acquire().await?;
        assert_eq!(
            check_named_go_reset_in_tx(
                &mut conn,
                owner,
                GO_SUBSCRIPTION,
                account,
                Window::Weekly,
                old_reset,
                at(1200),
            )
            .await?,
            NamedResetCheck::NotReset
        );
    }
    sqlx::query(
        "update quota_episodes set last_refusal_at=$2
          where owner_id=$1 and subscription='opencode' and account=$3 and state='active'",
    )
    .bind(owner)
    .bind(at(10))
    .bind(account)
    .execute(&pool)
    .await?;
    // rate-limited окно не даёт допуска после паузы.
    publish_poll_snapshot(
        &pool,
        &PollSnapshotSpec {
            owner,
            machine,
            account,
            set_source: None,
            started_at: at(1110),
            deadline: at(1200),
            fetched_at: at(1111),
            received_at: at(1112),
            next_due_at: at(1112),
            resets: [at(5_000), at(9_000), at(20_000)],
            percents: [10, 15, 20],
            statuses: [
                WindowStatus::RateLimited,
                WindowStatus::Ok,
                WindowStatus::Ok,
            ],
        },
    )
    .await?;
    {
        let mut conn = pool.acquire().await?;
        assert_eq!(
            check_named_go_reset_in_tx(
                &mut conn,
                owner,
                GO_SUBSCRIPTION,
                account,
                Window::Weekly,
                old_reset,
                at(1200),
            )
            .await?,
            NamedResetCheck::NotReset
        );
    }
    // Следующая ошибка опроса перекрывает последний успешный снимок.
    publish_poll_snapshot(
        &pool,
        &PollSnapshotSpec {
            owner,
            machine,
            account,
            set_source: None,
            started_at: at(1120),
            deadline: at(1300),
            fetched_at: at(1121),
            received_at: at(1122),
            next_due_at: at(1122),
            resets: [at(5_000), at(9_000), at(20_000)],
            percents: [10, 15, 20],
            statuses: [WindowStatus::Ok; 3],
        },
    )
    .await?;
    {
        let mut conn = pool.acquire().await?;
        assert_eq!(
            check_named_go_reset_in_tx(
                &mut conn,
                owner,
                GO_SUBSCRIPTION,
                account,
                Window::Weekly,
                old_reset,
                at(1200),
            )
            .await?,
            NamedResetCheck::Verified
        );
    }
    record_failed_poll(
        &pool,
        &PollFailureSpec {
            owner,
            machine,
            account,
            started_at: at(1205),
            deadline: at(1300),
            received_at: at(1206),
            next_due_at: at(1206),
        },
    )
    .await?;
    {
        let mut conn = pool.acquire().await?;
        assert_eq!(
            check_named_go_reset_in_tx(
                &mut conn,
                owner,
                GO_SUBSCRIPTION,
                account,
                Window::Weekly,
                old_reset,
                at(1210),
            )
            .await?,
            NamedResetCheck::NotReset
        );
    }
    // Неизвестный срок — ручное разбирательство, а не плавающее окно.
    sqlx::query(
        "update quota_episodes set resets_at=null
          where owner_id=$1 and subscription='opencode' and account=$2 and state='active'",
    )
    .bind(owner)
    .bind(account)
    .execute(&pool)
    .await?;
    {
        let mut conn = pool.acquire().await?;
        assert_eq!(
            check_named_go_reset_in_tx(
                &mut conn,
                owner,
                GO_SUBSCRIPTION,
                account,
                Window::Weekly,
                old_reset,
                at(1210),
            )
            .await?,
            NamedResetCheck::Manual
        );
    }
    sqlx::query(
        "update quota_episodes set state='closed', closed_at=$2
          where owner_id=$1 and subscription='opencode' and account=$3 and state='active'",
    )
    .bind(owner)
    .bind(at(1211))
    .bind(account)
    .execute(&pool)
    .await?;
    {
        let mut conn = pool.acquire().await?;
        assert_eq!(
            check_named_go_reset_in_tx(
                &mut conn,
                owner,
                GO_SUBSCRIPTION,
                account,
                Window::Weekly,
                old_reset,
                at(1210),
            )
            .await?,
            NamedResetCheck::Manual
        );
    }
    Ok(())
}

#[tokio::test]
async fn turns_count_distinct_across_harnesses_and_selector_facts_shape_auto_vs_explicit()
-> TestResult {
    let pool = crate::testkit::db().await;
    let (owner, machine) = seed_machine(&pool, "opencode", "owner").await;
    setup_fresh_pair(&pool, owner, machine, "a").await?;
    let pair = QuotaPair::new(GO_SUBSCRIPTION, "a")?;

    // Свежий авторитетный снимок и факты селектора: запас M, счёт с K и явный выбор.
    publish_poll_snapshot(
        &pool,
        &PollSnapshotSpec {
            owner,
            machine,
            account: "a",
            set_source: None,
            started_at: at(100),
            deadline: at(200),
            fetched_at: at(101),
            received_at: at(102),
            next_due_at: at(102),
            // Пятичасовое окно сбрасывается до конца задачи: прогноз не блокирует
            // проверку счёта Авто, которую здесь и нужно отделить от явного выбора.
            resets: [at(1900), at(30000), at(90000)],
            percents: [40, 38, 32],
            statuses: [WindowStatus::Ok; 3],
        },
    )
    .await?;

    let (conv1, turn1) = seed_command(&pool, owner, machine, "opencode").await;
    let (_conv2, turn2) = seed_command(&pool, owner, machine, "pi").await;
    let (conv3, turn3) = seed_command(&pool, owner, machine, "opencode").await;
    register_paid(&pool, owner, conv1, turn1, machine, "opencode", "a", at(1)).await?;
    register_paid(&pool, owner, _conv2, turn2, machine, "pi", "a", at(1)).await?;
    // Запись бесплатного хода в ту же пару.
    let mut tx = crate::db::begin(&pool).await?;
    quota_turns::register_turn_assignment_in_tx(
        &mut tx,
        &TurnRegistration {
            turn_id: turn3,
            owner_id: owner,
            conversation_id: conv3,
            harness: "opencode".into(),
            pair: pair.clone(),
            billing: TurnBilling::Free,
        },
        at(1),
    )
    .await?;
    tx.commit().await?;

    // Повтор регистрации не удваивает ход; завершение первого хода даёт одну границу.
    let mut tx = crate::db::begin(&pool).await?;
    let replay = quota_turns::register_turn_assignment_in_tx(
        &mut tx,
        &TurnRegistration {
            turn_id: turn1,
            owner_id: owner,
            conversation_id: conv1,
            harness: "opencode".into(),
            pair: pair.clone(),
            billing: TurnBilling::Paid,
        },
        at(2),
    )
    .await?;
    assert!(matches!(
        replay,
        quota_turns::TurnRegistrationOutcome::Replayed(_)
    ));
    tx.commit().await?;
    {
        let mut tx = crate::db::begin(&pool).await?;
        let transition =
            quota_turns::mark_turn_transmission_started_in_tx(&mut tx, owner, turn1, at(2)).await?;
        assert!(transition.changed());
        tx.commit().await?;
    }
    {
        let mut tx = crate::db::begin(&pool).await?;
        let completion = quota_turns::complete_turn_in_tx(&mut tx, owner, turn1, at(3)).await?;
        assert!(completion.advanced_completion());
        assert!(completion.pending_refresh());
        tx.commit().await?;
    }
    {
        let mut tx = crate::db::begin(&pool).await?;
        let replay = quota_turns::complete_turn_in_tx(&mut tx, owner, turn1, at(4)).await?;
        assert!(matches!(
            replay,
            quota_turns::TurnCompletion::Replayed { .. }
        ));
        assert!(!replay.advanced_completion());
        tx.commit().await?;
    }
    {
        let mut conn = pool.acquire().await?;
        let workload = quota_turns::turn_workload_in_tx(&mut conn, owner, &pair).await?;
        assert_eq!(workload.active_paid, 1, "turn2 is still active");
        assert_eq!(
            workload.awaiting_reflection_paid, 1,
            "turn1 awaits snapshot"
        );
        assert_eq!(workload.free, 1);
        let seq: i64 = sqlx::query_scalar(
            "select completion_seq from go_usage_poll_state
              where owner_id=$1 and provider='opencode' and account='a'",
        )
        .bind(owner)
        .fetch_one(&mut *conn)
        .await?;
        assert_eq!(seq, 1);
        let other = quota_turns::turn_workload_in_tx(
            &mut conn,
            owner,
            &QuotaPair::new(GO_SUBSCRIPTION, "b")?,
        )
        .await?;
        assert_eq!(other, quota_turns::TurnWorkload::default());
    }

    let request = SelectorFactsRequest {
        owner_id: owner,
        machine_id: machine,
        harness: "opencode",
        account: "a",
        pair: &pair,
        billing: go_selection::BillingEvidence::Paid,
        thresholds: go_selection::EffectiveThresholds {
            five_hour: 50.0,
            weekly: 50.0,
            monthly: 50.0,
        },
        expected_minutes: 60,
        stale_after: StdDuration::from_secs(300),
        turn_cost: go_selection::TurnCost::new(5).expect("valid turn cost"),
        now: at(110),
    };
    let facts = {
        let mut conn = pool.acquire().await?;
        load_selector_account_facts_in_tx(&mut conn, &request).await?
    };
    assert_eq!(
        facts.eligibility,
        go_selection::AccountEligibility::Eligible
    );
    assert_eq!(facts.status, go_selection::AccountStatus::Ready);
    assert!(facts.auto_fresh);
    assert!(!facts.reserve_active);
    assert_eq!(facts.workload.active_paid, 1);
    assert_eq!(facts.workload.awaiting_reflection_paid, 1);
    let headroom = facts.headroom.as_ref().expect("headroom facts");
    assert_eq!(headroom.margin, 10.0);
    assert_eq!(headroom.unobserved, 2);
    assert_eq!(headroom.score, -5.0);
    assert!(!headroom.positive);

    // Авто отказывает по непольному счёту, явный выбор того же входа проходит.
    let account_input = go_selection::AccountInput {
        identity: go_selection::AccountIdentity {
            harness: "opencode".into(),
            model: "opencode-go/deepseek-v4.1-flash".into(),
            account: "a".into(),
        },
        permissions: go_selection::AccountPermissions {
            auto_eligible: true,
            delegates_allowed: true,
            explicit_approval_granted: false,
        },
        eligibility: facts.eligibility,
        hard_access: None,
        thresholds: request.thresholds,
        status: facts.status,
        windows: facts.windows.clone(),
        billing: go_selection::BillingEvidence::Paid,
        free_blocked: facts.free_block.blocked,
        reserve_active: facts.reserve_active,
        parallel: go_selection::ParallelCapacity {
            active: 0,
            limit: None,
        },
        workload: go_selection::Workload {
            active_paid: facts.workload.active_paid,
            awaiting_reflection_paid: facts.workload.awaiting_reflection_paid,
            free: facts.workload.free,
        },
    };
    let input = |intent| go_selection::SelectionInput {
        candidate: go_selection::CandidateIdentity {
            harness: "opencode".into(),
            model: "opencode-go/deepseek-v4.1-flash".into(),
        },
        intent,
        actor: go_selection::Actor::Owner,
        turn_cost: go_selection::TurnCost::new(5).unwrap(),
        general_block: None,
        accounts: std::slice::from_ref(&account_input),
    };
    let auto = go_selection::select(&input(go_selection::AccountIntent::Auto));
    assert_eq!(
        auto.outcome,
        go_selection::SelectionOutcome::NoMatch(go_selection::NoMatchReason::NoPositiveAutoScore),
        "auto decision: {auto:?}; windows: {:?}; facts: {:?}",
        account_input.windows,
        facts
    );
    let explicit = go_selection::select(&input(go_selection::AccountIntent::Explicit("a".into())));
    assert!(matches!(
        explicit.outcome,
        go_selection::SelectionOutcome::Selected(go_selection::SelectedAccount {
            basis: go_selection::SelectionBasis::Explicit,
            ..
        })
    ));
    Ok(())
}

#[tokio::test]
async fn turn_transitions_cancel_uncertain_and_failed_commit_do_not_lose_or_double_accounting()
-> TestResult {
    let pool = crate::testkit::db().await;
    let (owner, machine) = seed_machine(&pool, "opencode", "a").await;
    mark_named_pair(&pool, owner, "a", at(0)).await?;
    let pair = QuotaPair::new(GO_SUBSCRIPTION, "a")?;
    let (conv, turn) = seed_command(&pool, owner, machine, "opencode").await;

    // Отмена до передачи снимает назначение без completion_seq.
    {
        let mut tx = crate::db::begin(&pool).await?;
        quota_turns::register_turn_assignment_in_tx(
            &mut tx,
            &TurnRegistration {
                turn_id: turn,
                owner_id: owner,
                conversation_id: conv,
                harness: "opencode".into(),
                pair: pair.clone(),
                billing: TurnBilling::Paid,
            },
            at(1),
        )
        .await?;
        let cancelled =
            quota_turns::cancel_turn_before_transmission_in_tx(&mut tx, owner, turn, at(2)).await?;
        assert!(cancelled.changed());
        assert_eq!(cancelled.assignment().state, TurnState::Cancelled);
        let completion = quota_turns::complete_turn_in_tx(&mut tx, owner, turn, at(3)).await?;
        assert!(matches!(
            completion,
            quota_turns::TurnCompletion::Cancelled { .. }
        ));
        assert!(!completion.advanced_completion());
        tx.commit().await?;
    }
    // Возможная передача не отменяется, повтор старта не удваивает;
    // неясный ход завершается явным подтверждённым концом один раз.
    let (conv2, turn2) = seed_command(&pool, owner, machine, "opencode").await;
    {
        let mut tx = crate::db::begin(&pool).await?;
        quota_turns::register_turn_assignment_in_tx(
            &mut tx,
            &TurnRegistration {
                turn_id: turn2,
                owner_id: owner,
                conversation_id: conv2,
                harness: "opencode".into(),
                pair: pair.clone(),
                billing: TurnBilling::Paid,
            },
            at(1),
        )
        .await?;
        let uncertain =
            quota_turns::mark_turn_uncertain_in_tx(&mut tx, owner, turn2, at(2)).await?;
        assert!(uncertain.changed());
        assert_eq!(uncertain.assignment().state, TurnState::Uncertain);
        let again =
            quota_turns::mark_turn_transmission_started_in_tx(&mut tx, owner, turn2, at(3)).await?;
        assert!(!again.changed());
        assert_eq!(again.assignment().state, TurnState::Uncertain);
        assert!(
            !quota_turns::cancel_turn_before_transmission_in_tx(&mut tx, owner, turn2, at(4))
                .await?
                .changed()
        );
        tx.commit().await?;
    }
    // Откат завершения не двигает счётчик и оставляет ход в нагрузке.
    {
        let mut tx = crate::db::begin(&pool).await?;
        let completion = quota_turns::complete_turn_in_tx(&mut tx, owner, turn2, at(5)).await?;
        assert!(completion.advanced_completion());
        tx.rollback().await?;
    }
    {
        let mut conn = pool.acquire().await?;
        let workload = quota_turns::turn_workload_in_tx(&mut conn, owner, &pair).await?;
        assert_eq!(workload.active_paid, 1);
        assert_eq!(workload.awaiting_reflection_paid, 0);
        let poll_seq: Option<i64> = sqlx::query_scalar(
            "select completion_seq from go_usage_poll_state
              where owner_id=$1 and provider='opencode' and account='a'",
        )
        .bind(owner)
        .fetch_optional(&mut *conn)
        .await?;
        assert!(poll_seq.unwrap_or(0) == 0);
    }
    let first_seq;
    {
        let mut tx = crate::db::begin(&pool).await?;
        let completion = quota_turns::complete_turn_in_tx(&mut tx, owner, turn2, at(6)).await?;
        match completion {
            quota_turns::TurnCompletion::Completed {
                completion_seq,
                advanced_completion,
                pending_refresh,
                ..
            } => {
                assert!(advanced_completion);
                assert!(pending_refresh);
                first_seq = completion_seq.expect("completion sequence");
            }
            other => panic!("expected completed turn, got {other:?}"),
        }
        tx.commit().await?;
    }
    assert_eq!(first_seq, 1);
    {
        let mut tx = crate::db::begin(&pool).await?;
        let replay = quota_turns::complete_turn_in_tx(&mut tx, owner, turn2, at(7)).await?;
        assert!(matches!(
            replay,
            quota_turns::TurnCompletion::Replayed { .. }
        ));
        tx.commit().await?;
    }
    let state_seq: i64 = sqlx::query_scalar(
        "select completion_seq from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account='a'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        state_seq, 1,
        "replay and failed commit must not double count"
    );
    assert_eq!(
        sqlx::query_scalar::<_, Option<i64>>(
            "select completion_seq from quota_turn_assignments where turn_id=$1",
        )
        .bind(turn)
        .fetch_one(&pool)
        .await?,
        None
    );
    // Чужая именованная пара/тарификация того же хода отклоняется, неизменяемость сохраняется.
    mark_named_pair(&pool, owner, "b", at(0)).await?;
    let mut tx = crate::db::begin(&pool).await?;
    let conflict = quota_turns::register_turn_assignment_in_tx(
        &mut tx,
        &TurnRegistration {
            turn_id: turn2,
            owner_id: owner,
            conversation_id: conv2,
            harness: "opencode".into(),
            pair: QuotaPair::new(GO_SUBSCRIPTION, "b")?,
            billing: TurnBilling::Paid,
        },
        at(8),
    )
    .await;
    assert!(matches!(
        conflict,
        Err(quota_turns::TurnAssignmentError::Conflict)
    ));
    tx.rollback().await?;
    Ok(())
}

struct PollSnapshotSpec<'a> {
    owner: Uuid,
    machine: Uuid,
    account: &'a str,
    set_source: Option<PollSource>,
    started_at: DateTime<Utc>,
    deadline: DateTime<Utc>,
    fetched_at: DateTime<Utc>,
    received_at: DateTime<Utc>,
    next_due_at: DateTime<Utc>,
    resets: [DateTime<Utc>; 3],
    percents: [u32; 3],
    statuses: [WindowStatus; 3],
}

async fn publish_poll_snapshot(
    pool: &PgPool,
    spec: &PollSnapshotSpec<'_>,
) -> Result<go_usage::StartedPoll, Box<dyn std::error::Error + Send + Sync>> {
    if let Some(source_value) = spec.set_source {
        let mut tx = crate::db::begin(pool).await?;
        go_usage::set_poll_source_in_tx(
            &mut tx,
            spec.owner,
            spec.account,
            source_value,
            spec.started_at,
        )
        .await?;
        tx.commit().await?;
    }
    {
        let mut tx = crate::db::begin(pool).await?;
        go_usage::request_poll_in_tx(&mut tx, spec.owner, spec.account, spec.started_at).await?;
        tx.commit().await?;
    }
    let started = {
        let mut tx = crate::db::begin(pool).await?;
        let started = match go_usage::start_poll_in_tx(
            &mut tx,
            &PollStartRequest {
                owner_id: spec.owner,
                account: spec.account.to_owned(),
                connection: connection(spec.machine),
                restore_generation: MACHINE_RESTORE,
                reply_deadline: spec.deadline,
            },
            spec.started_at,
        )
        .await?
        {
            PollStart::Started(started) => started,
            other => panic!("expected started poll, got {other:?}"),
        };
        tx.commit().await?;
        started
    };
    let reply = GoUsagePollResult {
        account: started.request.account.clone(),
        profile_id: started.request.profile_id.to_string(),
        binding_revision: started.request.binding_revision.to_string(),
        attempt: started.request.attempt,
        restore_generation: started.request.restore_generation.to_string(),
        connection_id: started.request.connection_id.to_string(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(spec.fetched_at.timestamp_millis())?,
            rolling: Some(wire_window(
                spec.statuses[0],
                spec.percents[0],
                spec.resets[0],
            )),
            weekly: Some(wire_window(
                spec.statuses[1],
                spec.percents[1],
                spec.resets[1],
            )),
            monthly: Some(wire_window(
                spec.statuses[2],
                spec.percents[2],
                spec.resets[2],
            )),
        }),
        failure: None,
    };
    let mut tx = crate::db::begin(pool).await?;
    let outcome = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: spec.owner,
            connection: connection(spec.machine),
            restore_generation: MACHINE_RESTORE,
            hub_received_at: spec.received_at,
            next_due_at: spec.next_due_at,
        },
        &reply,
    )
    .await?;
    assert!(matches!(outcome, RecordedPollReply::Published { .. }));
    tx.commit().await?;
    Ok(started)
}

struct PollFailureSpec<'a> {
    owner: Uuid,
    machine: Uuid,
    account: &'a str,
    started_at: DateTime<Utc>,
    deadline: DateTime<Utc>,
    received_at: DateTime<Utc>,
    next_due_at: DateTime<Utc>,
}

async fn record_failed_poll(pool: &PgPool, spec: &PollFailureSpec<'_>) -> TestResult {
    {
        let mut tx = crate::db::begin(pool).await?;
        go_usage::request_poll_in_tx(&mut tx, spec.owner, spec.account, spec.started_at).await?;
        tx.commit().await?;
    }
    let started = {
        let mut tx = crate::db::begin(pool).await?;
        let started = match go_usage::start_poll_in_tx(
            &mut tx,
            &PollStartRequest {
                owner_id: spec.owner,
                account: spec.account.to_owned(),
                connection: connection(spec.machine),
                restore_generation: MACHINE_RESTORE,
                reply_deadline: spec.deadline,
            },
            spec.started_at,
        )
        .await?
        {
            PollStart::Started(started) => started,
            other => panic!("expected started poll, got {other:?}"),
        };
        tx.commit().await?;
        started
    };
    let reply = GoUsagePollResult {
        account: started.request.account.clone(),
        profile_id: started.request.profile_id.to_string(),
        binding_revision: started.request.binding_revision.to_string(),
        attempt: started.request.attempt,
        restore_generation: started.request.restore_generation.to_string(),
        connection_id: started.request.connection_id.to_string(),
        success: None,
        failure: Some(GoUsagePollFailure {
            code: GoUsagePollFailureCode::Network as i32,
            retry_after_seconds: None,
        }),
    };
    let mut tx = crate::db::begin(pool).await?;
    let outcome = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: spec.owner,
            connection: connection(spec.machine),
            restore_generation: MACHINE_RESTORE,
            hub_received_at: spec.received_at,
            next_due_at: spec.next_due_at,
        },
        &reply,
    )
    .await?;
    assert!(matches!(outcome, RecordedPollReply::Failed { .. }));
    tx.commit().await?;
    Ok(())
}

async fn confirm_fresh_pair(
    pool: &PgPool,
    owner: Uuid,
    _machine: Uuid,
    account: &str,
    confirmation: &FreshPairConfirmation,
    now: DateTime<Utc>,
) -> Result<ConversionOutcome, QuotaLifecycleError> {
    let pair = QuotaPair::new(GO_SUBSCRIPTION, account)
        .map_err(|_| QuotaLifecycleError::Invalid("pair"))?;
    let mut tx = crate::db::begin(pool)
        .await
        .map_err(QuotaLifecycleError::Db)?;
    let outcome = confirm_fresh_named_pair_in_tx(&mut tx, owner, &pair, confirmation, now).await?;
    tx.commit().await.map_err(QuotaLifecycleError::Db)?;
    Ok(outcome)
}

async fn setup_fresh_pair(pool: &PgPool, owner: Uuid, machine: Uuid, account: &str) -> TestResult {
    publish_poll_snapshot(
        pool,
        &PollSnapshotSpec {
            owner,
            machine,
            account,
            set_source: Some(source(machine)),
            started_at: at(0),
            deadline: at(60),
            fetched_at: at(1),
            received_at: at(2),
            next_due_at: at(2),
            resets: [at(10_000), at(300_000), at(1_000_000)],
            percents: [30, 40, 20],
            statuses: [WindowStatus::Ok; 3],
        },
    )
    .await?;
    let confirmation = FreshPairConfirmation {
        confirmation_id: Uuid::now_v7(),
        polling_machine_id: machine,
    };
    assert_eq!(
        confirm_fresh_pair(pool, owner, machine, account, &confirmation, at(4)).await?,
        ConversionOutcome::Confirmed {
            copied_free_blocks: 0
        }
    );
    Ok(())
}

async fn load_facts_at(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    billing: go_selection::BillingEvidence,
    now: DateTime<Utc>,
) -> Result<SelectorAccountFacts, QuotaLifecycleError> {
    let pair = QuotaPair::new(GO_SUBSCRIPTION, account)
        .map_err(|_| QuotaLifecycleError::Invalid("pair"))?;
    let request = SelectorFactsRequest {
        owner_id: owner,
        machine_id: machine,
        harness: "opencode",
        account,
        pair: &pair,
        billing,
        thresholds: go_selection::EffectiveThresholds {
            five_hour: 50.0,
            weekly: 50.0,
            monthly: 50.0,
        },
        expected_minutes: 60,
        stale_after: StdDuration::from_secs(300),
        turn_cost: go_selection::TurnCost::new(5)
            .map_err(|_| QuotaLifecycleError::Invalid("turn cost"))?,
        now,
    };
    let mut conn = pool.acquire().await.map_err(QuotaLifecycleError::Db)?;
    load_selector_account_facts_in_tx(&mut conn, &request).await
}

fn auto_selection_outcome(
    facts: &SelectorAccountFacts,
    billing: go_selection::BillingEvidence,
) -> go_selection::SelectionOutcome {
    let account_input = go_selection::AccountInput {
        identity: go_selection::AccountIdentity {
            harness: "opencode".into(),
            model: "opencode-go/deepseek-v4.1-flash".into(),
            account: facts.pair.account.clone(),
        },
        permissions: go_selection::AccountPermissions {
            auto_eligible: true,
            delegates_allowed: true,
            explicit_approval_granted: false,
        },
        eligibility: facts.eligibility,
        hard_access: None,
        thresholds: go_selection::EffectiveThresholds {
            five_hour: 50.0,
            weekly: 50.0,
            monthly: 50.0,
        },
        status: facts.status,
        windows: facts.windows.clone(),
        billing,
        free_blocked: facts.free_block.blocked,
        reserve_active: facts.reserve_active,
        parallel: go_selection::ParallelCapacity {
            active: 0,
            limit: None,
        },
        workload: go_selection::Workload {
            active_paid: facts.workload.active_paid,
            awaiting_reflection_paid: facts.workload.awaiting_reflection_paid,
            free: facts.workload.free,
        },
    };
    go_selection::select(&go_selection::SelectionInput {
        candidate: go_selection::CandidateIdentity {
            harness: "opencode".into(),
            model: "opencode-go/deepseek-v4.1-flash".into(),
        },
        intent: go_selection::AccountIntent::Auto,
        actor: go_selection::Actor::Owner,
        turn_cost: go_selection::TurnCost::new(5).unwrap(),
        general_block: None,
        accounts: std::slice::from_ref(&account_input),
    })
    .outcome
}

#[tokio::test]
async fn fresh_named_pair_b_registers_without_legacy_scope_and_keeps_legacy_owner() -> TestResult {
    let pool = crate::testkit::db().await;
    let (owner, machine) = seed_machine(&pool, "opencode", "owner").await;
    let legacy_reset = at(13 * 3600);
    {
        let mut tx = crate::db::begin(&pool).await?;
        free_tier::record_in_tx(
            &mut tx,
            machine,
            "opencode",
            "opencode/free-model",
            Some(legacy_reset),
            at(1),
        )
        .await?;
        tx.commit().await?;
    }
    publish_poll_snapshot(
        &pool,
        &PollSnapshotSpec {
            owner,
            machine,
            account: "b",
            set_source: Some(source(machine)),
            started_at: at(0),
            deadline: at(60),
            fetched_at: at(1),
            received_at: at(2),
            next_due_at: at(2),
            resets: [at(10_000), at(300_000), at(1_000_000)],
            percents: [30, 40, 20],
            statuses: [WindowStatus::Ok; 3],
        },
    )
    .await?;
    let pair_b = QuotaPair::new(GO_SUBSCRIPTION, "b")?;
    let confirmation = FreshPairConfirmation {
        confirmation_id: Uuid::now_v7(),
        polling_machine_id: machine,
    };
    assert_eq!(
        confirm_fresh_pair(&pool, owner, machine, "b", &confirmation, at(10)).await?,
        ConversionOutcome::Confirmed {
            copied_free_blocks: 0
        }
    );
    let mut conn = pool.acquire().await?;
    assert_eq!(
        pair_source_mode_in_tx(&mut conn, owner, GO_SUBSCRIPTION, "b").await?,
        PairSourceMode::Named
    );
    assert_eq!(
        pair_source_mode_in_tx(&mut conn, owner, GO_SUBSCRIPTION, "owner").await?,
        PairSourceMode::Legacy
    );
    let origin: String = sqlx::query_scalar(
        "select origin from quota_pair_lifecycle
          where owner_id=$1 and provider='opencode' and account='b'",
    )
    .bind(owner)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(origin, "fresh");
    let mapped: i64 = sqlx::query_scalar(
        "select count(*) from quota_pair_legacy_scopes
          where owner_id=$1 and provider='opencode' and account='b'",
    )
    .bind(owner)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(mapped, 0, "fresh pair must not claim a legacy scope");
    let replay = sqlx::query_scalar::<_, String>(
        "select origin from quota_pair_lifecycle where owner_id=$1 and account='b'",
    )
    .bind(owner)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(replay, "fresh");
    drop(conn);
    assert_eq!(
        confirm_fresh_pair(&pool, owner, machine, "b", &confirmation, at(11)).await?,
        ConversionOutcome::Replayed
    );
    let other = FreshPairConfirmation {
        confirmation_id: Uuid::now_v7(),
        polling_machine_id: machine,
    };
    assert!(matches!(
        confirm_fresh_pair(&pool, owner, machine, "b", &other, at(11)).await,
        Err(QuotaLifecycleError::Conflict(_))
    ));
    let owner_confirmation = FreshPairConfirmation {
        confirmation_id: Uuid::now_v7(),
        polling_machine_id: machine,
    };
    assert!(matches!(
        confirm_fresh_pair(&pool, owner, machine, "owner", &owner_confirmation, at(11)).await,
        Err(QuotaLifecycleError::Conflict(_))
    ));

    // Старый вход owner продолжает писать показания и держит свою legacy-область.
    {
        let mut tx = crate::db::begin(&pool).await?;
        let recorded = crate::limits::record_observation_in_tx(
            &mut tx,
            owner,
            &Observation {
                provider: GO_SUBSCRIPTION.into(),
                account: "owner".into(),
                window: Window::FiveHour,
                used_permille: 700,
                resets_at: Some(at(4 * 3600)),
                observed_at: at(9),
                source: ObservationSource::Poll,
                data_confidence: DataConfidence::Exact,
                machine_id: machine,
                execution_id: None,
            },
            at(10),
            &LimitsConfig::default(),
            Uuid::now_v7(),
        )
        .await?;
        assert!(!recorded.stale);
        tx.commit().await?;
    }
    let owner_used: Option<i32> = sqlx::query_scalar(
        "select five_hour_used_permille from provider_limits
          where provider='opencode' and account='owner'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(owner_used, Some(700));

    // После fresh B старый канал B отбрасывается, а его legacy-запрет не переносится.
    let history_before: i64 = sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider='opencode' and account='b'",
    )
    .fetch_one(&pool)
    .await?;
    {
        let mut tx = crate::db::begin(&pool).await?;
        let recorded = crate::limits::record_observation_in_tx(
            &mut tx,
            owner,
            &Observation {
                provider: GO_SUBSCRIPTION.into(),
                account: "b".into(),
                window: Window::FiveHour,
                used_permille: 100,
                resets_at: Some(at(5 * 3600)),
                observed_at: at(11),
                source: ObservationSource::Poll,
                data_confidence: DataConfidence::Exact,
                machine_id: machine,
                execution_id: None,
            },
            at(11),
            &LimitsConfig::default(),
            Uuid::now_v7(),
        )
        .await?;
        assert!(recorded.stale);
        tx.commit().await?;
    }
    let projected_b: Option<i32> = sqlx::query_scalar(
        "select five_hour_used_permille from provider_limits
          where provider='opencode' and account='b'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(projected_b, Some(300));
    let history_after: i64 = sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider='opencode' and account='b'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(history_after, history_before);
    let mut conn = pool.acquire().await?;
    let free_block = named_pair_free_block_facts_in_tx(
        &mut conn,
        owner,
        machine,
        "opencode",
        GO_SUBSCRIPTION,
        "b",
        at(10),
    )
    .await?;
    assert!(!free_block.blocked && !free_block.ambiguous_legacy);
    let legacy_still = free_tier::active_in_tx(&mut conn, machine, at(10)).await?;
    assert_eq!(legacy_still.len(), 1);
    let _ = pair_b;
    Ok(())
}

#[tokio::test]
async fn strict_current_snapshot_guards_rotation_failure_expiry_age_and_pending_demand()
-> TestResult {
    let pool = crate::testkit::db().await;
    let (owner, machine) = seed_machine(&pool, "opencode", "owner").await;

    // Поворот источника до нового опроса: старый низкий снимок не годится даже без попытки.
    setup_fresh_pair(&pool, owner, machine, "rot").await?;
    let rotated = PollSource {
        machine_id: machine,
        profile_id: Uuid::now_v7(),
        binding_revision: Uuid::now_v7(),
    };
    {
        let mut tx = crate::db::begin(&pool).await?;
        go_usage::set_poll_source_in_tx(&mut tx, owner, "rot", rotated, at(5)).await?;
        tx.commit().await?;
    }
    let facts = load_facts_at(
        &pool,
        owner,
        machine,
        "rot",
        go_selection::BillingEvidence::Paid,
        at(6),
    )
    .await?;
    assert!(!facts.snapshot_current);
    assert!(!facts.auto_fresh);
    assert_eq!(
        facts.eligibility,
        go_selection::AccountEligibility::Unavailable
    );
    assert_eq!(facts.eligibility_reason, Some("snapshot_source_mismatch"));
    assert!(facts.windows.five_hour.is_none());
    assert!(facts.last_success_snapshot.is_some());
    assert!(matches!(
        auto_selection_outcome(&facts, go_selection::BillingEvidence::Paid),
        go_selection::SelectionOutcome::NoMatch(_)
    ));
    // Новый успешный опрос новой версии возвращает свежесть.
    publish_poll_snapshot(
        &pool,
        &PollSnapshotSpec {
            owner,
            machine,
            account: "rot",
            set_source: None,
            started_at: at(7),
            deadline: at(100),
            fetched_at: at(8),
            received_at: at(9),
            next_due_at: at(9),
            resets: [at(10_000), at(300_000), at(1_000_000)],
            percents: [20, 30, 25],
            statuses: [WindowStatus::Ok; 3],
        },
    )
    .await?;
    let facts = load_facts_at(
        &pool,
        owner,
        machine,
        "rot",
        go_selection::BillingEvidence::Paid,
        at(10),
    )
    .await?;
    assert!(facts.snapshot_current && facts.auto_fresh);
    assert_eq!(
        facts.eligibility,
        go_selection::AccountEligibility::Eligible
    );
    assert_eq!(
        facts
            .last_success_snapshot
            .as_ref()
            .map(|snapshot| snapshot.rolling.percent),
        Some(20)
    );
    // Поворот после начатой попытки (без ответа) тоже отсекает старый снимок.
    {
        let mut tx = crate::db::begin(&pool).await?;
        go_usage::request_poll_in_tx(&mut tx, owner, "rot", at(11)).await?;
        tx.commit().await?;
        let mut tx = crate::db::begin(&pool).await?;
        assert!(matches!(
            go_usage::start_poll_in_tx(
                &mut tx,
                &PollStartRequest {
                    owner_id: owner,
                    account: "rot".into(),
                    connection: connection(machine),
                    restore_generation: MACHINE_RESTORE,
                    reply_deadline: at(60),
                },
                at(11),
            )
            .await?,
            PollStart::Started(_)
        ));
        tx.commit().await?;
        let mut tx = crate::db::begin(&pool).await?;
        go_usage::set_poll_source_in_tx(
            &mut tx,
            owner,
            "rot",
            PollSource {
                machine_id: machine,
                profile_id: Uuid::now_v7(),
                binding_revision: Uuid::now_v7(),
            },
            at(12),
        )
        .await?;
        tx.commit().await?;
    }
    let facts = load_facts_at(
        &pool,
        owner,
        machine,
        "rot",
        go_selection::BillingEvidence::Paid,
        at(13),
    )
    .await?;
    assert!(!facts.snapshot_current && !facts.auto_fresh);
    assert_eq!(
        facts.eligibility,
        go_selection::AccountEligibility::Unavailable
    );

    // Смена ревизии на той же машине.
    setup_fresh_pair(&pool, owner, machine, "rev").await?;
    {
        let mut tx = crate::db::begin(&pool).await?;
        go_usage::set_poll_source_in_tx(
            &mut tx,
            owner,
            "rev",
            PollSource {
                machine_id: machine,
                profile_id: MACHINE_PROFILE,
                binding_revision: Uuid::now_v7(),
            },
            at(5),
        )
        .await?;
        tx.commit().await?;
    }
    let facts = load_facts_at(
        &pool,
        owner,
        machine,
        "rev",
        go_selection::BillingEvidence::Paid,
        at(6),
    )
    .await?;
    assert!(!facts.snapshot_current);
    assert_eq!(
        facts.eligibility,
        go_selection::AccountEligibility::Unavailable
    );
    assert_eq!(facts.eligibility_reason, Some("snapshot_source_mismatch"));

    // Последующая ошибка опроса поверх успешного низкого снимка.
    setup_fresh_pair(&pool, owner, machine, "fail").await?;
    record_failed_poll(
        &pool,
        &PollFailureSpec {
            owner,
            machine,
            account: "fail",
            started_at: at(3),
            deadline: at(60),
            received_at: at(4),
            next_due_at: at(4),
        },
    )
    .await?;
    let facts = load_facts_at(
        &pool,
        owner,
        machine,
        "fail",
        go_selection::BillingEvidence::Paid,
        at(5),
    )
    .await?;
    assert!(!facts.snapshot_current && !facts.auto_fresh);
    assert_eq!(facts.status, go_selection::AccountStatus::Error);
    assert!(facts.windows.five_hour.is_none());
    assert!(facts.last_success_snapshot.is_some());
    assert!(matches!(
        auto_selection_outcome(&facts, go_selection::BillingEvidence::Paid),
        go_selection::SelectionOutcome::NoMatch(_)
    ));

    // Ожидающий опрос (pending_refresh) не считается ошибкой.
    setup_fresh_pair(&pool, owner, machine, "pend").await?;
    {
        let mut tx = crate::db::begin(&pool).await?;
        go_usage::request_poll_in_tx(&mut tx, owner, "pend", at(5)).await?;
        tx.commit().await?;
    }
    let facts = load_facts_at(
        &pool,
        owner,
        machine,
        "pend",
        go_selection::BillingEvidence::Paid,
        at(6),
    )
    .await?;
    assert!(facts.snapshot_current && facts.auto_fresh);
    assert_eq!(
        facts.eligibility,
        go_selection::AccountEligibility::Eligible
    );
    assert!(facts.windows.five_hour.is_some());
    assert!(matches!(
        auto_selection_outcome(&facts, go_selection::BillingEvidence::Paid),
        go_selection::SelectionOutcome::Selected(_)
    ));

    // Окно уже сброшено при малом возрасте снимка: низкое значение не годится.
    publish_poll_snapshot(
        &pool,
        &PollSnapshotSpec {
            owner,
            machine,
            account: "exp",
            set_source: Some(source(machine)),
            started_at: at(0),
            deadline: at(60),
            fetched_at: at(1),
            received_at: at(2),
            next_due_at: at(2),
            resets: [at(4), at(300_000), at(1_000_000)],
            percents: [10, 20, 15],
            statuses: [WindowStatus::Ok; 3],
        },
    )
    .await?;
    let exp_confirmation = FreshPairConfirmation {
        confirmation_id: Uuid::now_v7(),
        polling_machine_id: machine,
    };
    assert_eq!(
        confirm_fresh_pair(&pool, owner, machine, "exp", &exp_confirmation, at(3)).await?,
        ConversionOutcome::Confirmed {
            copied_free_blocks: 0
        }
    );
    let facts = load_facts_at(
        &pool,
        owner,
        machine,
        "exp",
        go_selection::BillingEvidence::Paid,
        at(5),
    )
    .await?;
    assert!(!facts.snapshot_current && !facts.auto_fresh);
    assert!(facts.windows.five_hour.is_none());
    assert!(facts.last_success_snapshot.is_some());
    assert!(matches!(
        auto_selection_outcome(&facts, go_selection::BillingEvidence::Paid),
        go_selection::SelectionOutcome::NoMatch(_)
    ));

    // Старый возраст при низком расходе тоже не свежесть.
    setup_fresh_pair(&pool, owner, machine, "stale").await?;
    let facts = load_facts_at(
        &pool,
        owner,
        machine,
        "stale",
        go_selection::BillingEvidence::Paid,
        at(400),
    )
    .await?;
    assert!(!facts.snapshot_current && !facts.auto_fresh);
    assert!(facts.windows.five_hour.is_none());
    assert!(matches!(
        auto_selection_outcome(&facts, go_selection::BillingEvidence::Paid),
        go_selection::SelectionOutcome::NoMatch(_)
    ));
    Ok(())
}

#[tokio::test]
async fn active_paid_refusal_dominates_until_proven_reset_and_free_is_independent() -> TestResult {
    let pool = crate::testkit::db().await;
    let (owner, machine) = seed_machine(&pool, "opencode", "owner").await;
    setup_fresh_pair(&pool, owner, machine, "hold").await?;
    let old_reset = at(1000);
    sqlx::query(
        "insert into quota_episodes
           (id,owner_id,subscription,account,kind,window_kind,resets_at,config_generation,
            state,opened_at,last_refusal_at)
         values($1,$2,'opencode','hold','quota','weekly',$3,0,'active',$4,$5)",
    )
    .bind(Uuid::now_v7())
    .bind(owner)
    .bind(old_reset)
    .bind(at(5))
    .bind(at(10))
    .execute(&pool)
    .await?;
    // Низкий свежий снимок до старого срока сброса не доказывает сброс.
    publish_poll_snapshot(
        &pool,
        &PollSnapshotSpec {
            owner,
            machine,
            account: "hold",
            set_source: None,
            started_at: at(30),
            deadline: at(100),
            fetched_at: at(31),
            received_at: at(32),
            next_due_at: at(32),
            resets: [at(4_000), at(5_000), at(200_000)],
            percents: [10, 15, 20],
            statuses: [WindowStatus::Ok; 3],
        },
    )
    .await?;
    let paid = load_facts_at(
        &pool,
        owner,
        machine,
        "hold",
        go_selection::BillingEvidence::Paid,
        at(40),
    )
    .await?;
    assert!(paid.paid_hard_hold);
    assert_eq!(
        paid.eligibility,
        go_selection::AccountEligibility::Unavailable
    );
    assert_eq!(paid.eligibility_reason, Some("paid_hard_hold"));
    assert!(paid.last_success_snapshot.is_some());
    assert!(matches!(
        auto_selection_outcome(&paid, go_selection::BillingEvidence::Paid),
        go_selection::SelectionOutcome::NoMatch(_)
    ));
    let free = load_facts_at(
        &pool,
        owner,
        machine,
        "hold",
        go_selection::BillingEvidence::Free,
        at(40),
    )
    .await?;
    assert_eq!(free.eligibility, go_selection::AccountEligibility::Eligible);
    assert!(matches!(
        auto_selection_outcome(&free, go_selection::BillingEvidence::Free),
        go_selection::SelectionOutcome::Selected(_)
    ));
    // Полный успешный снимок после старого срока с новым окном снимает запрет.
    publish_poll_snapshot(
        &pool,
        &PollSnapshotSpec {
            owner,
            machine,
            account: "hold",
            set_source: None,
            started_at: at(1050),
            deadline: at(1200),
            fetched_at: at(1051),
            received_at: at(1052),
            next_due_at: at(1052),
            resets: [at(5_000), at(9_000), at(200_000)],
            percents: [10, 15, 20],
            statuses: [WindowStatus::Ok; 3],
        },
    )
    .await?;
    let paid = load_facts_at(
        &pool,
        owner,
        machine,
        "hold",
        go_selection::BillingEvidence::Paid,
        at(1060),
    )
    .await?;
    assert!(!paid.paid_hard_hold);
    assert_eq!(paid.eligibility, go_selection::AccountEligibility::Eligible);
    assert!(paid.snapshot_current && paid.auto_fresh);
    assert!(matches!(
        auto_selection_outcome(&paid, go_selection::BillingEvidence::Paid),
        go_selection::SelectionOutcome::Selected(_)
    ));
    // Неизвестный срок отказа не угадывается.
    sqlx::query(
        "update quota_episodes set resets_at=null
          where owner_id=$1 and subscription='opencode' and account='hold'
            and kind='quota' and window_kind='weekly' and state='active'",
    )
    .bind(owner)
    .execute(&pool)
    .await?;
    let paid = load_facts_at(
        &pool,
        owner,
        machine,
        "hold",
        go_selection::BillingEvidence::Paid,
        at(1060),
    )
    .await?;
    assert!(paid.paid_hard_hold);
    assert_eq!(
        paid.eligibility,
        go_selection::AccountEligibility::Unavailable
    );
    // Активное удержание очереди тоже жёсткая блокировка.
    sqlx::query(
        "update quota_episodes set resets_at=$2
          where owner_id=$1 and subscription='opencode' and account='hold'
            and kind='quota' and window_kind='weekly' and state='active'",
    )
    .bind(owner)
    .bind(old_reset)
    .execute(&pool)
    .await?;
    let conversation = Uuid::now_v7();
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,model,workdir,title)
         values($1,$2,$3,'opencode','opencode-go/deepseek-v4.1-flash','/tmp/w','hold')",
    )
    .bind(conversation)
    .bind(owner)
    .bind(machine)
    .execute(&pool)
    .await?;
    let holds = serde_json::to_string(&vec![crate::model::HoldReason::QuotaExhausted {
        provider: "opencode".into(),
        account: "hold".into(),
        window: "five_hour".into(),
        wake_at: at(5_000),
        unmetered: false,
    }])?;
    sqlx::query("insert into queue_state(conversation_id,hold_reasons) values($1,$2::jsonb)")
        .bind(conversation)
        .bind(holds)
        .execute(&pool)
        .await?;
    let paid = load_facts_at(
        &pool,
        owner,
        machine,
        "hold",
        go_selection::BillingEvidence::Paid,
        at(1060),
    )
    .await?;
    assert!(paid.paid_hard_hold);
    assert_eq!(
        paid.eligibility,
        go_selection::AccountEligibility::Unavailable
    );
    let free = load_facts_at(
        &pool,
        owner,
        machine,
        "hold",
        go_selection::BillingEvidence::Free,
        at(1060),
    )
    .await?;
    assert_eq!(free.eligibility, go_selection::AccountEligibility::Eligible);
    Ok(())
}

#[tokio::test]
async fn named_wake_path_never_uses_legacy_clock_or_poll_and_requires_current_proof() -> TestResult
{
    let pool = crate::testkit::db().await;
    let (owner, machine) = seed_machine(&pool, "opencode", "owner").await;
    setup_fresh_pair(&pool, owner, machine, "wake").await?;
    let old_reset = at(100);
    sqlx::query(
        "insert into quota_episodes
           (id,owner_id,subscription,account,kind,window_kind,resets_at,config_generation,
            state,opened_at,last_refusal_at)
         values($1,$2,'opencode','wake','quota','five_hour',$3,0,'active',$4,$5)",
    )
    .bind(Uuid::now_v7())
    .bind(owner)
    .bind(old_reset)
    .bind(at(5))
    .bind(at(10))
    .execute(&pool)
    .await?;
    let conversation = Uuid::now_v7();
    sqlx::query(
        "insert into conversations
           (id,owner_id,machine_id,harness,model,workdir,title,crunch_enabled,resume_pending)
         values($1,$2,$3,'opencode','opencode-go/deepseek-v4.1-flash','/tmp/w','wake',true,true)",
    )
    .bind(conversation)
    .bind(owner)
    .bind(machine)
    .execute(&pool)
    .await?;
    let holds = serde_json::to_string(&vec![crate::model::HoldReason::QuotaExhausted {
        provider: "opencode".into(),
        account: "wake".into(),
        window: "five_hour".into(),
        wake_at: old_reset,
        unmetered: false,
    }])?;
    sqlx::query("insert into queue_state(conversation_id,hold_reasons) values($1,$2::jsonb)")
        .bind(conversation)
        .bind(holds)
        .execute(&pool)
        .await?;
    let job_id = Uuid::now_v7();
    let payload = serde_json::json!({
        "provider": "opencode",
        "account": "wake",
        "window": "five_hour",
        "hold_key": "quota:opencode@wake:five_hour",
        "resets_at": old_reset.to_rfc3339(),
    });
    sqlx::query(
        "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload)
         values($1,'wake',$2,$3,$4,$5)",
    )
    .bind(job_id)
    .bind(owner)
    .bind(conversation)
    .bind(at(120))
    .bind(&payload)
    .execute(&pool)
    .await?;
    // Ловушка старого канала: точное низкое показание provider_limits не должно
    // подменить проверку именованной пары.
    sqlx::query(
        "update provider_limits
            set five_hour_used_permille=100, five_hour_resets_at=$1,
                five_hour_observed_at=$2, weekly_used_permille=100,
                weekly_resets_at=$1, weekly_observed_at=$2, data_confidence='exact'
          where provider='opencode' and account='wake'",
    )
    .bind(at(5000))
    .bind(at(1100))
    .execute(&pool)
    .await?;
    let config = LimitsConfig {
        unverified_wake_after: StdDuration::from_secs(1),
        ..LimitsConfig::default()
    };
    let job = crate::scheduler::ClaimedJob {
        id: job_id,
        kind: crate::scheduler::JobKind::Wake,
        owner_id: owner,
        conversation_id: Some(conversation),
        run_at: at(120),
        payload: payload.clone(),
        attempts: 0,
    };
    let mut tx = crate::db::begin(&pool).await?;
    let invalid =
        crate::crunch::handle_wake_in_tx(&mut tx, &job, &config, at(1500), Uuid::now_v7()).await?;
    tx.commit().await?;
    assert!(
        matches!(
            invalid,
            crate::crunch::JobOutcome::Retry { poll: false, .. }
        ),
        "named hold must retry without legacy poll or clock release: {invalid:?}"
    );
    let holds_after: serde_json::Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert_eq!(holds_after.as_array().map(Vec::len), Some(1));
    let wake_inputs: i64 = sqlx::query_scalar(
        "select count(*) from inputs where conversation_id=$1 and idempotency_key like 'wake:%'",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(wake_inputs, 0);

    // Новый полный снимок после срока отказа и сброса разрешает пробуждение.
    publish_poll_snapshot(
        &pool,
        &PollSnapshotSpec {
            owner,
            machine,
            account: "wake",
            set_source: None,
            started_at: at(1510),
            deadline: at(1800),
            fetched_at: at(1511),
            received_at: at(1512),
            next_due_at: at(1512),
            resets: [at(5_000), at(90_000), at(2_000_000)],
            percents: [10, 15, 20],
            statuses: [WindowStatus::Ok; 3],
        },
    )
    .await?;
    let mut tx = crate::db::begin(&pool).await?;
    let valid =
        crate::crunch::handle_wake_in_tx(&mut tx, &job, &config, at(1800), Uuid::now_v7()).await?;
    tx.commit().await?;
    assert!(
        !matches!(valid, crate::crunch::JobOutcome::Retry { .. }),
        "valid named proof must not retry or release by clock: {valid:?}"
    );
    let holds_after: serde_json::Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(conversation)
            .fetch_one(&pool)
            .await?;
    assert_eq!(holds_after.as_array().map(Vec::len), Some(0));
    Ok(())
}
