//! Вход OpenCode из приложения: начать, вернуть текущую попытку, отменить.
//!
//! Начало требует недавнего входа владельца. MCP-инструмента для входа нет и не будет:
//! вход начинает только владелец из приложения.

use axum::{Json, extract::State};
use serde::Deserialize;
use utoipa::ToSchema;
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

use super::{
    AppState,
    auth::{CurrentSession, Owner},
    error::{ApiError, ErrorCode, ErrorEnvelope},
    extract::{ApiJson, ApiPath},
};
use crate::{
    opencode_login::{self, LoginView},
    session::{CAPABILITY_OPENCODE_LOGIN_V1, OwnerReadError},
};

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(get, start, cancel, set_resume))
}

#[derive(Deserialize, ToSchema)]
pub struct LoginResumeBody {
    /// Продолжать ли сессии, упавшие на входе, после удачного входа.
    pub resume: bool,
}

fn unavailable(error: OwnerReadError) -> ApiError {
    match error {
        OwnerReadError::CapabilityMissing => ApiError::new(ErrorCode::CapabilityMissing),
        OwnerReadError::Unavailable => ApiError::new(ErrorCode::MachineUnavailable),
    }
}

async fn require_owned(s: &AppState, owner: Uuid, id: Uuid) -> Result<(), ApiError> {
    let owned: bool =
        sqlx::query_scalar("select exists(select 1 from machines where id=$1 and owner_id=$2)")
            .bind(id)
            .bind(owner)
            .fetch_one(&s.pool)
            .await?;
    if owned {
        Ok(())
    } else {
        Err(ApiError::new(ErrorCode::NotFound))
    }
}

/// Доступность входа по живому воркеру: нет сеанса — машина недоступна, старый воркер
/// без возможности — подсказка обновиться.
fn support(s: &AppState, id: Uuid) -> (bool, Option<&'static str>) {
    if s.registry.session_info(id).is_none() {
        return (false, Some("machine_unavailable"));
    }
    if !s.registry.has_capability(id, CAPABILITY_OPENCODE_LOGIN_V1) {
        return (false, Some("capability_missing"));
    }
    (true, None)
}

fn with_support(mut view: LoginView, support: (bool, Option<&'static str>)) -> LoginView {
    view.supported = support.0;
    view.unavailable_reason = support.1.map(str::to_owned);
    view
}

#[utoipa::path(get,path="/api/v1/machines/{id}/harnesses/opencode/login",tag="machines",params(("id"=Uuid,Path)),responses((status=200,description="Состояние входа OpenCode и число сессий, которые можно продолжить",body=LoginView),(status=404,description="Машины нет у владельца")))]
async fn get(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<LoginView>, ApiError> {
    require_owned(&s, o.owner_id, id).await?;
    let support = support(&s, id);
    if !support.0 && support.1 == Some("machine_unavailable") {
        opencode_login::mark_offline(&s.pool, id, chrono::Utc::now()).await?;
    }
    let view = opencode_login::view(&s.pool, id, chrono::Utc::now()).await?;
    Ok(Json(with_support(view, support)))
}

#[utoipa::path(post,path="/api/v1/machines/{id}/harnesses/opencode/login",tag="machines",params(("id"=Uuid,Path)),responses((status=200,description="Попытка начата или возвращена идущая",body=LoginView),(status=403,description="reauth_required",body=ErrorEnvelope),(status=404,description="Машины нет у владельца"),(status=409,description="machine_unavailable или capability_missing",body=ErrorEnvelope)))]
async fn start(
    State(s): State<AppState>,
    o: Owner,
    session: CurrentSession,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<LoginView>, ApiError> {
    require_owned(&s, o.owner_id, id).await?;
    session.require_fresh()?;
    let support = support(&s, id);
    if !support.0 {
        return Err(unavailable(if support.1 == Some("capability_missing") {
            OwnerReadError::CapabilityMissing
        } else {
            OwnerReadError::Unavailable
        }));
    }
    let (_, request) = opencode_login::start_or_current(&s.pool, id, chrono::Utc::now()).await?;
    if let Some(request_id) = request {
        // Запрос эфемерный: повтор после переподключения не должен открывать вход.
        if let Err(error) = s.registry.request_opencode_login(id, request_id) {
            opencode_login::mark_offline(&s.pool, id, chrono::Utc::now()).await?;
            return Err(unavailable(error));
        }
    }
    let view = opencode_login::view(&s.pool, id, chrono::Utc::now()).await?;
    Ok(Json(with_support(view, support)))
}

#[utoipa::path(patch,path="/api/v1/machines/{id}/harnesses/opencode/login",tag="machines",params(("id"=Uuid,Path)),request_body=LoginResumeBody,responses((status=200,description="Переключатель продолжения изменён",body=LoginView),(status=403,description="reauth_required",body=ErrorEnvelope),(status=404,description="Машины нет у владельца")))]
async fn set_resume(
    State(s): State<AppState>,
    o: Owner,
    session: CurrentSession,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<LoginResumeBody>,
) -> Result<Json<LoginView>, ApiError> {
    require_owned(&s, o.owner_id, id).await?;
    session.require_fresh()?;
    let view = opencode_login::set_resume(&s.pool, id, body.resume, chrono::Utc::now()).await?;
    Ok(Json(with_support(view, support(&s, id))))
}

#[utoipa::path(delete,path="/api/v1/machines/{id}/harnesses/opencode/login",tag="machines",params(("id"=Uuid,Path)),responses((status=200,description="Попытка отменена или отменять нечего",body=LoginView),(status=404,description="Машины нет у владельца")))]
async fn cancel(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<LoginView>, ApiError> {
    require_owned(&s, o.owner_id, id).await?;
    let support = support(&s, id);
    let (_, request) = opencode_login::cancel(&s.pool, id, chrono::Utc::now()).await?;
    if let Some(request_id) = request
        && let Err(error) = s.registry.cancel_opencode_login(id, request_id)
        && error == OwnerReadError::Unavailable
    {
        // Машина ушла: попытка уже закрыта как неудачная, ответ её и показывает.
        opencode_login::mark_offline(&s.pool, id, chrono::Utc::now()).await?;
    }
    let view = opencode_login::view(&s.pool, id, chrono::Utc::now()).await?;
    Ok(Json(with_support(view, support)))
}
