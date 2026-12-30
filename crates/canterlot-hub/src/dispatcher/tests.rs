use super::*;
use crate::{
    background::tests::{arm, reached},
    delivery::submit::ContentBlock,
    executions,
    model::ExecutionState,
    testkit::{self, Seed},
};
use sqlx::postgres::{PgListener, PgPoolOptions};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(12);

async fn running(pool: &PgPool, seed: &Seed) {
    let execution = executions::start(pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, execution.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
}

async fn enqueue(pool: &PgPool, seed: &Seed) -> Uuid {
    submit::submit_input(
        pool,
        SubmitInput {
            owner_id: seed.owner_id,
            conversation_id: seed.conversation_id,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text {
                text: "synthetic input".into(),
            }],
            received_at: chrono::Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap()
    .input_id
}

const WAIT_SQL: &str = "select * from queue_state where conversation_id = $1 for update";

struct Lock {
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
    pid: i32,
    tuple: String,
}

async fn lock(pool: &PgPool, chat: Uuid) -> Lock {
    let mut tx = crate::db::begin(pool).await.unwrap();
    let (pid, tuple): (i32, String) = sqlx::query_as(
        "select pg_backend_pid(), ctid::text from queue_state
          where conversation_id=$1 for update",
    )
    .bind(chat)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    Lock { tx, pid, tuple }
}

// Тот же узкий шаблон непрерывности, что у грантов нативной выдачи: замок
// проверяется по фактическому tuple строки и transactionid держателя, а метки
// события ожидания остаются диагностикой.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
struct QueueWait {
    pid: i32,
    vxid: String,
    holder_xid: String,
    query: String,
    query_start: chrono::DateTime<chrono::Utc>,
    wait_start: chrono::DateTime<chrono::Utc>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct Observation {
    #[sqlx(flatten)]
    request: QueueWait,
    wait_event_type: Option<String>,
    wait_event: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WaitProof {
    holder_pid: i32,
    request: QueueWait,
}

fn arrival_labels(observation: &Observation) -> bool {
    observation.wait_event_type.as_deref() == Some("Lock")
        && observation.wait_event.as_deref() == Some("transactionid")
}

fn wait_continues(first: &QueueWait, second: &Observation) -> bool {
    // Метки wait_event могут кратковременно пропадать у того же запроса;
    // непрерывность держится на точной идентичности живой заявки на замок.
    second.request == *first
}

async fn observe_wait(
    observer: &mut sqlx::PgConnection,
    holder_pid: i32,
    holder_tuple: &str,
) -> Option<Observation> {
    let mut rows = sqlx::query_as::<_, Observation>(
        "with locks as materialized (select * from pg_locks)
         select a.pid, w.virtualtransaction as vxid, h.transactionid::text as holder_xid,
                a.query, a.query_start, w.waitstart as wait_start,
                a.wait_event_type, a.wait_event
         from locks w
         join locks t on t.pid=w.pid and t.virtualtransaction=w.virtualtransaction
           and t.locktype='tuple' and t.granted and t.relation=$2::text::regclass
           and format('(%s,%s)',t.page,t.tuple)=$3
         join locks h on h.transactionid=w.transactionid and h.granted and h.pid=$1
           and h.locktype='transactionid' and h.mode='ExclusiveLock'
         cross join lateral (
             select pid, query, query_start, wait_event_type, wait_event
             from pg_stat_activity
             where pid=w.pid and datid=t.database and datname=current_database()
               and state='active'
             offset 0
         ) a
         where w.locktype='transactionid' and not w.granted and w.mode='ShareLock'
           and w.waitstart is not null and pg_blocking_pids(a.pid)=array[$1]
           and regexp_replace(a.query, '\\s+', ' ', 'g') = $4",
    )
    .bind(holder_pid)
    .bind("queue_state")
    .bind(holder_tuple)
    .bind(WAIT_SQL)
    .fetch_all(observer)
    .await
    .unwrap();
    assert!(rows.len() <= 1, "ambiguous queue barrier: {rows:?}");
    rows.pop()
}

async fn observe_holders(observer: &mut sqlx::PgConnection, holders: &[Lock]) -> Option<WaitProof> {
    let mut found: Option<WaitProof> = None;
    for holder in holders {
        let Some(observation) = observe_wait(observer, holder.pid, &holder.tuple).await else {
            continue;
        };
        if !arrival_labels(&observation) {
            continue;
        }
        let proof = WaitProof {
            holder_pid: holder.pid,
            request: observation.request,
        };
        if found
            .as_ref()
            .is_none_or(|current| proof.request.query_start < current.request.query_start)
        {
            found = Some(proof);
        }
    }
    found
}

async fn blocked(pool: &PgPool, holders: &[Lock]) -> WaitProof {
    let mut observer = pool.acquire().await.unwrap();
    timeout(LIMIT, async {
        loop {
            if let Some(proof) = observe_holders(&mut observer, holders).await {
                return proof;
            }
        }
    })
    .await
    .expect("no queue waiter")
}

async fn confirm_wait(pool: &PgPool, holder: &Lock, expected: &WaitProof) -> Option<WaitProof> {
    let mut observer = pool.acquire().await.unwrap();
    let observation = observe_wait(&mut observer, holder.pid, &holder.tuple).await?;
    let continues = wait_continues(&expected.request, &observation);
    let current = WaitProof {
        holder_pid: holder.pid,
        request: observation.request,
    };
    (continues && current.eq(expected)).then_some(current)
}

async fn arrive_wait(observer: &mut sqlx::PgConnection, holder: &Lock) -> Observation {
    timeout(LIMIT, async {
        loop {
            if let Some(observation) = observe_wait(observer, holder.pid, &holder.tuple).await
                && arrival_labels(&observation)
            {
                return observation;
            }
        }
    })
    .await
    .expect("no queue waiter")
}

async fn state(pool: &PgPool, input: Uuid) -> String {
    sqlx::query_scalar(
        "select concat_ws('/',i.state,c.delivery_state,c.dispatch_attempt,q.run_slot,
                 c.execution_id is not null,coalesce(q.run_slot_input_id=i.id,false))
         from inputs i join commands c on c.id=i.command_id
         join queue_state q on q.conversation_id=i.conversation_id where i.id=$1",
    )
    .bind(input)
    .fetch_one(pool)
    .await
    .unwrap()
}

const QUEUED: &str = "queued/held/0/free/f/f";
const SENT: &str = "dispatched/pending/1/dispatching/t/t";

async fn stamp(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select (extract(epoch from clock_timestamp())*1000000)::bigint")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Wake {
    Direct,
    Periodic,
    Available,
}

async fn measure(pool: PgPool, wake: Wake, contended: bool) {
    // Клон testkit по умолчанию не задаёт lock_timeout. Повторяем настройку db::connect.
    let service_pool = PgPoolOptions::new()
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("set lock_timeout = '5s'").execute(conn).await?;
                Ok(())
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let a = testkit::seed(&pool).await;
    let b = Seed {
        owner_id: a.owner_id,
        machine_id: a.machine_id,
        conversation_id: testkit::seed_conversation(&pool, a.owner_id, a.machine_id).await,
    };
    running(&pool, &a).await;
    running(&pool, &b).await;
    let timers = slow_sweep();
    let registry = Registry::new(timers.clone());
    let connect = || testkit::fake_session(&registry, a.machine_id, &["pilot_v1"], true);
    let mut session = (wake != Wake::Available).then(connect);
    let (dispatcher, rx) = Dispatcher::channel();
    let (stop, stopped) = watch::channel(false);
    let service = run(service_pool, registry.clone(), rx, timers, stopped);
    let mut scan = arm("dispatch_scan", 0);
    let mut task = None;
    let mut service = Some(service);
    // Вне проверки таймера ждём пустой начальный обход до записи ввода.
    if wake != Wake::Periodic {
        task = Some(tokio::spawn(service.take().unwrap()));
        reached(&mut scan, 1).await;
    }
    let mut chats = [a.conversation_id, b.conversation_id];
    let mut inputs = [enqueue(&pool, &a).await, enqueue(&pool, &b).await];
    for input in inputs {
        assert_eq!(state(&pool, input).await, QUEUED);
    }
    let mut listener = PgListener::connect_with(&pool).await.unwrap();
    listener.listen("canterlot_outbox").await.unwrap();
    let mut locks = Vec::new();
    if contended {
        locks.push(lock(&pool, chats[0]).await);
        if wake != Wake::Direct {
            locks.push(lock(&pool, chats[1]).await);
        }
    }
    let mut start = stamp(&pool).await;
    match wake {
        Wake::Periodic => task = Some(tokio::spawn(service.take().unwrap())),
        Wake::Available => session = Some(connect()),
        Wake::Direct => dispatcher.trigger(chats[0]),
    }
    let mut wait = None;
    if contended {
        // SQL не обещает порядок обхода. Оставляем занятым первый встреченный чат,
        // освобождаем второй и отсчитываем задержку с момента его готовности.
        let pair = blocked(&pool, &locks).await;
        if pair.holder_pid != locks[0].pid {
            chats.swap(0, 1);
            inputs.swap(0, 1);
            locks.swap(0, 1);
        }
        wait = Some(pair);
        start = stamp(&pool).await;
        if locks.len() == 2 {
            locks.pop().unwrap().tx.rollback().await.unwrap();
        }
    }
    if wake == Wake::Direct {
        dispatcher.trigger(chats[1]);
    }
    let latency = timeout(LIMIT, async {
        loop {
            listener.recv().await.unwrap();
            if state(&pool, inputs[1]).await == SENT {
                break stamp(&pool).await - start;
            }
        }
    })
    .await
    .expect("B did not dispatch");
    let still_waiting = if let Some(l) = locks.pop() {
        let expected = wait.as_ref().expect("blocked wait proof");
        let current = confirm_wait(&pool, &l, expected).await;
        let before = state(&pool, inputs[0]).await;
        eprintln!(
            "R8 {wake:?} B_us={latency} A={before} B={SENT} blocker_waiter={wait:?} at_B={current:?}"
        );
        assert_eq!(before, QUEUED);
        l.tx.rollback().await.unwrap();
        current
    } else {
        eprintln!("R8 {wake:?} idle B_us={latency} B={SENT}");
        None
    };
    timeout(LIMIT, async {
        while state(&pool, inputs[0]).await != SENT {
            listener.recv().await.unwrap();
        }
    })
    .await
    .expect("A did not dispatch after unlock");
    stop.send(true).unwrap();
    timeout(LIMIT, task.unwrap()).await.unwrap().unwrap();
    drop(session);
    for input in inputs {
        assert_eq!(state(&pool, input).await, SENT);
    }
    eprintln!("R8 {wake:?} final A=B={SENT}");
    assert_eq!(
        still_waiting, wait,
        "B must commit while A is still blocked"
    );
}

#[tokio::test]
async fn idle_direct() {
    measure(testkit::db().await, Wake::Direct, false).await;
}
#[tokio::test]
async fn idle_periodic() {
    measure(testkit::db().await, Wake::Periodic, false).await;
}
#[tokio::test]
async fn idle_available() {
    measure(testkit::db().await, Wake::Available, false).await;
}
#[tokio::test]
async fn blocked_direct() {
    measure(testkit::db().await, Wake::Direct, true).await;
}
#[tokio::test]
async fn blocked_periodic() {
    measure(testkit::db().await, Wake::Periodic, true).await;
}
#[tokio::test]
async fn blocked_available() {
    measure(testkit::db().await, Wake::Available, true).await;
}

#[tokio::test]
async fn queue_wait_continuity_ignores_transient_event_labels() {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let chat = seed.conversation_id;
    let holder = lock(&pool, chat).await;
    let waiter_task = tokio::spawn({
        let pool = pool.clone();
        async move {
            let mut tx = crate::db::begin(&pool).await.unwrap();
            sqlx::query(WAIT_SQL)
                .bind(chat)
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
    });
    let mut observer = pool.acquire().await.unwrap();
    let first = arrive_wait(&mut observer, &holder).await;
    assert!(arrival_labels(&first));
    assert!(first.request.pid > 0);
    assert!(!first.request.vxid.is_empty());
    assert!(!first.request.holder_xid.is_empty());
    assert_eq!(first.request.query, WAIT_SQL);
    assert!(first.request.wait_start >= first.request.query_start);
    let first_request = first.request.clone();
    let second = observe_wait(&mut observer, holder.pid, &holder.tuple)
        .await
        .expect("second wait observation");
    assert_eq!(second.request, first_request);

    let mut masked = second.clone();
    masked.wait_event_type = None;
    masked.wait_event = None;
    let masked_accepted = wait_continues(&first_request, &masked);
    let mut changed = second;
    changed.request.query_start = first_request.query_start + chrono::Duration::milliseconds(1);
    assert!(
        !wait_continues(&first_request, &changed),
        "changed identity must be rejected"
    );
    let wrong_chat = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    let wrong = lock(&pool, wrong_chat).await;
    assert!(
        observe_wait(&mut observer, wrong.pid, &wrong.tuple)
            .await
            .is_none(),
        "wrong holder must be rejected"
    );
    wrong.tx.rollback().await.unwrap();

    let Lock { tx, pid, tuple } = holder;
    tx.rollback().await.unwrap();
    timeout(LIMIT, waiter_task).await.unwrap().unwrap();
    assert!(
        observe_wait(&mut observer, pid, &tuple).await.is_none(),
        "no wait proof may remain after holder rollback"
    );
    assert!(
        masked_accepted,
        "same live lock request must stay accepted when transient event labels differ"
    );
}

fn slow_sweep() -> HubTimers {
    HubTimers {
        dispatch_sweep: Duration::from_secs(3600),
        ..Default::default()
    }
}

#[tokio::test]
async fn busy_chat_gets_one_fresh_gate_after_a_burst_and_channel_close() {
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    running(&pool, &seed).await;
    let registry = Registry::new(slow_sweep());
    let (dispatcher, rx) = Dispatcher::channel();
    let (stop, stopped) = watch::channel(false);
    let mut scans = arm("dispatch_scan", 0);
    let mut received = arm("dispatch_received", 0);
    let started = arm("dispatch_start", 0);
    let mut finished = arm("dispatch_finished", 0);
    let task = tokio::spawn(run(
        pool.clone(),
        registry.clone(),
        rx,
        slow_sweep(),
        stopped,
    ));
    reached(&mut scans, 1).await;
    let first = enqueue(&pool, &seed).await;
    let second = enqueue(&pool, &seed).await;
    let gate = lock(&pool, seed.conversation_id).await;
    dispatcher.trigger(seed.conversation_id);
    let pair = blocked(&pool, std::slice::from_ref(&gate)).await;

    // Первая выдача уже запомнила недоступную машину. Только повтор с новой
    // проверкой может выдать голову. Канал закрывается с непрочитанным хвостом.
    let _session = testkit::fake_session(&registry, seed.machine_id, &["pilot_v1"], true);
    for _ in 0..100 {
        dispatcher.trigger(seed.conversation_id);
    }
    drop(dispatcher);
    reached(&mut received, 101).await;
    reached(&mut scans, 2).await;
    assert_eq!(*started.borrow(), 1);
    assert_eq!(confirm_wait(&pool, &gate, &pair).await, Some(pair));
    gate.tx.rollback().await.unwrap();
    reached(&mut finished, 2).await;
    stop.send(true).unwrap();
    task.await.unwrap();
    assert_eq!(*started.borrow(), 2);
    assert_eq!(state(&pool, first).await, SENT);
    assert_eq!(state(&pool, second).await, "queued/held/0/dispatching/f/f");
}

async fn settings(pool: &PgPool) -> Uuid {
    let seed = testkit::seed(pool).await;
    sqlx::query("update conversations set pending_settings='{\"model\":\"removed\"}' where id=$1")
        .bind(seed.conversation_id)
        .execute(pool)
        .await
        .unwrap();
    seed.conversation_id
}

async fn pending(pool: &PgPool, chat: Uuid) -> bool {
    sqlx::query_scalar("select pending_settings <> '{}' from conversations where id=$1")
        .bind(chat)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn recover(pool: PgPool, point: &'static str) {
    let a = settings(&pool).await;
    let b = settings(&pool).await;
    let gate = lock(&pool, a).await;
    let (dispatcher, rx) = Dispatcher::channel();
    let (stop, stopped) = watch::channel(false);
    let mut attempts = arm("dispatcher", 0);
    let mut finished = arm("dispatch_finished", 0);
    let starts = arm("dispatch_start", 0);
    let task = tokio::spawn(run(
        pool.clone(),
        Registry::new(slow_sweep()),
        rx,
        slow_sweep(),
        stopped,
    ));
    dispatcher.trigger(a);
    let pair = blocked(&pool, std::slice::from_ref(&gate)).await;
    let _fault = arm(point, 1);
    dispatcher.trigger(b);
    reached(&mut attempts, 2).await;
    reached(&mut finished, 1).await;
    assert!(!pending(&pool, b).await);
    assert!(pending(&pool, a).await);
    assert_eq!(confirm_wait(&pool, &gate, &pair).await, Some(pair));
    if point == "dispatch_received" {
        assert_eq!(*starts.borrow(), 2);
    }
    gate.tx.rollback().await.unwrap();
    reached(&mut finished, 2).await;
    stop.send(true).unwrap();
    task.await.unwrap();
    assert!(!pending(&pool, a).await);
    assert_eq!(*attempts.borrow(), 2);
}

#[tokio::test]
async fn settings_and_inflight_sibling_survive_receive_panic() {
    recover(testkit::db().await, "dispatch_received").await;
}

#[tokio::test]
async fn settings_and_inflight_sibling_survive_dispatch_panic() {
    recover(testkit::db().await, "dispatch_start").await;
}

#[tokio::test]
async fn saturation_backpressures_then_serves_tail_and_shutdown_cancels_waiters() {
    let pool = testkit::db().await;
    let service = PgPool::connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let mut locks = Vec::new();
    let (dispatcher, rx) = Dispatcher::channel();
    let (stop, stopped) = watch::channel(false);
    let mut received = arm("dispatch_received", 0);
    let started = arm("dispatch_start", 0);
    let mut finished = arm("dispatch_finished", 0);
    for _ in 0..PARALLEL {
        let chat = settings(&pool).await;
        locks.push((chat, lock(&pool, chat).await));
        dispatcher.trigger(chat);
    }
    for _ in PARALLEL..CAPACITY {
        dispatcher.trigger(Uuid::now_v7());
    }
    let tail = settings(&pool).await;
    dispatcher.trigger(tail);
    let task = tokio::spawn(run(
        service.clone(),
        Registry::new(slow_sweep()),
        rx,
        slow_sweep(),
        stopped,
    ));
    reached(&mut received, CAPACITY).await;
    for (_, gate) in &locks {
        blocked(&pool, std::slice::from_ref(&gate)).await;
    }
    assert_eq!(*started.borrow(), PARALLEL);
    assert_eq!(*received.borrow(), CAPACITY);
    let (head, gate) = locks.pop().unwrap();
    gate.tx.rollback().await.unwrap();
    reached(&mut finished, CAPACITY + 1 - locks.len()).await;
    assert!(!pending(&pool, head).await);
    assert!(!pending(&pool, tail).await);
    stop.send(true).unwrap();
    timeout(LIMIT, task).await.unwrap().unwrap();
    // Отмена не должна оставлять выдачу, способную дописать настройки после остановки.
    let mut remaining = Vec::new();
    for (chat, gate) in locks {
        remaining.push(chat);
        gate.tx.rollback().await.unwrap();
    }
    timeout(LIMIT, service.close()).await.unwrap();
    for chat in remaining {
        assert!(pending(&pool, chat).await);
    }
}

async fn scan_during_burst(pool: PgPool, signals: usize) {
    let service = PgPoolOptions::new()
        .max_connections(1)
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let seed = testkit::seed(&pool).await;
    running(&pool, &seed).await;
    let input = enqueue(&pool, &seed).await;
    let chat = settings(&pool).await;
    assert_eq!(
        queued_conversations(&pool, None).await.unwrap(),
        [seed.conversation_id]
    );
    let registry = Registry::new(slow_sweep());
    let _session = testkit::fake_session(&registry, seed.machine_id, &["pilot_v1"], true);

    // Обход уже занял единственное соединение, но ещё не прочитал очередь.
    let mut gate = crate::db::begin(&pool).await.unwrap();
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await
        .unwrap();
    sqlx::query("lock table inputs in access exclusive mode")
        .execute(&mut *gate)
        .await
        .unwrap();
    let (dispatcher, rx) = Dispatcher::channel();
    let (stop, stopped) = watch::channel(false);
    let mut scans = arm("dispatch_scan", 0);
    let mut received = arm("dispatch_received", 0);
    let mut started = arm("dispatch_start", 0);
    let mut finished = arm("dispatch_finished", 0);
    let task = tokio::spawn(run(service.clone(), registry, rx, slow_sweep(), stopped));
    timeout(LIMIT, async {
        while !sqlx::query_scalar::<_, bool>(
            "select exists(select from pg_stat_activity where datname=current_database()
             and query like 'select distinct i.conversation_id from inputs%'
             and $1=any(pg_blocking_pids(pid)))",
        )
        .bind(pid)
        .fetch_one(&pool)
        .await
        .unwrap()
        {}
    })
    .await
    .expect("scan did not reach the inputs lock");

    dispatcher.trigger(chat);
    for _ in 1..signals {
        dispatcher.trigger(Uuid::now_v7());
    }
    reached(&mut received, signals).await;
    reached(&mut started, PARALLEL).await;
    assert_eq!(*finished.borrow(), 0);
    assert_eq!(*scans.borrow(), 0);
    assert!(pending(&pool, chat).await);
    gate.rollback().await.unwrap();

    // Сторож срабатывает раньше тайм-аута захвата соединения. Для продвижения
    // не нужны ни ошибка выдачи, ни новое пробуждение, ни следующий обход.
    let completed = matches!(
        timeout(LIMIT, scans.wait_for(|count| *count == 1)).await,
        Ok(Ok(_))
    );
    if completed {
        reached(&mut finished, signals + 1).await;
    }
    stop.send(true).unwrap();
    timeout(LIMIT, task).await.unwrap().unwrap();
    timeout(LIMIT, service.close()).await.unwrap();
    assert!(
        completed,
        "unlocked scan stalled with {signals} signals and {PARALLEL} deliveries"
    );
    assert_eq!(*finished.borrow(), signals + 1);
    assert!(!pending(&pool, chat).await);
    assert_eq!(state(&pool, input).await, SENT);
}

#[tokio::test]
async fn scan_releases_only_connection_with_one_slot_left() {
    scan_during_burst(testkit::db().await, CAPACITY - 1).await;
}

#[tokio::test]
async fn scan_releases_only_connection_at_capacity() {
    scan_during_burst(testkit::db().await, CAPACITY).await;
}

#[tokio::test]
async fn settings_survive_one_failed_initial_query() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let pool = testkit::db().await;
    let chat = settings(&pool).await;
    let acquisitions = Arc::new(AtomicUsize::new(0));
    let count = acquisitions.clone();
    let service = PgPoolOptions::new()
        .max_connections(1)
        .before_acquire(move |conn, _| {
            let attempt = count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                // На первом чтении таблицы недоступны только этому соединению.
                if attempt == 0 {
                    sqlx::query("set search_path = pg_catalog")
                        .execute(conn)
                        .await?;
                } else if attempt == 1 {
                    sqlx::query("set search_path = public")
                        .execute(conn)
                        .await?;
                }
                Ok(true)
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let authority: Arc<dyn crate::go_named::NamedAuthority> =
        Arc::new(crate::go_named::ClosedNamedAuthority);
    dispatch(
        &service,
        &Registry::new(slow_sweep()),
        chat,
        crate::config::LimitsConfig::default().stale_after,
        &authority,
    )
    .await;
    service.close().await;
    assert!(acquisitions.load(Ordering::SeqCst) > 0);
    assert!(
        !pending(&pool, chat).await,
        "initial query lost settings wakeup"
    );
}
