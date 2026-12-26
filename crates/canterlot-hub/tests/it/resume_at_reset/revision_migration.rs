use canterlot_hub::{db, testkit};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, migrate::Migrator};
use uuid::Uuid;

const ARM: &str = "auto_resume_arm_revision";
const CANCEL: &str = "auto_resume_cancel_revision";

async fn queue(conn: &mut PgConnection, id: Uuid) -> Value {
    sqlx::query_scalar("select to_jsonb(q) from queue_state q where conversation_id=$1")
        .bind(id)
        .fetch_one(conn)
        .await
        .unwrap()
}

async fn reasons(conn: &mut PgConnection, id: Uuid, pauses: &Value, holds: &Value) {
    sqlx::query(
        "update queue_state set pause_reasons=$2, hold_reasons=$3 where conversation_id=$1",
    )
    .bind(id)
    .bind(pauses)
    .bind(holds)
    .execute(conn)
    .await
    .unwrap();
}

async fn assert_revisions(conn: &mut PgConnection, id: Uuid, arm: i64, cancel: i64) {
    let q = queue(conn, id).await;
    assert_eq!(q[ARM], arm);
    assert_eq!(q[CANCEL], cancel);
}

#[sqlx::test(migrations = false)]
async fn revision_upgrade_tracks_multisets_and_exact_schema_downgrade(pool: PgPool) {
    let migration = |include: fn(i64) -> bool| Migrator {
        migrations: db::MIGRATOR
            .iter()
            .filter(|entry| include(entry.version))
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..Migrator::DEFAULT
    };
    let old = migration(|version| version < 231);
    old.run(&pool).await.unwrap();
    let seed = testkit::seed(&pool).await;
    let id = seed.conversation_id;
    let mut conn = pool.acquire().await.unwrap();

    let p = json!({"reason":"limit_reached","provider":"claude","window":"weekly"});
    let h = json!({"reason":"quota_exhausted","provider":"claude","window":"weekly",
        "wake_at":"2027-01-15T00:00:00.000Z"});
    let p2 = json!({"reason":"limit_reached","provider":"claude","window":"five_hour"});
    let h2 = json!({"reason":"quota_exhausted","provider":"claude","window":"five_hour",
        "wake_at":"2027-01-15T00:00:00.000Z"});
    let fatal = json!({"reason":"fatal_error"});
    let before_pauses = json!([p, p2, fatal]);
    let before_holds = json!([h, h2]);
    reasons(&mut conn, id, &before_pauses, &before_holds).await;
    sqlx::query("update queue_state set journal_fatal_pause=true where conversation_id=$1")
        .bind(id)
        .execute(&mut *conn)
        .await
        .unwrap();
    let original = queue(&mut conn, id).await;

    let upgraded = migration(|version| version <= 231);
    upgraded.run(&pool).await.unwrap();
    let mut expected = original.clone();
    expected[ARM] = json!(0);
    expected[CANCEL] = json!(0);
    assert_eq!(queue(&mut conn, id).await, expected);

    let mut tx = db::begin(&pool).await.unwrap();
    // Отметка #399 снимается своим триггером при удалении fatal_error.
    let reordered_pauses = json!([p2, {"window":"weekly","provider":"claude","reason":"limit_reached"},
        {"reason":"user_stop"}]);
    let reordered_holds = json!([h2, h, {"reason":"awaiting_user_request"}]);
    reasons(&mut tx, id, &reordered_pauses, &reordered_holds).await;
    assert_revisions(&mut tx, id, 0, 0).await;
    assert_eq!(queue(&mut tx, id).await["journal_fatal_pause"], false);
    reasons(&mut tx, id, &reordered_pauses, &reordered_holds).await;
    assert_revisions(&mut tx, id, 0, 0).await;
    sqlx::query(
        "update queue_state set run_slot='running', run_slot_input_id=$2 where conversation_id=$1",
    )
    .bind(id)
    .bind(Uuid::now_v7())
    .execute(&mut *tx)
    .await
    .unwrap();
    assert_revisions(&mut tx, id, 0, 0).await;

    reasons(&mut tx, id, &json!([p2, p, p]), &reordered_holds).await;
    assert_revisions(&mut tx, id, 1, 0).await;
    reasons(&mut tx, id, &json!([p2, p, p]), &json!([h, h2, h])).await;
    assert_revisions(&mut tx, id, 1, 1).await;
    reasons(&mut tx, id, &json!([p2, p]), &json!([h2, h])).await;
    assert_revisions(&mut tx, id, 2, 2).await;
    tx.rollback().await.unwrap();
    assert_eq!(queue(&mut conn, id).await, expected);

    // Для штатного отката используется резервная копия. Здесь проверяем точное
    // обратное изменение схемы на месте, включая границу журнала миграций.
    let mut tx = db::begin(&pool).await.unwrap();
    sqlx::raw_sql(
        "drop trigger advance_auto_resume_revisions on queue_state;
         drop function advance_auto_resume_revisions();
         alter table queue_state drop column auto_resume_arm_revision,
                                 drop column auto_resume_cancel_revision;
         delete from _sqlx_migrations where version = 231;",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    old.run(&pool).await.unwrap();
    assert_eq!(queue(&mut conn, id).await, original);
    reasons(&mut conn, id, &json!([p, p2]), &before_holds).await;
    assert_eq!(queue(&mut conn, id).await["journal_fatal_pause"], false);
}
