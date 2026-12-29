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

struct Lock {
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
    pid: i32,
}

async fn lock(pool: &PgPool, chat: Uuid) -> Lock {
    let mut tx = crate::db::begin(pool).await.unwrap();
    let pid = sqlx::query_scalar(
        "select pg_backend_pid() from queue_state where conversation_id=$1 for update",
    )
    .bind(chat)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    Lock { tx, pid }
}

async fn waiter(pool: &PgPool, holders: &[i32]) -> Option<(i32, i32)> {
    sqlx::query_as(
        "select h, pid from pg_stat_activity cross join unnest($1::int[]) h
         where datname=current_database() and wait_event_type='Lock'
           and query like '%queue_state%for update%' and h=any(pg_blocking_pids(pid))
         order by query_start limit 1",
    )
    .bind(holders)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn blocked(pool: &PgPool, holders: &[i32]) -> (i32, i32) {
    timeout(LIMIT, async {
        loop {
            if let Some(pair) = waiter(pool, holders).await {
                return pair;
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
        let holders: Vec<_> = locks.iter().map(|l| l.pid).collect();
        let pair = blocked(&pool, &holders).await;
        wait = Some(pair);
        if pair.0 != holders[0] {
            chats.swap(0, 1);
            inputs.swap(0, 1);
            locks.swap(0, 1);
        }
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
        let current = waiter(&pool, &[l.pid]).await;
        let before = state(&pool, inputs[0]).await;
        eprintln!(
            "R8 {wake:?} B_us={latency} A={before} B={SENT} blocker_waiter={wait:?} at_B={current:?}"
        );
        assert_eq!(before, QUEUED);
        l.tx.rollback().await.unwrap();
        if current.is_none() {
            dispatcher.trigger(chats[0]);
        }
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
    let pair = blocked(&pool, &[gate.pid]).await;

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
    assert_eq!(waiter(&pool, &[gate.pid]).await, Some(pair));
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
    let pair = blocked(&pool, &[gate.pid]).await;
    let _fault = arm(point, 1);
    dispatcher.trigger(b);
    reached(&mut attempts, 2).await;
    reached(&mut finished, 1).await;
    assert!(!pending(&pool, b).await);
    assert!(pending(&pool, a).await);
    assert_eq!(waiter(&pool, &[gate.pid]).await, Some(pair));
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
        blocked(&pool, &[gate.pid]).await;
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
