use futures_util::{FutureExt, StreamExt, future::BoxFuture, stream::FuturesUnordered};
use sqlx::PgPool;
use std::collections::{HashSet, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Notify, broadcast, mpsc, watch};
use uuid::Uuid;

use crate::{
    config::HubTimers,
    delivery::{
        dispatch::GateInputs,
        submit::{self, SubmitError, SubmitInput, SubmittedInput},
    },
    session::{Availability, Registry},
};

/// Отказ базы при работе диспетчера: разговор уже убран другим писателем или
/// настоящая ошибка, которую нужно разбирать по SQLSTATE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseErrorClass {
    ConversationGone,
    Failure,
}

/// Исчезнувший разговор — штатная гонка удаления: очередь и вводы убраны.
/// Внешний ключ 23503 означает ту же гонку, если строка разговора уже удалена.
pub fn classify_database_error(error: &sqlx::Error) -> DatabaseErrorClass {
    match error {
        sqlx::Error::RowNotFound => DatabaseErrorClass::ConversationGone,
        sqlx::Error::Database(database) if database.code().as_deref() == Some("23503") => {
            DatabaseErrorClass::ConversationGone
        }
        _ => DatabaseErrorClass::Failure,
    }
}

fn error_kind(error: &sqlx::Error) -> &'static str {
    match error {
        sqlx::Error::RowNotFound => "row_not_found",
        sqlx::Error::Database(database) => match database.kind() {
            sqlx::error::ErrorKind::UniqueViolation => "unique_violation",
            sqlx::error::ErrorKind::ForeignKeyViolation => "foreign_key_violation",
            sqlx::error::ErrorKind::NotNullViolation => "not_null_violation",
            sqlx::error::ErrorKind::CheckViolation => "check_violation",
            sqlx::error::ErrorKind::ExclusionViolation => "exclusion_violation",
            _ => "database",
        },
        sqlx::Error::Io(_) => "io",
        sqlx::Error::PoolTimedOut => "pool_timed_out",
        sqlx::Error::PoolClosed => "pool_closed",
        sqlx::Error::WorkerCrashed => "worker_crashed",
        sqlx::Error::BeginFailed => "begin_failed",
        _ => "other",
    }
}

fn report_dispatch_error(conversation: Uuid, error: &sqlx::Error) {
    let info = crate::dberr::describe(error);
    match classify_database_error(error) {
        DatabaseErrorClass::ConversationGone => tracing::debug!(
            kind = "dispatcher_conversation_gone",
            operation = "dispatch_next",
            conversation_id = %conversation,
            error_kind = error_kind(error),
            sqlstate = info.sqlstate.as_deref().unwrap_or("-"),
            constraint = info.constraint.as_deref().unwrap_or("-"),
            "conversation disappeared during dispatch"
        ),
        DatabaseErrorClass::Failure => tracing::error!(
            kind = "dispatcher_database_error",
            operation = "dispatch_next",
            conversation_id = %conversation,
            error_kind = error_kind(error),
            sqlstate = info.sqlstate.as_deref().unwrap_or("-"),
            constraint = info.constraint.as_deref().unwrap_or("-"),
            class = info.class,
            "dispatch failed"
        ),
    }
}

fn report_steer_expiry_error(error: &sqlx::Error) {
    let info = crate::dberr::describe(error);
    match classify_database_error(error) {
        DatabaseErrorClass::ConversationGone => tracing::debug!(
            kind = "dispatcher_conversation_gone",
            operation = "expire_steers",
            error_kind = error_kind(error),
            sqlstate = info.sqlstate.as_deref().unwrap_or("-"),
            constraint = info.constraint.as_deref().unwrap_or("-"),
            "conversation disappeared while expiring steers"
        ),
        DatabaseErrorClass::Failure => tracing::error!(
            kind = "dispatcher_database_error",
            operation = "expire_steers",
            error_kind = error_kind(error),
            sqlstate = info.sqlstate.as_deref().unwrap_or("-"),
            constraint = info.constraint.as_deref().unwrap_or("-"),
            class = info.class,
            "steer expiry failed"
        ),
    }
}

#[derive(Clone)]
pub struct Dispatcher {
    tx: mpsc::Sender<Uuid>,
}

impl Dispatcher {
    pub fn channel() -> (Self, mpsc::Receiver<Uuid>) {
        let (tx, rx) = mpsc::channel(256);
        (Self { tx }, rx)
    }

    pub fn trigger(&self, conversation_id: Uuid) {
        // При переполнении сигнал восстановит периодический обход PG.
        let _ = self.tx.try_send(conversation_id);
    }

    pub async fn submit_input(
        &self,
        pool: &PgPool,
        request: SubmitInput,
    ) -> Result<SubmittedInput, SubmitError> {
        let conversation = request.conversation_id;
        let submitted = submit::submit_input(pool, request).await?;
        self.trigger(conversation);
        Ok(submitted)
    }
}

