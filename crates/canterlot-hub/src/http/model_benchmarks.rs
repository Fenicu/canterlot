//! Справочные данные Artificial Analysis: статус обновления и ручное обновление
//! владельцем. Сам запрос к API делает единственный фоновый цикл, а не обработчик.

use axum::{Json, extract::State};
use utoipa_axum::{router::OpenApiRouter, routes};

use super::{
    AppState,
    auth::Owner,
    error::{ApiError, ErrorCode, ErrorDetails},
};
use crate::model_benchmarks::{self, RefreshOutcome, RefreshRefusal, BenchmarkStatusView};

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(status))
        .routes(routes!(refresh))
}

#[utoipa::path(
    get,
    path="/api/v1/model-benchmarks",
    tag="machines",
    responses(
        (status=200,description="Состояние справочных данных Artificial Analysis",body=BenchmarkStatusView),
        (status=401,description="Требуется вход владельца",body=super::error::ErrorEnvelope)
    )
)]
async fn status(
    State(state): State<AppState>,
    _owner: Owner,
) -> Result<Json<BenchmarkStatusView>, ApiError> {
    Ok(Json(
        model_benchmarks::status(
            &state.pool,
            state.model_benchmarks.enabled(),
            state.model_benchmarks.interval(),
        )
        .await?,
    ))
}

#[utoipa::path(
    post,
    path="/api/v1/model-benchmarks/refresh",
    tag="machines",
    responses(
        (status=200,description="Обновление выполнено или не удалось: код ошибки в last_error",body=BenchmarkStatusView),
        (status=409,description="Обновление запрещено: ключ, недавняя попытка или мало квоты",body=super::error::ErrorEnvelope),
        (status=401,description="Требуется вход владельца",body=super::error::ErrorEnvelope)
    )
)]
async fn refresh(
    State(state): State<AppState>,
    _owner: Owner,
) -> Result<Json<BenchmarkStatusView>, ApiError> {
    match state.model_benchmarks.refresh().await {
        RefreshOutcome::Done(status) => Ok(Json(status)),
        RefreshOutcome::Refused(RefreshRefusal::TooSoon { allowed_at }) => {
            Err(ApiError::new(ErrorCode::BenchmarksRefreshTooSoon).with_details(
                ErrorDetails {
                    retry_at: Some(allowed_at),
                    ..Default::default()
                },
            ))
        }
        RefreshOutcome::Refused(RefreshRefusal::BudgetLow { reset_at }) => {
            Err(ApiError::new(ErrorCode::BenchmarksBudgetLow).with_details(ErrorDetails {
                nearest_reset: reset_at,
                ..Default::default()
            }))
        }
        RefreshOutcome::Refused(RefreshRefusal::Disabled) => {
            Err(ApiError::new(ErrorCode::BenchmarksDisabled))
        }
        RefreshOutcome::Refused(RefreshRefusal::Unavailable) => {
            Err(ApiError::new(ErrorCode::DbUnavailable))
        }
    }
}
