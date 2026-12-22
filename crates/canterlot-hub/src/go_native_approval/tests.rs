use super::*;
use sqlx::PgPool;

#[sqlx::test(migrations = false)]
async fn migration_0214_is_additive_and_starts_without_approval(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    let old = sqlx::migrate::Migrator {
        migrations: crate::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version < 214)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    old.run(&pool).await.unwrap();
    let seed = crate::testkit::seed(&pool).await;
    let profile_id = Uuid::from_u128(10);
    let binding_revision = Uuid::from_u128(20);
    let restore_generation = Uuid::now_v7();
    let connection_id = Uuid::now_v7();
    sqlx::query(
        "insert into go_account_revisions(machine_id, account, revision)
         values($1, 'usage-main', 3)",
    )
    .bind(seed.machine_id)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into go_profile_sources
           (machine_id, account, profile_id, binding_revision, source_state,
            account_revision, connection_id, restore_generation)
         values($1, 'usage-main', $2, $3, 'ready', 3, $4, $5)",
    )
    .bind(seed.machine_id)
    .bind(profile_id)
    .bind(binding_revision)
    .bind(connection_id)
    .bind(restore_generation)
    .execute(&pool)
    .await?;
    sqlx::query(
        "insert into go_usage_poll_state
           (owner_id, provider, account, completion_seq, latest_attempt,
            pending_refresh, covered_completion_seq)
         values($1, 'opencode', 'usage-main', 4, 7, true, 2)",
    )
    .bind(seed.owner_id)
    .execute(&pool)
    .await?;

    crate::db::MIGRATOR.run(&pool).await?;

    let source: (Uuid, Uuid, String, i64) = sqlx::query_as(
        "select profile_id, binding_revision, source_state, account_revision
           from go_profile_sources where machine_id=$1 and account='usage-main'",
    )
    .bind(seed.machine_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        source,
        (profile_id, binding_revision, "ready".into(), 3),
        "v1 source declaration must survive migration 0214 unchanged"
    );
    let poll: (i64, i64, bool, i64) = sqlx::query_as(
        "select latest_attempt, completion_seq, pending_refresh, covered_completion_seq
           from go_usage_poll_state where owner_id=$1 and account='usage-main'",
    )
    .bind(seed.owner_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(poll, (7, 4, true, 2));
    let generations: i64 = sqlx::query_scalar("select count(*) from go_native_pair_generations")
        .fetch_one(&pool)
        .await?;
    let approvals: i64 = sqlx::query_scalar("select count(*) from go_native_owner_approvals")
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        generations, 0,
        "migration must not create implicit pair rows"
    );
    assert_eq!(approvals, 0, "migration must not create implicit approvals");
    Ok(())
}

#[tokio::test]
async fn fresh_schema_starts_without_approval() {
    let pool = crate::testkit::db().await;
    let generations: i64 = sqlx::query_scalar("select count(*) from go_native_pair_generations")
        .fetch_one(&pool)
        .await
        .unwrap();
    let approvals: i64 = sqlx::query_scalar("select count(*) from go_native_owner_approvals")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(generations, 0);
    assert_eq!(approvals, 0);
}
