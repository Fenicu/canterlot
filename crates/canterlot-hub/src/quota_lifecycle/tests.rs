use super::*;

use canterlot_proto::worker::v1::{
    GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoSourceDeclaration, GoSourceState,
    GoUsagePollFailure, GoUsagePollFailureCode, GoUsagePollResult, GoUsagePollSuccess,
    GoUsagePollWindow, GoUsageWindowStatus, InputAccepted, InputRejected, JournalOpened,
    JournalRecord, JournalRecords, LimitObservation, LimitReached, LimitWindow, RecordBody, RunEnd,
    RunFinished, record_body::Body,
};
use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;
use std::collections::BTreeMap;
use std::time::Duration as StdDuration;

use crate::config::{LimitsConfig, PriceConfig};
use crate::delivery::ContentBlock;
use crate::delivery::dispatch::{DispatchOutcome, GateInputs};
use crate::free_tier;
use crate::go_declarations::{self, DeclarationOutcome};
use crate::go_named::{self, AuthorizedGoChoice, GoPricing};
use crate::go_policy::PolicyNamedAuthority;
use crate::go_usage::{
    self, AuthenticatedConnection, PollReplyTrust, PollSource, PollStart, PollStartRequest,
    RecordedPollReply,
};
use crate::ingest::{Ingest, IngestOutcome, JournalKind};
use crate::limits::{DataConfidence, Observation, ObservationSource};
use crate::pricing::PriceBook;
use crate::quota_turns::{self, TurnBilling, TurnRegistration, TurnState};
use crate::session_tools::go_selection;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
type ValueResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type EpisodeTimes = (Option<DateTime<Utc>>, Option<DateTime<Utc>>);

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
        expected: None,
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
        expected: None,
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
        historical_paid: 0,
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
        bypass_soft_threshold: false,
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
    publish_poll_snapshot_with_restore(pool, spec, MACHINE_RESTORE).await
}

async fn publish_poll_snapshot_with_restore(
    pool: &PgPool,
    spec: &PollSnapshotSpec<'_>,
    restore_generation: Uuid,
) -> ValueResult<go_usage::StartedPoll> {
    let started = start_poll_snapshot(pool, spec, restore_generation).await?;
    record_poll_snapshot(pool, spec, restore_generation, &started).await?;
    Ok(started)
}

async fn start_poll_snapshot(
    pool: &PgPool,
    spec: &PollSnapshotSpec<'_>,
    restore_generation: Uuid,
) -> ValueResult<go_usage::StartedPoll> {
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
                restore_generation,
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
    Ok(started)
}

async fn record_poll_snapshot(
    pool: &PgPool,
    spec: &PollSnapshotSpec<'_>,
    restore_generation: Uuid,
    started: &go_usage::StartedPoll,
) -> TestResult {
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
            restore_generation,
            hub_received_at: spec.received_at,
            next_due_at: spec.next_due_at,
        },
        &reply,
    )
    .await?;
    assert!(matches!(outcome, RecordedPollReply::Published { .. }));
    tx.commit().await?;
    Ok(())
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
        expected: None,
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
        historical_paid: 0,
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
        bypass_soft_threshold: false,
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
        expected: None,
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
        expected: None,
    };
    assert!(matches!(
        confirm_fresh_pair(&pool, owner, machine, "b", &other, at(11)).await,
        Err(QuotaLifecycleError::Conflict(_))
    ));
    let owner_confirmation = FreshPairConfirmation {
        confirmation_id: Uuid::now_v7(),
        polling_machine_id: machine,
        expected: None,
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
        expected: None,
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
    record_failed_poll(
        &pool,
        &PollFailureSpec {
            owner,
            machine,
            account: "wake",
            started_at: at(1400),
            deadline: at(1600),
            received_at: at(1401),
            next_due_at: at(1600),
        },
    )
    .await?;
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
    let wake_state: (bool, Option<DateTime<Utc>>) = sqlx::query_as(
        "select pending_refresh,next_due_at from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account='wake'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert!(
        wake_state.0,
        "named wake retry coalesces direct poll demand"
    );
    assert_eq!(
        wake_state.1,
        Some(at(1600)),
        "wake retry must not override backoff/Retry-After deadline"
    );
    {
        let mut tx = crate::db::begin(&pool).await?;
        let early = crate::go_usage::start_poll_in_tx(
            &mut tx,
            &PollStartRequest {
                owner_id: owner,
                account: "wake".into(),
                connection: connection(machine),
                restore_generation: MACHINE_RESTORE,
                reply_deadline: at(1510),
            },
            at(1500),
        )
        .await?;
        tx.rollback().await?;
        assert_eq!(early, PollStart::NotDue);
    }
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
            started_at: at(1700),
            deadline: at(1900),
            fetched_at: at(1701),
            received_at: at(1702),
            next_due_at: at(1702),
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

fn millis(at: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(at.timestamp_millis()).expect("millisecond timestamp")
}

async fn seed_ingest_machine(pool: &PgPool, harness: &str, account: &str) -> (Uuid, Uuid) {
    let (owner, machine) = seed_machine(pool, harness, account).await;
    use sha2::{Digest, Sha256};
    sqlx::query("insert into machine_credentials(machine_id,token_sha256) values($1,$2)")
        .bind(machine)
        .bind(Sha256::digest(machine.as_bytes()).as_slice())
        .execute(pool)
        .await
        .unwrap();
    (owner, machine)
}

async fn setup_fresh_pair_at(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    base: DateTime<Utc>,
) -> TestResult {
    publish_poll_snapshot(
        pool,
        &PollSnapshotSpec {
            owner,
            machine,
            account,
            set_source: Some(source(machine)),
            started_at: base,
            deadline: base + Duration::seconds(60),
            fetched_at: base + Duration::seconds(1),
            received_at: base + Duration::seconds(2),
            next_due_at: base + Duration::seconds(2),
            resets: [
                base + Duration::seconds(10_000),
                base + Duration::seconds(300_000),
                base + Duration::seconds(1_000_000),
            ],
            percents: [30, 40, 20],
            statuses: [WindowStatus::Ok; 3],
        },
    )
    .await?;
    let confirmation = FreshPairConfirmation {
        confirmation_id: Uuid::now_v7(),
        polling_machine_id: machine,
        expected: None,
    };
    assert_eq!(
        confirm_fresh_pair(
            pool,
            owner,
            machine,
            account,
            &confirmation,
            base + Duration::seconds(4)
        )
        .await?,
        ConversionOutcome::Confirmed {
            copied_free_blocks: 0
        }
    );
    Ok(())
}

struct NamedTurnSeed {
    conversation: Uuid,
    execution: Uuid,
    command: Uuid,
    generation: i64,
}

#[allow(clippy::too_many_arguments)]
async fn seed_named_turn(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    harness: &str,
    account: &str,
    model: &str,
    billing: TurnBilling,
    dispatch_model: Option<&str>,
) -> ValueResult<NamedTurnSeed> {
    let conversation = Uuid::now_v7();
    let execution = Uuid::now_v7();
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,model,workdir,title,crunch_enabled)
         values($1,$2,$3,$4,$5,'/tmp/w','named',true)",
    )
    .bind(conversation)
    .bind(owner)
    .bind(machine)
    .bind(harness)
    .bind(model)
    .execute(pool)
    .await?;
    sqlx::query("insert into queue_state(conversation_id) values($1)")
        .bind(conversation)
        .execute(pool)
        .await?;
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
    )
    .bind(execution)
    .bind(conversation)
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,
                              kind,payload,delivery_state)
         values($1,$2,$3,$4,1,'go_input','{}'::jsonb,'pending')",
    )
    .bind(command)
    .bind(machine)
    .bind(conversation)
    .bind(execution)
    .execute(pool)
    .await?;
    let profile_id = Uuid::now_v7();
    let revision = Uuid::now_v7();
    let bound_model = dispatch_model.unwrap_or(model);
    let pricing = match billing {
        TurnBilling::Paid => "paid",
        TurnBilling::Free => "free",
    };
    sqlx::query(
        "insert into go_chat_bindings
           (conversation_id,owner_id,machine_id,harness,account,profile_id,
            current_binding_revision,last_account_revision,last_catalog_generation,
            created_at,updated_at)
         values($1,$2,$3,$4,$5,$6,$7,1,1,$8,$8)",
    )
    .bind(conversation)
    .bind(owner)
    .bind(machine)
    .bind(harness)
    .bind(account)
    .bind(profile_id)
    .bind(revision)
    .bind(Utc::now())
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into go_execution_bindings
           (execution_id,conversation_id,execution_generation,machine_id,harness,account,
            profile_id,binding_revision,account_revision,catalog_generation,model,pricing,created_at)
         values($1,$2,1,$3,$4,$5,$6,$7,1,1,$8,$9,$10)",
    )
    .bind(execution)
    .bind(conversation)
    .bind(machine)
    .bind(harness)
    .bind(account)
    .bind(profile_id)
    .bind(revision)
    .bind(bound_model)
    .bind(pricing)
    .bind(Utc::now())
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into go_command_bindings
           (command_id,conversation_id,execution_id,execution_generation,machine_id,harness,
            account,profile_id,binding_revision,account_revision,catalog_generation,model,
            pricing,kind,created_at)
         values($1,$2,$3,1,$4,$5,$6,$7,$8,1,1,$9,$10,'go_input',$11)",
    )
    .bind(command)
    .bind(conversation)
    .bind(execution)
    .bind(machine)
    .bind(harness)
    .bind(account)
    .bind(profile_id)
    .bind(revision)
    .bind(bound_model)
    .bind(pricing)
    .bind(Utc::now())
    .execute(pool)
    .await?;
    let mut tx = crate::db::begin(pool).await?;
    quota_turns::register_turn_assignment_in_tx(
        &mut tx,
        &TurnRegistration {
            turn_id: command,
            owner_id: owner,
            conversation_id: conversation,
            harness: harness.to_owned(),
            pair: QuotaPair::new(GO_SUBSCRIPTION, account)?,
            billing,
        },
        Utc::now(),
    )
    .await?;
    tx.commit().await?;
    Ok(NamedTurnSeed {
        conversation,
        execution,
        command,
        generation: 1,
    })
}

fn journal_records(records: Vec<(u64, Body)>) -> JournalRecords {
    JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: records
            .into_iter()
            .map(|(seq, body)| JournalRecord {
                seq,
                body: Some(RecordBody { body: Some(body) }),
            })
            .collect(),
    }
}

fn opened_body(turn: &NamedTurnSeed) -> Body {
    Body::JournalOpened(JournalOpened {
        execution_id: turn.execution.to_string(),
        generation: u64::try_from(turn.generation).unwrap(),
        supervisor_protocol_version: 1,
    })
}

async fn apply_sj(
    pool: &PgPool,
    machine: Uuid,
    records: JournalRecords,
) -> ValueResult<IngestOutcome> {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(machine.as_bytes()).to_vec();
    Ok(Ingest::new(pool.clone())
        .apply_batch(machine, &digest, JournalKind::Sj, &records)
        .await?)
}

async fn backend_pid(tx: &mut sqlx::Transaction<'static, sqlx::Postgres>) -> i32 {
    sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut **tx)
        .await
        .unwrap_or_else(|_| panic!("backend pid"))
}

