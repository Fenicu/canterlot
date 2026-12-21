//! Новый выпуск canterlot: последний известный, ручная проверка и кнопка обновления.
//!
//! Проверку делает сам хаб и только у compose-установки: PWA показывает выпуск и готовую
//! команду, а сама ничего не скачивает. Обновление — заявка владельца обновлялке в
//! отдельном контейнере; хаб только передаёт версию и показывает ход.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use chrono::Utc;
use utoipa_axum::{router::OpenApiRouter, routes};

use super::{
    AppState,
    auth::{IdempotencyKey, Owner},
    error::{ApiError, ErrorCode, ErrorDetails},
    extract::ApiJson,
};
use crate::updates::{
    ApplyBody, ApplyError, ApplyStateView, ApplyView, ManualError, UpdatesView,
    updater_client::ClientError,
};

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(view))
        .routes(routes!(check))
        .routes(routes!(apply))
        .routes(routes!(request_state))
}

#[utoipa::path(
    get,
    path="/api/v1/hub-release",
    tag="updates",
    responses(
        (status=200,description="Последний выпуск canterlot, отметка проверки, число идущих сессий и состояние обновлялки",body=UpdatesView),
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

#[utoipa::path(
    post,
    path="/api/v1/hub-release/apply",
    tag="updates",
    params(("Idempotency-Key"=String,Header)),
    request_body=ApplyBody,
    responses(
        (status=202,description="Обновление запущено; в ответе номер хода",body=ApplyView),
        (status=400,description="Некорректный запрос или нет ключа идемпотентности",body=super::error::ErrorEnvelope),
        (status=401,description="Требуется сеанс владельца: токен машины не подходит",body=super::error::ErrorEnvelope),
        (status=409,description="Выпуск не последний, обновлялка занята или отказала",body=super::error::ErrorEnvelope)
    )
)]
async fn apply(
    State(state): State<AppState>,
    o: Owner,
    IdempotencyKey(key): IdempotencyKey,
    ApiJson(body): ApiJson<ApplyBody>,
) -> Result<(StatusCode, Json<ApplyView>), ApiError> {
    match state
        .release_check
        .apply(o.owner_id, &key, &body.version)
        .await
    {
        Ok(view) => Ok((StatusCode::ACCEPTED, Json(view))),
        Err(ApplyError::NotLatest) => Err(ApiError::new(ErrorCode::NotLatest)),
        Err(ApplyError::IdempotencyConflict) => Err(ApiError::new(ErrorCode::IdempotencyConflict)),
        Err(ApplyError::Refused { code, detail }) => {
            let mut error = ApiError::new(updater_code(&code));
            if let Some(detail) = detail.filter(|detail| !detail.is_empty()) {
                error = error.with_details(ErrorDetails {
                    detail: Some(detail),
                    ..Default::default()
                });
            }
            Err(error)
        }
        Err(ApplyError::Updater(ClientError::Absent)) => Err(ApiError::new(ErrorCode::NotEnabled)),
        Err(ApplyError::Updater(ClientError::Unavailable)) => {
            Err(ApiError::new(ErrorCode::Unavailable))
        }
        Err(ApplyError::Updater(ClientError::Rejected)) => {
            Err(ApiError::new(ErrorCode::UpdaterRejected))
        }
        Err(ApplyError::Corrupt) => Err(ApiError::new(ErrorCode::Internal)),
        Err(ApplyError::Database(error)) => Err(error.into()),
    }
}

#[utoipa::path(
    get,
    path="/api/v1/hub-release/requests/{request_id}",
    tag="updates",
    params(("request_id"=String,Path,description="Идентификатор заявки или подтверждённый номер хода")),
    responses(
        (status=200,description="Адресное состояние заявки: ревизия, текущая и последняя операции, серверная оценка ожидания",body=ApplyStateView),
        (status=401,description="Требуется вход владельца",body=super::error::ErrorEnvelope),
        (status=404,description="Заявка не найдена",body=super::error::ErrorEnvelope)
    )
)]
async fn request_state(
    State(state): State<AppState>,
    o: Owner,
    Path(request_id): Path<String>,
) -> Result<Json<ApplyStateView>, ApiError> {
    match state
        .release_check
        .request_state(o.owner_id, &request_id)
        .await?
    {
        Some(view) => Ok(Json(view)),
        None => Err(ApiError::new(ErrorCode::NotFound)),
    }
}

/// Код отказа обновлялки; незнакомый (более новая обновлялка) считается недоступной.
fn updater_code(code: &str) -> ErrorCode {
    match code {
        "running" => ErrorCode::Running,
        "half_updated" => ErrorCode::HalfUpdated,
        "downgrade_refused" => ErrorCode::DowngradeRefused,
        "unknown_release" => ErrorCode::UnknownRelease,
        "no_restore" => ErrorCode::NoRestore,
        "environment_mismatch" => ErrorCode::EnvironmentMismatch,
        "low_disk" => ErrorCode::LowDisk,
        "verify_failed" => ErrorCode::VerifyFailed,
        "file_dropped" => ErrorCode::FileDropped,
        "prepare_timeout" => ErrorCode::PrepareTimeout,
        "unavailable" => ErrorCode::Unavailable,
        _ => ErrorCode::Unavailable,
    }
}
