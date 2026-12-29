//! Один идентификатор связывает ошибку БД, завершение потока и запись воркера.
//! В метаданные ответа не попадают ни SQLSTATE, ни детали запроса.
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