#[tokio::test]
async fn named_refusal_ingest_uses_turn_identity_and_classifies_free_pi_and_pair_isolation()
-> TestResult {
    let pool = crate::testkit::db().await;
    let (owner, machine) = seed_ingest_machine(&pool, "opencode", "owner").await;
    sqlx::query(
        "update machine_harnesses set models=$2::jsonb
          where machine_id=$1 and harness='opencode'",
    )
    .bind(machine)
    .bind(
        serde_json::json!([
            {"id":"opencode-go/deepseek-v4.1-flash","free":false},
            {"id":"opencode-go/beam-free","free":true}
        ])
        .to_string(),
    )
    .execute(&pool)
    .await?;
    let base = Utc::now() - Duration::seconds(20);
    setup_fresh_pair_at(&pool, owner, machine, "a", base).await?;
    setup_fresh_pair_at(&pool, owner, machine, "b", base).await?;
    setup_fresh_pair_at(&pool, owner, machine, "c", base).await?;

    // Платный отказ OpenCode: сырая учётная запись факта чужая, пара берётся из
    // устойчивого назначения хода, а не из сырой метки или старого снимка.
    let paid = seed_named_turn(
        &pool,
        owner,
        machine,
        "opencode",
        "a",
        "opencode-go/deepseek-v4.1-flash",
        TurnBilling::Paid,
        None,
    )
    .await?;
    let old_reset = millis(Utc::now() + Duration::hours(2));
    assert_eq!(
        apply_sj(
            &pool,
            machine,
            journal_records(vec![
                (1, opened_body(&paid)),
                (
                    2,
                    Body::LimitReached(LimitReached {
                        execution_id: paid.execution.to_string(),
                        provider: "opencode".into(),
                        window: LimitWindow::FiveHour as i32,
                        resets_at_ms: u64::try_from(old_reset.timestamp_millis()).unwrap(),
                        input_command_id: paid.command.to_string(),
                        account: "b".into(),
                        model: String::new(),
                    }),
                ),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let a_episode: Option<EpisodeTimes> = sqlx::query_as(
        "select resets_at,last_refusal_at from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='a'
            and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(owner)
    .fetch_optional(&pool)
    .await?;
    let (a_reset, a_refusal) = a_episode.expect("bound pair A gets a paid episode");
    assert_eq!(a_reset, Some(old_reset));
    assert!(a_refusal.is_some(), "refusal time must be recorded");
    let a_holds: serde_json::Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(paid.conversation)
            .fetch_one(&pool)
            .await?;
    let a_holds_text = a_holds.to_string();
    assert!(
        a_holds_text.contains("\"account\":\"a\"")
            && a_holds_text.contains("\"provider\":\"opencode\""),
        "refusal must hold the bound pair: {a_holds}"
    );
    assert!(!a_holds_text.contains("pi"));
    assert!(!a_holds_text.contains("\"account\":\"b\""));
    let b_episodes: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='b'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        b_episodes, 0,
        "refusal on A must not create an episode on B"
    );
    let a_pending: bool = sqlx::query_scalar(
        "select pending_refresh from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account='a'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert!(a_pending, "named paid refusal coalesces direct poll demand");
    let b_pending: bool = sqlx::query_scalar(
        "select pending_refresh from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account='b'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert!(!b_pending, "unrelated pair B must not get poll demand");

    // Подтверждённый бесплатный отказ обрабатывается до платного эпизода и
    // ограничивается машиной, харнессом, провайдером модели и учётной записью.
    let free = seed_named_turn(
        &pool,
        owner,
        machine,
        "opencode",
        "b",
        "opencode-go/beam-free",
        TurnBilling::Free,
        None,
    )
    .await?;
    let free_reset = millis(Utc::now() + Duration::hours(6));
    assert_eq!(
        apply_sj(
            &pool,
            machine,
            journal_records(vec![
                (1, opened_body(&free)),
                (
                    2,
                    Body::LimitReached(LimitReached {
                        execution_id: free.execution.to_string(),
                        provider: "opencode".into(),
                        window: LimitWindow::Weekly as i32,
                        resets_at_ms: u64::try_from(free_reset.timestamp_millis()).unwrap(),
                        input_command_id: free.command.to_string(),
                        account: "a".into(),
                        model: "opencode-go/beam-free".into(),
                    }),
                ),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let scoped: Vec<(String, String, String, String, DateTime<Utc>)> = sqlx::query_as(
        "select harness,provider,model,account,resets_at
           from free_tier_exhaustions
          where machine_id=$1 and account='b'",
    )
    .bind(machine)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        scoped.len(),
        1,
        "one scoped free denial expected: {scoped:?}"
    );
    assert_eq!(scoped[0].0, "opencode");
    assert_eq!(scoped[0].1, "opencode-go");
    assert_eq!(scoped[0].2, "opencode-go/beam-free");
    assert_eq!(scoped[0].3, "b");
    assert_eq!(scoped[0].4, free_reset);
    let b_quota_episodes: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='b' and kind='quota'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        b_quota_episodes, 0,
        "confirmed free refusal must not open a paid episode"
    );
    let b_holds: serde_json::Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(free.conversation)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        b_holds.as_array().map(Vec::len),
        Some(0),
        "free refusal must not hold paid quota"
    );
    let legacy_free: i64 = sqlx::query_scalar(
        "select count(*) from free_tier_exhaustions
          where machine_id=$1 and account='' ",
    )
    .bind(machine)
    .fetch_one(&pool)
    .await?;
    assert_eq!(legacy_free, 0);
    let other_free: i64 = sqlx::query_scalar(
        "select count(*) from free_tier_exhaustions
          where machine_id=$1 and account='a' and provider='opencode-go'",
    )
    .bind(machine)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        other_free, 0,
        "free denial must not spread to another account"
    );
    let b_pending_after_free: bool = sqlx::query_scalar(
        "select pending_refresh from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account='b'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert!(!b_pending_after_free);

    // Неоднозначный отказ Pi без доказанной модели не выводит платную квоту и
    // не уходит в старый владельческий канал.
    let ambiguous = seed_named_turn(
        &pool,
        owner,
        machine,
        "pi",
        "c",
        "opencode-go/deepseek-v4.1-flash",
        TurnBilling::Paid,
        None,
    )
    .await?;
    let pi_reset = millis(Utc::now() + Duration::hours(3));
    assert_eq!(
        apply_sj(
            &pool,
            machine,
            journal_records(vec![
                (1, opened_body(&ambiguous)),
                (
                    2,
                    Body::LimitReached(LimitReached {
                        execution_id: ambiguous.execution.to_string(),
                        provider: "pi".into(),
                        window: LimitWindow::FiveHour as i32,
                        resets_at_ms: u64::try_from(pi_reset.timestamp_millis()).unwrap(),
                        input_command_id: ambiguous.command.to_string(),
                        account: "owner".into(),
                        model: String::new(),
                    }),
                ),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let c_episodes: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='c'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        c_episodes, 0,
        "ambiguous Pi refusal must not create paid episode"
    );
    let c_holds: serde_json::Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(ambiguous.conversation)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        c_holds.as_array().map(Vec::len),
        Some(0),
        "no hold on owner/pi: {c_holds}"
    );
    let pi_rows: i64 = sqlx::query_scalar(
        "select count(*) from provider_limits where provider='pi' and account='owner'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        pi_rows, 0,
        "named Pi refusal must not create legacy owner projection"
    );

    // Аутентичный отказ Pi с подтверждённой моделью сохраняется для привязанной пары.
    let authentic = seed_named_turn(
        &pool,
        owner,
        machine,
        "pi",
        "c",
        "opencode-go/deepseek-v4.1-flash",
        TurnBilling::Paid,
        Some("opencode-go/deepseek-v4.1-flash"),
    )
    .await?;
    let authentic_reset = millis(Utc::now() + Duration::hours(4));
    assert_eq!(
        apply_sj(
            &pool,
            machine,
            journal_records(vec![
                (1, opened_body(&authentic)),
                (
                    2,
                    Body::LimitReached(LimitReached {
                        execution_id: authentic.execution.to_string(),
                        provider: "pi".into(),
                        window: LimitWindow::Weekly as i32,
                        resets_at_ms: u64::try_from(authentic_reset.timestamp_millis()).unwrap(),
                        input_command_id: authentic.command.to_string(),
                        account: "owner".into(),
                        model: "opencode-go/deepseek-v4.1-flash".into(),
                    }),
                ),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let c_episode: Option<Option<DateTime<Utc>>> = sqlx::query_scalar(
        "select resets_at from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='c'
            and kind='quota' and window_kind='weekly' and state='active'",
    )
    .bind(owner)
    .fetch_optional(&pool)
    .await?;
    assert_eq!(c_episode, Some(Some(authentic_reset)));
    Ok(())
}

#[tokio::test]
async fn named_pi_legacy_observation_is_dropped_while_refusal_stays_authentic() -> TestResult {
    let pool = crate::testkit::db().await;
    let (owner, machine) = seed_ingest_machine(&pool, "opencode", "owner").await;
    let base = Utc::now() - Duration::seconds(20);
    setup_fresh_pair_at(&pool, owner, machine, "p", base).await?;
    let turn = seed_named_turn(
        &pool,
        owner,
        machine,
        "pi",
        "p",
        "opencode-go/deepseek-v4.1-flash",
        TurnBilling::Paid,
        Some("opencode-go/deepseek-v4.1-flash"),
    )
    .await?;
    let now = Utc::now();
    let observed = now.timestamp_millis();
    let reset = millis(now + Duration::hours(3));
    let outcome = apply_sj(
        &pool,
        machine,
        journal_records(vec![
            (1, opened_body(&turn)),
            (
                2,
                Body::LimitObserved(LimitObservation {
                    provider: "pi".into(),
                    window: LimitWindow::FiveHour as i32,
                    used_permille: 700,
                    resets_at_ms: u64::try_from(reset.timestamp_millis()).unwrap(),
                    observed_machine_ms: u64::try_from(observed).unwrap(),
                    data_confidence: canterlot_proto::worker::v1::LimitDataConfidence::Exact as i32,
                    account: "owner".into(),
                }),
            ),
            (
                3,
                Body::LimitReached(LimitReached {
                    execution_id: turn.execution.to_string(),
                    provider: "pi".into(),
                    window: LimitWindow::Weekly as i32,
                    resets_at_ms: u64::try_from(reset.timestamp_millis()).unwrap(),
                    input_command_id: turn.command.to_string(),
                    account: "owner".into(),
                    model: "opencode-go/deepseek-v4.1-flash".into(),
                }),
            ),
        ]),
    )
    .await?;
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 3 });
    let pi_readings: i64 =
        sqlx::query_scalar("select count(*) from limit_snapshots where provider='pi'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        pi_readings, 0,
        "legacy observation of a named chat is excluded"
    );
    let pi_rows: i64 =
        sqlx::query_scalar("select count(*) from provider_limits where provider='pi'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(pi_rows, 0);
    let episode: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='p'
            and kind='quota' and window_kind='weekly' and state='active'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        episode, 1,
        "journal refusal remains authoritative despite legacy filter"
    );
    Ok(())
}

#[tokio::test]
async fn selector_facts_reject_later_failure_after_reset_and_serialize_on_pair_lock() -> TestResult
{
    let pool = crate::testkit::db().await;
    let (owner, machine) = seed_machine(&pool, "opencode", "owner").await;
    setup_fresh_pair(&pool, owner, machine, "sel").await?;
    let old_reset = at(100);
    sqlx::query(
        "insert into quota_episodes
           (id,owner_id,subscription,account,kind,window_kind,resets_at,config_generation,
            state,opened_at,last_refusal_at)
         values($1,$2,'opencode','sel','quota','weekly',$3,0,'active',$4,$5)",
    )
    .bind(Uuid::now_v7())
    .bind(owner)
    .bind(old_reset)
    .bind(at(5))
    .bind(at(10))
    .execute(&pool)
    .await?;
    publish_poll_snapshot(
        &pool,
        &PollSnapshotSpec {
            owner,
            machine,
            account: "sel",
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
    let before = load_facts_at(
        &pool,
        owner,
        machine,
        "sel",
        go_selection::BillingEvidence::Paid,
        at(1060),
    )
    .await?;
    assert!(!before.paid_hard_hold);
    record_failed_poll(
        &pool,
        &PollFailureSpec {
            owner,
            machine,
            account: "sel",
            started_at: at(1100),
            deadline: at(1300),
            received_at: at(1101),
            next_due_at: at(1101),
        },
    )
    .await?;
    let after = load_facts_at(
        &pool,
        owner,
        machine,
        "sel",
        go_selection::BillingEvidence::Paid,
        at(1110),
    )
    .await?;
    assert!(
        after.paid_hard_hold,
        "later poll failure must keep the refusal hold blocked"
    );
    assert_eq!(
        after.eligibility,
        go_selection::AccountEligibility::Unavailable
    );
    let free = load_facts_at(
        &pool,
        owner,
        machine,
        "sel",
        go_selection::BillingEvidence::Free,
        at(1110),
    )
    .await?;
    assert_eq!(free.eligibility, go_selection::AccountEligibility::Eligible);
    assert!(matches!(
        auto_selection_outcome(&free, go_selection::BillingEvidence::Free),
        go_selection::SelectionOutcome::Selected(_)
    ));

    // Чтение фактов берёт пару под замком: встречная блокировка строки пары
    // останавливает чтение до COMMIT.
    setup_fresh_pair(&pool, owner, machine, "lock").await?;
    let mut tx = crate::db::begin(&pool).await?;
    sqlx::query(
        "select provider from provider_limits
          where provider='opencode' and account='lock' for update",
    )
    .fetch_one(&mut *tx)
    .await?;
    let pid = backend_pid(&mut tx).await;
    let pool_task = pool.clone();
    let mut task = Box::pin(tokio::spawn(async move {
        load_facts_at(
            &pool_task,
            owner,
            machine,
            "lock",
            go_selection::BillingEvidence::Paid,
            at(6),
        )
        .await
    }));
    let mut blocked = false;
    for _ in 0..200_000 {
        if task.is_finished() {
            break;
        }
        let waiting: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity
              where datname=current_database() and $1=any(pg_blocking_pids(pid))",
        )
        .bind(pid)
        .fetch_one(&pool)
        .await?;
        if waiting >= 1 {
            blocked = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    if !blocked {
        let _ = tx.rollback().await;
        let result = (&mut task).await;
        return Err(format!("selector facts must wait for the pair lock, got {result:?}").into());
    }
    tx.commit().await?;
    let result = task.await?;
    assert!(result.is_ok());
    Ok(())
}

#[tokio::test]
async fn direct_poll_success_applies_weekly_reserve_policy_and_events() -> TestResult {
    let pool = crate::testkit::db().await;
    let (owner, machine) = seed_machine(&pool, "opencode", "owner").await;
    setup_fresh_pair(&pool, owner, machine, "res").await?;
    sqlx::query(
        "update machine_harnesses set account='res'
          where machine_id=$1 and harness='opencode'",
    )
    .bind(machine)
    .execute(&pool)
    .await?;
    publish_poll_snapshot(
        &pool,
        &PollSnapshotSpec {
            owner,
            machine,
            account: "res",
            set_source: None,
            started_at: at(400),
            deadline: at(460),
            fetched_at: at(401),
            received_at: at(402),
            next_due_at: at(702),
            resets: [at(5_000), at(300_000), at(1_000_000)],
            percents: [10, 96, 10],
            statuses: [WindowStatus::Ok; 3],
        },
    )
    .await?;
    let reserve: (bool, Option<DateTime<Utc>>) = sqlx::query_as(
        "select weekly_reserve_active,weekly_reserve_resets_at
           from provider_limits where provider='opencode' and account='res'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(reserve, (true, Some(at(300_000))));
    let rule_jobs: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where kind='limit_rule' and state='pending'
            and payload->>'provider'='opencode' and payload->>'account'='res'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        rule_jobs, 1,
        "poll success must schedule the existing weekly rule"
    );
    let events: i64 = sqlx::query_scalar(
        "select count(*) from events
          where kind='limits_changed'
            and payload->>'provider'='opencode' and payload->>'account'='res'",
    )
    .fetch_one(&pool)
    .await?;
    assert!(events > 0, "poll success must emit limits_changed");
    let facts = load_facts_at(
        &pool,
        owner,
        machine,
        "res",
        go_selection::BillingEvidence::Paid,
        at(410),
    )
    .await?;
    assert!(facts.reserve_active);
    assert!(matches!(
        auto_selection_outcome(&facts, go_selection::BillingEvidence::Paid),
        go_selection::SelectionOutcome::NoMatch(_)
    ));
    {
        let mut tx = crate::db::begin(&pool).await?;
        crate::crunch::apply_weekly_rule_in_tx(
            &mut tx,
            owner,
            "opencode",
            "res",
            &LimitsConfig::default(),
            at(410),
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
    }
    let reserve_episode: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='res'
            and kind='weekly_reserve' and window_kind='weekly' and state='active'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(reserve_episode, 1);
    let check_jobs: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs
          where kind='limit_check' and state='pending'
            and payload->>'provider'='opencode' and payload->>'account'='res'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(check_jobs, 1);

    // Новый низкий недельный снимок в новом окне проводит существующее правило
    // выхода: резерв снимается без ручной правки.
    publish_poll_snapshot(
        &pool,
        &PollSnapshotSpec {
            owner,
            machine,
            account: "res",
            set_source: None,
            started_at: at(900),
            deadline: at(960),
            fetched_at: at(901),
            received_at: at(902),
            next_due_at: at(1202),
            resets: [at(15_000), at(400_000), at(1_500_000)],
            percents: [5, 10, 5],
            statuses: [WindowStatus::Ok; 3],
        },
    )
    .await?;
    {
        let mut tx = crate::db::begin(&pool).await?;
        crate::crunch::apply_weekly_rule_in_tx(
            &mut tx,
            owner,
            "opencode",
            "res",
            &LimitsConfig::default(),
            at(910),
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
    }
    let active: bool = sqlx::query_scalar(
        "select weekly_reserve_active from provider_limits
          where provider='opencode' and account='res'",
    )
    .fetch_one(&pool)
    .await?;
    assert!(
        !active,
        "low poll in the new weekly window must leave the reserve"
    );
    Ok(())
}

#[tokio::test]
async fn manual_refresh_named_pair_requests_direct_demand_without_legacy_command() -> TestResult {
    use crate::session::{CAPABILITY_PILOT_V1, Registry};
    let pool = crate::testkit::db().await;
    let (owner, machine) = seed_machine(&pool, "opencode", "owner").await;
    setup_fresh_pair(&pool, owner, machine, "ref").await?;
    sqlx::query(
        "update machine_harnesses set account='ref'
          where machine_id=$1 and harness='opencode'",
    )
    .bind(machine)
    .execute(&pool)
    .await?;
    let registry = Registry::new(Default::default());
    let mut lease = registry.connect_for_tests(machine, &[CAPABILITY_PILOT_V1.to_owned()]);
    let outcome = crate::crunch::request_poll_outcome(
        &pool,
        &registry,
        "opencode",
        "ref",
        StdDuration::from_secs(1),
        true,
        at(400),
    )
    .await?;
    assert_eq!(outcome, crate::crunch::PollRequest::Sent);
    assert!(
        lease.commands().try_recv().is_err(),
        "named manual refresh must not send legacy PollLimits"
    );
    let pending: bool = sqlx::query_scalar(
        "select pending_refresh from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account='ref'",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await?;
    assert!(pending, "named manual refresh coalesces direct poll demand");
    let legacy_requests: i64 = sqlx::query_scalar(
        "select count(*) from limit_polls where provider='opencode' and account='ref'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(legacy_requests, 0);
    Ok(())
}

const REAL_PROFILE: Uuid = Uuid::from_u128(0x4540_0000_0000_7000_8000_0000_0000_0001);
const REAL_REVISION: Uuid = Uuid::from_u128(0x4540_0000_0000_7000_8000_0000_0000_0002);
const REAL_CONNECTION: Uuid = Uuid::from_u128(0x4540_0000_0000_7000_8000_0000_0000_0003);
const REAL_RESTORE: Uuid = Uuid::from_u128(0x4540_0000_0000_7000_8000_0000_0000_0004);
const REAL_PAID_MODEL: &str = "opencode-go/deepseek-v4.1-flash";
const REAL_FREE_MODEL: &str = "opencode-go/subq-savant-1.4-free";

fn real_price_book() -> PriceBook {
    let mut overrides = BTreeMap::new();
    overrides.insert(
        REAL_FREE_MODEL.to_owned(),
        PriceConfig {
            input: 0.0,
            output: 0.0,
            cache_read: Some(0.0),
            cache_write: None,
        },
    );
    PriceBook::with_overrides(&overrides)
}

fn real_named_context() -> go_named::NamedValidationContext {
    go_named::NamedValidationContext::with_authority(
        REAL_CONNECTION,
        REAL_RESTORE,
        StdDuration::from_secs(300),
        std::sync::Arc::new(PolicyNamedAuthority::new(real_price_book())),
    )
}

fn real_owner_context(owner: Uuid) -> go_named::NamedValidationContext {
    let turn = crate::go_policy::NamedTurnContext::placement(
        owner,
        go_selection::Actor::Owner,
        crate::go_policy::NamedPolicyOrigin::Continuation,
        &go_selection::AccountIntent::Explicit("go-primary".into()),
        None,
    )
    .expect("owner turn context");
    real_named_context().with_turn(Some(turn))
}

struct RealNamedDelivery {
    owner: Uuid,
    machine: Uuid,
    conversation: Uuid,
    execution: Uuid,
    generation: i64,
    command: Uuid,
    attempt: i32,
}

async fn real_declarations(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    harness: &str,
    account: &str,
    models: &[&str],
    now: DateTime<Utc>,
) -> TestResult {
    real_declarations_for_source(
        pool,
        owner,
        PollSource {
            machine_id: machine,
            profile_id: REAL_PROFILE,
            binding_revision: REAL_REVISION,
        },
        &[harness],
        account,
        models,
        now,
    )
    .await
}

async fn real_declarations_for_source(
    pool: &PgPool,
    owner: Uuid,
    source: PollSource,
    harnesses: &[&str],
    account: &str,
    models: &[&str],
    now: DateTime<Utc>,
) -> TestResult {
    let mut tx = crate::db::begin(pool).await?;
    let outcome = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        owner,
        source.machine_id,
        REAL_CONNECTION,
        REAL_RESTORE,
        true,
        Some(&real_go_declarations(source, harnesses, account, models)),
        now,
    )
    .await?;
    assert!(matches!(outcome, DeclarationOutcome::Applied { .. }));
    tx.commit().await?;
    Ok(())
}

fn real_go_declarations(
    source: PollSource,
    harnesses: &[&str],
    account: &str,
    models: &[&str],
) -> GoDeclarations {
    GoDeclarations {
        schema_version: canterlot_proto::go_declarations::SCHEMA_VERSION,
        sources: vec![GoSourceDeclaration {
            account: account.into(),
            profile_id: source.profile_id.to_string(),
            binding_revision: source.binding_revision.to_string(),
            source_state: GoSourceState::Ready as i32,
        }],
        launches: harnesses
            .iter()
            .map(|harness| GoLaunchDeclaration {
                harness: (*harness).into(),
                account: account.into(),
                profile_id: source.profile_id.to_string(),
                binding_revision: source.binding_revision.to_string(),
                catalog_state: GoCatalogState::Ready as i32,
                models: models.iter().map(|model| (*model).to_owned()).collect(),
                model_details: models
                    .iter()
                    .map(|model| canterlot_proto::worker::v1::GoLaunchModel {
                        model: (*model).to_owned(),
                        efforts: vec!["medium".into(), "high".into()],
                        default_effort: "medium".into(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn real_publish_snapshot(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    percents: [u32; 3],
    resets: [DateTime<Utc>; 3],
    started_at: DateTime<Utc>,
    fetched_at: DateTime<Utc>,
    received_at: DateTime<Utc>,
) -> TestResult {
    real_publish_snapshot_on(
        pool,
        owner,
        machine,
        account,
        RealSnapshot {
            percents,
            resets,
            started_at,
            fetched_at,
            received_at,
        },
        REAL_CONNECTION,
    )
    .await
}

struct RealSnapshot {
    percents: [u32; 3],
    resets: [DateTime<Utc>; 3],
    started_at: DateTime<Utc>,
    fetched_at: DateTime<Utc>,
    received_at: DateTime<Utc>,
}

async fn real_publish_snapshot_on(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    snapshot: RealSnapshot,
    connection_id: Uuid,
) -> TestResult {
    let RealSnapshot {
        percents,
        resets,
        started_at,
        fetched_at,
        received_at,
    } = snapshot;
    let started = real_start_poll(pool, owner, machine, account, started_at, connection_id).await?;
    real_finish_poll(
        pool,
        owner,
        &started,
        Some((percents, resets, fetched_at)),
        received_at,
    )
    .await
}

async fn real_start_poll(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    started_at: DateTime<Utc>,
    connection_id: Uuid,
) -> ValueResult<go_usage::StartedPoll> {
    let connection = AuthenticatedConnection {
        machine_id: machine,
        connection_id,
    };
    let mut tx = crate::db::begin(pool).await?;
    let (profile_id, binding_revision) = sqlx::query_as(
        "select profile_id,binding_revision from go_profile_sources where machine_id=$1 and account=$2",
    )
    .bind(machine)
    .bind(account)
    .fetch_one(&mut *tx)
    .await?;
    go_usage::set_poll_source_in_tx(
        &mut tx,
        owner,
        account,
        PollSource {
            machine_id: machine,
            profile_id,
            binding_revision,
        },
        started_at,
    )
    .await?;
    go_usage::request_poll_in_tx(&mut tx, owner, account, started_at).await?;
    tx.commit().await?;
    let mut tx = crate::db::begin(pool).await?;
    let started = match go_usage::start_poll_in_tx(
        &mut tx,
        &PollStartRequest {
            owner_id: owner,
            account: account.to_owned(),
            connection,
            restore_generation: REAL_RESTORE,
            reply_deadline: started_at + Duration::minutes(2),
        },
        started_at,
    )
    .await?
    {
        PollStart::Started(started) => started,
        other => panic!("expected started poll, got {other:?}"),
    };
    tx.commit().await?;
    Ok(started)
}

type SyntheticPollSuccess = ([u32; 3], [DateTime<Utc>; 3], DateTime<Utc>);

async fn real_finish_poll(
    pool: &PgPool,
    owner: Uuid,
    started: &go_usage::StartedPoll,
    snapshot: Option<SyntheticPollSuccess>,
    received_at: DateTime<Utc>,
) -> TestResult {
    let reply = GoUsagePollResult {
        account: started.request.account.clone(),
        profile_id: started.request.profile_id.to_string(),
        binding_revision: started.request.binding_revision.to_string(),
        attempt: started.request.attempt,
        restore_generation: started.request.restore_generation.to_string(),
        connection_id: started.request.connection_id.to_string(),
        success: snapshot.map(|(percents, resets, fetched_at)| GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(fetched_at.timestamp_millis()).unwrap(),
            rolling: Some(wire_window(WindowStatus::Ok, percents[0], resets[0])),
            weekly: Some(wire_window(WindowStatus::Ok, percents[1], resets[1])),
            monthly: Some(wire_window(WindowStatus::Ok, percents[2], resets[2])),
        }),
        failure: snapshot.is_none().then_some(GoUsagePollFailure {
            code: GoUsagePollFailureCode::Network as i32,
            retry_after_seconds: None,
        }),
    };
    let connection = AuthenticatedConnection {
        machine_id: started.source_machine_id,
        connection_id: started.request.connection_id,
    };
    let mut tx = crate::db::begin(pool).await?;
    let outcome = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: owner,
            connection,
            restore_generation: REAL_RESTORE,
            hub_received_at: received_at,
            next_due_at: received_at,
        },
        &reply,
    )
    .await?;
    assert!(matches!(
        (snapshot.is_some(), outcome),
        (true, RecordedPollReply::Published { .. }) | (false, RecordedPollReply::Failed { .. })
    ));
    tx.commit().await?;
    Ok(())
}

async fn real_named_delivery(
    pool: &PgPool,
    harness: &str,
    account: &str,
    model: &str,
    pricing: GoPricing,
    models: &[&str],
) -> ValueResult<RealNamedDelivery> {
    let seed = crate::testkit::seed(pool).await;
    let owner = seed.owner_id;
    let base = Utc::now() - Duration::seconds(30);
    sqlx::query(
        "insert into installation(installation_id,restore_generation,owner_id)
         values($1,$2,$3)",
    )
    .bind(Uuid::now_v7())
    .bind(REAL_RESTORE)
    .bind(owner)
    .execute(pool)
    .await?;
    real_named_pair_for_delivery(pool, &seed, harness, account, models, base).await?;
    real_named_delivery_for_chat(pool, &seed, harness, account, model, pricing, base).await
}

async fn real_named_pair_for_delivery(
    pool: &PgPool,
    seed: &crate::testkit::Seed,
    harness: &str,
    account: &str,
    models: &[&str],
    base: DateTime<Utc>,
) -> TestResult {
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    real_declarations(pool, owner, machine, harness, account, models, base).await?;
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, origin, converted_at, confirmation_id,
            polling_machine_id, updated_at)
         values($1,'opencode',$2,'named','converted',$3,$4,$5,$3)",
    )
    .bind(owner)
    .bind(account)
    .bind(base)
    .bind(Uuid::now_v7())
    .bind(machine)
    .execute(pool)
    .await?;
    real_publish_snapshot(
        pool,
        owner,
        machine,
        account,
        [30, 40, 20],
        [
            base + Duration::hours(4),
            base + Duration::days(6),
            base + Duration::days(20),
        ],
        base,
        base + Duration::seconds(1),
        base + Duration::seconds(2),
    )
    .await?;
    Ok(())
}

async fn real_named_delivery_for_chat(
    pool: &PgPool,
    seed: &crate::testkit::Seed,
    harness: &str,
    account: &str,
    model: &str,
    pricing: GoPricing,
    base: DateTime<Utc>,
) -> ValueResult<RealNamedDelivery> {
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    let conversation = seed.conversation_id;
    sqlx::query("update conversations set harness=$2, model=$3, effort='medium' where id=$1")
        .bind(conversation)
        .bind(harness)
        .bind(model)
        .execute(pool)
        .await?;
    let choice = {
        let mut conn = pool.acquire().await?;
        let launch = go_declarations::load_launch_set_in_tx(
            &mut conn,
            owner,
            machine,
            REAL_CONNECTION,
            REAL_RESTORE,
            harness,
            account,
        )
        .await?
        .expect("named launch set");
        AuthorizedGoChoice::new(
            owner,
            machine,
            harness,
            account,
            launch.profile_id,
            launch.binding_revision,
            launch.account_revision,
            launch.catalog_generation,
            model,
            pricing,
        )
    };
    let context = real_named_context();
    let seed_turn = crate::go_policy::NamedTurnContext::placement(
        owner,
        go_selection::Actor::Owner,
        crate::go_policy::NamedPolicyOrigin::NewChat,
        &go_selection::AccountIntent::Explicit(account.to_owned()),
        None,
    )?;
    let seed_context = context.clone().with_turn(Some(seed_turn));
    {
        let mut tx = crate::db::begin(pool).await?;
        go_named::bind_chat_in_tx(
            &mut tx,
            owner,
            conversation,
            &choice,
            base + Duration::seconds(10),
            &seed_context,
        )
        .await?;
        tx.commit().await?;
    }
    let started = {
        let mut tx = crate::db::begin(pool).await?;
        let started = go_named::start_execution_in_tx(
            &mut tx,
            owner,
            conversation,
            &choice,
            Uuid::now_v7(),
            base + Duration::seconds(10),
            &seed_context,
        )
        .await?;
        tx.commit().await?;
        started
    };
    for state in [
        crate::model::ExecutionState::Starting,
        crate::model::ExecutionState::Running,
    ] {
        crate::executions::set_state(pool, started.execution_id, state, None, Uuid::now_v7())
            .await?;
    }
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}'
          where id=$1 and kind='go_start' and delivery_state<>'completed'",
    )
    .bind(started.command_id)
    .execute(pool)
    .await?;
    {
        let mut tx = crate::db::begin(pool).await?;
        go_named::submit_input_in_tx(
            &mut tx,
            &crate::delivery::SubmitInput {
                owner_id: owner,
                conversation_id: conversation,
                idempotency_key: Uuid::now_v7().to_string(),
                content: vec![ContentBlock::Text {
                    text: "synthetic".into(),
                }],
                received_at: base + Duration::seconds(10),
                correlation_id: Uuid::now_v7(),
                origin: None,
            },
            &choice,
            base + Duration::seconds(10),
            &seed_context,
        )
        .await?;
        tx.commit().await?;
    }
    let outcome = crate::delivery::dispatch::dispatch_next_with_named_context(
        pool,
        conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
        },
        Some(context),
        Uuid::now_v7(),
    )
    .await?;
    let DispatchOutcome::Dispatched {
        command_id,
        attempt,
        execution_id,
        generation,
        ..
    } = outcome
    else {
        panic!("expected named dispatch, got {outcome:?}");
    };
    assert_eq!(execution_id, started.execution_id);
    Ok(RealNamedDelivery {
        owner,
        machine,
        conversation,
        execution: started.execution_id,
        generation,
        command: command_id,
        attempt,
    })
}

fn real_opened(turn: &RealNamedDelivery) -> Body {
    Body::JournalOpened(JournalOpened {
        execution_id: turn.execution.to_string(),
        generation: u64::try_from(turn.generation).unwrap(),
        supervisor_protocol_version: 1,
    })
}

fn real_accepted(turn: &RealNamedDelivery) -> Body {
    Body::InputAccepted(InputAccepted {
        command_id: turn.command.to_string(),
        dispatch_attempt: u32::try_from(turn.attempt).unwrap(),
        machine_time_ms: 100,
        fork_cut: None,
    })
}

fn real_finished(turn: &RealNamedDelivery) -> Body {
    Body::RunFinished(RunFinished {
        execution_id: turn.execution.to_string(),
        input_command_id: turn.command.to_string(),
        duration_ms: 1000,
        machine_time_ms: 1200,
        end: RunEnd::Completed as i32,
        ..Default::default()
    })
}

#[tokio::test]
async fn real_go_input_delivery_completes_once_and_recovers_direct_poll_demand() -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "opencode",
        "go-primary",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL, REAL_FREE_MODEL],
    )
    .await?;
    let outcome = apply_sj(
        &pool,
        turn.machine,
        journal_records(vec![
            (1, real_opened(&turn)),
            (2, real_accepted(&turn)),
            (3, real_finished(&turn)),
        ]),
    )
    .await?;
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 3 });
    let (state, seq): (String, Option<i64>) =
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(turn.command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(state, "completed");
    assert_eq!(seq, Some(1));
    let input_state: String = sqlx::query_scalar("select state from inputs where command_id=$1")
        .bind(turn.command)
        .fetch_one(&pool)
        .await?;
    assert_eq!(input_state, "accepted");
    let run_finished: Option<DateTime<Utc>> =
        sqlx::query_scalar("select finished_at from runs where input_command_id=$1")
            .bind(turn.command)
            .fetch_one(&pool)
            .await?;
    assert!(
        run_finished.is_some(),
        "real go_input must create and finish a run"
    );
    let poll: (i64, bool, i64) = sqlx::query_as(
        "select completion_seq, pending_refresh, latest_attempt
           from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(turn.owner)
    .bind("go-primary")
    .fetch_one(&pool)
    .await?;
    assert_eq!(poll, (1, true, 1));
    // Сохранённая потребность должна запускать прямой опрос без отдельного сигнала.
    let mut tx = crate::db::begin(&pool).await?;
    let at_now = Utc::now();
    let started = match go_usage::start_poll_in_tx(
        &mut tx,
        &PollStartRequest {
            owner_id: turn.owner,
            account: "go-primary".into(),
            connection: AuthenticatedConnection {
                machine_id: turn.machine,
                connection_id: REAL_CONNECTION,
            },
            restore_generation: REAL_RESTORE,
            reply_deadline: at_now + Duration::minutes(2),
        },
        at_now,
    )
    .await?
    {
        PollStart::Started(started) => started,
        other => panic!("expected direct poll demand to start, got {other:?}"),
    };
    tx.commit().await?;
    assert_eq!(started.completion_boundary, 1);
    // Повтор RunFinished не продвигает счётчик второй раз.
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            journal_records(vec![(1, real_finished(&turn))]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 1 }
    );
    let (state, seq): (String, Option<i64>) =
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(turn.command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(state, "completed");
    assert_eq!(seq, Some(1));
    let completion_seq: i64 = sqlx::query_scalar(
        "select completion_seq from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(turn.owner)
    .bind("go-primary")
    .fetch_one(&pool)
    .await?;
    assert_eq!(completion_seq, 1);
    Ok(())
}

#[tokio::test]
async fn real_go_input_free_turn_model_less_refusal_never_affects_paid() -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "pi",
        "go-free-pi",
        REAL_FREE_MODEL,
        GoPricing::Free,
        &[REAL_PAID_MODEL, REAL_FREE_MODEL],
    )
    .await?;
    let reset = millis(Utc::now() + Duration::hours(3));
    let outcome = apply_sj(
        &pool,
        turn.machine,
        journal_records(vec![
            (1, real_opened(&turn)),
            (
                2,
                Body::LimitReached(LimitReached {
                    execution_id: turn.execution.to_string(),
                    provider: "pi".into(),
                    window: LimitWindow::FiveHour as i32,
                    resets_at_ms: u64::try_from(reset.timestamp_millis()).unwrap(),
                    input_command_id: turn.command.to_string(),
                    account: "owner".into(),
                    model: String::new(),
                }),
            ),
        ]),
    )
    .await?;
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 2 });
    let scoped: Vec<(String, String, String, String, DateTime<Utc>)> = sqlx::query_as(
        "select harness, provider, model, account, resets_at
           from free_tier_exhaustions
          where machine_id=$1 and account=$2",
    )
    .bind(turn.machine)
    .bind("go-free-pi")
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        scoped.len(),
        1,
        "confirmed free turn must record scoped free denial: {scoped:?}"
    );
    assert_eq!(scoped[0].0, "pi");
    assert_eq!(scoped[0].1, "opencode-go");
    assert_eq!(scoped[0].2, REAL_FREE_MODEL);
    assert_eq!(scoped[0].3, "go-free-pi");
    assert_eq!(scoped[0].4, reset);
    let episodes: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes
          where owner_id=$1 and subscription='opencode' and account=$2",
    )
    .bind(turn.owner)
    .bind("go-free-pi")
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        episodes, 0,
        "model-less free refusal must never open a paid episode"
    );
    let holds: serde_json::Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(turn.conversation)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        holds.as_array().map(Vec::len),
        Some(0),
        "no paid hold: {holds}"
    );
    let pending: bool = sqlx::query_scalar(
        "select pending_refresh from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(turn.owner)
    .bind("go-free-pi")
    .fetch_one(&pool)
    .await?;
    assert!(
        !pending,
        "free refusal must not request paid post-refusal poll"
    );
    Ok(())
}

#[tokio::test]
async fn real_go_input_paid_pi_model_less_refusal_stops_bound_pair() -> TestResult {
    use crate::delivery::dispatch::BlockReason;
    use crate::model::PauseReason;

    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL, REAL_FREE_MODEL],
    )
    .await?;
    let choice = real_choice_for(&pool, &turn, REAL_PAID_MODEL, GoPricing::Paid).await?;
    let context =
        real_named_context().with_turn(Some(crate::go_policy::NamedTurnContext::placement(
            turn.owner,
            go_selection::Actor::Owner,
            crate::go_policy::NamedPolicyOrigin::Continuation,
            &go_selection::AccountIntent::Explicit("go-pi".into()),
            None,
        )?));
    let now = Utc::now();
    let mut tx = crate::db::begin(&pool).await?;
    let queued = go_named::submit_input_in_tx(
        &mut tx,
        &crate::delivery::SubmitInput {
            owner_id: turn.owner,
            conversation_id: turn.conversation,
            idempotency_key: "after-refusal".into(),
            content: vec![ContentBlock::Text {
                text: "synthetic follow-up".into(),
            }],
            received_at: now,
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
        &choice,
        now,
        &context,
    )
    .await?;
    tx.commit().await?;

    sqlx::query("update conversations set crunch_enabled=true where id=$1")
        .bind(turn.conversation)
        .execute(&pool)
        .await?;
    // После выдачи хода срок целевого окна неизвестен. Срок другой пары
    // не подходит, даже если её метка пришла в поле account от Pi.
    sqlx::query(
        "update provider_limits set five_hour_resets_at=null
          where provider='opencode' and account='go-pi'",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into provider_limits(provider,account,five_hour_used_permille,five_hour_resets_at)
         values('opencode','other-pi',1000,$1),('kimi','go-pi',1000,$1)",
    )
    .bind(now + Duration::hours(2))
    .execute(&pool)
    .await?;

    let fact = LimitReached {
        execution_id: turn.execution.to_string(),
        provider: "pi".into(),
        window: LimitWindow::FiveHour as i32,
        resets_at_ms: 0,
        input_command_id: turn.command.to_string(),
        account: "other-pi".into(),
        model: String::new(),
    };
    let journal_id = Uuid::now_v7().to_string();
    let batch = |records| JournalRecords {
        journal_id: journal_id.clone(),
        ..journal_records(records)
    };
    let wrong_model = LimitReached {
        model: REAL_FREE_MODEL.into(),
        ..fact.clone()
    };
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            batch(vec![
                (1, real_opened(&turn)),
                (2, real_accepted(&turn)),
                (3, Body::LimitReached(wrong_model)),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    let episodes: i64 = sqlx::query_scalar("select count(*) from quota_episodes where owner_id=$1")
        .bind(turn.owner)
        .fetch_one(&pool)
        .await?;
    assert_eq!(episodes, 0, "a different model has no authority");

    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            batch(vec![(4, Body::LimitReached(fact))]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 4 }
    );
    let episodes: Vec<(String, String, String, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select subscription,account,window_kind,resets_at
           from quota_episodes where owner_id=$1 and kind='quota' and state='active'",
    )
    .bind(turn.owner)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        episodes,
        vec![("opencode".into(), "go-pi".into(), "five_hour".into(), None)],
        "model-less paid Pi refusal must open the episode for the bound pair"
    );
    let requested: Vec<(String, String)> = sqlx::query_as(
        "select provider,account from go_usage_poll_state where owner_id=$1 and pending_refresh",
    )
    .bind(turn.owner)
    .fetch_all(&pool)
    .await?;
    assert_eq!(requested, vec![("opencode".into(), "go-pi".into())]);
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            batch(vec![(
                5,
                Body::RunFinished(RunFinished {
                    execution_id: turn.execution.to_string(),
                    input_command_id: turn.command.to_string(),
                    duration_ms: 1000,
                    machine_time_ms: 1200,
                    end: RunEnd::Failed as i32,
                    error_category: "rate_limit".into(),
                    ..Default::default()
                })
            )]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 5 }
    );
    let after_refusal = Utc::now() + Duration::minutes(10);
    real_publish_snapshot(
        &pool,
        turn.owner,
        turn.machine,
        "go-pi",
        [30, 40, 20],
        [
            after_refusal + Duration::hours(4),
            after_refusal + Duration::days(6),
            after_refusal + Duration::days(20),
        ],
        after_refusal,
        after_refusal + Duration::seconds(1),
        after_refusal + Duration::seconds(2),
    )
    .await?;
    let wake_scheduled: bool = sqlx::query_scalar(
        "select exists(select 1 from scheduled_jobs where conversation_id=$1 and kind='wake')",
    )
    .bind(turn.conversation)
    .fetch_one(&pool)
    .await?;
    assert!(!wake_scheduled, "later poll cannot grant a wake deadline");
    let outcome = crate::delivery::dispatch::dispatch_next_with_named_context(
        &pool,
        turn.conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
        },
        Some(context),
        Uuid::now_v7(),
    )
    .await?;
    assert!(matches!(
        outcome,
        DispatchOutcome::Blocked(reasons)
            if matches!(reasons.as_slice(), [BlockReason::Paused(pauses)]
                if pauses.iter().any(|pause| matches!(pause, PauseReason::LimitReached {
                    provider: Some(provider), account, window: Some(window),
                    model: Some(model), resets_at: None, unmetered: false,
                } if provider == "opencode" && account == "go-pi" && window == "five_hour"
                    && model == REAL_PAID_MODEL)))
    ));
    let state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(queued.input_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "queued");
    Ok(())
}

#[tokio::test]
async fn real_go_input_paid_pi_model_less_refusal_ignores_old_execution() -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL, REAL_FREE_MODEL],
    )
    .await?;
    let mut batch = journal_records(vec![(1, real_opened(&turn)), (2, real_accepted(&turn))]);
    assert_eq!(
        apply_sj(&pool, turn.machine, batch.clone()).await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    sqlx::query("update executions set state='stopped' where id=$1")
        .bind(turn.execution)
        .execute(&pool)
        .await?;
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,$3,'running')",
    )
    .bind(Uuid::now_v7())
    .bind(turn.conversation)
    .bind(turn.generation + 1)
    .execute(&pool)
    .await?;
    batch.records = journal_records(vec![(
        3,
        Body::LimitReached(LimitReached {
            execution_id: turn.execution.to_string(),
            provider: "pi".into(),
            window: LimitWindow::FiveHour as i32,
            resets_at_ms: 0,
            input_command_id: turn.command.to_string(),
            account: "owner".into(),
            model: String::new(),
        }),
    )])
    .records;
    assert_eq!(
        apply_sj(&pool, turn.machine, batch).await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    let (episodes, pending, pauses): (i64, bool, i32) = sqlx::query_as(
        "select (select count(*) from quota_episodes where owner_id=$1),
                (select pending_refresh from go_usage_poll_state
                  where owner_id=$1 and provider='opencode' and account='go-pi'),
                (select jsonb_array_length(pause_reasons) from queue_state where conversation_id=$2)",
    )
    .bind(turn.owner)
    .bind(turn.conversation)
    .fetch_one(&pool)
    .await?;
    assert_eq!((episodes, pending, pauses), (0, false, 0));
    Ok(())
}

async fn real_pi_refusal_journal(
    pool: &PgPool,
    turn: &RealNamedDelivery,
) -> ValueResult<JournalRecords> {
    let mut batch = journal_records(vec![(1, real_opened(turn)), (2, real_accepted(turn))]);
    assert_eq!(
        apply_sj(pool, turn.machine, batch.clone()).await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    batch.records = vec![JournalRecord {
        seq: 3,
        body: Some(RecordBody {
            body: Some(Body::LimitReached(LimitReached {
                execution_id: turn.execution.to_string(),
                provider: "pi".into(),
                window: LimitWindow::FiveHour as i32,
                resets_at_ms: 0,
                input_command_id: turn.command.to_string(),
                account: "owner".into(),
                model: String::new(),
            })),
        }),
    }];
    Ok(batch)
}

async fn assert_named_pi_manual_pause(
    pool: &PgPool,
    turn: &RealNamedDelivery,
    model: &str,
) -> TestResult {
    let (pauses, event): (serde_json::Value, serde_json::Value) = sqlx::query_as(
        "select pause_reasons, coalesce(
             (select payload from events where conversation_id=$1 and kind='limit_reached'
                order by scope_seq desc limit 1), '{}'::jsonb)
           from queue_state where conversation_id=$1",
    )
    .bind(turn.conversation)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        pauses,
        serde_json::json!([{
            "reason":"limit_reached", "provider":"opencode", "account":"go-pi",
            "window":"five_hour", "model":model
        }]),
        "model-less paid Pi needs a single pause with no deadline"
    );
    assert_eq!(
        event,
        serde_json::json!({
            "provider":"opencode", "window":"five_hour", "model":model, "resets_at":null
        })
    );
    Ok(())
}

