//! Новый выпуск canterlot: последний известный и ручная проверка.
//!
//! Проверку делает сам хаб и только у compose-установки: PWA показывает выпуск и готовую
//! команду, а сама ничего не скачивает.

use axum::{Json, extract::State};
use chrono::Utc;
use utoipa_axum::{router::OpenApiRouter, routes};

use super::{
    AppState,
    auth::Owner,
    error::{ApiError, ErrorCode},
};
use crate::updates::{ManualError, UpdatesView};

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(view))
        .routes(routes!(check))
}

#[utoipa::path(
    get,
    path="/api/v1/hub-release",
    tag="updates",
    responses(
        (status=200,description="Последний выпуск canterlot, отметка проверки и состояние обновлялки",body=UpdatesView),
        (status=401,description="Требуется вход владельца",body=super::error::ErrorEnvelope)
    )
)]
async fn view(State(state): State<AppState>, _o: Owner) -> Result<Json<UpdatesView>, ApiError> {
    Ok(Json(state.release_check.view().await?))
}

#[utoipa::path(
    post,
    path="/api/v1/hub-release/check",
    tag="updates",
    responses(
        (status=200,description="Проверка прошла (удачная или нет); ответ — тот же вид, что у GET",body=UpdatesView),
        (status=401,description="Требуется вход владельца",body=super::error::ErrorEnvelope),
        (status=429,description="Проверку просили меньше минуты назад или ещё не вышел Retry-After",body=super::error::ErrorEnvelope)
    )
)]
async fn check(State(state): State<AppState>, _o: Owner) -> Result<Json<UpdatesView>, ApiError> {
    match state.release_check.manual(Utc::now()).await {
        Ok(()) => Ok(Json(state.release_check.view().await?)),
        Err(ManualError::TooSoon) => Err(ApiError::new(ErrorCode::TooManyRequests)),
        Err(ManualError::Database(error)) => Err(error.into()),
    }
}
