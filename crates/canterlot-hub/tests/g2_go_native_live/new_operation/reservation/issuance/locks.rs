use super::*;
use sqlx::PgConnection;

pub(super) const QUEUE_NOT_CLOSED: &str =
    "select not closed from queue_state where conversation_id=$1 for update";
pub(super) const PURGE_QUEUE: &str = "select q.conversation_id from queue_state q join conversations c on c.id=q.conversation_id where (c.id=any($1) or c.side_of=any($1)) and c.owner_id=$2 order by q.conversation_id for update of q";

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
        matches!(self.stage.as_str(), "queue" | "purge_queue")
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
        |(blockers, stage, wait_event_type, wait_event, same_row_to_holder)| {
            let stage = if stage == "queue" && expected == PURGE_QUEUE {
                "purge_queue".to_owned()
            } else {
                stage
            };
            IssuanceQueueWait {
                blockers,
                stage,
                wait_event_type,
                wait_event,
                same_row_to_holder,
            }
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
pub(super) async fn assert_no_queue_wait(
    observer: &mut PgConnection,
    waiter: i32,
    holder: i32,
    conversation: Uuid,
    statement: &str,
) {
    let sample = observe_issuance_queue(observer, waiter, holder, conversation, statement).await;
    assert!(
        !sample.as_ref().is_some_and(IssuanceQueueWait::matched),
        "unexpected lock for waiter {waiter}: {sample:?}"
    );
}

// Ранний отказ возвращает результат операции, а совпавшее наблюдение — точную
// доказанную цепочку ожидания очереди. Диагностика содержит только PID и этап.
pub(super) async fn wait_for_queue<F: Future>(
    observer: &mut PgConnection,
    waiter: i32,
    holder: i32,
    conversation: Uuid,
    stage: &'static str,
    statement: &str,
    operation: F,
) -> Result<IssuanceQueueWait, F::Output> {
    tokio::select! {
        biased;
        result = operation => {
            eprintln!("waiter {waiter} finished before {stage} lock held by {holder}");
            Err(result)
        },
        observed = super::wait_for_issuance_lock(
            observer,
            waiter,
            holder,
            conversation,
            stage,
            statement,
        ) => Ok(observed),
    }
}

#[tokio::test]
async fn issuance_queue_barrier_requires_exact_waiter_and_same_row_chain() {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let conversation = seed.conversation_id;
    let other_conversation =
        testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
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
        let open = sqlx::query_scalar::<_, bool>(QUEUE_NOT_CLOSED)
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
            QUEUE_NOT_CLOSED,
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
        QUEUE_NOT_CLOSED,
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
        let open = sqlx::query_scalar::<_, bool>(QUEUE_NOT_CLOSED)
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
            QUEUE_NOT_CLOSED,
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
    let idle = observe_issuance_queue(
        &mut observer,
        expected_pid,
        holder_pid,
        conversation,
        QUEUE_NOT_CLOSED,
    )
    .await
    .unwrap();
    assert!(
        !idle.matched(),
        "unrelated waiter satisfied expected PID barrier: {idle:?}"
    );
    let expected_wait = async move {
        let open = sqlx::query_scalar::<_, bool>(QUEUE_NOT_CLOSED)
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
            QUEUE_NOT_CLOSED,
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
    );
    assert!(timeout(WAIT, head_wait).await.expect("head queue release"));
    assert!(
        timeout(WAIT, expected_wait)
            .await
            .expect("expected queue release")
    );
}

#[tokio::test]
async fn issuance_queue_purge_stage_requires_exact_row_holder_and_stage() {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let conversation = seed.conversation_id;
    let owner = seed.owner_id;
    let other_conversation = testkit::seed_conversation(&pool, owner, seed.machine_id).await;
    let mut observer = pool.acquire().await.unwrap();

    let mut holder = pool.begin().await.unwrap();
    let holder_pid = hold_queue(&mut holder, conversation).await;
    let mut other_holder = pool.begin().await.unwrap();
    let other_holder_pid = hold_queue(&mut other_holder, other_conversation).await;

    let mut purge = pool.begin().await.unwrap();
    let purge_pid = pid(&mut purge).await;
    let direct = async move {
        let rows: Vec<Uuid> = sqlx::query_scalar(PURGE_QUEUE)
            .bind(vec![conversation])
            .bind(owner)
            .fetch_all(&mut *purge)
            .await
            .unwrap();
        purge.rollback().await.unwrap();
        rows
    };
    tokio::pin!(direct);
    let observed = wait_for_queue(
        &mut observer,
        purge_pid,
        holder_pid,
        conversation,
        "purge_queue",
        PURGE_QUEUE,
        &mut direct,
    )
    .await
    .unwrap_or_else(|rows| panic!("purge waiter completed early: {rows:?}"));
    assert!(observed.matched());
    assert_eq!(observed.stage, "purge_queue");
    assert_eq!(observed.blockers, [holder_pid]);

    let wrong_stage = observe_issuance_queue(
        &mut observer,
        purge_pid,
        holder_pid,
        conversation,
        QUEUE_NOT_CLOSED,
    )
    .await
    .unwrap();
    assert!(!wrong_stage.matched());
    assert_eq!(wrong_stage.stage, "other");
    let wrong_row = observe_issuance_queue(
        &mut observer,
        purge_pid,
        holder_pid,
        other_conversation,
        PURGE_QUEUE,
    )
    .await
    .unwrap();
    assert!(
        !wrong_row.matched(),
        "wrong row satisfied purge barrier: {wrong_row:?}"
    );
    assert_eq!(wrong_row.stage, "purge_queue");
    let wrong_holder = observe_issuance_queue(
        &mut observer,
        purge_pid,
        other_holder_pid,
        conversation,
        PURGE_QUEUE,
    )
    .await
    .unwrap();
    assert!(
        !wrong_holder.matched(),
        "unrelated transaction satisfied purge barrier: {wrong_holder:?}"
    );

    // Строгий случай владельца остаётся прямым ожиданием advisory-замка.
    let advisory =
        "select pg_advisory_xact_lock(hashtextextended('canterlot:attributes:'||$1::text,0))";
    let mut owner_holder = pool.begin().await.unwrap();
    let owner_holder_pid = pid(&mut owner_holder).await;
    sqlx::query(advisory)
        .bind(owner)
        .execute(&mut *owner_holder)
        .await
        .unwrap();
    let mut owner_waiter = pool.begin().await.unwrap();
    let owner_waiter_pid = pid(&mut owner_waiter).await;
    let owner_wait = async move {
        sqlx::query(advisory)
            .bind(owner)
            .execute(&mut *owner_waiter)
            .await
            .unwrap();
        owner_waiter.rollback().await.unwrap();
    };
    tokio::pin!(owner_wait);
    wait(
        &mut observer,
        owner_waiter_pid,
        owner_holder_pid,
        "owner",
        &mut owner_wait,
    )
    .await
    .expect("owner waiter completed before the advisory lock");
    let owner_stage = observe_issuance_queue(
        &mut observer,
        owner_waiter_pid,
        owner_holder_pid,
        conversation,
        QUEUE_NOT_CLOSED,
    )
    .await
    .unwrap();
    assert!(
        !owner_stage.matched(),
        "owner advisory wait satisfied queue barrier: {owner_stage:?}"
    );
    assert_eq!(owner_stage.stage, "other");
    owner_holder.rollback().await.unwrap();
    timeout(WAIT, owner_wait)
        .await
        .expect("owner advisory release");

    holder.commit().await.unwrap();
    let rows = timeout(WAIT, direct)
        .await
        .expect("direct purge after queue release");
    assert_eq!(rows, vec![conversation]);

    let mut head_holder = pool.begin().await.unwrap();
    let head_holder_pid = hold_queue(&mut head_holder, conversation).await;
    let mut head = pool.begin().await.unwrap();
    let head_pid = pid(&mut head).await;
    let head_wait = async move {
        let open = sqlx::query_scalar::<_, bool>(QUEUE_NOT_CLOSED)
            .bind(conversation)
            .fetch_one(&mut *head)
            .await
            .unwrap();
        head.rollback().await.unwrap();
        open
    };
    tokio::pin!(head_wait);
    let head_observed = wait_for_queue(
        &mut observer,
        head_pid,
        head_holder_pid,
        conversation,
        "head_queue",
        QUEUE_NOT_CLOSED,
        &mut head_wait,
    )
    .await
    .unwrap_or_else(|open| panic!("head queue waiter completed early (open={open})"));
    assert!(head_observed.matched());
    assert_eq!(head_observed.blockers, [head_holder_pid]);

    let mut queued_purge = pool.begin().await.unwrap();
    let queued_purge_pid = pid(&mut queued_purge).await;
    let queued = async move {
        let rows: Vec<Uuid> = sqlx::query_scalar(PURGE_QUEUE)
            .bind(vec![conversation])
            .bind(owner)
            .fetch_all(&mut *queued_purge)
            .await
            .unwrap();
        queued_purge.rollback().await.unwrap();
        rows
    };
    tokio::pin!(queued);
    let observed = wait_for_queue(
        &mut observer,
        queued_purge_pid,
        head_holder_pid,
        conversation,
        "queued_purge_queue",
        PURGE_QUEUE,
        &mut queued,
    )
    .await
    .unwrap_or_else(|rows| panic!("queued purge waiter completed early: {rows:?}"));
    assert!(observed.matched());
    assert_eq!(observed.stage, "purge_queue");
    assert_eq!(observed.blockers, [head_pid]);
    let wrong_row = observe_issuance_queue(
        &mut observer,
        queued_purge_pid,
        head_holder_pid,
        other_conversation,
        PURGE_QUEUE,
    )
    .await
    .unwrap();
    assert!(!wrong_row.matched());
    let wrong_holder = observe_issuance_queue(
        &mut observer,
        queued_purge_pid,
        other_holder_pid,
        conversation,
        PURGE_QUEUE,
    )
    .await
    .unwrap();
    assert!(!wrong_holder.matched());

    head_holder.commit().await.unwrap();
    assert!(timeout(WAIT, head_wait).await.expect("head queue release"));
    let rows = timeout(WAIT, queued)
        .await
        .expect("queued purge after queue release");
    assert_eq!(rows, vec![conversation]);
    other_holder.rollback().await.unwrap();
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