#[tokio::test]
async fn real_go_input_paid_pi_model_less_refusal_keeps_frozen_price() -> TestResult {
    let pool = crate::testkit::db().await;
    const MODEL: &str = "opencode-go/fixture-unpriced-free";
    assert!(real_price_book().price_of(MODEL).is_none());
    let turn = real_named_delivery(&pool, "pi", "go-pi", MODEL, GoPricing::Paid, &[MODEL]).await?;
    let (pricing, billing): (String, String) = sqlx::query_as(
        "select b.pricing,a.billing from go_command_bindings b
           join quota_turn_assignments a on a.turn_id=b.command_id where b.command_id=$1",
    )
    .bind(turn.command)
    .fetch_one(&pool)
    .await?;
    assert_eq!((pricing.as_str(), billing.as_str()), ("paid", "paid"));
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            real_pi_refusal_journal(&pool, &turn).await?
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    let (episodes, pending, free): (i64, bool, i64) = sqlx::query_as(
        "select (select count(*) from quota_episodes
                   where owner_id=$1 and subscription='opencode' and account='go-pi'
                     and kind='quota' and state='active' and resets_at is null),
                (select pending_refresh from go_usage_poll_state
                   where owner_id=$1 and provider='opencode' and account='go-pi'),
                (select count(*) from free_tier_exhaustions where machine_id=$2)",
    )
    .bind(turn.owner)
    .bind(turn.machine)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        (episodes, pending, free),
        (1, true, 0),
        "the frozen paid assignment controls attribution"
    );
    assert_named_pi_manual_pause(&pool, &turn, MODEL).await
}

