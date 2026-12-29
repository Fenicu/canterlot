use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use canterlot_proto::{
    limits::{
        BLOCK_FINAL_INLINE_MAX_BYTES, MAX_BLOCK_DELTA_BYTES, MAX_SJ_BATCH_RECORDS,
        check_record_batch,
    },
    worker::v1::{
        AdapterDiagnostic, DecisionApplied, DecisionNotApplied, DecisionTransmissionStarted,
        DecisionUnconfirmed, ForkCut, Hello, JournalCommitted, JournalRecord, JournalRecords,
        ReconcileReport, RequestClosed, RequestOpened, RunEnd, RunFinished, WithdrawRefused,
        record_body::Body,
    },
};
use prost::Message;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    blocks::{self, BlockOutcome, ExecutionRef},
    delivery::receipts::{
        ApplyOutcome, InputReceipt, apply_input_receipt_in_tx, apply_run_finished_in_tx,
        sanitize_reason, store_machine_time_in_tx,
    },
    events::{self, NewEvent, Scope},
    executions::{self, ExecutionError},
    go_native_approval::{
        compact::settlement as native_compact,
        journal::{self as native_journal, Receipt as NativeReceipt, applied_history},
        lifecycle::terminal::{self as native_terminal, Retirement},
    },
    model::{ExecutionState, HoldReason, InputState},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalKind {
    Cj,
    Sj,
}

impl JournalKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Cj => "cj",
            Self::Sj => "sj",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestOutcome {
    Committed { up_to_seq: u64 },
    Gap { committed_seq: u64, got_seq: u64 },
}

#[derive(Debug, Error)]
pub enum IngestError {
    #[error("credential_revoked")]
    CredentialRevoked,
    #[error("unknown_record")]
    UnknownRecord,
    #[error("foreign_journal")]
    ForeignJournal,
    #[error("foreign_execution")]
    ForeignExecution,
    #[error("journal_kind_mismatch")]
    JournalKindMismatch,
    #[error("batch_limit")]
    BatchLimit,
    #[error("invalid_record")]
    InvalidRecord,
    #[error("execution")]
    Execution,
    #[error("database")]
    Database,
    #[error("rejected_value")]
    RejectedValue,
    /// Курсор, нужный вне порядка блокировок, занят: транзакцию повторяют целиком.
    #[error("journal_busy")]
    Busy,
}

impl IngestError {
    /// Отказ определяется самой записью: повтор той же записи даст его снова.
    fn is_record_fault(&self) -> bool {
        matches!(self, Self::InvalidRecord | Self::RejectedValue)
    }

    /// Запись не применена, и повтор без обновления хаба или воркера даст тот же итог.
    fn stops_journal(&self) -> bool {
        !matches!(self, Self::Database | Self::CredentialRevoked | Self::Busy)
    }
}

// При преобразовании ошибки в IngestError теряется SQLSTATE. Сохраняем
// только безопасное описание на время обработки одного задания потока.
// Отмена и смена задания уничтожают его вместе с областью текущего вызова.
tokio::task_local! {
    static INGEST_DATABASE: std::cell::Cell<Option<String>>;
}

pub(crate) async fn with_database_diagnostic<F: std::future::Future>(
    operation: F,
) -> (F::Output, Option<String>) {
    INGEST_DATABASE
        .scope(std::cell::Cell::new(None), async {
            let result = operation.await;
            (result, INGEST_DATABASE.with(std::cell::Cell::take))
        })
        .await
}

fn note_database(error: &sqlx::Error) {
    let _ = INGEST_DATABASE.try_with(|slot| {
        slot.set(Some(crate::dberr::summary(error).to_string()));
    });
}

impl From<sqlx::Error> for IngestError {
    fn from(error: sqlx::Error) -> Self {
        if let sqlx::Error::Protocol(message) = &error
            && matches!(
                message.as_str(),
                crate::crunch::MODEL_PAIR_BUSY | crate::crunch::MODEL_SNAPSHOT_BUSY
            )
        {
            return Self::Busy;
        }
        note_database(&error);
        if crate::dberr::describe(&error).is_rejected_value() {
            Self::RejectedValue
        } else {
            Self::Database
        }
    }
}

impl From<ExecutionError> for IngestError {
    fn from(error: ExecutionError) -> Self {
        match error {
            ExecutionError::Db(error) => error.into(),
            _ => Self::Execution,
        }
    }
}

/// Наблюдение сверки с разобранными идентификатором, поколением и состоянием.
type ReconcileFact = (
    Uuid,
    i64,
    ExecutionState,
    canterlot_proto::worker::v1::ExecutionObservation,
);

/// Сколько раз повторяется транзакция, которой не достался курсор вне порядка.
const BUSY_ATTEMPTS: u32 = 3;

#[derive(Clone)]
pub struct Ingest {
    pool: PgPool,
    dispatcher: Option<crate::dispatcher::Dispatcher>,
    registry: Option<crate::session::Registry>,
    limits: crate::config::LimitsConfig,
    prices: crate::pricing::PriceBook,
    ignored: Arc<AtomicU64>,
    #[cfg(any(test, feature = "testkit"))]
    native_screen_available: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(feature = "testkit")]
    pub(crate) limits_report_completions: crate::testkit::LimitsReportCompletions,
    #[cfg(feature = "fault-injection")]
    pub faults: crate::fault_injection::Faults,
}

/// Сверх итога пакета: докуда он применён и какая запись отказала. Заполняется после commit.
#[derive(Default)]
struct BatchProgress {
    prefix: Option<u64>,
    refused_seq: Option<u64>,
}

// Итог SJ-транзакции: смены лимитов, прогресс, счётчик, отложенные ошибка и разрыв.
type SjBatchOutcome = (
    BTreeSet<(String, String, crate::limits::Window)>,
    u64,
    u64,
    Option<(IngestError, u64)>,
    Option<u64>,
    bool,
);

