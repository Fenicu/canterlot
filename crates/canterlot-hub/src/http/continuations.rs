//! Настройка «Продолжать после временной ошибки API»: меняет только владелец,
//! GET отдаёт действующую.

use super::{
    AppState,
    auth::{IdempotencyKey, Owner},
    error::ApiError,
    extract::ApiJson,
};
use crate::{
    idempotency,
    session_tools::continuations::{self, ContinuationSettings},
};
use axum::{Json, extract::State};
use utoipa_axum::{router::OpenApiRouter, routes};

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(read, replace))
}

#[utoipa::path(get,path="/api/v1/continuation-settings",tag="conversations",responses((status=200,description="Автоматическое продолжение после временной ошибки API",body=ContinuationSettings)))]
async fn read(State(s): State<AppState>, o: Owner) -> Result<Json<ContinuationSettings>, ApiError> {
    Ok(Json(
        continuations::settings(&mut *s.pool.acquire().await?, o.owner_id).await?,
    ))
}

#[utoipa::path(put,path="/api/v1/continuation-settings",tag="conversations",params(("Idempotency-Key"=String,Header)),request_body=ContinuationSettings,responses((status=200,description="Настройка сохранена; ожидающее продолжение после выключения или смены настройки не срабатывает",body=ContinuationSettings)))]
async fn replace(
    State(s): State<AppState>,
    o: Owner,
    IdempotencyKey(key): IdempotencyKey,
    ApiJson(b): ApiJson<ContinuationSettings>,
) -> Result<Json<ContinuationSettings>, ApiError> {
    let owner = o.owner_id;
    let outcome = idempotency::run_in_tx(
        &s.pool,
        owner,
        &key,
        "put_continuation_settings",
        &b,
        None,
        move |conn| {
            Box::pin(async move {
                Ok::<_, ApiError>(continuations::replace_settings_in_tx(conn, owner, b).await?)
            })
        },
    )
    .await?;
    Ok(Json(outcome.value))
}