#[tokio::test]
async fn real_go_input_paid_pi_model_less_refusal_ignores_newer_projection() -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL],
    )
    .await?;
    let delayed_refusal = real_pi_refusal_journal(&pool, &turn).await?;
    sqlx::query("update conversations set crunch_enabled=true where id=$1")
        .bind(turn.conversation)
        .execute(&pool)
        .await?;
    let start = Utc::now();
    real_publish_snapshot(
        &pool,
        turn.owner,
        turn.machine,
        "go-pi",
        [15, 20, 25],
        [
            start + Duration::hours(4),
            start + Duration::days(6),
            start + Duration::days(20),
        ],
        start,
        start,
        start,
    )
    .await?;
    assert_eq!(
        apply_sj(&pool, turn.machine, delayed_refusal).await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    assert_named_pi_manual_pause(&pool, &turn, REAL_PAID_MODEL).await?;
    let (holds, wakes, resume_pending): (i32, i64, bool) = sqlx::query_as(
        "select jsonb_array_length(q.hold_reasons),
                (select count(*) from scheduled_jobs where conversation_id=c.id and kind='wake'),
                c.resume_pending from queue_state q join conversations c on c.id=q.conversation_id
          where c.id=$1",
    )
    .bind(turn.conversation)
    .fetch_one(&pool)
    .await?;
    assert_eq!((holds, wakes, resume_pending), (0, 0, false));
    Ok(())
}

#[tokio::test]
async fn real_go_input_paid_pi_model_less_refusal_preserves_shared_episode_and_blocks_wake()
-> TestResult {
    use crate::blocks::ExecutionRef;
    use crate::model::PauseReason;
    use crate::quota_store::{EpisodeKind, ensure_active_episode_in_tx};

    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL],
    )
    .await?;
    let mut delayed_refusal = real_pi_refusal_journal(&pool, &turn).await?;
    let now = millis(Utc::now());
    let shared_reset = now + Duration::minutes(10);
    let pair = QuotaPair::new("opencode", "go-pi")?;
    let mut tx = crate::db::begin(&pool).await?;
    let source_change = go_usage::set_poll_source_in_tx(
        &mut tx,
        turn.owner,
        &pair.account,
        PollSource {
            machine_id: turn.machine,
            profile_id: REAL_PROFILE,
            binding_revision: Uuid::now_v7(),
        },
        now,
    )
    .await?;
    assert!(source_change.changed);
    assert!(matches!(
        current_go_snapshot_in_tx(
            &mut tx,
            turn.owner,
            &pair.account,
            now,
            StdDuration::from_secs(300)
        )
        .await?,
        Err(SnapshotReject::SourceMismatch)
    ));
    let shared = ensure_active_episode_in_tx(
        &mut tx,
        turn.owner,
        &pair,
        EpisodeKind::Quota,
        Window::FiveHour,
        Some(shared_reset),
        now,
    )
    .await?;
    sqlx::query("update conversations set crunch_enabled=true where id=$1")
        .bind(turn.conversation)
        .execute(&mut *tx)
        .await?;
    crate::crunch::hold_quota_assigned_in_tx(
        &mut tx,
        turn.owner,
        &ExecutionRef {
            machine_id: turn.machine,
            execution_id: turn.execution,
            conversation_id: turn.conversation,
        },
        &pair.subscription,
        &pair.account,
        Window::FiveHour,
        Some(shared_reset),
        false,
        false,
        &LimitsConfig::default(),
        now,
        Uuid::now_v7(),
        None,
    )
    .await?;
    sqlx::query(
        "update scheduled_jobs set payload=payload || jsonb_build_object('one_shot',true)
          where conversation_id=$1 and kind='wake'",
    )
    .bind(turn.conversation)
    .execute(&mut *tx)
    .await?;
    // Пауза с прежним сроком уже лежит в очереди наряду с одноразовым заданием.
    let timed_pause = PauseReason::LimitReached {
        provider: Some(pair.subscription.clone()),
        account: pair.account.clone(),
        window: Some("five_hour".into()),
        resets_at: Some(shared_reset),
        model: Some(REAL_PAID_MODEL.into()),
        unmetered: false,
    };
    sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
        .bind(turn.conversation)
        .bind(sqlx::types::Json(vec![timed_pause]))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let job = real_pending_wake_job(&pool, &turn).await?;
    assert_eq!(job.payload["one_shot"], true);

    assert_eq!(
        apply_sj(&pool, turn.machine, delayed_refusal.clone()).await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    let shared_after: (Uuid, Option<DateTime<Utc>>, Option<DateTime<Utc>>) = sqlx::query_as(
        "select id,resets_at,last_refusal_at from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='go-pi'
            and kind='quota' and window_kind='five_hour' and state='active'",
    )
    .bind(turn.owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        (shared_after.0, shared_after.1),
        (shared.id, Some(shared_reset)),
        "model-less Pi refusal must preserve the shared episode deadline"
    );
    assert!(shared_after.2.is_some());
    assert_named_pi_manual_pause(&pool, &turn, REAL_PAID_MODEL).await?;
    assert_eq!(
        real_pending_wake_job(&pool, &turn).await?.payload,
        job.payload
    );

    delayed_refusal.records = journal_records(vec![(4, real_finished(&turn))]).records;
    assert_eq!(
        apply_sj(&pool, turn.machine, delayed_refusal).await?,
        IngestOutcome::Committed { up_to_seq: 4 }
    );
    let proof_at = job.run_at + Duration::minutes(1);
    real_publish_snapshot(
        &pool,
        turn.owner,
        turn.machine,
        "go-pi",
        [10, 15, 20],
        [
            proof_at + Duration::hours(4),
            proof_at + Duration::days(6),
            proof_at + Duration::days(20),
        ],
        proof_at,
        proof_at,
        proof_at,
    )
    .await?;
    let mut tx = crate::db::begin(&pool).await?;
    assert_eq!(
        check_named_go_reset_in_tx(
            &mut tx,
            turn.owner,
            &pair.subscription,
            &pair.account,
            Window::FiveHour,
            shared_reset,
            proof_at,
        )
        .await?,
        NamedResetCheck::Verified
    );
    let active_inputs: i64 = sqlx::query_scalar(
        "select count(*) from inputs where conversation_id=$1
           and state in ('queued','dispatched','on_machine','transmitting','acceptance_unconfirmed')",
    )
    .bind(turn.conversation)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(
        active_inputs, 0,
        "an owner input must not mask automatic continuation"
    );
    let outcome = crate::crunch::handle_wake_in_tx_with_named_context(
        &mut tx,
        &job,
        &LimitsConfig::default(),
        proof_at,
        Uuid::now_v7(),
        Some(&real_named_context()),
    )
    .await?;
    assert!(matches!(
        outcome,
        crate::crunch::JobOutcome::Done(result)
            if result["skipped"] == "paused" && result["input_id"].is_null()
    ));
    tx.commit().await?;
    assert_named_pi_manual_pause(&pool, &turn, REAL_PAID_MODEL).await?;
    let continuations: i64 = sqlx::query_scalar(
        "select count(*) from inputs where conversation_id=$1 and idempotency_key like 'wake:%'",
    )
    .bind(turn.conversation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(continuations, 0);
    Ok(())
}

async fn queue_named_continue_probe(
    pool: &PgPool,
    turn: &RealNamedDelivery,
    account: &str,
    key: &str,
) -> ValueResult<crate::delivery::submit::SubmittedInput> {
    let choice = real_choice_for(pool, turn, REAL_PAID_MODEL, GoPricing::Paid).await?;
    let policy = crate::go_policy::NamedTurnContext::placement(
        turn.owner,
        go_selection::Actor::Owner,
        crate::go_policy::NamedPolicyOrigin::Continuation,
        &go_selection::AccountIntent::Explicit(account.to_owned()),
        None,
    )?;
    let now = Utc::now();
    let mut tx = crate::db::begin(pool).await?;
    let queued = go_named::submit_input_in_tx(
        &mut tx,
        &crate::delivery::SubmitInput {
            owner_id: turn.owner,
            conversation_id: turn.conversation,
            idempotency_key: key.into(),
            content: vec![ContentBlock::Text {
                text: "synthetic follow-up".into(),
            }],
            received_at: now,
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
        &choice,
        now,
        &real_named_context().with_turn(Some(policy)),
    )
    .await?;
    tx.commit().await?;
    Ok(queued)
}

fn recovery_gate() -> GateInputs {
    GateInputs {
        machine_available: true,
        machine_reconciled: true,
        session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
    }
}

async fn pi_recovery_dispatch(
    pool: &PgPool,
    turn: &RealNamedDelivery,
) -> ValueResult<DispatchOutcome> {
    Ok(crate::delivery::dispatch::dispatch_next_with_named_context(
        pool,
        turn.conversation,
        recovery_gate(),
        Some(real_named_context()),
        Uuid::now_v7(),
    )
    .await?)
}

async fn assert_pi_continue_cannot_dispatch(pool: &PgPool, turn: &RealNamedDelivery) -> TestResult {
    use crate::delivery::dispatch::BlockReason;
    let mut probe = crate::db::begin(pool).await?;
    crate::delivery::control::continue_queue_in_tx(
        &mut probe,
        turn.owner,
        turn.conversation,
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        go_named::dispatch_named_next_in_tx(
            &mut probe,
            turn.conversation,
            recovery_gate(),
            Some(&real_named_context()),
            Uuid::now_v7(),
        )
        .await?,
        Some(DispatchOutcome::Blocked(vec![BlockReason::NamedBinding(
            "quota_unavailable"
        )]))
    );
    probe.rollback().await?;
    Ok(())
}

async fn deliver_model_less_pi_refusal(pool: &PgPool, turn: &RealNamedDelivery) -> TestResult {
    let mut refusal = real_pi_refusal_journal(pool, turn).await?;
    refusal.records.extend(
        journal_records(vec![(
            4,
            Body::RunFinished(RunFinished {
                execution_id: turn.execution.to_string(),
                input_command_id: turn.command.to_string(),
                duration_ms: 1000,
                machine_time_ms: 1200,
                end: RunEnd::Failed as i32,
                error_category: "rate_limit".into(),
                ..Default::default()
            }),
        )])
        .records,
    );
    assert_eq!(
        apply_sj(pool, turn.machine, refusal).await?,
        IngestOutcome::Committed { up_to_seq: 4 }
    );
    Ok(())
}

async fn publish_eligible_pi_reading(pool: &PgPool, turn: &RealNamedDelivery) -> TestResult {
    let started_at = Utc::now();
    real_publish_snapshot(
        pool,
        turn.owner,
        turn.machine,
        "go-pi",
        [10, 15, 20],
        [
            started_at + Duration::hours(4),
            started_at + Duration::days(6),
            started_at + Duration::days(20),
        ],
        started_at,
        started_at,
        started_at,
    )
    .await?;
    let mut tx = crate::db::begin(pool).await?;
    go_usage::lock_poll_pair_in_tx(&mut tx, turn.owner, "go-pi").await?;
    let current = current_go_snapshot_in_tx(
        &mut tx,
        turn.owner,
        "go-pi",
        Utc::now(),
        StdDuration::from_secs(300),
    )
    .await?
    .expect("all three windows are current");
    assert!(
        go_usage::has_current_named_provenance_in_tx(
            &mut tx,
            turn.owner,
            "go-pi",
            current.snapshot.attempt,
        )
        .await?
    );
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn real_go_input_paid_pi_model_less_refusal_recovers_after_proof_and_continue() -> TestResult
{
    use crate::delivery::control::continue_queue;
    use crate::delivery::dispatch::BlockReason;
    use crate::model::PauseReason;
    use crate::quota_store::{EpisodeKind, ensure_active_episode_in_tx};

    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL],
    )
    .await?;
    let next = queue_named_continue_probe(&pool, &turn, "go-pi", "refused-next").await?;
    sqlx::query("update conversations set crunch_enabled=true where id=$1")
        .bind(turn.conversation)
        .execute(&pool)
        .await?;
    let started_at = Utc::now();
    let already_started = real_start_poll(
        &pool,
        turn.owner,
        turn.machine,
        "go-pi",
        started_at,
        REAL_CONNECTION,
    )
    .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from quota_episodes where owner_id=$1")
            .bind(turn.owner)
            .fetch_one(&pool)
            .await?,
        0
    );
    deliver_model_less_pi_refusal(&pool, &turn).await?;
    assert_pi_continue_cannot_dispatch(&pool, &turn).await?;

    let received_at = Utc::now();
    real_finish_poll(
        &pool,
        turn.owner,
        &already_started,
        Some((
            [10, 15, 20],
            [
                received_at + Duration::hours(4),
                received_at + Duration::days(6),
                received_at + Duration::days(20),
            ],
            received_at,
        )),
        received_at,
    )
    .await?;
    assert_pi_continue_cannot_dispatch(&pool, &turn).await?;

    let failed = real_start_poll(
        &pool,
        turn.owner,
        turn.machine,
        "go-pi",
        Utc::now(),
        REAL_CONNECTION,
    )
    .await?;
    real_finish_poll(&pool, turn.owner, &failed, None, Utc::now()).await?;
    assert_pi_continue_cannot_dispatch(&pool, &turn).await?;

    publish_eligible_pi_reading(&pool, &turn).await?;
    assert_named_pi_manual_pause(&pool, &turn, REAL_PAID_MODEL).await?;
    assert!(matches!(
        pi_recovery_dispatch(&pool, &turn).await?,
        DispatchOutcome::Blocked(reasons) if matches!(reasons.as_slice(), [BlockReason::Paused(_)])
    ));
    let (wake_jobs, wake_inputs, resume_pending): (i64, i64, bool) = sqlx::query_as(
        "select (select count(*) from scheduled_jobs where conversation_id=$1 and kind='wake'),
                (select count(*) from inputs where conversation_id=$1 and idempotency_key like 'wake:%'),
                resume_pending from conversations where id=$1",
    )
    .bind(turn.conversation).fetch_one(&pool).await?;
    assert_eq!((wake_jobs, wake_inputs, resume_pending), (0, 0, false));

    let continued = continue_queue(
        &pool,
        turn.owner,
        turn.conversation,
        "manual-continue",
        Uuid::now_v7(),
    )
    .await?;
    assert!(continued.remaining.is_empty());
    assert!(matches!(
        continued.removed.as_slice(),
        [PauseReason::LimitReached {
            resets_at: None,
            ..
        }]
    ));
    // Отказ в другом окне остаётся действующим даже после свежего снимка и Continue.
    let mut independent = crate::db::begin(&pool).await?;
    let pair = QuotaPair::new("opencode", "go-pi")?;
    let weekly = ensure_active_episode_in_tx(
        &mut independent,
        turn.owner,
        &pair,
        EpisodeKind::Quota,
        Window::Weekly,
        Some(Utc::now() + Duration::days(1)),
        Utc::now(),
    )
    .await?;
    assert_eq!(
        go_named::dispatch_named_next_in_tx(
            &mut independent,
            turn.conversation,
            recovery_gate(),
            Some(&real_named_context()),
            Uuid::now_v7(),
        )
        .await?,
        Some(DispatchOutcome::Blocked(vec![BlockReason::NamedBinding(
            "quota_unavailable"
        )]))
    );
    assert!(
        crate::quota_store::episode_in_tx(&mut independent, turn.owner, weekly.id)
            .await?
            .unwrap()
            .active
    );
    assert!(
        crate::quota_store::close_active_episode_in_tx(
            &mut independent,
            turn.owner,
            &pair,
            EpisodeKind::Quota,
            Window::Weekly,
            Utc::now(),
        )
        .await?
    );
    ensure_active_episode_in_tx(
        &mut independent,
        turn.owner,
        &pair,
        EpisodeKind::Quota,
        Window::Monthly,
        None,
        Utc::now(),
    )
    .await?;
    assert_eq!(
        go_named::dispatch_named_next_in_tx(
            &mut independent,
            turn.conversation,
            recovery_gate(),
            Some(&real_named_context()),
            Uuid::now_v7(),
        )
        .await?,
        Some(DispatchOutcome::Blocked(vec![BlockReason::NamedBinding(
            "quota_unavailable"
        )]))
    );
    independent.rollback().await?;
    let outcome = pi_recovery_dispatch(&pool, &turn).await?;
    assert!(
        matches!(outcome, DispatchOutcome::Dispatched { command_id, .. } if command_id == next.command_id),
        "current post-refusal proof and owner Continue must admit the paid input: {outcome:?}"
    );
    Ok(())
}

#[tokio::test]
async fn real_go_input_paid_pi_repeated_refusal_survives_stop_and_purge() -> TestResult {
    use crate::delivery::dispatch::BlockReason;

    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL],
    )
    .await?;
    let peer_seed = crate::testkit::Seed {
        owner_id: turn.owner,
        machine_id: turn.machine,
        conversation_id: crate::testkit::seed_conversation(&pool, turn.owner, turn.machine).await,
    };
    sqlx::query("update conversations set workdir='/tmp/peer' where id=$1")
        .bind(peer_seed.conversation_id)
        .execute(&pool)
        .await?;
    let peer = real_named_delivery_for_chat(
        &pool,
        &peer_seed,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        Utc::now() - Duration::seconds(15),
    )
    .await?;
    let next = queue_named_continue_probe(&pool, &turn, "go-pi", "primary-next").await?;
    deliver_model_less_pi_refusal(&pool, &turn).await?;
    publish_eligible_pi_reading(&pool, &turn).await?;
    deliver_model_less_pi_refusal(&pool, &peer).await?;
    crate::delivery::control::continue_queue(
        &pool,
        turn.owner,
        turn.conversation,
        "press-continue",
        Uuid::now_v7(),
    )
    .await?;
    crate::delivery::control::request_stop_execution(
        &pool,
        peer.owner,
        peer.conversation,
        false,
        "stop-peer",
        Uuid::now_v7(),
    )
    .await?;
    let blocked = DispatchOutcome::Blocked(vec![BlockReason::NamedBinding("quota_unavailable")]);
    assert_eq!(pi_recovery_dispatch(&pool, &turn).await?, blocked);
    for (state, outcome) in [
        (crate::model::ExecutionState::Stopping, None),
        (crate::model::ExecutionState::Stopped, Some("user_stop")),
    ] {
        crate::executions::set_state(&pool, peer.execution, state, outcome, Uuid::now_v7()).await?;
    }
    let temp = crate::testkit::scratch_dir()?;
    let (_config, store) = crate::testkit::test_blob_store(temp.path());
    crate::deletion::trash(
        &pool,
        peer.owner,
        peer.conversation,
        "trash-peer",
        Uuid::now_v7(),
    )
    .await?;
    crate::deletion::purge(
        &pool,
        store.as_ref(),
        peer.owner,
        peer.conversation,
        DateTime::<Utc>::MAX_UTC,
        "purge-peer",
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        !sqlx::query_scalar::<_, bool>("select exists(select 1 from conversations where id=$1)")
            .bind(peer.conversation)
            .fetch_one(&pool)
            .await?
    );
    assert_eq!(pi_recovery_dispatch(&pool, &turn).await?, blocked);

    let unrelated_machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'synthetic-other')")
        .bind(unrelated_machine)
        .bind(turn.owner)
        .execute(&pool)
        .await?;
    let unrelated = crate::testkit::Seed {
        owner_id: turn.owner,
        machine_id: unrelated_machine,
        conversation_id: crate::testkit::seed_conversation(&pool, turn.owner, unrelated_machine)
            .await,
    };
    let seed_at = Utc::now() - Duration::seconds(15);
    real_named_pair_for_delivery(
        &pool,
        &unrelated,
        "pi",
        "go-other",
        &[REAL_PAID_MODEL],
        seed_at,
    )
    .await?;
    real_named_delivery_for_chat(
        &pool,
        &unrelated,
        "pi",
        "go-other",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        seed_at,
    )
    .await?;

    publish_eligible_pi_reading(&pool, &turn).await?;
    let outcome = pi_recovery_dispatch(&pool, &turn).await?;
    assert!(
        matches!(outcome, DispatchOutcome::Dispatched { command_id, .. } if command_id == next.command_id),
        "only proof after the repeated refusal should let the sibling dispatch: {outcome:?}"
    );
    Ok(())
}

