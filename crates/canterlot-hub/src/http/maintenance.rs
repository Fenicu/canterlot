use axum::{Json, extract::State};
use utoipa_axum::{router::OpenApiRouter, routes};

use super::{AppState, auth::Owner, error::ApiError};

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(status))
}

#[utoipa::path(
    get,
    path="/api/v1/maintenance",
    tag="snapshots",
    responses((status=200, description="Владельческая проекция обслуживания: затронутые машины и свои задачи в очереди", body=crate::maintenance::MaintenanceStatusView))
)]
async fn status(
    State(s): State<AppState>,
    o: Owner,
) -> Result<Json<crate::maintenance::MaintenanceStatusView>, ApiError> {
    Ok(Json(
        crate::maintenance::owner_status(&s.pool, o.owner_id).await?,
    ))
}
