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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct IssuanceQueueWait {
    pub blockers: Vec<i32>,
    pub stage: String,
    pub wait_event_type: Option<String>,
    pub wait_event: Option<String>,
    same_row_to_holder: bool,
}

impl IssuanceQueueWait {
    pub(super) fn matched(&self) -> bool {
        self.stage == "queue"
            && !self.blockers.is_empty()
            && self.wait_event_type.as_deref() == Some("Lock")
            && self.wait_event.is_some()
            && self.same_row_to_holder
    }
}

// Наружу выходят только PID, метка этапа и событие ожидания. Доказательство
// цепочки идёт по конкретной строке queue_state и XID держателя, без обхода
// произвольных блокировщиков.
pub(super) async fn observe_issuance_queue(
    observer: &mut PgConnection,
    waiter: i32,
    holder: i32,
    conversation: Uuid,
    expected: &str,
) -> Option<IssuanceQueueWait> {
    sqlx::query_as(
        "with target as (
           select split_part(btrim(ctid::text, '()'), ',', 1)::bigint as target_page,
                  split_part(btrim(ctid::text, '()'), ',', 2)::bigint as target_tuple
             from queue_state
            where conversation_id=$4
         ),
         proved as (
           select (
             exists (
               select 1
                 from pg_locks waiting
                 join pg_locks held
                   on held.locktype='transactionid'
                  and held.transactionid=waiting.transactionid
                  and held.granted and held.pid=$2
                 cross join target t
                where waiting.pid=$1
                  and waiting.locktype='transactionid'
                  and not waiting.granted
                  and exists (
                    select 1 from pg_locks waiter_tuple
                     where waiter_tuple.pid=$1
                       and waiter_tuple.locktype='tuple'
                       and waiter_tuple.relation='queue_state'::regclass
                       and waiter_tuple.page=t.target_page
                       and waiter_tuple.tuple=t.target_tuple
                  )
             ) or exists (
               select 1
                 from pg_locks waiter_tuple
                 join pg_locks blocker_tuple
                   on blocker_tuple.locktype='tuple'
                  and blocker_tuple.granted
                  and blocker_tuple.relation=waiter_tuple.relation
                  and blocker_tuple.page=waiter_tuple.page
                  and blocker_tuple.tuple=waiter_tuple.tuple
                 join pg_locks blocker_xid
                   on blocker_xid.pid=blocker_tuple.pid
                  and blocker_xid.locktype='transactionid'
                  and not blocker_xid.granted
                 join pg_locks holder_xid
                   on holder_xid.locktype='transactionid'
                  and holder_xid.transactionid=blocker_xid.transactionid
                  and holder_xid.granted and holder_xid.pid=$2
                 cross join target t
                where waiter_tuple.pid=$1
                  and waiter_tuple.locktype='tuple'
                  and not waiter_tuple.granted
                  and waiter_tuple.relation='queue_state'::regclass
                  and waiter_tuple.page=t.target_page
                  and waiter_tuple.tuple=t.target_tuple
                  and blocker_tuple.pid=any(pg_blocking_pids($1))
             )
           ) as same_row_to_holder
         ),
         waiter as (
           select query, wait_event_type, wait_event, pg_blocking_pids(pid) as blockers
             from pg_stat_activity
            where pid=$1 and datname=current_database()
         )
         select w.blockers,
                case when regexp_replace(w.query, '\\s+', ' ', 'g') = $3
                     then 'queue' else 'other' end,
                w.wait_event_type, w.wait_event, p.same_row_to_holder
           from waiter w cross join proved p",
    )
    .bind(waiter)
    .bind(holder)
    .bind(expected)
    .bind(conversation)
    .fetch_optional(observer)
    .await
    .unwrap()
    .map(
        |(blockers, stage, wait_event_type, wait_event, same_row_to_holder)| IssuanceQueueWait {
            blockers,
            stage,
            wait_event_type,
            wait_event,
            same_row_to_holder,
        },
    )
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