impl Ingest {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            dispatcher: None,
            registry: None,
            limits: Default::default(),
            prices: Default::default(),
            ignored: Arc::new(AtomicU64::new(0)),
            #[cfg(any(test, feature = "testkit"))]
            native_screen_available: Default::default(),
            #[cfg(feature = "testkit")]
            limits_report_completions: Default::default(),
            #[cfg(feature = "fault-injection")]
            faults: Default::default(),
        }
    }

    pub fn with_limits(mut self, config: crate::config::LimitsConfig) -> Self {
        self.limits = config;
        self
    }
    pub fn with_prices(mut self, prices: crate::pricing::PriceBook) -> Self {
        self.prices = prices;
        self
    }
    pub fn with_registry(mut self, registry: crate::session::Registry) -> Self {
        self.registry = Some(registry);
        self
    }
    fn hub_time_for(
        registry: &Option<crate::session::Registry>,
        machine: Uuid,
        ms: u64,
        now: chrono::DateTime<chrono::Utc>,
    ) -> chrono::DateTime<chrono::Utc> {
        if ms == 0 {
            return now;
        }
        registry
            .as_ref()
            .and_then(|r| r.to_hub_time(machine, ms))
            .or_else(|| {
                i64::try_from(ms)
                    .ok()
                    .and_then(chrono::DateTime::from_timestamp_millis)
            })
            .unwrap_or(now)
    }

    pub fn ignored_record_count(&self) -> u64 {
        self.ignored.load(Ordering::Relaxed)
    }

    pub fn with_dispatcher(mut self, dispatcher: crate::dispatcher::Dispatcher) -> Self {
        self.dispatcher = Some(dispatcher);
        self
    }

    /// Одна транзакция сверки: очереди всех разговоров машины, затем итоги.
    async fn reconcile_once(
        &self,
        machine_id: Uuid,
        observations: Vec<ReconcileFact>,
    ) -> Result<(), IngestError> {
        let pool = self.pool.clone();
        let registry = self.registry.clone();
        crate::db::in_tx::<(), IngestError, _>(&pool, move |conn| {
            Box::pin(async move {
        let owner_id: Uuid = sqlx::query_scalar("select owner_id from machines where id = $1")
            .bind(machine_id)
            .fetch_one(&mut *conn)
            .await?;
        sqlx::query(
            "select q.conversation_id from queue_state q join conversations c on c.id = q.conversation_id
             where c.machine_id = $1 order by q.conversation_id for update of q",
        ).bind(machine_id).fetch_all(&mut *conn).await?;
        let executions: Vec<(Uuid, Uuid, i64, String)> = sqlx::query_as(
            "select e.id, e.conversation_id, e.generation, e.state from executions e
             join conversations c on c.id = e.conversation_id where c.machine_id = $1",
        )
        .bind(machine_id)
        .fetch_all(&mut *conn)
        .await?;
        for (id, generation, worker_state, observation) in &observations {
            let known = executions
                .iter()
                .find(|(execution_id, _, _, _)| execution_id == id);
            let Some((_, _, hub_generation, hub_state)) = known else {
                if crate::deletion::execution_tombstoned(&mut *conn, machine_id, *id).await? {
                    continue;
                }
                events::append(&mut *conn, NewEvent {
                    scope: Scope::Conversations { owner_id }, kind: "state_divergence",
                    conversation_id: None, execution_id: None,
                    payload: json!({"machine_id": machine_id, "execution_id": id, "generation": generation, "reason": "unknown_execution"}),
                    correlation_id: Uuid::now_v7(),
                }).await?;
                continue;
            };
            if generation != hub_generation || matches!(hub_state.as_str(), "stopped" | "failed") {
                continue;
            }
            if matches!(
                worker_state,
                ExecutionState::Stopped | ExecutionState::Failed | ExecutionState::OwnerLost
            ) {
                if *worker_state != ExecutionState::OwnerLost {
                    let journal_id = Uuid::parse_str(&observation.sj_journal_id).ok();
                    let closed: bool = sqlx::query_scalar("select exists(select 1 from journal_cursors where execution_id = $1 and journal_id = $2 and closed)")
                        .bind(id).bind(journal_id).fetch_one(&mut *conn).await?;
                    if !closed {
                        continue;
                    }
                }
                let current_epoch = registry
                    .as_ref()
                    .and_then(|registry| registry.current_secrets_epoch(machine_id));
                apply_body(
                    &mut *conn,
                    machine_id,
                    &Body::ExecutionState(canterlot_proto::worker::v1::ExecutionState {
                        execution_id: id.to_string(),
                        generation: observation.generation,
                        state: observation.state.clone(),
                        outcome: bounded_text(&observation.outcome, 1024),
                        ..Default::default()
                    }),
                    Uuid::now_v7(),
                    current_epoch.as_deref(),
                    None,
                )
                .await?;
            } else {
                sqlx::query("update executions set observed_at = now() where id = $1")
                    .bind(id)
                    .execute(&mut *conn)
                    .await?;
            }
        }
        for (execution_id, conversation_id, generation, state) in executions {
            if matches!(state.as_str(), "starting" | "running" | "stopping")
                && !observations.iter().any(|(id, observed_generation, _, _)| {
                    *id == execution_id && *observed_generation == generation
                })
            {
                let correlation_id = Uuid::now_v7();
                executions::set_state_in_tx(
                    &mut *conn,
                    execution_id,
                    ExecutionState::OwnerLost,
                    None,
                    correlation_id,
                )
                .await?;
                complete_unsuccessful_start(&mut *conn, execution_id, machine_id, "owner_lost")
                    .await?;
                events::append(
                    &mut *conn,
                    NewEvent {
                        scope: Scope::Conversation {
                            id: conversation_id,
                        },
                        kind: "state_divergence",
                        conversation_id: Some(conversation_id),
                        execution_id: Some(execution_id),
                        payload: json!({"reason": "execution_unknown_to_worker"}),
                        correlation_id,
                    },
                )
                .await?;
            }
        }
                Ok(())
            })
        })
        .await
    }

    pub async fn reconcile(
        &self,
        machine_id: Uuid,
        report: &ReconcileReport,
    ) -> Result<(), IngestError> {
        let observations = report
            .executions
            .iter()
            .map(|observation| {
                Ok((
                    parse_id(&observation.execution_id)?,
                    i64::try_from(observation.generation)
                        .map_err(|_| IngestError::InvalidRecord)?,
                    observation
                        .state
                        .parse::<ExecutionState>()
                        .map_err(|_| IngestError::InvalidRecord)?,
                    observation.clone(),
                ))
            })
            .collect::<Result<Vec<_>, IngestError>>()?;
        let mut attempt = 1;
        loop {
            match self.reconcile_once(machine_id, observations.clone()).await {
                Err(IngestError::Busy) if attempt < BUSY_ATTEMPTS => {
                    tokio::time::sleep(crate::db::retry_delay(Uuid::now_v7(), attempt)).await;
                    attempt += 1;
                }
                outcome => {
                    outcome?;
                    break;
                }
            }
        }
        if let Some(dispatcher) = &self.dispatcher {
            for conversation in
                crate::dispatcher::queued_conversations(&self.pool, Some(machine_id)).await?
            {
                dispatcher.trigger(conversation);
            }
        }
        Ok(())
    }

    pub async fn apply_batch(
        &self,
        machine_id: Uuid,
        credential: &[u8],
        kind: JournalKind,
        batch: &JournalRecords,
    ) -> Result<IngestOutcome, IngestError> {
        self.apply_batch_report(machine_id, credential, kind, batch)
            .await
            .0
    }

    async fn apply_batch_report(
        &self,
        machine_id: Uuid,
        credential: &[u8],
        kind: JournalKind,
        batch: &JournalRecords,
    ) -> (Result<IngestOutcome, IngestError>, BatchProgress) {
        let mut attempt = 1;
        let mut intents = None;
        let (result, progress) = loop {
            let mut progress = BatchProgress::default();
            let result = self
                .apply_batch_inner(
                    machine_id,
                    credential,
                    kind,
                    batch,
                    &mut progress,
                    &mut intents,
                )
                .await;
            // Повтор перечитывает курсор и пропускает уже зафиксированные записи.
            if matches!(result, Err(IngestError::Busy)) && attempt < BUSY_ATTEMPTS {
                tokio::time::sleep(crate::db::retry_delay(Uuid::now_v7(), attempt)).await;
                attempt += 1;
                continue;
            }
            break (result, progress);
        };
        match &result {
            Err(error) => tracing::warn!(kind = %error, machine_id = %machine_id,
                journal_id = ?Uuid::parse_str(&batch.journal_id).ok(), "ingest rejected"),
            Ok(IngestOutcome::Gap { .. }) => {
                tracing::warn!(kind = "journal_gap", machine_id = %machine_id,
                journal_id = ?Uuid::parse_str(&batch.journal_id).ok(), "ingest gap")
            }
            _ => {}
        }
        (result, progress)
    }

    /// Журнал удалённого разговора: записи подтверждаются без применения, и воркер отпускает
    /// повтор. Иначе отказ в одной записи остановил бы поток данных всей машины (AT-F-19).
    async fn discard_deleted(
        &self,
        machine_id: Uuid,
        credential: &[u8],
        journal_id: Uuid,
        batch: &JournalRecords,
    ) -> Result<Option<u64>, IngestError> {
        let mut conn = self.pool.acquire().await?;
        let discarded: bool = sqlx::query_scalar(
            "select exists(select 1 from journal_cursors where journal_id=$1 and discarded)",
        )
        .bind(journal_id)
        .fetch_one(&mut *conn)
        .await?;
        let opened = batch.records.iter().find_map(|record| {
            match record.body.as_ref().and_then(|body| body.body.as_ref()) {
                Some(Body::JournalOpened(fact)) if record.seq == 1 => {
                    Uuid::parse_str(&fact.execution_id).ok()
                }
                _ => None,
            }
        });
        let tombstoned = match opened {
            Some(execution) => {
                crate::deletion::execution_tombstoned(&mut conn, machine_id, execution).await?
            }
            None => false,
        };
        if !discarded && !tombstoned {
            return Ok(None);
        }
        // Пакет без записи ничего не пишет и проверку отзыва пропускает: путь удалённого
        // журнала принимает запись сам.
        require_active(&mut conn, machine_id, credential).await?;
        let last = batch.records.iter().map(|record| record.seq).max();
        let last = i64::try_from(last.unwrap_or(0)).map_err(|_| IngestError::InvalidRecord)?;
        let committed: i64 = sqlx::query_scalar(
            "insert into journal_cursors(machine_id,journal_id,kind,committed_seq,closed,discarded)
             values($1,$2,'sj',$3,true,true)
             on conflict(machine_id,journal_id) do update
               set committed_seq=greatest(journal_cursors.committed_seq,excluded.committed_seq),
                   closed=true, discarded=true, updated_at=clock_timestamp()
             returning committed_seq",
        )
        .bind(machine_id)
        .bind(journal_id)
        .bind(last)
        .fetch_one(&mut *conn)
        .await?;
        u64::try_from(committed)
            .map(Some)
            .map_err(|_| IngestError::Database)
    }

    async fn apply_batch_inner(
        &self,
        machine_id: Uuid,
        credential: &[u8],
        kind: JournalKind,
        batch: &JournalRecords,
        progress: &mut BatchProgress,
        visible: &mut Option<Vec<Uuid>>,
    ) -> Result<IngestOutcome, IngestError> {
        check_record_batch(batch).map_err(|_| IngestError::BatchLimit)?;
        if (kind == JournalKind::Sj && batch.records.len() > MAX_SJ_BATCH_RECORDS)
            || batch.records.iter().any(|record| {
                match record.body.as_ref().and_then(|body| body.body.as_ref()) {
                    Some(Body::BlockDelta(fact)) => fact.append.len() > MAX_BLOCK_DELTA_BYTES,
                    Some(Body::BlockFinal(fact)) => fact.text.len() > BLOCK_FINAL_INLINE_MAX_BYTES,
                    _ => false,
                }
            })
        {
            return Err(IngestError::BatchLimit);
        }
        let journal_id = parse_id(&batch.journal_id)?;
        if batch.records.iter().any(|record| record.seq == 0) {
            return Err(IngestError::InvalidRecord);
        }
        let intents = match visible {
            Some(ids) => ids,
            None => visible
                .insert(native_journal::visible_intents(&self.pool, machine_id, batch).await?),
        };
        let rows: Vec<CursorRow> = sqlx::query_as(
            "select machine_id, kind, committed_seq, last_record_digest from journal_cursors where journal_id = $1",
        )
        .bind(journal_id)
        .fetch_all(&self.pool)
        .await?;
        let (mut up_to_seq, mut last_digest) = checked_cursor(machine_id, kind, rows)?;
        let frees_queue = batch.records.iter().any(|record| {
            record
                .body
                .as_ref()
                .and_then(|body| body.body.as_ref())
                .is_some_and(can_free_queue)
        });
        if kind == JournalKind::Sj {
            if let Some(up_to_seq) = self
                .discard_deleted(machine_id, credential, journal_id, batch)
                .await?
            {
                return Ok(IngestOutcome::Committed { up_to_seq });
            }
            let outcome = self
                .apply_sj_batch(
                    machine_id,
                    credential,
                    batch,
                    (up_to_seq, last_digest),
                    progress,
                    intents.clone(),
                )
                .await?;
            if frees_queue {
                self.trigger_dispatcher(machine_id).await?;
            }
            return Ok(outcome);
        }
        // Точка обрезки нужна только повтору уже закоммиченного номера: обычный пакет
        // новых записей лишнего запроса не делает.
        let lost_from = if batch.records.iter().any(|record| record.seq <= up_to_seq) {
            lost_from_seq(&self.pool, journal_id).await?
        } else {
            None
        };
        let screened = self.journal_screen(machine_id, journal_id).await?;
        let entry_seq = up_to_seq;
        self.screen_older_replays(credential, screened, batch, entry_seq)
            .await?;
        let mut execution_id = None;
        let mut reused = Vec::new();
        for record in &batch.records {
            let digest = record
                .body
                .as_ref()
                .map(|body| Sha256::digest(body.encode_to_vec()).to_vec());
            if record.seq < up_to_seq {
                // Пачка или другой приём могли сдвинуть голову. Эти номера
                // ещё не проверялись, даже если на входе номер был головой.
                if record.seq >= entry_seq {
                    self.screen_replays(credential, screened, &[record]).await?;
                }
                // Диагностика повторной выдачи номера нужна выше потерянной
                // точки обрезки, где хранилище машины утратило исходную запись.
                if is_reused(record.seq, lost_from) {
                    reused.push(record.seq);
                }
                continue;
            }
            if record.seq == up_to_seq && (last_digest.is_none() || last_digest == digest) {
                // Точная копия последней закоммиченной записи: повтор после потерянного ACK.
                continue;
            }
            let mut tx = crate::db::begin(&self.pool).await?;
            if let Err(error) = require_active(&mut tx, machine_id, credential).await {
                let _ = tx.rollback().await;
                return Err(error);
            }
            if let Err(error) = sqlx::query("insert into journal_cursors (machine_id, journal_id, kind, committed_seq) values ($1, $2, $3, 0) on conflict do nothing")
                .bind(machine_id).bind(journal_id).bind(kind.as_str()).execute(&mut *tx).await
            {
                let _ = tx.rollback().await;
                return Err(error.into());
            }
            let rows = match sqlx::query_as(
                "select machine_id, kind, committed_seq, last_record_digest from journal_cursors where journal_id = $1 for update",
            ).bind(journal_id).fetch_all(&mut *tx).await {
                Ok(rows) => rows,
                Err(error) => {
                    let _ = tx.rollback().await;
                    return Err(error.into());
                }
            };
            let rows: Vec<CursorRow> = rows;
            match checked_cursor(machine_id, kind, rows) {
                Ok((committed, cursor_digest)) => {
                    up_to_seq = committed;
                    last_digest = cursor_digest;
                }
                Err(error) => {
                    let _ = tx.rollback().await;
                    return Err(error);
                }
            }
            if record.seq <= up_to_seq {
                // Номер уже закоммичен, а запись с ним пришла снова с другим digest.
                let mismatch = record.seq == up_to_seq
                    && last_digest
                        .as_ref()
                        .is_some_and(|expected| Some(expected) != digest.as_ref());
                if mismatch {
                    if let Err(error) =
                        native_journal::dispute(&mut tx, machine_id, journal_id, record.seq as i64)
                            .await
                    {
                        let _ = tx.rollback().await;
                        return Err(error.into());
                    }
                    let owner_id =
                        match sqlx::query_scalar("select owner_id from machines where id = $1")
                            .bind(machine_id)
                            .fetch_one(&mut *tx)
                            .await
                        {
                            Ok(owner_id) => owner_id,
                            Err(error) => {
                                let _ = tx.rollback().await;
                                return Err(error.into());
                            }
                        };
                    let owner_id: Uuid = owner_id;
                    if let Err(error) = events::append(
                        &mut tx,
                        NewEvent {
                            scope: Scope::Conversations { owner_id },
                            kind: "journal_record_mismatch",
                            conversation_id: None,
                            execution_id: None,
                            payload: json!({"journal_id": journal_id, "seq": record.seq}),
                            correlation_id: Uuid::now_v7(),
                        },
                    )
                    .await
                    {
                        let _ = tx.rollback().await;
                        return Err(error.into());
                    }
                }
                if mismatch || record.seq < up_to_seq {
                    applied_history::screen_replay(&mut tx, screened, record, mismatch).await?;
                }
                tx.commit().await?;
                continue;
            }
            if record.seq > up_to_seq + 1 {
                let _ = tx.rollback().await;
                return Ok(IngestOutcome::Gap {
                    committed_seq: up_to_seq,
                    got_seq: record.seq,
                });
            }
            progress.refused_seq = Some(record.seq);
            let seq = match i64::try_from(record.seq).map_err(|_| IngestError::InvalidRecord) {
                Ok(seq) => seq,
                Err(error) => {
                    let _ = tx.rollback().await;
                    return Err(error);
                }
            };
            let body = match record
                .body
                .as_ref()
                .and_then(|body| body.body.as_ref())
                .ok_or(IngestError::UnknownRecord)
            {
                Ok(body) => body,
                Err(error) => {
                    let _ = tx.rollback().await;
                    return Err(error);
                }
            };
            let body = bounded_metadata(body);
            let body = body.as_ref();
            let correlation_id = Uuid::now_v7();
            let current_epoch = self
                .registry
                .as_ref()
                .and_then(|registry| registry.current_secrets_epoch(machine_id));
            if let Err(error) = lock_journal_of_a_dead_end(&mut tx, machine_id, body).await {
                let _ = tx.rollback().await;
                return Err(error);
            }
            let ignored = if let Body::CompactionStatus(fact) = body
                && let Some(id) = native_compact::command_id(body)
                && let Some(authority) = native_compact::authority(&mut tx, machine_id, id).await?
            {
                crate::go_native_approval::lifecycle::prelock_native_input_authority_in_tx(
                    &mut tx,
                    &authority,
                    chrono::Utc::now(),
                )
                .await?;
                native_compact::apply(
                    &mut tx,
                    machine_id,
                    native_compact::Origin::Control,
                    native_journal::Position {
                        journal: journal_id,
                        seq,
                        intents,
                    },
                    fact,
                    correlation_id,
                )
                .await?
                .ignored
            } else if let Some(command_id) =
                crate::go_native_approval::lifecycle::native_input_control_command_id(body)
                && command_kind_in_tx(&mut tx, command_id).await?.as_deref()
                    == Some("go_native_input")
            {
                let now = chrono::Utc::now();
                if let Some(authority) =
                    crate::go_native_approval::lifecycle::native_input_authority_in_tx(
                        &mut tx, machine_id, command_id,
                    )
                    .await?
                {
                    crate::go_native_approval::lifecycle::prelock_native_input_authority_in_tx(
                        &mut tx, &authority, now,
                    )
                    .await?;
                }
                crate::go_native_approval::lifecycle::apply_native_input_control_in_tx(
                    &mut tx,
                    machine_id,
                    JournalKind::Cj,
                    journal_id,
                    seq,
                    intents,
                    body,
                    now,
                    correlation_id,
                )
                .await?
            } else {
                let position = native_journal::Position {
                    journal: journal_id,
                    seq,
                    intents,
                };
                match apply_journal_body(
                    &mut tx,
                    machine_id,
                    kind,
                    position,
                    body,
                    correlation_id,
                    &mut execution_id,
                )
                .await
                {
                    Ok(Some(ignored)) => ignored,
                    Ok(None) => match apply_body(
                        &mut tx,
                        machine_id,
                        body,
                        correlation_id,
                        current_epoch.as_deref(),
                        Some(position),
                    )
                    .await
                    {
                        Ok(ignored) => ignored,
                        Err(error) => {
                            let _ = tx.rollback().await;
                            return Err(error);
                        }
                    },
                    Err(error) => {
                        let _ = tx.rollback().await;
                        return Err(error);
                    }
                }
            };
            applied_history::screen(&mut tx, screened, record, Some(ignored), None).await?;
            applied_history::advance(&mut tx, screened, seq, digest.as_deref()).await?;
            tx.commit().await?;
            progress.refused_seq = None;
            up_to_seq = record.seq;
            last_digest = digest;
            if ignored {
                self.ignored.fetch_add(1, Ordering::Relaxed);
            }
        }
        if !reused.is_empty() {
            self.note_reused_numbers(machine_id, credential, journal_id, &reused)
                .await?;
        }
        if frees_queue {
            self.trigger_dispatcher(machine_id).await?;
        }
        Ok(IngestOutcome::Committed { up_to_seq })
    }

    async fn journal_screen(
        &self,
        machine: Uuid,
        id: Uuid,
    ) -> Result<applied_history::Journal, IngestError> {
        // Проверки прежних миграций намеренно запускают приём на
        // промежуточной схеме. Пока там нет 0236, свидетельства не создаются.
        // В рабочем бинаре миграция обязательна до запуска приёма.
        #[cfg(any(test, feature = "testkit"))]
        let active = if self.native_screen_available.load(Ordering::Relaxed) {
            true
        } else {
            let present =
                sqlx::query_scalar("select to_regclass('go_native_screened_records') is not null")
                    .fetch_one(&self.pool)
                    .await?;
            self.native_screen_available
                .store(present, Ordering::Relaxed);
            present
        };
        #[cfg(not(any(test, feature = "testkit")))]
        let active = true;
        Ok(applied_history::Journal {
            machine,
            id,
            active,
        })
    }

    async fn screen_older_replays(
        &self,
        credential: &[u8],
        journal: applied_history::Journal,
        batch: &JournalRecords,
        head: u64,
    ) -> Result<(), IngestError> {
        let older: Vec<_> = batch
            .records
            .iter()
            .filter(|record| record.seq < head)
            .collect();
        self.screen_replays(credential, journal, &older).await
    }

    async fn screen_replays(
        &self,
        credential: &[u8],
        journal: applied_history::Journal,
        records: &[&JournalRecord],
    ) -> Result<(), IngestError> {
        if !journal.active || records.is_empty() {
            return Ok(());
        }
        let candidates = applied_history::replay_candidates(&self.pool, journal, records).await?;
        if candidates.is_empty() {
            return Ok(());
        }
        let mut tx = crate::db::begin(&self.pool).await?;
        require_active(&mut tx, journal.machine, credential).await?;
        for record in candidates {
            applied_history::screen_replay(&mut tx, journal, record, false).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Номера выше потерянной точки обрезки, выданные заново: каждому пишется
    /// `journal_record_mismatch`. Замок курсора не берётся: обычный повтор после
    /// потерянного ACK не должен ждать транзакцию, которая этот курсор держит.
    async fn note_reused_numbers(
        &self,
        machine_id: Uuid,
        credential: &[u8],
        journal_id: Uuid,
        seqs: &[u64],
    ) -> Result<(), IngestError> {
        let seqs = seqs.to_vec();
        let credential = credential.to_vec();
        crate::db::in_tx::<(), IngestError, _>(&self.pool, move |conn| {
            Box::pin(async move {
                require_active(&mut *conn, machine_id, &credential).await?;
                let owner_id: Uuid =
                    sqlx::query_scalar("select owner_id from machines where id = $1")
                        .bind(machine_id)
                        .fetch_one(&mut *conn)
                        .await?;
                for seq in seqs {
                    events::append(
                        &mut *conn,
                        NewEvent {
                            scope: Scope::Conversations { owner_id },
                            kind: "journal_record_mismatch",
                            conversation_id: None,
                            execution_id: None,
                            payload: json!({"journal_id": journal_id, "seq": seq}),
                            correlation_id: Uuid::now_v7(),
                        },
                    )
                    .await?;
                }
                Ok(())
            })
        })
        .await
    }

    async fn apply_sj_batch(
        &self,
        machine_id: Uuid,
        credential: &[u8],
        batch: &JournalRecords,
        snapshot: (u64, Option<Vec<u8>>),
        progress: &mut BatchProgress,
        intents: Vec<Uuid>,
    ) -> Result<IngestOutcome, IngestError> {
        let journal_id = parse_id(&batch.journal_id)?;
        let (mut up_to_seq, mut last_digest) = snapshot;
        if batch.records.is_empty() {
            return Ok(IngestOutcome::Committed { up_to_seq });
        }
        let screened = self.journal_screen(machine_id, journal_id).await?;
        self.screen_older_replays(credential, screened, batch, up_to_seq)
            .await?;
        let limit_records = batch.records.iter().any(|record| {
            matches!(
                record.body.as_ref().and_then(|b| b.body.as_ref()),
                Some(Body::LimitObserved(_) | Body::LimitReached(_))
            )
        });
        let credential_records = batch.records.iter().any(|record| {
            matches!(
                record.body.as_ref().and_then(|b| b.body.as_ref()),
                Some(Body::ProviderCredential(_))
            )
        });
        let entry_seq = up_to_seq;
        // Всё заимствованное — в owned: замыкание in_tx требует 'static.
        let pool = self.pool.clone();
        let registry = self.registry.clone();
        let limits_cfg = self.limits.clone();
        let prices = self.prices.clone();
        let credential = credential.to_owned();
        let notes_credential = credential.clone();
        let lost_from = if batch.records.iter().any(|record| record.seq < up_to_seq) {
            lost_from_seq(&self.pool, journal_id).await?
        } else {
            None
        };
        let mut reused = Vec::new();
        let pending: Vec<(JournalRecord, Option<Vec<u8>>)> = batch
            .records
            .iter()
            .filter_map(|record| {
                let digest = record
                    .body
                    .as_ref()
                    .map(|body| Sha256::digest(body.encode_to_vec()).to_vec());
                if record.seq < up_to_seq {
                    // Номер закоммичен: расхождение — только номер выше потерянной
                    // точки обрезки. Обычный повтор после потерянного ACK не событие.
                    if is_reused(record.seq, lost_from) {
                        reused.push(record.seq);
                    }
                    return None;
                }
                if record.seq == up_to_seq && (last_digest.is_none() || last_digest == digest) {
                    return None;
                }
                Some((record.clone(), digest))
            })
            .collect();
        if pending.is_empty() {
            self.note_reused_numbers(machine_id, &notes_credential, journal_id, &reused)
                .await?;
            return Ok(IngestOutcome::Committed { up_to_seq });
        }
        let last_seq = pending.iter().map(|(record, _)| record.seq).max();
        let last_seq =
            i64::try_from(last_seq.unwrap_or(0)).map_err(|_| IngestError::InvalidRecord)?;
        let refused = Arc::new(AtomicU64::new(0));
        let refused_in = refused.clone();
        let outcome = crate::db::in_tx::<SjBatchOutcome, IngestError, _>(&pool, move |conn| {
            Box::pin(async move {
        let mut recently_screened = Vec::new();
        let mut replays = Vec::new();
        let mut locked = false;
        let mut initial_seq = up_to_seq;
        let mut ignored_count = 0;
        let mut failure = None;
        let mut gap = None;
        let mut changed_limits = BTreeSet::new();
        let mut weekly_pairs: BTreeSet<(String, String)> = BTreeSet::new();
        let mut touched = BTreeSet::new();
        let mut diagnostics: Vec<(&'static str, serde_json::Value)> = Vec::new();
        let mut poll_demand = false;
        let mut prelocked_turns: BTreeMap<Uuid, crate::quota_turns::TurnAuthority> =
            BTreeMap::new();
        let mut named_refusals: BTreeMap<Uuid, crate::quota_turns::TurnAuthority> =
            BTreeMap::new();
        let mut native_turns: BTreeMap<
            Uuid,
            crate::go_native_approval::lifecycle::NativeInputAuthority,
        > = BTreeMap::new();
        let mut pre_native: BTreeSet<Uuid> = BTreeSet::new();
        // Одна запись сразу за курсором не требует точки сохранения: её отказ откатывает
        // всю транзакцию, а подтверждать до неё нечего. Запись не по порядку оставляет
        // пустую строку курсора, поэтому ей точка сохранения всё же нужна.
        let savepoints = pending.len() > 1 || pending[0].0.seq != up_to_seq + 1;
        let mut execution_id: Option<Uuid> = None;
        // Порядок SJ: credentials → cursor → providers → подсказки → queue → события.
        // Отзыв/ротация: machines NO KEY UPDATE → credentials; FK KEY SHARE курсора с этим совместим.
        require_active(&mut *conn, machine_id, &credential).await?;
        let owner_id: Uuid = sqlx::query_scalar("select owner_id from machines where id=$1")
            .bind(machine_id)
            .fetch_one(&mut *conn)
            .await?;
        for (record, digest) in &pending {
            if savepoints {
                sqlx::query("savepoint sj_record")
                    .execute(&mut *conn)
                    .await?;
            }
            if !locked {
                sqlx::query("insert into journal_cursors (machine_id, journal_id, kind, committed_seq) values ($1, $2, 'sj', 0) on conflict do nothing")
                    .bind(machine_id).bind(journal_id).execute(&mut *conn).await?;
                let rows = sqlx::query_as("select machine_id, kind, committed_seq, last_record_digest from journal_cursors where journal_id = $1 for update")
                    .bind(journal_id).fetch_all(&mut *conn).await?;
                (up_to_seq, last_digest) = checked_cursor(machine_id, JournalKind::Sj, rows)?;
                // Исполнение журнала постоянно для пачки: берётся один раз, а не на каждой записи.
                execution_id = sqlx::query_scalar(
                    "select execution_id from journal_cursors where journal_id=$1",
                )
                .bind(journal_id)
                .fetch_one(&mut *conn)
                .await?;
                // Пакет прошёл `discard_deleted`, а потом мог ждать удаление на этом курсоре:
                // записи удалённого разговора подтверждаются без применения.
                let discarded: Option<i64> = sqlx::query_scalar(
                    "update journal_cursors set committed_seq=greatest(committed_seq,$2),
                         updated_at=clock_timestamp()
                     where journal_id=$1 and discarded returning committed_seq",
                )
                .bind(journal_id)
                .bind(last_seq)
                .fetch_optional(&mut *conn)
                .await?;
                if let Some(committed) = discarded {
                    let committed =
                        u64::try_from(committed).map_err(|_| IngestError::Database)?;
                    return Ok((changed_limits, committed, 0, None, None, false));
                }
                // Строки пар (провайдер, учётная запись) берутся в отсортированном порядке.
                // Именованные факты идут по устойчивому назначению хода, а прежний
                // канал сохраняет свою сортировку пар и меток.
                let mut providers: BTreeSet<(String, String)> = BTreeSet::new();
                let mut assigned_limits = Vec::new();
                let mut turn_pairs: BTreeSet<(String, String)> = BTreeSet::new();
                let mut paid_turn_pairs: BTreeSet<(String, String)> = BTreeSet::new();
                let mut named_refusal_pairs: BTreeSet<(String, String)> = BTreeSet::new();
                let opened_execution = pending.iter().find_map(|(record, _)| {
                    match record.body.as_ref().and_then(|b| b.body.as_ref()) {
                        Some(Body::JournalOpened(fact)) if record.seq == 1 => {
                            Uuid::parse_str(&fact.execution_id).ok()
                        }
                        _ => None,
                    }
                });
                let prepass_execution = execution_id.or(opened_execution);
                let mut observed_named: BTreeMap<Uuid, bool> = BTreeMap::new();
                for (record, _) in &pending {
                    let body = record.body.as_ref().and_then(|b| b.body.as_ref());
                    if let Some(body) = body
                        && let Some((command_id, authority)) =
                            native_sj_turn_authority(conn, machine_id, body).await?
                    {
                        let key = (authority.subscription.clone(), authority.account.clone());
                        providers.insert(key.clone());
                        turn_pairs.insert(key.clone());
                        if authority.billing == "paid" {
                            paid_turn_pairs.insert(key);
                        }
                        native_turns.insert(command_id, authority);
                        pre_native.insert(command_id);
                    }
                    if let Some(Body::LimitObserved(_)) = body
                        && let Some(exec) = prepass_execution
                    {
                        let named = crate::quota_turns::execution_is_named_turn_in_tx(
                            &mut *conn,
                            owner_id,
                            machine_id,
                            exec,
                        )
                        .await?;
                        observed_named.insert(exec, named);
                        if named {
                            continue;
                        }
                    }
                    if let Some(Body::LimitReached(f)) = body
                        && !f.input_command_id.is_empty()
                        && let Ok(turn_id) = Uuid::parse_str(&f.input_command_id)
                    {
                        match crate::quota_turns::authoritative_turn_in_tx(
                            &mut *conn,
                            owner_id,
                            machine_id,
                            turn_id,
                        )
                        .await?
                        {
                            crate::quota_turns::TurnAuthorityLookup::Valid(authority) => {
                                if Uuid::parse_str(&f.execution_id).ok()
                                    != Some(authority.execution_id)
                                {
                                    continue;
                                }
                                let key = (
                                    authority.binding.pair.subscription.clone(),
                                    authority.binding.pair.account.clone(),
                                );
                                providers.insert(key.clone());
                                named_refusal_pairs.insert(key);
                                if let Ok(window) = crate::limits::Window::from_proto(f.window) {
                                    assigned_limits.push((authority.binding.pair.clone(), window));
                                }
                                named_refusals.insert(turn_id, *authority);
                                continue;
                            }
                            crate::quota_turns::TurnAuthorityLookup::Invalid => continue,
                            crate::quota_turns::TurnAuthorityLookup::Absent => {
                                if command_kind_in_tx(&mut *conn, turn_id).await?.as_deref()
                                    == Some("go_input")
                                {
                                    continue;
                                }
                            }
                        }
                    }
                    if let Some(Body::RunFinished(f)) = body
                        && let Ok(turn_id) = Uuid::parse_str(&f.input_command_id)
                    {
                        match crate::quota_turns::authoritative_turn_in_tx(
                            &mut *conn,
                            owner_id,
                            machine_id,
                            turn_id,
                        )
                        .await?
                        {
                            crate::quota_turns::TurnAuthorityLookup::Valid(authority) => {
                                if Uuid::parse_str(&f.execution_id).ok()
                                    == Some(authority.execution_id)
                                {
                                    let key = (
                                        authority.binding.pair.subscription.clone(),
                                        authority.binding.pair.account.clone(),
                                    );
                                    providers.insert(key.clone());
                                    turn_pairs.insert(key.clone());
                                    if authority.binding.billing
                                        == crate::quota_turns::TurnBilling::Paid
                                    {
                                        paid_turn_pairs.insert(key);
                                    }
                                    prelocked_turns.insert(turn_id, *authority);
                                }
                            }
                            crate::quota_turns::TurnAuthorityLookup::Invalid
                            | crate::quota_turns::TurnAuthorityLookup::Absent => {}
                        }
                    }
                    let (provider, stamped) = match body {
                        Some(Body::LimitObserved(f)) => (&f.provider, &f.account),
                        Some(Body::LimitReached(f)) => (&f.provider, &f.account),
                        _ => continue,
                    };
                    let mut fact_account = None;
                    if crate::limits::known_provider(provider)
                        && let Some(account) = historical_limit_account(
                            &mut *conn,
                            machine_id,
                            prepass_execution,
                            provider,
                            stamped,
                        )
                        .await?
                    {
                        providers.insert((provider.clone(), account.clone()));
                        fact_account = Some(account);
                    }
                    if let Some(Body::LimitObserved(f)) = body
                        && matches!(
                            crate::limits::Window::from_proto(f.window),
                            Ok(crate::limits::Window::Weekly)
                        )
                        && crate::limits::has_readings(provider)
                        && let Some(account) = fact_account.as_ref()
                        && canterlot_proto::limits::valid_account(account)
                    {
                        weekly_pairs.insert((provider.clone(), account.clone()));
                    }
                    if let Some(Body::LimitReached(f)) = body
                        && !f.input_command_id.is_empty()
                        && let Ok(command_id) = Uuid::parse_str(&f.input_command_id)
                        && let crate::quota_store::CommandAssignment::Unique(assignment) =
                            crate::quota_store::dispatch_assignment_for_command_in_tx(
                                &mut *conn,
                                command_id,
                            )
                            .await?
                        && fact_account.as_deref() == Some(assignment.physical_account.as_str())
                        && let Some(pair) = assignment.target.pair()
                    {
                        if crate::quota_lifecycle::is_named_pair_in_tx(
                            &mut *conn,
                            owner_id,
                            &pair.subscription,
                            &pair.account,
                        )
                        .await?
                        {
                            continue;
                        }
                        // Строку пары обработчик возьмёт под очередью в любом случае:
                        // её нужно взять заранее. Существующий эпизод только блокируется
                        // заранее; перекат делает обработчик после проверки записи.
                        providers.insert((pair.subscription.clone(), pair.account.clone()));
                        let mut snapshot = None;
                        for _ in 0..4 {
                            if let Some(found) =
                                crate::quota_snapshot::load_snapshot_guarded_in_tx(
                                    &mut *conn,
                                    owner_id,
                                )
                                .await?
                            {
                                snapshot = Some(found);
                                break;
                            }
                        }
                        let Some(snapshot) = snapshot else {
                            return Err(IngestError::Busy);
                        };
                        let resolved = crate::quota_identity::resolve(
                            &snapshot,
                            &crate::quota_identity::ResolveQuery {
                                owner_id,
                                machine_id: assignment.machine_id,
                                harness: &assignment.harness,
                                model: &assignment.sent_model,
                                evidence: assignment.model_evidence,
                            },
                        );
                        let same_binding = resolved.binding_identity()
                            == Some(&assignment.binding);
                        let same_target = match (&resolved, &assignment.target) {
                            (
                                crate::quota_identity::QuotaIdentity::Subscription {
                                    pair: resolved_pair,
                                    ..
                                },
                                crate::quota_identity::BindingTarget::Pair(target),
                            ) => resolved_pair == target,
                            (
                                crate::quota_identity::QuotaIdentity::Outside { .. },
                                crate::quota_identity::BindingTarget::Outside,
                            ) => true,
                            _ => false,
                        };
                        if assignment.owner_id == owner_id
                            && assignment.machine_id == machine_id
                            && same_binding
                            && same_target
                            && let Some(window) = crate::limits::Window::from_proto(f.window).ok()
                        {
                            assigned_limits.push((pair.clone(), window));
                        }
                    }
                }
                for (provider, account) in &providers {
                    crate::limits::lock_provider(&mut *conn, provider, account).await?;
                }
                let mut advisory_pairs = weekly_pairs.clone();
                advisory_pairs.extend(turn_pairs.iter().cloned());
                advisory_pairs.extend(named_refusal_pairs.iter().cloned());
                crate::limits::lock_limit_pair_advisories_in_tx(
                    &mut *conn,
                    owner_id,
                    &advisory_pairs,
                )
                .await?;
                // Состояния прямых опросов 0202 берутся после строк пар и advisory,
                // но до эпизодов, очередей и изменяемых строк исполнения.
                let mut poll_state_pairs = paid_turn_pairs.clone();
                poll_state_pairs.extend(named_refusal_pairs.iter().cloned());
                for (_subscription, account) in &poll_state_pairs {
                    crate::go_usage::lock_or_create_poll_state_in_tx(
                        &mut *conn,
                        owner_id,
                        account,
                        chrono::Utc::now(),
                    )
                    .await?;
                }
                // Назначение хода могло появиться между предварительным чтением и
                // замками: сверяем после замков и повторяем транзакцию целиком.
                native_turns.clear();
                for (record, _) in &pending {
                    let Some(body) = record.body.as_ref().and_then(|b| b.body.as_ref()) else {
                        continue;
                    };
                    if let Some((command_id, authority)) =
                        native_sj_turn_authority(conn, machine_id, body).await?
                    {
                        let key = (authority.subscription.clone(), authority.account.clone());
                        if !pre_native.contains(&command_id)
                            || !turn_pairs.contains(&key)
                            || (authority.billing == "paid" && !paid_turn_pairs.contains(&key))
                        {
                            return Err(IngestError::Busy);
                        }
                        native_turns.insert(command_id, authority);
                    }
                }
                if native_turns.len() != pre_native.len() {
                    return Err(IngestError::Busy);
                }
                prelocked_turns.clear();
                for (record, _) in &pending {
                    if let Some(Body::RunFinished(f)) =
                        record.body.as_ref().and_then(|b| b.body.as_ref())
                        && let Ok(turn_id) = Uuid::parse_str(&f.input_command_id)
                    {
                        match crate::quota_turns::authoritative_turn_in_tx(
                            &mut *conn,
                            owner_id,
                            machine_id,
                            turn_id,
                        )
                        .await?
                        {
                            crate::quota_turns::TurnAuthorityLookup::Valid(authority) => {
                                if Uuid::parse_str(&f.execution_id).ok()
                                    != Some(authority.execution_id)
                                {
                                    continue;
                                }
                                let key = (
                                    authority.binding.pair.subscription.clone(),
                                    authority.binding.pair.account.clone(),
                                );
                                if !turn_pairs.contains(&key) {
                                    return Err(IngestError::Busy);
                                }
                                if authority.binding.billing
                                    == crate::quota_turns::TurnBilling::Paid
                                    && !paid_turn_pairs.contains(&key)
                                {
                                    return Err(IngestError::Busy);
                                }
                                prelocked_turns.insert(turn_id, *authority);
                            }
                            crate::quota_turns::TurnAuthorityLookup::Invalid
                            | crate::quota_turns::TurnAuthorityLookup::Absent => {}
                        }
                    }
                }
                let mut seen_named_refusals = BTreeSet::new();
                for (record, _) in &pending {
                    if let Some(Body::LimitReached(f)) =
                        record.body.as_ref().and_then(|b| b.body.as_ref())
                        && !f.input_command_id.is_empty()
                        && let Ok(turn_id) = Uuid::parse_str(&f.input_command_id)
                    {
                        match crate::quota_turns::authoritative_turn_in_tx(
                            &mut *conn,
                            owner_id,
                            machine_id,
                            turn_id,
                        )
                        .await?
                        {
                            crate::quota_turns::TurnAuthorityLookup::Valid(authority) => {
                                if Uuid::parse_str(&f.execution_id).ok()
                                    != Some(authority.execution_id)
                                {
                                    continue;
                                }
                                let Some(prelocked) = named_refusals.get(&turn_id) else {
                                    return Err(IngestError::Busy);
                                };
                                if prelocked.binding != authority.binding
                                    || prelocked.execution_id != authority.execution_id
                                {
                                    return Err(IngestError::Busy);
                                }
                                seen_named_refusals.insert(turn_id);
                            }
                            crate::quota_turns::TurnAuthorityLookup::Invalid
                            | crate::quota_turns::TurnAuthorityLookup::Absent => {
                                if named_refusals.contains_key(&turn_id) {
                                    return Err(IngestError::Busy);
                                }
                            }
                        }
                    }
                }
                if named_refusals
                    .keys()
                    .any(|turn_id| !seen_named_refusals.contains(turn_id))
                {
                    return Err(IngestError::Busy);
                }
                for (exec, was_named) in &observed_named {
                    if *was_named {
                        let now_named = crate::quota_turns::execution_is_named_turn_in_tx(
                            &mut *conn,
                            owner_id,
                            machine_id,
                            *exec,
                        )
                        .await?;
                        if !now_named {
                            return Err(IngestError::Busy);
                        }
                    }
                }
                // Только блокировка существующих активных эпизодов после строк пар и
                // до очередей: невалидная запись пачки не должна заранее перекатить
                // эпизод или создать новый. Сам обработчик меняет эпизод после проверки.
                let mut episode_locks: Vec<(String, String, &'static str)> = assigned_limits
                    .into_iter()
                    .map(|(pair, window)| {
                        (
                            pair.subscription,
                            pair.account,
                            window.as_str(),
                        )
                    })
                    .collect();
                episode_locks.sort();
                episode_locks.dedup();
                for (subscription, account, window) in episode_locks {
                    // Только запрет смены неключевого состояния: FK проверки
                    // перепроверок пробуждения берут KEY SHARE и не должны
                    // сталкиваться с этим замком, ожидая очередь разговора.
                    sqlx::query(
                        "select id from quota_episodes
                          where owner_id=$1 and subscription=$2 and account=$3
                            and kind='quota' and window_kind=$4 and state='active'
                          order by id for no key update",
                    )
                    .bind(owner_id)
                    .bind(&subscription)
                    .bind(&account)
                    .bind(window)
                    .fetch_all(&mut *conn)
                    .await?;
                }
                if pending.iter().any(|(record, _)| {
                    matches!(
                        record.body.as_ref().and_then(|b| b.body.as_ref()),
                        Some(Body::PromptSuggested(_))
                    )
                }) {
                    crate::prompt_suggestions::lock_for_ingest(&mut *conn).await?;
                }
                let opened = pending.iter().find_map(|(record, _)| {
                    match record.body.as_ref().and_then(|body| body.body.as_ref()) {
                        Some(Body::JournalOpened(fact)) if record.seq == 1 => {
                            Uuid::parse_str(&fact.execution_id).ok()
                        }
                        _ => None,
                    }
                });
                sqlx::query("select q.conversation_id from queue_state q join executions e on e.conversation_id = q.conversation_id join conversations c on c.id = q.conversation_id where e.id = $1 and c.machine_id = $2 for update of q")
                    .bind(execution_id.or(opened)).bind(machine_id).fetch_optional(&mut *conn).await?;
                // Разговор могли удалить после `discard_deleted`, но раньше, чем эта пачка
                // привязала курсор: отбрасывать удалению было нечего. Очередь дождалась его,
                // поэтому надгробие уже видно.
                if let Some(execution) = opened
                    && crate::deletion::execution_tombstoned(&mut *conn, machine_id, execution)
                        .await?
                {
                    let committed: i64 = sqlx::query_scalar(
                        "update journal_cursors set committed_seq=greatest(committed_seq,$2),
                             closed=true, discarded=true, updated_at=clock_timestamp()
                         where journal_id=$1 returning committed_seq",
                    )
                    .bind(journal_id)
                    .bind(last_seq)
                    .fetch_one(&mut *conn)
                    .await?;
                    let committed =
                        u64::try_from(committed).map_err(|_| IngestError::Database)?;
                    return Ok((changed_limits, committed, 0, None, None, false));
                }
                // Конец отгороженного исполнения меняет строку разговора, а события пачка пишет
                // раньше: строка берётся здесь, до первого из них.
                sqlx::query("select c.id from conversations c join executions e on e.conversation_id = c.id where e.id = $1 and c.machine_id = $2 and e.retired_reason is not null for no key update of c")
                    .bind(execution_id.or(opened)).bind(machine_id).fetch_optional(&mut *conn).await?;
                initial_seq = up_to_seq;
                locked = true;
            }
            if record.seq <= up_to_seq {
                // Номер закоммичен, а запись с ним пришла снова с другим digest.
                let mismatch = record.seq == up_to_seq
                    && last_digest
                        .as_ref()
                        .is_some_and(|expected| Some(expected) != digest.as_ref());
                if mismatch {
                    native_journal::dispute(conn, machine_id, journal_id, record.seq as i64).await?;
                    diagnostics.push((
                        "journal_record_mismatch",
                        json!({"journal_id": journal_id, "seq": record.seq}),
                    ));
                }
                if mismatch || record.seq < up_to_seq {
                    replays.push((record, mismatch));
                }
                if savepoints {
                    sqlx::query("release savepoint sj_record")
                        .execute(&mut *conn)
                        .await?;
                }
                continue;
            }
            if record.seq > up_to_seq + 1 {
                if savepoints {
                    sqlx::query("rollback to savepoint sj_record")
                        .execute(&mut *conn)
                        .await?;
                }
                gap = Some(record.seq);
                break;
            }
            let mut record_poll_demand = false;
            let result = async {
                let seq = i64::try_from(record.seq).map_err(|_| IngestError::InvalidRecord)?;
                let body = record
                    .body
                    .as_ref()
                    .and_then(|body| body.body.as_ref())
                    .ok_or(IngestError::UnknownRecord)?;
                let body = bounded_metadata(body);
                let body = body.as_ref();
                let correlation_id = Uuid::now_v7();
                if let Body::CompactionStatus(fact) = body
                    && let Some(command_id) = native_compact::command_id(body)
                    && native_turns.contains_key(&command_id)
                {
                    let execution = execution_id.ok_or(IngestError::InvalidRecord)?;
                    let applied = native_compact::apply(
                        conn,
                        machine_id,
                        native_compact::Origin::Supervisor(execution),
                        native_journal::Position { journal: journal_id, seq, intents: &intents },
                        fact,
                        correlation_id,
                    )
                    .await?;
                    record_poll_demand = applied.poll;
                    return Ok((applied.ignored, None, false));
                }
                if let Some(command_id) =
                    crate::go_native_approval::lifecycle::native_input_sj_command_id(body)
                    && command_kind_in_tx(&mut *conn, command_id)
                        .await?
                        .as_deref()
                        == Some("go_native_input")
                {
                    let Some(_authority) = native_turns.get(&command_id) else {
                        return Ok((true, None, false));
                    };
                    let machine_time_ms = match body {
                        Body::TransmissionStarted(f) => f.machine_time_ms,
                        Body::InputAccepted(f) => f.machine_time_ms,
                        Body::RunFinished(f) => f.machine_time_ms,
                        _ => 0,
                    };
                    let now = chrono::Utc::now();
                    let at = Self::hub_time_for(&registry, machine_id, machine_time_ms, now);
                    let ignored =
                        crate::go_native_approval::lifecycle::apply_native_input_sj_in_tx(
                            &mut *conn,
                            machine_id,
                            journal_id,
                            seq,
                            &intents,
                            body,
                            at,
                            now,
                            &prices,
                            &mut record_poll_demand,
                            correlation_id,
                        )
                        .await?;
                    return Ok((ignored, None, false));
                }
                match apply_journal_body(
                    &mut *conn,
                    machine_id,
                    JournalKind::Sj,
                    native_journal::Position { journal: journal_id, seq, intents: &intents },
                    body,
                    correlation_id,
                    &mut execution_id,
                )
                .await?
                {
                    Some(ignored) => Ok((ignored, None, false)),
                    None => {
                        Self::apply_pilot_body(
                    &mut *conn,
                    &registry,
                    PilotConfig {
                        limits: &limits_cfg,
                        prices: &prices,
                    },
                    machine_id,
                    body,
                    correlation_id,
                    execution_id,
                    &weekly_pairs,
                    &prelocked_turns,
                    &named_refusals,
                    &mut record_poll_demand,
                )
                .await
                    }
                }
            }
            .await;
            match result {
                Ok((ignored, change, unmapped)) => {
                    poll_demand |= record_poll_demand;
                    if let Some(change) = change {
                        changed_limits.insert(change);
                    }
                    if unmapped {
                        diagnostics.push((
                            "limit_observation_unmapped",
                            json!({"journal_id":journal_id,"seq":record.seq,"reason":"clock_offset_unknown"}),
                        ));
                    }
                    if (!ignored || unmapped)
                        && let Some(body) = record.body.as_ref().and_then(|b| b.body.as_ref())
                        && touches_activity(body)
                        && let Some(id) = execution_id
                    {
                        touched.insert(id);
                    }
                    if savepoints {
                        sqlx::query("release savepoint sj_record")
                            .execute(&mut *conn)
                            .await?;
                    }
                    recently_screened.push((record, ignored, execution_id));
                    up_to_seq = record.seq;
                    last_digest = digest.clone();
                    ignored_count += u64::from(ignored);
                }
                Err(error) => {
                    if savepoints {
                        sqlx::query("rollback to savepoint sj_record")
                            .execute(&mut *conn)
                            .await?;
                    } else {
                        // Без точки сохранения отказ записи обязан откатить всю транзакцию:
                        // иначе её частичные записи зафиксируются.
                        refused_in.store(record.seq, Ordering::Relaxed);
                        return Err(error);
                    }
                    failure = Some((error, record.seq));
                    break;
                }
            }
        }
        if up_to_seq > initial_seq {
            applied_history::advance(conn, screened, up_to_seq as i64, last_digest.as_deref()).await?;
        }
        for execution in touched {
            sqlx::query("update executions set last_event_at=clock_timestamp() where id=$1")
                .bind(execution)
                .execute(&mut *conn)
                .await?;
        }
        for (provider, account, window) in &changed_limits {
            crate::limits::emit_changed(
                &mut *conn,
                owner_id,
                provider,
                account,
                *window,
                Uuid::now_v7(),
            )
            .await?;
        }
        for (kind, diagnostic) in diagnostics {
            events::append(
                &mut *conn,
                NewEvent {
                    scope: Scope::Conversations { owner_id },
                    kind,
                    conversation_id: None,
                    execution_id: None,
                    payload: diagnostic,
                    correlation_id: Uuid::now_v7(),
                },
            )
            .await?;
        }
            for (record, ignored, execution) in recently_screened {
                applied_history::screen(conn, screened, record, Some(ignored), execution).await?;
            }
            for (record, mismatch) in replays {
                applied_history::screen_replay(conn, screened, record, mismatch).await?;
            }
            Ok((
                changed_limits,
                up_to_seq,
                ignored_count,
                failure,
                gap,
                poll_demand,
            ))
            })
        })
        .await;
        let (changed_limits, up_to_seq, ignored_count, failure, gap, poll_demand) = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                let seq = refused.load(Ordering::Relaxed);
                if seq != 0 {
                    progress.refused_seq = Some(seq);
                }
                return Err(error);
            }
        };
        if poll_demand {
            // Шов #448: вызов crate::go_usage::notify_poll_demand() только после COMMIT.
            crate::quota_turns::notify_poll_demand_after_commit();
        }
        if !reused.is_empty() {
            self.note_reused_numbers(machine_id, &notes_credential, journal_id, &reused)
                .await?;
        }
        if limit_records {
            // Факт лимита мог поставить пробуждение или правило резерва.
            crate::scheduler::notify_pool(&self.pool);
        }
        if credential_records
            && let Err(error) = crate::notify::credential_expiry_sweep(&self.pool).await
        {
            tracing::warn!(kind = "credential_push_failed", reason = %error, "credential push failed");
        }
        if let Some(registry) = &self.registry {
            let pairs: BTreeSet<_> = changed_limits.iter().map(|(p, a, _)| (p, a)).collect();
            for (provider, account) in pairs {
                if crate::limits::push_limits_snapshot(&self.pool, registry, provider, account)
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        kind = "limits_snapshot_push_failed",
                        "limits snapshot push failed"
                    );
                }
            }
        }
        self.ignored.fetch_add(ignored_count, Ordering::Relaxed);
        if let Some((error, seq)) = failure {
            if up_to_seq > entry_seq {
                progress.prefix = Some(up_to_seq);
            }
            progress.refused_seq = Some(seq);
            return Err(error);
        }
        if let Some(got_seq) = gap {
            return Ok(IngestOutcome::Gap {
                committed_seq: up_to_seq,
                got_seq,
            });
        }
        Ok(IngestOutcome::Committed { up_to_seq })
    }

    async fn trigger_dispatcher(&self, machine_id: Uuid) -> Result<(), IngestError> {
        if let Some(dispatcher) = &self.dispatcher {
            for conversation in
                crate::dispatcher::queued_conversations(&self.pool, Some(machine_id)).await?
            {
                dispatcher.trigger(conversation);
            }
        }
        Ok(())
    }
}