#[tokio::test]
async fn real_go_input_paid_pi_refusal_cannot_recover_in_another_activation() -> TestResult {
    use crate::delivery::dispatch::BlockReason;

    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL],
    )
    .await?;
    queue_named_continue_probe(&pool, &turn, "go-pi", "after-activation-change").await?;
    deliver_model_less_pi_refusal(&pool, &turn).await?;
    crate::delivery::control::continue_queue(
        &pool,
        turn.owner,
        turn.conversation,
        "manual-continue",
        Uuid::now_v7(),
    )
    .await?;
    let mut tx = crate::db::begin(&pool).await?;
    go_usage::lock_poll_pair_in_tx(&mut tx, turn.owner, "go-pi").await?;
    sqlx::query(
        "update quota_pair_lifecycle set confirmation_id=$2
          where owner_id=$1 and provider='opencode' and account='go-pi' and mode='named'",
    )
    .bind(turn.owner)
    .bind(Uuid::now_v7())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    publish_eligible_pi_reading(&pool, &turn).await?;
    assert_eq!(
        pi_recovery_dispatch(&pool, &turn).await?,
        DispatchOutcome::Blocked(vec![BlockReason::NamedBinding("quota_unavailable")]),
        "a successful poll in a different activation cannot verify the prior refusal"
    );
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn manual_pi_provenance_upgrade_preserves_ordinary_episodes_and_rejects_downgrade(
    pool: PgPool,
) -> TestResult {
    use crate::quota_store::{EpisodeKind, ensure_active_episode_in_tx};

    let through = |version| sqlx::migrate::Migrator {
        migrations: crate::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version <= version)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    let old = through(220);
    old.run(&pool).await?;
    let seed = crate::testkit::seed(&pool).await;
    let pair = QuotaPair::new("opencode", "go-pi")?;
    let mut tx = crate::db::begin(&pool).await?;
    for (window, reset) in [
        (Window::FiveHour, None),
        (Window::Weekly, Some(at(0) + Duration::days(5))),
    ] {
        ensure_active_episode_in_tx(
            &mut tx,
            seed.owner_id,
            &pair,
            EpisodeKind::Quota,
            window,
            reset,
            at(0),
        )
        .await?;
        record_episode_refusal_in_tx(&mut tx, seed.owner_id, &pair, window, at(1)).await?;
    }
    tx.commit().await?;

    let rows = "select to_jsonb(e) from quota_episodes e where owner_id=$1 order by window_kind";
    let before: Vec<serde_json::Value> = sqlx::query_scalar(rows)
        .bind(seed.owner_id)
        .fetch_all(&pool)
        .await?;
    through(221).run(&pool).await?;
    let after: Vec<serde_json::Value> = sqlx::query_scalar(rows)
        .bind(seed.owner_id)
        .fetch_all(&pool)
        .await?;
    assert_eq!(after, before);
    let provenance: i64 = sqlx::query_scalar("select count(*) from go_pi_manual_refusals")
        .fetch_one(&pool)
        .await?;
    assert_eq!(provenance, 0);
    let manual_pauses: i64 = sqlx::query_scalar("select count(*) from go_pi_manual_pauses")
        .fetch_one(&pool)
        .await?;
    assert_eq!(manual_pauses, 0);
    assert_eq!(
        crate::db::schema_newer_than(&pool, &old).await?,
        Some(crate::db::SchemaNewer { from: 221, to: 220 })
    );
    assert!(matches!(
        old.run(&pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(221))
    ));
    Ok(())
}

async fn finish_recovery_turn(pool: &PgPool, turn: &RealNamedDelivery) -> TestResult {
    assert_eq!(
        apply_sj(
            pool,
            turn.machine,
            journal_records(vec![
                (1, real_opened(turn)),
                (2, real_accepted(turn)),
                (3, real_finished(turn))
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    Ok(())
}

async fn rotate_recovery_source(
    pool: &PgPool,
    turn: &RealNamedDelivery,
    profile_id: Uuid,
) -> TestResult {
    real_declarations_for_source(
        pool,
        turn.owner,
        PollSource {
            machine_id: turn.machine,
            profile_id,
            binding_revision: Uuid::now_v7(),
        },
        &["pi"],
        "go-pi",
        &[REAL_PAID_MODEL],
        Utc::now(),
    )
    .await?;
    publish_eligible_pi_reading(pool, turn).await
}

#[tokio::test]
async fn real_go_input_paid_pi_recovers_then_dispatches_after_source_rotation() -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL],
    )
    .await?;
    let queued = queue_named_continue_probe(&pool, &turn, "go-pi", "before-rotation").await?;
    deliver_model_less_pi_refusal(&pool, &turn).await?;
    publish_eligible_pi_reading(&pool, &turn).await?;
    crate::delivery::control::continue_queue(
        &pool,
        turn.owner,
        turn.conversation,
        "before-rotation-continue",
        Uuid::now_v7(),
    )
    .await?;
    let DispatchOutcome::Dispatched {
        command_id,
        attempt,
        ..
    } = pi_recovery_dispatch(&pool, &turn).await?
    else {
        panic!("revision A must dispatch after proof and Continue");
    };
    assert_eq!(command_id, queued.command_id);
    let subsequent = RealNamedDelivery {
        command: command_id,
        attempt,
        ..turn
    };
    finish_recovery_turn(&pool, &subsequent).await?;
    for (state, outcome) in [
        (crate::model::ExecutionState::Stopping, None),
        (crate::model::ExecutionState::Stopped, Some("user_stop")),
    ] {
        crate::executions::set_state(&pool, subsequent.execution, state, outcome, Uuid::now_v7())
            .await?;
    }
    rotate_recovery_source(&pool, &subsequent, REAL_PROFILE).await?;
    // Старт снимает только служебные причины остановленного исполнения.
    crate::delivery::control::continue_queue(
        &pool,
        subsequent.owner,
        subsequent.conversation,
        "start-rotated-conversation",
        Uuid::now_v7(),
    )
    .await?;
    let seed = crate::testkit::Seed {
        owner_id: subsequent.owner,
        machine_id: subsequent.machine,
        conversation_id: subsequent.conversation,
    };
    let result = real_named_delivery_for_chat(
        &pool,
        &seed,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        Utc::now(),
    )
    .await;
    assert!(
        result.is_ok(),
        "verified recovery must not pin the pair to the superseded revision: {:?}",
        result.as_ref().err()
    );
    let rotated = result.expect("paid turn dispatched after rotation");
    finish_recovery_turn(&pool, &rotated).await?;
    let mut tx = crate::db::begin(&pool).await?;
    let revision: Uuid = sqlx::query_scalar(
        "select binding_revision from go_profile_sources where machine_id=$1 and account='go-pi'",
    )
    .bind(rotated.machine)
    .fetch_one(&mut *tx)
    .await?;
    let removed = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        rotated.owner,
        rotated.machine,
        REAL_CONNECTION,
        REAL_RESTORE,
        true,
        Some(&GoDeclarations {
            schema_version: canterlot_proto::go_declarations::SCHEMA_VERSION,
            ..Default::default()
        }),
        Utc::now(),
    )
    .await?;
    assert_eq!(removed, DeclarationOutcome::Cleared);
    let declarations: i64 = sqlx::query_scalar(
        "select count(*) from go_profile_sources where machine_id=$1 and account='go-pi'",
    )
    .bind(rotated.machine)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(declarations, 0);
    tx.commit().await?;
    real_declarations_for_source(
        &pool,
        rotated.owner,
        PollSource {
            machine_id: rotated.machine,
            profile_id: REAL_PROFILE,
            binding_revision: revision,
        },
        &["pi"],
        "go-pi",
        &[REAL_PAID_MODEL],
        Utc::now(),
    )
    .await?;
    publish_eligible_pi_reading(&pool, &rotated).await?;
    let queued =
        queue_named_continue_probe(&pool, &rotated, "go-pi", "after-declaration-restored").await?;
    assert!(matches!(
        pi_recovery_dispatch(&pool, &rotated).await?,
        DispatchOutcome::Dispatched { command_id, .. } if command_id == queued.command_id
    ));
    Ok(())
}

async fn late_pi_refusal_after_source_change(profile_id: Uuid) -> TestResult {
    use crate::delivery::dispatch::BlockReason;

    let pool = crate::testkit::db().await;
    let old = real_named_delivery(
        &pool,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL],
    )
    .await?;
    rotate_recovery_source(&pool, &old, profile_id).await?;
    let seed = crate::testkit::Seed {
        owner_id: old.owner,
        machine_id: old.machine,
        conversation_id: crate::testkit::seed_conversation(&pool, old.owner, old.machine).await,
    };
    sqlx::query("update conversations set workdir='/tmp/rotated' where id=$1")
        .bind(seed.conversation_id)
        .execute(&pool)
        .await?;
    let new = real_named_delivery_for_chat(
        &pool,
        &seed,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        Utc::now(),
    )
    .await?;
    finish_recovery_turn(&pool, &new).await?;
    let queued = queue_named_continue_probe(&pool, &new, "go-pi", "after-late-refusal").await?;
    deliver_model_less_pi_refusal(&pool, &old).await?;
    crate::delivery::control::continue_queue(
        &pool,
        old.owner,
        old.conversation,
        "continue-old-chat",
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(
        pi_recovery_dispatch(&pool, &new).await?,
        DispatchOutcome::Blocked(vec![BlockReason::NamedBinding("quota_unavailable")])
    );
    publish_eligible_pi_reading(&pool, &new).await?;
    let outcome = pi_recovery_dispatch(&pool, &new).await?;
    if profile_id != REAL_PROFILE {
        assert_eq!(
            outcome,
            DispatchOutcome::Blocked(vec![BlockReason::NamedBinding("quota_unavailable")]),
            "the same account label cannot prove recovery for a different profile"
        );
        return Ok(());
    }
    assert!(
        matches!(outcome, DispatchOutcome::Dispatched { command_id, .. } if command_id == queued.command_id),
        "only new proof from the rotated stable profile admits the paid input: {outcome:?}"
    );
    Ok(())
}

#[tokio::test]
async fn real_go_input_paid_pi_late_old_revision_refusal_needs_new_rotated_poll() -> TestResult {
    late_pi_refusal_after_source_change(REAL_PROFILE).await
}

#[tokio::test]
async fn real_go_input_paid_pi_different_profile_cannot_clear_late_refusal() -> TestResult {
    late_pi_refusal_after_source_change(Uuid::now_v7()).await
}

#[tokio::test]
async fn real_go_input_paid_pi_physical_relabel_preserves_manual_pause() -> TestResult {
    use crate::delivery::dispatch::BlockReason;
    use canterlot_proto::worker::v1::{HarnessInfo, MachineReport, ModelInfo};

    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL],
    )
    .await?;
    let report = |account: &str| MachineReport {
        harnesses: vec![HarnessInfo {
            harness: "pi".into(),
            provider: "pi".into(),
            title: "Pi".into(),
            account: account.into(),
            models: vec![ModelInfo {
                id: REAL_PAID_MODEL.into(),
                title: "Synthetic Go model".into(),
                efforts: vec!["medium".into()],
                ..Default::default()
            }],
            ..Default::default()
        }],
        go_declarations: Some(real_go_declarations(
            PollSource {
                machine_id: turn.machine,
                profile_id: REAL_PROFILE,
                binding_revision: REAL_REVISION,
            },
            &["pi"],
            "go-pi",
            &[REAL_PAID_MODEL],
        )),
        ..Default::default()
    };
    crate::machine_info::apply_report_with_origin(
        &pool,
        turn.owner,
        turn.machine,
        &report("physical-pi"),
        &[crate::session::CAPABILITY_GO_DECLARATIONS_V1.into()],
        Uuid::now_v7(),
        crate::machine_info::ReportOrigin::Direct(Some(REAL_CONNECTION)),
    )
    .await?;
    let queued = queue_named_continue_probe(&pool, &turn, "go-pi", "after-relabel").await?;
    deliver_model_less_pi_refusal(&pool, &turn).await?;
    publish_eligible_pi_reading(&pool, &turn).await?;
    crate::machine_info::apply_report_with_origin(
        &pool,
        turn.owner,
        turn.machine,
        &report("renamed-pi"),
        &[crate::session::CAPABILITY_GO_DECLARATIONS_V1.into()],
        Uuid::now_v7(),
        crate::machine_info::ReportOrigin::Direct(Some(REAL_CONNECTION)),
    )
    .await?;
    let accounts: (String, String) = sqlx::query_as(
        "select h.account,b.account from go_chat_bindings b
           join machine_harnesses h on h.machine_id=b.machine_id and h.harness=b.harness
          where b.conversation_id=$1",
    )
    .bind(turn.conversation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        (accounts.0.as_str(), accounts.1.as_str()),
        ("renamed-pi", "go-pi")
    );
    let outcome = pi_recovery_dispatch(&pool, &turn).await?;
    assert!(
        matches!(outcome, DispatchOutcome::Blocked(reasons) if matches!(reasons.as_slice(), [BlockReason::Paused(_)])),
        "physical relabel must preserve the named pause until Continue"
    );
    assert!(matches!(
        crate::crunch::resume_at_reset(
            &pool,
            turn.owner,
            turn.conversation,
            "attempt-auto-resume",
            &LimitsConfig::default(),
            Utc::now(),
            Uuid::now_v7(),
        )
        .await,
        Err(crate::crunch::CrunchError::InvalidState)
    ));
    crate::delivery::control::continue_queue(
        &pool,
        turn.owner,
        turn.conversation,
        "continue-after-relabel",
        Uuid::now_v7(),
    )
    .await?;
    assert!(matches!(
        pi_recovery_dispatch(&pool, &turn).await?,
        DispatchOutcome::Dispatched { command_id, .. } if command_id == queued.command_id
    ));
    Ok(())
}

async fn mixed_pi_refusal_requires_distinct_proof(manual_first: bool) -> TestResult {
    use crate::delivery::dispatch::BlockReason;

    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL],
    )
    .await?;
    real_declarations_for_source(
        &pool,
        turn.owner,
        PollSource {
            machine_id: turn.machine,
            profile_id: REAL_PROFILE,
            binding_revision: REAL_REVISION,
        },
        &["pi", "opencode"],
        "go-pi",
        &[REAL_PAID_MODEL],
        Utc::now(),
    )
    .await?;
    let seed = crate::testkit::Seed {
        owner_id: turn.owner,
        machine_id: turn.machine,
        conversation_id: crate::testkit::seed_conversation(&pool, turn.owner, turn.machine).await,
    };
    sqlx::query("update conversations set workdir='/tmp/timed' where id=$1")
        .bind(seed.conversation_id)
        .execute(&pool)
        .await?;
    let timed = real_named_delivery_for_chat(
        &pool,
        &seed,
        "opencode",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        Utc::now(),
    )
    .await?;
    let queued = queue_named_continue_probe(&pool, &turn, "go-pi", "after-mixed").await?;
    let started_at = millis(Utc::now());
    let in_flight = real_start_poll(
        &pool,
        turn.owner,
        turn.machine,
        "go-pi",
        started_at,
        REAL_CONNECTION,
    )
    .await?;
    let timed_reset = started_at - Duration::seconds(1);
    let timed_fact = async {
        let mut batch = real_pi_refusal_journal(&pool, &timed).await?;
        let Some(Body::LimitReached(fact)) = batch.records[0]
            .body
            .as_mut()
            .and_then(|body| body.body.as_mut())
        else {
            panic!("limit fact");
        };
        fact.provider = "opencode".into();
        fact.model = REAL_PAID_MODEL.into();
        fact.resets_at_ms = u64::try_from(timed_reset.timestamp_millis())?;
        batch
            .records
            .extend(journal_records(vec![(4, real_finished(&timed))]).records);
        assert_eq!(
            apply_sj(&pool, timed.machine, batch).await?,
            IngestOutcome::Committed { up_to_seq: 4 }
        );
        TestResult::Ok(())
    };
    if manual_first {
        deliver_model_less_pi_refusal(&pool, &turn).await?;
        timed_fact.await?;
    } else {
        timed_fact.await?;
        deliver_model_less_pi_refusal(&pool, &turn).await?;
    }
    for chat in [&turn, &timed] {
        crate::delivery::control::continue_queue(
            &pool,
            chat.owner,
            chat.conversation,
            &format!("continue-{}", chat.conversation),
            Uuid::now_v7(),
        )
        .await?;
    }
    // Воспроизводим совпадение сохранённых меток времени без ожидания часов.
    let timed_id: Uuid = sqlx::query_scalar(
        "update quota_episodes set last_refusal_at=$2
          where owner_id=$1 and subscription='opencode' and account='go-pi'
            and kind='quota' and state='active' and window_kind='five_hour' and resets_at=$3
          returning id",
    )
    .bind(turn.owner)
    .bind(started_at)
    .bind(timed_reset)
    .fetch_one(&pool)
    .await?;
    let received_at = Utc::now();
    real_finish_poll(
        &pool,
        turn.owner,
        &in_flight,
        Some((
            [10, 15, 20],
            [
                received_at + Duration::hours(4),
                received_at + Duration::days(6),
                received_at + Duration::days(20),
            ],
            received_at,
        )),
        received_at,
    )
    .await?;
    assert_eq!(
        pi_recovery_dispatch(&pool, &turn).await?,
        DispatchOutcome::Blocked(vec![BlockReason::NamedBinding("quota_unavailable")]),
        "mixed refusals must reject the already-started poll even at the timed boundary"
    );
    publish_eligible_pi_reading(&pool, &turn).await?;
    let active: (Uuid, DateTime<Utc>) = sqlx::query_as(
        "select id,resets_at from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='go-pi'
            and kind='quota' and state='active' and window_kind='five_hour'",
    )
    .bind(turn.owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(active, (timed_id, timed_reset));
    assert!(matches!(
        pi_recovery_dispatch(&pool, &turn).await?,
        DispatchOutcome::Dispatched { command_id, .. } if command_id == queued.command_id
    ));
    Ok(())
}

#[tokio::test]
async fn real_named_go_timed_then_manual_pi_refusal_needs_later_poll() -> TestResult {
    mixed_pi_refusal_requires_distinct_proof(false).await
}

#[tokio::test]
async fn real_named_go_manual_pi_then_timed_refusal_needs_later_poll() -> TestResult {
    mixed_pi_refusal_requires_distinct_proof(true).await
}

