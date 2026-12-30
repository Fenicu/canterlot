//! Настройка «Модели OpenCode» на карточке машины. Значение хранит хаб, а провайдеров и
//! число моделей считает живой воркер; настройка уходит ему по потоку управления.

use std::time::Duration;

use axum::{Json, extract::State};
use canterlot_proto::worker::v1::OpenCodeCatalogOverview;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

use super::{
    AppState,
    auth::Owner,
    error::{ApiError, ErrorCode, ErrorDetails},
    extract::{ApiJson, ApiPath},
};
use crate::{
    opencode_catalog::{self, OpenCodeProvider, OpenCodeSetting},
    session::{CAPABILITY_OPENCODE_CATALOG_V1, OwnerReadError},
};

const WAIT: Duration = Duration::from_secs(5);

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(get, set, reset))
        .routes(routes!(preview))
}

#[derive(Serialize, ToSchema)]
pub struct OpenCodeCatalogView {
    /// Настройка из приложения; `null` — действуют значения worker.toml.
    pub setting: Option<OpenCodeSetting>,
    /// Воркер на связи, умеет настройку и знает каталог OpenCode.
    pub available: bool,
    /// `machine_unavailable`, `capability_missing`, `not_configured` или
    /// `catalog_unavailable`.
    pub unavailable_reason: Option<String>,
    pub providers: Vec<OpenCodeProvider>,
    /// Значения worker.toml этой машины.
    pub local: Option<OpenCodeSetting>,
    /// Идентификаторы каталога при действующей настройке.
    pub models: Vec<String>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenCodePreviewBody {
    /// `null` — как после сброса: значения worker.toml.
    pub setting: Option<OpenCodeSetting>,
}

#[derive(Serialize, ToSchema)]
pub struct OpenCodePreviewView {
    pub models: Vec<String>,
}

/// Почему воркер не ответил о каталоге; те же слова видят карточка машины и агент.
pub(crate) fn unavailable_reason(
    reply: &Result<OpenCodeCatalogOverview, OwnerReadError>,
) -> Option<String> {
    match reply {
        Err(OwnerReadError::Unavailable) => Some("machine_unavailable".to_owned()),
        Err(OwnerReadError::CapabilityMissing) => Some("capability_missing".to_owned()),
        Ok(overview) => match overview.error.as_str() {
            "" => None,
            "not_configured" => Some("not_configured".to_owned()),
            _ => Some("catalog_unavailable".to_owned()),
        },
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

fn canonical(setting: OpenCodeSetting) -> Result<OpenCodeSetting, ApiError> {
    setting.canonical().map_err(|field| {
        ApiError::new(ErrorCode::InvalidRequest).with_details(ErrorDetails {
            field: Some(field.to_owned()),
            ..Default::default()
        })
    })
}

async fn view(s: &AppState, machine: Uuid) -> Result<Json<OpenCodeCatalogView>, ApiError> {
    let mut conn = s.pool.acquire().await?;
    let setting = opencode_catalog::load(&mut conn, machine).await?;
    drop(conn);
    // Считаем по сохранённому значению, а не по тому, что у воркера: отправка могла ещё
    // не дойти.
    let reply = s
        .registry
        .machine_opencode_catalog(
            machine,
            setting.as_ref().map(OpenCodeSetting::to_message),
            setting.is_none(),
            WAIT,
        )
        .await;
    let reason = unavailable_reason(&reply);
    let overview = reply.unwrap_or_default();
    Ok(Json(OpenCodeCatalogView {
        setting,
        available: reason.is_none(),
        unavailable_reason: reason,
        providers: opencode_catalog::providers(&overview),
        local: overview.local.as_ref().map(OpenCodeSetting::from_message),
        models: overview.models,
    }))
}

#[utoipa::path(get,path="/api/v1/machines/{id}/opencode-catalog",tag="machines",params(("id"=Uuid,Path)),responses((status=200,description="Настройка моделей OpenCode и то, что о них знает воркер",body=OpenCodeCatalogView),(status=404,description="Машины нет у владельца")))]
async fn get(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<OpenCodeCatalogView>, ApiError> {
    require_owned(&s, o.owner_id, id).await?;
    view(&s, id).await
}

#[utoipa::path(put,path="/api/v1/machines/{id}/opencode-catalog",tag="machines",params(("id"=Uuid,Path)),request_body=OpenCodeSetting,responses((status=200,description="Настройка сохранена",body=OpenCodeCatalogView),(status=400,description="Негодное поле"),(status=409,description="Воркер без возможности")))]
async fn set(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<OpenCodeSetting>,
) -> Result<Json<OpenCodeCatalogView>, ApiError> {
    let mut tx = s.pool.begin().await?;
    crate::conversations::lock_owner(&mut *tx, o.owner_id).await?;
    let owned: Option<Uuid> =
        sqlx::query_scalar("select id from machines where id=$1 and owner_id=$2 for update")
            .bind(id)
            .bind(o.owner_id)
            .fetch_optional(&mut *tx)
            .await?;
    if owned.is_none() {
        return Err(ApiError::new(ErrorCode::NotFound));
    }
    let setting = canonical(body)?;
    // Машине не на связи настройка уйдёт при подключении; подключённый старый воркер её
    // не примет никогда.
    if s.registry.session_info(id).is_some()
        && !s
            .registry
            .has_capability(id, CAPABILITY_OPENCODE_CATALOG_V1)
    {
        return Err(ApiError::new(ErrorCode::CapabilityMissing));
    }
    opencode_catalog::save(&mut tx, id, Some(&setting)).await?;
    tx.commit().await?;
    view(&s, id).await
}

#[utoipa::path(delete,path="/api/v1/machines/{id}/opencode-catalog",tag="machines",params(("id"=Uuid,Path)),responses((status=200,description="Настройка снята: действуют значения worker.toml",body=OpenCodeCatalogView),(status=404,description="Машины нет у владельца")))]
async fn reset(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<OpenCodeCatalogView>, ApiError> {
    let mut tx = s.pool.begin().await?;
    crate::conversations::lock_owner(&mut *tx, o.owner_id).await?;
    let owned: Option<Uuid> =
        sqlx::query_scalar("select id from machines where id=$1 and owner_id=$2 for update")
            .bind(id)
            .bind(o.owner_id)
            .fetch_optional(&mut *tx)
            .await?;
    if owned.is_none() {
        return Err(ApiError::new(ErrorCode::NotFound));
    }
    opencode_catalog::save(&mut tx, id, None).await?;
    tx.commit().await?;
    view(&s, id).await
}

#[utoipa::path(post,path="/api/v1/machines/{id}/opencode-catalog/preview",tag="machines",params(("id"=Uuid,Path)),request_body=OpenCodePreviewBody,responses((status=200,description="Каталог, который дала бы такая настройка",body=OpenCodePreviewView),(status=400,description="Негодное поле"),(status=409,description="Воркер без возможности или машина недоступна")))]
async fn preview(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<OpenCodePreviewBody>,
) -> Result<Json<OpenCodePreviewView>, ApiError> {
    require_owned(&s, o.owner_id, id).await?;
    let setting = body.setting.map(canonical).transpose()?;
    let reply = s
        .registry
        .machine_opencode_catalog(
            id,
            setting.as_ref().map(OpenCodeSetting::to_message),
            setting.is_none(),
            WAIT,
        )
        .await;
    match reply {
        Err(OwnerReadError::CapabilityMissing) => Err(ApiError::new(ErrorCode::CapabilityMissing)),
        Ok(overview) if overview.error.is_empty() => Ok(Json(OpenCodePreviewView {
            models: overview.models,
        })),
        _ => Err(ApiError::new(ErrorCode::MachineUnavailable)),
    }
}