fn touches_activity(body: &Body) -> bool {
    canterlot_proto::is_stream_progress(body)
}

/// Может ли запись освободить место в очереди (или закрыть ход): только тогда диспетчеру
/// есть что запускать. Потоковые записи и отметки прогресса очередь не двигают; смена
/// фазы и закрытый запрос снимают удержание, поэтому будят диспетчер сразу.
fn can_free_queue(body: &Body) -> bool {
    !matches!(
        body,
        Body::BlockStarted(_)
            | Body::BlockDelta(_)
            | Body::BlockFinal(_)
            | Body::BlockIncomplete(_)
            | Body::BlockMedia(_)
            | Body::BlockFile(_)
            | Body::AdapterDiagnostic(_)
            | Body::TodoUpdated(_)
            | Body::BackgroundWorkChanged(_)
            | Body::RequestOpened(_)
            | Body::PromptSuggested(_)
            | Body::GoalChanged(_)
            | Body::ContextProgress(_)
            | Body::CompactionEvent(_)
            | Body::LimitObserved(_)
            | Body::LimitReached(_)
            | Body::ProviderCredential(_)
    )
}

/// Настройки хаба, нужные при разборе записей журнала.
#[derive(Clone, Copy)]
struct PilotConfig<'a> {
    limits: &'a crate::config::LimitsConfig,
    prices: &'a crate::pricing::PriceBook,
}

/// Сверяет метку старого факта с исторически подтверждённой учётной записью
/// исполнения: пустая метка допустима только для однозначного `owner`, непустая
/// должна совпадать с сохранённой.
fn stamped_historical_account(historical: &str, stamped: &str) -> Option<String> {
    if stamped.is_empty() {
        (historical == canterlot_proto::limits::OWNER_ACCOUNT).then(|| historical.to_owned())
    } else {
        (canterlot_proto::limits::valid_account(stamped) && stamped == historical)
            .then(|| historical.to_owned())
    }
}

/// Учётная запись старого факта журнала исполнения без опоры на текущий каталог:
/// сначала сохранённая история того же исполнения или его хода, затем прежнее
/// правило первого факта. Исполнение обязано принадлежать этой машине.
async fn historical_limit_account(
    conn: &mut PgConnection,
    machine_id: Uuid,
    execution_id: Option<Uuid>,
    provider: &str,
    stamped: &str,
) -> Result<Option<String>, sqlx::Error> {
    if let Some(execution_id) = execution_id {
        let owned: bool = sqlx::query_scalar(
            "select exists(
               select 1 from executions e join conversations c on c.id=e.conversation_id
                where e.id=$1 and c.machine_id=$2)",
        )
        .bind(execution_id)
        .bind(machine_id)
        .fetch_one(&mut *conn)
        .await?;
        if !owned {
            return Ok(None);
        }
        let recorded: Option<String> = sqlx::query_scalar(
            "select account from limit_snapshots
              where execution_id=$1 and provider=$2 and source='session'
              order by id limit 1",
        )
        .bind(execution_id)
        .bind(provider)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(historical) = recorded {
            return Ok(stamped_historical_account(&historical, stamped));
        }
        let run_account: Option<String> = sqlx::query_scalar(
            "select account from runs
              where execution_id=$1 and provider=$2
              order by started_at, input_command_id limit 1",
        )
        .bind(execution_id)
        .bind(provider)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(historical) = run_account {
            return Ok(stamped_historical_account(&historical, stamped));
        }
    }
    crate::limits::fact_account_quiet(conn, machine_id, provider, stamped).await
}

impl Ingest {
    #[allow(clippy::too_many_arguments)]
    async fn apply_pilot_body(
        conn: &mut PgConnection,
        registry: &Option<crate::session::Registry>,
        config: PilotConfig<'_>,
        machine: Uuid,
        body: &Body,
        correlation: Uuid,
        execution: Option<Uuid>,
        weekly_pairs: &BTreeSet<(String, String)>,
        prelocked_turns: &BTreeMap<Uuid, crate::quota_turns::TurnAuthority>,
        named_refusals: &BTreeMap<Uuid, crate::quota_turns::TurnAuthority>,
        poll_demand: &mut bool,
    ) -> Result<(bool, Option<(String, String, crate::limits::Window)>, bool), IngestError> {
        use crate::limits::{self, DataConfidence, Observation, ObservationSource, Window};
        let PilotConfig { limits, prices } = config;
        let now = chrono::Utc::now();
        // Конец входа провайдера: дата без окна, проверяется тем же владением исполнением,
        // что и показания лимитов, — иначе чужой журнал мог бы её подменить.
        if let Body::ProviderCredential(f) = body {
            let run = owned_execution(
                conn,
                machine,
                execution.ok_or(IngestError::InvalidRecord)?,
                None,
            )
            .await?
            .ok_or(IngestError::ForeignExecution)?;
            let harness: String =
                sqlx::query_scalar("select harness from conversations where id=$1")
                    .bind(run.conversation_id)
                    .fetch_one(&mut *conn)
                    .await?;
            if canterlot_proto::harness::provider_of(&harness) != Some(f.provider.as_str()) {
                return Err(IngestError::InvalidRecord);
            }
            let Some(expires_at) =
                limits::timestamp(f.expires_at_ms).map_err(|_| IngestError::InvalidRecord)?
            else {
                // 0 — дата неизвестна (API-ключ, старый CLI): хранить нечего.
                return Ok((false, None, false));
            };
            let observed_at = registry
                .as_ref()
                .and_then(|r| r.to_hub_time(machine, f.observed_machine_ms))
                .unwrap_or_else(|| {
                    Self::hub_time_for(registry, machine, f.observed_machine_ms, now)
                });
            limits::record_credential_in_tx(
                conn,
                machine,
                &f.provider,
                expires_at,
                observed_at,
                now,
            )
            .await
            .map_err(pilot_error)?;
            return Ok((false, None, false));
        }
        if matches!(body, Body::LimitObserved(_) | Body::LimitReached(_)) {
            let run = owned_execution(
                conn,
                machine,
                execution.ok_or(IngestError::InvalidRecord)?,
                None,
            )
            .await?
            .ok_or(IngestError::ForeignExecution)?;
            let (owner, harness): (Uuid, String) =
                sqlx::query_as("select owner_id,harness from conversations where id=$1")
                    .bind(run.conversation_id)
                    .fetch_one(&mut *conn)
                    .await?;
            let provider = match body {
                Body::LimitObserved(f) => &f.provider,
                Body::LimitReached(f) => &f.provider,
                _ => unreachable!(),
            };
            if canterlot_proto::harness::provider_of(&harness) != Some(provider.as_str()) {
                return Err(IngestError::InvalidRecord);
            }
            match body {
                Body::LimitObserved(f) => {
                    if crate::quota_turns::conversation_is_named_turn_in_tx(
                        &mut *conn,
                        owner,
                        run.conversation_id,
                        &harness,
                    )
                    .await?
                    {
                        return Ok((true, None, false));
                    }
                    let at = registry
                        .as_ref()
                        .and_then(|r| r.to_hub_time(machine, f.observed_machine_ms));
                    // Факт без метки опирается на историю исполнения, а не на текущий каталог.
                    let Some(account) = historical_limit_account(
                        conn,
                        machine,
                        Some(run.execution_id),
                        &f.provider,
                        &f.account,
                    )
                    .await
                    .map_err(pilot_error)?
                    else {
                        return Ok((true, None, false));
                    };
                    if crate::quota_lifecycle::is_named_pair_in_tx(
                        &mut *conn,
                        owner,
                        &f.provider,
                        &account,
                    )
                    .await?
                    {
                        return Ok((true, None, false));
                    }
                    let observation = Observation {
                        provider: f.provider.clone(),
                        account,
                        window: Window::from_proto(f.window)
                            .map_err(|_| IngestError::InvalidRecord)?,
                        used_permille: u16::try_from(f.used_permille)
                            .map_err(|_| IngestError::InvalidRecord)?,
                        resets_at: limits::timestamp(f.resets_at_ms)
                            .map_err(|_| IngestError::InvalidRecord)?,
                        observed_at: at.unwrap_or_else(|| {
                            Self::hub_time_for(registry, machine, f.observed_machine_ms, now)
                        }),
                        source: ObservationSource::Session,
                        data_confidence: DataConfidence::from_proto(f.data_confidence),
                        machine_id: machine,
                        execution_id: Some(run.execution_id),
                    };
                    if at.is_some()
                        && observation.window == Window::Weekly
                        && !weekly_pairs
                            .contains(&(observation.provider.clone(), observation.account.clone()))
                    {
                        // Сопоставление пары изменилось после предварительного захвата:
                        // не берём новый advisory под очередью, повторяем пакет.
                        return Err(IngestError::Busy);
                    }
                    let result = limits::record_in_tx_prelocked(
                        conn,
                        owner,
                        &observation,
                        now,
                        limits,
                        at.is_some(),
                        correlation,
                    )
                    .await
                    .map_err(pilot_error)?;
                    Ok((
                        at.is_none(),
                        (result.provider_changed || result.refreshed).then_some((
                            observation.provider,
                            observation.account,
                            observation.window,
                        )),
                        at.is_none(),
                    ))
                }
                Body::LimitReached(f) => {
                    if parse_id(&f.execution_id)? != run.execution_id {
                        return Err(IngestError::ForeignExecution);
                    }
                    let input_command = if f.input_command_id.is_empty() {
                        None
                    } else {
                        let command_id = parse_id(&f.input_command_id)?;
                        let target = command(conn, machine, command_id).await?;
                        if !target.is_some_and(|c| {
                            matches!(c.kind.as_str(), "deliver_input" | "go_input")
                                && c.execution_id == Some(run.execution_id)
                        }) {
                            return Err(IngestError::ForeignExecution);
                        }
                        Some((
                            command_id,
                            command_kind_in_tx(&mut *conn, command_id).await?,
                        ))
                    };
                    if let Some((command_id, kind)) = input_command.as_ref() {
                        let command_id = *command_id;
                        match crate::quota_turns::authoritative_turn_in_tx(
                            &mut *conn, owner, machine, command_id,
                        )
                        .await?
                        {
                            crate::quota_turns::TurnAuthorityLookup::Absent => {
                                if kind.as_deref() == Some("go_input") {
                                    return Ok((true, None, false));
                                }
                            }
                            crate::quota_turns::TurnAuthorityLookup::Invalid => {
                                return Ok((true, None, false));
                            }
                            crate::quota_turns::TurnAuthorityLookup::Valid(authority) => {
                                if authority.execution_id != run.execution_id
                                    || authority.conversation_id != run.conversation_id
                                {
                                    return Ok((true, None, false));
                                }
                                let Some(prelocked) = named_refusals.get(&command_id) else {
                                    return Err(IngestError::Busy);
                                };
                                if prelocked.binding != authority.binding
                                    || prelocked.execution_id != authority.execution_id
                                {
                                    return Err(IngestError::Busy);
                                }
                                let effect = limits::on_named_limit_reached_in_tx(
                                    conn,
                                    owner,
                                    &run,
                                    &authority,
                                    f,
                                    limits,
                                    now,
                                    correlation,
                                )
                                .await
                                .map_err(pilot_error)?;
                                if effect.poll_requested {
                                    *poll_demand = true;
                                }
                                return Ok((false, None, false));
                            }
                        }
                    }
                    // Факт без метки опирается на историю исполнения, а не на текущий каталог.
                    let Some(account) = historical_limit_account(
                        conn,
                        machine,
                        Some(run.execution_id),
                        &f.provider,
                        &f.account,
                    )
                    .await
                    .map_err(pilot_error)?
                    else {
                        return Ok((true, None, false));
                    };
                    if crate::quota_lifecycle::is_named_pair_in_tx(
                        &mut *conn,
                        owner,
                        &f.provider,
                        &account,
                    )
                    .await?
                    {
                        return Ok((true, None, false));
                    }
                    if let Some(command_id) = input_command.as_ref().map(|(id, _)| *id)
                        && let crate::quota_store::CommandAssignment::Unique(assignment) =
                            crate::quota_store::dispatch_assignment_for_command_in_tx(
                                &mut *conn, command_id,
                            )
                            .await?
                        && let Some(pair) = assignment.target.pair()
                        && crate::quota_lifecycle::is_named_pair_in_tx(
                            &mut *conn,
                            owner,
                            &pair.subscription,
                            &pair.account,
                        )
                        .await?
                    {
                        return Ok((true, None, false));
                    }
                    let mut fact = f.clone();
                    fact.account = account;
                    limits::on_limit_reached_in_tx(
                        conn,
                        owner,
                        &run,
                        &fact,
                        limits,
                        now,
                        correlation,
                    )
                    .await
                    .map_err(pilot_error)?;
                    Ok((false, None, false))
                }
                _ => unreachable!(),
            }
        } else {
            let ignored = apply_body(conn, machine, body, correlation, None, None).await?;
            match body {
                Body::InputAccepted(f) => {
                    let cmd = parse_id(&f.command_id)?;
                    let target:Option<(Uuid,Uuid)>=sqlx::query_as("select c.execution_id,c.conversation_id from commands c join inputs i on i.command_id=c.id where c.id=$1 and c.machine_id=$2 and c.kind in ('deliver_input','go_input') and c.dispatch_attempt=$3 and i.state='accepted'").bind(cmd).bind(machine).bind(attempt(f.dispatch_attempt)?).fetch_optional(&mut *conn).await?;
                    if let Some((execution_id, conversation_id)) = target {
                        crate::runs::start_in_tx(
                            conn,
                            cmd,
                            &ExecutionRef {
                                execution_id,
                                conversation_id,
                                machine_id: machine,
                            },
                            Self::hub_time_for(registry, machine, f.machine_time_ms, now),
                            now,
                        )
                        .await
                        .map_err(pilot_error)?;
                    }
                }
                Body::RunFinished(f) => {
                    if let Some(run) =
                        owned_execution(conn, machine, parse_id(&f.execution_id)?, None).await?
                    {
                        let finished_at =
                            Self::hub_time_for(registry, machine, f.machine_time_ms, now);
                        // Поздняя точка доказывается только уже наблюдавшимся стартом хода:
                        // строку `runs`, созданную самим финалом по длительности, она не
                        // считает принятием. Проверка идёт до `finish_in_tx`.
                        let started_before_finish = match (
                            f.resolved_fork_cut.as_ref(),
                            Uuid::parse_str(&f.input_command_id),
                        ) {
                            (Some(_), Ok(command)) => {
                                sqlx::query_scalar(
                                    "select exists(select 1 from runs
                                  where input_command_id=$1 and execution_id=$2
                                    and finished_at is null)",
                                )
                                .bind(command)
                                .bind(run.execution_id)
                                .fetch_one(&mut *conn)
                                .await?
                            }
                            _ => false,
                        };
                        let finished = crate::runs::finish_classified_in_tx(
                            conn,
                            f,
                            &run,
                            finished_at,
                            now,
                            prices,
                        )
                        .await
                        .map_err(pilot_error)?;
                        // Первый завершённый ход может завести точку; повтор того же ввода
                        // может только пометить уже записанную строку недостоверной.
                        if f.resolved_fork_cut.is_some() {
                            record_late_fork_cut_in_tx(
                                &mut *conn,
                                machine,
                                execution,
                                &run,
                                f,
                                finished.is_some() && started_before_finish,
                            )
                            .await?;
                        }
                        // Продолжение после временной ошибки API: только новый конец хода.
                        // Очередь разговора пачка уже держит, других замков решение не берёт.
                        if let Some(failure) = finished {
                            if let Ok(turn_id) = Uuid::parse_str(&f.input_command_id) {
                                let owner_id: Option<Uuid> = sqlx::query_scalar(
                                    "select owner_id from conversations where id=$1",
                                )
                                .bind(run.conversation_id)
                                .fetch_optional(&mut *conn)
                                .await?;
                                if let Some(owner_id) = owner_id {
                                    match crate::quota_turns::authoritative_turn_in_tx(
                                        &mut *conn, owner_id, machine, turn_id,
                                    )
                                    .await?
                                    {
                                        crate::quota_turns::TurnAuthorityLookup::Valid(
                                            authority,
                                        ) => {
                                            let fact_execution =
                                                Uuid::parse_str(&f.execution_id).ok();
                                            if fact_execution == Some(authority.execution_id)
                                                && authority.conversation_id == run.conversation_id
                                            {
                                                let Some(prelocked) = prelocked_turns.get(&turn_id)
                                                else {
                                                    return Err(IngestError::Busy);
                                                };
                                                if prelocked.binding != authority.binding
                                                    || prelocked.execution_id
                                                        != authority.execution_id
                                                    || prelocked.conversation_harness
                                                        != authority.conversation_harness
                                                {
                                                    return Err(IngestError::Busy);
                                                }
                                                let completion =
                                                    crate::quota_turns::complete_turn_in_tx(
                                                        &mut *conn, owner_id, turn_id, now,
                                                    )
                                                    .await
                                                    .map_err(|error| {
                                                        match error {
                                                        crate::quota_turns::TurnAssignmentError::Db(
                                                            error,
                                                        ) => IngestError::from(error),
                                                        _ => IngestError::InvalidRecord,
                                                    }
                                                    })?;
                                                if completion.advanced_completion() {
                                                    *poll_demand = true;
                                                }
                                            }
                                        }
                                        crate::quota_turns::TurnAuthorityLookup::Invalid
                                        | crate::quota_turns::TurnAuthorityLookup::Absent => {}
                                    }
                                }
                            }
                            crate::session_tools::continuations::on_turn_end_in_tx(
                                conn,
                                run.conversation_id,
                                parse_id(&f.input_command_id)?,
                                f.end,
                                &failure,
                                finished_at,
                                now,
                            )
                            .await
                            .map_err(pilot_error)?;
                            // Третий одинаковый отказ подряд останавливает выдачу:
                            // следующий ввод получил бы тот же отказ.
                            crate::delivery::repeated_failure::on_turn_end_in_tx(
                                conn,
                                &run,
                                parse_id(&f.input_command_id)?,
                                f.end,
                                failure,
                                i64::try_from(f.machine_time_ms).unwrap_or(i64::MAX),
                                correlation,
                            )
                            .await
                            .map_err(pilot_error)?;
                        }
                        // Сжатие не переживает свой ход: граница пришла бы раньше итога,
                        // значит открытый эпизод оборван (прерывание без ошибки в итоге).
                        crate::compactions::close_open(
                            conn,
                            run.conversation_id,
                            run.execution_id,
                            correlation,
                        )
                        .await
                        .map_err(pilot_error)?;
                        // Итог хода — авторитетный расход для индикатора контекста.
                        return crate::compactions::note_turn_context(conn, &run, f, correlation)
                            .await
                            .map(|_| (ignored, None, false))
                            .map_err(pilot_error);
                    }
                }
                _ => {}
            }
            Ok((ignored, None, false))
        }
    }
}
fn pilot_error(error: sqlx::Error) -> IngestError {
    match error {
        sqlx::Error::Protocol(message)
            if message.as_str() == crate::limits::WEEKLY_ADVISORY_BUSY =>
        {
            IngestError::Busy
        }
        sqlx::Error::InvalidArgument(_) => IngestError::InvalidRecord,
        error => error.into(),
    }
}

fn bounded_text(value: &str, limit: usize) -> String {
    let mut value = blocks::without_nul(value).into_owned();
    if let Some((end, ch)) = value.char_indices().nth(limit - 1)
        && end + ch.len_utf8() < value.len()
    {
        value.truncate(end);
        value.push('…');
    }
    value
}

/// Сколько имён ключей неизвестного кадра хранит событие диагностики.
const MAX_DIAGNOSTIC_FIELD_NAMES: usize = 32;

/// Тело события `adapter_diagnostic`; `field_names` нет у старых воркеров и у пустого списка.
fn diagnostic_payload(fact: &AdapterDiagnostic) -> Value {
    let mut payload = json!({"kind": fact.kind, "event_type": fact.event_type});
    if !fact.field_names.is_empty() {
        payload["field_names"] = json!(fact.field_names);
    }
    payload
}

fn bounded_metadata(body: &Body) -> Cow<'_, Body> {
    let mut bounded = match body {
        Body::BlockStarted(_)
        | Body::BlockFinal(_)
        | Body::BlockIncomplete(_)
        | Body::PhaseChanged(_)
        | Body::JournalClosed(_)
        | Body::AdapterDiagnostic(_)
        | Body::ExecutionState(_)
        | Body::RunFinished(_)
        | Body::RequestOpened(_)
        | Body::RequestClosed(_)
        | Body::DecisionTransmissionStarted(_)
        | Body::DecisionApplied(_)
        | Body::DecisionNotApplied(_)
        | Body::DecisionUnconfirmed(_) => body.clone(),
        _ => return Cow::Borrowed(body),
    };
    match &mut bounded {
        Body::BlockStarted(f) => {
            f.agent = bounded_text(&f.agent, 128);
            f.model = bounded_text(&f.model, 128);
            f.tool_name = bounded_text(&f.tool_name, 128);
            f.summary = bounded_text(&f.summary, 1024);
            // Известна одна отметка; остальное не хранится и не рассылается.
            if f.approved_by != "cli_policy" {
                f.approved_by.clear();
            }
        }
        // Текст дельты и финала заменяется в blocks: сумма воркера покрывает оригинал.
        Body::BlockFinal(f) => {
            f.checksum = bounded_text(&f.checksum, 128);
            f.summary = bounded_text(&f.summary, 1024);
        }
        Body::BlockIncomplete(f) => f.reason = bounded_text(&f.reason, 1024),
        Body::JournalClosed(f) => f.reason = bounded_text(&f.reason, 1024),
        Body::PhaseChanged(f) => {
            f.phase = bounded_text(&f.phase, 128);
            f.tool_name = bounded_text(&f.tool_name, 128);
            f.summary = bounded_text(&f.summary, 1024);
        }
        Body::AdapterDiagnostic(f) => {
            f.kind = bounded_text(&f.kind, 128);
            f.event_type = bounded_text(&f.event_type, 128);
            f.field_names.truncate(MAX_DIAGNOSTIC_FIELD_NAMES);
            for name in &mut f.field_names {
                *name = bounded_text(name, 64);
            }
        }
        Body::ExecutionState(f) => {
            f.outcome = bounded_text(&f.outcome, 1024);
            blocks::replace_nul(&mut f.native_conversation_id);
            if let Some(git) = &mut f.interrupted_git {
                crate::runs::bound_git(git);
            }
        }
        Body::RunFinished(f) => {
            for usage in &mut f.usage {
                usage.agent = bounded_text(&usage.agent, 128);
                usage.model = bounded_text(&usage.model, 128);
            }
            if let Some(git) = &mut f.git {
                crate::runs::bound_git(git);
            }
        }
        Body::RequestOpened(f) => blocks::replace_nul(&mut f.request_id),
        Body::RequestClosed(f) => blocks::replace_nul(&mut f.request_id),
        Body::DecisionTransmissionStarted(f) => blocks::replace_nul(&mut f.request_id),
        Body::DecisionApplied(f) => blocks::replace_nul(&mut f.request_id),
        Body::DecisionNotApplied(f) => blocks::replace_nul(&mut f.request_id),
        Body::DecisionUnconfirmed(f) => blocks::replace_nul(&mut f.request_id),
        _ => unreachable!(),
    }
    Cow::Owned(bounded)
}

async fn require_active(
    conn: &mut PgConnection,
    machine_id: Uuid,
    credential: &[u8],
) -> Result<(), IngestError> {
    let active = sqlx::query("select machine_id from machine_credentials where machine_id = $1 and token_sha256 = $2 and revoked_at is null for share")
        .bind(machine_id).bind(credential).fetch_optional(conn).await?;
    if active.is_none() {
        return Err(IngestError::CredentialRevoked);
    }
    Ok(())
}

type CursorRow = (Uuid, String, i64, Option<Vec<u8>>);

fn checked_cursor(
    machine_id: Uuid,
    kind: JournalKind,
    rows: Vec<CursorRow>,
) -> Result<(u64, Option<Vec<u8>>), IngestError> {
    let mut committed = 0;
    let mut digest = None;
    for (owner, stored_kind, seq, last_digest) in rows {
        if owner != machine_id {
            return Err(IngestError::ForeignJournal);
        }
        if stored_kind != kind.as_str() {
            return Err(IngestError::JournalKindMismatch);
        }
        committed = u64::try_from(seq).map_err(|_| IngestError::Database)?;
        digest = last_digest;
    }
    Ok((committed, digest))
}

fn parse_id(value: &str) -> Result<Uuid, IngestError> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or(IngestError::InvalidRecord)
}

fn attempt(value: u32) -> Result<i32, IngestError> {
    i32::try_from(value).map_err(|_| IngestError::InvalidRecord)
}

#[derive(sqlx::FromRow)]
struct CommandTarget {
    kind: String,
    execution_id: Option<Uuid>,
    dispatch_attempt: i32,
    delivery_state: String,
}

async fn command(
    conn: &mut PgConnection,
    machine_id: Uuid,
    command_id: Uuid,
) -> Result<Option<CommandTarget>, IngestError> {
    Ok(sqlx::query_as("select kind, execution_id, dispatch_attempt, delivery_state from commands where id = $1 and machine_id = $2")
        .bind(command_id).bind(machine_id).fetch_optional(conn).await?)
}

