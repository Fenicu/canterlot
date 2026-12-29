use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};

pub struct Singleton {
    connection: PgConnection,
    key: i64,
    pid: i32,
}
impl Singleton {
    pub async fn acquire(
        options: &PgConnectOptions,
        service: &str,
    ) -> Result<Option<Self>, sqlx::Error> {
        let mut connection = PgConnection::connect_with(options).await?;
        let key: i64 = sqlx::query_scalar("select hashtextextended($1,0)")
            .bind(format!("canterlot:{service}"))
            .fetch_one(&mut connection)
            .await?;
        let (held, pid): (bool, i32) =
            sqlx::query_as("select pg_try_advisory_lock($1),pg_backend_pid()")
                .bind(key)
                .fetch_one(&mut connection)
                .await?;
        if held {
            Ok(Some(Self {
                connection,
                key,
                pid,
            }))
        } else {
            connection.close().await?;
            Ok(None)
        }
    }
    pub async fn still_held(&mut self) -> bool {
        let check=sqlx::query_scalar::<_,bool>("select pg_backend_pid()=$1 and exists(select 1 from pg_locks where pid=pg_backend_pid() and locktype='advisory' and granted and classid::bigint=(($2::bigint >> 32) & 4294967295) and objid::bigint=($2::bigint & 4294967295) and objsubid=1)")
            .bind(self.pid).bind(self.key).fetch_one(&mut self.connection);
        matches!(
            tokio::time::timeout(std::time::Duration::from_secs(2), check).await,
            Ok(Ok(true))
        )
    }
    pub async fn release(self) {
        let _ = self.connection.close().await;
    }
}

use futures_util::FutureExt;
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    panic::AssertUnwindSafe,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::watch;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::dispatcher::wait_for_shutdown;

type HealthMap = HashMap<String, BTreeMap<&'static str, Arc<AtomicBool>>>;
static HEALTH: OnceLock<Mutex<HealthMap>> = OnceLock::new();
fn pool_key(pool: &PgPool) -> String {
    let options = pool.connect_options();
    format!(
        "{}:{}:{}",
        options.get_host(),
        options.get_port(),
        options.get_database().unwrap_or("postgres")
    )
}
struct Health(Arc<AtomicBool>);
impl Drop for Health {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
pub fn down_services(pool: &PgPool) -> Vec<&'static str> {
    HEALTH
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&pool_key(pool))
        .map(|services| {
            services
                .iter()
                .filter(|(_, healthy)| !healthy.load(Ordering::Acquire))
                .map(|(name, _)| *name)
                .collect()
        })
        .unwrap_or_default()
}

/// Пауза между захватами после сбоя: растёт вдвое от `initial` до `max` и
/// сбрасывается после минуты здоровой работы.
#[derive(Clone, Copy, Debug)]
pub struct Backoff {
    pub initial: Duration,
    pub max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            initial: Duration::from_millis(250),
            max: Duration::from_secs(30),
        }
    }
}

/// Задачи одного захода службы. У каждой попытки свой сигнал остановки.
/// Короткая задача завершается штатно, паника будит родителя. Отменённую
/// работу восстанавливают из базы по обычным правилам захвата и аренды.
#[derive(Clone, Default)]
pub(crate) struct Children {
    tracker: TaskTracker,
    stop: CancellationToken,
    failed: CancellationToken,
}

impl Children {
    pub fn spawn(&self, name: &'static str, work: impl Future<Output = ()> + Send + 'static) {
        let stop = self.stop.clone();
        self.track(name, async move {
            tokio::select! { biased;
                _ = stop.cancelled() => {},
                _ = work => {},
            }
        });
    }

    /// После передачи команды отмена должна успеть записать неопределённый исход.
    pub fn track(&self, name: &'static str, work: impl Future<Output = ()> + Send + 'static) {
        let failed = self.failed.clone();
        self.tracker.spawn(async move {
            if AssertUnwindSafe(work).catch_unwind().await.is_err() {
                tracing::error!(
                    kind = "service_child_panic",
                    child = name,
                    "background task panicked"
                );
                failed.cancel();
            }
        });
    }

    pub fn stop_token(&self) -> CancellationToken {
        self.stop.child_token()
    }

    async fn drain(&self) {
        self.stop.cancel();
        self.tracker.close();
        self.tracker.wait().await;
    }
}