#[tokio::test]
async fn issuance_queue_barrier_requires_exact_waiter_and_same_row_chain() {
    const QUEUE: &str = "select not closed from queue_state where conversation_id=$1 for update";
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let conversation = seed.conversation_id;
    let other_conversation = Uuid::now_v7();
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,workdir)
         values($1,$2,$3,'synthetic','/tmp/w')",
    )
    .bind(other_conversation)
    .bind(seed.owner_id)
    .bind(seed.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("insert into queue_state(conversation_id) values($1)")
        .bind(other_conversation)
        .execute(&pool)
        .await
        .unwrap();
    let mut observer = pool.acquire().await.unwrap();
    let mut holder = pool.begin().await.unwrap();
    let holder_pid = pid(&mut holder).await;
    for id in [conversation, other_conversation] {
        let locked: i32 = sqlx::query_scalar(
            "select pg_backend_pid() from queue_state where conversation_id=$1 for update",
        )
        .bind(id)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
        assert_eq!(locked, holder_pid);
    }

    let mut unrelated = pool.begin().await.unwrap();
    let unrelated_pid = pid(&mut unrelated).await;
    let unrelated_wait = async move {
        let open = sqlx::query_scalar::<_, bool>(QUEUE)
            .bind(other_conversation)
            .fetch_one(&mut *unrelated)
            .await
            .unwrap();
        unrelated.rollback().await.unwrap();
        open
    };
    tokio::pin!(unrelated_wait);
    let unrelated_observed = {
        let barrier = super::wait_for_issuance_lock(
            &mut observer,
            unrelated_pid,
            holder_pid,
            other_conversation,
            "other_row_queue",
            QUEUE,
        );
        tokio::pin!(barrier);
        tokio::select! {
            biased;
            open = &mut unrelated_wait => panic!("unrelated queue waiter completed early (open={open})"),
            observed = &mut barrier => observed,
        }
    };
    assert!(unrelated_observed.matched());
    let wrong_row = observe_issuance_queue(
        &mut observer,
        unrelated_pid,
        holder_pid,
        conversation,
        QUEUE,
    )
    .await
    .unwrap();
    assert!(
        !wrong_row.matched(),
        "another queue row satisfied barrier: {wrong_row:?}"
    );

    let mut head = pool.begin().await.unwrap();
    let head_pid = pid(&mut head).await;
    let head_wait = async move {
        let open = sqlx::query_scalar::<_, bool>(QUEUE)
            .bind(conversation)
            .fetch_one(&mut *head)
            .await
            .unwrap();
        head.rollback().await.unwrap();
        open
    };
    tokio::pin!(head_wait);
    let head_observed = {
        let barrier = super::wait_for_issuance_lock(
            &mut observer,
            head_pid,
            holder_pid,
            conversation,
            "head_queue",
            QUEUE,
        );
        tokio::pin!(barrier);
        tokio::select! {
            biased;
            open = &mut head_wait => panic!("head queue waiter completed early (open={open})"),
            observed = &mut barrier => observed,
        }
    };
    assert!(head_observed.matched());
    assert_eq!(head_observed.blockers, vec![holder_pid]);
    let wrong_statement = observe_issuance_queue(
        &mut observer,
        head_pid,
        holder_pid,
        conversation,
        "select id from queue_state where conversation_id=$1 for update",
    )
    .await
    .unwrap();
    assert!(
        !wrong_statement.matched(),
        "wrong statement satisfied barrier: {wrong_statement:?}"
    );
    assert_eq!(wrong_statement.stage, "other");

    let mut expected = pool.begin().await.unwrap();
    let expected_pid = pid(&mut expected).await;
    let idle = observe_issuance_queue(&mut observer, expected_pid, holder_pid, conversation, QUEUE)
        .await
        .unwrap();
    assert!(
        !idle.matched(),
        "unrelated waiter satisfied expected PID barrier: {idle:?}"
    );
    let expected_wait = async move {
        let open = sqlx::query_scalar::<_, bool>(QUEUE)
            .bind(conversation)
            .fetch_one(&mut *expected)
            .await
            .unwrap();
        expected.rollback().await.unwrap();
        open
    };
    tokio::pin!(expected_wait);
    let expected_observed = {
        let barrier = super::wait_for_issuance_lock(
            &mut observer,
            expected_pid,
            holder_pid,
            conversation,
            "expected_queue",
            QUEUE,
        );
        tokio::pin!(barrier);
        tokio::select! {
            biased;
            open = &mut expected_wait => panic!("expected queue waiter completed early (open={open})"),
            observed = &mut barrier => observed,
        }
    };
    assert!(expected_observed.matched());
    assert_eq!(expected_observed.blockers, vec![head_pid]);

    holder.commit().await.unwrap();
    assert!(
        timeout(WAIT, unrelated_wait)
            .await
            .expect("unrelated queue release")
            .unwrap()
    );
    assert!(
        timeout(WAIT, head_wait)
            .await
            .expect("head queue release")
            .unwrap()
    );
    assert!(
        timeout(WAIT, expected_wait)
            .await
            .expect("expected queue release")
            .unwrap()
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
