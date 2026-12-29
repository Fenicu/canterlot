//! HTTP владельца для источников OpenCode Go: обзор, права пары, стоимость
//! хода Авто и явный предпросмотр/подтверждение перевода или новой пары.

use super::{
    AppState,
    auth::{Correlation, IdempotencyKey, Owner},
    error::{ApiError, ErrorCode, ErrorDetails},
    extract::{ApiJson, ApiPath},
};
use crate::{
    go_native_approval::{
        ApprovalError,
        owner::{self, GoNativePairDecision},
    },
    go_policy::GoPolicyError,
    go_sources::legacy_polling::{self, GoLegacyDecision},
    go_sources::{
        self, GoAccountPermissionsBody, GoAccountPermissionsView, GoAccountsView,
        GoConversionConfirmBody, GoConversionPreviewBody, GoConversionPreviewView, GoSourcesError,
        GoTurnCostBody, GoTurnCostView,
    },
    idempotency,
};
use axum::{Json, extract::State, http::StatusCode};
use chrono::Utc;
use serde::Serialize;
use utoipa_axum::{router::OpenApiRouter, routes};

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(read))
        .routes(routes!(put_native_pair))
        .routes(routes!(put_legacy_polling))
        .routes(routes!(put_permissions))
        .routes(routes!(put_turn_cost))
        .routes(routes!(preview_conversion))
        .routes(routes!(confirm_conversion))
}

fn map_error(error: GoSourcesError) -> ApiError {
    match error {
        GoSourcesError::Invalid(reason) => ApiError::new(ErrorCode::GoAccountsInvalid)
            .with_details(ErrorDetails {
                detail: Some(reason.to_owned()),
                ..Default::default()
            }),
        GoSourcesError::NotFound => ApiError::new(ErrorCode::NotFound),
        GoSourcesError::Conflict(reason) | GoSourcesError::Stale(reason) => {
            ApiError::new(ErrorCode::GoAccountsConflict).with_details(ErrorDetails {
                detail: Some(reason.to_owned()),
                ..Default::default()
            })
        }
        GoSourcesError::RevisionConflict(current) => ApiError::new(ErrorCode::GoAccountsConflict)
            .with_details(ErrorDetails {
                current_revision: Some(current),
                detail: Some("revision_conflict".to_owned()),
                ..Default::default()
            }),
        GoSourcesError::Policy(GoPolicyError::Conflict(current)) => {
            ApiError::new(ErrorCode::GoAccountsConflict).with_details(ErrorDetails {
                current_revision: Some(current),
                detail: Some("revision_conflict".to_owned()),
                ..Default::default()
            })
        }
        GoSourcesError::Policy(GoPolicyError::Invalid(reason)) => {
            ApiError::new(ErrorCode::GoAccountsInvalid).with_details(ErrorDetails {
                detail: Some(reason.to_owned()),
                ..Default::default()
            })
        }
        GoSourcesError::Policy(other) => {
            let _ = other;
            ApiError::new(ErrorCode::GoAccountsConflict).with_details(ErrorDetails {
                detail: Some("policy_conflict".to_owned()),
                ..Default::default()
            })
        }
        GoSourcesError::Lifecycle(error) => map_error(GoSourcesError::from(error)),
        GoSourcesError::Db(error) => ApiError::from(error),
    }
}

#[derive(Serialize)]
struct PermissionsWrite {
    account: String,
    body: GoAccountPermissionsBody,
}

#[utoipa::path(get,path="/api/v1/go-accounts",tag="limits",responses((status=200,description="Источники, права и готовность именованных пар OpenCode Go",body=GoAccountsView)))]
async fn read(State(s): State<AppState>, o: Owner) -> Result<Json<GoAccountsView>, ApiError> {
    let mut view = go_sources::owner_inventory(
        &s.pool,
        o.owner_id,
        Utc::now(),
        &s.limits,
        s.release
            .go_native_execution()
            .then_some((&s.registry, s.installation.restore_generation)),
    )
    .await
    .map_err(map_error)?;
    if s.release.go_direct_poll() && o.owner_id == s.installation.owner_id {
        let mut tx =
            crate::db::begin_with(&s.pool, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
                .await?;
        let preview = legacy_polling::inventory(&mut tx, &s.registry, s.installation).await?;
        tx.commit().await?;
        if !preview.machines.is_empty() {
            view.legacy_polling = Some(preview);
        }
    }
    Ok(Json(view))
}

#[utoipa::path(put,path="/api/v1/go-accounts/legacy-polling",tag="limits",
    params(("Idempotency-Key"=String,Header)),request_body=GoLegacyDecision,
    responses((status=204,description="Решение принято. Перечитайте обзор"),
    (status=409,description="Состояние изменилось или проверка невозможна",body=super::error::ErrorEnvelope),
    (status=422,description="Некорректное решение",body=super::error::ErrorEnvelope)))]