pub(crate) async fn supervise<F, Fut>(
    pool: &PgPool,
    service: &'static str,
    shutdown: watch::Receiver<bool>,
    work: F,
) where
    F: FnMut() -> Fut + Send,
    Fut: Future<Output = ()> + Send,
{
    supervise_with(pool, service, Backoff::default(), shutdown, work).await
}

pub(crate) async fn supervise_with<F, Fut>(
    pool: &PgPool,
    service: &'static str,
    pauses: Backoff,
    shutdown: watch::Receiver<bool>,
    mut work: F,
) where
    F: FnMut() -> Fut + Send,
    Fut: Future<Output = ()> + Send,
{
    run(pool, service, Mode::Leader, pauses, shutdown, |_| work()).await;
}

pub(crate) enum Mode {
    Leader,
    Local,
}

pub(crate) async fn local<Fut: Future<Output = ()> + Send>(
    pool: &PgPool,
    service: &'static str,
    shutdown: watch::Receiver<bool>,
    work: impl FnMut(Children) -> Fut + Send,
) {
    run(
        pool,
        service,
        Mode::Local,
        Backoff::default(),
        shutdown,
        work,
    )
    .await;
}

enum Start {
    Shutdown,
    Passive,
    Unavailable,
    Active(Option<Box<Singleton>>),
}

/// Захват и остановка могут совпасть. Завершившийся захват нельзя бросать:
/// замок отпустит только закрытие соединения.
async fn acquire(
    pool: &PgPool,
    service: &'static str,
    shutdown: &mut watch::Receiver<bool>,
) -> Start {
    let options = pool.connect_options();
    let mut acquire = Box::pin(tokio::time::timeout(
        Duration::from_secs(10),
        Singleton::acquire(&options, service),
    ));
    let result = tokio::select! {biased;
        _ = wait_for_shutdown(shutdown) => match (&mut acquire).now_or_never() {
            Some(done) => done,
            None => return Start::Shutdown,
        },
        done = &mut acquire => done,
    };
    match result {
        Ok(Ok(Some(lock))) => return Start::Active(Some(Box::new(lock))),
        Ok(Ok(None)) => return Start::Passive,
        Ok(Err(error)) => {
            tracing::warn!(kind="singleton_acquire_failed",service,error=%crate::dberr::describe(&error),"singleton unavailable")
        }
        Err(_) => tracing::warn!(
            kind = "singleton_acquire_timeout",
            service,
            "singleton unavailable"
        ),
    }
    Start::Unavailable
}

async fn monitor(
    mut lock: Option<&mut Singleton>,
    shutdown: &mut watch::Receiver<bool>,
    children: &Children,
    work: impl Future<Output = ()>,
) -> &'static str {
    let attempt = AssertUnwindSafe(work).catch_unwind();
    tokio::pin!(attempt);
    let mut check = tokio::time::interval(Duration::from_secs(1));
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {biased;
            // Локальные службы сами заканчивают начатый проход при остановке.
            _ = wait_for_shutdown(shutdown), if lock.is_some() => return "shutdown",
            _ = children.failed.cancelled() => return "service_child_failed",
            _ = check.tick(), if lock.is_some() => {
                if let Some(lock) = lock.as_mut() {
                    let held = tokio::select! {biased;
                        _ = wait_for_shutdown(shutdown) => return "shutdown",
                        held = lock.still_held() => held,
                    };
                    if !held {
                        return "singleton_lost";
                    }
                }
            },
            result = &mut attempt => return match result {
                Err(_) => "service_panic",
                Ok(()) => "service_work_ended",
            },
        }
    }
}

