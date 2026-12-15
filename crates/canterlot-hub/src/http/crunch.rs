use super::{
    AppState,
    auth::{Correlation, IdempotencyKey, Owner},
    error::ApiError,
    extract::{ApiJson, ApiPath},
};
use crate::crunch::{
    self, CancelResumeOutcome, ReserveHoldProof, ReserveHoldView, ResumeAtResetOutcome,
    SpendOutcome,
};
use axum::{Json, extract::State};
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(reserve_hold))
        .routes(routes!(prepare_reserve))
        .routes(routes!(spend_reserve))
        .routes(routes!(resume_at_reset))
        .routes(routes!(cancel_resume_at_reset))
}

/// Текущее удержание резерва и данные для подтверждения. Чтение без записи:
/// старый резерв без эпизода требует явной подготовки.
#[utoipa::path(get,path="/api/v1/conversations/{id}/spend-reserve",tag="conversations",params(("id"=Uuid,Path)),responses((status=200,description="Текущее предложение потратить резерв",body=ReserveHoldView),(status=404,description="Разговор не найден",body=super::error::ErrorEnvelope)))]
async fn reserve_hold(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<ReserveHoldView>, ApiError> {
    Ok(Json(
        crunch::reserve_hold_view(&s.pool, o.owner_id, id, &s.limits, chrono::Utc::now()).await?,
    ))
}

/// Явная не-расходная подготовка старого активного резерва без эпизода.
#[utoipa::path(post,path="/api/v1/conversations/{id}/spend-reserve/prepare",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=200,description="Эпизод резерва подготовлен без выдачи разрешения",body=ReserveHoldView),(status=404,description="Разговор не найден",body=super::error::ErrorEnvelope),(status=409,description="Резерв уже не ждёт подтверждения",body=super::error::ErrorEnvelope)))]
async fn prepare_reserve(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<Json<ReserveHoldView>, ApiError> {
    Ok(Json(
        crunch::prepare_reserve(
            &s.pool,
            o.owner_id,
            id,
            &key,
            &s.limits,
            chrono::Utc::now(),
            c,
        )
        .await?,
    ))
}

/// Ручное продолжение одной сессии за счёт недельного резерва до сброса недели.
/// Тело — показанное владельцу доказательство удержания; без него действие не
/// принимается и старый путь без защиты не остаётся.
#[utoipa::path(post,path="/api/v1/conversations/{id}/spend-reserve",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=ReserveHoldProof,responses((status=200,description="Решение о продолжении за счёт резерва",body=SpendOutcome),(status=404,description="Разговор не найден",body=super::error::ErrorEnvelope),(status=409,description="Доказательство устарело или конфликт ключа",body=super::error::ErrorEnvelope)))]
async fn spend_reserve(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
    ApiJson(proof): ApiJson<ReserveHoldProof>,
) -> Result<Json<SpendOutcome>, ApiError> {
    Ok(Json(
        crunch::spend_reserve(
            &s.pool,
            o.owner_id,
            id,
            &key,
            &proof,
            chrono::Utc::now(),
            &s.dispatcher,
            c,
        )
        .await?,
    ))
}

/// Одноразовое «Продолжить при сбросе»: обычная пауза лимита становится удержанием
/// с продолжением после подтверждённого сброса; «кранч» остаётся выключенным.
#[utoipa::path(post,path="/api/v1/conversations/{id}/auto-resume",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=200,description="Одноразовое продолжение взведено",body=ResumeAtResetOutcome),(status=409,description="Нет паузы лимита",body=super::error::ErrorEnvelope)))]
async fn resume_at_reset(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<Json<ResumeAtResetOutcome>, ApiError> {
    Ok(Json(
        crunch::resume_at_reset(
            &s.pool,
            o.owner_id,
            id,
            &key,
            &s.limits,
            chrono::Utc::now(),
            c,
        )
        .await?,
    ))
}

/// Отказ от одноразового продолжения: задание пробуждения отменяется, пауза лимита
/// возвращается с прежними провайдером, окном и сроком сброса.
#[utoipa::path(delete,path="/api/v1/conversations/{id}/auto-resume",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=200,description="Одноразовое продолжение отменено",body=CancelResumeOutcome)))]
async fn cancel_resume_at_reset(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<Json<CancelResumeOutcome>, ApiError> {
    Ok(Json(
        crunch::cancel_resume_at_reset(&s.pool, o.owner_id, id, &key, chrono::Utc::now(), c)
            .await?,
    ))
}