pub async fn run(
    pool: PgPool,
    registry: Registry,
    rx: mpsc::Receiver<Uuid>,
    timers: HubTimers,
    shutdown: watch::Receiver<bool>,
) {
    run_with_limits(
        pool,
        registry,
        rx,
        timers,
        crate::config::LimitsConfig::default(),
        shutdown,
    )
    .await;
}

pub async fn run_with_limits(
    pool: PgPool,
    registry: Registry,
    rx: mpsc::Receiver<Uuid>,
    timers: HubTimers,
    limits: crate::config::LimitsConfig,
    shutdown: watch::Receiver<bool>,
) {
    run_with_limits_and_authority(
        pool,
        registry,
        rx,
        timers,
        limits,
        Arc::new(crate::go_named::ClosedNamedAuthority),
        shutdown,
    )
    .await;
}

/// Явная инъекция шва политики для фоновой диспетчеризации: по умолчанию закрытый шов.
pub async fn run_with_limits_and_authority(
    pool: PgPool,
    registry: Registry,
    rx: mpsc::Receiver<Uuid>,
    timers: HubTimers,
    limits: crate::config::LimitsConfig,
    authority: Arc<dyn crate::go_named::NamedAuthority>,
    shutdown: watch::Receiver<bool>,
) {
    // Вне перезапуска остаются приёмник, снятые пробуждения и незавершённые выдачи.
    // Обход очереди ввода не увидит разговор только с новыми настройками.
    let inbox = tokio::sync::Mutex::new((rx, Work::default()));
    let due = Notify::new();
    crate::singleton::local(&pool, "dispatcher", shutdown.clone(), |_| async {
        let (rx, work) = &mut *inbox.lock().await;
        // Отложенные запуски могут ждать строку провайдера отдельно от выдачи.
        tokio::join!(
            restarts(&pool, timers.dispatch_sweep, shutdown.clone(), &due),
            deliveries(Deliveries {
                pool: &pool,
                registry: registry.clone(),
                rx,
                work,
                timers: timers.clone(),
                stale_after: limits.stale_after,
                authority: authority.clone(),
                shutdown: shutdown.clone(),
                due: &due,
            }),
        );
    })
    .await;
}

async fn restarts(
    pool: &PgPool,
    period: Duration,
    mut shutdown: watch::Receiver<bool>,
    due: &Notify,
) {
    let mut sweep = tokio::time::interval(period);
    sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown) => break,
            _ = due.notified() => {}
            _ = sweep.tick() => {}
        }
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown) => break,
            outcome = crate::rewinds::run_deferred_restarts(pool) => {
                if let Err(error) = outcome {
                    tracing::warn!(
                        kind = "deferred_restart_failed",
                        error = %crate::dberr::describe(&error),
                        "deferred restart failed"
                    );
                }
            }
        }
    }
}

struct Deliveries<'a> {
    pool: &'a PgPool,
    registry: Registry,
    rx: &'a mut mpsc::Receiver<Uuid>,
    work: &'a mut Work,
    timers: HubTimers,
    stale_after: Duration,
    authority: Arc<dyn crate::go_named::NamedAuthority>,
    shutdown: watch::Receiver<bool>,
    due: &'a Notify,
}

// Оставляем соединения для квитанций и остальных служб. Когда очередь
// заполнена, следующие сигналы ждут в канале и в одном результате обхода.
const PARALLEL: usize = 4;
const CAPACITY: usize = 32;

type Delivery = BoxFuture<'static, (Uuid, std::thread::Result<()>)>;

#[derive(Default)]
struct Work {
    pending: VecDeque<Uuid>,
    active: HashSet<Uuid>,
    running: FuturesUnordered<Delivery>,
}

impl Work {
    fn wake(&mut self, chat: Uuid) {
        // Сигнал во время выдачи может прийти уже после чтения состояния.
        // Оставляем один повтор на его месте в очереди.
        if !self.pending.contains(&chat) {
            self.pending.push_back(chat);
        }
    }

    fn next_ready(&mut self) -> Option<Uuid> {
        let index = self
            .pending
            .iter()
            .position(|id| !self.active.contains(id))?;
        self.pending.remove(index)
    }
}