#[tokio::test]
async fn real_go_input_pi_ambiguous_refusal_and_pi_only_offering() -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL, REAL_FREE_MODEL],
    )
    .await?;
    let reset = millis(Utc::now() + Duration::hours(4));
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            journal_records(vec![
                (1, real_opened(&turn)),
                (
                    2,
                    Body::LimitReached(LimitReached {
                        execution_id: turn.execution.to_string(),
                        provider: "pi".into(),
                        window: LimitWindow::FiveHour as i32,
                        resets_at_ms: u64::try_from(reset.timestamp_millis()).unwrap(),
                        input_command_id: turn.command.to_string(),
                        account: "owner".into(),
                        model: String::new(),
                    }),
                ),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let episodes: i64 = sqlx::query_scalar(
        "select count(*) from quota_episodes
          where owner_id=$1 and subscription='opencode' and account='go-pi'",
    )
    .bind(turn.owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        episodes, 0,
        "ambiguous Pi refusal cannot establish paid quota"
    );
    let holds: serde_json::Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(turn.conversation)
            .fetch_one(&pool)
            .await?;
    assert_eq!(holds.as_array().map(Vec::len), Some(0));
    let pending: bool = sqlx::query_scalar(
        "select pending_refresh from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account='go-pi'",
    )
    .bind(turn.owner)
    .fetch_one(&pool)
    .await?;
    assert!(!pending);

    let mut conn = pool.acquire().await?;
    let offered = crate::limits::offered_accounts(&mut conn, turn.owner).await?;
    assert!(
        offered.contains(&("opencode".to_string(), "go-pi".to_string())),
        "Pi-only named pair must be offered for limits visibility: {offered:?}"
    );
    let offerings = crate::limits::offerings(&mut conn, Some(turn.owner), None).await?;
    assert!(offerings.iter().any(|o| {
        o.provider == "opencode" && o.account == "go-pi" && o.machine_id == turn.machine
    }));
    let shown = crate::limits::shown(&mut conn, turn.owner).await?;
    assert!(
        shown
            .iter()
            .any(|row| row.provider == "opencode" && row.account == "go-pi"),
        "Pi-only named pair must be visible in limits"
    );
    let snapshot = crate::quota_snapshot::load_snapshot_guarded_in_tx(&mut conn, turn.owner)
        .await?
        .expect("quota snapshot");
    assert!(
        !snapshot
            .local_source_accounts(turn.machine, "opencode")
            .iter()
            .any(|account| account == "go-pi"),
        "named pair must not leak into legacy local_source_accounts"
    );
    Ok(())
}

#[tokio::test]
async fn real_go_input_cancel_and_late_replay_do_not_duplicate_paid_counter() -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "opencode",
        "go-primary",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL, REAL_FREE_MODEL],
    )
    .await?;
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            journal_records(vec![
                (1, real_opened(&turn)),
                (2, real_accepted(&turn)),
                (3, real_finished(&turn)),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    // Второй ввод того же чата: отказ до передачи снимает назначение без счётчика.
    let second = {
        let mut conn = pool.acquire().await?;
        let launch = go_declarations::load_launch_set_in_tx(
            &mut conn,
            turn.owner,
            turn.machine,
            REAL_CONNECTION,
            REAL_RESTORE,
            "opencode",
            "go-primary",
        )
        .await?
        .expect("launch");
        let choice = AuthorizedGoChoice::new(
            turn.owner,
            turn.machine,
            "opencode",
            "go-primary",
            REAL_PROFILE,
            REAL_REVISION,
            launch.account_revision,
            launch.catalog_generation,
            REAL_PAID_MODEL,
            GoPricing::Paid,
        );
        let mut tx = crate::db::begin(&pool).await?;
        go_named::submit_input_in_tx(
            &mut tx,
            &crate::delivery::SubmitInput {
                owner_id: turn.owner,
                conversation_id: turn.conversation,
                idempotency_key: Uuid::now_v7().to_string(),
                content: vec![ContentBlock::Text {
                    text: "second".into(),
                }],
                received_at: Utc::now(),
                correlation_id: Uuid::now_v7(),
                origin: None,
            },
            &choice,
            Utc::now(),
            &real_owner_context(turn.owner),
        )
        .await?;
        tx.commit().await?;
        choice
    };
    let second_dispatch = crate::delivery::dispatch::dispatch_next_with_named_context(
        &pool,
        turn.conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
        },
        Some(real_named_context()),
        Uuid::now_v7(),
    )
    .await?;
    let DispatchOutcome::Dispatched {
        command_id: second_command,
        attempt: second_attempt,
        ..
    } = second_dispatch
    else {
        panic!("expected second named dispatch, got {second_dispatch:?}");
    };
    let _ = second;
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            journal_records(vec![
                (
                    1,
                    Body::JournalOpened(JournalOpened {
                        execution_id: turn.execution.to_string(),
                        generation: u64::try_from(turn.generation).unwrap(),
                        supervisor_protocol_version: 1,
                    }),
                ),
                (
                    2,
                    Body::InputRejected(InputRejected {
                        command_id: second_command.to_string(),
                        dispatch_attempt: u32::try_from(second_attempt).unwrap(),
                        reason: "cancelled".into(),
                    }),
                ),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let state: (String, Option<i64>) =
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(second_command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(state, ("cancelled".into(), None));
    // Поздний RunFinished отменённого хода не оживляет его и не двигает счётчик.
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            journal_records(vec![(
                1,
                Body::RunFinished(RunFinished {
                    execution_id: turn.execution.to_string(),
                    input_command_id: second_command.to_string(),
                    duration_ms: 1000,
                    machine_time_ms: 1300,
                    end: RunEnd::Completed as i32,
                    ..Default::default()
                }),
            )]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 1 }
    );
    let state: (String, Option<i64>) =
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(second_command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(state, ("cancelled".into(), None));
    let completion_seq: i64 = sqlx::query_scalar(
        "select completion_seq from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account='go-primary'",
    )
    .bind(turn.owner)
    .fetch_one(&pool)
    .await?;
    assert_eq!(completion_seq, 1);
    Ok(())
}

#[tokio::test]
async fn named_reserve_hold_and_verified_wake_do_not_require_legacy_binding() -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "opencode",
        "go-primary",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL, REAL_FREE_MODEL],
    )
    .await?;
    sqlx::query("update conversations set crunch_enabled=true, resume_pending=true where id=$1")
        .bind(turn.conversation)
        .execute(&pool)
        .await?;
    let now = Utc::now() + Duration::seconds(1);
    real_publish_snapshot(
        &pool,
        turn.owner,
        turn.machine,
        "go-primary",
        [10, 96, 10],
        [
            now + Duration::hours(4),
            now + Duration::days(3),
            now + Duration::days(20),
        ],
        now,
        now + Duration::seconds(1),
        now + Duration::seconds(2),
    )
    .await?;
    {
        let mut tx = crate::db::begin(&pool).await?;
        crate::crunch::apply_weekly_rule_in_tx(
            &mut tx,
            turn.owner,
            "opencode",
            "go-primary",
            &LimitsConfig::default(),
            now + Duration::seconds(3),
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
    }
    let holds: serde_json::Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(turn.conversation)
            .fetch_one(&pool)
            .await?;
    assert!(
        holds.to_string().contains("weekly_reserve")
            && holds.to_string().contains("\"account\":\"go-primary\""),
        "named conversation must enter weekly reserve hold: {holds}"
    );
    let low = now + Duration::seconds(10);
    real_publish_snapshot(
        &pool,
        turn.owner,
        turn.machine,
        "go-primary",
        [5, 10, 5],
        [
            low + Duration::hours(4),
            low + Duration::days(4),
            low + Duration::days(20),
        ],
        low,
        low + Duration::seconds(1),
        low + Duration::seconds(2),
    )
    .await?;
    {
        let mut tx = crate::db::begin(&pool).await?;
        crate::crunch::apply_weekly_rule_in_tx(
            &mut tx,
            turn.owner,
            "opencode",
            "go-primary",
            &LimitsConfig::default(),
            low + Duration::seconds(3),
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
    }
    let holds: serde_json::Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(turn.conversation)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        holds.as_array().map(Vec::len),
        Some(0),
        "reserve hold must be released"
    );
    let wake: (Uuid, serde_json::Value, DateTime<Utc>) = sqlx::query_as(
        "select id, payload, run_at from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
            and payload->>'hold_key'=$2
          order by created_at desc, id desc limit 1",
    )
    .bind(turn.conversation)
    .bind(format!("weekly:opencode@{}", "go-primary"))
    .fetch_one(&pool)
    .await?;
    let (job_id, payload, run_at) = wake;
    assert_eq!(payload["verified"], serde_json::json!(true));
    let rechecks: i64 =
        sqlx::query_scalar("select count(*) from quota_wake_rechecks where job_id=$1")
            .bind(job_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        rechecks, 0,
        "named wake must not require legacy BindingIdentity"
    );
    // Выключение «кранча» после планирования доказывает, что именованное пробуждение
    // не зависит от старой проверки привязки и не подменяется обычным путём.
    sqlx::query("update conversations set crunch_enabled=false where id=$1")
        .bind(turn.conversation)
        .execute(&pool)
        .await?;
    let mut tx = crate::db::begin(&pool).await?;
    let outcome = crate::crunch::handle_wake_in_tx(
        &mut tx,
        &crate::scheduler::ClaimedJob {
            id: job_id,
            kind: crate::scheduler::JobKind::Wake,
            owner_id: turn.owner,
            conversation_id: Some(turn.conversation),
            run_at,
            payload,
            attempts: 0,
        },
        &LimitsConfig::default(),
        run_at + Duration::seconds(1),
        Uuid::now_v7(),
    )
    .await?;
    tx.commit().await?;
    assert!(
        matches!(
            outcome,
            crate::crunch::JobOutcome::Cancelled("not_resumable")
        ),
        "named verified wake must not fail on legacy binding resolution: {outcome:?}"
    );
    Ok(())
}

struct DenyRealAuthority;

impl go_named::NamedAuthority for DenyRealAuthority {
    fn authorize<'a>(
        &'a self,
        _conn: &'a mut sqlx::PgConnection,
        _conversation_id: Uuid,
        _choice: &'a AuthorizedGoChoice,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), go_named::NamedError>> + Send + 'a>,
    > {
        Box::pin(async { Err(go_named::NamedError::PolicyDenied("revoked")) })
    }

    fn resolve_price<'a>(
        &'a self,
        _conn: &'a mut sqlx::PgConnection,
        _owner_id: Uuid,
        model: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<GoPricing, go_named::NamedError>> + Send + 'a>,
    > {
        Box::pin(async move {
            Ok(if model.ends_with("-free") {
                GoPricing::Free
            } else {
                GoPricing::Paid
            })
        })
    }
}

struct WrongPriceRealAuthority;

impl go_named::NamedAuthority for WrongPriceRealAuthority {
    fn authorize<'a>(
        &'a self,
        _conn: &'a mut sqlx::PgConnection,
        _conversation_id: Uuid,
        _choice: &'a AuthorizedGoChoice,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), go_named::NamedError>> + Send + 'a>,
    > {
        Box::pin(async { Ok(()) })
    }

    fn resolve_price<'a>(
        &'a self,
        _conn: &'a mut sqlx::PgConnection,
        _owner_id: Uuid,
        model: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<GoPricing, go_named::NamedError>> + Send + 'a>,
    > {
        Box::pin(async move {
            Ok(if model.ends_with("-free") {
                GoPricing::Paid
            } else {
                GoPricing::Free
            })
        })
    }
}

struct RealRefusedWake {
    turn: RealNamedDelivery,
    job: crate::scheduler::ClaimedJob,
    old_reset: DateTime<Utc>,
}

async fn real_named_turn_for_wake(pool: &PgPool) -> ValueResult<RealNamedDelivery> {
    let turn = real_named_delivery(
        pool,
        "opencode",
        "go-primary",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL, REAL_FREE_MODEL],
    )
    .await?;
    sqlx::query("update conversations set crunch_enabled=true, resume_pending=true where id=$1")
        .bind(turn.conversation)
        .execute(pool)
        .await?;
    Ok(turn)
}

async fn real_apply_named_refusal(
    pool: &PgPool,
    turn: &RealNamedDelivery,
    old_reset: DateTime<Utc>,
) -> ValueResult<crate::scheduler::ClaimedJob> {
    named_limit_for_wake(pool, turn, old_reset, true).await
}

async fn named_limit_for_wake(
    pool: &PgPool,
    turn: &RealNamedDelivery,
    old_reset: DateTime<Utc>,
    finish: bool,
) -> ValueResult<crate::scheduler::ClaimedJob> {
    let resets_ms = u64::try_from(old_reset.timestamp_millis()).unwrap();
    let mut records = vec![
        (1, real_opened(turn)),
        (2, real_accepted(turn)),
        (
            3,
            Body::LimitReached(LimitReached {
                execution_id: turn.execution.to_string(),
                provider: "opencode".into(),
                window: LimitWindow::FiveHour as i32,
                resets_at_ms: resets_ms,
                input_command_id: turn.command.to_string(),
                account: "raw-account".into(),
                model: REAL_PAID_MODEL.into(),
            }),
        ),
    ];
    if finish {
        records.push((4, real_finished(turn)));
    }
    let up_to_seq = records.len() as u64;
    assert_eq!(
        apply_sj(pool, turn.machine, journal_records(records)).await?,
        IngestOutcome::Committed { up_to_seq }
    );
    let (id, payload, run_at, attempts): (Uuid, serde_json::Value, DateTime<Utc>, i32) =
        sqlx::query_as(
            "select id, payload, run_at, attempts from scheduled_jobs
          where conversation_id=$1 and kind='wake' and state='pending'
          order by created_at desc, id desc limit 1",
        )
        .bind(turn.conversation)
        .fetch_one(pool)
        .await?;
    Ok(crate::scheduler::ClaimedJob {
        id,
        kind: crate::scheduler::JobKind::Wake,
        owner_id: turn.owner,
        conversation_id: Some(turn.conversation),
        run_at,
        payload,
        attempts,
    })
}

async fn real_refused_wake(pool: &PgPool) -> ValueResult<RealRefusedWake> {
    let turn = real_named_turn_for_wake(pool).await?;
    let old_reset = Utc::now() - Duration::seconds(60);
    let job = real_apply_named_refusal(pool, &turn, old_reset).await?;
    Ok(RealRefusedWake {
        turn,
        job,
        old_reset,
    })
}

async fn real_publish_reset_proof(pool: &PgPool, wake: &RealRefusedWake) -> TestResult {
    let started = Utc::now();
    assert!(started > wake.old_reset);
    real_publish_snapshot(
        pool,
        wake.turn.owner,
        wake.turn.machine,
        "go-primary",
        [10, 15, 20],
        [
            started + Duration::hours(4),
            started + Duration::days(6),
            started + Duration::days(20),
        ],
        started,
        started,
        started,
    )
    .await?;
    Ok(())
}

async fn real_run_wake(
    pool: &PgPool,
    wake: &RealRefusedWake,
    context: Option<&go_named::NamedValidationContext>,
    at_now: DateTime<Utc>,
    commit: bool,
) -> ValueResult<crate::crunch::JobOutcome> {
    let mut tx = crate::db::begin(pool).await?;
    let outcome = crate::crunch::handle_wake_in_tx_with_named_context(
        &mut tx,
        &wake.job,
        &LimitsConfig::default(),
        at_now,
        Uuid::now_v7(),
        context,
    )
    .await?;
    if commit {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    Ok(outcome)
}

async fn real_wake_input_count(pool: &PgPool, wake: &RealRefusedWake) -> i64 {
    sqlx::query_scalar(
        "select count(*) from inputs
          where conversation_id=$1 and idempotency_key=$2",
    )
    .bind(wake.turn.conversation)
    .bind(format!("wake:{}", wake.job.id))
    .fetch_one(pool)
    .await
    .unwrap_or(-1)
}

async fn real_wake_hold_present(pool: &PgPool, wake: &RealRefusedWake) -> bool {
    let holds: serde_json::Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(wake.turn.conversation)
            .fetch_one(pool)
            .await
            .unwrap_or(serde_json::Value::Null);
    holds.to_string().contains("quota_exhausted")
}

#[tokio::test]
async fn named_wake_after_refusal_proven_reset_delivers_one_named_continuation() -> TestResult {
    let pool = crate::testkit::db().await;
    let wake = real_refused_wake(&pool).await?;
    assert!(real_wake_hold_present(&pool, &wake).await);
    let resume_pending: bool =
        sqlx::query_scalar("select resume_pending from conversations where id=$1")
            .bind(wake.turn.conversation)
            .fetch_one(&pool)
            .await?;
    assert!(resume_pending);
    real_publish_reset_proof(&pool, &wake).await?;

    // Недоступная машина и разорванное соединение не создают ввод.
    let unavailable_at = Utc::now();
    let outcome = real_run_wake(&pool, &wake, None, unavailable_at, true).await?;
    assert!(
        matches!(
            &outcome,
            crate::crunch::JobOutcome::Retry { at, poll: false }
                if *at >= unavailable_at + Duration::seconds(5)
        ),
        "unavailable named worker must retry with backoff: {outcome:?}"
    );
    assert_eq!(real_wake_input_count(&pool, &wake).await, 0);
    assert!(real_wake_hold_present(&pool, &wake).await);

    let wrong_connection = go_named::NamedValidationContext::with_authority(
        Uuid::now_v7(),
        REAL_RESTORE,
        StdDuration::from_secs(300),
        std::sync::Arc::new(PolicyNamedAuthority::new(real_price_book())),
    );
    let outcome = real_run_wake(&pool, &wake, Some(&wrong_connection), Utc::now(), true).await?;
    assert!(
        matches!(
            outcome,
            crate::crunch::JobOutcome::Retry { poll: false, .. }
        ),
        "disconnected named context must retry without input: {outcome:?}"
    );
    assert_eq!(real_wake_input_count(&pool, &wake).await, 0);
    assert!(real_wake_hold_present(&pool, &wake).await);

    let context = real_named_context();
    // Откат успешного пробуждения не оставляет ни намерения, ни ввода.
    let outcome = real_run_wake(&pool, &wake, Some(&context), Utc::now(), false).await?;
    let crate::crunch::JobOutcome::Done(result) = &outcome else {
        panic!("expected named wake done, got {outcome:?}");
    };
    assert!(result["input_id"].is_string());
    assert!(result["skipped"].is_null());
    assert_eq!(real_wake_input_count(&pool, &wake).await, 0);
    assert!(real_wake_hold_present(&pool, &wake).await);

    // Фиксация транзакции ставит ровно одно именованное продолжение.
    let outcome = real_run_wake(&pool, &wake, Some(&context), Utc::now(), true).await?;
    let crate::crunch::JobOutcome::Done(result) = &outcome else {
        panic!("expected named wake done, got {outcome:?}");
    };
    let wake_input = sqlx::query_as::<_, (Uuid, String)>(
        "select id, state from inputs
          where conversation_id=$1 and idempotency_key=$2",
    )
    .bind(wake.turn.conversation)
    .bind(format!("wake:{}", wake.job.id))
    .fetch_one(&pool)
    .await?;
    assert_eq!(wake_input.1, "queued");
    assert_eq!(
        result["input_id"].as_str(),
        Some(wake_input.0.to_string().as_str())
    );
    assert_eq!(real_wake_input_count(&pool, &wake).await, 1);
    assert!(!real_wake_hold_present(&pool, &wake).await);
    let resume_pending: bool =
        sqlx::query_scalar("select resume_pending from conversations where id=$1")
            .bind(wake.turn.conversation)
            .fetch_one(&pool)
            .await?;
    assert!(!resume_pending);

    // Повтор задания после фиксации не создаёт второй ввод или команду.
    let outcome = real_run_wake(&pool, &wake, Some(&context), Utc::now(), true).await?;
    assert!(
        matches!(
            outcome,
            crate::crunch::JobOutcome::Cancelled("stale_epoch" | "hold_gone")
        ),
        "restart must not continue an already consumed wake: {outcome:?}"
    );
    assert_eq!(real_wake_input_count(&pool, &wake).await, 1);

    // Продолжение выдаётся существующим именованным путём с точной привязкой.
    let dispatched = crate::delivery::dispatch::dispatch_next_with_named_context(
        &pool,
        wake.turn.conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
        },
        Some(context.clone()),
        Uuid::now_v7(),
    )
    .await?;
    let DispatchOutcome::Dispatched {
        input_id,
        command_id: wake_command,
        attempt,
        execution_id,
        generation,
        ..
    } = dispatched
    else {
        panic!("expected named wake dispatch, got {dispatched:?}");
    };
    assert_eq!(input_id, wake_input.0);
    assert_eq!(execution_id, wake.turn.execution);
    assert_eq!(generation, wake.turn.generation);
    assert_eq!(attempt, 1);
    let binding = {
        let mut conn = pool.acquire().await?;
        go_named::command_binding_in_tx(&mut conn, wake_command)
            .await?
            .expect("wake command binding")
    };
    assert_eq!(binding.kind, "go_input");
    assert_eq!(binding.account, "go-primary");
    assert_eq!(binding.profile_id, REAL_PROFILE);
    assert_eq!(binding.binding_revision, REAL_REVISION);
    assert_eq!(binding.model, REAL_PAID_MODEL);
    assert_eq!(binding.pricing, "paid");

    // Захват outbox и неясное принятие не приводят ко второй отправке пробуждения.
    let row: crate::outbox::CommandRow = sqlx::query_as(
        "select id, machine_id, conversation_id, execution_id, execution_generation,
                kind, payload, dispatch_attempt
           from commands where id=$1",
    )
    .bind(wake_command)
    .fetch_one(&pool)
    .await?;
    let capabilities = vec!["pilot_v1".to_owned(), "go_execution_v1".to_owned()];
    assert!(
        crate::outbox::claim_for_send_for_named_context(
            &pool,
            &row,
            &capabilities,
            context.clone(),
        )
        .await?
        .is_some(),
        "wake continuation must be claimable for its session"
    );
    crate::delivery::receipts::apply_input_receipt(
        &pool,
        wake_command,
        1,
        crate::delivery::receipts::InputReceipt::TransmissionStarted,
        Uuid::now_v7(),
    )
    .await?;
    crate::delivery::receipts::apply_input_receipt(
        &pool,
        wake_command,
        1,
        crate::delivery::receipts::InputReceipt::AcceptanceUndetermined,
        Uuid::now_v7(),
    )
    .await?;
    let state: (String, Option<i64>) =
        sqlx::query_as("select state, completion_seq from quota_turn_assignments where turn_id=$1")
            .bind(wake_command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(state, ("uncertain".into(), None));
    let outcome = real_run_wake(&pool, &wake, Some(&context), Utc::now(), true).await?;
    assert!(
        matches!(
            outcome,
            crate::crunch::JobOutcome::Cancelled("stale_epoch" | "hold_gone")
        ),
        "restart after uncertain acceptance must not add another input: {outcome:?}"
    );
    assert_eq!(real_wake_input_count(&pool, &wake).await, 1);
    let again = crate::delivery::dispatch::dispatch_next_with_named_context(
        &pool,
        wake.turn.conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: capabilities,
        },
        Some(context),
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        !matches!(again, DispatchOutcome::Dispatched { .. }),
        "uncertain wake must not dispatch a second send: {again:?}"
    );
    let commands: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='go_input'",
    )
    .bind(wake.turn.conversation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(commands, 2, "initial input and one wake continuation only");
    Ok(())
}

