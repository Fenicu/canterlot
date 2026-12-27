use super::*;
use sqlx::PgConnection;

pub(super) async fn dedicated_pool(pool: &PgPool, slots: u32) -> PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(slots)
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .unwrap()
}

pub(super) async fn pid(conn: &mut PgConnection) -> i32 {
    sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(conn)
        .await
        .unwrap()
}

pub(super) async fn hold_queue(conn: &mut PgConnection, conversation: Uuid) -> i32 {
    sqlx::query_scalar(
        "select pg_backend_pid() from queue_state where conversation_id=$1 for update",
    )
    .bind(conversation)
    .fetch_one(conn)
    .await
    .unwrap()
}

#[derive(Debug, sqlx::FromRow)]
struct Observation {
    blockers: Vec<i32>,
    stage: String,
    wait_event_type: Option<String>,
    wait_event: Option<String>,
}

impl Observation {
    // Отдельное соединение вне транзакции обновляет снимок при каждом чтении.
    // Наружу выходит только метка запроса, даже если на замке оказался другой код.
    async fn read(observer: &mut PgConnection, waiter: i32) -> Self {
        sqlx::query_as(
            "with blocked as materialized (select pg_blocking_pids($1) as blockers)
             select blockers, wait_event_type, wait_event,
               case regexp_replace(query, '\\s+', ' ', 'g')
                 when 'select not closed from queue_state where conversation_id=$1 for update'
                   then 'queue'
                 when 'select pg_advisory_xact_lock(hashtextextended(''canterlot:attributes:''||$1::text,0))'
                   then 'owner'
                 when 'select q.conversation_id from queue_state q join conversations c on c.id=q.conversation_id \
                       where (c.id=any($1) or c.side_of=any($1)) and c.owner_id=$2 \
                       order by q.conversation_id for update of q'
                   then 'purge_queue'
                 else 'other'
               end as stage
             from blocked cross join pg_stat_activity
             where pid=$1 and datname=current_database()",
        )
        .bind(waiter)
        .fetch_optional(observer)
        .await
        .unwrap_or_else(|_| panic!("lock observation failed for waiter {waiter}"))
        .unwrap_or_else(|| panic!("waiter {waiter} disappeared"))
    }

    fn matches(&self, holder: i32, stage: &str) -> bool {
        self.blockers == [holder]
            && self.stage == stage
            && self.wait_event_type.as_deref() == Some("Lock")
            && self.wait_event.is_some()
    }
}

// Конкурент уже ждёт, а проверяемый процесс ещё не начал выдачу.
// Проверяем выбор процесса независимо от порядка опроса готовых ветвей.
pub(super) async fn assert_no_queue_wait(observer: &mut PgConnection, waiter: i32, holder: i32) {
    let sample = Observation::read(observer, waiter).await;
    assert!(
        !sample.matches(holder, "queue"),
        "unexpected lock for waiter {waiter}: {sample:?}"
    );
}

// Ранний отказ не оставит ожидающего процесса. Возвращаем ответ участника сразу,
// чтобы отличать отказ от отсутствующего или неожиданного замка.
pub(super) async fn wait<F: Future>(
    observer: &mut PgConnection,
    waiter: i32,
    holder: i32,
    stage: &'static str,
    operation: F,
) -> Result<(), F::Output> {
    let mut last = None;
    tokio::select! {
        result = operation => {
            eprintln!("waiter {waiter} finished before {stage} lock held by {holder}; last observation {last:?}");
            Err(result)
        },
        lock = observe_backend(async || {
            let sample = Observation::read(observer, waiter).await;
            // Переход на следующий запрос и смена блокировщика не атомарны.
            let matches = sample.matches(holder, stage);
            last = Some(sample);
            matches.then_some(())
        }) => {
            lock.unwrap_or_else(|| panic!(
                "waiter {waiter} missed {stage} lock held by {holder}; last observation {last:?}"
            ));
            Ok(())
        }
    }
}