async fn command_kind_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("select kind from commands where id=$1")
        .bind(command_id)
        .fetch_optional(&mut *conn)
        .await
}

async fn receipt(
    conn: &mut PgConnection,
    machine_id: Uuid,
    command_id: &str,
    dispatch_attempt: u32,
    receipt: InputReceipt,
    correlation_id: Uuid,
) -> Result<(), IngestError> {
    let command_id = parse_id(command_id)?;
    let dispatch_attempt = attempt(dispatch_attempt)?;
    if command(conn, machine_id, command_id).await?.is_some() {
        crate::delivery::receipts::apply_worker_input_receipt_in_tx(
            conn,
            command_id,
            dispatch_attempt,
            receipt,
            correlation_id,
        )
        .await?;
    }
    Ok(())
}

async fn native_sj_turn_authority(
    conn: &mut PgConnection,
    machine: Uuid,
    body: &Body,
) -> Result<
    Option<(
        Uuid,
        crate::go_native_approval::lifecycle::NativeInputAuthority,
    )>,
    sqlx::Error,
> {
    use crate::go_native_approval::lifecycle;
    if let Some(id) = native_compact::command_id(body) {
        return Ok(native_compact::authority(conn, machine, id)
            .await?
            .map(|authority| (id, authority)));
    }
    let Some(id) = lifecycle::native_input_sj_command_id(body) else {
        return Ok(None);
    };
    Ok(lifecycle::native_input_authority_in_tx(conn, machine, id)
        .await?
        .map(|authority| (id, authority)))
}

async fn apply_body(
    conn: &mut PgConnection,
    machine_id: Uuid,
    body: &Body,
    correlation_id: Uuid,
    current_epoch: Option<&str>,
    cj: Option<native_journal::Position<'_>>,
) -> Result<bool, IngestError> {
    match body {
        Body::CommandStored(fact) => {
            let command_id = parse_id(&fact.command_id)?;
            let dispatch_attempt = attempt(fact.dispatch_attempt)?;
            if let Some(target) = command(conn, machine_id, command_id).await? {
                if target.delivery_state == "native_reserved" {
                    i64::try_from(fact.machine_time_ms).map_err(|_| IngestError::InvalidRecord)?;
                    return Ok(!native_journal::receive(
                        conn,
                        machine_id,
                        command_id,
                        dispatch_attempt,
                        cj,
                        NativeReceipt::Stored,
                        correlation_id,
                    )
                    .await?);
                }
                if matches!(target.kind.as_str(), "deliver_input" | "go_input") {
                    timed_receipt(
                        conn,
                        machine_id,
                        &fact.command_id,
                        fact.dispatch_attempt,
                        InputReceipt::Stored,
                        fact.machine_time_ms,
                        correlation_id,
                    )
                    .await?;
                } else {
                    let machine_time = i64::try_from(fact.machine_time_ms)
                        .map_err(|_| IngestError::InvalidRecord)?;
                    lock_command_queue(conn, command_id).await?;
                    sqlx::query("update commands set delivery_state = 'stored_on_machine', stored_at = coalesce(stored_at, now()), machine_stored_at_ms = coalesce(machine_stored_at_ms, $3) where id = $1 and dispatch_attempt = $2 and delivery_state = 'pending'")
                        .bind(command_id).bind(dispatch_attempt).bind(machine_time).execute(&mut *conn).await?;
                    store_machine_time_in_tx(
                        conn,
                        command_id,
                        dispatch_attempt,
                        &InputReceipt::Stored,
                        machine_time,
                    )
                    .await?;
                }
            }
        }
        Body::CommandRejected(fact) => {
            let command_id = parse_id(&fact.command_id)?;
            let dispatch_attempt = attempt(fact.dispatch_attempt)?;
            reject_command(
                conn,
                machine_id,
                command_id,
                dispatch_attempt,
                &fact.reason,
                correlation_id,
                cj,
            )
            .await?;
        }
        Body::DispatchDeferred(fact) => {
            receipt(
                conn,
                machine_id,
                &fact.command_id,
                fact.dispatch_attempt,
                InputReceipt::DispatchDeferred {
                    reason: fact.reason.clone(),
                },
                correlation_id,
            )
            .await?
        }
        Body::TransmissionStarted(fact) => {
            timed_receipt(
                conn,
                machine_id,
                &fact.command_id,
                fact.dispatch_attempt,
                InputReceipt::TransmissionStarted,
                fact.machine_time_ms,
                correlation_id,
            )
            .await?;
            // Начался новый ход: подсказка к прошлому больше не к месту.
            let conversation: Option<Option<Uuid>> = sqlx::query_scalar(
                "select conversation_id from commands where id = $1 and machine_id = $2",
            )
            .bind(parse_id(&fact.command_id)?)
            .bind(machine_id)
            .fetch_optional(&mut *conn)
            .await?;
            if let Some(Some(conversation_id)) = conversation {
                crate::prompt_suggestions::clear_in_tx(conn, conversation_id, correlation_id)
                    .await?;
            }
        }
        Body::InputAccepted(fact) => {
            let applied = timed_receipt(
                conn,
                machine_id,
                &fact.command_id,
                fact.dispatch_attempt,
                InputReceipt::Accepted,
                fact.machine_time_ms,
                correlation_id,
            )
            .await?;
            // Точку храним только у действительно принятого ввода: отклонённая или
            // повтором отброшенная квитанция точку не заводит.
            if matches!(
                applied,
                Some(ApplyOutcome::Applied {
                    input_state: InputState::Accepted
                })
            ) {
                record_fork_cut_in_tx(conn, machine_id, fact).await?;
            }
        }
        Body::AcceptanceUnconfirmed(fact) => {
            receipt(
                conn,
                machine_id,
                &fact.command_id,
                fact.dispatch_attempt,
                InputReceipt::AcceptanceUndetermined,
                correlation_id,
            )
            .await?
        }
        Body::CancelWon(fact) => {
            receipt(
                conn,
                machine_id,
                &fact.command_id,
                fact.dispatch_attempt,
                InputReceipt::CancelWon,
                correlation_id,
            )
            .await?
        }
        Body::CancelLost(fact) => {
            receipt(
                conn,
                machine_id,
                &fact.command_id,
                fact.dispatch_attempt,
                InputReceipt::CancelLost,
                correlation_id,
            )
            .await?
        }
        Body::InputWithdrawn(fact) => {
            receipt(
                conn,
                machine_id,
                &fact.command_id,
                fact.dispatch_attempt,
                InputReceipt::Withdrawn,
                correlation_id,
            )
            .await?
        }
        Body::InputRejected(fact) => {
            receipt(
                conn,
                machine_id,
                &fact.command_id,
                fact.dispatch_attempt,
                InputReceipt::ExplicitRejection {
                    reason: fact.reason.clone(),
                },
                correlation_id,
            )
            .await?
        }
        Body::ExecutionState(fact) => {
            let execution_id = parse_id(&fact.execution_id)?;
            let generation =
                i64::try_from(fact.generation).map_err(|_| IngestError::InvalidRecord)?;
            let to = fact.state.parse().map_err(|_| IngestError::InvalidRecord)?;
            if let Some(run) =
                owned_execution(conn, machine_id, execution_id, Some(fact.generation)).await?
            {
                let outcome = (!fact.outcome.is_empty()).then_some(fact.outcome.as_str());
                apply_execution_fact(
                    conn,
                    execution_id,
                    to,
                    outcome,
                    correlation_id,
                    Some(machine_id),
                )
                .await?;
                // Терминальное исполнение больше не пишет `SJ`: его стоп исчерпан.
                if matches!(
                    to,
                    ExecutionState::Stopped | ExecutionState::Failed | ExecutionState::OwnerLost
                ) {
                    clear_execution_journal_stops(conn, machine_id, execution_id).await?;
                }
                let (state, stored_outcome): (String, Option<String>) =
                    sqlx::query_as("select state, outcome from executions where id = $1")
                        .bind(execution_id)
                        .fetch_one(&mut *conn)
                        .await?;
                let retired_native_input = if let Some(position) = cj
                    && matches!(
                        (to, outcome),
                        (ExecutionState::Failed, Some("supervisor_died"))
                            | (ExecutionState::Stopped, Some("machine_rebooted"))
                    ) {
                    native_terminal::release_in_tx(
                        conn,
                        &run,
                        generation,
                        Retirement::WorkerDrained {
                            cj: position.journal,
                        },
                        correlation_id,
                    )
                    .await?
                } else {
                    false
                };
                if state == to.as_str() {
                    if to == ExecutionState::Running {
                        sqlx::query("update executions set native_conversation_id = coalesce(nullif($2, ''), native_conversation_id) where id = $1")
                            .bind(execution_id).bind(&fact.native_conversation_id).execute(&mut *conn).await?;
                        // Настоящий путь запуска против домена памяти: при противоречии
                        // память разговора выключается, а запуск идёт дальше.
                        crate::memory::recheck_launch(
                            conn,
                            execution_id,
                            &fact.canonical_workdir,
                            &fact.canonical_source,
                            correlation_id,
                        )
                        .await?;
                        // Свежий форк после первого старта: копия начнёт историю заново,
                        // и лента говорит об этом тихой строкой.
                        if fact.fresh_fork {
                            let first: Option<bool> = sqlx::query_scalar(
                                "update executions set fresh_fork=true
                                  where id=$1 and not fresh_fork
                                  returning generation = 1",
                            )
                            .bind(execution_id)
                            .fetch_optional(&mut *conn)
                            .await?;
                            if first == Some(false) {
                                sqlx::query(
                                    "update conversations set side_fresh_at=clock_timestamp()
                                      where id=(select conversation_id from executions where id=$1)
                                        and side_of is not null",
                                )
                                .bind(execution_id)
                                .execute(&mut *conn)
                                .await?;
                            }
                        }
                    } else if matches!(
                        to,
                        ExecutionState::Stopped
                            | ExecutionState::Failed
                            | ExecutionState::OwnerLost
                    ) {
                        complete_unsuccessful_start(
                            conn,
                            execution_id,
                            machine_id,
                            stored_outcome.as_deref().unwrap_or("owner_lost"),
                        )
                        .await?;
                    }
                    // Окончательный отказ форка до передачи: ветка продолжается текстом.
                    // Обычно тот же отказ приходит и отказом команды, но супервизор пишет
                    // факт конца и закрывает журнал раньше, чем менеджер шлёт отказ, поэтому
                    // факт — единственный надёжный признак. Повтор ничего не меняет: путь
                    // ветки уже текстовый.
                    if to == ExecutionState::Failed
                        && stored_outcome.as_deref() == Some(executions::FORK_FAILED_OUTCOME)
                        && fork_failed_before_transmission(conn, execution_id).await?
                    {
                        let (conversation_id, owner_id): (Uuid, Uuid) = sqlx::query_as(
                            "select c.id,c.owner_id from executions e
                               join conversations c on c.id=e.conversation_id where e.id=$1",
                        )
                        .bind(execution_id)
                        .fetch_one(&mut *conn)
                        .await?;
                        if crate::branches::fallback_to_text_in_tx(
                            conn,
                            conversation_id,
                            correlation_id,
                        )
                        .await?
                        {
                            restart_branch_as_text(
                                conn,
                                conversation_id,
                                owner_id,
                                execution_id,
                                correlation_id,
                            )
                            .await?;
                        }
                    }
                    if matches!(to, ExecutionState::Stopped | ExecutionState::Failed) {
                        // Ход, оборванный смертью CLI, хаб уже закрыл этим переходом.
                        if let Some(git) = &fact.interrupted_git {
                            crate::runs::store_interrupted_git(conn, execution_id, git).await?;
                        }
                        sqlx::query("update commands set delivery_state = 'completed', completed_at = coalesce(completed_at, now()), result = case when kind in ('stop_execution', 'resolve_owner_lost') then jsonb_build_object('outcome', $3::text) else jsonb_build_object('status', 'superseded') end, last_status = case when kind = 'interrupt' then 'superseded' else last_status end where execution_id = $1 and machine_id = $2 and kind in ('stop_execution', 'interrupt', 'resolve_owner_lost') and delivery_state <> 'completed'")
                            .bind(execution_id).bind(machine_id).bind(&stored_outcome).execute(&mut *conn).await?;
                    }
                }
                // Последний факт SJ мог успеть завершить исполнение до гибели
                // супервизора. CJ в таком случае закрывает журнал без смены итога.
                let closing_outcome = if retired_native_input {
                    outcome
                } else if state == to.as_str()
                    && matches!(to, ExecutionState::Stopped | ExecutionState::Failed)
                {
                    stored_outcome
                        .as_deref()
                        .filter(|outcome| ends_without_supervisor(outcome))
                } else {
                    None
                };
                if let Some(outcome) = closing_outcome {
                    close_dead_journal(
                        conn,
                        machine_id,
                        execution_id,
                        fact.generation,
                        outcome,
                        correlation_id,
                    )
                    .await?;
                }
                if state == to.as_str()
                    && matches!(
                        to,
                        ExecutionState::Running
                            | ExecutionState::Stopped
                            | ExecutionState::Failed
                            | ExecutionState::OwnerLost
                    )
                {
                    emit_named_conversation_for_execution(conn, execution_id, correlation_id)
                        .await?;
                }
            }
        }
        Body::RunFinished(fact) => {
            let execution_id = parse_id(&fact.execution_id)?;
            let command_id = parse_id(&fact.input_command_id)?;
            if command(conn, machine_id, command_id).await?.is_some() {
                apply_run_finished_in_tx(conn, execution_id, command_id, correlation_id).await?;
            }
        }
        Body::InterruptStatus(fact) => {
            use canterlot_proto::worker::v1::InterruptState;
            let command_id = parse_id(&fact.command_id)?;
            let state =
                InterruptState::try_from(fact.state).map_err(|_| IngestError::InvalidRecord)?;
            let status = match state {
                InterruptState::SentToAgent => "sent_to_agent",
                InterruptState::Acknowledged => "acknowledged",
                InterruptState::Completed => "completed",
                InterruptState::NotApplicable => "not_applicable",
                InterruptState::Superseded => "superseded",
                InterruptState::RejectedStale => "rejected_stale",
                InterruptState::TurnMismatch => "turn_mismatch",
                InterruptState::GuardUnsupported => "guard_unsupported",
                InterruptState::Unspecified => return Err(IngestError::InvalidRecord),
            };
            // Очередь раньше строки команды: удаление разговора держит очередь и затем
            // удаляет команды, а обратный порядок (команда, потом очередь через
            // обратный вызов спасения) замкнул бы две транзакции друг на друга.
            lock_command_queue(conn, command_id).await?;
            if let Some(target) = command(conn, machine_id, command_id).await?
                && target.kind == "interrupt"
                && target.dispatch_attempt == attempt(fact.dispatch_attempt)?
            {
                let terminal = !matches!(
                    state,
                    InterruptState::SentToAgent | InterruptState::Acknowledged
                );
                sqlx::query("update commands set last_status = $2, delivery_state = case when $3 then 'completed' else delivery_state end, completed_at = case when $3 then coalesce(completed_at, now()) else completed_at end, result = case when $3 then jsonb_build_object('status', $2::text) else result end where id = $1")
                    .bind(command_id).bind(status).bind(terminal).execute(&mut *conn).await?;
                crate::rescue::on_interrupt_status_in_tx(
                    conn,
                    command_id,
                    status,
                    chrono::Utc::now(),
                    correlation_id,
                )
                .await?;
                if let Some(execution_id) = target.execution_id
                    && let Some(run) = owned_execution(conn, machine_id, execution_id, None).await?
                {
                    execution_event(
                        conn,
                        &run,
                        "interrupt_state_changed",
                        json!({"command_id": command_id, "status": status}),
                        correlation_id,
                    )
                    .await?;
                }
            }
        }
        Body::CompactionStatus(fact) => {
            use canterlot_proto::worker::v1::CompactionState;
            let command_id = parse_id(&fact.command_id)?;
            let state =
                CompactionState::try_from(fact.state).map_err(|_| IngestError::InvalidRecord)?;
            let status = match state {
                CompactionState::SentToAgent => "sent_to_agent",
                CompactionState::Completed => "completed",
                CompactionState::Failed => "failed",
                CompactionState::NotApplicable => "not_applicable",
                CompactionState::Superseded => "superseded",
                CompactionState::RejectedStale => "rejected_stale",
                CompactionState::Unspecified => return Err(IngestError::InvalidRecord),
            };
            let dispatch_attempt = attempt(fact.dispatch_attempt)?;
            let terminal = state != CompactionState::SentToAgent;
            // Как при запросе и захвате команды: сначала очередь, потом команда.
            lock_command_queue(conn, command_id).await?;
            let applied: Option<(Option<Uuid>, Option<Uuid>, Option<i64>)> = sqlx::query_as(
                "update commands set last_status = $4,
                    delivery_state = case when $5 then 'completed' else delivery_state end,
                    completed_at = case when $5 then coalesce(completed_at, now()) else completed_at end,
                    result = case when $5 then jsonb_build_object('status', $4::text) else result end
                 where id = $1 and machine_id = $2 and dispatch_attempt = $3
                    and kind = 'compact_session' and delivery_state <> 'completed'
                 returning conversation_id, execution_id, execution_generation",
            )
            .bind(command_id)
            .bind(machine_id)
            .bind(dispatch_attempt)
            .bind(status)
            .bind(terminal)
            .fetch_optional(&mut *conn)
            .await?;
            // Итог команды сохраняется и после смены исполнения. Очередь меняется,
            // только если это первый итог команды и её поколение ещё живо.
            if terminal
                && let Some((Some(conversation_id), Some(execution_id), Some(generation))) = applied
                && let Some(run) = owned_execution(conn, machine_id, execution_id, None).await?
                && run.conversation_id == conversation_id
            {
                crate::delivery::control::on_compaction_done_in_tx(
                    conn,
                    &run,
                    generation,
                    state == CompactionState::Completed,
                    correlation_id,
                )
                .await?;
            }
        }
        Body::AdapterDiagnostic(fact) => {
            let execution_id = parse_id(&fact.execution_id)?;
            if let Some(run) = owned_execution(conn, machine_id, execution_id, None).await? {
                execution_event(
                    conn,
                    &run,
                    "adapter_diagnostic",
                    diagnostic_payload(fact),
                    correlation_id,
                )
                .await?;
            }
        }
        Body::RequestOpened(_)
        | Body::RequestClosed(_)
        | Body::DecisionTransmissionStarted(_)
        | Body::DecisionApplied(_)
        | Body::DecisionNotApplied(_)
        | Body::DecisionUnconfirmed(_)
        | Body::LimitObserved(_)
        | Body::LimitReached(_)
        | Body::ProviderCredential(_)
        | Body::AttachmentReady(_)
        | Body::AttachmentFailed(_)
        | Body::JournalClosed(_)
        | Body::BlockStarted(_)
        | Body::BlockDelta(_)
        | Body::BlockFinal(_)
        | Body::BlockIncomplete(_)
        | Body::BlockMedia(_)
        | Body::BlockFile(_)
        | Body::PhaseChanged(_)
        | Body::JournalOpened(_)
        | Body::WithdrawRefused(_)
        | Body::TodoUpdated(_)
        | Body::BackgroundWorkChanged(_)
        | Body::CompactionEvent(_)
        | Body::ContextProgress(_)
        | Body::PromptSuggested(_)
        | Body::GoalChanged(_)
        | Body::SessionStuck(_) => return Err(IngestError::InvalidRecord),
        Body::SecretDelivered(fact) => {
            crate::secrets::apply_delivered_in_tx(
                conn,
                machine_id,
                fact,
                correlation_id,
                current_epoch,
            )
            .await?;
        }
        Body::SecretFailed(fact) => {
            crate::secrets::apply_failed_in_tx(conn, machine_id, fact, correlation_id).await?;
        }
        Body::SecretRemoved(fact) => {
            crate::secrets::apply_removed_in_tx(conn, machine_id, fact, correlation_id).await?;
        }
        Body::SecretRemoveFailed(fact) => {
            crate::secrets::apply_remove_failed_in_tx(conn, machine_id, fact, correlation_id)
                .await?;
        }
        Body::ConversationForgotten(fact) => {
            crate::forget::apply_forgotten_in_tx(
                conn,
                machine_id,
                parse_id(&fact.command_id)?,
                attempt(fact.dispatch_attempt)?,
                &fact.outcome,
                fact.removed,
                fact.skipped,
            )
            .await?;
        }
        Body::WorktreeRemoved(fact) => {
            use crate::session_tools::accept::{Removal, apply_removal_in_tx};
            let removal = match fact.outcome.as_str() {
                "removed" => Removal::Removed {
                    branch_kept: fact.branch_kept,
                },
                "dirty" => Removal::Dirty,
                "failed" => Removal::Failed,
                _ => return Err(IngestError::InvalidRecord),
            };
            return Ok(apply_removal_in_tx(
                conn,
                machine_id,
                parse_id(&fact.command_id)?,
                attempt(fact.dispatch_attempt)?,
                removal,
                &fact.detail,
                correlation_id,
            )
            .await?);
        }
        // Факты задач на месте (`jobs_inplace_v1`): переходы применяются только вперёд,
        // итог терминальной строки только записывается (`inplace_jobs::facts`).
        Body::JobDispatched(fact) => {
            crate::inplace_jobs::facts::apply_dispatched(conn, machine_id, fact, correlation_id)
                .await?;
        }
        Body::JobWaitingLease(fact) => {
            crate::inplace_jobs::facts::apply_waiting_lease(conn, machine_id, fact, correlation_id)
                .await?;
        }
        Body::JobStarted(fact) => {
            crate::inplace_jobs::facts::apply_started(conn, machine_id, fact, correlation_id)
                .await?;
        }
        Body::JobFinished(fact) => {
            crate::inplace_jobs::facts::apply_finished(conn, machine_id, fact, correlation_id)
                .await?;
        }
        // Факты несущей (`runners_v1`): принимаются только от несущей задачи.
        Body::SourceStaged(fact) => {
            crate::inplace_jobs::carrier::apply_source_staged(
                conn,
                machine_id,
                fact,
                correlation_id,
            )
            .await?;
        }
        Body::SourceStageFailed(fact) => {
            crate::inplace_jobs::carrier::apply_stage_failed(
                conn,
                machine_id,
                fact,
                correlation_id,
            )
            .await?;
        }
        Body::OutputsCollected(fact) => {
            crate::inplace_jobs::carrier::apply_outputs_collected(
                conn,
                machine_id,
                fact,
                correlation_id,
            )
            .await?;
        }
        Body::OutputsCollectFailed(fact) => {
            crate::inplace_jobs::carrier::apply_collect_failed(
                conn,
                machine_id,
                fact,
                correlation_id,
            )
            .await?;
        }
        Body::SourceCleaned(fact) => {
            crate::inplace_jobs::carrier::apply_source_cleaned(
                conn,
                machine_id,
                fact,
                correlation_id,
            )
            .await?;
        }
        // Сбой скрипта подготовки: окно ещё не `ready`, воркер не запустится. Строка
        // получает хвост вывода, окно уходит на снос причиной `prepare_failed`, владельцу
        // идёт пуш, а предлагавшему агенту — заметка с кодом и хвостом. Факт принимается
        // только от несущей этого окна. Повтор факта ничего не меняет: окно уже `deleting`.
        Body::RunnerPrepareFailed(fact) => {
            crate::cloud::windows::apply_prepare_failed_in_tx(
                conn,
                parse_id(&fact.window_id)?,
                machine_id,
                parse_id(&fact.machine_id)?,
                fact.exit_code,
                &fact.output_tail,
                chrono::Utc::now(),
            )
            .await?;
        }
        Body::McpServersChanged(_) => {}
    }
    Ok(false)
}

