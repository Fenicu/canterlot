//! Безопасное чтение диагностики машины владельцем: та же проекция, что у MCP.
use super::{ApiError, ApiPath, ApiQuery, AppState, ErrorCode, Owner};
use crate::diagnostics::reader::{self, ProjectionError, ProjectionInput};
use axum::{Json, extract::State};
use chrono::Utc;
use serde::Deserialize;
use utoipa::IntoParams;
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

pub(super) fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(diagnostics))
}

#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct DiagnosticsQuery {
    /// Размер страницы хронологии: 1–50, по умолчанию 20.
    pub limit: Option<i64>,
    /// Непрозрачное продолжение `next_cursor` предыдущей страницы.
    pub cursor: Option<String>,
}

#[utoipa::path(
    get,
    path="/api/v1/machines/{id}/diagnostics",
    tag="machines",
    params(("id"=Uuid,Path),DiagnosticsQuery),
    responses(
        (status=200,description="Безопасная диагностика машины и применимость конфигурации",body=reader::MachineDiagnosticsView),
        (status=400,description="Неверный размер страницы или продолжение",body=crate::http::error::ErrorEnvelope),
        (status=404,description="Машины нет у владельца",body=crate::http::error::ErrorEnvelope)
    )
)]
async fn diagnostics(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(q): ApiQuery<DiagnosticsQuery>,
) -> Result<Json<reader::MachineDiagnosticsView>, ApiError> {
    let view = reader::machine_diagnostics(
        &s.pool,
        ProjectionInput {
            owner_id: o.owner_id,
            machine_id: id,
            registry: Some(&s.registry),
            now: Utc::now(),
            limit: q.limit.unwrap_or(reader::DEFAULT_LIMIT),
            cursor: q.cursor.as_deref(),
            stale_after: Some(s.registry.metrics_stale_after()),
        },
    )
    .await
    .map_err(|error| match error {
        ProjectionError::NotFound => ApiError::new(ErrorCode::NotFound),
        ProjectionError::InvalidCursor | ProjectionError::InvalidLimit => {
            ApiError::new(ErrorCode::InvalidRequest)
        }
        ProjectionError::Db(error) => ApiError::from(error),
    })?;
    Ok(Json(view))
}
