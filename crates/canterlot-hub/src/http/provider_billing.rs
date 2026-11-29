//! Дни оплаты подписок провайдеров. Меняет только владелец; GET отдаёт ближайшие даты,
//! посчитанные хабом, чтобы PWA не повторяла счёт месяцев.

use super::{
    AppState,
    auth::{IdempotencyKey, Owner},
    error::{ApiError, ErrorCode},
    extract::ApiJson,
};
use crate::{
    billing::{self, ProviderBillingView},
    idempotency,
};
use axum::{Json, extract::State};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::{router::OpenApiRouter, routes};

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(read, replace))
}

#[derive(Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderBillingBody {
    /// `claude`, `codex` или `opencode`.
    pub provider: String,
    /// День месяца 1..31; `null` очищает. Поле обязательно, чтобы пустое тело не стирало день.
    #[serde(deserialize_with = "nullable_day")]
    #[schema(required = true)]
    pub pay_day: Option<i32>,
}

fn nullable_day<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i32>, D::Error> {
    Option::deserialize(d)
}

#[utoipa::path(get,path="/api/v1/provider-billing",tag="limits",responses((status=200,description="Дни оплаты подписок и ближайшие даты",body=ProviderBillingView)))]
async fn read(State(s): State<AppState>, o: Owner) -> Result<Json<ProviderBillingView>, ApiError> {
    Ok(Json(
        billing::view(&mut *s.pool.acquire().await?, o.owner_id, Utc::now()).await?,
    ))
}

#[utoipa::path(put,path="/api/v1/provider-billing",tag="limits",params(("Idempotency-Key"=String,Header)),request_body=ProviderBillingBody,responses((status=200,description="День оплаты сохранён",body=ProviderBillingView)))]
async fn replace(
    State(s): State<AppState>,
    o: Owner,
    IdempotencyKey(key): IdempotencyKey,
    ApiJson(b): ApiJson<ProviderBillingBody>,
) -> Result<Json<ProviderBillingView>, ApiError> {
    if !billing::valid(&b.provider, b.pay_day) {
        return Err(ApiError::new(ErrorCode::ProviderBillingInvalid));
    }
    let owner = o.owner_id;
    let provider = b.provider.clone();
    let pay_day = b.pay_day;
    let outcome = idempotency::run_in_tx(
        &s.pool,
        owner,
        &key,
        "put_provider_billing",
        &b,
        None,
        move |conn| {
            Box::pin(async move {
                billing::replace_in_tx(conn, owner, &provider, pay_day).await?;
                Ok::<_, ApiError>(billing::view(conn, owner, Utc::now()).await?)
            })
        },
    )
    .await?;
    Ok(Json(outcome.value))
}