/// Точка разреза родной сессии для «Ветки отсюда». Принимается только от принятой обычной
/// доставки, привязанной к тому же исполнению, харнессу и родной сессии: влитый ввод точки
/// не несёт, а неоднозначную точку хаб не хранит — ветка от неё будет текстовой.
pub async fn record_fork_cut_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    fact: &canterlot_proto::worker::v1::InputAccepted,
) -> Result<(), IngestError> {
    let Some(cut) = &fact.fork_cut else {
        return Ok(());
    };
    if cut.native_session_id.is_empty() || cut.cut.is_empty() {
        return Ok(());
    }
    // Pi и OpenCode принимают точку только поздним каналом из проверенного финала:
    // ранняя квитанция не должна обойти его проверки.
    if matches!(cut.harness.as_str(), "pi" | "opencode") {
        return Ok(());
    }
    // Испорченный идентификатор исполнения — не повод отклонять уже принятую квитанцию:
    // точки просто не будет, ветка останется текстовой.
    let Ok(execution_id) = parse_id(&cut.execution_id) else {
        return Ok(());
    };
    let command_id = parse_id(&fact.command_id)?;
    let dispatch_attempt = attempt(fact.dispatch_attempt)?;
    let target: Option<(Uuid, Uuid, String, Option<String>)> = sqlx::query_as(
        "select c.conversation_id,c.execution_id,cv.harness,e.native_conversation_id
           from commands c
           join conversations cv on cv.id=c.conversation_id
           join executions e on e.id=c.execution_id
          where c.id=$1 and c.machine_id=$2 and c.kind in ('deliver_input','go_input')
            and c.dispatch_attempt=$3 and c.execution_id=$4",
    )
    .bind(command_id)
    .bind(machine_id)
    .bind(dispatch_attempt)
    .bind(execution_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((conversation_id, accepting_execution, harness, native)) = target else {
        return Ok(());
    };
    if harness != cut.harness {
        return Ok(());
    }
    // Точка принадлежит родной сессии исполнения, которое приняло ввод: чужая сессия или
    // ещё не отчёванный старт точки не дают.
    if native.as_deref() != Some(cut.native_session_id.as_str()) {
        return Ok(());
    }
    sqlx::query(
        "insert into input_fork_cuts
           (input_id,command_id,execution_id,harness,native_session_id,cut)
         select i.id,$1,$2,$3,$4,$5 from inputs i
          where i.command_id=$1 and i.conversation_id=$6 and i.state='accepted'
         on conflict (input_id) do nothing",
    )
    .bind(command_id)
    .bind(accepting_execution)
    .bind(&cut.harness)
    .bind(&cut.native_session_id)
    .bind(&cut.cut)
    .bind(conversation_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Идентификатор точки не подрезается: NUL, пустое или переросшее предел значение
/// означает отсутствие привязки, а не испорченную запись.
fn valid_cut_text(cut: &ForkCut) -> bool {
    let valid = |value: &str| !value.is_empty() && value.len() <= 1024 && !value.contains('\0');
    valid(&cut.execution_id) && valid(&cut.native_session_id) && valid(&cut.cut)
}

/// Поздняя привязка точки к принятому вводу. Её приносит конец того же SJ-хода: адаптер
/// узнаёт родную точку только к финалу. Полная проверка доказательства отделена от
/// `finished_newly`: строку заводит только первый завершённый ход, старт которого уже
/// наблюдался, а повтор того же ввода может лишь пометить существующую строку Pi/OpenCode
/// недостоверной. Повтор никогда не вставляет строку, не меняет её идентичность и не
/// выдаёт новое доверие.
pub(crate) async fn record_late_fork_cut_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    journal_execution: Option<Uuid>,
    run: &ExecutionRef,
    fact: &RunFinished,
    insert_allowed: bool,
) -> Result<(), IngestError> {
    let Some(resolved) = fact.resolved_fork_cut.as_ref() else {
        return Ok(());
    };
    let Some(cut) = resolved.cut.as_ref() else {
        return Ok(());
    };
    if fact.adopted {
        return Ok(());
    }
    if RunEnd::try_from(fact.end).ok() != Some(RunEnd::Completed) {
        return Ok(());
    }
    // Только SJ: идентификатор журнала, внешний RunFinished и вложенная точка — одно
    // исполнение. Ни строка клиента, ни проза здесь не доказательство.
    if journal_execution != Some(run.execution_id)
        || parse_id(&fact.execution_id).ok() != Some(run.execution_id)
        || parse_id(&cut.execution_id).ok() != Some(run.execution_id)
    {
        return Ok(());
    }
    // Отправителей пока нет; приём ограничен харнессами, для которых готовится запуск.
    if !matches!(cut.harness.as_str(), "pi" | "opencode") {
        return Ok(());
    }
    let Ok(dispatch_attempt) = i32::try_from(resolved.dispatch_attempt) else {
        return Ok(());
    };
    if dispatch_attempt <= 0 || !valid_cut_text(cut) {
        return Ok(());
    }
    let Ok(command_id) = parse_id(&fact.input_command_id) else {
        return Ok(());
    };
    let target: Option<(Uuid, String, Option<String>)> = sqlx::query_as(
        "select i.id,cv.harness,e.native_conversation_id
           from commands c
           join inputs i on i.command_id=c.id
           join executions e on e.id=c.execution_id
           join conversations cv on cv.id=c.conversation_id
          where c.id=$1 and c.machine_id=$2 and c.kind in ('deliver_input','go_input')
            and c.conversation_id=$3 and c.execution_id=$4
            and i.conversation_id=$3 and i.owner_id=cv.owner_id and i.state='accepted'
            and c.dispatch_attempt=$5 and c.delivery_state='completed'
            and c.last_status='accepted'
            and coalesce(c.result->>'superseded','')=''
            -- Выдача заполняет поколение команды; отсутствие поколения не доказывает
            -- то же поколение, даже если у исполнения оно есть.
            and c.execution_generation=e.generation
            and e.retired_reason is null
            and not exists(select 1 from conversation_rewinds r
                            where r.conversation_id=e.conversation_id and r.state<>'undone'
                              and r.fence_generation>=e.generation)",
    )
    .bind(command_id)
    .bind(machine_id)
    .bind(run.conversation_id)
    .bind(run.execution_id)
    .bind(dispatch_attempt)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((input_id, harness, native)) = target else {
        return Ok(());
    };
    if harness != cut.harness || native.as_deref() != Some(cut.native_session_id.as_str()) {
        return Ok(());
    }
    if insert_allowed {
        let inserted = sqlx::query(
            "insert into input_fork_cuts
               (input_id,command_id,execution_id,harness,native_session_id,cut)
             values($1,$2,$3,$4,$5,$6)
             on conflict (input_id) do nothing",
        )
        .bind(input_id)
        .bind(command_id)
        .bind(run.execution_id)
        .bind(&cut.harness)
        .bind(&cut.native_session_id)
        .bind(&cut.cut)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if inserted > 0 {
            return Ok(());
        }
    }
    // Повтор может только испортить уже записанную точку того же ввода и исполнения.
    // Чужая строка, старый Claude/Codex и несовпавшая идентичность не трогаются.
    sqlx::query(
        "update input_fork_cuts
            set conflicted = true
          where input_id=$1 and command_id=$2 and execution_id=$3
            and harness in ('pi','opencode')
            and (harness is distinct from $4
                 or native_session_id is distinct from $5
                 or cut is distinct from $6)
            and not conflicted",
    )
    .bind(input_id)
    .bind(command_id)
    .bind(run.execution_id)
    .bind(&cut.harness)
    .bind(&cut.native_session_id)
    .bind(&cut.cut)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Отказ машины принять команду: тот же итог, пришёл ли он записью журнала
/// или хаб сам не может отправить команду этому сеансу.
pub async fn apply_command_rejected_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    command_id: Uuid,
    dispatch_attempt: i32,
    reason: &str,
    correlation_id: Uuid,
) -> Result<(), IngestError> {
    reject_command(
        conn,
        machine_id,
        command_id,
        dispatch_attempt,
        reason,
        correlation_id,
        None,
    )
    .await
}

async fn reject_command(
    conn: &mut PgConnection,
    machine_id: Uuid,
    command_id: Uuid,
    dispatch_attempt: i32,
    reason: &str,
    correlation_id: Uuid,
    cj: Option<native_journal::Position<'_>>,
) -> Result<(), IngestError> {
    let Some(target) = command(conn, machine_id, command_id).await? else {
        return Ok(());
    };
    if target.delivery_state == "native_reserved" {
        native_journal::receive(
            conn,
            machine_id,
            command_id,
            dispatch_attempt,
            cj,
            NativeReceipt::Rejected,
            correlation_id,
        )
        .await?;
        return Ok(());
    }
    if matches!(target.kind.as_str(), "deliver_input" | "go_input") {
        apply_input_receipt_in_tx(
            conn,
            command_id,
            dispatch_attempt,
            InputReceipt::RejectedBeforeTransmission {
                reason: reason.to_owned(),
            },
            correlation_id,
        )
        .await?;
    } else if matches!(target.kind.as_str(), "start_execution" | "go_start") {
        reject_start(
            conn,
            machine_id,
            command_id,
            dispatch_attempt,
            reason,
            correlation_id,
        )
        .await?;
    } else if target.kind == "deliver_decision" {
        crate::requests::fail_decision_command_in_tx(
            conn,
            command_id,
            dispatch_attempt,
            reason,
            correlation_id,
        )
        .await?;
    } else if target.kind == "remove_worktree" {
        // Отказ воркера не должен оставить копию в `removing` навсегда.
        crate::session_tools::accept::apply_removal_in_tx(
            conn,
            machine_id,
            command_id,
            dispatch_attempt,
            crate::session_tools::accept::Removal::Failed,
            "rejected",
            correlation_id,
        )
        .await?;
    } else if target.kind == "start_inplace_job" || target.kind == "cancel_inplace_job" {
        crate::inplace_jobs::facts::apply_command_rejected(
            conn,
            machine_id,
            command_id,
            &target.kind,
            reason,
            correlation_id,
        )
        .await?;
        complete_rejected(conn, command_id, dispatch_attempt, reason).await?;
    } else if matches!(
        target.kind.as_str(),
        "stage_source" | "collect_outputs" | "cleanup_source" | "owner_job_finished"
    ) {
        crate::inplace_jobs::carrier::apply_command_rejected(
            conn,
            machine_id,
            command_id,
            &target.kind,
            reason,
            correlation_id,
        )
        .await?;
        complete_rejected(conn, command_id, dispatch_attempt, reason).await?;
    } else if target.kind == "revoke_secret" {
        crate::secrets::on_revoke_rejected_in_tx(
            conn,
            machine_id,
            command_id,
            dispatch_attempt,
            reason,
            correlation_id,
        )
        .await?;
    } else if matches!(target.kind.as_str(), "steer_input" | "go_steer") {
        // Отказ вливания оставляет ввод в очереди; причину видит владелец.
        apply_input_receipt_in_tx(
            conn,
            command_id,
            dispatch_attempt,
            InputReceipt::ExplicitRejection {
                reason: reason.to_owned(),
            },
            correlation_id,
        )
        .await?;
        complete_rejected(conn, command_id, dispatch_attempt, reason).await?;
    } else {
        lock_command_queue(conn, command_id).await?;
        complete_rejected(conn, command_id, dispatch_attempt, reason).await?;
    }

    Ok(())
}

async fn reject_start(
    conn: &mut PgConnection,
    machine_id: Uuid,
    command_id: Uuid,
    dispatch_attempt: i32,
    reason: &str,
    correlation_id: Uuid,
) -> Result<(), IngestError> {
    lock_command_queue(conn, command_id).await?;
    let Some(target) = command(conn, machine_id, command_id).await? else {
        return Ok(());
    };
    if target.delivery_state == "completed" || target.dispatch_attempt != dispatch_attempt {
        return Ok(());
    }
    // Нативный форк не создался до передачи: ветка повторяется текстом. Решение и рецепт
    // уже не годятся, первый ввод ещё не уходил, поэтому новый старт безопасен. Любой сбой
    // после возможной передачи сюда не попадает: ввод уже передаётся или принят. Потеря
    // возможности соединения — тот же окончательный отказ до передачи: старое исполнение
    // закрывается, а ветка поднимается заново уже текстом.
    let fork_refused = matches!(
        reason,
        executions::FORK_FAILED_OUTCOME | "capability_missing"
    );
    if fork_refused
        && let Some(execution_id) = target.execution_id
        && fork_failed_before_transmission(conn, execution_id).await?
    {
        let (conversation_id, owner_id): (Uuid, Uuid) =
            sqlx::query_as("select c.id,c.owner_id from executions e join conversations c on c.id=e.conversation_id where e.id=$1")
                .bind(execution_id)
                .fetch_one(&mut *conn)
                .await?;
        // Удалённый разговор не принимает заметку: тогда это обычный отказ старта.
        if crate::branches::fallback_to_text_in_tx(conn, conversation_id, correlation_id).await? {
            apply_execution_fact(
                conn,
                execution_id,
                ExecutionState::Failed,
                Some(executions::FORK_FAILED_OUTCOME),
                correlation_id,
                None,
            )
            .await?;
            complete_rejected(conn, command_id, dispatch_attempt, reason).await?;
            restart_branch_as_text(
                conn,
                conversation_id,
                owner_id,
                execution_id,
                correlation_id,
            )
            .await?;
            return Ok(());
        }
    }
    if let Some(execution_id) = target.execution_id {
        apply_execution_fact(
            conn,
            execution_id,
            ExecutionState::Failed,
            Some(executions::start_rejected_outcome(reason)),
            correlation_id,
            None,
        )
        .await?;
        // Копия не создавалась: принимать её как готовую и слать уборку нечего.
        if reason == "worktree_not_git" {
            mark_worktree_never_created(conn, execution_id, correlation_id).await?;
        }
    }
    let rejected = complete_rejected(conn, command_id, dispatch_attempt, reason).await;
    rejected?;
    if let Some(execution_id) = target.execution_id {
        emit_named_conversation_for_execution(conn, execution_id, correlation_id).await?;
    }
    Ok(())
}

/// Нативная ветка, чей старт ещё не мог ничего передать: ни один ввод исполнения не
/// передаётся и не принят, а исполнение действительно создавалось с рецептом форка.
/// Ветка без рецепта (пробуждение уже принятого ребёнка) сюда не попадает.
async fn fork_failed_before_transmission(
    conn: &mut PgConnection,
    execution_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from conversation_branches b
                        join executions e on e.conversation_id=b.conversation_id
                       where e.id=$1 and b.start_path='native'
                         and e.fork_recipe is not null)
            and not exists(select 1 from inputs i
                             join commands c on c.id=i.command_id
                            where c.execution_id=$1
                              and i.state in ('transmitting','accepted','acceptance_unconfirmed'))",
    )
    .bind(execution_id)
    .fetch_one(conn)
    .await
}

/// Поднять текстовую ветку после окончательного отказа форка до передачи. Занятая пара
/// откладывает запуск, отказ запуска оставляет ввод в очереди: владелец увидит причину в ленте.
async fn restart_branch_as_text(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    owner_id: Uuid,
    execution_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), IngestError> {
    match executions::start_held_in_tx(conn, owner_id, conversation_id, correlation_id).await {
        Ok(_) | Err(executions::ExecutionError::AlreadyLive { .. }) => {}
        Err(executions::ExecutionError::ProviderBusy) => {
            sqlx::query("update executions set restart_due=true where id=$1")
                .bind(execution_id)
                .execute(&mut *conn)
                .await?;
        }
        Err(executions::ExecutionError::Db(_)) => {
            return Err(IngestError::Database);
        }
        Err(refused) => tracing::warn!(
            conversation_id = %conversation_id,
            reason = %refused,
            "branch text fallback refused"
        ),
    }
    Ok(())
}

