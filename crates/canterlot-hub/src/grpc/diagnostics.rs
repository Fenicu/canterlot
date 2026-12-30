//! Один идентификатор связывает ошибку БД, завершение потока и запись воркера.
//! В метаданные ответа не попадают ни SQLSTATE, ни детали запроса.
use crate::diagnostics::history::Source;
use canterlot_proto::worker::v1::{DiagnosticAck, DiagnosticBatch};
use sqlx::PgPool;
use std::{future::Future, pin::Pin, time::Duration};
use tonic::Status;
use uuid::Uuid;

pub(super) fn correlate(status: &mut Status) -> Uuid {
    if let Some(id) = status
        .metadata()
        .get("x-correlation-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| Uuid::parse_str(value).ok())
        .filter(|id| !id.is_nil())
    {
        return id;
    }
    let id = Uuid::now_v7();
    status.metadata_mut().insert(
        "x-correlation-id",
        id.to_string().parse().expect("UUID metadata"),
    );
    id
}

pub(super) fn database(
    site: &'static str,
    connection_id: Option<Uuid>,
    error: &sqlx::Error,
    message: &'static str,
) -> Status {
    let mut status = Status::internal(message);
    let correlation_id = correlate(&mut status);
    tracing::warn!(site, %correlation_id, ?connection_id,
        error = %crate::dberr::summary(error), "session database operation failed");
    status
}

// Одна запись без очереди: при занятости воркер повторит тот же номер.
// Будущее принадлежит потоку; обрыв или отмена сразу прекращают ожидание БД.
type Store = Pin<Box<dyn Future<Output = Option<DiagnosticAck>> + Send>>;
#[derive(Default)]
pub(super) struct Lane(Option<Store>);
impl Lane {
    pub fn offer(&mut self, pool: &PgPool, source: &Source, batch: DiagnosticBatch) {
        if self.0.is_some()
            || prost::Message::encoded_len(&batch) > canterlot_proto::diagnostics::MAX_BATCH_BYTES
        {
            return;
        }
        let source = source.clone();
        let pool = pool.clone();
        self.0 = Some(Box::pin(async move {
            match tokio::time::timeout(Duration::from_secs(3), source.ingest(&pool, &batch)).await {
                Ok(Ok(ack)) => Some(ack),
                _ => {
                    tracing::warn!(
                        kind = "diagnostic_store_failed",
                        "diagnostic batch not acknowledged"
                    );
                    None
                }
            }
        }));
    }

    pub async fn next(&mut self) -> Option<DiagnosticAck> {
        let Some(pending) = self.0.as_mut() else {
            return std::future::pending().await;
        };
        let ack = pending.await;
        self.0 = None;
        ack
    }
}

pub(super) fn finish(pool: PgPool, source: Source, reason: &'static str) {
    static CLOSE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(16);
    let Ok(slot) = CLOSE.try_acquire() else {
        tracing::warn!(
            kind = "diagnostic_close_skipped",
            "diagnostic close capacity exhausted"
        );
        return;
    };
    tokio::spawn(async move {
        let _slot = slot;
        if !matches!(
            tokio::time::timeout(Duration::from_secs(3), source.close(&pool, reason)).await,
            Ok(Ok(()))
        ) {
            tracing::warn!(
                kind = "diagnostic_close_failed",
                "diagnostic close unavailable"
            );
        }
    });
}