mod preclaim_wake;

async fn fire_named_wake_with_policy(
    pool: &PgPool,
    wake: &RealRefusedWake,
) -> ValueResult<(crate::session::TestLease, go_named::NamedValidationContext)> {
    let registry = crate::session::Registry::new(crate::config::HubTimers::default());
    let lease = registry.connect_for_tests(
        wake.turn.machine,
        &["pilot_v1".to_owned(), "go_execution_v1".to_owned()],
    );
    let connection = registry
        .connection_id(wake.turn.machine)
        .expect("test connection");
    sqlx::query("update go_profile_sources set connection_id=$2 where machine_id=$1")
        .bind(wake.turn.machine)
        .bind(connection)
        .execute(pool)
        .await?;
    sqlx::query("update go_launch_declarations set connection_id=$2 where machine_id=$1")
        .bind(wake.turn.machine)
        .bind(connection)
        .execute(pool)
        .await?;
    let started = Utc::now();
    real_publish_snapshot_on(
        pool,
        wake.turn.owner,
        wake.turn.machine,
        "go-primary",
        RealSnapshot {
            percents: [10, 15, 20],
            resets: [
                started + Duration::hours(4),
                started + Duration::days(6),
                started + Duration::days(20),
            ],
            started_at: started,
            fetched_at: started,
            received_at: started,
        },
        connection,
    )
    .await?;
    let dispatcher = crate::dispatcher::Dispatcher::channel().0;
    let scheduler = crate::scheduler::Scheduler::new(pool.clone(), dispatcher, Default::default())
        .with_limits(registry.clone(), LimitsConfig::default())
        .with_named_authority(std::sync::Arc::new(PolicyNamedAuthority::new(
            real_price_book(),
        )));
    let now = wake.job.run_at.max(Utc::now() + Duration::seconds(1));
    let _report = scheduler.tick(now).await?;
    let context = go_named::NamedValidationContext::with_authority(
        connection,
        REAL_RESTORE,
        StdDuration::from_secs(300),
        std::sync::Arc::new(PolicyNamedAuthority::new(real_price_book())),
    );
    Ok((lease, context))
}

#[tokio::test]
async fn named_wake_scheduler_with_policy_authority_issues_exact_once_and_claims() -> TestResult {
    let pool = crate::testkit::db().await;
    let wake = real_refused_wake(&pool).await?;
    let (_lease, context) = fire_named_wake_with_policy(&pool, &wake).await?;
    let wake_input = sqlx::query_as::<_, (Uuid, String, Uuid)>(
        "select i.id, i.state, i.command_id from inputs i
          where i.conversation_id=$1 and i.idempotency_key=$2",
    )
    .bind(wake.turn.conversation)
    .bind(format!("wake:{}", wake.job.id))
    .fetch_one(&pool)
    .await?;
    assert_eq!(wake_input.1, "queued");
    assert_eq!(real_wake_input_count(&pool, &wake).await, 1);
    assert!(!real_wake_hold_present(&pool, &wake).await);
    let policy: (String, String, String, Option<Uuid>) = sqlx::query_as(
        "select actor, origin, intent, approval_id from go_command_policies where command_id=$1",
    )
    .bind(wake_input.2)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        policy,
        (
            "owner".into(),
            "continuation".into(),
            "explicit".into(),
            None
        )
    );
    let dispatched = crate::delivery::dispatch::dispatch_next_with_named_context(
        &pool,
        wake.turn.conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
        },
        Some(context.clone()),
        Uuid::now_v7(),
    )
    .await?;
    let DispatchOutcome::Dispatched { command_id, .. } = dispatched else {
        panic!("expected scheduler wake dispatch, got {dispatched:?}");
    };
    assert_eq!(command_id, wake_input.2);
    let row: crate::outbox::CommandRow = sqlx::query_as(
        "select id, machine_id, conversation_id, execution_id, execution_generation,
                kind, payload, dispatch_attempt
           from commands where id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await?;
    let capabilities = vec!["pilot_v1".to_owned(), "go_execution_v1".to_owned()];
    assert!(
        crate::outbox::claim_for_send_for_named_context(&pool, &row, &capabilities, context)
            .await?
            .is_some(),
        "scheduler wake continuation must be claimable with real policy authority"
    );
    Ok(())
}

#[tokio::test]
async fn named_wake_owner_queued_input_wins_without_wake_turn() -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_turn_for_wake(&pool).await?;
    let launch = {
        let mut conn = pool.acquire().await?;
        go_declarations::load_launch_set_in_tx(
            &mut conn,
            turn.owner,
            turn.machine,
            REAL_CONNECTION,
            REAL_RESTORE,
            "opencode",
            "go-primary",
        )
        .await?
        .expect("named launch")
    };
    let choice = AuthorizedGoChoice::new(
        turn.owner,
        turn.machine,
        "opencode",
        "go-primary",
        REAL_PROFILE,
        REAL_REVISION,
        launch.account_revision,
        launch.catalog_generation,
        REAL_PAID_MODEL,
        GoPricing::Paid,
    );
    let context = real_owner_context(turn.owner);
    let owner_input = {
        let mut tx = crate::db::begin(&pool).await?;
        let submitted = go_named::submit_input_in_tx(
            &mut tx,
            &crate::delivery::SubmitInput {
                owner_id: turn.owner,
                conversation_id: turn.conversation,
                idempotency_key: "owner-before-wake".into(),
                content: vec![ContentBlock::Text {
                    text: "owner queued".into(),
                }],
                received_at: Utc::now(),
                correlation_id: Uuid::now_v7(),
                origin: None,
            },
            &choice,
            Utc::now(),
            &context,
        )
        .await?;
        tx.commit().await?;
        submitted
    };
    let old_reset = Utc::now() - Duration::seconds(60);
    let job = real_apply_named_refusal(&pool, &turn, old_reset).await?;
    let wake = RealRefusedWake {
        turn,
        job,
        old_reset,
    };
    real_publish_reset_proof(&pool, &wake).await?;
    let outcome = real_run_wake(&pool, &wake, Some(&context), Utc::now(), true).await?;
    let crate::crunch::JobOutcome::Done(result) = &outcome else {
        panic!("expected owner priority skip, got {outcome:?}");
    };
    assert_eq!(result["skipped"], serde_json::json!("queue_not_empty"));
    assert!(result["input_id"].is_null());
    assert_eq!(real_wake_input_count(&pool, &wake).await, 0);
    let dispatched = crate::delivery::dispatch::dispatch_next_with_named_context(
        &pool,
        wake.turn.conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
        },
        Some(context),
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        matches!(
            dispatched,
            DispatchOutcome::Dispatched {
                command_id,
                input_id,
                ..
            } if command_id == owner_input.command_id && input_id == owner_input.input_id
        ),
        "owner input must dispatch instead of wake turn: {dispatched:?}"
    );
    Ok(())
}

#[tokio::test]
async fn named_wake_respects_pause_reserve_and_denied_permissions() -> TestResult {
    let pool = crate::testkit::db().await;
    let wake = real_refused_wake(&pool).await?;
    real_publish_reset_proof(&pool, &wake).await?;
    let context = real_named_context();

    // Настоящая пауза не снимается успешным показанием сброса.
    let pause = serde_json::to_string(&vec![crate::model::PauseReason::UserStop])?;
    sqlx::query("update queue_state set pause_reasons=$2::jsonb where conversation_id=$1")
        .bind(wake.turn.conversation)
        .bind(&pause)
        .execute(&pool)
        .await?;
    let outcome = real_run_wake(&pool, &wake, Some(&context), Utc::now(), true).await?;
    let crate::crunch::JobOutcome::Done(result) = &outcome else {
        panic!("expected paused skip, got {outcome:?}");
    };
    assert_eq!(result["skipped"], serde_json::json!("paused"));
    assert!(result["input_id"].is_null());
    assert_eq!(real_wake_input_count(&pool, &wake).await, 0);
    let pauses: serde_json::Value =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(wake.turn.conversation)
            .fetch_one(&pool)
            .await?;
    assert!(
        pauses.to_string().contains("user_stop"),
        "pause must remain after reading: {pauses}"
    );
    Ok(())
}

#[tokio::test]
async fn named_wake_respects_weekly_reserve_without_clearing_it() -> TestResult {
    let pool = crate::testkit::db().await;
    let wake = real_refused_wake(&pool).await?;
    real_publish_reset_proof(&pool, &wake).await?;
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_reserve_active,weekly_reserve_resets_at)
         values('opencode','go-primary',true,$1)
         on conflict(provider,account) do update set
           weekly_reserve_active=true,
           weekly_reserve_resets_at=excluded.weekly_reserve_resets_at",
    )
    .bind(Utc::now() + Duration::days(5))
    .execute(&pool)
    .await?;
    let outcome =
        real_run_wake(&pool, &wake, Some(&real_named_context()), Utc::now(), true).await?;
    let crate::crunch::JobOutcome::Done(result) = &outcome else {
        panic!("expected reserve skip, got {outcome:?}");
    };
    assert_eq!(result["skipped"], serde_json::json!("weekly_reserve"));
    assert_eq!(real_wake_input_count(&pool, &wake).await, 0);
    let active: bool = sqlx::query_scalar(
        "select weekly_reserve_active from provider_limits
          where provider='opencode' and account='go-primary'",
    )
    .fetch_one(&pool)
    .await?;
    assert!(active, "reading must not clear the weekly reserve");
    Ok(())
}

#[tokio::test]
async fn named_wake_denied_or_mispriced_authority_keeps_hold_without_input() -> TestResult {
    let pool = crate::testkit::db().await;
    let wake = real_refused_wake(&pool).await?;
    real_publish_reset_proof(&pool, &wake).await?;
    for authority in [
        std::sync::Arc::new(DenyRealAuthority) as std::sync::Arc<dyn go_named::NamedAuthority>,
        std::sync::Arc::new(WrongPriceRealAuthority)
            as std::sync::Arc<dyn go_named::NamedAuthority>,
    ] {
        let context = go_named::NamedValidationContext::with_authority(
            REAL_CONNECTION,
            REAL_RESTORE,
            StdDuration::from_secs(300),
            authority,
        );
        let now = Utc::now();
        let outcome = real_run_wake(&pool, &wake, Some(&context), now, true).await?;
        assert!(
            matches!(
                &outcome,
                crate::crunch::JobOutcome::Retry { at, poll: false }
                    if *at >= now + Duration::seconds(5)
            ),
            "denied/mispriced authority must retry safely: {outcome:?}"
        );
        assert_eq!(real_wake_input_count(&pool, &wake).await, 0);
        assert!(real_wake_hold_present(&pool, &wake).await);
        let resume_pending: bool =
            sqlx::query_scalar("select resume_pending from conversations where id=$1")
                .bind(wake.turn.conversation)
                .fetch_one(&pool)
                .await?;
        assert!(resume_pending, "pending intent must survive refusal");
    }
    Ok(())
}