/// Исходный каталог не git: рабочая копия не появилась, но приём должен её пропустить.
async fn mark_worktree_never_created(
    conn: &mut PgConnection,
    execution_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), IngestError> {
    let row: Option<(Uuid, Uuid)> = sqlx::query_as(
        "select c.id,c.owner_id from executions e join conversations c on c.id=e.conversation_id
         where e.id=$1",
    )
    .bind(execution_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((conversation_id, owner_id)) = row else {
        return Ok(());
    };
    let changed = sqlx::query(
        "update conversations set
           worktree=worktree||jsonb_build_object(
             'state','removed','detail','worktree_not_git','branch_kept',false),
           updated_at=clock_timestamp()
         where id=$1 and worktree is not null and worktree->>'state'='active'",
    )
    .bind(conversation_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if changed > 0 {
        crate::conversations::emit_attributes(conn, owner_id, conversation_id, correlation_id)
            .await?;
    }
    Ok(())
}

/// Очередь блокируется раньше строки команды: тот же порядок, что у квитанций,
/// диспетчера, захвата outbox и правки.
async fn lock_command_queue(conn: &mut PgConnection, command_id: Uuid) -> Result<(), IngestError> {
    sqlx::query(
        "select q.conversation_id from queue_state q join commands c on c.conversation_id = q.conversation_id where c.id = $1 for update of q",
    )
    .bind(command_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(())
}

async fn complete_rejected(
    conn: &mut PgConnection,
    command_id: Uuid,
    dispatch_attempt: i32,
    reason: &str,
) -> Result<(), IngestError> {
    sqlx::query("update commands set delivery_state = 'completed', completed_at = coalesce(completed_at, now()), result = $3 where id = $1 and dispatch_attempt = $2 and delivery_state <> 'completed'")
        .bind(command_id).bind(dispatch_attempt).bind(json!({"rejected": sanitize_reason(reason)})).execute(&mut *conn).await?;
    Ok(())
}

async fn emit_named_conversation_for_execution(
    conn: &mut PgConnection,
    execution_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), IngestError> {
    if let Some((conversation_id, owner_id)) = sqlx::query_as::<_, (Uuid, Uuid)>(
        "select c.id, c.owner_id from conversations c
           join go_chat_bindings b on b.conversation_id=c.id
          where c.id=(select conversation_id from executions where id=$1)",
    )
    .bind(execution_id)
    .fetch_optional(&mut *conn)
    .await?
    {
        crate::conversations::emit_attributes(conn, owner_id, conversation_id, correlation_id)
            .await?;
    }
    Ok(())
}

async fn apply_execution_fact(
    conn: &mut PgConnection,
    execution_id: Uuid,
    to: ExecutionState,
    outcome: Option<&str>,
    correlation_id: Uuid,
    start_receipt_machine: Option<Uuid>,
) -> Result<(), IngestError> {
    let current: Option<(Uuid, String, i64)> =
        sqlx::query_as("select conversation_id, state, generation from executions where id = $1")
            .bind(execution_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((conversation_id, state, generation)) = current else {
        return Ok(());
    };
    if state == to.as_str() {
        return Ok(());
    }
    let wakes_input = to == ExecutionState::Stopped
        && match outcome {
            // Перезагрузка и выключение машины, как и усыпление, не ждут владельца:
            // отложенный ввод поднимает сессию сам. Старт, пришедший на выключающуюся
            // машину, воркер придерживает до следующей загрузки.
            Some("machine_rebooted" | "machine_shutdown") => true,
            _ => sqlx::query_scalar::<_, bool>(
                "select hibernate_requested from executions where id=$1",
            )
            .bind(execution_id)
            .fetch_optional(&mut *conn)
            .await?
            .unwrap_or(false),
        };
    let transition = if let Some(machine_id) = start_receipt_machine
        && to == ExecutionState::Running
        && outcome != Some(canterlot_proto::OWNER_RECLAIMED)
    {
        executions::set_state_in_tx_with_start_receipt(
            conn,
            execution_id,
            to,
            outcome,
            correlation_id,
            machine_id,
        )
        .await
    } else {
        executions::set_state_in_tx(conn, execution_id, to, outcome, correlation_id).await
    };
    match transition {
        Ok(()) => {
            if wakes_input {
                crate::hibernate::wake_in_tx(conn, conversation_id, correlation_id).await?;
            }
            Ok(())
        }
        Err(ExecutionError::InvalidTransition { from, to }) => {
            events::append(
                conn,
                NewEvent {
                    scope: Scope::Conversation {
                        id: conversation_id,
                    },
                    kind: "execution_fact_rejected",
                    conversation_id: Some(conversation_id),
                    execution_id: Some(execution_id),
                    payload: json!({"from": from, "to": to, "generation": generation}),
                    correlation_id,
                },
            )
            .await?;
            Ok(())
        }
        Err(ExecutionError::Db(sqlx::Error::RowNotFound)) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

impl Ingest {
    /// Поток данных общий для всех сессий машины, поэтому запись, которую хаб не примет и при
    /// повторе, держала бы их все. Курсор проходит мимо неё, отказ виден в диагностике, а само
    /// исполнение останавливается: без записи его состояние уже нельзя считать верным.
    /// `false`, если приписать сбой некому: тогда пакет отвергается как раньше.
    async fn contain_refused_record(
        &self,
        machine_id: Uuid,
        credential: &[u8],
        batch: &JournalRecords,
        seq: u64,
        error: &IngestError,
    ) -> Result<bool, IngestError> {
        let journal_id = parse_id(&batch.journal_id)?;
        let Some(record) = batch.records.iter().find(|record| record.seq == seq) else {
            return Ok(false);
        };
        let digest = record
            .body
            .as_ref()
            .map(|body| Sha256::digest(body.encode_to_vec()).to_vec());
        let record = record.clone();
        let screened = self.journal_screen(machine_id, journal_id).await?;
        let committed = i64::try_from(seq).map_err(|_| IngestError::InvalidRecord)?;
        let credential = credential.to_owned();
        let event_type = format!("{error} seq={seq}");
        let contained = crate::db::in_tx::<bool, IngestError, _>(&self.pool, move |conn| {
            Box::pin(async move {
                require_active(&mut *conn, machine_id, &credential).await?;
                let cursor: Option<(Option<Uuid>, i64)> = sqlx::query_as(
                    "select execution_id, committed_seq from journal_cursors
                     where journal_id = $1 and machine_id = $2 and kind = 'sj' for update",
                )
                .bind(journal_id)
                .bind(machine_id)
                .fetch_optional(&mut *conn)
                .await?;
                let Some((Some(execution), previous)) = cursor else {
                    return Ok(false);
                };
                if previous != committed - 1 {
                    return Ok(false);
                }
                let Some(run) = owned_execution(&mut *conn, machine_id, execution, None).await?
                else {
                    return Ok(false);
                };
                let correlation_id = Uuid::now_v7();
                crate::delivery::control::stop_after_refused_record_in_tx(
                    &mut *conn,
                    run.conversation_id,
                    run.execution_id,
                    correlation_id,
                )
                .await?;
                applied_history::advance(conn, screened, committed, digest.as_deref()).await?;
                execution_event(
                    &mut *conn,
                    &run,
                    "adapter_diagnostic",
                    json!({"kind": "journal_record_rejected", "event_type": event_type}),
                    correlation_id,
                )
                .await?;
                applied_history::screen(conn, screened, &record, None, Some(execution)).await?;
                Ok(true)
            })
        })
        .await?;
        if contained {
            self.ignored.fetch_add(1, Ordering::Relaxed);
            tracing::error!(kind = "journal_record_rejected", machine_id = %machine_id,
                journal_id = %journal_id, seq, error = %error, "journal record refused");
        }
        Ok(contained)
    }

    /// Стоп журнала выглядит снаружи как пропавшая машина, поэтому он один раз записывается
    /// и показывается владельцу. Запись остаётся неподтверждённой и не пропускается.
    async fn note_journal_stop(
        &self,
        machine_id: Uuid,
        kind: JournalKind,
        batch: &JournalRecords,
        seq: u64,
        error: &IngestError,
    ) -> Result<(), IngestError> {
        let journal_id = parse_id(&batch.journal_id)?;
        let stored_seq = i64::try_from(seq).map_err(|_| IngestError::InvalidRecord)?;
        let reason = error.to_string();
        let event_type = format!("{reason} seq={seq}");
        let noted = crate::db::in_tx::<bool, IngestError, _>(&self.pool, move |conn| {
            Box::pin(async move {
                // Отдельная транзакция стопа уже отпустила курсор и очередь.
                // Сериализуем и вставку, и обновление с выдачей.
                native_journal::lock_stop_publication(conn, journal_id).await?;
                if !store_journal_stop(conn, machine_id, journal_id, kind, stored_seq, &reason)
                    .await?
                {
                    return Ok(false);
                }
                if let Some(run) = journal_stop_execution(conn, machine_id, journal_id).await? {
                    emit_journal_stop_diagnostic(conn, &run, &event_type).await?;
                }
                emit_journal_stops(&mut *conn, machine_id, Uuid::now_v7()).await?;
                Ok(true)
            })
        })
        .await?;
        if noted {
            tracing::error!(kind = "journal_stopped", machine_id = %machine_id,
                journal_id = %journal_id, journal_kind = kind.as_str(), seq, error = %error,
                "journal ingestion stopped until hub or worker is updated");
        }
        Ok(())
    }

    async fn clear_journal_stop(
        &self,
        machine_id: Uuid,
        journal_id: &str,
        up_to_seq: u64,
    ) -> Result<(), IngestError> {
        let journal_id = parse_id(journal_id)?;
        let up_to_seq = i64::try_from(up_to_seq).map_err(|_| IngestError::InvalidRecord)?;
        // Поздний пакет может пройти место стопа, но не восстановить хранилище.
        // Причину проверяем в самом DELETE на случай одновременной сверки.
        let cleared = sqlx::query(
            "delete from journal_stops
             where journal_id = $1 and seq <= $2 and machine_id = $3 and reason <> $4",
        )
        .bind(journal_id)
        .bind(up_to_seq)
        .bind(machine_id)
        .bind(STORAGE_LOST_DATA)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if cleared == 0 {
            return Ok(());
        }
        crate::db::in_tx::<(), IngestError, _>(&self.pool, move |conn| {
            Box::pin(async move {
                emit_journal_stops(conn, machine_id, Uuid::now_v7())
                    .await
                    .map_err(IngestError::from)
            })
        })
        .await?;
        tracing::info!(kind = "journal_resumed", machine_id = %machine_id,
            journal_id = %journal_id, "journal ingestion resumed");
        Ok(())
    }

    async fn range_ack(
        &self,
        machine_id: Uuid,
        credential: &[u8],
        kind: JournalKind,
        batch: JournalRecords,
    ) -> Result<canterlot_proto::worker::v1::JournalRangeAck, tonic::Status> {
        let (result, progress) = loop {
            let (result, progress) = self
                .apply_batch_report(machine_id, credential, kind, &batch)
                .await;
            let refused = match (&result, progress.refused_seq) {
                (Err(error), Some(seq)) if kind == JournalKind::Sj && error.is_record_fault() => {
                    Some((error, seq))
                }
                _ => None,
            };
            let Some((error, seq)) = refused else {
                break (result, progress);
            };
            let contained = self
                .contain_refused_record(machine_id, credential, &batch, seq, error)
                .await
                .map_err(|error| tonic::Status::internal(error.to_string()))?;
            if !contained {
                break (result, progress);
            }
        };
        if let (Err(error), Some(seq)) = (&result, progress.refused_seq)
            && error.stops_journal()
            && self
                .note_journal_stop(machine_id, kind, &batch, seq, error)
                .await
                .is_err()
        {
            tracing::warn!(kind = "journal_stop_database", machine_id = %machine_id,
                "journal stop not recorded");
        }
        if let Some(up_to_seq) = progress.prefix {
            return Ok(canterlot_proto::worker::v1::JournalRangeAck {
                journal_id: batch.journal_id,
                up_to_seq,
            });
        }
        let outcome = result.map_err(|error| {
            let message = error.to_string();
            match error {
                IngestError::CredentialRevoked => tonic::Status::unauthenticated(message),
                IngestError::BatchLimit => tonic::Status::resource_exhausted(message),
                IngestError::ForeignJournal | IngestError::ForeignExecution => {
                    tonic::Status::permission_denied(message)
                }
                IngestError::Database | IngestError::Execution | IngestError::RejectedValue => {
                    tonic::Status::internal(message)
                }
                IngestError::Busy => tonic::Status::unavailable(message),
                IngestError::UnknownRecord
                | IngestError::InvalidRecord
                | IngestError::JournalKindMismatch => tonic::Status::invalid_argument(message),
            }
        })?;
        match outcome {
            IngestOutcome::Committed { up_to_seq } => {
                if self
                    .clear_journal_stop(machine_id, &batch.journal_id, up_to_seq)
                    .await
                    .is_err()
                {
                    tracing::warn!(kind = "journal_stop_database", machine_id = %machine_id,
                        "journal stop not cleared");
                }
                Ok(canterlot_proto::worker::v1::JournalRangeAck {
                    journal_id: batch.journal_id,
                    up_to_seq,
                })
            }
            IngestOutcome::Gap { .. } => Err(tonic::Status::failed_precondition("journal_gap")),
        }
    }
}

/// Причина стопа, когда потерял данные не хаб, а хранилище машины: журнал запечатан, и
/// продолжать его нельзя, пока владелец не решит, что делать с локальным состоянием.
pub(crate) const STORAGE_LOST_DATA: &str = "storage_lost_data";

/// Точка обрезки и курсор хаба на момент отчёта. Номер выше точки и не выше курсора
/// был потерян и выдан заново; номера выше курсора выданы уже после продолжения.
async fn lost_from_seq(pool: &PgPool, journal_id: Uuid) -> Result<Option<(i64, i64)>, IngestError> {
    Ok(sqlx::query_as(
        "select last_intact_seq, committed_seq from journal_losses where journal_id = $1",
    )
    .bind(journal_id)
    .fetch_optional(pool)
    .await?)
}

/// Номер выше точки обрезки, но не выше курсора хаба на момент отчёта, был потерян и
/// выдан заново: его запись хабу неизвестна. Номер выше курсора — новая запись после
/// продолжения, её повтор не событие.
fn is_reused(seq: u64, lost_from: Option<(i64, i64)>) -> bool {
    lost_from
        .is_some_and(|(cut, cursor)| i64::try_from(seq).is_ok_and(|seq| seq > cut && seq <= cursor))
}

/// Первую подтверждённую потерю нельзя заменить ошибкой записи или сдвинуть
/// повторной сверкой. Обычный стоп уступает место потере в любом порядке записи.
async fn store_journal_stop(
    conn: &mut PgConnection,
    machine_id: Uuid,
    journal_id: Uuid,
    kind: JournalKind,
    seq: i64,
    reason: &str,
) -> Result<bool, IngestError> {
    let changed = sqlx::query(
        "insert into journal_stops (journal_id, machine_id, kind, seq, reason)
         values ($1, $2, $3, $4, $5)
         on conflict (journal_id) do update
           set seq = excluded.seq, reason = excluded.reason,
               stopped_at = clock_timestamp()
         where journal_stops.machine_id = excluded.machine_id
           and journal_stops.reason <> $6
           and (journal_stops.seq, journal_stops.reason)
               is distinct from (excluded.seq, excluded.reason)",
    )
    .bind(journal_id)
    .bind(machine_id)
    .bind(kind.as_str())
    .bind(seq)
    .bind(reason)
    .bind(STORAGE_LOST_DATA)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(changed != 0)
}

async fn journal_stop_execution(
    conn: &mut PgConnection,
    machine_id: Uuid,
    journal_id: Uuid,
) -> Result<Option<ExecutionRef>, IngestError> {
    let execution: Option<Uuid> =
        sqlx::query_scalar("select execution_id from journal_cursors where journal_id = $1")
            .bind(journal_id)
            .fetch_optional(&mut *conn)
            .await?
            .flatten();
    match execution {
        Some(execution) => owned_execution(conn, machine_id, execution, None).await,
        None => Ok(None),
    }
}

async fn emit_journal_stop_diagnostic(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    event_type: &str,
) -> Result<(), IngestError> {
    execution_event(
        conn,
        run,
        "adapter_diagnostic",
        json!({"kind": "journal_stopped", "event_type": event_type}),
        Uuid::now_v7(),
    )
    .await
}

/// Воркер назвал потерянный хвост журнала. Точка обрезки запоминается: по ней хаб
/// отличает потерянный номер, выданный заново, от обычного повтора. Если хаб закоммитил
/// записи выше точки, журнал на машине запечатан, приём стоит, и владелец видит причину.
pub(crate) async fn note_truncated_journals(
    conn: &mut PgConnection,
    machine_id: Uuid,
    hello: &Hello,
    committed: &[JournalCommitted],
) -> Result<(), IngestError> {
    let mut noted = false;
    let mut diagnostics = Vec::new();
    for truncation in &hello.truncated {
        let journal_id = parse_id(&truncation.journal_id)?;
        let kind = if truncation.journal_id == hello.cj_journal_id {
            JournalKind::Cj
        } else {
            JournalKind::Sj
        };
        let committed_seq = committed
            .iter()
            .find(|cursor| cursor.journal_id == truncation.journal_id)
            .map_or(0, |cursor| cursor.committed_seq);
        let last_intact =
            i64::try_from(truncation.last_intact_seq).map_err(|_| IngestError::InvalidRecord)?;
        let committed_seq = i64::try_from(committed_seq).map_err(|_| IngestError::InvalidRecord)?;
        let sealed = committed_seq > last_intact;
        // Стоп стоит за последней закоммиченной записью: подтверждение старых записей
        // его не снимет, а продолжение журнала началось бы с потерянного номера.
        let seq = committed_seq
            .checked_add(1)
            .ok_or(IngestError::InvalidRecord)?;
        // До первой записи у CJ ещё нет курсора. Когда он есть, совпадение
        // имени CJ в рукопожатии другой машины не даёт ей права менять отчёт.
        let owned: bool = sqlx::query_scalar(
            "select coalesce(
                (select machine_id = $2 from journal_cursors where journal_id = $1),
                exists(select 1 from machines where id = $2 and cj_journal_id = $1))",
        )
        .bind(journal_id)
        .bind(machine_id)
        .fetch_one(&mut *conn)
        .await?;
        if !owned {
            continue;
        }
        // Для повтора нужна последняя точка, в том числе более низкая после отката.
        // Если старый хаб уже снял стоп поздним ACK, пара остаётся единственным
        // свидетельством потери. Чистым отчётом её тогда заменить нельзя.
        sqlx::query(
            "insert into journal_losses
                 (journal_id, machine_id, last_intact_seq, committed_seq)
             values ($1, $2, $3, $4)
             on conflict (journal_id) do update
               set last_intact_seq = excluded.last_intact_seq,
                   committed_seq = excluded.committed_seq,
                   reported_at = clock_timestamp()
             where journal_losses.machine_id = excluded.machine_id
               and (journal_losses.last_intact_seq >= journal_losses.committed_seq
                    or excluded.last_intact_seq < excluded.committed_seq
                    or exists(select 1 from journal_stops
                               where journal_id = $1 and machine_id = $2 and reason = $5))",
        )
        .bind(journal_id)
        .bind(machine_id)
        .bind(last_intact)
        .bind(committed_seq)
        .bind(STORAGE_LOST_DATA)
        .execute(&mut *conn)
        .await?;
        if sealed
            && store_journal_stop(conn, machine_id, journal_id, kind, seq, STORAGE_LOST_DATA)
                .await?
        {
            noted = true;
            if let Some(run) = journal_stop_execution(conn, machine_id, journal_id).await? {
                diagnostics.push(run);
            }
            tracing::error!(kind = "journal_sealed", machine_id = %machine_id,
                journal_id = %journal_id, journal_kind = kind.as_str(),
                last_intact_seq = truncation.last_intact_seq, committed_seq,
                "worker storage lost journal records below the hub cursor");
        }
    }
    // Сначала все строки стопов, затем счётчики разговоров и счётчик машин.
    diagnostics.sort_by_key(|run| run.conversation_id);
    for run in diagnostics {
        emit_journal_stop_diagnostic(conn, &run, STORAGE_LOST_DATA).await?;
    }
    if noted {
        emit_journal_stops(conn, machine_id, Uuid::now_v7()).await?;
    }
    Ok(())
}

/// Курсор скрывает пройденную ошибку записи даже при сбое до снятия стопа.
/// Запечатанный журнал остаётся виден независимо от поздних подтверждений.
pub(crate) async fn stopped_journals(
    conn: &mut PgConnection,
    machine_id: Uuid,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "select distinct s.kind from journal_stops s
         left join journal_cursors c on c.journal_id = s.journal_id
         where s.machine_id = $1
           and (s.reason = $2 or s.seq > coalesce(c.committed_seq, 0))
           and not coalesce(c.discarded, false)
         order by s.kind",
    )
    .bind(machine_id)
    .bind(STORAGE_LOST_DATA)
    .fetch_all(conn)
    .await
}

/// Виды стоящих журналов, у которых потеряно хранилище машины, а не разошлись версии:
/// владельцу нужно решение о локальном состоянии, а не обновление.
pub(crate) async fn sealed_journals(
    conn: &mut PgConnection,
    machine_id: Uuid,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "select distinct s.kind from journal_stops s
         left join journal_cursors c on c.journal_id = s.journal_id
         where s.machine_id = $1 and s.reason = $2
           and not coalesce(c.discarded, false)
         order by s.kind",
    )
    .bind(machine_id)
    .bind(STORAGE_LOST_DATA)
    .fetch_all(conn)
    .await
}

/// Исполнение стало терминальным: стоп его журнала больше не нужен. Пока строки нет,
/// предупреждение `sj_journal_sealed` висело бы до удаления разговора.
async fn clear_execution_journal_stops(
    conn: &mut PgConnection,
    machine_id: Uuid,
    execution_id: Uuid,
) -> Result<(), IngestError> {
    let cleared = sqlx::query(
        "delete from journal_stops s
           using journal_cursors c
          where s.journal_id = c.journal_id
            and s.machine_id = $1
            and c.execution_id = $2
            and s.kind = 'sj'",
    )
    .bind(machine_id)
    .bind(execution_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if cleared > 0 {
        emit_journal_stops(conn, machine_id, Uuid::now_v7()).await?;
    }
    Ok(())
}

pub(crate) async fn emit_journal_stops(
    conn: &mut PgConnection,
    machine_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let owner_id: Uuid = sqlx::query_scalar("select owner_id from machines where id = $1")
        .bind(machine_id)
        .fetch_one(&mut *conn)
        .await?;
    let stopped = stopped_journals(&mut *conn, machine_id).await?;
    let sealed = sealed_journals(&mut *conn, machine_id).await?;
    events::append(
        conn,
        NewEvent {
            scope: Scope::Machines { owner_id },
            kind: "machine_journal_stops_changed",
            conversation_id: None,
            execution_id: None,
            payload: json!({"machine_id": machine_id, "stopped": stopped, "sealed": sealed}),
            correlation_id,
        },
    )
    .await?;
    Ok(())
}

#[derive(Clone, PartialEq, Eq)]
enum LiveLimitsScope {
    Legacy,
    Rejected,
    Scoped(crate::session::LiveConnectionScope),
}

fn live_limits_scope(
    registry: Option<&crate::session::Registry>,
    machine_id: Uuid,
    connection_id: Option<Uuid>,
) -> LiveLimitsScope {
    match connection_id {
        None => LiveLimitsScope::Legacy,
        Some(connection_id) => match registry {
            None => LiveLimitsScope::Legacy,
            Some(registry) => match registry.live_connection_scope(machine_id, connection_id) {
                None => LiveLimitsScope::Rejected,
                Some(scope) => LiveLimitsScope::Scoped(scope),
            },
        },
    }
}

async fn resolve_limit_account(
    conn: &mut PgConnection,
    machine_id: Uuid,
    provider: &str,
    account: &str,
    live: &LiveLimitsScope,
) -> Result<Option<String>, sqlx::Error> {
    match live {
        LiveLimitsScope::Legacy => {
            crate::limits::fact_account(conn, machine_id, provider, account).await
        }
        LiveLimitsScope::Rejected => Ok(None),
        LiveLimitsScope::Scoped(scope) => {
            if scope.allows_legacy_db_fallback() {
                return crate::limits::fact_account(conn, machine_id, provider, account).await;
            }
            let Some(resolved) = scope.resolve_report_account(provider, account) else {
                return Ok(None);
            };
            Ok(canterlot_proto::limits::valid_account(&resolved).then_some(resolved))
        }
    }
}

type ReportObservation = (crate::limits::Observation, bool);
type ReportAbsence = (String, String, chrono::DateTime<chrono::Utc>);
type ReportPlan = (String, String, String, chrono::DateTime<chrono::Utc>);
type ReportCredential = (
    String,
    chrono::DateTime<chrono::Utc>,
    chrono::DateTime<chrono::Utc>,
);
type ReportCredits = (
    String,
    canterlot_proto::worker::v1::ProviderCredits,
    chrono::DateTime<chrono::Utc>,
);

#[derive(Default, Clone)]
struct RawLimitsReport {
    observations: Vec<ReportObservation>,
    absences: Vec<ReportAbsence>,
    plans: Vec<ReportPlan>,
    credentials: Vec<ReportCredential>,
    credits: Vec<ReportCredits>,
}

#[derive(Default)]
struct StampedLimitsReport {
    observations: Vec<ReportObservation>,
    absences: Vec<ReportAbsence>,
    plans: Vec<ReportPlan>,
    credentials: Vec<ReportCredential>,
    credits: Vec<ReportCredits>,
    machine_pairs: Vec<(String, String)>,
    metadata_accounts: BTreeMap<String, Vec<String>>,
}

/// Отчёт лимитов, снятый с управляющего потока до очереди и любых ожиданий.
/// Точные пары и метаданные уже заморожены по живому соединению этого момента.
#[doc(hidden)]
pub struct LimitsIntake {
    pub(crate) report: canterlot_proto::worker::v1::LimitsReport,
    raw: RawLimitsReport,
    frozen: Option<StampedLimitsReport>,
    scope: LiveLimitsScope,
    generation: Option<u64>,
    wire: bool,
}

impl LimitsIntake {
    pub(crate) fn binding_compatible(&self, other: &Self) -> bool {
        let compatible_scope = match (&self.scope, &other.scope) {
            (LiveLimitsScope::Scoped(left), LiveLimitsScope::Scoped(right)) => {
                left.without_sync_pending() == right.without_sync_pending()
            }
            (left, right) => left == right,
        };
        self.wire == other.wire && self.generation == other.generation && compatible_scope
    }
}

fn limits_hub_time(
    registry: Option<&crate::session::Registry>,
    machine_id: Uuid,
    ms: u64,
    now: chrono::DateTime<chrono::Utc>,
) -> chrono::DateTime<chrono::Utc> {
    if ms == 0 {
        return now;
    }
    registry
        .and_then(|registry| registry.to_hub_time(machine_id, ms))
        .or_else(|| {
            i64::try_from(ms)
                .ok()
                .and_then(chrono::DateTime::from_timestamp_millis)
        })
        .unwrap_or(now)
}

fn convert_limits_report(
    registry: Option<&crate::session::Registry>,
    machine_id: Uuid,
    report: &canterlot_proto::worker::v1::LimitsReport,
    now: chrono::DateTime<chrono::Utc>,
) -> RawLimitsReport {
    use crate::limits::{self, DataConfidence, Observation, ObservationSource, Window};
    let mut raw_observations: Vec<ReportObservation> = Vec::new();
    for f in &report.observations {
        let Ok(window) = Window::from_proto(f.window) else {
            continue;
        };
        let Ok(used) = u16::try_from(f.used_permille) else {
            continue;
        };
        if used > 1000 {
            continue;
        }
        let Ok(reset) = limits::timestamp(f.resets_at_ms) else {
            continue;
        };
        let at =
            registry.and_then(|registry| registry.to_hub_time(machine_id, f.observed_machine_ms));
        raw_observations.push((
            Observation {
                provider: f.provider.clone(),
                account: f.account.clone(),
                window,
                used_permille: used,
                resets_at: reset,
                observed_at: at.unwrap_or_else(|| {
                    limits_hub_time(registry, machine_id, f.observed_machine_ms, now)
                }),
                source: ObservationSource::Poll,
                data_confidence: DataConfidence::from_proto(f.data_confidence),
                machine_id,
                execution_id: None,
            },
            at.is_some(),
        ));
    }
    raw_observations.sort_by(|(a, _), (b, _)| a.provider.cmp(&b.provider));
    let raw_absences: Vec<ReportAbsence> = report
        .absent
        .iter()
        .filter(|a| a.window == canterlot_proto::worker::v1::LimitWindow::FiveHour as i32)
        .filter_map(|a| {
            let at = registry
                .and_then(|registry| registry.to_hub_time(machine_id, a.observed_machine_ms))?;
            Some((a.provider.clone(), a.account.clone(), at))
        })
        .collect();
    let raw_credentials: Vec<ReportCredential> = report
        .credentials
        .iter()
        .filter_map(|c| {
            let expires = limits::timestamp(c.expires_at_ms).ok().flatten()?;
            let at = registry
                .and_then(|registry| registry.to_hub_time(machine_id, c.observed_machine_ms))
                .unwrap_or_else(|| {
                    limits_hub_time(registry, machine_id, c.observed_machine_ms, now)
                });
            Some((c.provider.clone(), expires, at))
        })
        .collect();
    let raw_plans: Vec<ReportPlan> = report
        .plans
        .iter()
        .filter_map(|p| {
            let name = limits::plan_name(&p.plan)?.to_owned();
            let at = registry
                .and_then(|registry| registry.to_hub_time(machine_id, p.observed_machine_ms))
                .unwrap_or_else(|| {
                    limits_hub_time(registry, machine_id, p.observed_machine_ms, now)
                });
            Some((p.provider.clone(), p.account.clone(), name, at))
        })
        .collect();
    let raw_credits: Vec<ReportCredits> = report
        .provider_credits
        .iter()
        .filter(|c| limits::known_provider(&c.provider))
        .map(|c| {
            let at = registry
                .and_then(|registry| registry.to_hub_time(machine_id, c.observed_machine_ms))
                .unwrap_or_else(|| {
                    limits_hub_time(registry, machine_id, c.observed_machine_ms, now)
                });
            (c.provider.clone(), c.clone(), at)
        })
        .collect();
    RawLimitsReport {
        observations: raw_observations,
        absences: raw_absences,
        plans: raw_plans,
        credentials: raw_credentials,
        credits: raw_credits,
    }
}

fn freeze_scoped_limits_report(
    raw: &RawLimitsReport,
    scope: &crate::session::LiveConnectionScope,
) -> StampedLimitsReport {
    use crate::limits::{self, Window};
    let mut out = StampedLimitsReport::default();
    let resolve = |provider: &str, account: &str| -> Option<String> {
        let resolved = scope.resolve_report_account(provider, account)?;
        canterlot_proto::limits::valid_account(&resolved).then_some(resolved)
    };
    let accepts =
        |provider: &str| limits::known_provider(provider) || limits::has_readings(provider);
    let has_window = |provider: &str, window: Window| {
        limits::known_provider(provider)
            || crate::subscription_registry::by_id(provider)
                .is_some_and(|subscription| subscription.windows.contains(&window))
    };
    for (observation, mapped) in &raw.observations {
        let o = observation;
        if !accepts(&o.provider)
            || !has_window(&o.provider, o.window)
            || !(o.account.is_empty() || canterlot_proto::limits::valid_account(&o.account))
        {
            continue;
        }
        let Some(account) = resolve(&o.provider, &o.account) else {
            continue;
        };
        let mut observation = o.clone();
        observation.account = account;
        out.observations.push((observation, *mapped));
    }
    for (provider, account, at) in &raw.absences {
        if !accepts(provider)
            || !has_window(provider, Window::FiveHour)
            || !(account.is_empty() || canterlot_proto::limits::valid_account(account))
        {
            continue;
        }
        if let Some(account) = resolve(provider, account) {
            out.absences.push((provider.clone(), account, *at));
        }
    }
    for (provider, account, name, at) in &raw.plans {
        if !limits::has_readings(provider)
            || !(account.is_empty() || canterlot_proto::limits::valid_account(account))
        {
            continue;
        }
        if let Some(account) = resolve(provider, account) {
            out.plans
                .push((provider.clone(), account, name.clone(), *at));
        }
    }
    let mut metadata_providers = std::collections::BTreeSet::new();
    for (provider, _, _) in &raw.credentials {
        if limits::known_provider(provider) {
            metadata_providers.insert(provider.clone());
        }
    }
    for (provider, _, _) in &raw.credits {
        if limits::known_provider(provider) {
            metadata_providers.insert(provider.clone());
        }
    }
    let mut allowed_accounts = std::collections::BTreeMap::new();
    for provider in metadata_providers {
        let accounts = scope.report_accounts(&provider);
        if !accounts.is_empty() {
            allowed_accounts.insert(provider, accounts);
        }
    }
    for (provider, expires_at, observed_at) in &raw.credentials {
        if let Some(accounts) = allowed_accounts.get(provider) {
            out.credentials
                .push((provider.clone(), *expires_at, *observed_at));
            for account in accounts {
                out.machine_pairs.push((provider.clone(), account.clone()));
            }
        }
    }
    for (provider, report, observed_at) in &raw.credits {
        if let Some(accounts) = allowed_accounts.get(provider) {
            out.credits
                .push((provider.clone(), report.clone(), *observed_at));
            for account in accounts {
                out.machine_pairs.push((provider.clone(), account.clone()));
            }
        }
    }
    out.machine_pairs.sort();
    out.machine_pairs.dedup();
    out.metadata_accounts = allowed_accounts;
    out
}

pub(crate) fn capture_limits_intake(
    registry: Option<&crate::session::Registry>,
    machine_id: Uuid,
    connection_id: Option<Uuid>,
    report: canterlot_proto::worker::v1::LimitsReport,
    wire: bool,
) -> LimitsIntake {
    let now = chrono::Utc::now();
    let raw = convert_limits_report(registry, machine_id, &report, now);
    let scope = match (registry, connection_id) {
        (Some(registry), Some(connection_id)) => {
            match registry.live_connection_scope(machine_id, connection_id) {
                Some(scope) => LiveLimitsScope::Scoped(scope),
                None => LiveLimitsScope::Rejected,
            }
        }
        _ => LiveLimitsScope::Legacy,
    };
    let generation = match &scope {
        LiveLimitsScope::Scoped(scope) => Some(scope.report_generation),
        _ => None,
    };
    let frozen = match &scope {
        LiveLimitsScope::Rejected => Some(StampedLimitsReport::default()),
        LiveLimitsScope::Scoped(scope) if !scope.allows_legacy_db_fallback() => Some(
            freeze_scoped_limits_report(&raw, &scope.without_sync_pending()),
        ),
        _ => None,
    };
    LimitsIntake {
        report,
        raw,
        frozen,
        scope,
        generation,
        wire,
    }
}

/// Назначает каждую пару по текущей подтверждённой области соединения. Повторяется
/// после каждого ожидания блокировки: спорная или снятая пара не должна попасть в
/// проекцию, а независимые факты того же отчёта остаются.
async fn stamp_limits_report(
    conn: &mut PgConnection,
    machine_id: Uuid,
    live: &LiveLimitsScope,
    raw: &RawLimitsReport,
) -> Result<StampedLimitsReport, sqlx::Error> {
    use crate::limits;
    let mut out = StampedLimitsReport::default();
    for (observation, mapped) in &raw.observations {
        let Some(account) = resolve_limit_account(
            &mut *conn,
            machine_id,
            &observation.provider,
            &observation.account,
            live,
        )
        .await?
        else {
            continue;
        };
        let mut observation = observation.clone();
        observation.account = account;
        out.observations.push((observation, *mapped));
    }
    for (provider, account, at) in &raw.absences {
        let Some(account) =
            resolve_limit_account(&mut *conn, machine_id, provider, account, live).await?
        else {
            continue;
        };
        out.absences.push((provider.clone(), account, *at));
    }
    for (provider, account, name, at) in &raw.plans {
        let Some(account) =
            resolve_limit_account(&mut *conn, machine_id, provider, account, live).await?
        else {
            continue;
        };
        out.plans
            .push((provider.clone(), account, name.clone(), *at));
    }
    let mut metadata_providers = std::collections::BTreeSet::new();
    for (provider, _, _) in &raw.credentials {
        if limits::known_provider(provider) {
            metadata_providers.insert(provider.clone());
        }
    }
    for (provider, _, _) in &raw.credits {
        if limits::known_provider(provider) {
            metadata_providers.insert(provider.clone());
        }
    }
    let mut allowed_accounts: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    match live {
        LiveLimitsScope::Rejected => {}
        LiveLimitsScope::Legacy => {
            for provider in metadata_providers {
                let accounts = limits::machine_accounts(&mut *conn, machine_id, &provider).await?;
                allowed_accounts.insert(provider, accounts);
            }
        }
        LiveLimitsScope::Scoped(scope) => {
            for provider in metadata_providers {
                let accounts = scope.report_accounts(&provider);
                if !accounts.is_empty() {
                    allowed_accounts.insert(provider, accounts);
                }
            }
        }
    }
    for (provider, expires_at, observed_at) in &raw.credentials {
        if let Some(accounts) = allowed_accounts.get(provider) {
            out.credentials
                .push((provider.clone(), *expires_at, *observed_at));
            for account in accounts {
                out.machine_pairs.push((provider.clone(), account.clone()));
            }
        }
    }
    for (provider, report, observed_at) in &raw.credits {
        if let Some(accounts) = allowed_accounts.get(provider) {
            out.credits
                .push((provider.clone(), report.clone(), *observed_at));
            for account in accounts {
                out.machine_pairs.push((provider.clone(), account.clone()));
            }
        }
    }
    out.machine_pairs.sort();
    out.machine_pairs.dedup();
    out.metadata_accounts = allowed_accounts;
    Ok(out)
}

/// Пересекает уже замороженные при приёме точные привязки с текущей живой
/// областью. Повторная разметка сырых фактов не допускается: иначе ожидание
/// блокировки могло бы добавить новую власть объявления или переписать метку.
async fn revalidate_limits_report(
    conn: &mut PgConnection,
    machine_id: Uuid,
    live: &LiveLimitsScope,
    frozen: &StampedLimitsReport,
) -> Result<StampedLimitsReport, sqlx::Error> {
    use crate::limits;
    let mut out = StampedLimitsReport::default();
    for (observation, mapped) in &frozen.observations {
        if resolve_limit_account(
            &mut *conn,
            machine_id,
            &observation.provider,
            &observation.account,
            live,
        )
        .await?
        .as_deref()
            == Some(observation.account.as_str())
        {
            out.observations.push((observation.clone(), *mapped));
        }
    }
    for (provider, account, at) in &frozen.absences {
        if resolve_limit_account(&mut *conn, machine_id, provider, account, live)
            .await?
            .as_deref()
            == Some(account.as_str())
        {
            out.absences.push((provider.clone(), account.clone(), *at));
        }
    }
    for (provider, account, name, at) in &frozen.plans {
        if resolve_limit_account(&mut *conn, machine_id, provider, account, live)
            .await?
            .as_deref()
            == Some(account.as_str())
        {
            out.plans
                .push((provider.clone(), account.clone(), name.clone(), *at));
        }
    }
    for (provider, frozen_accounts) in &frozen.metadata_accounts {
        let current: std::collections::BTreeSet<String> = match live {
            LiveLimitsScope::Rejected => std::collections::BTreeSet::new(),
            LiveLimitsScope::Legacy => limits::machine_accounts(&mut *conn, machine_id, provider)
                .await?
                .into_iter()
                .collect(),
            LiveLimitsScope::Scoped(scope) => scope.report_accounts(provider).into_iter().collect(),
        };
        let accounts: Vec<String> = frozen_accounts
            .iter()
            .filter(|account| current.contains(*account))
            .cloned()
            .collect();
        if !accounts.is_empty() {
            out.metadata_accounts.insert(provider.clone(), accounts);
        }
    }
    for (provider, expires_at, observed_at) in &frozen.credentials {
        let Some(accounts) = out.metadata_accounts.get(provider) else {
            continue;
        };
        out.credentials
            .push((provider.clone(), *expires_at, *observed_at));
        for account in accounts {
            out.machine_pairs.push((provider.clone(), account.clone()));
        }
    }
    for (provider, report, observed_at) in &frozen.credits {
        let Some(accounts) = out.metadata_accounts.get(provider) else {
            continue;
        };
        out.credits
            .push((provider.clone(), report.clone(), *observed_at));
        for account in accounts {
            out.machine_pairs.push((provider.clone(), account.clone()));
        }
    }
    out.machine_pairs.sort();
    out.machine_pairs.dedup();
    Ok(out)
}

impl Ingest {
    async fn apply_limits_intake(
        &self,
        machine_id: Uuid,
        connection_id: Option<Uuid>,
        intake: LimitsIntake,
    ) -> Result<(), tonic::Status> {
        use crate::limits::{self, Window};
        let LimitsIntake {
            report: _,
            raw,
            frozen: initial_frozen,
            scope: intake_scope,
            generation: _,
            wire,
        } = intake;
        let registry = self.registry.clone();
        if wire
            && let Some(connection_id) = connection_id
            && let Some(registry) = &registry
        {
            match registry.wait_report_sync(machine_id, connection_id).await {
                crate::session::ReportSyncWait::Ready => {}
                crate::session::ReportSyncWait::Gone => return Ok(()),
            }
        }
        let now = chrono::Utc::now();
        let pool = self.pool.clone();
        let limits_config = self.limits.clone();
        let mut frozen: Option<StampedLimitsReport> = initial_frozen;
        let mut attempt = 0u8;
        loop {
            attempt = attempt.saturating_add(1);
            let mut tx = crate::db::begin(&pool)
                .await
                .map_err(|_| tonic::Status::internal("limits_report_database"))?;
            struct AttemptOutcome {
                changed: BTreeSet<(String, String, Window)>,
                unmapped: u64,
                has_credentials: bool,
                gate: Option<tokio::sync::OwnedMutexGuard<()>>,
                retry: bool,
                pending: bool,
                disconnected: bool,
            }
            let outcome: Result<AttemptOutcome, sqlx::Error> = async {
                let conn: &mut PgConnection = &mut tx;
                let owner: Uuid = sqlx::query_scalar("select owner_id from machines where id=$1")
                    .bind(machine_id)
                    .fetch_one(&mut *conn)
                    .await?;
                if wire
                    && matches!(
                        live_limits_scope(registry.as_ref(), machine_id, connection_id),
                        LiveLimitsScope::Scoped(ref scope) if scope.report_sync_pending
                    )
                {
                    return Ok(AttemptOutcome {
                        changed: BTreeSet::new(),
                        unmapped: 0,
                        has_credentials: false,
                        gate: None,
                        retry: false,
                        pending: true,
                        disconnected: false,
                    });
                }
                if frozen.is_none() {
                    let mut raw = raw.clone();
                    let offered = limits::offerings(&mut *conn, None, Some(machine_id)).await?;
                    let accepts = |provider: &str| {
                        limits::known_provider(provider)
                            || (limits::has_readings(provider)
                                && offered.iter().any(|o| o.provider == provider))
                    };
                    let has_window = |provider: &str, window: Window| {
                        limits::known_provider(provider)
                            || crate::subscription_registry::by_id(provider)
                                .is_some_and(|s| s.windows.contains(&window))
                    };
                    raw.observations.retain(|(o, _)| {
                        accepts(&o.provider)
                            && has_window(&o.provider, o.window)
                            && (o.account.is_empty()
                                || canterlot_proto::limits::valid_account(&o.account))
                    });
                    raw.absences.retain(|(provider, account, _)| {
                        accepts(provider)
                            && has_window(provider, Window::FiveHour)
                            && (account.is_empty()
                                || canterlot_proto::limits::valid_account(account))
                    });
                    raw.plans.retain(|(provider, account, _, _)| {
                        limits::has_readings(provider)
                            && offered.iter().any(|o| o.provider == *provider)
                            && (account.is_empty()
                                || canterlot_proto::limits::valid_account(account))
                    });
                    raw.credentials
                        .retain(|(provider, _, _)| limits::known_provider(provider));
                    raw.credits
                        .retain(|(provider, _, _)| limits::known_provider(provider));
                    let initial_scope = match &intake_scope {
                        LiveLimitsScope::Scoped(scope) => {
                            LiveLimitsScope::Scoped(scope.without_sync_pending())
                        }
                        other => other.clone(),
                    };
                    frozen = Some(
                        stamp_limits_report(&mut *conn, machine_id, &initial_scope, &raw).await?,
                    );
                }
                let frozen_ref = frozen.as_mut().expect("frozen limits report");
                let mut providers: BTreeSet<(String, String)> = BTreeSet::new();
                for (o, _) in &frozen_ref.observations {
                    providers.insert((o.provider.clone(), o.account.clone()));
                }
                for (provider, account, _) in &frozen_ref.absences {
                    providers.insert((provider.clone(), account.clone()));
                }
                for (provider, account, _, _) in &frozen_ref.plans {
                    providers.insert((provider.clone(), account.clone()));
                }
                for (provider, account) in &frozen_ref.machine_pairs {
                    providers.insert((provider.clone(), account.clone()));
                }
                if providers.iter().any(|(provider, _)| provider == "opencode") {
                    use crate::go_usage::legacy_drain::shutdown;
                    shutdown::lock_intake(conn, machine_id, false).await?;
                    if shutdown::closed(conn, machine_id).await? {
                        providers.retain(|(provider, _)| provider != "opencode");
                        frozen_ref
                            .observations
                            .retain(|(o, _)| o.provider != "opencode");
                        frozen_ref
                            .absences
                            .retain(|(provider, ..)| provider != "opencode");
                        frozen_ref
                            .plans
                            .retain(|(provider, ..)| provider != "opencode");
                        frozen_ref.metadata_accounts.remove("opencode");
                        frozen_ref
                            .machine_pairs
                            .retain(|(provider, _)| provider != "opencode");
                    }
                }
                for (provider, account) in &providers {
                    limits::lock_provider(&mut *conn, provider, account).await?;
                }

                let scope_after_providers =
                    live_limits_scope(registry.as_ref(), machine_id, connection_id);
                if wire
                    && matches!(
                        &scope_after_providers,
                        LiveLimitsScope::Scoped(scope) if scope.report_sync_pending
                    )
                {
                    return Ok(AttemptOutcome {
                        changed: BTreeSet::new(),
                        unmapped: 0,
                        has_credentials: false,
                        gate: None,
                        retry: false,
                        pending: true,
                        disconnected: false,
                    });
                }
                let after_providers = revalidate_limits_report(
                    &mut *conn,
                    machine_id,
                    &scope_after_providers,
                    frozen_ref,
                )
                .await?;
                let mut weekly_pairs: BTreeSet<(String, String)> = frozen_ref
                    .observations
                    .iter()
                    .filter(|(o, _)| o.window == Window::Weekly)
                    .map(|(o, _)| (o.provider.clone(), o.account.clone()))
                    .collect();
                weekly_pairs.extend(
                    after_providers
                        .observations
                        .iter()
                        .filter(|(o, _)| o.window == Window::Weekly)
                        .map(|(o, _)| (o.provider.clone(), o.account.clone())),
                );
                limits::lock_limit_pair_advisories_in_tx(&mut *conn, owner, &weekly_pairs).await?;

                let scope_after_advisory =
                    live_limits_scope(registry.as_ref(), machine_id, connection_id);
                if wire
                    && matches!(
                        &scope_after_advisory,
                        LiveLimitsScope::Scoped(scope) if scope.report_sync_pending
                    )
                {
                    return Ok(AttemptOutcome {
                        changed: BTreeSet::new(),
                        unmapped: 0,
                        has_credentials: false,
                        gate: None,
                        retry: false,
                        pending: true,
                        disconnected: false,
                    });
                }
                let final_report = revalidate_limits_report(
                    &mut *conn,
                    machine_id,
                    &scope_after_advisory,
                    frozen_ref,
                )
                .await?;
                let mut changed = BTreeSet::new();
                let mut unmapped = 0_u64;
                for (o, mapped) in &final_report.observations {
                    if crate::quota_lifecycle::is_named_pair_in_tx(
                        &mut *conn,
                        owner,
                        &o.provider,
                        &o.account,
                    )
                    .await?
                    {
                        continue;
                    }
                    let recorded = limits::record_in_tx_prelocked(
                        &mut *conn,
                        owner,
                        o,
                        now,
                        &limits_config,
                        *mapped,
                        Uuid::now_v7(),
                    )
                    .await?;
                    if recorded.provider_changed || recorded.refreshed {
                        changed.insert((o.provider.clone(), o.account.clone(), o.window));
                    }
                    if !mapped {
                        unmapped += 1;
                    }
                }
                let mut metadata_accounts: BTreeMap<String, Vec<String>> = BTreeMap::new();
                for (provider, accounts) in &final_report.metadata_accounts {
                    let mut kept = Vec::new();
                    for account in accounts {
                        if !crate::quota_lifecycle::is_named_pair_in_tx(
                            &mut *conn, owner, provider, account,
                        )
                        .await?
                        {
                            kept.push(account.clone());
                        }
                    }
                    if !kept.is_empty() {
                        metadata_accounts.insert(provider.clone(), kept);
                    }
                }
                for (provider, report, observed_at) in &final_report.credits {
                    let Some(accounts) = metadata_accounts.get(provider) else {
                        continue;
                    };
                    if limits::record_credits_in_tx(
                        &mut *conn,
                        machine_id,
                        provider,
                        report,
                        *observed_at,
                        now,
                    )
                    .await?
                    {
                        for account in accounts {
                            changed.insert((provider.clone(), account.clone(), Window::Weekly));
                        }
                    }
                }
                for (provider, account, name, observed_at) in &final_report.plans {
                    if crate::quota_lifecycle::is_named_pair_in_tx(
                        &mut *conn, owner, provider, account,
                    )
                    .await?
                    {
                        continue;
                    }
                    if limits::record_plan_in_tx(
                        &mut *conn,
                        provider,
                        account,
                        name,
                        *observed_at,
                        now,
                    )
                    .await?
                    {
                        for window in [
                            Window::FiveHour,
                            Window::Weekly,
                            Window::Monthly,
                            Window::WeeklyFable,
                        ] {
                            changed.insert((provider.clone(), account.clone(), window));
                        }
                    }
                }
                for (provider, account, window) in &changed {
                    limits::emit_changed(
                        &mut *conn,
                        owner,
                        provider,
                        account,
                        *window,
                        Uuid::now_v7(),
                    )
                    .await?;
                }
                for (provider, account, at) in &final_report.absences {
                    if crate::quota_lifecycle::is_named_pair_in_tx(
                        &mut *conn, owner, provider, account,
                    )
                    .await?
                    {
                        continue;
                    }
                    limits::record_absence_in_tx(
                        &mut *conn,
                        owner,
                        provider,
                        account,
                        Window::FiveHour,
                        *at,
                        Uuid::now_v7(),
                    )
                    .await?;
                }
                let mut has_credentials = false;
                for (provider, expires_at, observed_at) in &final_report.credentials {
                    if !metadata_accounts.contains_key(provider) {
                        continue;
                    }
                    limits::record_credential_in_tx(
                        &mut *conn,
                        machine_id,
                        provider,
                        *expires_at,
                        *observed_at,
                        now,
                    )
                    .await?;
                    has_credentials = true;
                }
                if unmapped > 0 {
                    events::append(
                        &mut *conn,
                        NewEvent {
                            scope: Scope::Conversations { owner_id: owner },
                            kind: "limit_observation_unmapped",
                            conversation_id: None,
                            execution_id: None,
                            payload: json!({"machine_id":machine_id,"count":unmapped}),
                            correlation_id: Uuid::now_v7(),
                        },
                    )
                    .await?;
                }
                // Короткое финальное решение: все ожидания базы (блокировки строк,
                // advisory, чтение provider_status в emit_changed) уже окончены.
                let gate = match (&registry, connection_id) {
                    (Some(reg), Some(conn_id)) => {
                        let Some(gate) = reg.lock_authority(machine_id, conn_id).await else {
                            return Ok(AttemptOutcome {
                                changed: BTreeSet::new(),
                                unmapped: 0,
                                has_credentials: false,
                                gate: None,
                                retry: false,
                                pending: false,
                                disconnected: true,
                            });
                        };
                        let current =
                            live_limits_scope(registry.as_ref(), machine_id, connection_id);
                        if wire
                            && matches!(
                                &current,
                                LiveLimitsScope::Scoped(scope) if scope.report_sync_pending
                            )
                        {
                            drop(gate);
                            return Ok(AttemptOutcome {
                                changed: BTreeSet::new(),
                                unmapped: 0,
                                has_credentials: false,
                                gate: None,
                                retry: false,
                                pending: true,
                                disconnected: false,
                            });
                        }
                        let same = matches!(
                            (&scope_after_advisory, &current),
                            (LiveLimitsScope::Scoped(expected), LiveLimitsScope::Scoped(now))
                                if expected == now
                        );
                        if !same {
                            drop(gate);
                            return Ok(AttemptOutcome {
                                changed: BTreeSet::new(),
                                unmapped: 0,
                                has_credentials: false,
                                gate: None,
                                retry: true,
                                pending: false,
                                disconnected: false,
                            });
                        }
                        Some(gate)
                    }
                    _ => None,
                };
                Ok(AttemptOutcome {
                    changed,
                    unmapped,
                    has_credentials,
                    gate,
                    retry: false,
                    pending: false,
                    disconnected: false,
                })
            }
            .await;
            let outcome = match outcome {
                Ok(value) => value,
                Err(error) => {
                    let _ = tx.rollback().await;
                    return Err(match error {
                        sqlx::Error::InvalidArgument(_) => {
                            tonic::Status::invalid_argument("limits_report_invalid")
                        }
                        _ => tonic::Status::internal("limits_report_database"),
                    });
                }
            };
            if outcome.pending {
                let _ = tx.rollback().await;
                let Some(connection_id) = connection_id else {
                    return Ok(());
                };
                let Some(registry) = &registry else {
                    return Ok(());
                };
                match registry.wait_report_sync(machine_id, connection_id).await {
                    crate::session::ReportSyncWait::Ready => {
                        attempt = attempt.saturating_sub(1);
                        continue;
                    }
                    crate::session::ReportSyncWait::Gone => return Ok(()),
                }
            }
            if outcome.retry && attempt < 3 {
                let _ = tx.rollback().await;
                continue;
            }
            if outcome.retry || outcome.disconnected {
                let _ = tx.rollback().await;
                return Ok(());
            }
            if let Err(error) = tx.commit().await {
                drop(outcome.gate);
                return Err(if matches!(error, sqlx::Error::InvalidArgument(_)) {
                    tonic::Status::invalid_argument("limits_report_invalid")
                } else {
                    tonic::Status::internal("limits_report_database")
                });
            }
            drop(outcome.gate);
            crate::scheduler::notify_pool(&self.pool);
            if outcome.has_credentials
                && let Err(error) = crate::notify::credential_expiry_sweep(&self.pool).await
            {
                tracing::warn!(kind = "credential_push_failed", reason = %error, "credential push failed");
            }
            self.ignored.fetch_add(outcome.unmapped, Ordering::Relaxed);
            if let Some(registry) = &self.registry {
                let pairs: BTreeSet<_> = outcome.changed.iter().map(|(p, a, _)| (p, a)).collect();
                for (provider, account) in pairs {
                    if limits::push_limits_snapshot(&self.pool, registry, provider, account)
                        .await
                        .is_err()
                    {
                        tracing::warn!(
                            kind = "limits_snapshot_push_failed",
                            "limits snapshot push failed"
                        );
                    }
                }
            }
            return Ok(());
        }
    }

    async fn finish_limits_intake(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        intake: LimitsIntake,
    ) -> Result<(), tonic::Status> {
        #[cfg(feature = "testkit")]
        let first_observed_ms = intake
            .report
            .observations
            .first()
            .map(|item| item.observed_machine_ms);
        #[cfg(feature = "testkit")]
        let reached = self
            .limits_report_completions
            .take_reached(connection_id, first_observed_ms);
        #[cfg(feature = "testkit")]
        let completion = self
            .limits_report_completions
            .take(connection_id, first_observed_ms);
        #[cfg(feature = "testkit")]
        if let Some(reached) = reached {
            let _ = reached.send(());
        }
        let result = self
            .apply_limits_intake(machine_id, Some(connection_id), intake)
            .await;
        #[cfg(feature = "testkit")]
        if let Some(completion) = completion {
            let _ = completion.send(result.as_ref().map(|_| ()).map_err(tonic::Status::code));
        }
        result
    }
}

impl Ingest {
    async fn apply_machine_report(
        &self,
        machine_id: Uuid,
        origin: crate::machine_info::ReportOrigin<'_>,
        report: canterlot_proto::worker::v1::MachineReport,
    ) -> Result<(), tonic::Status> {
        let owner: Uuid = sqlx::query_scalar("select owner_id from machines where id=$1")
            .bind(machine_id)
            .fetch_one(&self.pool)
            .await
            .inspect_err(note_database)
            .map_err(|_| tonic::Status::internal("machine_report_database"))?;
        let negotiated = match &origin {
            crate::machine_info::ReportOrigin::Control { registry, link } => {
                let Some(capabilities) = registry.capabilities_for_report(machine_id, *link) else {
                    return Ok(());
                };
                capabilities
            }
            crate::machine_info::ReportOrigin::Direct(_) => Vec::new(),
        };
        let released = crate::machine_info::apply_report_with_origin(
            &self.pool,
            owner,
            machine_id,
            &report,
            &negotiated,
            Uuid::now_v7(),
            origin,
        )
        .await
        .inspect_err(note_database)
        .map_err(|_| tonic::Status::internal("machine_report_database"))?;
        // Смена метки учётной записи сняла удержания: очереди этих разговоров снова идут.
        if let Some(dispatcher) = &self.dispatcher {
            for id in released {
                dispatcher.trigger(id);
            }
        }
        Ok(())
    }
}

#[tonic::async_trait]
impl crate::grpc::Ingest for Ingest {
    async fn reconcile(
        &self,
        machine_id: Uuid,
        report: ReconcileReport,
    ) -> Result<(), tonic::Status> {
        Ingest::reconcile(self, machine_id, &report)
            .await
            .map_err(|error| match error {
                IngestError::Busy => tonic::Status::unavailable(error.to_string()),
                IngestError::InvalidRecord => tonic::Status::invalid_argument(error.to_string()),
                _ => tonic::Status::internal(error.to_string()),
            })
    }

    async fn machine_report_commit(
        &self,
        machine_id: Uuid,
        link: crate::session::ReportLink,
        report: canterlot_proto::worker::v1::MachineReport,
    ) -> Result<(), tonic::Status> {
        let registry = self
            .registry
            .as_ref()
            .ok_or_else(|| tonic::Status::internal("machine_report_registry_missing"))?;
        let origin = crate::machine_info::ReportOrigin::Control { registry, link };
        self.apply_machine_report(machine_id, origin, report).await
    }

    async fn machine_report_snapshot(
        &self,
        machine_id: Uuid,
        link: crate::session::ReportLink,
    ) -> Result<(), tonic::Status> {
        let owner: Uuid = sqlx::query_scalar("select owner_id from machines where id=$1")
            .bind(machine_id)
            .fetch_one(&self.pool)
            .await
            .map_err(|_| tonic::Status::internal("machine_report_database"))?;
        if let Some(registry) = &self.registry
            && registry
                .legacy_control_channel_for_connection(machine_id, link)
                .is_some()
        {
            let pushed =
                crate::limits::push_machine_snapshot(&self.pool, registry, machine_id, link).await;
            if registry.report_link_is_current(machine_id, link) {
                crate::bus::EventBus::local().publish(
                    &format!("owner:{owner}:conversations"),
                    "limits_providers_changed",
                    0,
                );
            }
            pushed.map_err(|_| tonic::Status::internal("limits_snapshot_database"))?;
        }
        Ok(())
    }

    async fn machine_report_snapshot_retry(
        &self,
        machine_id: Uuid,
        link: crate::session::ReportLink,
    ) -> Result<(), tonic::Status> {
        if let Some(registry) = &self.registry {
            crate::limits::push_retry_snapshots(&self.pool, registry, machine_id, link)
                .await
                .map_err(|_| tonic::Status::internal("limits_snapshot_database"))?;
        }
        Ok(())
    }

    fn machine_report_snapshot_retry_pending(
        &self,
        machine_id: Uuid,
        link: crate::session::ReportLink,
    ) -> bool {
        self.registry
            .as_ref()
            .is_some_and(|registry| registry.has_snapshot_retries(machine_id, link))
    }

    fn machine_report_snapshot_pending(
        &self,
        machine_id: Uuid,
        link: crate::session::ReportLink,
    ) -> bool {
        self.registry
            .as_ref()
            .is_some_and(|registry| registry.report_sync_pending(machine_id, link))
    }

    async fn machine_report(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        report: canterlot_proto::worker::v1::MachineReport,
    ) -> Result<(), tonic::Status> {
        let Some(registry) = &self.registry else {
            return self
                .apply_machine_report(
                    machine_id,
                    crate::machine_info::ReportOrigin::Direct(Some(connection_id)),
                    report,
                )
                .await;
        };
        let Some(link) = registry.report_link(machine_id, connection_id) else {
            return Ok(());
        };
        <Self as crate::grpc::Ingest>::machine_report_commit(self, machine_id, link, report)
            .await?;
        <Self as crate::grpc::Ingest>::machine_report_snapshot(self, machine_id, link).await
    }

    async fn machine_metrics(
        &self,
        machine_id: Uuid,
        metrics: canterlot_proto::worker::v1::MachineMetrics,
        sample: crate::machine_info::SampleTime,
    ) -> Result<(), tonic::Status> {
        let owner: Uuid = sqlx::query_scalar("select owner_id from machines where id=$1")
            .bind(machine_id)
            .fetch_one(&self.pool)
            .await
            .map_err(|_| tonic::Status::internal("machine_metrics_database"))?;
        crate::machine_info::apply_metrics_with_registry(
            &self.pool,
            owner,
            machine_id,
            &metrics,
            self.registry.as_ref(),
            sample,
            Uuid::now_v7(),
        )
        .await
        .map_err(|_| tonic::Status::internal("machine_metrics_database"))?;
        Ok(())
    }
    async fn jobs_report(
        &self,
        machine_id: Uuid,
        report: canterlot_proto::worker::v1::JobsReport,
    ) -> Result<(), tonic::Status> {
        crate::db::in_tx(&self.pool, move |conn| {
            Box::pin(async move {
                crate::inplace_jobs::facts::apply_report(conn, machine_id, &report, Uuid::now_v7())
                    .await
            })
        })
        .await
        .map_err(|_: sqlx::Error| tonic::Status::internal("jobs_report_database"))
    }
    async fn job_log_chunk(
        &self,
        machine_id: Uuid,
        chunk: canterlot_proto::worker::v1::JobLogChunk,
    ) -> Result<(), tonic::Status> {
        crate::db::in_tx(&self.pool, move |conn| {
            Box::pin(async move {
                crate::inplace_jobs::facts::apply_chunk(conn, machine_id, &chunk).await
            })
        })
        .await
        .map_err(|_: sqlx::Error| tonic::Status::internal("job_log_database"))
    }
    async fn lease_state(
        &self,
        machine_id: Uuid,
        state: canterlot_proto::worker::v1::LeaseState,
    ) -> Result<(), tonic::Status> {
        let owner: Uuid = sqlx::query_scalar("select owner_id from machines where id=$1")
            .bind(machine_id)
            .fetch_one(&self.pool)
            .await
            .map_err(|_| tonic::Status::internal("machine_lease_database"))?;
        crate::leases::apply(
            &self.pool,
            owner,
            machine_id,
            &state,
            self.registry.as_ref(),
            Uuid::now_v7(),
        )
        .await
        .map_err(|_| tonic::Status::internal("machine_lease_database"))?;
        Ok(())
    }
    async fn machine_watch(
        &self,
        machine_id: Uuid,
        watch: canterlot_proto::worker::v1::MachineWatch,
    ) -> Result<(), tonic::Status> {
        let owner: Uuid = sqlx::query_scalar("select owner_id from machines where id=$1")
            .bind(machine_id)
            .fetch_one(&self.pool)
            .await
            .map_err(|_| tonic::Status::internal("machine_watch_database"))?;
        crate::machine_watch::apply(
            &self.pool,
            owner,
            machine_id,
            &watch,
            self.registry.as_ref(),
            Uuid::now_v7(),
        )
        .await
        .map_err(|_| tonic::Status::internal("machine_watch_database"))?;
        Ok(())
    }
    async fn limits_report(
        &self,
        machine_id: Uuid,
        report: canterlot_proto::worker::v1::LimitsReport,
    ) -> Result<(), tonic::Status> {
        let intake = capture_limits_intake(self.registry.as_ref(), machine_id, None, report, false);
        self.apply_limits_intake(machine_id, None, intake).await
    }
    async fn limits_report_on_connection(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        report: canterlot_proto::worker::v1::LimitsReport,
    ) -> Result<(), tonic::Status> {
        let intake = capture_limits_intake(
            self.registry.as_ref(),
            machine_id,
            Some(connection_id),
            report,
            false,
        );
        self.finish_limits_intake(machine_id, connection_id, intake)
            .await
    }
    async fn limits_report_intake_on_connection(
        &self,
        machine_id: Uuid,
        connection_id: Uuid,
        intake: LimitsIntake,
    ) -> Result<(), tonic::Status> {
        self.finish_limits_intake(machine_id, connection_id, intake)
            .await
    }
    async fn cj_records(
        &self,
        machine_id: Uuid,
        credential: &[u8],
        records: JournalRecords,
    ) -> Result<canterlot_proto::worker::v1::JournalRangeAck, tonic::Status> {
        #[cfg(feature = "fault-injection")]
        {
            self.faults.batch(records.clone());
            self.faults
                .pause(crate::fault_injection::Point::BeforeCjCommit)
                .await;
        }
        self.range_ack(machine_id, credential, JournalKind::Cj, records)
            .await
    }

    async fn sj_records(
        &self,
        machine_id: Uuid,
        credential: &[u8],
        records: JournalRecords,
    ) -> Result<canterlot_proto::worker::v1::JournalRangeAck, tonic::Status> {
        #[cfg(feature = "fault-injection")]
        {
            self.faults.batch(records.clone());
            self.faults.pause_sj_batch().await;
        }
        self.range_ack(machine_id, credential, JournalKind::Sj, records)
            .await
    }
}

async fn owned_execution(
    conn: &mut PgConnection,
    machine_id: Uuid,
    execution_id: Uuid,
    generation: Option<u64>,
) -> Result<Option<ExecutionRef>, IngestError> {
    let generation = generation
        .map(i64::try_from)
        .transpose()
        .map_err(|_| IngestError::InvalidRecord)?;
    let conversation: Option<Uuid> = sqlx::query_scalar("select e.conversation_id from executions e join conversations c on c.id = e.conversation_id where e.id = $1 and c.machine_id = $2 and ($3::bigint is null or e.generation = $3)")
        .bind(execution_id).bind(machine_id).bind(generation).fetch_optional(conn).await?;
    Ok(conversation.map(|conversation_id| ExecutionRef {
        execution_id,
        conversation_id,
        machine_id,
    }))
}

async fn execution_event(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    kind: &'static str,
    payload: serde_json::Value,
    correlation_id: Uuid,
) -> Result<(), IngestError> {
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: run.conversation_id,
            },
            kind,
            conversation_id: Some(run.conversation_id),
            execution_id: Some(run.execution_id),
            payload,
            correlation_id,
        },
    )
    .await?;
    Ok(())
}

async fn apply_withdraw_refused(
    conn: &mut PgConnection,
    machine_id: Uuid,
    journal_kind: JournalKind,
    journal_execution: Option<Uuid>,
    fact: &WithdrawRefused,
) -> Result<bool, IngestError> {
    let command_id = parse_id(&fact.command_id)?;
    let dispatch_attempt = attempt(fact.dispatch_attempt)?;
    let Some(target) = command(conn, machine_id, command_id).await? else {
        return Ok(true);
    };
    let result = json!({"refused": sanitize_reason(&fact.reason)});
    if target.kind == "withdraw_input" {
        if target.dispatch_attempt == dispatch_attempt {
            sqlx::query(
                "update commands set delivery_state = 'completed', completed_at = now(), result = $2
                 where id = $1 and dispatch_attempt = $3 and delivery_state <> 'completed'",
            )
            .bind(command_id)
            .bind(result)
            .bind(dispatch_attempt)
            .execute(conn)
            .await?;
        }
        return Ok(false);
    }

    let Some(execution_id) = target.execution_id else {
        return Ok(true);
    };
    if !matches!(target.kind.as_str(), "deliver_input" | "go_input")
        || target.dispatch_attempt != dispatch_attempt
        || (journal_kind == JournalKind::Sj && journal_execution != Some(execution_id))
    {
        return Ok(true);
    }

    // Выдача отзыва и повторная выдача ввода меняют те же команды под замком очереди.
    let conversation_id: Option<Uuid> = sqlx::query_scalar(
        "select q.conversation_id from queue_state q
          join executions e on e.conversation_id = q.conversation_id
          join conversations conv on conv.id = q.conversation_id
         where e.id = $1 and conv.machine_id = $2 for update of q",
    )
    .bind(execution_id)
    .bind(machine_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(conversation_id) = conversation_id else {
        return Ok(true);
    };

    // Сопровождение ссылается на попытку ввода. Завершённый выданный отзыв
    // тоже участвует в выборе, иначе повтор отказа мог бы погасить новый отзыв.
    let changed = sqlx::query(
        "with delivery as (
             select t.id, t.execution_generation from commands t join executions e on e.id = t.execution_id
             where t.id = $1 and t.machine_id = $2 and t.dispatch_attempt = $3
               and t.execution_id = $4 and t.conversation_id = $5
               and t.execution_generation = e.generation
               and t.kind in ('deliver_input', 'go_input')
             for update of t
         ), candidates as (
             select w.id from commands w join delivery t on w.target_command_id = t.id
             where w.kind = 'withdraw_input' and w.machine_id = $2
               and w.execution_id = $4 and w.conversation_id = $5
               and w.execution_generation = t.execution_generation
               and w.dispatch_claimed_at is not null
               and w.payload @> jsonb_build_object('target_command_id', $1::uuid, 'target_dispatch_attempt', $3::int)
             limit 2
         )
         update commands set delivery_state = 'completed', completed_at = now(), result = $6
         where id in (select id from candidates) and (select count(*) from candidates) = 1
           and delivery_state in ('pending', 'stored_on_machine') and dispatch_claimed_at is not null",
    )
    .bind(command_id)
    .bind(machine_id)
    .bind(dispatch_attempt)
    .bind(execution_id)
    .bind(conversation_id)
    .bind(result)
    .execute(conn)
    .await?
    .rows_affected();
    Ok(changed == 0)
}

async fn apply_journal_body(
    conn: &mut PgConnection,
    machine_id: Uuid,
    kind: JournalKind,
    position: native_journal::Position<'_>,
    body: &Body,
    correlation_id: Uuid,
    execution_id: &mut Option<Uuid>,
) -> Result<Option<bool>, IngestError> {
    let journal_id = position.journal;
    if let Body::WithdrawRefused(fact) = body {
        return apply_withdraw_refused(conn, machine_id, kind, *execution_id, fact)
            .await
            .map(Some);
    }
    let attachment = match body {
        Body::AttachmentReady(fact) => Some((
            fact.command_id.as_str(),
            fact.dispatch_attempt,
            fact.attachment_id.as_str(),
            "ready",
            None,
            None,
        )),
        Body::AttachmentFailed(fact) => Some((
            fact.command_id.as_str(),
            fact.dispatch_attempt,
            fact.attachment_id.as_str(),
            if fact.retryable { "pending" } else { "failed" },
            Some(sanitize_reason(&fact.reason)),
            Some(fact.retryable),
        )),
        _ => None,
    };
    if let Some((command, dispatch_attempt, attachment, state, reason, retryable)) = attachment {
        if kind != JournalKind::Cj {
            return Err(IngestError::InvalidRecord);
        }
        let command = parse_id(command)?;
        let attachment = parse_id(attachment)?;
        let dispatch_attempt = attempt(dispatch_attempt)?;
        let conversation: Option<Uuid> = sqlx::query_scalar(
            "select q.conversation_id from queue_state q
             join conversations conv on conv.id=q.conversation_id
             join commands c on c.conversation_id=q.conversation_id
             where c.id=$1 and c.machine_id=$2 and conv.machine_id=$2
               and c.kind in ('deliver_input','go_input') for update of q",
        )
        .bind(command)
        .bind(machine_id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(conversation_id) = conversation else {
            return Ok(Some(true));
        };
        let target: Option<(Uuid, Option<Uuid>)> = sqlx::query_as(
            "select i.id,c.execution_id from inputs i
             join commands c on c.id=i.command_id
             join input_attachments ia on ia.input_id=i.id
             where c.id=$1 and c.dispatch_attempt=$2 and ia.attachment_id=$3
               and i.state not in ('cancelled','rejected')",
        )
        .bind(command)
        .bind(dispatch_attempt)
        .bind(attachment)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((input_id, execution_id)) = target else {
            return Ok(Some(true));
        };
        let changed = sqlx::query(
            "update input_attachments set machine_state=$3,machine_reason=$4,retryable=$5,
                updated_at=clock_timestamp()
             where input_id=$1 and attachment_id=$2
               and (machine_state,machine_reason,retryable) is distinct from ($3,$4,$5)",
        )
        .bind(input_id)
        .bind(attachment)
        .bind(state)
        .bind(&reason)
        .bind(retryable)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if changed > 0 {
            events::append(
                conn,
                NewEvent {
                    scope: Scope::Conversation {
                        id: conversation_id,
                    },
                    kind: "attachment_state_changed",
                    conversation_id: Some(conversation_id),
                    execution_id,
                    payload: json!({"input_id":input_id,"attachment_id":attachment,
                    "machine_state":state,"machine_reason":reason}),
                    correlation_id,
                },
            )
            .await?;
        }
        return Ok(Some(false));
    }
    // Доказательство даёт только управляющая служба: журнал сопровождения его не заменит.
    if let Body::ExecutionState(fact) = body
        && fact.outcome == canterlot_proto::OWNER_RECLAIMED
    {
        if kind != JournalKind::Cj {
            return Ok(Some(true));
        }
        return apply_owner_reclaimed(conn, machine_id, fact, correlation_id)
            .await
            .map(Some);
    }
    if let Body::JournalOpened(fact) = body {
        if kind != JournalKind::Sj || position.seq != 1 {
            return Err(IngestError::InvalidRecord);
        }
        let opened = parse_id(&fact.execution_id)?;
        owned_execution(conn, machine_id, opened, Some(fact.generation))
            .await?
            .ok_or(IngestError::ForeignExecution)?;
        sqlx::query("update journal_cursors set execution_id = $2 where journal_id = $1")
            .bind(journal_id)
            .bind(opened)
            .execute(&mut *conn)
            .await?;
        if execution_id.is_none() {
            native_journal::observe_start(conn, machine_id, opened, position, body).await?;
        }
        *execution_id = Some(opened);
        return Ok(Some(false));
    }
    if kind == JournalKind::Sj
        && let Body::ExecutionState(fact) = body
    {
        let target = parse_id(&fact.execution_id)?;
        if *execution_id == Some(target) {
            native_journal::observe_start(conn, machine_id, target, position, body).await?;
        } else if crate::go_native_approval::execution_pinned(conn, target).await? {
            // Чужой SJ не вправе менять и общее состояние закреплённого исполнения.
            return Ok(Some(true));
        }
    }
    // Отметка вместо записи, не влезшей в пакет, не знает исполнения: его знает журнал.
    if let Body::AdapterDiagnostic(fact) = body
        && kind == JournalKind::Sj
        && Uuid::parse_str(&fact.execution_id).is_ok_and(|id| id.is_nil())
    {
        let Some(execution) = *execution_id else {
            return Ok(Some(true));
        };
        let Some(run) = owned_execution(conn, machine_id, execution, None).await? else {
            return Ok(Some(true));
        };
        execution_event(
            conn,
            &run,
            "adapter_diagnostic",
            diagnostic_payload(fact),
            correlation_id,
        )
        .await?;
        return Ok(Some(false));
    }
    if !matches!(
        body,
        Body::BlockStarted(_)
            | Body::BlockDelta(_)
            | Body::BlockFinal(_)
            | Body::BlockIncomplete(_)
            | Body::BlockMedia(_)
            | Body::BlockFile(_)
            | Body::PhaseChanged(_)
            | Body::JournalClosed(_)
            | Body::RequestOpened(_)
            | Body::RequestClosed(_)
            | Body::DecisionTransmissionStarted(_)
            | Body::DecisionApplied(_)
            | Body::DecisionNotApplied(_)
            | Body::DecisionUnconfirmed(_)
            | Body::TodoUpdated(_)
            | Body::BackgroundWorkChanged(_)
            | Body::CompactionEvent(_)
            | Body::ContextProgress(_)
            | Body::PromptSuggested(_)
            | Body::GoalChanged(_)
            | Body::SessionStuck(_)
    ) {
        return Ok(None);
    }
    if kind == JournalKind::Cj {
        // Управляющая служба пишет в CJ отказ по решению, когда исполнение его уже не примет.
        let decision = match body {
            Body::DecisionApplied(fact) => Some((&fact.request_id, &fact.decision_id)),
            Body::DecisionNotApplied(fact) => Some((&fact.request_id, &fact.decision_id)),
            Body::DecisionUnconfirmed(fact) => Some((&fact.request_id, &fact.decision_id)),
            _ => None,
        };
        if let Some((request_id, decision_id)) = decision {
            let Some(run) = decision_execution(conn, machine_id, request_id, decision_id).await?
            else {
                return Ok(Some(true));
            };
            sqlx::query(
                "select conversation_id from queue_state where conversation_id = $1 for update",
            )
            .bind(run.conversation_id)
            .execute(&mut *conn)
            .await?;
            let ignored = match body {
                Body::DecisionApplied(fact) => {
                    apply_decision_applied(conn, &run, fact, correlation_id).await?
                }
                Body::DecisionNotApplied(fact) => {
                    apply_decision_not_applied(conn, &run, fact, correlation_id).await?
                }
                Body::DecisionUnconfirmed(fact) => {
                    apply_decision_unconfirmed(conn, &run, fact, correlation_id).await?
                }
                _ => unreachable!("decision fact"),
            };
            return Ok(Some(ignored));
        }
    }
    if kind != JournalKind::Sj {
        return Err(IngestError::InvalidRecord);
    }
    let execution_id = (*execution_id).ok_or(IngestError::InvalidRecord)?;
    let run = owned_execution(conn, machine_id, execution_id, None)
        .await?
        .ok_or(IngestError::ForeignExecution)?;
    if let Body::BlockFile(fact) = body {
        return crate::media::attach_file_in_tx(conn, &run, fact, correlation_id)
            .await
            .map(Some)
            .map_err(pilot_error);
    }
    if let Body::BlockMedia(fact) = body {
        return crate::media::attach_in_tx(conn, &run, fact, correlation_id)
            .await
            .map(Some)
            .map_err(pilot_error);
    }
    if let Body::TodoUpdated(fact) = body {
        if parse_id(&fact.execution_id)? != run.execution_id {
            return Err(IngestError::ForeignExecution);
        }
        return crate::todos::apply(conn, &run, fact, correlation_id)
            .await
            .map(Some)
            .map_err(pilot_error);
    }
    if let Body::PromptSuggested(fact) = body {
        if parse_id(&fact.execution_id)? != run.execution_id {
            return Err(IngestError::ForeignExecution);
        }
        return crate::prompt_suggestions::apply(conn, &run, fact, correlation_id)
            .await
            .map(Some)
            .map_err(pilot_error);
    }
    if let Body::McpServersChanged(fact) = body {
        if parse_id(&fact.execution_id)? != run.execution_id {
            return Err(IngestError::ForeignExecution);
        }
        let servers: Vec<serde_json::Value> = fact
            .servers
            .iter()
            .map(|server| {
                serde_json::json!({
                    "name": server.name.chars().take(128).collect::<String>(),
                    "status": server.status.chars().take(64).collect::<String>(),
                })
            })
            .collect();
        sqlx::query("update conversations set mcp_servers=$2 where id=$1")
            .bind(run.conversation_id)
            .bind(serde_json::Value::Array(servers))
            .execute(&mut *conn)
            .await?;
        return Ok(Some(false));
    }

    if let Body::GoalChanged(fact) = body {
        if parse_id(&fact.execution_id)? != run.execution_id {
            return Err(IngestError::ForeignExecution);
        }
        return crate::goals::apply(conn, &run, fact, correlation_id)
            .await
            .map(Some)
            .map_err(pilot_error);
    }
    if let Body::BackgroundWorkChanged(fact) = body {
        if parse_id(&fact.execution_id)? != run.execution_id {
            return Err(IngestError::ForeignExecution);
        }
        return crate::background_tasks::apply(conn, &run, fact, correlation_id)
            .await
            .map(Some)
            .map_err(pilot_error);
    }
    if let Body::SessionStuck(fact) = body {
        if parse_id(&fact.execution_id)? != run.execution_id {
            return Err(IngestError::ForeignExecution);
        }
        crate::delivery::control::on_session_stuck_in_tx(conn, &run, correlation_id).await?;
        return Ok(Some(false));
    }
    if let Body::CompactionEvent(fact) = body {
        return crate::compactions::apply_event(conn, &run, fact, correlation_id)
            .await
            .map(Some)
            .map_err(pilot_error);
    }
    if let Body::ContextProgress(fact) = body {
        return crate::compactions::apply_progress(conn, &run, fact, correlation_id)
            .await
            .map(Some)
            .map_err(pilot_error);
    }
    match body {
        Body::RequestOpened(fact) => {
            return apply_request_opened(conn, &run, fact, correlation_id)
                .await
                .map(Some);
        }
        Body::RequestClosed(fact) => {
            return apply_request_closed(conn, &run, fact, correlation_id)
                .await
                .map(Some);
        }
        Body::DecisionTransmissionStarted(fact) => {
            return apply_decision_transmission_started(conn, &run, fact, correlation_id)
                .await
                .map(Some);
        }
        Body::DecisionApplied(fact) => {
            return apply_decision_applied(conn, &run, fact, correlation_id)
                .await
                .map(Some);
        }
        Body::DecisionNotApplied(fact) => {
            return apply_decision_not_applied(conn, &run, fact, correlation_id)
                .await
                .map(Some);
        }
        Body::DecisionUnconfirmed(fact) => {
            return apply_decision_unconfirmed(conn, &run, fact, correlation_id)
                .await
                .map(Some);
        }
        _ => {}
    }
    let outcome = match body {
        Body::BlockStarted(fact) => blocks::start_block(conn, &run, fact, correlation_id).await,
        Body::BlockDelta(fact) => blocks::apply_delta(conn, &run, fact, correlation_id).await,
        Body::BlockFinal(fact) => blocks::finalize(conn, &run, fact, correlation_id).await,
        Body::BlockIncomplete(fact) => blocks::mark_incomplete(conn, &run, fact, correlation_id).await,
        Body::PhaseChanged(fact) => {
            if parse_id(&fact.execution_id)? != run.execution_id { return Err(IngestError::ForeignExecution); }
            sqlx::query("select conversation_id from queue_state where conversation_id = $1 for update")
                .bind(run.conversation_id).execute(&mut *conn).await?;
            let mut detail = json!({"phase":fact.phase,"tool_name":crate::blocks::non_empty(&fact.tool_name),"summary":crate::blocks::non_empty(&fact.summary)});
            let retry = fact.retry.as_ref().and_then(|r| serde_json::to_value(crate::activity::RetryEvidence::from_proto(r)).ok());
            if let Some(retry) = &retry { detail["retry"] = retry.clone(); }
            // Повтор той же фазы — сигнал жизни хода от воркера: он обновляет только
            // `last_event_at` (в `touched`), а отметка начала фазы и поток событий не меняются.
            let repeated: bool = sqlx::query_scalar("select exists(select 1 from executions where id = $1 and state not in ('stopped', 'failed') and phase is not distinct from $2 and phase_detail is not distinct from $3)")
                .bind(run.execution_id).bind(&fact.phase).bind(&detail).fetch_one(&mut *conn).await?;
            if repeated { return Ok(Some(false)); }
            let changed = sqlx::query("update executions set phase = $2, phase_at = clock_timestamp(), phase_detail=$3 where id = $1 and state not in ('stopped', 'failed')")
                .bind(run.execution_id).bind(&fact.phase).bind(&detail).execute(&mut *conn).await?.rows_affected();
            if changed == 0 { return Ok(Some(true)); }
            execution_event(conn, &run, "phase_changed", detail, correlation_id).await?;
            return Ok(Some(false));
        }
        Body::JournalClosed(fact) => {
            if parse_id(&fact.execution_id)? != run.execution_id || owned_execution(conn, machine_id, run.execution_id, Some(fact.generation)).await?.is_none() { return Err(IngestError::ForeignExecution); }
            let generation = i64::try_from(fact.generation).map_err(|_| IngestError::InvalidRecord)?;
            native_terminal::release_in_tx(
                conn,
                &run,
                generation,
                Retirement::SupervisorClosed { journal: journal_id, reason: &fact.reason },
                correlation_id,
            ).await?;
            blocks::close_journal(conn, &run, fact, correlation_id).await?;
            sqlx::query("update journal_cursors set closed = true where journal_id = $1").bind(journal_id).execute(&mut *conn).await?;
            execution_event(conn, &run, "journal_closed", json!({"reason": fact.reason, "generation": fact.generation, "journal_id": journal_id}), correlation_id).await?;
            return Ok(Some(false));
        }
        _ => return Err(IngestError::InvalidRecord),
    }.map_err(pilot_error)?;
    Ok(Some(matches!(outcome, BlockOutcome::Ignored(_))))
}

async fn apply_owner_reclaimed(
    conn: &mut PgConnection,
    machine_id: Uuid,
    fact: &canterlot_proto::worker::v1::ExecutionState,
    correlation_id: Uuid,
) -> Result<bool, IngestError> {
    let execution_id = parse_id(&fact.execution_id)?;
    let Some(run) = owned_execution(conn, machine_id, execution_id, Some(fact.generation)).await?
    else {
        return Ok(true);
    };
    let Some(target) = executions::reclaim_target(conn, run.conversation_id, execution_id).await?
    else {
        return Ok(true);
    };
    apply_execution_fact(
        conn,
        execution_id,
        target,
        Some(canterlot_proto::OWNER_RECLAIMED),
        correlation_id,
        None,
    )
    .await?;
    sqlx::query(
        "update commands set delivery_state = 'completed', completed_at = coalesce(completed_at, now()),
                result = jsonb_build_object('outcome', $3::text)
         where execution_id = $1 and machine_id = $2 and kind = 'resolve_owner_lost'
           and delivery_state <> 'completed'",
    )
    .bind(execution_id)
    .bind(machine_id)
    .bind(canterlot_proto::OWNER_RECLAIMED)
    .execute(&mut *conn)
    .await?;
    Ok(false)
}

/// Исходы, после которых журнал фактов за сопровождение закрывает хаб.
fn ends_without_supervisor(outcome: &str) -> bool {
    matches!(
        outcome,
        "supervisor_died" | "admin_resolved" | "machine_rebooted"
    )
}

/// Факт конца без сопровождения в CJ: очередь ещё не взята, и курсор журнала фактов берётся
/// раньше неё, в обычном порядке — корзина и удаление держат курсор и ждут очередь.
async fn lock_journal_of_a_dead_end(
    conn: &mut PgConnection,
    machine_id: Uuid,
    body: &Body,
) -> Result<(), IngestError> {
    let Body::ExecutionState(fact) = body else {
        return Ok(());
    };
    let ends = matches!(
        fact.state.parse(),
        Ok(ExecutionState::Stopped | ExecutionState::Failed)
    ) && ends_without_supervisor(&fact.outcome);
    let Ok(execution_id) = Uuid::parse_str(&fact.execution_id) else {
        return Ok(());
    };
    if !ends {
        return Ok(());
    }
    sqlx::query(
        "select j.journal_id from journal_cursors j
           join executions e on e.id=j.execution_id
           join conversations c on c.id=e.conversation_id
          where e.id=$1 and c.machine_id=$2 and j.kind='sj' and not j.closed
          order by j.journal_id for update of j",
    )
    .bind(execution_id)
    .bind(machine_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Сопровождение журнал уже не закроет: всё, что от него осталось, воркер отдал раньше итога,
/// поэтому незавершённым блокам ждать больше нечего.
///
/// Вызывающий держит очередь (приём SJ, сверка, CJ после перехода), поэтому курсоры берутся
/// только без ожидания; занятый откатывает транзакцию до повтора. В CJ он уже взят раньше
/// очереди ([`lock_journal_of_a_dead_end`]).
async fn close_dead_journal(
    conn: &mut PgConnection,
    machine_id: Uuid,
    execution_id: Uuid,
    generation: u64,
    outcome: &str,
    correlation_id: Uuid,
) -> Result<(), IngestError> {
    let Some(run) = owned_execution(conn, machine_id, execution_id, None).await? else {
        return Ok(());
    };
    let fact = canterlot_proto::worker::v1::JournalClosed {
        execution_id: execution_id.to_string(),
        generation,
        reason: outcome.into(),
    };
    let complete: bool = sqlx::query_scalar(
        "with held as materialized (
           select journal_id from journal_cursors
            where execution_id=$1 and kind='sj' and not closed for update skip locked
         )
         select (select count(*) from held) = (select count(*) from journal_cursors
            where execution_id=$1 and kind='sj' and not closed)",
    )
    .bind(execution_id)
    .fetch_one(&mut *conn)
    .await?;
    if !complete {
        return Err(IngestError::Busy);
    }
    blocks::close_journal(conn, &run, &fact, correlation_id).await?;
    let closed = sqlx::query_scalar::<_, Uuid>(
        "update journal_cursors set closed = true
         where execution_id = $1 and kind = 'sj' and not closed returning journal_id",
    )
    .bind(execution_id)
    .fetch_all(&mut *conn)
    .await?;
    for journal_id in closed {
        execution_event(
            conn,
            &run,
            "journal_closed",
            json!({"reason": outcome, "generation": generation, "journal_id": journal_id}),
            correlation_id,
        )
        .await?;
    }
    Ok(())
}

/// Исполнение решения из CJ: запрос машины с тем же решением-победителем.
async fn decision_execution(
    conn: &mut PgConnection,
    machine_id: Uuid,
    request_id: &str,
    decision_id: &str,
) -> Result<Option<ExecutionRef>, IngestError> {
    let Ok(decision_id) = Uuid::parse_str(decision_id) else {
        return Ok(None);
    };
    let row: Option<(Uuid, Uuid)> = sqlx::query_as(
        "select r.execution_id, r.conversation_id from requests r
         join conversations c on c.id = r.conversation_id
         where (r.id = $1 or r.native_request_id = $2) and r.winner_decision_id = $3
           and c.machine_id = $4",
    )
    .bind(Uuid::parse_str(request_id).ok())
    .bind(request_id)
    .bind(decision_id)
    .bind(machine_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|(execution_id, conversation_id)| ExecutionRef {
        execution_id,
        conversation_id,
        machine_id,
    }))
}

fn strip_nul(value: &mut Value) {
    match value {
        Value::String(text) if text.contains('\0') => text.retain(|c| c != '\0'),
        Value::Array(items) => items.iter_mut().for_each(strip_nul),
        Value::Object(map) if map.keys().any(|key| key.contains('\0')) => {
            *map = std::mem::take(map)
                .into_iter()
                .map(|(key, mut item)| {
                    strip_nul(&mut item);
                    (key.replace('\0', ""), item)
                })
                .collect();
        }
        Value::Object(map) => map.values_mut().for_each(strip_nul),
        _ => {}
    }
}

async fn apply_request_opened(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    fact: &RequestOpened,
    correlation_id: Uuid,
) -> Result<bool, IngestError> {
    // Карточки одобрения запуска и смены настроек создаёт и закрывает хаб: рабочий
    // журнал не должен ни открывать их, ни переоткрывать, ни подменять payload.
    if !matches!(fact.kind.as_str(), "permission" | "question") {
        return Ok(true);
    }
    if !fact.execution_id.is_empty() && parse_id(&fact.execution_id)? != run.execution_id {
        return Err(IngestError::ForeignExecution);
    }
    // Запрос завершённого исполнения уже не получит решения: карточку не открываем.
    let ended: bool = sqlx::query_scalar(
        "select state in ('stopped', 'failed', 'owner_lost') from executions where id = $1",
    )
    .bind(run.execution_id)
    .fetch_one(&mut *conn)
    .await?;
    if ended {
        return Ok(true);
    }
    let req_uuid = Uuid::parse_str(&fact.request_id).ok();
    let existing: Option<(Uuid, String)> = sqlx::query_as(
        "select id, state from requests where (execution_id = $1 and native_request_id = $2) or ($3 is not null and id = $3)",
    )
    .bind(run.execution_id)
    .bind(&fact.request_id)
    .bind(req_uuid)
    .fetch_optional(&mut *conn)
    .await?;
    let reopened = match &existing {
        Some((id, state)) => {
            if !closed_by_owner_loss(conn, run, *id, state).await? {
                return Ok(true);
            }
            Some(*id)
        }
        None => None,
    };

    let id = reopened.or(req_uuid).unwrap_or_else(Uuid::now_v7);
    let kind = fact
        .kind
        .parse::<crate::requests::RequestKind>()
        .map_err(|_| IngestError::InvalidRecord)?;
    let mut payload_val: Value = if fact.payload_json.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&fact.payload_json).map_err(|_| IngestError::InvalidRecord)?
    };
    // jsonb не принимает \u0000: иначе запись повторялась бы с того же seq вечно.
    strip_nul(&mut payload_val);
    let generation = i64::try_from(fact.generation).map_err(|_| IngestError::InvalidRecord)?;

    if reopened.is_some() {
        // Сопровождение всё ещё ждёт ответа, а прежнее решение до агента не дошло.
        sqlx::query(
            "update requests set state = 'open', winner_decision_id = null, decision_payload = null,
                 idempotency_key = null, updated_at = clock_timestamp()
             where id = $1",
        )
        .bind(id)
        .execute(&mut *conn)
        .await?;
    } else {
        // Явной блокировки разговора нет: пакет SJ уже мог добавить события (шаг 12),
        // а вставка с FK берёт совместимый FOR KEY SHARE.
        sqlx::query(
            "insert into requests (
                id, conversation_id, execution_id, generation,
                kind, native_request_id, state, request_payload,
                created_at, updated_at
            ) values (
                $1, $2, $3, $4,
                $5, $6, 'open', $7,
                clock_timestamp(), clock_timestamp()
            )",
        )
        .bind(id)
        .bind(run.conversation_id)
        .bind(run.execution_id)
        .bind(generation)
        .bind(kind)
        .bind(&fact.request_id)
        .bind(&payload_val)
        .execute(&mut *conn)
        .await?;
    }

    let queue_row: Option<crate::delivery::LockedQueue> =
        sqlx::query_as("select * from queue_state where conversation_id = $1 for update")
            .bind(run.conversation_id)
            .fetch_optional(&mut *conn)
            .await?;

    if let Some(mut queue) = queue_row
        && !queue
            .hold_reasons
            .0
            .contains(&HoldReason::AwaitingUserRequest)
    {
        queue.hold_reasons.0.push(HoldReason::AwaitingUserRequest);
        let revisions = sqlx::query_as(
            "update queue_state set hold_reasons = $2 where conversation_id = $1
             returning auto_resume_arm_revision::text, auto_resume_cancel_revision::text",
        )
        .bind(run.conversation_id)
        .bind(&queue.hold_reasons)
        .fetch_one(&mut *conn)
        .await?;

        let slot = queue.slot().map_err(|_| IngestError::Database)?;
        queue
            .publish(
                conn,
                &slot,
                revisions,
                Some(run.execution_id),
                correlation_id,
            )
            .await?;
    }

    let event = events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: run.conversation_id,
            },
            kind: "request_opened",
            conversation_id: Some(run.conversation_id),
            execution_id: Some(run.execution_id),
            payload: json!({
                "request_id": id,
                "kind": fact.kind,
                "payload": payload_val,
            }),
            correlation_id,
        },
    )
    .await?;
    sqlx::query("update requests set created_seq = $2 where id = $1")
        .bind(id)
        .bind(event.scope_seq)
        .execute(&mut *conn)
        .await?;
    // Повторно открытый запрос пуша не повторяет: ключ — идентификатор запроса.
    crate::notify::on_request_opened_in_tx(conn, run.conversation_id, id).await?;

    Ok(false)
}