pub(crate) async fn run<Fut: Future<Output = ()> + Send>(
    pool: &PgPool,
    service: &'static str,
    mode: Mode,
    pauses: Backoff,
    mut shutdown: watch::Receiver<bool>,
    mut work: impl FnMut(Children) -> Fut + Send,
) {
    let health = Health(Arc::new(AtomicBool::new(false)));
    let map = HEALTH.get_or_init(Default::default);
    let key = pool_key(pool);
    map.lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key.clone())
        .or_default()
        .insert(service, health.0.clone());
    let failures = crate::notify::ServiceFailures::default();
    let mut backoff = pauses.initial;
    while !*shutdown.borrow() && shutdown.has_changed().is_ok() {
        let acquired = match mode {
            Mode::Leader => acquire(pool, service, &mut shutdown).await,
            Mode::Local => Start::Active(None),
        };
        match acquired {
            Start::Shutdown => break,
            Start::Passive => {
                // Второй хаб штатно ждёт освобождения замка.
                health.0.store(true, Ordering::Release);
                failures.reset();
            }
            Start::Active(mut lock) => {
                let children = Children::default();
                let _abort = children.stop.clone().drop_guard();
                let started = tokio::time::Instant::now();
                let ended = monitor(lock.as_deref_mut(), &mut shutdown, &children, async {
                    health.0.store(true, Ordering::Release);
                    #[cfg(test)]
                    crate::background::tests::checkpoint(service);
                    work(children.clone()).await;
                })
                .await;
                health.0.store(false, Ordering::Release);
                let healthy = started.elapsed() >= Duration::from_secs(60);
                children.drain().await;
                if let Some(lock) = lock {
                    let _ = tokio::time::timeout(Duration::from_secs(1), lock.release()).await;
                }
                if ended == "shutdown" || *shutdown.borrow() || shutdown.has_changed().is_err() {
                    break;
                }
                if healthy {
                    failures.reset();
                    backoff = pauses.initial;
                }
                tracing::error!(kind = ended, service, "background service suspended");
                failures.record(pool, service).await;
            }
            Start::Unavailable => {
                health.0.store(false, Ordering::Release);
                failures.record(pool, service).await;
            }
        }
        tokio::select! {biased;
            _ = wait_for_shutdown(&mut shutdown) => break,
            _ = tokio::time::sleep(backoff) => {},
        }
        backoff = backoff.saturating_mul(2).min(pauses.max);
    }
    // Штатная остановка снимает регистрацию, аварийный drop оставляет красный флаг.
    let mut map = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entries) = map.get_mut(&key)
        && entries
            .get(service)
            .is_some_and(|flag| Arc::ptr_eq(flag, &health.0))
    {
        entries.remove(service);
        if entries.is_empty() {
            map.remove(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn slow_lock_check_is_bounded_and_connection_can_be_replaced() {
        let pool = crate::testkit::db().await;
        let options = pool.connect_options();
        let mut lock = Singleton::acquire(&options, "slow-check")
            .await
            .unwrap()
            .unwrap();
        // Ворота держит тест, поэтому запрос на соединении замка не кончится сам.
        let mut gate = crate::db::begin(&pool).await.unwrap();
        sqlx::query("select pg_advisory_xact_lock(1)")
            .execute(&mut *gate)
            .await
            .unwrap();
        // Бросать запрос можно только когда сервер его уже исполняет: sqlx сперва готовит
        // оператор, и обрыв по сроку на этом шаге оставляет соединение свободным, а
        // проверку — честно успешной.
        {
            let slow = sqlx::query("select pg_advisory_xact_lock(1)").execute(&mut lock.connection);
            let blocked = async {
                while !sqlx::query_scalar::<_, bool>(
                    "select exists(select 1 from pg_locks where pid=$1 and not granted)",
                )
                .bind(lock.pid)
                .fetch_one(&pool)
                .await
                .unwrap()
                {}
            };
            tokio::time::timeout(Duration::from_secs(30), async {
                tokio::select! {
                    done = slow => panic!("query passed the closed gate: {done:?}"),
                    () = blocked => {}
                }
            })
            .await
            .unwrap();
        }
        // Пока ворота закрыты, ответить проверке нечем: непрерванная зависла бы навсегда.
        let held = tokio::time::timeout(Duration::from_secs(30), lock.still_held())
            .await
            .expect("lock check is bounded");
        assert!(!held);
        lock.release().await;
        // Сервер ещё исполняет брошенный запрос, и замок остаётся за старым соединением:
        // замене его не отдают, пока то не завершится.
        assert!(
            Singleton::acquire(&options, "slow-check")
                .await
                .unwrap()
                .is_none()
        );
        gate.rollback().await.unwrap();
        let mut replacement = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(lock) = Singleton::acquire(&options, "slow-check").await.unwrap() {
                    break lock;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(replacement.still_held().await);
        replacement.release().await;
    }
}