#[tokio::test]
async fn named_wake_late_refusal_invalidates_reset_proof_until_new_poll() -> TestResult {
    let pool = crate::testkit::db().await;
    let wake = real_refused_wake(&pool).await?;
    real_publish_reset_proof(&pool, &wake).await?;
    let resets_ms = u64::try_from(wake.old_reset.timestamp_millis()).unwrap();
    assert_eq!(
        apply_sj(
            &pool,
            wake.turn.machine,
            journal_records(vec![
                (1, real_opened(&wake.turn)),
                (
                    2,
                    Body::LimitReached(LimitReached {
                        execution_id: wake.turn.execution.to_string(),
                        provider: "opencode".into(),
                        window: LimitWindow::FiveHour as i32,
                        resets_at_ms: resets_ms,
                        input_command_id: wake.turn.command.to_string(),
                        account: "raw-account".into(),
                        model: REAL_PAID_MODEL.into(),
                    }),
                ),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let context = real_named_context();
    let outcome = real_run_wake(&pool, &wake, Some(&context), Utc::now(), true).await?;
    assert!(
        matches!(
            outcome,
            crate::crunch::JobOutcome::Retry { poll: false, .. }
        ),
        "late refusal must invalidate the earlier reset proof: {outcome:?}"
    );
    assert_eq!(real_wake_input_count(&pool, &wake).await, 0);
    assert!(real_wake_hold_present(&pool, &wake).await);

    real_publish_reset_proof(&pool, &wake).await?;
    let outcome = real_run_wake(&pool, &wake, Some(&context), Utc::now(), true).await?;
    let crate::crunch::JobOutcome::Done(result) = &outcome else {
        panic!("expected fresh named wake, got {outcome:?}");
    };
    assert!(result["input_id"].is_string());
    assert_eq!(real_wake_input_count(&pool, &wake).await, 1);
    assert!(!real_wake_hold_present(&pool, &wake).await);
    Ok(())
}

#[tokio::test]
async fn named_refusal_physical_provider_mismatch_does_not_fall_through() -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL, REAL_FREE_MODEL],
    )
    .await?;
    let old_reset = Utc::now() + Duration::hours(2);
    let resets_ms = u64::try_from(old_reset.timestamp_millis()).unwrap();
    let result = {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(turn.machine.as_bytes()).to_vec();
        Ingest::new(pool.clone())
            .apply_batch(
                turn.machine,
                &digest,
                JournalKind::Sj,
                &journal_records(vec![
                    (1, real_opened(&turn)),
                    (
                        2,
                        Body::LimitReached(LimitReached {
                            execution_id: turn.execution.to_string(),
                            provider: "opencode".into(),
                            window: LimitWindow::FiveHour as i32,
                            resets_at_ms: resets_ms,
                            input_command_id: turn.command.to_string(),
                            account: "raw-account".into(),
                            model: REAL_PAID_MODEL.into(),
                        }),
                    ),
                ]),
            )
            .await
    };
    assert!(
        matches!(result, Err(crate::ingest::IngestError::InvalidRecord)),
        "physical provider mismatch must be rejected, got {result:?}"
    );
    let holds: serde_json::Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(turn.conversation)
            .fetch_one(&pool)
            .await?;
    assert_eq!(holds.as_array().map(Vec::len), Some(0));
    Ok(())
}

async fn real_choice_for(
    pool: &PgPool,
    turn: &RealNamedDelivery,
    model: &str,
    pricing: GoPricing,
) -> ValueResult<AuthorizedGoChoice> {
    let mut conn = pool.acquire().await?;
    let chat = go_named::chat_binding_in_tx(&mut conn, turn.conversation)
        .await?
        .expect("named chat binding");
    let launch = go_declarations::load_launch_set_in_tx(
        &mut conn,
        turn.owner,
        turn.machine,
        REAL_CONNECTION,
        REAL_RESTORE,
        &chat.harness,
        &chat.account,
    )
    .await?
    .expect("named launch");
    Ok(AuthorizedGoChoice::new(
        turn.owner,
        turn.machine,
        &chat.harness,
        &chat.account,
        launch.profile_id,
        launch.binding_revision,
        launch.account_revision,
        launch.catalog_generation,
        model,
        pricing,
    ))
}

async fn real_pending_wake_job(
    pool: &PgPool,
    turn: &RealNamedDelivery,
) -> ValueResult<crate::scheduler::ClaimedJob> {
    let (id, payload, run_at, attempts): (Uuid, serde_json::Value, DateTime<Utc>, i32) =
        sqlx::query_as(
            "select id, payload, run_at, attempts from scheduled_jobs
              where conversation_id=$1 and kind='wake' and state='pending'
              order by created_at desc, id desc limit 1",
        )
        .bind(turn.conversation)
        .fetch_one(pool)
        .await?;
    Ok(crate::scheduler::ClaimedJob {
        id,
        kind: crate::scheduler::JobKind::Wake,
        owner_id: turn.owner,
        conversation_id: Some(turn.conversation),
        run_at,
        payload,
        attempts,
    })
}

async fn real_conversation_effective(
    pool: &PgPool,
    conversation: Uuid,
) -> ValueResult<(String, serde_json::Value)> {
    Ok(
        sqlx::query_as("select model, pending_settings from conversations where id=$1")
            .bind(conversation)
            .fetch_one(pool)
            .await?,
    )
}

fn real_input_accepted(command: Uuid, attempt: i32) -> Body {
    Body::InputAccepted(InputAccepted {
        command_id: command.to_string(),
        dispatch_attempt: u32::try_from(attempt).unwrap(),
        machine_time_ms: 100,
        fork_cut: None,
    })
}

fn real_input_finished(execution: Uuid, command: Uuid) -> Body {
    Body::RunFinished(RunFinished {
        execution_id: execution.to_string(),
        input_command_id: command.to_string(),
        duration_ms: 1000,
        machine_time_ms: 1200,
        end: RunEnd::Completed as i32,
        ..Default::default()
    })
}

#[tokio::test]
async fn named_wake_ignores_cancelled_switch_even_with_tied_timestamps() -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_turn_for_wake(&pool).await?;
    let context = real_owner_context(turn.owner);
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            journal_records(vec![
                (1, real_opened(&turn)),
                (2, real_accepted(&turn)),
                (3, real_finished(&turn)),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    // Переключение на бесплатную модель отменяется до передачи; настройки отбрасываются.
    let free_choice = real_choice_for(&pool, &turn, REAL_FREE_MODEL, GoPricing::Free).await?;
    let switch = {
        let mut tx = crate::db::begin(&pool).await?;
        let submitted = go_named::submit_input_in_tx(
            &mut tx,
            &crate::delivery::SubmitInput {
                owner_id: turn.owner,
                conversation_id: turn.conversation,
                idempotency_key: "cancelled-switch".into(),
                content: vec![ContentBlock::Text {
                    text: "switch".into(),
                }],
                received_at: Utc::now(),
                correlation_id: Uuid::now_v7(),
                origin: None,
            },
            &free_choice,
            Utc::now(),
            &context,
        )
        .await?;
        tx.commit().await?;
        submitted
    };
    let switch_dispatch = crate::delivery::dispatch::dispatch_next_with_named_context(
        &pool,
        turn.conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
        },
        Some(context.clone()),
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        matches!(
            switch_dispatch,
            DispatchOutcome::Dispatched { command_id, .. } if command_id == switch.command_id
        ),
        "switch must dispatch before rejection: {switch_dispatch:?}"
    );
    crate::delivery::receipts::apply_input_receipt(
        &pool,
        switch.command_id,
        1,
        crate::delivery::receipts::InputReceipt::RejectedBeforeTransmission {
            reason: "settings_unavailable".into(),
        },
        Uuid::now_v7(),
    )
    .await?;
    let (model, pending) = real_conversation_effective(&pool, turn.conversation).await?;
    assert_eq!(model, REAL_PAID_MODEL);
    assert!(
        pending.get("model").is_none(),
        "rejected switch must drop pending model: {pending}"
    );
    let tied = Utc::now();
    sqlx::query("update commands set created_at=$2 where id=any($1)")
        .bind(vec![turn.command, switch.command_id])
        .bind(tied)
        .execute(&pool)
        .await?;

    let old_reset = Utc::now() - Duration::seconds(60);
    let resets_ms = u64::try_from(old_reset.timestamp_millis()).unwrap();
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            journal_records(vec![
                (1, real_opened(&turn)),
                (
                    2,
                    Body::LimitReached(LimitReached {
                        execution_id: turn.execution.to_string(),
                        provider: "opencode".into(),
                        window: LimitWindow::FiveHour as i32,
                        resets_at_ms: resets_ms,
                        input_command_id: turn.command.to_string(),
                        account: "raw-account".into(),
                        model: REAL_PAID_MODEL.into(),
                    }),
                ),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let job = real_pending_wake_job(&pool, &turn).await?;
    let wake = RealRefusedWake {
        turn,
        job,
        old_reset,
    };
    real_publish_reset_proof(&pool, &wake).await?;
    let now = Utc::now();
    let outcome = real_run_wake(&pool, &wake, Some(&context), now, true).await?;
    let crate::crunch::JobOutcome::Done(result) = &outcome else {
        panic!("wake must ignore cancelled switch: {outcome:?}");
    };
    assert!(result["input_id"].is_string());
    let wake_command: Uuid = sqlx::query_scalar(
        "select command_id from inputs
          where conversation_id=$1 and idempotency_key=$2",
    )
    .bind(wake.turn.conversation)
    .bind(format!("wake:{}", wake.job.id))
    .fetch_one(&pool)
    .await?;
    let binding = {
        let mut conn = pool.acquire().await?;
        go_named::command_binding_in_tx(&mut conn, wake_command)
            .await?
            .expect("wake binding")
    };
    assert_eq!(binding.model, REAL_PAID_MODEL);
    assert_eq!(binding.pricing, "paid");
    let (model, pending) = real_conversation_effective(&pool, wake.turn.conversation).await?;
    assert_eq!(model, REAL_PAID_MODEL);
    assert!(pending.get("model").is_none());
    let dispatched = crate::delivery::dispatch::dispatch_next_with_named_context(
        &pool,
        wake.turn.conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
        },
        Some(context),
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        matches!(
            dispatched,
            DispatchOutcome::Dispatched { command_id, .. } if command_id == wake_command
        ),
        "paid continuation must dispatch: {dispatched:?}"
    );
    let free_denials: i64 = sqlx::query_scalar(
        "select count(*) from free_tier_exhaustions where machine_id=$1 and model=$2",
    )
    .bind(wake.turn.machine)
    .bind(REAL_FREE_MODEL)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        free_denials, 0,
        "cancelled free switch must not charge free"
    );
    Ok(())
}

#[tokio::test]
async fn named_wake_keeps_conflicting_pending_switch_as_safe_refusal() -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_turn_for_wake(&pool).await?;
    let context = real_owner_context(turn.owner);
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            journal_records(vec![
                (1, real_opened(&turn)),
                (2, real_accepted(&turn)),
                (3, real_finished(&turn)),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    let free_choice = real_choice_for(&pool, &turn, REAL_FREE_MODEL, GoPricing::Free).await?;
    let switch = {
        let mut tx = crate::db::begin(&pool).await?;
        let submitted = go_named::submit_input_in_tx(
            &mut tx,
            &crate::delivery::SubmitInput {
                owner_id: turn.owner,
                conversation_id: turn.conversation,
                idempotency_key: "withdrawn-switch".into(),
                content: vec![ContentBlock::Text {
                    text: "switch".into(),
                }],
                received_at: Utc::now(),
                correlation_id: Uuid::now_v7(),
                origin: None,
            },
            &free_choice,
            Utc::now(),
            &context,
        )
        .await?;
        tx.commit().await?;
        submitted
    };
    assert_eq!(
        crate::delivery::control::cancel_input(
            &pool,
            turn.owner,
            switch.input_id,
            "cancel-withdrawn-switch",
            Uuid::now_v7(),
        )
        .await?,
        crate::delivery::control::CancelOutcome::Cancelled
    );
    let (model, pending) = real_conversation_effective(&pool, turn.conversation).await?;
    assert_eq!(model, REAL_PAID_MODEL);
    assert_eq!(pending["model"], serde_json::json!(REAL_FREE_MODEL));
    let tied = Utc::now();
    sqlx::query("update commands set created_at=$2 where id=any($1)")
        .bind(vec![turn.command, switch.command_id])
        .bind(tied)
        .execute(&pool)
        .await?;

    let old_reset = Utc::now() - Duration::seconds(60);
    let resets_ms = u64::try_from(old_reset.timestamp_millis()).unwrap();
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            journal_records(vec![
                (1, real_opened(&turn)),
                (
                    2,
                    Body::LimitReached(LimitReached {
                        execution_id: turn.execution.to_string(),
                        provider: "opencode".into(),
                        window: LimitWindow::FiveHour as i32,
                        resets_at_ms: resets_ms,
                        input_command_id: turn.command.to_string(),
                        account: "raw-account".into(),
                        model: REAL_PAID_MODEL.into(),
                    }),
                ),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let job = real_pending_wake_job(&pool, &turn).await?;
    let wake = RealRefusedWake {
        turn,
        job,
        old_reset,
    };
    real_publish_reset_proof(&pool, &wake).await?;
    let now = Utc::now();
    let outcome = real_run_wake(&pool, &wake, Some(&context), now, true).await?;
    assert!(
        matches!(
            &outcome,
            crate::crunch::JobOutcome::Retry { at, poll: false }
                if *at >= now + Duration::seconds(5)
        ),
        "pending switch conflict must retain safe refusal: {outcome:?}"
    );
    assert_eq!(real_wake_input_count(&pool, &wake).await, 0);
    assert!(real_wake_hold_present(&pool, &wake).await);
    let resume_pending: bool =
        sqlx::query_scalar("select resume_pending from conversations where id=$1")
            .bind(wake.turn.conversation)
            .fetch_one(&pool)
            .await?;
    assert!(resume_pending);
    let (model, pending) = real_conversation_effective(&pool, wake.turn.conversation).await?;
    assert_eq!(model, REAL_PAID_MODEL);
    assert_eq!(pending["model"], serde_json::json!(REAL_FREE_MODEL));
    Ok(())
}

#[tokio::test]
async fn named_wake_uses_latest_accepted_switch_in_same_execution() -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "opencode",
        "go-primary",
        REAL_FREE_MODEL,
        GoPricing::Free,
        &[REAL_PAID_MODEL, REAL_FREE_MODEL],
    )
    .await?;
    sqlx::query("update conversations set crunch_enabled=true, resume_pending=true where id=$1")
        .bind(turn.conversation)
        .execute(&pool)
        .await?;
    let context = real_owner_context(turn.owner);
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            journal_records(vec![
                (1, real_opened(&turn)),
                (2, real_accepted(&turn)),
                (3, real_finished(&turn)),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    let paid_choice = real_choice_for(&pool, &turn, REAL_PAID_MODEL, GoPricing::Paid).await?;
    let switch = {
        let mut tx = crate::db::begin(&pool).await?;
        let submitted = go_named::submit_input_in_tx(
            &mut tx,
            &crate::delivery::SubmitInput {
                owner_id: turn.owner,
                conversation_id: turn.conversation,
                idempotency_key: "accepted-switch".into(),
                content: vec![ContentBlock::Text {
                    text: "switch".into(),
                }],
                received_at: Utc::now(),
                correlation_id: Uuid::now_v7(),
                origin: None,
            },
            &paid_choice,
            Utc::now(),
            &context,
        )
        .await?;
        tx.commit().await?;
        submitted
    };
    let switch_dispatch = crate::delivery::dispatch::dispatch_next_with_named_context(
        &pool,
        turn.conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
        },
        Some(context.clone()),
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        matches!(
            switch_dispatch,
            DispatchOutcome::Dispatched { command_id, .. } if command_id == switch.command_id
        ),
        "accepted switch must dispatch: {switch_dispatch:?}"
    );
    let old_reset = Utc::now() - Duration::seconds(60);
    let resets_ms = u64::try_from(old_reset.timestamp_millis()).unwrap();
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            journal_records(vec![
                (1, real_opened(&turn)),
                (2, real_input_accepted(switch.command_id, 1)),
                (
                    3,
                    Body::LimitReached(LimitReached {
                        execution_id: turn.execution.to_string(),
                        provider: "opencode".into(),
                        window: LimitWindow::FiveHour as i32,
                        resets_at_ms: resets_ms,
                        input_command_id: switch.command_id.to_string(),
                        account: "raw-account".into(),
                        model: REAL_PAID_MODEL.into(),
                    }),
                ),
                (4, real_input_finished(turn.execution, switch.command_id)),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 4 }
    );
    let (model, pending) = real_conversation_effective(&pool, turn.conversation).await?;
    assert_eq!(model, REAL_PAID_MODEL);
    assert!(pending.get("model").is_none());
    let job = real_pending_wake_job(&pool, &turn).await?;
    let wake = RealRefusedWake {
        turn,
        job,
        old_reset,
    };
    real_publish_reset_proof(&pool, &wake).await?;
    let outcome = real_run_wake(&pool, &wake, Some(&context), Utc::now(), true).await?;
    let crate::crunch::JobOutcome::Done(result) = &outcome else {
        panic!("wake must use accepted paid switch: {outcome:?}");
    };
    assert!(result["input_id"].is_string());
    let wake_command: Uuid = sqlx::query_scalar(
        "select command_id from inputs
          where conversation_id=$1 and idempotency_key=$2",
    )
    .bind(wake.turn.conversation)
    .bind(format!("wake:{}", wake.job.id))
    .fetch_one(&pool)
    .await?;
    let binding = {
        let mut conn = pool.acquire().await?;
        go_named::command_binding_in_tx(&mut conn, wake_command)
            .await?
            .expect("wake binding")
    };
    assert_eq!(binding.model, REAL_PAID_MODEL);
    assert_eq!(binding.pricing, "paid");
    let dispatched = crate::delivery::dispatch::dispatch_next_with_named_context(
        &pool,
        wake.turn.conversation,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
        },
        Some(context),
        Uuid::now_v7(),
    )
    .await?;
    assert!(
        matches!(
            dispatched,
            DispatchOutcome::Dispatched { command_id, .. } if command_id == wake_command
        ),
        "paid continuation must dispatch: {dispatched:?}"
    );
    let assignments: Vec<(String, Option<i64>)> = sqlx::query_as(
        "select billing, completion_seq from quota_turn_assignments
          where conversation_id=$1 order by registered_at, turn_id",
    )
    .bind(wake.turn.conversation)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        assignments,
        vec![
            ("free".to_string(), None),
            ("paid".to_string(), Some(1)),
            ("paid".to_string(), None),
        ],
        "only paid turns charge the paid counter: {assignments:?}"
    );
    Ok(())
}

#[tokio::test]
async fn named_wake_rejects_stale_earlier_execution_command() -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_turn_for_wake(&pool).await?;
    let context = real_owner_context(turn.owner);
    assert_eq!(
        apply_sj(
            &pool,
            turn.machine,
            journal_records(vec![
                (1, real_opened(&turn)),
                (2, real_accepted(&turn)),
                (3, real_finished(&turn)),
            ]),
        )
        .await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    {
        let mut tx = crate::db::begin(&pool).await?;
        crate::executions::set_state_in_tx(
            &mut tx,
            turn.execution,
            crate::model::ExecutionState::Stopping,
            None,
            Uuid::now_v7(),
        )
        .await?;
        crate::executions::set_state_in_tx(
            &mut tx,
            turn.execution,
            crate::model::ExecutionState::Stopped,
            Some("user_stop"),
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
    }
    let choice = real_choice_for(&pool, &turn, REAL_PAID_MODEL, GoPricing::Paid).await?;
    let next_execution = {
        let mut tx = crate::db::begin(&pool).await?;
        let started = go_named::start_execution_in_tx(
            &mut tx,
            turn.owner,
            turn.conversation,
            &choice,
            Uuid::now_v7(),
            Utc::now(),
            &context,
        )
        .await?;
        tx.commit().await?;
        started
    };
    for state in [
        crate::model::ExecutionState::Starting,
        crate::model::ExecutionState::Running,
    ] {
        crate::executions::set_state(
            &pool,
            next_execution.execution_id,
            state,
            None,
            Uuid::now_v7(),
        )
        .await?;
    }
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                result='{\"started\":true}'
          where id=$1 and kind='go_start' and delivery_state<>'completed'",
    )
    .bind(next_execution.command_id)
    .execute(&pool)
    .await?;
    let old_reset = Utc::now() - Duration::seconds(60);
    sqlx::query(
        "insert into quota_episodes
           (id,owner_id,subscription,account,kind,window_kind,resets_at,config_generation,
            state,opened_at,last_refusal_at)
         values($1,$2,'opencode','go-primary','quota','five_hour',$3,0,'active',$4,$4)",
    )
    .bind(Uuid::now_v7())
    .bind(turn.owner)
    .bind(old_reset)
    .bind(old_reset)
    .execute(&pool)
    .await?;
    let hold = serde_json::to_string(&vec![crate::model::HoldReason::QuotaExhausted {
        provider: "opencode".into(),
        account: "go-primary".into(),
        window: "five_hour".into(),
        wake_at: old_reset,
        unmetered: false,
    }])?;
    sqlx::query("update queue_state set hold_reasons=$2::jsonb where conversation_id=$1")
        .bind(turn.conversation)
        .bind(&hold)
        .execute(&pool)
        .await?;
    sqlx::query("update conversations set resume_pending=true where id=$1")
        .bind(turn.conversation)
        .execute(&pool)
        .await?;
    let job_id = Uuid::now_v7();
    let payload = serde_json::json!({
        "provider": "opencode",
        "account": "go-primary",
        "window": "five_hour",
        "hold_key": "quota:opencode@go-primary:five_hour",
        "resets_at": old_reset.to_rfc3339(),
    });
    sqlx::query(
        "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload)
         values($1,'wake',$2,$3,$4,$5)",
    )
    .bind(job_id)
    .bind(turn.owner)
    .bind(turn.conversation)
    .bind(old_reset + Duration::seconds(20))
    .bind(&payload)
    .execute(&pool)
    .await?;
    let owner = turn.owner;
    let conversation = turn.conversation;
    let wake = RealRefusedWake {
        turn,
        job: crate::scheduler::ClaimedJob {
            id: job_id,
            kind: crate::scheduler::JobKind::Wake,
            owner_id: owner,
            conversation_id: Some(conversation),
            run_at: old_reset + Duration::seconds(20),
            payload,
            attempts: 0,
        },
        old_reset,
    };
    real_publish_reset_proof(&pool, &wake).await?;
    let now = Utc::now();
    let outcome = real_run_wake(&pool, &wake, Some(&context), now, true).await?;
    assert!(
        matches!(
            &outcome,
            crate::crunch::JobOutcome::Retry { at, poll: false }
                if *at >= now + Duration::seconds(5)
        ),
        "wake must not use an accepted command of an earlier execution: {outcome:?}"
    );
    assert_eq!(real_wake_input_count(&pool, &wake).await, 0);
    assert!(real_wake_hold_present(&pool, &wake).await);
    let live: (Uuid, i64) = sqlx::query_as(
        "select id, generation from executions
          where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(wake.turn.conversation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        live,
        (next_execution.execution_id, next_execution.generation)
    );
    Ok(())
}

#[cfg(test)]
mod source_pair_evidence;

#[tokio::test]
async fn named_manual_pi_projection_refreshes_an_existing_paid_pause() -> TestResult {
    let pool = crate::testkit::db().await;
    let turn = real_named_delivery(
        &pool,
        "pi",
        "go-pi",
        REAL_PAID_MODEL,
        GoPricing::Paid,
        &[REAL_PAID_MODEL],
    )
    .await?;
    let batch = real_pi_refusal_journal(&pool, &turn).await?;
    // До появления меток в очереди могли храниться такие же причины.
    let pauses = serde_json::json!([
        {"reason":"limit_reached","provider":"opencode","account":"go-pi","window":"five_hour","model":REAL_PAID_MODEL},
        {"reason":"limit_reached","provider":"pi","window":"five_hour","unmetered":true},
        {"reason":"limit_reached","provider":"kimi","window":"five_hour","resets_at":"2030-01-02T03:04:05.000Z"}
    ]);
    sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
        .bind(turn.conversation)
        .bind(&pauses)
        .execute(&pool)
        .await?;
    let snapshot = async || {
        let data = crate::snapshot::conversation(&pool, turn.owner, turn.conversation, 10)
            .await?
            .expect("synthetic conversation")
            .data;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(serde_json::to_value(data.queue)?)
    };
    let projections = async || {
        sqlx::query_scalar::<_, serde_json::Value>(
            "select payload from events where conversation_id=$1 and kind='queue_state_changed'
             order by scope_seq",
        )
        .bind(turn.conversation)
        .fetch_all(&pool)
        .await
    };
    let untagged = snapshot().await?;
    let old = projections().await?;
    assert_eq!(
        apply_sj(&pool, turn.machine, batch.clone()).await?,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    let tagged = snapshot().await?;
    let new = projections().await?;
    assert_eq!(untagged["pause_reasons"], pauses);
    assert_eq!(tagged["pause_reasons"], pauses);
    for key in ["auto_resume_arm_revision", "auto_resume_cancel_revision"] {
        assert_eq!(tagged[key], untagged[key], "{key}");
    }
    assert_eq!(&new[..old.len()], old);
    let mut repeated = batch;
    repeated.records[0].seq = 4;
    assert_eq!(
        apply_sj(&pool, turn.machine, repeated).await?,
        IngestOutcome::Committed { up_to_seq: 4 }
    );
    assert_eq!(projections().await?, new);
    let manual = serde_json::json!([{"index":0,"scope":"reason"}]);
    assert_eq!(
        [
            &untagged["manual_pi_pauses"],
            &tagged["manual_pi_pauses"],
            &new.last().unwrap()["manual_pi_pauses"]
        ],
        [&serde_json::json!([]), &manual, &manual]
    );
    assert_eq!(new.len(), old.len() + 1);
    for key in ["auto_resume_arm_revision", "auto_resume_cancel_revision"] {
        assert_eq!(new.last().unwrap()[key], untagged[key], "{key}");
    }
    assert_eq!(new.last().unwrap()["pause_reasons"], pauses);
    Ok(())
}