/// Запрос закрыт хабом при потере владельца, а не фактом сопровождения.
async fn closed_by_owner_loss(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    request_id: Uuid,
    state: &str,
) -> Result<bool, IngestError> {
    if !matches!(state, "closed_without_decision" | "decision_not_applied") {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "select exists(select 1 from events
         where scope = $1 and execution_id = $2 and kind = 'request_closed'
           and payload->>'request_id' = $3 and payload->>'reason' = 'owner_lost')",
    )
    .bind(
        Scope::Conversation {
            id: run.conversation_id,
        }
        .key(),
    )
    .bind(run.execution_id)
    .bind(request_id.to_string())
    .fetch_one(conn)
    .await?)
}

struct LockedRequest {
    id: Uuid,
    conversation_id: Uuid,
    state: String,
    winner: Option<Uuid>,
}

/// Строка запроса исполнения под блокировкой; очередь разговора уже заблокирована вызывающим.
async fn locked_request(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    request_id: &str,
) -> Result<Option<LockedRequest>, IngestError> {
    let row: Option<(Uuid, Uuid, String, Option<Uuid>)> = sqlx::query_as(
        "select id, conversation_id, state, winner_decision_id from requests
         where (id = $1 or native_request_id = $2) and execution_id = $3
           and kind in ('permission', 'question') for update",
    )
    .bind(Uuid::parse_str(request_id).ok())
    .bind(request_id)
    .bind(run.execution_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(
        row.map(|(id, conversation_id, state, winner)| LockedRequest {
            id,
            conversation_id,
            state,
            winner,
        }),
    )
}

impl LockedRequest {
    /// Факт относится к решению-победителю этого запроса.
    fn won_by(&self, decision_id: &str) -> bool {
        self.winner.is_some() && Uuid::parse_str(decision_id).ok() == self.winner
    }
}

/// Гасит команду доставки решения только этого запроса.
async fn complete_decision_command(
    conn: &mut PgConnection,
    request: &LockedRequest,
    result: Value,
) -> Result<(), IngestError> {
    if let Some(winner) = request.winner {
        crate::requests::complete_decision_command_in_tx(
            conn,
            request.conversation_id,
            request.id,
            winner,
            result,
        )
        .await?;
    }
    Ok(())
}

async fn set_request_state(
    conn: &mut PgConnection,
    request: &LockedRequest,
    state: &str,
) -> Result<(), IngestError> {
    sqlx::query("update requests set state = $2, updated_at = clock_timestamp() where id = $1")
        .bind(request.id)
        .bind(state)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn request_closed_event(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    request: &LockedRequest,
    reason: &str,
    correlation_id: Uuid,
) -> Result<(), IngestError> {
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: request.conversation_id,
            },
            kind: "request_closed",
            conversation_id: Some(request.conversation_id),
            execution_id: Some(run.execution_id),
            payload: json!({
                "request_id": request.id,
                "reason": reason,
            }),
            correlation_id,
        },
    )
    .await?;
    crate::requests::clear_awaiting_hold_in_tx(
        conn,
        request.conversation_id,
        run.execution_id,
        correlation_id,
    )
    .await?;
    Ok(())
}

