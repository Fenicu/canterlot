//! Поставленные чередования транзакций: тест сам держит замки одной стороны, настоящий код
//! идёт другой, а порядок проверяется по тому, что он успел занять, пока ждёт.

use std::sync::atomic::{AtomicBool, Ordering};

use sqlx::{PgPool, Postgres, Transaction};

/// Столько раз опрашивается база, прежде чем признать, что сигнала не будет.
const POLLS: usize = 200_000;

/// Соединение транзакции, за которой встают в очередь.
pub async fn pid(tx: &mut Transaction<'static, Postgres>) -> i32 {
    sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut **tx)
        .await
        .unwrap()
}

/// Сколько соединений стоит за этой транзакцией, напрямую или через другие. Просто «кто-то
/// ждёт замок» мало: короткое постороннее ожидание пустило бы проверку раньше времени.
async fn waiting(pool: &PgPool, holder: i32) -> i64 {
    sqlx::query_scalar(
        "with recursive chain(pid) as (
           select pid from pg_stat_activity
            where datname=current_database() and $1=any(pg_blocking_pids(pid))
           union
           select a.pid from pg_stat_activity a join chain c on c.pid=any(pg_blocking_pids(a.pid))
         ) select count(*) from chain",
    )
    .bind(holder)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Ждёт, пока за транзакцией не встанут `count` соединений.
pub async fn waiting_behind(pool: &PgPool, holder: i32, count: i64) {
    for _ in 0..POLLS {
        if waiting(pool, holder).await >= count {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("{count} waiting backends never appeared");
}

/// Другая сторона обязана закончить, ни разу не встав за этой транзакцией.
pub async fn finishes_without_waiting(pool: &PgPool, holder: i32, done: &AtomicBool) {
    for _ in 0..POLLS {
        if done.load(Ordering::SeqCst) {
            return;
        }
        assert_eq!(
            waiting(pool, holder).await,
            0,
            "the other side must not wait"
        );
        tokio::task::yield_now().await;
    }
    panic!("never finished");
}

/// Берёт замок без ожидания. Отказ значит, что ждущая сторона уже держит то, что эта
/// транзакция возьмёт следующим, то есть порядок обратный. Взаимную блокировку так видно
/// сразу и без расчёта на то, кого из двоих выберет жертвой PostgreSQL.
pub async fn assert_free(
    tx: &mut Transaction<'static, Postgres>,
    sql: &'static str,
    key: impl for<'q> sqlx::Encode<'q, Postgres> + sqlx::Type<Postgres> + Send,
) {
    sqlx::query(sql)
        .bind(key)
        .execute(&mut **tx)
        .await
        .unwrap_or_else(|error| panic!("the waiting side already holds it: {sql}: {error}"));
}
