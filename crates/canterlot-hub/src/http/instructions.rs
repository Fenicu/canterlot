//! Инструкции проекта сессии: список, чтение и запись файлов
//! `CLAUDE.md`/`AGENTS.md`/`AGENTS.override.md` в рабочем каталоге и выше до
//! корня репозитория. Машина и рабочий каталог берутся из разговора, не из
//! запроса: клиент называет только идентификатор файла из списка.

use super::{
    AppState,
    auth::Owner,
    error::{ApiError, ErrorCode, ErrorDetails},
    extract::{ApiJson, ApiPath},
};
use axum::{Json, extract::State};
use canterlot_proto::worker::v1::{ProjectFile, ProjectInstructionsOp};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use utoipa::ToSchema;
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(5);
const MAX_BYTES: usize = 256 * 1024;

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(list))
        .routes(routes!(read))
        .routes(routes!(write))
}

async fn target(s: &AppState, owner: Uuid, id: Uuid) -> Result<(Uuid, String), ApiError> {
    let row: Option<(Option<Uuid>, String)> =
        sqlx::query_as("select machine_id, workdir from conversations where id=$1 and owner_id=$2")
            .bind(id)
            .bind(owner)
            .fetch_optional(&s.pool)
            .await?;
    match row {
        Some((Some(machine), workdir)) => Ok((machine, workdir)),
        _ => Err(ApiError::new(ErrorCode::NotFound)),
    }
}

fn refusal(code: &str, current_digest: &str) -> ApiError {
    match code {
        "changed_on_disk" => ApiError::new(ErrorCode::ChangedOnDisk).with_details(ErrorDetails {
            current_digest: Some(current_digest.to_owned()),
            ..Default::default()
        }),
        "too_large" => ApiError::new(ErrorCode::TooLarge),
        "invalid_encoding" => ApiError::new(ErrorCode::InvalidEncoding),
        "symlink" => ApiError::new(ErrorCode::Symlink),
        "not_regular" => ApiError::new(ErrorCode::NotRegular),
        "outside_root" => ApiError::new(ErrorCode::OutsideRoot),
        "parent_missing" => ApiError::new(ErrorCode::ParentMissing),
        "create_not_allowed" => ApiError::new(ErrorCode::CreateNotAllowed),
        "busy" => ApiError::new(ErrorCode::TooManyRequests),
        "invalid" => ApiError::new(ErrorCode::InvalidRequest),
        _ => ApiError::new(ErrorCode::Internal),
    }
}

fn map_error(error: crate::session::OwnerReadError) -> ApiError {
    match error {
        crate::session::OwnerReadError::CapabilityMissing => {
            ApiError::new(ErrorCode::CapabilityMissing)
        }
        crate::session::OwnerReadError::Unavailable => ApiError::new(ErrorCode::MachineOffline),
    }
}

fn mtime(mtime_ms: u64) -> Option<String> {
    if mtime_ms == 0 {
        return None;
    }
    chrono::DateTime::from_timestamp_millis(i64::try_from(mtime_ms).ok()?)
        .map(|time| crate::conversations::time(time.with_timezone(&chrono::Utc)))
}