fn non_empty_reason(reason: &str, fallback: &str) -> String {
    if reason.is_empty() {
        fallback.to_owned()
    } else {
        sanitize_reason(reason)
    }
}

async fn apply_decision_transmission_started(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    fact: &DecisionTransmissionStarted,
    correlation_id: Uuid,
) -> Result<bool, IngestError> {
    let Some(request) = locked_request(conn, run, &fact.request_id).await? else {
        return Ok(true);
    };
    if request.state != "decision_saved" || !request.won_by(&fact.decision_id) {
        return Ok(true);
    }
    set_request_state(conn, &request, "decision_transmitting").await?;
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: request.conversation_id,
            },
            kind: "request_transmitting",
            conversation_id: Some(request.conversation_id),
            execution_id: Some(run.execution_id),
            payload: json!({ "request_id": request.id }),
            correlation_id,
        },
    )
    .await?;
    Ok(false)
}

async fn apply_decision_applied(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    fact: &DecisionApplied,
    correlation_id: Uuid,
) -> Result<bool, IngestError> {
    let Some(request) = locked_request(conn, run, &fact.request_id).await? else {
        return Ok(true);
    };
    if !matches!(
        request.state.as_str(),
        "decision_saved" | "decision_transmitting" | "decision_unconfirmed"
    ) || !request.won_by(&fact.decision_id)
    {
        return Ok(true);
    }
    set_request_state(conn, &request, "decision_applied").await?;
    complete_decision_command(conn, &request, json!({"applied": true})).await?;
    request_closed_event(conn, run, &request, "applied", correlation_id).await?;
    Ok(false)
}

async fn apply_decision_not_applied(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    fact: &DecisionNotApplied,
    correlation_id: Uuid,
) -> Result<bool, IngestError> {
    // Отказ повторно присланной команды ничего не говорит об исходе первой передачи.
    if fact.reason == "already_transmitted" {
        return Ok(true);
    }
    let Some(request) = locked_request(conn, run, &fact.request_id).await? else {
        return Ok(true);
    };
    if !matches!(
        request.state.as_str(),
        "decision_saved" | "decision_transmitting"
    ) || !request.won_by(&fact.decision_id)
    {
        return Ok(true);
    }
    let reason = non_empty_reason(&fact.reason, "not_applied");
    set_request_state(conn, &request, "decision_not_applied").await?;
    complete_decision_command(conn, &request, json!({"applied": false, "reason": reason})).await?;
    request_closed_event(conn, run, &request, &reason, correlation_id).await?;
    Ok(false)
}

async fn apply_request_closed(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    fact: &RequestClosed,
    correlation_id: Uuid,
) -> Result<bool, IngestError> {
    let Some(request) = locked_request(conn, run, &fact.request_id).await? else {
        return Ok(true);
    };
    let reason = non_empty_reason(&fact.reason, "closed");
    match request.state.as_str() {
        "open" => set_request_state(conn, &request, "closed_without_decision").await?,
        // Запрос закрылся на машине раньше, чем решение было передано агенту.
        "decision_saved" => {
            set_request_state(conn, &request, "decision_not_applied").await?;
            complete_decision_command(conn, &request, json!({"applied": false, "reason": reason}))
                .await?;
        }
        _ => return Ok(true),
    }
    request_closed_event(conn, run, &request, &reason, correlation_id).await?;
    Ok(false)
}

async fn apply_decision_unconfirmed(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    fact: &DecisionUnconfirmed,
    correlation_id: Uuid,
) -> Result<bool, IngestError> {
    let Some(request) = locked_request(conn, run, &fact.request_id).await? else {
        return Ok(true);
    };
    if !matches!(
        request.state.as_str(),
        "decision_saved" | "decision_transmitting"
    ) || !request.won_by(&fact.decision_id)
    {
        return Ok(true);
    }
    // Повтор запрещён: команда гасится, поздний факт применения ещё переведёт запрос.
    set_request_state(conn, &request, "decision_unconfirmed").await?;
    complete_decision_command(
        conn,
        &request,
        json!({"applied": null, "reason": non_empty_reason(&fact.reason, "undetermined")}),
    )
    .await?;
    request_closed_event(conn, run, &request, "unconfirmed", correlation_id).await?;
    Ok(false)
}

async fn timed_receipt(
    conn: &mut PgConnection,
    machine_id: Uuid,
    command_id: &str,
    dispatch_attempt: u32,
    receipt: InputReceipt,
    machine_time_ms: u64,
    correlation_id: Uuid,
) -> Result<Option<ApplyOutcome>, IngestError> {
    let command_id = parse_id(command_id)?;
    let dispatch_attempt = attempt(dispatch_attempt)?;
    if command(conn, machine_id, command_id).await?.is_some() {
        let machine_time_ms =
            i64::try_from(machine_time_ms).map_err(|_| IngestError::InvalidRecord)?;
        let outcome = apply_input_receipt_in_tx(
            conn,
            command_id,
            dispatch_attempt,
            receipt.clone(),
            correlation_id,
        )
        .await?;
        store_machine_time_in_tx(
            conn,
            command_id,
            dispatch_attempt,
            &receipt,
            machine_time_ms,
        )
        .await?;
        return Ok(Some(outcome));
    }
    Ok(None)
}

async fn complete_unsuccessful_start(
    conn: &mut PgConnection,
    execution_id: Uuid,
    machine_id: Uuid,
    outcome: &str,
) -> Result<(), IngestError> {
    sqlx::query("update commands set delivery_state = 'completed', completed_at = coalesce(completed_at, now()), result = jsonb_build_object('started', false, 'outcome', $3::text) where execution_id = $1 and machine_id = $2 and kind in ('start_execution','go_start') and delivery_state <> 'completed'")
        .bind(execution_id).bind(machine_id).bind(outcome).execute(conn).await?;
    Ok(())
}
