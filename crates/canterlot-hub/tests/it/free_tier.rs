//! Бесплатный лимит харнесса: пауза и событие несут модель, упёршуюся в него, а исчерпание
//! запоминается по машине, харнессу и провайдеру моделей до сброса.
use crate::support::{cases::run_cases, task7::Fixture};

use canterlot_hub::{
    blocks::ExecutionRef,
    config::LimitsConfig,
    free_tier::{self, FreeTierExhaustion},
    limits,
    model::PauseReason,
};
use canterlot_proto::worker::v1::{LimitReached, LimitWindow};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

const MODEL: &str = "opencode/deepseek-v4.1-flash-free";

fn now() -> DateTime<Utc> {
    DateTime::from_timestamp_millis(Utc::now().timestamp_millis()).unwrap()
}

async fn fact(f: &Fixture, execution: Uuid, model: &str, resets_at: Option<DateTime<Utc>>) {
    let mut tx = f.pool.begin().await.unwrap();
    limits::on_limit_reached_in_tx(
        &mut tx,
        f.seed.owner_id,
        &ExecutionRef {
            execution_id: execution,
            conversation_id: f.seed.conversation_id,
            machine_id: f.seed.machine_id,
        },
        &LimitReached {
            execution_id: execution.to_string(),
            provider: "claude".into(),
            window: LimitWindow::Weekly as i32,
            resets_at_ms: resets_at.map_or(0, |at| at.timestamp_millis() as u64),
            model: model.into(),
            ..Default::default()
        },
        &LimitsConfig::default(),
        now(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// У разговора одно исполнение: случаи берут уже созданное.
async fn execution(f: &Fixture) -> Uuid {
    let known: Option<Uuid> =
        sqlx::query_scalar("select id from executions where conversation_id=$1")
            .bind(f.seed.conversation_id)
            .fetch_optional(&f.pool)
            .await
            .unwrap();
    match known {
        Some(id) => id,
        None => f.execution().await,
    }
}

async fn harness(pool: &PgPool, conversation: Uuid) -> String {
    sqlx::query_scalar("select harness from conversations where id=$1")
        .bind(conversation)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn active(f: &Fixture, machine: Uuid, at: DateTime<Utc>) -> Vec<FreeTierExhaustion> {
    let mut conn = f.pool.acquire().await.unwrap();
    free_tier::active_in_tx(&mut conn, machine, at)
        .await
        .unwrap()
}

async fn model_fact_pauses_with_the_model_and_stores_the_exhaustion(f: &Fixture) {
    let execution = execution(f).await;
    let reset = now() + TimeDelta::hours(13);
    fact(f, execution, MODEL, Some(reset)).await;
    let pauses: sqlx::types::Json<Vec<PauseReason>> =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(f.seed.conversation_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert!(
        matches!(&pauses.0[..], [PauseReason::LimitReached { model: Some(m), resets_at: Some(at), .. }]
            if m == MODEL && *at == reset),
        "{:?}",
        pauses.0
    );
    let payload: Value = sqlx::query_scalar(
        "select payload from events where kind='limit_reached' and conversation_id=$1",
    )
    .bind(f.seed.conversation_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(payload["model"], MODEL);
    assert_eq!(
        active(f, f.seed.machine_id, now()).await,
        vec![FreeTierExhaustion {
            harness: harness(&f.pool, f.seed.conversation_id).await,
            provider: "opencode".into(),
            model: MODEL.into(),
            account: String::new(),
            resets_at: reset,
        }]
    );
}

async fn a_repeated_fact_moves_the_reset(f: &Fixture) {
    let execution = execution(f).await;
    let later = now() + TimeDelta::hours(20);
    fact(f, execution, MODEL, Some(later)).await;
    let rows = active(f, f.seed.machine_id, now()).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].resets_at, later);
}

// Лимит общий для бесплатных моделей: факт другой бесплатной модели держит ту же строку.
async fn another_free_model_of_the_provider_shares_the_row(f: &Fixture) {
    let execution = execution(f).await;
    let other = "opencode/hy4-flash-free";
    let later = now() + TimeDelta::hours(21);
    fact(f, execution, other, Some(later)).await;
    let rows = active(f, f.seed.machine_id, now()).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((rows[0].model.as_str(), rows[0].resets_at), (other, later));
    let hit = |model: &str, free: Option<bool>| rows[0].covers(&rows[0].harness, model, free);
    assert!(hit(MODEL, Some(true)), "a free model of the provider");
    assert!(hit(other, None), "the model that hit the limit");
    assert!(
        hit("opencode/unmarked-free", None),
        "the -free suffix without a catalog mark"
    );
    assert!(
        !hit("opencode/big-paid", Some(false)),
        "a paid model of the provider"
    );
    assert!(
        !hit("opencode/big-paid", None),
        "a paid model without a mark"
    );
    assert!(
        !hit("opencode-go/deepseek-v4.1-flash", None),
        "another provider"
    );
    assert!(!rows[0].covers("pi", MODEL, Some(true)), "another harness");
}

async fn a_fact_without_a_reset_expires_after_one_hour(f: &Fixture) {
    let execution = execution(f).await;
    let other = "other/other-free";
    let before = now();
    fact(f, execution, other, None).await;
    let rows = active(f, f.seed.machine_id, before).await;
    let row = rows.iter().find(|row| row.model == other).unwrap();
    assert!(row.resets_at >= before + TimeDelta::minutes(59), "{row:?}");
    assert!(row.resets_at <= now() + TimeDelta::minutes(61), "{row:?}");
    let soon_after = before + TimeDelta::minutes(61);
    assert!(
        active(f, f.seed.machine_id, soon_after)
            .await
            .iter()
            .all(|row| row.model != other),
        "the entry is gone after the hour"
    );
}

async fn another_machine_and_expired_rows_are_not_active(f: &Fixture) {
    let machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'other')")
        .bind(machine)
        .bind(f.seed.owner_id)
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(active(f, machine, now()).await.is_empty());
    let far = now() + TimeDelta::days(2);
    assert!(
        active(f, f.seed.machine_id, far).await.is_empty(),
        "every row has passed its reset"
    );
}

async fn a_fact_without_a_model_stores_nothing(f: &Fixture) {
    let before = active(f, f.seed.machine_id, now()).await.len();
    let execution = execution(f).await;
    fact(f, execution, "", Some(now() + TimeDelta::hours(2))).await;
    assert_eq!(active(f, f.seed.machine_id, now()).await.len(), before);
}

#[tokio::test]
async fn the_free_tier_is_remembered_per_machine_until_the_reset() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    run_cases!(&f;
        model_fact_pauses_with_the_model_and_stores_the_exhaustion,
        a_repeated_fact_moves_the_reset,
        another_free_model_of_the_provider_shares_the_row,
        a_fact_without_a_reset_expires_after_one_hour,
        another_machine_and_expired_rows_are_not_active,
        a_fact_without_a_model_stores_nothing,
    );
}
