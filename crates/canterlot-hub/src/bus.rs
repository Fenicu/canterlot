use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use sqlx::{PgPool, postgres::PgListener};
use tokio::{
    sync::{Notify, broadcast, watch},
    task::JoinHandle,
};

#[derive(Clone, Debug)]
pub struct Notice {
    pub scope: String,
    pub kind: String,
    pub scope_seq: i64,
}

#[derive(Clone)]
pub struct EventBus {
    sender: broadcast::Sender<Arc<Notice>>,
    listener: Option<Arc<Mutex<Option<JoinHandle<()>>>>>,
    /// Слушатель уже подписан на канал: до этого уведомление о commit может потеряться.
    ready: Arc<AtomicBool>,
    ready_notify: Arc<Notify>,
    #[cfg(feature = "fault-injection")]
    pub faults: crate::fault_injection::Faults,
}

static BUS: OnceLock<EventBus> = OnceLock::new();

impl EventBus {
    pub fn local() -> Self {
        BUS.get_or_init(|| Self {
            sender: broadcast::channel(256).0,
            listener: None,
            ready: Arc::new(AtomicBool::new(false)),
            ready_notify: Arc::new(Notify::new()),
            #[cfg(feature = "fault-injection")]
            faults: Default::default(),
        })
        .clone()
    }

    /// Слушатель `NOTIFY` нужен и одному процессу: уведомление приходит из базы только
    /// после commit, поэтому pump никогда не просыпается ради ещё невидимой строки.
    pub fn spawn(pool: PgPool, shutdown: watch::Receiver<bool>) -> Self {
        let mut bus = Self::local();
        let notices = bus.clone();
        bus.listener = Some(Arc::new(Mutex::new(Some(tokio::spawn(async move {
            crate::singleton::local(&pool, "event_bus", shutdown.clone(), |_| async {
                listen(pool.clone(), notices.clone(), shutdown.clone()).await;
            })
            .await;
        })))));
        bus
    }

    pub fn publish(&self, scope: &str, kind: &str, scope_seq: i64) {
        #[cfg(feature = "fault-injection")]
        if self
            .faults
            .take_drop(crate::fault_injection::Point::DropBusNotice, scope)
        {
            return;
        }
        let _ = self.sender.send(Arc::new(Notice {
            scope: scope.into(),
            kind: kind.into(),
            scope_seq,
        }));
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Notice>> {
        self.sender.subscribe()
    }

    /// Дождаться, пока слушатель `NOTIFY` подключится: нужен стендам, которые
    /// публикуют событие сразу после старта.
    pub async fn wait_ready(&self) {
        loop {
            let notified = self.ready_notify.notified();
            if self.ready.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    pub async fn join(&self) {
        let _ = self.join_listener().await;
    }

    pub(crate) async fn join_listener(&self) -> Result<(), tokio::task::JoinError> {
        let task = self
            .listener
            .as_ref()
            .and_then(|listener| listener.lock().unwrap_or_else(|e| e.into_inner()).take());
        if let Some(task) = task {
            task.await?;
        }
        Ok(())
    }

    #[cfg(feature = "fault-injection")]
    pub fn drop_next_notice(&self, scope: &str) {
        self.faults
            .drop_next_at(crate::fault_injection::Point::DropBusNotice, scope);
    }
}

/// Уведомление транзакционное: PostgreSQL доставляет его только после commit.
pub fn notice_payload(scope: &str, kind: &str) -> String {
    format!("{scope}|{kind}")
}

/// Предупреждать заранее: полная очередь уведомлений откатывает коммит записи события.
const NOTIFY_QUEUE_WARN: f64 = 0.5;

/// Занятость очереди `NOTIFY`; проверяется периодической задачей, не своим таймером.
pub async fn warn_notification_queue(pool: &PgPool) {
    match sqlx::query_scalar::<_, f64>("select pg_notification_queue_usage()")
        .fetch_one(pool)
        .await
    {
        Ok(usage) if usage > NOTIFY_QUEUE_WARN => tracing::warn!(
            kind = "notification_queue_filling",
            usage,
            "notification queue is more than half full; a full queue fails notifying commits"
        ),
        Ok(_) => {}
        Err(error) => tracing::warn!(
            kind = "notification_queue_usage_failed",
            error = %crate::dberr::describe(&error),
            "notification queue usage check failed"
        ),
    }
}

/// Повторная проверка видимости нужна только источнику, который уведомил до commit
/// (проектор активности); шина событий такого уведомления больше не шлёт.
pub async fn wait_visible(
    pool: &PgPool,
    notice: &Notice,
    poll_interval: Duration,
) -> Result<bool, sqlx::Error> {
    if notice.scope_seq <= 0 {
        return Ok(true);
    }
    let deadline = tokio::time::Instant::now() + poll_interval;
    let mut delay = Duration::from_millis(5);
    loop {
        let visible: bool = sqlx::query_scalar(
            "select coalesce((select last_seq >= $2 from scope_counters where scope=$1), false)",
        )
        .bind(&notice.scope)
        .bind(notice.scope_seq)
        .fetch_one(pool)
        .await?;
        if visible {
            return Ok(true);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + delay)).await;
        delay = (delay * 2).min(Duration::from_millis(100));
    }
}

async fn listen(pool: PgPool, bus: EventBus, mut shutdown: watch::Receiver<bool>) {
    let _ready = std::mem::DropGuard::new(bus.ready.clone(), |ready| {
        ready.store(false, Ordering::SeqCst);
    });
    let mut backoff = Duration::from_millis(100);
    loop {
        if *shutdown.borrow() {
            bus.ready.store(false, Ordering::SeqCst);
            return;
        }
        let connection = tokio::select! {
            biased;
            _ = crate::dispatcher::wait_for_shutdown(&mut shutdown) => { bus.ready.store(false, Ordering::SeqCst); return },
            result = async { let mut listener = PgListener::connect_with(&crate::db::listener_pool(&pool)).await?; listener.eager_reconnect(false); listener.listen(crate::events::CHANNEL).await?; Ok::<_,sqlx::Error>(listener) } => result,
        };
        if let Ok(mut listener) = connection {
            bus.ready.store(true, Ordering::SeqCst);
            bus.ready_notify.notify_waiters();
            // После переподключения могли быть потеряны уведомления: будим все подписки
            // на перечитывание, периодический опрос страхует оставшиеся окна.
            bus.publish("*", "*", 0);
            backoff = Duration::from_millis(100);
            loop {
                let result = tokio::select! {
                    biased;
                    _ = crate::dispatcher::wait_for_shutdown(&mut shutdown) => { bus.ready.store(false, Ordering::SeqCst); return },
                    result = listener.try_recv() => result,
                };
                match result {
                    Ok(Some(notification)) => {
                        if let Some((scope, kind)) = notification.payload().split_once('|') {
                            bus.publish(scope, kind, 0);
                        }
                    }
                    _ => break,
                }
            }
            bus.ready.store(false, Ordering::SeqCst);
        }
        tokio::select! {
            biased;
            _ = crate::dispatcher::wait_for_shutdown(&mut shutdown) => { bus.ready.store(false, Ordering::SeqCst); return },
            _ = tokio::time::sleep(backoff) => {},
        }
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}
