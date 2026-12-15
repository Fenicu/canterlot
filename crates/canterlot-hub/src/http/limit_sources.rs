//! HTTP владельца для источников лимитов: чтение, предпросмотр и запись
//! одной ручной привязки с ревизией и ключом идемпотентности.

use super::{
    AppState,
    auth::{Correlation, IdempotencyKey, Owner},
    error::{ApiError, ErrorCode, ErrorDetails},
    extract::ApiJson,
};
use crate::{
    idempotency,
    limit_sources::{
        self, LimitSourcesError, LimitSourcesPreviewBody, LimitSourcesPreviewView,
        LimitSourcesPutBody, LimitSourcesView,
    },
    quota_identity::BindingValidationError,
};
use axum::{Json, extract::State};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(read))
        .routes(routes!(preview))
        .routes(routes!(replace))
}

#[derive(Serialize, Deserialize)]
struct PutOutcome {
    view: LimitSourcesView,
    affected: Vec<Uuid>,
}

fn binding_code(error: BindingValidationError) -> &'static str {
    match error {
        BindingValidationError::InvalidKey => "invalid_key",
        BindingValidationError::ForeignMachine => "foreign_machine",
        BindingValidationError::KeyUnavailable => "key_unavailable",
        BindingValidationError::GroupUnavailable => "group_unavailable",
        BindingValidationError::InvalidTarget => "invalid_target",
        BindingValidationError::TargetNotOffered => "target_not_offered",
        BindingValidationError::NativeDetachment => "native_detachment",
    }
}

fn map_error(error: LimitSourcesError) -> ApiError {
    match error {
        LimitSourcesError::Conflict { current_revision } => {
            ApiError::new(ErrorCode::LimitSourcesConflict).with_details(ErrorDetails {
                current_revision: Some(current_revision),
                ..Default::default()
            })
        }
        LimitSourcesError::InvalidBinding(error) => ApiError::new(ErrorCode::LimitSourcesInvalid)
            .with_details(ErrorDetails {
                detail: Some(binding_code(error).to_owned()),
                ..Default::default()
            }),
        LimitSourcesError::InvalidKey => ApiError::new(ErrorCode::LimitSourcesInvalid)
            .with_details(ErrorDetails {
                detail: Some("invalid_key".to_owned()),
                ..Default::default()
            }),
        LimitSourcesError::NoManualRule => ApiError::new(ErrorCode::LimitSourcesInvalid)
            .with_details(ErrorDetails {
                detail: Some("no_manual_rule".to_owned()),
                ..Default::default()
            }),
        LimitSourcesError::InvalidAction(reason) => ApiError::new(ErrorCode::LimitSourcesInvalid)
            .with_details(ErrorDetails {
                detail: Some(reason.to_owned()),
                ..Default::default()
            }),
        LimitSourcesError::Db(error) => ApiError::from(error),
    }
}

#[utoipa::path(get,path="/api/v1/limit-sources",tag="limits",responses((status=200,description="Источники лимитов и ручные привязки владельца",body=LimitSourcesView)))]
async fn read(State(s): State<AppState>, o: Owner) -> Result<Json<LimitSourcesView>, ApiError> {
    Ok(Json(limit_sources::view(&s.pool, o.owner_id).await?))
}

#[utoipa::path(post,path="/api/v1/limit-sources/preview",tag="limits",request_body=LimitSourcesPreviewBody,responses((status=200,description="Предпросмотр привязки без изменений",body=LimitSourcesPreviewView),(status=409,description="Ревизия изменилась",body=super::error::ErrorEnvelope),(status=422,description="Негодная привязка",body=super::error::ErrorEnvelope)))]
async fn preview(
    State(s): State<AppState>,
    o: Owner,
    ApiJson(b): ApiJson<LimitSourcesPreviewBody>,
) -> Result<Json<LimitSourcesPreviewView>, ApiError> {
    Ok(Json(
        limit_sources::preview(&s.pool, o.owner_id, &b)
            .await
            .map_err(map_error)?,
    ))
}

#[utoipa::path(put,path="/api/v1/limit-sources",tag="limits",params(("Idempotency-Key"=String,Header)),request_body=LimitSourcesPutBody,responses((status=200,description="Привязка сохранена и ожидающие ходы пересчитаны",body=LimitSourcesView),(status=409,description="Ревизия или предпросмотр устарели",body=super::error::ErrorEnvelope),(status=422,description="Негодная привязка",body=super::error::ErrorEnvelope)))]
async fn replace(
    State(s): State<AppState>,
    o: Owner,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(correlation): Correlation,
    ApiJson(b): ApiJson<LimitSourcesPutBody>,
) -> Result<Json<LimitSourcesView>, ApiError> {
    if b.preview_id.is_empty() || b.preview_id.len() > 128 {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    }
    let owner = o.owner_id;
    let body = b.clone();
    let now = Utc::now();
    let outcome = idempotency::run_in_tx(
        &s.pool,
        owner,
        &key,
        "put_limit_sources",
        &b,
        None,
        move |conn| {
            let body = body.clone();
            Box::pin(async move {
                let (view, affected) =
                    limit_sources::apply_in_tx(conn, owner, &body, now, correlation)
                        .await
                        .map_err(map_error)?;
                Ok::<_, ApiError>(PutOutcome { view, affected })
            })
        },
    )
    .await?;
    if !outcome.replayed {
        for id in &outcome.value.affected {
            s.dispatcher.trigger(*id);
        }
    }
    Ok(Json(outcome.value.view))
}