async fn deliveries(input: Deliveries<'_>) {
    let Deliveries {
        pool,
        registry,
        rx,
        work,
        timers,
        stale_after,
        authority,
        mut shutdown,
        due,
    } = input;
    let mut changes = registry.subscribe_changes();
    let mut sweep = tokio::time::interval(timers.dispatch_sweep);
    sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Обход не должен задерживать приём сигнала или завершение соседней выдачи.
    let scans = async_stream::stream! {
        loop {
            let machine = tokio::select! {
                change = changes.recv() => match change {
                    Ok((machine, Availability::Available)) => Some(machine),
                    Err(broadcast::error::RecvError::Lagged(_)) => None,
                    _ => continue,
                },
                _ = sweep.tick() => None,
            };
            if machine.is_none()
                && let Err(error) =
                    crate::delivery::receipts::expire_steers(pool, timers.steer_outcome).await
            {
                report_steer_expiry_error(&error);
            }
            if let Ok(conversations) = queued_conversations(pool, machine).await {
                #[cfg(test)]
                crate::background::tests::checkpoint("dispatch_scan");
                yield conversations;
            }
        }
    };
    tokio::pin!(scans);
    // Пока обход держит соединение или блокировку, выдачи могут ждать именно
    // его. Свободное место нужно лишь для приёма чата из готового результата.
    let mut scanned = VecDeque::new();
    while !*shutdown.borrow() && shutdown.has_changed().is_ok() {
        while work.active.len() < PARALLEL
            && let Some(chat) = work.next_ready()
        {
            work.active.insert(chat);
            let pool = pool.clone();
            let registry = registry.clone();
            let authority = authority.clone();
            work.running.push(Box::pin(async move {
                let delivery = dispatch(&pool, &registry, chat, stale_after, &authority);
                (chat, AssertUnwindSafe(delivery).catch_unwind().await)
            }));
        }
        let room = work.pending.len() + work.active.len() < CAPACITY;
        tokio::select! {
            _ = wait_for_shutdown(&mut shutdown) => break,
            Some((chat, result)) = work.running.next(), if !work.running.is_empty() => {
                work.active.remove(&chat);
                if let Err(panic) = result {
                    // Возвращаем сигнал до передачи сбоя надзору. Остальные
                    // запросы продолжатся с места остановки без второго захвата.
                    work.wake(chat);
                    std::panic::resume_unwind(panic);
                }
                #[cfg(test)]
                crate::background::tests::checkpoint("dispatch_finished");
            },
            Some(chat) = rx.recv(), if room && (!rx.is_closed() || !rx.is_empty()) => {
                work.wake(chat);
                due.notify_one();
                #[cfg(test)]
                crate::background::tests::checkpoint("dispatch_received");
            },
            Some(chats) = scans.next(), if scanned.is_empty() => scanned = chats.into(),
            Some(chat) = async { scanned.pop_front() }, if room => work.wake(chat),
        }
    }
}

pub(crate) async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stopped| *stopped).await;
}

pub(crate) async fn queued_conversations(
    pool: &PgPool,
    machine: Option<Uuid>,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "select distinct i.conversation_id from inputs i
         join conversations c on c.id = i.conversation_id
         where i.state = 'queued' and ($1::uuid is null or c.machine_id = $1)",
    )
    .bind(machine)
    .fetch_all(pool)
    .await
}

async fn dispatch(
    pool: &PgPool,
    registry: &Registry,
    conversation: Uuid,
    stale_after: Duration,
    authority: &Arc<dyn crate::go_named::NamedAuthority>,
) {
    #[cfg(test)]
    crate::background::tests::checkpoint("dispatch_start");
    // Без ожидающего ввода и неприменённых настроек выдача ничего не изменит.
    // Не занимаем очередь этим запуском: иначе чтение квоты под очередью задержит
    // журнальные квитанции, пока внешняя блокировка держит таблицу пар.
    let read_work = || async {
        sqlx::query_as::<_, (Uuid, bool)>(
            "select c.machine_id,
                exists(select 1 from inputs i where i.conversation_id = c.id and i.state = 'queued')
                or c.pending_settings <> '{}'::jsonb
           from conversations c where c.id = $1",
        )
        .bind(conversation)
        .fetch_optional(pool)
        .await
        .inspect_err(|error| report_dispatch_error(conversation, error))
    };
    // Обход не восстановит сигнал только о настройках. При разовом сбое
    // повторяем лишь чтение, пока за разговором закреплено место выдачи.
    let work = match read_work().await {
        Err(sqlx::Error::PoolClosed) => return,
        Err(_) => read_work().await,
        result => result,
    };
    if let Ok(Some((machine, true))) = work {
        let restore_generation: Option<Uuid> =
            sqlx::query_scalar("select restore_generation from installation")
                .fetch_optional(pool)
                .await
                .ok()
                .flatten();
        let named_context = registry.connection_id(machine).zip(restore_generation).map(
            |(connection_id, restore_generation)| {
                crate::go_named::NamedValidationContext::with_authority(
                    connection_id,
                    restore_generation,
                    stale_after,
                    authority.clone(),
                )
            },
        );
        if let Err(error) = crate::delivery::dispatch::dispatch_next_with_named_context(
            pool,
            conversation,
            GateInputs {
                machine_available: registry.availability(machine) == Availability::Available,
                machine_reconciled: registry.is_reconciled(machine),
                session_capabilities: registry.capabilities(machine),
            },
            named_context,
            Uuid::now_v7(),
        )
        .await
        {
            report_dispatch_error(conversation, &error);
        }
    }
}

#[cfg(test)]
mod tests;
