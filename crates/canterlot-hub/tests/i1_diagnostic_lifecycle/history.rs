use super::{disconnect, installation, wire};
use canterlot_hub::{
    diagnostics::history::{Source, record_watch},
    testkit::{self, Seed},
};
use canterlot_proto::{
    diagnostics::CAPABILITY,
    worker::v1::{ControlUp, DiagnosticBatch, Heartbeat, control_down, control_up},
};
use sqlx::PgPool;
use uuid::Uuid;

async fn fixture(pool: &PgPool) -> (Seed, Source) {
    let seed = testkit::seed(pool).await;
    let restore = installation(pool, &seed).await;
    let journal = Uuid::now_v7();
    sqlx::query("update machines set cj_journal_id=$1 where id=$2")
        .bind(journal)
        .bind(seed.machine_id)
        .execute(pool)
        .await
        .unwrap();
    let source = Source::fixture(
        seed.machine_id,
        restore,
        journal,
        Uuid::now_v7(),
        seed.credential_digest(),
    );
    source.open(pool).await.unwrap();
    (seed, source)
}
fn report(source: &Source, seq: u64, origin: Uuid) -> DiagnosticBatch {
    DiagnosticBatch {
        connection_id: source.connection.to_string(),
        origin: origin.to_string(),
        seq,
        code: 1,
        count: 7,
        lost: 2,
        ..Default::default()
    }
}
pub(super) async fn fill(pool: &PgPool, seed: &Seed, n: i32, hours: i32) {
    sqlx::query("insert into diagnostic_facts(machine_id,code,received_at)
        select $1,'watch_observed',clock_timestamp()-$3*interval '1 hour' from generate_series(1,$2)")
        .bind(seed.machine_id).bind(n).bind(f64::from(hours)).execute(pool).await.unwrap();
}
async fn ids(pool: &PgPool, seed: &Seed) -> Vec<Uuid> {
    sqlx::query_scalar("select id from diagnostic_facts where machine_id=$1 order by id")
        .bind(seed.machine_id)
        .fetch_all(pool)
        .await
        .unwrap()
}
#[tokio::test]
async fn negotiated_origin_exists_before_first_batch_and_legacy_control_stays_legacy() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = testkit::spawn_test_hub(pool.clone(), Default::default()).await;
    let seed = wire::installed_wire_seed(&pool, &hub).await;
    let journal = Uuid::now_v7();
    let old = wire::connect_with(&hub, &seed, journal, &[], 1000).await;
    assert_eq!(
        wire::count(&pool, "select count(*) from diagnostic_episodes").await,
        0
    );
    disconnect(old).await;
    let mut a = wire::connect_with(&hub, &seed, journal, &[CAPABILITY], 1000).await;
    let origin: Uuid =
        sqlx::query_scalar("select connection_id from diagnostic_episodes where closed_at is null")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(origin, a.connection);
    // Блокировка записи не удерживает heartbeat, даже когда очередь занята.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("lock table diagnostic_cursors in access exclusive mode")
        .execute(&mut *tx)
        .await
        .unwrap();
    let batch = DiagnosticBatch {
        connection_id: origin.to_string(),
        origin: origin.to_string(),
        seq: 1,
        code: 1,
        count: 1,
        ..Default::default()
    };
    for _ in 0..40 {
        a.tx.send(ControlUp {
            msg: Some(control_up::Msg::DiagnosticBatch(batch.clone())),
        })
        .await
        .unwrap();
    }
    a.tx.send(ControlUp {
        msg: Some(control_up::Msg::Heartbeat(Heartbeat {
            seq: 42,
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    let down = tokio::time::timeout(wire::WAIT, a.stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(down.msg,Some(control_down::Msg::HeartbeatAck(h)) if h.seq==42));
    tx.rollback().await.unwrap();
    let down = tokio::time::timeout(wire::WAIT, a.stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(down.msg,Some(control_down::Msg::DiagnosticAck(ack)) if ack.seq==1 && ack.accepted)
    );
    assert_eq!(
        wire::count(&pool, "select count(*) from diagnostic_facts").await,
        1
    );
    disconnect(a).await;
    let b = wire::connect_with(&hub, &seed, journal, &[CAPABILITY], 1100).await;
    assert_ne!(b.connection, origin);
    disconnect(b).await;
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
}
#[tokio::test]
async fn closed_replaced_unknown_and_revoked_origins() {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, a) = fixture(&pool).await;
    let b = a.replacement();
    b.open(&pool).await.unwrap();
    assert!(a.ingest(&pool, &report(&a, 1, a.connection)).await.is_err());
    for (seq, origin, accepted) in [
        (1, b.connection, true),
        (2, a.connection, true),
        (3, Uuid::now_v7(), false),
    ] {
        assert_eq!(
            b.ingest(&pool, &report(&b, seq, origin))
                .await
                .unwrap()
                .accepted,
            accepted
        );
    }
    assert_eq!(
        wire::count(&pool, "select count(*) from diagnostic_facts where late").await,
        1
    );
    assert_eq!(
        wire::count(
            &pool,
            "select count(*) from diagnostic_episodes where close_reason='connection_replaced'"
        )
        .await,
        1
    );
    sqlx::query("update machine_credentials set revoked_at=clock_timestamp()")
        .execute(&pool)
        .await
        .unwrap();
    assert!(b.ingest(&pool, &report(&b, 4, b.connection)).await.is_err());
    let credential = vec![7u8; 32];
    sqlx::query("insert into machine_credentials(machine_id,token_sha256) values($1,$2)")
        .bind(seed.machine_id)
        .bind(&credential)
        .execute(&pool)
        .await
        .unwrap();
    let mut c = b.replacement();
    c.credential = credential;
    c.open(&pool).await.unwrap();
    assert!(
        !c.ingest(&pool, &report(&c, 4, b.connection))
            .await
            .unwrap()
            .accepted
    );
    assert_eq!(ids(&pool, &seed).await.len(), 2);
}
#[tokio::test]
async fn lost_generation_and_uncommitted_fact_never_advance_the_cursor() {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, source) = fixture(&pool).await;
    let batch = report(&source, 1, source.connection);
    sqlx::raw_sql(
        "create function fail_store() returns trigger language plpgsql as $$
        begin raise exception 'fixture_store_error'; end $$;
        create constraint trigger fail_diagnostic after insert on diagnostic_facts
        deferrable initially deferred for each row execute function fail_store();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let error = source.ingest(&pool, &batch).await.unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().message(),
        "fixture_store_error"
    );
    assert_eq!(
        wire::count(&pool, "select count(*) from diagnostic_cursors").await,
        0
    );
    assert!(ids(&pool, &seed).await.is_empty());
    sqlx::query("drop trigger fail_diagnostic on diagnostic_facts")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        source
            .ingest(&pool, &report(&source, 2, source.connection))
            .await
            .is_err()
    );
    assert!(source.ingest(&pool, &batch).await.unwrap().accepted);
    sqlx::query("update installation set restore_generation=gen_random_uuid()")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        source
            .ingest(&pool, &report(&source, 2, source.connection))
            .await
            .is_err()
    );
    assert_eq!(
        wire::count(&pool, "select seq from diagnostic_cursors").await,
        1
    );
}

#[tokio::test]
async fn first_typed_close_wins() {
    let pool = canterlot_hub::testkit::db().await;
    let (_, source) = fixture(&pool).await;
    for reason in ["resource_exhausted", "stream_end"] {
        source.close(&pool, reason).await.unwrap();
    }
    assert_eq!(
        wire::count(
            &pool,
            "select count(*) from diagnostic_episodes where close_reason='resource_exhausted'"
        )
        .await,
        1
    );
}
#[tokio::test]
async fn malformed_identifiers_do_not_reach_ack_or_storage() {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, source) = fixture(&pool).await;
    let mut batch = report(&source, 1, source.connection);
    for n in 0..100 {
        batch.origin = format!("fixture_identifier_{n}");
        let ack = source.ingest(&pool, &batch).await.unwrap();
        assert!(!ack.accepted);
        assert!(!format!("{ack:?}").contains("fixture_identifier"));
    }
    assert!(ids(&pool, &seed).await.is_empty());
    assert_eq!(
        wire::count(
            &pool,
            "select count(*) from diagnostic_cursors c where c::text like '%fixture_identifier%'"
        )
        .await,
        0
    );
    assert_eq!(
        wire::count(&pool, "select count(*) from diagnostic_cursors").await,
        1
    );
    assert!(
        source
            .ingest(&pool, &report(&source, 2, source.connection))
            .await
            .unwrap()
            .accepted
    );
}
#[tokio::test]
async fn retry_of_evicted_fact_preserves_history_and_loss_progress() {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, a) = fixture(&pool).await;
    let other = testkit::seed(&pool).await;
    let batch = report(&a, 1, a.connection);
    let ack = a.ingest(&pool, &batch).await.unwrap();
    assert!(ack.accepted);
    let first = ids(&pool, &seed).await[0];
    sqlx::query("update diagnostic_facts set received_at=clock_timestamp()-interval '2 hours'")
        .execute(&pool)
        .await
        .unwrap();
    fill(&pool, &seed, 1999, 1).await;
    fill(&pool, &other, 1, 1).await;
    let control = ids(&pool, &other).await;
    let mut tx = pool.begin().await.unwrap();
    record_watch(&mut tx, seed.machine_id).await.unwrap();
    tx.commit().await.unwrap();
    let retained = ids(&pool, &seed).await;
    assert_eq!(retained.len(), 2000);
    assert!(!retained.contains(&first));
    assert_eq!(a.ingest(&pool, &batch).await.unwrap(), ack);
    let b = a.replacement();
    b.open(&pool).await.unwrap();
    assert!(
        b.ingest(&pool, &report(&b, 1, a.connection))
            .await
            .unwrap()
            .accepted
    );
    assert_eq!(ids(&pool, &seed).await, retained);
    assert_eq!(ids(&pool, &other).await, control);
    assert_eq!(
        wire::count(&pool, "select lost from diagnostic_cursors").await,
        2
    );
}
#[tokio::test]
async fn close_only_scope_is_bounded() {
    let pool = canterlot_hub::testkit::db().await;
    let (_, source) = fixture(&pool).await;
    sqlx::query("insert into diagnostic_episodes(machine_id,connection_id,journal_id,restore_generation,authority,opened_at,closed_at)
        select machine_id,gen_random_uuid(),journal_id,restore_generation,authority,now()-interval '1 hour',now()-interval '1 hour'
        from diagnostic_episodes cross join generate_series(1,2000)").execute(&pool).await.unwrap();
    source.close(&pool, "stream_end").await.unwrap();
    let b = source.replacement();
    b.open(&pool).await.unwrap();
    b.close(&pool, "stream_end").await.unwrap();
    let rows: Vec<Uuid> = sqlx::query_scalar("select connection_id from diagnostic_episodes")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2000);
    assert!(rows.contains(&source.connection) && rows.contains(&b.connection));
}
#[tokio::test]
async fn expired_origin_does_not_reopen() {
    let pool = canterlot_hub::testkit::db().await;
    let (_, source) = fixture(&pool).await;
    source.close(&pool, "stream_end").await.unwrap();
    sqlx::query("update diagnostic_episodes set closed_at=now()-interval '8 days'")
        .execute(&pool)
        .await
        .unwrap();
    let b = source.replacement();
    b.open(&pool).await.unwrap();
    assert!(
        b.ingest(&pool, &report(&b, 1, b.connection))
            .await
            .unwrap()
            .accepted
    );
    assert!(
        !b.ingest(&pool, &report(&b, 2, source.connection))
            .await
            .unwrap()
            .accepted
    );
    assert_eq!(
        wire::count(&pool, "select count(*) from diagnostic_episodes").await,
        1
    );
    // Два пробела первого пакета и ещё два плюс семь отклонённых наблюдений.
    // Повтор после замены соединения не добавляет потерь.
    let c = b.replacement();
    c.open(&pool).await.unwrap();
    assert!(
        !c.ingest(&pool, &report(&c, 2, source.connection))
            .await
            .unwrap()
            .accepted
    );
    assert_eq!(
        wire::count(&pool, "select lost from diagnostic_cursors").await,
        11
    );
}
#[tokio::test]
async fn concurrent_watch_and_batch_keep_scope_bounded() {
    let pool = canterlot_hub::testkit::db().await;
    let (seed, a) = fixture(&pool).await;
    fill(&pool, &seed, 1999, 1).await;
    let batch = report(&a, 1, a.connection);
    let barrier = tokio::sync::Barrier::new(2);
    let ((), ack) = tokio::join!(
        async {
            let mut tx = pool.begin().await.unwrap();
            barrier.wait().await;
            record_watch(&mut tx, seed.machine_id).await.unwrap();
            tx.commit().await.unwrap();
        },
        async {
            barrier.wait().await;
            a.ingest(&pool, &batch).await.unwrap()
        }
    );
    assert!(ack.accepted);
    assert_eq!(ids(&pool, &seed).await.len(), 2000);
    assert_eq!(
        wire::count(
            &pool,
            "select count(*) from diagnostic_facts where received_at>now()-interval '30 minutes'"
        )
        .await,
        2
    );
}
