use sqlx::PgPool;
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
    // Вне перезапуска остаются приёмник и уже снятое с него пробуждение.
    // Обход очереди ввода не увидит разговор только с новыми настройками.
    let inbox = tokio::sync::Mutex::new((rx, None));
    let due = Notify::new();
    crate::singleton::local(&pool, "dispatcher", shutdown.clone(), |_| async {
        let (rx, pending) = &mut *inbox.lock().await;
        // Отложенные запуски могут ждать строку провайдера отдельно от выдачи.
        tokio::join!(
            restarts(&pool, timers.dispatch_sweep, shutdown.clone(), &due),
            deliveries(Deliveries {
                pool: &pool,
                registry: registry.clone(),
                rx,
                pending,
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
    pending: &'a mut Option<Uuid>,
    timers: HubTimers,
    stale_after: Duration,
    authority: Arc<dyn crate::go_named::NamedAuthority>,
    shutdown: watch::Receiver<bool>,
    due: &'a Notify,
}

async fn deliveries(input: Deliveries<'_>) {
    let Deliveries {
        pool,
        registry,
        rx,
        pending,
        timers,
        stale_after,
        authority,
        mut shutdown,
        due,
    } = input;
    let mut changes = registry.subscribe_changes();
    let mut sweep = tokio::time::interval(timers.dispatch_sweep);
    sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if let Some(conversation) = *pending {
            due.notify_one();
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown) => break,
                _ = dispatch(pool, &registry, conversation, stale_after, &authority) => {},
            }
            *pending = None;
            continue;
        }
        let machine = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown) => break,
            conversation = rx.recv(), if !rx.is_closed() || !rx.is_empty() => {
                *pending = conversation;
                #[cfg(test)]
                crate::background::tests::checkpoint("dispatch_received");
                continue;
            },
            change = changes.recv() => match change {
                Ok((machine, Availability::Available)) => Some(machine),
                Err(broadcast::error::RecvError::Lagged(_)) => None,
                _ => continue,
            },
            _ = sweep.tick() => None,
        };
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown) => break,
            _ = async {
                if machine.is_none()
                    && let Err(error) =
                        crate::delivery::receipts::expire_steers(pool, timers.steer_outcome).await
                {
                    report_steer_expiry_error(&error);
                }
                if let Ok(conversations) = queued_conversations(pool, machine).await {
                    #[cfg(test)]
                    crate::background::tests::checkpoint("dispatch_scan");
                    for conversation in conversations {
                        dispatch(pool, &registry, conversation, stale_after, &authority).await;
                    }
                }
            } => {},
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
    // Без ожидающего ввода и неприменённых настроек выдача ничего не изменит.
    // Не занимаем очередь этим запуском: иначе чтение квоты под очередью задержит
    // журнальные квитанции, пока внешняя блокировка держит таблицу пар.
    let work: Result<(Uuid, bool), _> = sqlx::query_as(
        "select c.machine_id,
                exists(select 1 from inputs i where i.conversation_id = c.id and i.state = 'queued')
                or c.pending_settings <> '{}'::jsonb
           from conversations c where c.id = $1",
    )
    .bind(conversation)
    .fetch_one(pool)
    .await;
    if let Ok((machine, true)) = work {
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
