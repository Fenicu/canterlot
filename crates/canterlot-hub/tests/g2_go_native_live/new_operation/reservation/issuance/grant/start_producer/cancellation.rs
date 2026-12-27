use super::*;
use canterlot_hub::testkit::TestResponse;
use serde_json::Value;
use std::future::Future;

pub(super) const KEY: &str = "owner-response-loss";
const LOCK: i64 = 741624;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Boundary {
    BeforeReceiptRollback,
    Commit,
}

pub(super) async fn receipts(f: &Fixture) -> Vec<Value> {
    sqlx::query_scalar("select response from idempotency_keys where owner_id=$1 and key=$2")
        .bind(f.scope().owner)
        .bind(KEY)
        .fetch_all(&f.pool)
        .await
        .unwrap()
}

pub(super) async fn cancel_request(
    f: &Fixture,
    request: impl Future<Output = TestResponse>,
    boundary: Boundary,
) {
    let (setup, query) = match boundary {
        Boundary::BeforeReceiptRollback => (
            "create function test_owner_receipt() returns trigger language plpgsql as $$
             begin
                 perform pg_advisory_xact_lock(741624);
                 raise exception 'synthetic rollback before owner receipt';
             end $$;
             create trigger test_owner_receipt before insert on idempotency_keys
             for each row when (new.key = 'owner-response-loss')
             execute function test_owner_receipt();",
            "insert into idempotency_keys%",
        ),
        Boundary::Commit => (
            "create function test_owner_receipt() returns trigger language plpgsql as $$
             begin perform pg_advisory_xact_lock(741624); return new; end $$;
             create constraint trigger test_owner_receipt after insert on idempotency_keys
             deferrable initially deferred for each row when (new.key = 'owner-response-loss')
             execute function test_owner_receipt();",
            "COMMIT",
        ),
    };
    sqlx::raw_sql(setup).execute(&f.pool).await.unwrap();
    let mut blocker = f.pool.begin().await.unwrap();
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let lock = "select pg_advisory_xact_lock($1)";
    sqlx::query(lock)
        .bind(LOCK)
        .execute(&mut *blocker)
        .await
        .unwrap();

    // Уничтожаем будущее всего HTTP-запроса, пока его транзакцию держит
    // именно этот замок. Вторая ветка не позволит принять готовый ответ за отмену.
    let mut request = Box::pin(request);
    tokio::select! {
        pid = wait_blocking_query(&f.pool, holder, query) => assert_ne!(pid, holder),
        response = &mut request => panic!("HTTP responded before cancellation: {}", response.status),
    }
    drop(request);
    assert!(
        receipts(f).await.is_empty(),
        "receipt visible before unlock"
    );
    blocker.commit().await.unwrap();
    // Ожидающий запрос уже стоит в очереди на замок. Он освободит его
    // после фиксации или отката, прежде чем этот запрос получит замок.
    sqlx::query(lock).bind(LOCK).execute(&f.pool).await.unwrap();
    if boundary == Boundary::BeforeReceiptRollback {
        sqlx::query("drop trigger test_owner_receipt on idempotency_keys")
            .execute(&f.pool)
            .await
            .unwrap();
    }
}