fn valid_file_id(file_id: &str) -> bool {
    file_id.len() == 64 && file_id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn reason(reason: &str) -> String {
    matches!(
        reason,
        "symlink" | "outside_root" | "too_large" | "not_regular" | "unreadable" | "parent_missing"
    )
    .then(|| reason.to_owned())
    .unwrap_or_default()
}

#[derive(Serialize, ToSchema)]
pub struct ProjectEntryView {
    pub file_id: String,
    pub path: String,
    pub present: bool,
    pub can_create: bool,
    pub size: u64,
    pub mtime: Option<String>,
    pub digest: String,
    pub reason: String,
}

fn entry(file: ProjectFile) -> ProjectEntryView {
    ProjectEntryView {
        file_id: file.file_id,
        path: file.path,
        present: file.present,
        can_create: file.can_create,
        size: file.size,
        mtime: mtime(file.mtime_ms),
        digest: file.digest,
        reason: reason(&file.reason),
    }
}

#[derive(Serialize, ToSchema)]
pub struct ProjectListView {
    /// Абсолютный корень репозитория или рабочий каталог без репозитория.
    pub root: String,
    pub files: Vec<ProjectEntryView>,
}

#[derive(Serialize, ToSchema)]
pub struct ProjectFileView {
    pub file_id: String,
    pub path: String,
    pub present: bool,
    pub size: u64,
    pub mtime: Option<String>,
    pub digest: String,
    pub content: String,
    pub truncated: bool,
    pub reason: String,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectWriteBody {
    pub base_digest: String,
    pub content: String,
}

#[derive(Serialize, ToSchema)]
pub struct ProjectWriteView {
    pub file_id: String,
    pub path: String,
    pub present: bool,
    pub size: u64,
    pub mtime: Option<String>,
    pub digest: String,
}

#[utoipa::path(get,path="/api/v1/conversations/{id}/instructions",tag="conversations",params(("id"=Uuid,Path)),responses((status=200,description="Файлы инструкций проекта",body=ProjectListView),(status=409,description="Воркер без возможности или машина недоступна")))]
async fn list(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<ProjectListView>, ApiError> {
    let (machine, workdir) = target(&s, o.owner_id, id).await?;
    let reply = s
        .registry
        .project_instructions(
            machine,
            ProjectInstructionsOp::List,
            &workdir,
            "",
            "",
            "",
            WAIT,
        )
        .await
        .map_err(map_error)?;
    if !reply.code.is_empty() {
        return Err(refusal(&reply.code, ""));
    }
    Ok(Json(ProjectListView {
        root: reply.root,
        files: reply.files.into_iter().map(entry).collect(),
    }))
}

#[utoipa::path(get,path="/api/v1/conversations/{id}/instructions/{file_id}",tag="conversations",params(("id"=Uuid,Path),("file_id"=String,Path)),responses((status=200,description="Содержимое файла инструкций проекта",body=ProjectFileView),(status=409,description="Файл изменился на машине, воркер без возможности или машина недоступна",body=crate::http::error::ErrorEnvelope)))]
async fn read(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, file_id)): ApiPath<(Uuid, String)>,
) -> Result<Json<ProjectFileView>, ApiError> {
    if !valid_file_id(&file_id) {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    }
    let (machine, workdir) = target(&s, o.owner_id, id).await?;
    let reply = s
        .registry
        .project_instructions(
            machine,
            ProjectInstructionsOp::Read,
            &workdir,
            &file_id,
            "",
            "",
            WAIT,
        )
        .await
        .map_err(map_error)?;
    if !reply.code.is_empty() {
        return Err(refusal(&reply.code, &reply.current_digest));
    }
    let Some(file) = reply.file else {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    };
    Ok(Json(ProjectFileView {
        file_id: file.file_id,
        path: file.path,
        present: file.present,
        size: file.size,
        mtime: mtime(file.mtime_ms),
        digest: file.digest,
        content: reply.content,
        truncated: reply.truncated,
        reason: reason(&file.reason),
    }))
}

#[utoipa::path(put,path="/api/v1/conversations/{id}/instructions/{file_id}",tag="conversations",params(("id"=Uuid,Path),("file_id"=String,Path)),request_body=ProjectWriteBody,responses((status=200,description="Файл инструкций проекта записан",body=ProjectWriteView),(status=409,description="Файл изменился на машине, воркер без возможности или машина недоступна",body=crate::http::error::ErrorEnvelope)))]
async fn write(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, file_id)): ApiPath<(Uuid, String)>,
    ApiJson(body): ApiJson<ProjectWriteBody>,
) -> Result<Json<ProjectWriteView>, ApiError> {
    if !valid_file_id(&file_id) {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    }
    if body.content.len() > MAX_BYTES {
        return Err(ApiError::new(ErrorCode::TooLarge));
    }
    let (machine, workdir) = target(&s, o.owner_id, id).await?;
    let reply = s
        .registry
        .project_instructions(
            machine,
            ProjectInstructionsOp::Write,
            &workdir,
            &file_id,
            &body.base_digest,
            &body.content,
            WAIT,
        )
        .await
        .map_err(map_error)?;
    if !reply.code.is_empty() {
        return Err(refusal(&reply.code, &reply.current_digest));
    }
    let Some(file) = reply.file else {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    };
    Ok(Json(ProjectWriteView {
        file_id: file.file_id,
        path: file.path,
        present: file.present,
        size: file.size,
        mtime: mtime(file.mtime_ms),
        digest: file.digest,
    }))
}
