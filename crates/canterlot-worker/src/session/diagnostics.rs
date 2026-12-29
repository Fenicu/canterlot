//! Метки места задаёт воркер. Сообщение и метаданные статуса приходят извне,
//! поэтому в ошибку и журнал попадают только известные причины и проверенный UUID.
use super::{Status, Uuid, WorkerError, refused_record};

pub(super) fn failure(site: &'static str, error: WorkerError) -> WorkerError {
    tracing::warn!(site, error_kind = ?error.kind(), "session operation failed");
    error
}

pub(super) fn at(site: &'static str) -> impl FnOnce(WorkerError) -> WorkerError {
    move |error| failure(site, error)
}

pub(super) fn status_error(status: Status) -> WorkerError {
    let message = match status.message() {
        reason if refused_record(reason) => reason,
        reason @ ("database" | "credential_revoked" | "journal_gap" | "capability_missing"
        | "ingest_backlog") => reason,
        _ => "unclassified",
    };
    WorkerError::Hub {
        code: status.code(),
        message: message.to_owned(),
    }
}

pub(super) fn hub_error(site: &'static str) -> impl FnOnce(Status) -> WorkerError {
    move |status| {
        let correlation_id = status
            .metadata()
            .get("x-correlation-id")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| Uuid::parse_str(value).ok())
            .filter(|id| !id.is_nil());
        tracing::warn!(site, code = ?status.code(), ?correlation_id, "hub stream failed");
        status_error(status)
    }
}
