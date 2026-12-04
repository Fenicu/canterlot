//! Поставленные чередования транзакций: тест сам держит замки одной стороны, настоящий код
//! идёт другой, а порядок проверяется по тому, что он успел занять, пока ждёт.

use std::{
    future::Future,
    sync::atomic::{AtomicBool, Ordering},
};

use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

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

/// Для проверки, где допустимы оба исхода: другая сторона закончила или встала за этой
/// транзакцией.
async fn finished_or_waiting_behind(pool: &PgPool, holder: i32, done: &AtomicBool) {
    for _ in 0..POLLS {
        if done.load(Ordering::SeqCst) || waiting(pool, holder).await > 0 {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("neither finished nor waiting");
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

/// Учётная запись харнесса сменилась между чтением и замком пути `path`: взятая им строка пары
/// уже не та, а новую держит разбор лимитов, который ждёт очередь `queue`. Путь не должен ждать
/// новую строку, держа эту очередь. Строка прежней пары сначала занята, чтобы смена пришлась
/// ровно между чтением и замком.
pub async fn relabel_before_the_lock<T>(
    pool: &PgPool,
    machine: Uuid,
    harness: &str,
    queue: Uuid,
    path: impl Future<Output = T>,
) -> T {
    let provider = canterlot_proto::harness::provider_of(harness).unwrap();
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title) values($1,$2,$3,$2)
         on conflict do nothing",
    )
    .bind(machine)
    .bind(harness)
    .bind(provider)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into provider_limits(provider,account) values($1,'owner'),($1,'other')
         on conflict do nothing",
    )
    .bind(provider)
    .execute(pool)
    .await
    .unwrap();
    let lock = |account: &'static str| async move {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            "select provider from provider_limits where provider=$1 and account=$2 for update",
        )
        .bind(provider)
        .bind(account)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx
    };
    let mut old = lock("owner").await;
    let old_pid = pid(&mut old).await;
    let done = AtomicBool::new(false);
    let path = async {
        let result = path.await;
        done.store(true, Ordering::SeqCst);
        result
    };
    let probe = async {
        // Путь прочитал прежнюю учётную запись и встал на её строке.
        waiting_behind(pool, old_pid, 1).await;
        let relabelled = sqlx::query(
            "update machine_harnesses set account='other' where machine_id=$1 and harness=$2",
        )
        .bind(machine)
        .bind(harness)
        .execute(pool)
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(relabelled, 1);
        let mut rule = lock("other").await;
        let rule_pid = pid(&mut rule).await;
        old.commit().await.unwrap();
        // Путь либо закончил без новой строки, либо встал на ней.
        finished_or_waiting_behind(pool, rule_pid, &done).await;
        assert_free(
            &mut rule,
            "select conversation_id from queue_state where conversation_id=$1 for update nowait",
            queue,
        )
        .await;
        rule.commit().await.unwrap();
    };
    let (result, ()) = tokio::join!(path, probe);
    result
}
