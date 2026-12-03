//! Реестр подписок и настройки показа лимитов: читает и меняет только владелец.

use super::{
    AppState,
    auth::{IdempotencyKey, Owner},
    error::{ApiError, ErrorCode, ErrorDetails},
    extract::ApiJson,
};
use crate::{
    idempotency,
    limit_display::{self, LimitDisplay, LimitDisplayUpdate},
    subscription_registry::{SUBSCRIPTIONS, Subscription},
};
use axum::{Json, extract::State};
use serde::Serialize;
use utoipa::ToSchema;
use utoipa_axum::{router::OpenApiRouter, routes};

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(subscriptions))
        .routes(routes!(read, replace))
}

#[derive(Serialize, ToSchema)]
pub struct SubscriptionList {
    pub subscriptions: &'static [Subscription],
}

#[utoipa::path(get,path="/api/v1/subscriptions",tag="limits",responses((status=200,description="Подписки с квотой в порядке реестра",body=SubscriptionList)))]
async fn subscriptions(_: Owner) -> Json<SubscriptionList> {
    Json(SubscriptionList {
        subscriptions: &SUBSCRIPTIONS,
    })
}

#[utoipa::path(get,path="/api/v1/limit-display",tag="limits",responses((status=200,description="Настройки показа лимитов",body=LimitDisplay)))]
async fn read(State(s): State<AppState>, o: Owner) -> Result<Json<LimitDisplay>, ApiError> {
    Ok(Json(
        limit_display::view(&mut *s.pool.acquire().await?, o.owner_id).await?,
    ))
}

#[utoipa::path(put,path="/api/v1/limit-display",tag="limits",params(("Idempotency-Key"=String,Header)),request_body=LimitDisplayUpdate,responses((status=200,description="Настройки показа сохранены",body=LimitDisplay)))]
async fn replace(
    State(s): State<AppState>,
    o: Owner,
    IdempotencyKey(key): IdempotencyKey,
    ApiJson(b): ApiJson<LimitDisplayUpdate>,
) -> Result<Json<LimitDisplay>, ApiError> {
    if let Some(field) = b.invalid_field() {
        return Err(
            ApiError::new(ErrorCode::InvalidRequest).with_details(ErrorDetails {
                field: Some(field.to_owned()),
                ..ErrorDetails::default()
            }),
        );
    }
    let owner = o.owner_id;
    let update = b.clone();
    let outcome = idempotency::run_in_tx(
        &s.pool,
        owner,
        &key,
        "put_limit_display",
        &b,
        None,
        move |conn| {
            let update = update.clone();
            Box::pin(async move {
                limit_display::replace(conn, owner, update).await?;
                Ok::<_, ApiError>(limit_display::view(conn, owner).await?)
            })
        },
    )
    .await?;
    Ok(Json(outcome.value))
}