async fn put_legacy_polling(
    State(s): State<AppState>,
    o: Owner,
    IdempotencyKey(key): IdempotencyKey,
    ApiJson(body): ApiJson<GoLegacyDecision>,
) -> Result<StatusCode, ApiError> {
    if !s.release.go_direct_poll() || o.owner_id != s.installation.owner_id {
        return Err(ApiError::new(ErrorCode::CapabilityMissing));
    }
    let registry = s.registry.clone();
    let installation = s.installation;
    let request = body.clone();
    idempotency::run_in_tx(
        &s.pool,
        o.owner_id,
        &key,
        "put_legacy_polling",
        &request,
        None,
        move |conn| {
            Box::pin(async move {
                legacy_polling::decide(conn, &registry, installation, &body)
                    .await
                    .map_err(map_error)
            })
        },
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(put,path="/api/v1/go-accounts/{account}/permissions",tag="limits",params(("account"=String,Path),("Idempotency-Key"=String,Header)),request_body=GoAccountPermissionsBody,responses((status=200,description="Постоянные права пары сохранены",body=GoAccountPermissionsView),(status=409,description="Ревизия прав устарела",body=super::error::ErrorEnvelope),(status=422,description="Негодный запрос прав",body=super::error::ErrorEnvelope)))]
async fn put_permissions(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(account): ApiPath<String>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(correlation): Correlation,
    ApiJson(body): ApiJson<GoAccountPermissionsBody>,
) -> Result<Json<GoAccountPermissionsView>, ApiError> {
    if !s.release.go_declarations() {
        return Err(ApiError::new(ErrorCode::CapabilityMissing));
    }
    if !canterlot_proto::limits::valid_account(&account) {
        return Err(map_error(GoSourcesError::Invalid("account")));
    }
    let owner = o.owner_id;
    let request = PermissionsWrite {
        account: account.clone(),
        body: body.clone(),
    };
    let now = Utc::now();
    let outcome = idempotency::run_in_tx(
        &s.pool,
        owner,
        &key,
        "put_go_account_permissions",
        &request,
        None,
        move |conn| {
            let account = account.clone();
            let body = body.clone();
            Box::pin(async move {
                go_sources::save_permissions_in_tx(conn, owner, &account, &body, now, correlation)
                    .await
                    .map_err(map_error)
            })
        },
    )
    .await?;
    Ok(Json(outcome.value))
}

#[utoipa::path(put,path="/api/v1/go-selection-settings",tag="limits",params(("Idempotency-Key"=String,Header)),request_body=GoTurnCostBody,responses((status=200,description="Стоимость хода Авто сохранена",body=GoTurnCostView),(status=409,description="Ревизия настройки устарела",body=super::error::ErrorEnvelope),(status=422,description="Негодная стоимость хода",body=super::error::ErrorEnvelope)))]
async fn put_turn_cost(
    State(s): State<AppState>,
    o: Owner,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(correlation): Correlation,
    ApiJson(body): ApiJson<GoTurnCostBody>,
) -> Result<Json<GoTurnCostView>, ApiError> {
    if !s.release.go_declarations() {
        return Err(ApiError::new(ErrorCode::CapabilityMissing));
    }
    let owner = o.owner_id;
    let request = body.clone();
    let now = Utc::now();
    let outcome = idempotency::run_in_tx(
        &s.pool,
        owner,
        &key,
        "put_go_selection_settings",
        &request,
        None,
        move |conn| {
            let body = body.clone();
            Box::pin(async move {
                go_sources::save_turn_cost_in_tx(conn, owner, &body, now, correlation)
                    .await
                    .map_err(map_error)
            })
        },
    )
    .await?;
    Ok(Json(outcome.value))
}

#[utoipa::path(post,path="/api/v1/go-accounts/conversion/preview",tag="limits",request_body=GoConversionPreviewBody,responses((status=200,description="Предпросмотр перевода или новой пары без изменений",body=GoConversionPreviewView),(status=409,description="Состояние изменилось",body=super::error::ErrorEnvelope),(status=422,description="Негодная цель",body=super::error::ErrorEnvelope)))]
async fn preview_conversion(
    State(s): State<AppState>,
    o: Owner,
    ApiJson(body): ApiJson<GoConversionPreviewBody>,
) -> Result<Json<GoConversionPreviewView>, ApiError> {
    Ok(Json(
        go_sources::preview_for_owner(
            &s.pool,
            o.owner_id,
            &body,
            Utc::now(),
            &s.limits,
            s.release
                .go_native_execution()
                .then_some((&s.registry, s.installation.restore_generation)),
        )
        .await
        .map_err(map_error)?,
    ))
}

#[utoipa::path(post,path="/api/v1/go-accounts/conversion/confirm",tag="limits",params(("Idempotency-Key"=String,Header)),request_body=GoConversionConfirmBody,responses((status=200,description="Пара зарегистрирована или переведена, возвращён обновлённый обзор",body=GoAccountsView),(status=409,description="Предпросмотр устарел или есть препятствие",body=super::error::ErrorEnvelope),(status=422,description="Негодное подтверждение",body=super::error::ErrorEnvelope)))]
async fn confirm_conversion(
    State(s): State<AppState>,
    o: Owner,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(_correlation): Correlation,
    ApiJson(body): ApiJson<GoConversionConfirmBody>,
) -> Result<Json<GoAccountsView>, ApiError> {
    if !s.release.go_direct_poll() {
        return Err(ApiError::new(ErrorCode::CapabilityMissing));
    }
    let owner = o.owner_id;
    let request = body.clone();
    let limits = (*s.limits).clone();
    let native = s
        .release
        .go_native_execution()
        .then_some((s.registry.clone(), s.installation.restore_generation));
    let outcome = idempotency::run_with_transaction(
        &s.pool,
        owner,
        &key,
        "confirm_go_conversion",
        &request,
        None,
        move |tx| {
            let body = body.clone();
            Box::pin(async move {
                let native = native
                    .as_ref()
                    .map(|(registry, restore)| (registry, *restore));
                go_sources::register_in_tx(tx, owner, &body, &limits, native)
                    .await
                    .map_err(map_error)?;
                go_sources::owner_inventory_in_tx(tx, native, owner, Utc::now(), &limits)
                    .await
                    .map_err(map_error)
            })
        },
    )
    .await?;
    Ok(Json(outcome.value))
}

#[utoipa::path(
    put, path="/api/v1/go-accounts/native-pair", tag="limits",
    params(("Idempotency-Key"=String,Header)), request_body=GoNativePairDecision,
    responses(
        (status=204,description="Решение владельца записано. Текущее состояние возвращает обзор"),
        (status=409,description="Пара или решение изменились либо нативный запуск закрыт",body=super::error::ErrorEnvelope),
        (status=422,description="Некорректная ревизия",body=super::error::ErrorEnvelope)
    )
)]
async fn put_native_pair(
    State(s): State<AppState>,
    o: Owner,
    IdempotencyKey(key): IdempotencyKey,
    ApiJson(body): ApiJson<GoNativePairDecision>,
) -> Result<StatusCode, ApiError> {
    if !s.release.go_native_execution() {
        return Err(ApiError::new(ErrorCode::CapabilityMissing));
    }
    if body.revision.len() != 43 {
        return Err(map_error(GoSourcesError::Invalid("revision")));
    }
    let actor = o.owner_id;
    let registry = s.registry.clone();
    let restore = s.installation.restore_generation;
    let limits = s.limits.clone();
    let request = body.clone();
    idempotency::run_with_transaction(
        &s.pool,
        actor,
        &key,
        "put_go_native_pair",
        &request,
        None,
        move |tx| {
            Box::pin(async move {
                if !owner::decide_in_tx(tx, &registry, actor, restore, &limits, &body)
                    .await
                    .map_err(|ApprovalError::Db(error)| ApiError::from(error))?
                {
                    return Err(map_error(GoSourcesError::Stale("native_pair_changed")));
                }
                Ok(())
            })
        },
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
